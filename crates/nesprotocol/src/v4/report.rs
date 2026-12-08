//! Receiver reports: measured per-stream levels, not decisions.
//!
//! A report is the client's evidence about what it actually received on each
//! stream: frames and bytes delivered, packets received, lost and repaired, the
//! longest missing run, frames abandoned unrecoverable, queue delay, RTT, the
//! path those numbers came from, and the rate it managed to decode. Nothing
//! here is a bitrate, a profile or an instruction. The controller consumes these
//! samples and decides; the wire only carries the measurement.
//!
//! # `sample_seq` is a sample number
//!
//! [`ReceiverReport::sample_seq`] counts reports, not time. It is never a
//! scheduled tick, a timeout, or a wall-clock stamp: the wire has no timer, and
//! a later report is simply the next sample. A receiver that missed one can see
//! the gap in the numbers; a controller that sees no new number has no new
//! evidence.
//!
//! # Wire form
//!
//! The body is a TLV list:
//!
//! ```text
//! [0x0240 sample_seq u64 LE]
//! [0x0241 sample] ... one per stream, repeated
//! ```
//!
//! Each sample is itself one length-delimited TLV value, a TLV list of its
//! fields. Nesting is what keeps two samples apart: flat into one body, the
//! second sample's `stream_id` would be a duplicate of the first's, and
//! last-write-wins would silently drop a stream. The wrapper repeats, so the
//! order of samples is the order they were measured and the count is the number
//! of wrappers.
//!
//! Every tag is in the report/clock block `0x0240..=0x025F`, including the
//! nested sample fields, so no number here can collide with an audio, video,
//! descriptor or general-control field.
//!
//! # What is refused
//!
//! A report with no samples is refused on both sides: it is not evidence and a
//! controller must not treat an empty list as "nothing is wrong". A sample with
//! stream id 0 is refused, because 0 names no stream and would attach the
//! measurement to nothing. Measured values of zero are not refused: zero loss,
//! zero queue delay and zero decode FPS are real measurements a sample may
//! report. A path byte this build does not name decodes as
//! [`PathKind::Unknown`] rather than being guessed into `Direct`.

use super::WireError;
use super::ids::StreamId;
use super::wire::{MAX_CONTROL_BODY, Tlv, find_tlv, put_tlv, read_tlvs};

/// Tag for [`ReceiverReport::sample_seq`] (`u64`).
pub const TAG_REPORT_SAMPLE_SEQ: u16 = 0x0240;

/// Tag wrapping one [`StreamSample`] as a length-delimited TLV list.
///
/// Repeated once per sample. The repetition is the sample count; there is no
/// separate count field that could disagree with the list.
pub const TAG_REPORT_SAMPLE: u16 = 0x0241;

/// Tag for [`StreamSample::stream_id`] (`u16`).
pub const TAG_SAMPLE_STREAM: u16 = 0x0242;
/// Tag for [`StreamSample::frames`] (`u64`).
pub const TAG_SAMPLE_FRAMES: u16 = 0x0243;
/// Tag for [`StreamSample::bytes`] (`u64`).
pub const TAG_SAMPLE_BYTES: u16 = 0x0244;
/// Tag for [`StreamSample::lost_packets`] (`u64`).
pub const TAG_SAMPLE_LOST: u16 = 0x0245;
/// Tag for [`StreamSample::repaired_packets`] (`u64`).
pub const TAG_SAMPLE_REPAIRED: u16 = 0x0246;
/// Tag for [`StreamSample::queue_delay_us`] (`u32`).
pub const TAG_SAMPLE_QUEUE_DELAY: u16 = 0x0247;
/// Tag for [`StreamSample::rtt_us`] (`u32`).
pub const TAG_SAMPLE_RTT: u16 = 0x0248;
/// Tag for [`StreamSample::path`] (`u8`, a [`PathKind`]).
pub const TAG_SAMPLE_PATH: u16 = 0x0249;
/// Tag for [`StreamSample::decode_fps`] (`u16`).
pub const TAG_SAMPLE_DECODE_FPS: u16 = 0x024A;
/// Tag for [`StreamSample::received_packets`] (`u64`).
///
/// Additive: a sample without it decodes as zero, so an older peer's report
/// still reads.
pub const TAG_SAMPLE_RECEIVED: u16 = 0x024B;
/// Tag for [`StreamSample::longest_burst`] (`u16`).
///
/// Additive: absent decodes as zero.
pub const TAG_SAMPLE_BURST: u16 = 0x024C;
/// Tag for [`StreamSample::unrecoverable_frames`] (`u64`).
///
/// Additive: absent decodes as zero.
pub const TAG_SAMPLE_UNRECOVERABLE: u16 = 0x024D;

