//! Deterministic replay: feed an Annex-B elementary stream into the decode path.
//!
//! This exists because a live stream is not a repeatable input, and Lane B item
//! 2 is a parameter sweep — see decision 0038's 2026-08-28 amend. The recording
//! session that produces a corpus is asset production, done once by a human; the
//! measurement is everything downstream of the resulting file, and *that* has to
//! be re-runnable by anyone.
//!
//! The wire format is already Annex-B (the decoders call `parse_annex_b` and
//! iterate NAL units), so a `.h264` file from
//! `ffmpeg -c:v copy -bsf:v h264_mp4toannexb` is the same kind of bytes the
//! network delivers. No transcode, no container parsing.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use nesrecon::VideoCodec;
use tokio::sync::mpsc;

/// How fast to hand access units to the decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// Real time, at this many frames per second. What a live session looks
    /// like, and the only mode in which a latency number means anything.
    Realtime(u32),
    /// One access unit at a time, waiting for the renderer to consume each frame
    /// before sending the next.
    ///
    /// **This is the mode a measurement runs in.** The render loop takes frames
    /// newest-wins (`frame_rx.take()`), so anything faster than lockstep drops
    /// frames silently — and a dumped frame set with holes in it cannot be
    /// aligned against a reference, which makes the metric uncomputable rather
    /// than merely noisy.
    Lockstep,
}

/// Split an Annex-B stream into access units — one picture each.
///
/// The rule: accumulate NAL units, and start a new access unit when a NAL
/// arrives that *begins a picture*. Parameter sets and SEI ahead of a picture
/// therefore travel with it, which is what the decoders expect.
///
/// "Begins a picture" is not the same as "is a slice", and the difference is not
/// academic: x264 at `ultrafast` emits **eight slices per frame**, so a rule
/// that starts a new unit at every coded slice produces eight times too many
/// units and silently misaligns every downstream frame index. See
/// [`starts_new_picture`].
///
/// **Assumes one coded picture per access unit and no frame reordering**, which
/// holds for the low-latency streams we ship and must ship (`tune=zerolatency`,
/// no B-frames). A corpus encoded with B-frames breaks the 1:1 mapping from
/// access unit to output frame that lockstep pacing relies on — encode the
/// corpus accordingly, and this is the reason why.
pub fn split_access_units(data: &[u8], codec: VideoCodec) -> Vec<Vec<u8>> {
    let mut units: Vec<Vec<u8>> = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut current_has_vcl = false;

    for (start, hdr_len) in nal_offsets(data) {
        let end = next_start_code(data, start + hdr_len).unwrap_or(data.len());
        let nal = &data[start..end];
        let payload = &data[start + hdr_len..end];
        let starts_pic = starts_new_picture(payload, codec);
        let is_vcl = is_vcl_nal(payload, codec);

        if starts_pic && current_has_vcl {
            units.push(std::mem::take(&mut current));
            current_has_vcl = false;
        }
        current.extend_from_slice(nal);
        current_has_vcl |= is_vcl;
    }
    if !current.is_empty() {
        units.push(current);
    }
    units
}