/// Which path a stream's packets took to this receiver.
///
/// The numbers are the wire's. `Unknown` is both the named value 3 and what any
/// other byte decodes as: a path this build cannot name must not be reported as
/// a direct path, because that would claim a measurement nobody made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathKind {
    /// Packets arrived directly from the host.
    Direct,
    /// Packets arrived through a relay.
    Relay,
    /// Some packets arrived directly and some through a relay.
    Mixed,
    /// The receiver cannot tell, or reported a path this build does not name.
    Unknown,
}

impl PathKind {
    /// The path byte, as this wire defines it: 0 Direct, 1 Relay, 2 Mixed,
    /// 3 Unknown.
    pub fn to_byte(self) -> u8 {
        match self {
            Self::Direct => 0,
            Self::Relay => 1,
            Self::Mixed => 2,
            Self::Unknown => 3,
        }
    }

    /// The path a byte names; any byte above 3 is [`PathKind::Unknown`].
    ///
    /// Deliberately total: an unnameable path is a measurement the receiver
    /// can still make ("not one of these"), not a reason to refuse a whole
    /// report whose other samples are useful.
    pub fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Direct,
            1 => Self::Relay,
            2 => Self::Mixed,
            _ => Self::Unknown,
        }
    }
}

/// What one stream delivered to the receiver since the stream was assigned.
///
/// Every field is a count or a measured level. None is a target, a limit or a
/// decision: `frames` and `bytes` say what arrived, `lost_packets` and
/// `repaired_packets` say what did not and what FEC rebuilt, `queue_delay_us`
/// and `rtt_us` say how the path behaved, and `decode_fps` says how much the
/// client actually presented.
///
/// `frames` and `bytes` are **cumulative since the stream was assigned**, not
/// per reporting interval. Building a report does not reset them, so a
/// controller that wants a rate between two reports subtracts the earlier
/// sample from the later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamSample {
    /// Which stream these numbers are about. Never zero.
    pub stream_id: StreamId,
    /// Frames delivered for this stream since it was assigned.
    pub frames: u64,
    /// Payload bytes delivered for this stream since it was assigned.
    pub bytes: u64,
    /// Packets the receiver counted as lost since the stream was assigned.
    pub lost_packets: u64,
    /// Lost packets FEC reconstructed since the stream was assigned.
    pub repaired_packets: u64,
    /// Packets actually received for this stream since it was assigned.
    ///
    /// Data packets only: a repair packet carries no frame payload, so it is
    /// not counted as a received packet. Losing only repairs does not lower
    /// this count relative to the data the stream announced.
    pub received_packets: u64,
    /// The longest consecutive run of missing data packet indexes since the
    /// last report, in packets.
    ///
    /// A run is measured within one FEC interval — one frame in one FEC group,
    /// or one unprotected frame — because packet indexes restart for every
    /// group, so the count never spans two intervals. Repair packets are not
    /// counted: they carry no frame data, so losing them is not a run a decoder
    /// waits out, and a group whose data packets were never seen at all leaves
    /// no interval behind to measure. Unlike the cumulative counters, this is
    /// an interval measurement and building a report resets it.
    pub longest_burst: u16,
    /// Frames abandoned because a FEC group could not be completed.
    ///
    /// Cumulative since the stream was assigned. Until client FEC recovery
    /// populates it this is zero; the field is wired so the count has a home
    /// when recovery lands.
    pub unrecoverable_frames: u64,
    /// Measured one-way queue delay, in microseconds.
    pub queue_delay_us: u32,
    /// Measured round-trip time, in microseconds.
    pub rtt_us: u32,
    /// The path these packets took.
    pub path: PathKind,
    /// Frames per second the client decoded and presented.
    pub decode_fps: u16,
}

/// One receiver report: a sample number and one sample per stream.
///
/// At least one sample is required. The sequence number is a report counter,
/// not a timestamp — see the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverReport {
    /// Which sample this is. A number that increases per report, never a
    /// scheduled tick or a wall-clock time.
    pub sample_seq: u64,
    /// The measured streams. Never empty.
    pub samples: Vec<StreamSample>,
}

/// Append one receiver report body.
///
/// Appends a TLV list: `sample_seq`, then one [`TAG_REPORT_SAMPLE`] wrapper per
/// sample. Nothing is appended when the report is refused, so a caller does not
/// have to truncate its buffer back.
///
/// # Errors
///
/// * [`WireError::EmptyReceiverReport`] — no samples.
/// * [`WireError::ZeroStreamId`] — a sample names stream 0.
/// * [`WireError::BodyTooLarge`] — the encoded body would exceed the control
///   message ceiling and could not travel in an envelope.
pub fn encode_receiver_report(out: &mut Vec<u8>, report: &ReceiverReport) -> Result<(), WireError> {
    if report.samples.is_empty() {
        return Err(WireError::EmptyReceiverReport);
    }
    for sample in &report.samples {
        if sample.stream_id == 0 {
            return Err(WireError::ZeroStreamId);
        }
    }

    // Built aside: every check runs before `out` is touched, and the body is
    // measured against the envelope's ceiling as a whole.
    let mut body = Vec::new();
    put_tlv(
        &mut body,
        TAG_REPORT_SAMPLE_SEQ,
        &report.sample_seq.to_le_bytes(),
    );
    for sample in &report.samples {
        put_tlv(&mut body, TAG_REPORT_SAMPLE, &sample_value(sample));
    }
    if body.len() > MAX_CONTROL_BODY {
        return Err(WireError::BodyTooLarge {
            len: body.len(),
            max: MAX_CONTROL_BODY,
        });
    }
    out.extend_from_slice(&body);
    Ok(())
}

/// Read one receiver report body.
///
/// Unknown tags are skipped, so a field a later peer adds is not a reason to
/// refuse the measurement. A sample wrapper this build does not understand is
/// still one sample's worth of body; it is refused only if its own fields are
/// missing or malformed, never for carrying an extra tag.
///
/// # Errors
///
/// * Whatever [`read_tlvs`] reports — the body is a TLV list.
/// * [`WireError::MissingReportField`] — no `sample_seq`, or a sample missing
///   a field.
/// * [`WireError::BadReportFieldLength`] — a fixed-width field of the wrong
///   width.
/// * [`WireError::EmptyReceiverReport`] — no sample wrappers.
/// * [`WireError::ZeroStreamId`] — a sample names stream 0.
pub fn decode_receiver_report(buf: &[u8]) -> Result<ReceiverReport, WireError> {
    let tlvs = read_tlvs(buf)?;
    let sample_seq = u64_field(&tlvs, TAG_REPORT_SAMPLE_SEQ, "sample_seq")?;

    let mut samples = Vec::new();
    for tlv in tlvs.iter().filter(|tlv| tlv.tag == TAG_REPORT_SAMPLE) {
        samples.push(decode_sample(tlv.value)?);
    }
    if samples.is_empty() {
        return Err(WireError::EmptyReceiverReport);
    }

    Ok(ReceiverReport {
        sample_seq,
        samples,
    })
}