/// Offsets of every start code, paired with its length (3 or 4 bytes).
fn nal_offsets(data: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                out.push((i, 3));
                i += 3;
                continue;
            }
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                out.push((i, 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn next_start_code(data: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && (data[i + 2] == 1 || data[i + 2] == 0) {
            // A 0,0,0 run only counts if it is followed by 1.
            if data[i + 2] == 1 {
                return Some(i);
            }
            if i + 4 <= data.len() && data[i + 3] == 1 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Is this NAL a coded slice of a picture?
///
/// H.264: `nal_unit_type` is the low 5 bits of the first header byte; 1 is a
/// non-IDR slice, 5 is an IDR slice.
/// H.265: the type is bits 1..6 of the first byte, and VCL types are 0..=31.
fn is_vcl_nal(bytes: &[u8], codec: VideoCodec) -> bool {
    let Some(&b0) = bytes.first() else {
        return false;
    };
    match codec {
        VideoCodec::H264 => matches!(b0 & 0x1f, 1 | 5),
        VideoCodec::H265 => ((b0 >> 1) & 0x3f) <= 31,
        // AV1 does not use Annex-B start codes; a file source for it needs an
        // OBU or IVF reader instead. Refused at load rather than mis-split here.
        VideoCodec::AV1 => false,
        // Not a file format at all: PyroWave only exists on the wire.
        VideoCodec::PyroWave => false,
    }
}

/// Does this NAL begin a new coded picture?
///
/// A picture may be carried by several slices, so the boundary is the *first*
/// slice of a picture, not any slice.
///
/// **H.264.** `slice_header()` opens with `first_mb_in_slice`, an Exp-Golomb
/// `ue(v)`. A `ue(v)` is zero exactly when its leading bit is 1, so the whole
/// test is the top bit of the first payload byte — no bitstream reader needed.
/// Emulation-prevention bytes cannot affect that byte, since `0x03` is only
/// inserted after two zero bytes.
///
/// **H.265.** After the two-byte header, `first_slice_segment_in_pic_flag` is a
/// single `u(1)` — the same top bit.
fn starts_new_picture(payload: &[u8], codec: VideoCodec) -> bool {
    if !is_vcl_nal(payload, codec) {
        return false;
    }
    let hdr = match codec {
        VideoCodec::H264 => 1,
        VideoCodec::H265 => 2,
        VideoCodec::AV1 | VideoCodec::PyroWave => return false,
    };
    payload.get(hdr).is_some_and(|b| b & 0x80 != 0)
}

/// Read one Exp-Golomb `ue(v)` starting at bit offset `bit`, advancing it.
///
/// `None` if it runs off the end of the slice or the prefix is implausibly long,
/// which for a slice header means these are not the bytes we think they are.
/// Emulation-prevention bytes are not unescaped: the fields read here sit in the
/// first few bytes of a slice header, where `00 00 03` cannot occur.
fn read_ue_v(bytes: &[u8], bit: &mut usize) -> Option<u32> {
    let get =
        |i: usize| -> Option<u32> { bytes.get(i / 8).map(|b| u32::from((b >> (7 - i % 8)) & 1)) };

    let mut leading = 0u32;
    while get(*bit)? == 0 {
        leading += 1;
        *bit += 1;
        if leading > 31 {
            return None;
        }
    }
    *bit += 1; // the terminating 1

    let mut suffix = 0u32;
    for _ in 0..leading {
        suffix = (suffix << 1) | get(*bit)?;
        *bit += 1;
    }
    Some((1u32 << leading) - 1 + suffix)
}

/// Whether an H.264 stream contains B-slices.
///
/// Worth a dedicated check, because a stream that has them produces a dump that
/// passes every other test and is wrong. The decode path emits frames in
/// **decode order** and does not reorder to presentation order, so a B-pyramid
/// stream arrives as 0, 4, 2, 1, 3: the right count, contiguous ordinals, every
/// frame present exactly once, and every frame compared against the wrong
/// reference. It reads as a uniform ~6 dB quality loss, which is
/// indistinguishable from a filter that is simply worse.
///
/// `slice_type` is the second `ue(v)` in the slice header, right after
/// `first_mb_in_slice`. B is 1 or 6.
fn has_b_slices(units: &[Vec<u8>], codec: VideoCodec) -> bool {
    if codec != VideoCodec::H264 {
        return false;
    }
    for unit in units {
        // `nal_offsets` reports (start-code position, start-code length); the
        // payload runs from the end of one start code to the start of the next.
        let marks = nal_offsets(unit);
        for (i, &(pos, len)) in marks.iter().enumerate() {
            let from = pos + len;
            let to = marks.get(i + 1).map_or(unit.len(), |&(next, _)| next);
            let payload = &unit[from..to];
            if !is_vcl_nal(payload, codec) {
                continue;
            }
            let body = &payload[1..];
            let mut bit = 0usize;
            if read_ue_v(body, &mut bit).is_none() {
                continue; // first_mb_in_slice
            }
            if let Some(slice_type) = read_ue_v(body, &mut bit) {
                if slice_type == 1 || slice_type == 6 {
                    return true;
                }
            }
        }
    }
    false
}

pub struct FileSource {
    stop: Arc<AtomicBool>,
    /// Access units handed to the decoder so far.
    pub sent: Arc<AtomicU64>,
    pub total: u64,
    _join: tokio::task::JoinHandle<()>,
}

impl FileSource {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Read a file, split it, and feed it to the decoder on `tx`.
///
/// `Pacing::Lockstep` holds the pipeline at one frame in flight, which needs
/// three numbers rather than one: `rendered` (frames the renderer put on the
/// screen), `units_consumed` (access units the decoder has finished with) and
/// `frame_counts` (frames the hand-off published and dropped). See the wait in
/// the loop below for why one is not enough.
pub fn spawn_file_source(
    path: &Path,
    codec: VideoCodec,
    pacing: Pacing,
    looping: bool,
    tx: mpsc::Sender<(Vec<u8>, VideoCodec)>,
    rendered: Arc<AtomicU64>,
    units_consumed: Arc<AtomicU64>,
    frame_counts: Arc<nesrecon::FrameCounts>,
) -> Result<FileSource> {
    if codec == VideoCodec::AV1 {
        bail!(
            "AV1 file input is not supported: AV1 has no Annex-B start codes, so \
             it needs an OBU/IVF reader. Use H.264 or H.265 for the corpus."
        );
    }

    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let units = split_access_units(&data, codec);
    if has_b_slices(&units, codec) {
        tracing::error!(
            "{} contains B-slices. The decode path emits frames in DECODE order and does not \
             reorder to presentation order, so the frames will come out scrambled — a B-pyramid \
             stream arrives as 0, 4, 2, 1, 3. The count will be right and the ordinals \
             contiguous, so nothing downstream will notice; the numbers will just be about 6 dB \
             worse than the truth. Re-encode with -bf 0 (which is also what a low-latency \
             encoder emits, so it is the more faithful test).",
            path.display()
        );
    }
    if units.is_empty() {
        bail!(
            "{} contained no Annex-B access units — is it a raw elementary \
             stream? Convert with: ffmpeg -i in.mp4 -c:v copy -bsf:v \
             h264_mp4toannexb out.h264",
            path.display()
        );
    }

    let total = units.len() as u64;

    tracing::info!(
        "file source: {} — {} access units, {} bytes, {:?}, {:?}",
        path.display(),
        total,
        data.len(),
        codec,
        pacing
    );

    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    let sent = Arc::new(AtomicU64::new(0));
    let sent_c = sent.clone();

    let join = tokio::spawn(async move {
        let frame_interval = match pacing {
            Pacing::Realtime(fps) => {
                Some(std::time::Duration::from_secs_f64(1.0 / fps.max(1) as f64))
            }
            Pacing::Lockstep => None,
        };
        let mut next_at = tokio::time::Instant::now();

        loop {
            for unit in &units {
                if stop_c.load(Ordering::Relaxed) {
                    return;
                }

                if let Some(iv) = frame_interval {
                    next_at += iv;
                    tokio::time::sleep_until(next_at).await;
                } else {
                    // Lockstep: do not get ahead of the renderer. Without this
                    // the newest-wins hand-off drops frames and the dump has
                    // holes in it.
                    //
                    // The wait is for the pipeline to go quiet: every unit sent
                    // has been decoded, and every frame that produced has
                    // reached the screen or been accounted for as dropped.
                    //
                    // It used to be `rendered >= sent`, which is not the same
                    // thing and is not reachable. A decoder holds frames — this
                    // one holds four — so the renderer can never have shown as
                    // many frames as there are units fed in, and the wait
                    // expired on every single unit before sending anyway. The
                    // run took two seconds a frame and blamed the stream for it.
                    //
                    // Comparing `rendered` against what the decoder actually
                    // *published* is reachable, because the frames still inside
                    // the decoder are not counted on either side.
                    let deadline =
                        tokio::time::Instant::now() + std::time::Duration::from_millis(2000);
                    loop {
                        let sent = sent_c.load(Ordering::Relaxed);
                        let consumed = units_consumed.load(Ordering::Relaxed);
                        let decoded = frame_counts.decoded();
                        let dropped = frame_counts.dropped();
                        let shown = rendered.load(Ordering::Relaxed);

                        if consumed >= sent && shown + dropped >= decoded {
                            break;
                        }
                        if stop_c.load(Ordering::Relaxed) {
                            return;
                        }
                        if tokio::time::Instant::now() > deadline {
                            // Reaching here means the pipeline will not settle:
                            // a unit the decoder never finished, or a frame
                            // neither shown nor recorded as dropped. Both make
                            // the dump unalignable, which is worth saying once
                            // per occurrence rather than hanging.
                            tracing::warn!(
                                "lockstep: pipeline did not settle after 2s — \
                                 {sent} units sent, {consumed} decoded, \
                                 {decoded} frames published, {shown} shown, \
                                 {dropped} dropped; a dump from this run will \
                                 not align against a reference"
                            );
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_micros(200)).await;
                    }
                }

                if tx.send((unit.clone(), codec)).await.is_err() {
                    return;
                }
                sent_c.fetch_add(1, Ordering::SeqCst);
            }

            if !looping {
                tracing::info!("file source: end of stream after {} units", total);
                return;
            }
        }
    });

    Ok(FileSource {
        stop,
        sent,
        total,
        _join: join,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(nals: &[&[u8]]) -> Vec<u8> {
        let mut v = Vec::new();
        for n in nals {
            v.extend_from_slice(&[0, 0, 0, 1]);
            v.extend_from_slice(n);
        }
        v
    }

    /// A slice payload byte with the top bit set means `first_mb_in_slice == 0`,
    /// i.e. this slice starts a picture. `0x00` means it continues one.
    const FIRST: u8 = 0x88;
    const CONT: u8 = 0x08;

    #[test]
    fn splits_h264_on_picture_boundaries() {
        // SPS(7), PPS(8), IDR(5) | non-IDR(1) | non-IDR(1)
        let data = au(&[
            &[0x67, 0xaa],
            &[0x68, 0xbb],
            &[0x65, FIRST],
            &[0x41, FIRST],
            &[0x41, FIRST],
        ]);
        let units = split_access_units(&data, VideoCodec::H264);
        assert_eq!(units.len(), 3, "one unit per coded picture");
        // Parameter sets travel with the picture they precede.
        assert!(units[0].len() > units[1].len());
    }

    /// The case that a real encoder produces and a naive splitter gets wrong:
    /// x264 at `ultrafast` emits eight slices per frame. Only the first starts a
    /// picture, so two frames of four slices each must yield two units, not
    /// eight.
    #[test]
    fn multi_slice_pictures_are_one_unit_each() {
        let data = au(&[
            &[0x65, FIRST],
            &[0x65, CONT],
            &[0x65, CONT],
            &[0x65, CONT],
            &[0x41, FIRST],
            &[0x41, CONT],
            &[0x41, CONT],
            &[0x41, CONT],
        ]);
        let units = split_access_units(&data, VideoCodec::H264);
        assert_eq!(units.len(), 2, "slices of one picture stay together");
    }

    #[test]
    fn handles_three_byte_start_codes() {
        let mut data = vec![0, 0, 1, 0x65, FIRST];
        data.extend_from_slice(&[0, 0, 1, 0x41, FIRST]);
        assert_eq!(split_access_units(&data, VideoCodec::H264).len(), 2);
    }

    #[test]
    fn empty_input_yields_nothing() {
        assert!(split_access_units(&[], VideoCodec::H264).is_empty());
    }

    /// Split a real bitstream and check the unit count against what the encoder
    /// produced. This is the check that matters — the synthetic cases above only
    /// prove the state machine, not that it agrees with ffmpeg.
    ///
    /// Point `NESVIDEO_TEST_H264` at an Annex-B file and
    /// `NESVIDEO_TEST_FRAMES` at its frame count (from `ffprobe -count_frames`):
    ///
    ///   ffmpeg -f lavfi -i testsrc2=size=960x540:rate=60:duration=3 \
    ///     -c:v libx264 -tune zerolatency -bf 0 -f h264 fix.h264
    #[test]
    fn agrees_with_the_encoder_on_a_real_stream() {
        let Ok(path) = std::env::var("NESVIDEO_TEST_H264") else {
            eprintln!("skipped: set NESVIDEO_TEST_H264 to run");
            return;
        };
        let expect: usize = std::env::var("NESVIDEO_TEST_FRAMES")
            .expect("NESVIDEO_TEST_FRAMES must be set alongside NESVIDEO_TEST_H264")
            .parse()
            .unwrap();
        let data = std::fs::read(&path).unwrap();
        let units = split_access_units(&data, VideoCodec::H264);
        assert_eq!(
            units.len(),
            expect,
            "one access unit per coded picture; a mismatch means lockstep pacing \
             cannot map units to frames on this stream"
        );
        // Every unit must start with a start code, or the decoder will reject it.
        for (i, u) in units.iter().enumerate() {
            assert!(
                u.starts_with(&[0, 0, 0, 1]) || u.starts_with(&[0, 0, 1]),
                "unit {i} does not begin with a start code"
            );
        }
        // Reassembling every unit must reproduce the file byte for byte: no
        // bytes invented, none dropped.
        let rejoined: Vec<u8> = units.concat();
        assert_eq!(rejoined, data, "splitting is not lossless");
    }

    #[test]
    fn hevc_vcl_detection() {
        // HEVC: type = (b0 >> 1) & 0x3f. 0x26 -> 19 (IDR_W_RADL), VCL.
        // 0x40 -> 32 (VPS), non-VCL.
        assert!(is_vcl_nal(&[0x26], VideoCodec::H265));
        assert!(!is_vcl_nal(&[0x40], VideoCodec::H265));
    }

    #[test]
    fn exp_golomb_matches_the_table() {
        // ue(v) from H.264 9.1: 1->0, 010->1, 011->2, 00100->3, ... 000010000->15
        let cases: &[(&[u8], u32)] = &[
            (&[0b1000_0000], 0),
            (&[0b0100_0000], 1),
            (&[0b0110_0000], 2),
            (&[0b0010_0000], 3),
            (&[0b0010_1000], 4),
            (&[0b0011_0000], 5),
            (&[0b0011_1000], 6),
            (&[0b0001_0000], 7),
            (&[0b0000_1000, 0b0000_0000], 15),
            (&[0b0000_1111, 0b1000_0000], 30),
        ];
        for (bytes, want) in cases {
            let mut bit = 0;
            assert_eq!(read_ue_v(bytes, &mut bit), Some(*want), "bytes {bytes:?}");
        }
    }

    #[test]
    fn exp_golomb_reads_a_sequence_and_refuses_a_runaway() {
        // 1 then 010 then 011: 0, 1, 2.
        let bytes = [0b1010_0110];
        let mut bit = 0;
        assert_eq!(read_ue_v(&bytes, &mut bit), Some(0));
        assert_eq!(read_ue_v(&bytes, &mut bit), Some(1));
        assert_eq!(read_ue_v(&bytes, &mut bit), Some(2));

        let mut bit = 0;
        assert_eq!(read_ue_v(&[0, 0, 0, 0, 0, 0], &mut bit), None, "all zeros");
        let mut bit = 0;
        assert_eq!(read_ue_v(&[], &mut bit), None, "empty");
    }

    #[test]
    fn b_slices_are_detected_and_i_and_p_are_not() {
        // A minimal H.264 non-IDR NAL: header byte, then first_mb_in_slice = 0
        // ('1') followed by slice_type as ue(v).
        //   slice_type 0 (P)  = '1'      -> 0b1100_0000
        //   slice_type 1 (B)  = '010'    -> 0b1010_0000
        //   slice_type 2 (I)  = '011'    -> 0b1011_0000
        //   slice_type 6 (B)  = '0011_1' -> 0b1001_1100
        let unit = |body: u8| vec![0, 0, 0, 1, 0x21, body];
        let h = VideoCodec::H264;
        assert!(!has_b_slices(&[unit(0b1100_0000)], h), "P");
        assert!(has_b_slices(&[unit(0b1010_0000)], h), "B (slice_type 1)");
        assert!(!has_b_slices(&[unit(0b1011_0000)], h), "I");
        assert!(has_b_slices(&[unit(0b1001_1100)], h), "B (slice_type 6)");
        // One B anywhere in the run is enough.
        assert!(has_b_slices(
            &[unit(0b1100_0000), unit(0b1011_0000), unit(0b1010_0000)],
            h
        ));
    }

    /// Reads the same two fixtures the splitter test uses, when they are set.
    /// `NESVIDEO_TEST_H264` must have B-frames and `NESVIDEO_TEST_H264_NOB`
    /// must not, so the detector is checked against a real encoder rather than
    /// against bytes this test wrote.
    #[test]
    fn agrees_with_the_encoder_about_b_frames() {
        let (Ok(with_b), Ok(without_b)) = (
            std::env::var("NESVIDEO_TEST_H264"),
            std::env::var("NESVIDEO_TEST_H264_NOB"),
        ) else {
            eprintln!("skipped: set NESVIDEO_TEST_H264 and NESVIDEO_TEST_H264_NOB");
            return;
        };
        for (path, expect) in [(with_b, true), (without_b, false)] {
            let data = std::fs::read(&path).expect("fixture");
            let units = split_access_units(&data, VideoCodec::H264);
            assert_eq!(
                has_b_slices(&units, VideoCodec::H264),
                expect,
                "{path} — expected B-slices: {expect}"
            );
        }
    }
}