/// One sample's value: a TLV list of its own fields.
fn sample_value(sample: &StreamSample) -> Vec<u8> {
    let mut value = Vec::new();
    put_tlv(
        &mut value,
        TAG_SAMPLE_STREAM,
        &sample.stream_id.to_le_bytes(),
    );
    put_tlv(&mut value, TAG_SAMPLE_FRAMES, &sample.frames.to_le_bytes());
    put_tlv(&mut value, TAG_SAMPLE_BYTES, &sample.bytes.to_le_bytes());
    put_tlv(
        &mut value,
        TAG_SAMPLE_LOST,
        &sample.lost_packets.to_le_bytes(),
    );
    put_tlv(
        &mut value,
        TAG_SAMPLE_REPAIRED,
        &sample.repaired_packets.to_le_bytes(),
    );
    put_tlv(
        &mut value,
        TAG_SAMPLE_RECEIVED,
        &sample.received_packets.to_le_bytes(),
    );
    put_tlv(
        &mut value,
        TAG_SAMPLE_BURST,
        &sample.longest_burst.to_le_bytes(),
    );
    put_tlv(
        &mut value,
        TAG_SAMPLE_UNRECOVERABLE,
        &sample.unrecoverable_frames.to_le_bytes(),
    );
    put_tlv(
        &mut value,
        TAG_SAMPLE_QUEUE_DELAY,
        &sample.queue_delay_us.to_le_bytes(),
    );
    put_tlv(&mut value, TAG_SAMPLE_RTT, &sample.rtt_us.to_le_bytes());
    put_tlv(&mut value, TAG_SAMPLE_PATH, &[sample.path.to_byte()]);
    put_tlv(
        &mut value,
        TAG_SAMPLE_DECODE_FPS,
        &sample.decode_fps.to_le_bytes(),
    );
    value
}

/// Read one [`TAG_REPORT_SAMPLE`] wrapper's value.
fn decode_sample(value: &[u8]) -> Result<StreamSample, WireError> {
    let tlvs = read_tlvs(value)?;
    let stream_id = u16_field(&tlvs, TAG_SAMPLE_STREAM, "stream_id")?;
    if stream_id == 0 {
        return Err(WireError::ZeroStreamId);
    }

    Ok(StreamSample {
        stream_id,
        frames: u64_field(&tlvs, TAG_SAMPLE_FRAMES, "frames")?,
        bytes: u64_field(&tlvs, TAG_SAMPLE_BYTES, "bytes")?,
        lost_packets: u64_field(&tlvs, TAG_SAMPLE_LOST, "lost_packets")?,
        repaired_packets: u64_field(&tlvs, TAG_SAMPLE_REPAIRED, "repaired_packets")?,
        // Additive fields: absent means an older sample measured none of
        // these, which is zero, not a reason to refuse the report.
        received_packets: u64_or_zero(&tlvs, TAG_SAMPLE_RECEIVED, "received_packets")?,
        longest_burst: u16_or_zero(&tlvs, TAG_SAMPLE_BURST, "longest_burst")?,
        unrecoverable_frames: u64_or_zero(&tlvs, TAG_SAMPLE_UNRECOVERABLE, "unrecoverable_frames")?,
        queue_delay_us: u32_field(&tlvs, TAG_SAMPLE_QUEUE_DELAY, "queue_delay_us")?,
        rtt_us: u32_field(&tlvs, TAG_SAMPLE_RTT, "rtt_us")?,
        path: PathKind::from_byte(fixed(&tlvs, TAG_SAMPLE_PATH, "path", 1)?[0]),
        decode_fps: u16_field(&tlvs, TAG_SAMPLE_DECODE_FPS, "decode_fps")?,
    })
}

/// The value of a required fixed-width report field.
fn fixed<'a>(
    tlvs: &[Tlv<'a>],
    tag: u16,
    field: &'static str,
    expected: usize,
) -> Result<&'a [u8], WireError> {
    let value = find_tlv(tlvs, tag).ok_or(WireError::MissingReportField { field })?;
    if value.len() != expected {
        return Err(WireError::BadReportFieldLength {
            field,
            len: value.len(),
            expected,
        });
    }
    Ok(value)
}

fn u16_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u16, WireError> {
    let value = fixed(tlvs, tag, field, 2)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn u32_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u32, WireError> {
    let value = fixed(tlvs, tag, field, 4)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn u64_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u64, WireError> {
    let value = fixed(tlvs, tag, field, 8)?;
    Ok(u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]))
}

/// An additive fixed-width field: absent is zero, present must be exact width.
///
/// A wrong-width value is refused rather than read short: a peer that sent
/// four bytes where the field is eight measured something this build cannot
/// interpret, and guessing at its meaning would put an invented number in a
/// report.
fn optional<'a>(
    tlvs: &[Tlv<'a>],
    tag: u16,
    field: &'static str,
    expected: usize,
) -> Result<Option<&'a [u8]>, WireError> {
    let Some(value) = find_tlv(tlvs, tag) else {
        return Ok(None);
    };
    if value.len() != expected {
        return Err(WireError::BadReportFieldLength {
            field,
            len: value.len(),
            expected,
        });
    }
    Ok(Some(value))
}

fn u16_or_zero(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u16, WireError> {
    Ok(match optional(tlvs, tag, field, 2)? {
        Some(value) => u16::from_le_bytes([value[0], value[1]]),
        None => 0,
    })
}

fn u64_or_zero(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u64, WireError> {
    Ok(match optional(tlvs, tag, field, 8)? {
        Some(value) => u64::from_le_bytes([
            value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
        ]),
        None => 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v4::wire::{find_tlv, put_tlv, read_tlvs};

    fn sample(stream_id: StreamId) -> StreamSample {
        StreamSample {
            stream_id,
            frames: 90,
            bytes: 4_500_000,
            lost_packets: 3,
            repaired_packets: 2,
            received_packets: 87,
            longest_burst: 4,
            unrecoverable_frames: 1,
            queue_delay_us: 1_250,
            rtt_us: 18_000,
            path: PathKind::Direct,
            decode_fps: 60,
        }
    }

    fn encoded(report: &ReceiverReport) -> Vec<u8> {
        let mut body = Vec::new();
        encode_receiver_report(&mut body, report).expect("report encodes");
        body
    }

    /// The fields an older build wrote: every required field, none of the
    /// additive ones.
    fn legacy_fields(stream: StreamId) -> Vec<u8> {
        let mut fields = Vec::new();
        put_tlv(&mut fields, TAG_SAMPLE_STREAM, &stream.to_le_bytes());
        put_tlv(&mut fields, TAG_SAMPLE_FRAMES, &90u64.to_le_bytes());
        put_tlv(&mut fields, TAG_SAMPLE_BYTES, &4_500_000u64.to_le_bytes());
        put_tlv(&mut fields, TAG_SAMPLE_LOST, &3u64.to_le_bytes());
        put_tlv(&mut fields, TAG_SAMPLE_REPAIRED, &2u64.to_le_bytes());
        put_tlv(&mut fields, TAG_SAMPLE_QUEUE_DELAY, &1_250u32.to_le_bytes());
        put_tlv(&mut fields, TAG_SAMPLE_RTT, &18_000u32.to_le_bytes());
        put_tlv(&mut fields, TAG_SAMPLE_PATH, &[PathKind::Direct.to_byte()]);
        put_tlv(&mut fields, TAG_SAMPLE_DECODE_FPS, &60u16.to_le_bytes());
        fields
    }

    #[test]
    fn a_receiver_report_round_trips_two_streams() {
        let sent = ReceiverReport {
            sample_seq: 0x0102_0304_0506_0708,
            samples: vec![
                sample(3),
                StreamSample {
                    stream_id: 4,
                    frames: 91,
                    bytes: 4_600_000,
                    lost_packets: 0,
                    repaired_packets: 0,
                    received_packets: 91,
                    longest_burst: 0,
                    unrecoverable_frames: 0,
                    queue_delay_us: 2_000,
                    rtt_us: 21_000,
                    path: PathKind::Relay,
                    decode_fps: 59,
                },
            ],
        };

        let body = encoded(&sent);
        let got = decode_receiver_report(&body).expect("decodes");
        assert_eq!(got, sent, "every sample survives the round trip");
        assert_eq!(
            got.samples.iter().map(|s| s.stream_id).collect::<Vec<_>>(),
            vec![3, 4],
            "sample order is the order they were reported"
        );

        // Every field lives in the report/clock block, including the nested
        // sample fields: a tag outside it is another module's.
        let tlvs = read_tlvs(&body).expect("the report body is a TLV list");
        assert_eq!(tlvs.len(), 3, "sample_seq plus two samples");
        for tlv in &tlvs {
            assert!(
                (0x0240..=0x025F).contains(&tlv.tag),
                "report field {:#06x} is outside the report/clock block",
                tlv.tag
            );
        }
        assert_eq!(
            find_tlv(&tlvs, TAG_REPORT_SAMPLE_SEQ),
            Some(&sent.sample_seq.to_le_bytes()[..]),
            "sample_seq travels as one u64 sample number"
        );

        let mut wrappers = tlvs.iter().filter(|tlv| tlv.tag == TAG_REPORT_SAMPLE);
        let first = wrappers.next().expect("first sample").value;
        let first_fields = read_tlvs(first).expect("a sample is a TLV list");
        for field in &first_fields {
            assert!(
                (0x0240..=0x025F).contains(&field.tag),
                "sample field {:#06x} is outside the report/clock block",
                field.tag
            );
        }
        assert_eq!(
            find_tlv(&first_fields, TAG_SAMPLE_STREAM),
            Some(&3u16.to_le_bytes()[..]),
            "the first sample's stream id"
        );
        assert_eq!(
            find_tlv(&first_fields, TAG_SAMPLE_FRAMES),
            Some(&90u64.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&first_fields, TAG_SAMPLE_RECEIVED),
            Some(&87u64.to_le_bytes()[..]),
            "received_packets travels as its additive u64"
        );
        assert_eq!(
            find_tlv(&first_fields, TAG_SAMPLE_BURST),
            Some(&4u16.to_le_bytes()[..]),
            "longest_burst travels as its additive u16"
        );
        assert_eq!(
            find_tlv(&first_fields, TAG_SAMPLE_UNRECOVERABLE),
            Some(&1u64.to_le_bytes()[..]),
            "unrecoverable_frames travels as its additive u64"
        );
        assert_eq!(
            find_tlv(&first_fields, TAG_SAMPLE_QUEUE_DELAY),
            Some(&1_250u32.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&first_fields, TAG_SAMPLE_PATH),
            Some(&[PathKind::Direct.to_byte()][..])
        );

        // An unknown tag is skipped, not a reason to lose the report.
        let mut with_unknown = body.clone();
        put_tlv(&mut with_unknown, 0x025F, &[0xAA, 0xBB]);
        assert_eq!(
            decode_receiver_report(&with_unknown).expect("an unknown field is skipped"),
            sent
        );
    }

    #[test]
    fn an_older_sample_without_the_additive_fields_decodes_as_zero() {
        // An unknown field is still skipped: tolerance is the same rule for
        // both a field this build added later and one it has never named.
        let mut fields = legacy_fields(3);
        put_tlv(&mut fields, 0x025E, &[0xAA, 0xBB]);

        let mut body = Vec::new();
        put_tlv(&mut body, TAG_REPORT_SAMPLE_SEQ, &9u64.to_le_bytes());
        put_tlv(&mut body, TAG_REPORT_SAMPLE, &fields);

        let got = decode_receiver_report(&body).expect("an older sample still reads");
        let sample = &got.samples[0];
        assert_eq!(sample.frames, 90, "the required fields are unchanged");
        assert_eq!(
            sample.received_packets, 0,
            "an absent received_packets measured nothing, not a refused report"
        );
        assert_eq!(sample.longest_burst, 0, "an absent longest_burst is zero");
        assert_eq!(
            sample.unrecoverable_frames, 0,
            "an absent unrecoverable_frames is zero"
        );
    }

    #[test]
    fn a_malformed_additive_field_is_refused() {
        for (tag, value, field, expected) in [
            (
                TAG_SAMPLE_RECEIVED,
                vec![0u8; 4],
                "received_packets",
                8usize,
            ),
            (TAG_SAMPLE_BURST, vec![0u8; 1], "longest_burst", 2),
            (
                TAG_SAMPLE_UNRECOVERABLE,
                vec![0u8; 4],
                "unrecoverable_frames",
                8,
            ),
        ] {
            let mut fields = legacy_fields(3);
            put_tlv(&mut fields, tag, &value);

            let mut body = Vec::new();
            put_tlv(&mut body, TAG_REPORT_SAMPLE_SEQ, &1u64.to_le_bytes());
            put_tlv(&mut body, TAG_REPORT_SAMPLE, &fields);

            assert_eq!(
                decode_receiver_report(&body),
                Err(WireError::BadReportFieldLength {
                    field,
                    len: value.len(),
                    expected,
                }),
                "a present {field} of the wrong width is refused, not guessed"
            );
        }
    }

    #[test]
    fn a_report_over_the_control_body_limit_is_refused() {
        // Enough samples to pass the 64 KiB control ceiling. A sender must not
        // emit a body its own envelope refuses, and put_tlv must not panic on
        // a wrapper that is still well under the per-TLV limit.
        let report = ReceiverReport {
            sample_seq: 1,
            samples: vec![sample(3); 800],
        };
        let mut out = Vec::new();
        assert!(
            matches!(
                encode_receiver_report(&mut out, &report),
                Err(WireError::BodyTooLarge { len, max })
                    if len > max && max == MAX_CONTROL_BODY
            ),
            "a report past the envelope ceiling is refused"
        );
        assert!(out.is_empty(), "a refused report appends nothing");
    }

    #[test]
    fn a_report_with_no_samples_is_refused() {
        let empty = ReceiverReport {
            sample_seq: 7,
            samples: Vec::new(),
        };

        let mut out = vec![0xAA];
        assert_eq!(
            encode_receiver_report(&mut out, &empty),
            Err(WireError::EmptyReceiverReport),
            "a report with no measurements is not a report"
        );
        assert_eq!(out, vec![0xAA], "a refused report appends nothing");

        // The same emptiness from a peer: a body that carries only the
        // sequence number has nothing to act on.
        let mut body = Vec::new();
        put_tlv(&mut body, TAG_REPORT_SAMPLE_SEQ, &7u64.to_le_bytes());
        assert_eq!(
            decode_receiver_report(&body),
            Err(WireError::EmptyReceiverReport)
        );
    }

    #[test]
    fn a_sample_with_a_zero_stream_id_is_refused() {
        let mut report = ReceiverReport {
            sample_seq: 1,
            samples: vec![sample(3)],
        };
        report.samples[0].stream_id = 0;

        let mut out = Vec::new();
        assert_eq!(
            encode_receiver_report(&mut out, &report),
            Err(WireError::ZeroStreamId),
            "stream 0 names no stream"
        );
        assert!(out.is_empty(), "a refused report appends nothing");

        // And the same zero forged into bytes a peer sent.
        let mut body = encoded(&ReceiverReport {
            sample_seq: 1,
            samples: vec![sample(3)],
        });
        let at = sample_field_offset(&body, TAG_SAMPLE_STREAM);
        body[at..at + 2].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(decode_receiver_report(&body), Err(WireError::ZeroStreamId));
    }

    #[test]
    fn an_unknown_path_kind_decodes_as_unknown() {
        for (byte, expected) in [
            (0u8, PathKind::Direct),
            (1, PathKind::Relay),
            (2, PathKind::Mixed),
            (3, PathKind::Unknown),
            (9, PathKind::Unknown),
            (u8::MAX, PathKind::Unknown),
        ] {
            let mut fields = Vec::new();
            put_tlv(&mut fields, TAG_SAMPLE_STREAM, &3u16.to_le_bytes());
            put_tlv(&mut fields, TAG_SAMPLE_FRAMES, &1u64.to_le_bytes());
            put_tlv(&mut fields, TAG_SAMPLE_BYTES, &1u64.to_le_bytes());
            put_tlv(&mut fields, TAG_SAMPLE_LOST, &0u64.to_le_bytes());
            put_tlv(&mut fields, TAG_SAMPLE_REPAIRED, &0u64.to_le_bytes());
            put_tlv(&mut fields, TAG_SAMPLE_QUEUE_DELAY, &0u32.to_le_bytes());
            put_tlv(&mut fields, TAG_SAMPLE_RTT, &0u32.to_le_bytes());
            put_tlv(&mut fields, TAG_SAMPLE_PATH, &[byte]);
            put_tlv(&mut fields, TAG_SAMPLE_DECODE_FPS, &60u16.to_le_bytes());

            let mut body = Vec::new();
            put_tlv(&mut body, TAG_REPORT_SAMPLE_SEQ, &1u64.to_le_bytes());
            put_tlv(&mut body, TAG_REPORT_SAMPLE, &fields);

            let got = decode_receiver_report(&body).expect("decodes");
            assert_eq!(
                got.samples[0].path, expected,
                "path byte {byte} decodes as {expected:?}"
            );
            assert_eq!(
                PathKind::from_byte(byte).to_byte(),
                expected.to_byte(),
                "a path kind re-encodes as its named value"
            );
        }
    }

    #[test]
    fn a_malformed_report_field_is_refused() {
        // A report without its sample number.
        let mut fields = Vec::new();
        put_tlv(&mut fields, TAG_SAMPLE_STREAM, &3u16.to_le_bytes());
        let mut body = Vec::new();
        put_tlv(&mut body, TAG_REPORT_SAMPLE, &fields);
        assert_eq!(
            decode_receiver_report(&body),
            Err(WireError::MissingReportField {
                field: "sample_seq"
            })
        );

        // A sample without a field it cannot guess.
        let mut body = Vec::new();
        put_tlv(&mut body, TAG_REPORT_SAMPLE_SEQ, &1u64.to_le_bytes());
        put_tlv(&mut body, TAG_REPORT_SAMPLE, &fields);
        assert_eq!(
            decode_receiver_report(&body),
            Err(WireError::MissingReportField { field: "frames" })
        );

        // A fixed-width field of the wrong width is named, not read short.
        let mut short = Vec::new();
        put_tlv(&mut short, TAG_SAMPLE_STREAM, &3u16.to_le_bytes());
        put_tlv(&mut short, TAG_SAMPLE_FRAMES, &1u64.to_le_bytes());
        put_tlv(&mut short, TAG_SAMPLE_BYTES, &1u64.to_le_bytes());
        put_tlv(&mut short, TAG_SAMPLE_LOST, &0u64.to_le_bytes());
        put_tlv(&mut short, TAG_SAMPLE_REPAIRED, &0u64.to_le_bytes());
        put_tlv(&mut short, TAG_SAMPLE_QUEUE_DELAY, &0u32.to_le_bytes());
        put_tlv(&mut short, TAG_SAMPLE_RTT, &[0, 0]);
        put_tlv(&mut short, TAG_SAMPLE_PATH, &[0]);
        put_tlv(&mut short, TAG_SAMPLE_DECODE_FPS, &60u16.to_le_bytes());
        let mut body = Vec::new();
        put_tlv(&mut body, TAG_REPORT_SAMPLE_SEQ, &1u64.to_le_bytes());
        put_tlv(&mut body, TAG_REPORT_SAMPLE, &short);
        assert_eq!(
            decode_receiver_report(&body),
            Err(WireError::BadReportFieldLength {
                field: "rtt_us",
                len: 2,
                expected: 4,
            })
        );
    }

    /// The offset of a nested sample field's value, for forging one byte range.
    fn sample_field_offset(body: &[u8], tag: u16) -> usize {
        let tlvs = read_tlvs(body).expect("TLV list");
        let wrapper = tlvs
            .iter()
            .find(|tlv| tlv.tag == TAG_REPORT_SAMPLE)
            .expect("a sample wrapper");
        let base = wrapper.value.as_ptr() as usize - body.as_ptr() as usize;
        let mut pos = 0;
        while pos + 4 <= wrapper.value.len() {
            let found = u16::from_le_bytes([wrapper.value[pos], wrapper.value[pos + 1]]);
            let len = u16::from_le_bytes([wrapper.value[pos + 2], wrapper.value[pos + 3]]) as usize;
            if found == tag {
                return base + pos + 4;
            }
            pos += 4 + len;
        }
        panic!("tag {tag:#06x} is not in the sample");
    }
}
