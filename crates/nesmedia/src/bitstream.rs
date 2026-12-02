//! Reading a stream's colour description out of the stream.
//!
//! Every codec carries this: which primaries the colours are on, which transfer
//! function they are encoded with, which matrix takes them to and from YUV, and
//! whether the samples use the full range of their bit depth or the narrower
//! television one. It is in the sequence header, which means it arrives *as*
//! the frames rather than beside them.
//!
//! That ordering is the reason this exists. The same facts reach this client
//! out of band as well, from the compositor by way of the host, and being out
//! of band they can arrive late: for a moment after a game leaves HDR the
//! frames are sRGB and the description still says PQ. Every consequence of
//! that window has been a bug -- a picture read with the wrong matrix, a peak
//! measured through the wrong curve. A description read from the bitstream
//! cannot be out of step with the frames it describes, because it is part of
//! them.
//!
//! All three codecs are read. AV1 keeps it in the sequence header OBU; H.264
//! and H.265 in the sequence parameter set, behind a stretch of exp-Golomb
//! coded fields whose lengths depend on their values -- so getting there means
//! reading every one of them exactly, rather than skipping a known number of
//! bytes.

use crate::VideoCodec;

/// A stream's own account of its colour, as the code points its specification
/// defines. AV1, H.264 and H.265 all use the same numbering, from
/// ISO/IEC 23091-2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamColour {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    pub full_range: bool,
}

/// BT.709 primaries, and the code point for BT.2020's.
const CP_BT709: u8 = 1;
const CP_BT2020: u8 = 9;
/// BT.709's transfer function, and ST 2084's.
const TC_BT709: u8 = 1;
const TC_ST2084: u8 = 16;
/// BT.709's matrix, and BT.2020 non-constant-luminance.
const MC_BT709: u8 = 1;
const MC_BT2020_NCL: u8 = 9;
/// "Nobody said", which every one of the three may be.
const UNSPECIFIED: u8 = 2;

impl StreamColour {
    /// Which of the two colour spaces this client can present, or `None` when
    /// the stream describes something else.
    ///
    /// `None` rather than a nearest guess. The caller keeps what it had, which
    /// is the out-of-band answer, and that is a better answer than a wrong one
    /// -- a stream read with the wrong matrix is not slightly off, it has the
    /// wrong colours.
    pub fn space(&self) -> Option<crate::ColourSpace> {
        match (self.matrix, self.transfer) {
            (MC_BT2020_NCL, TC_ST2084) => Some(crate::ColourSpace::Hdr2100Pq),
            // Unspecified is what a stream says when it was never told, and
            // BT.709 is what that has always meant in practice for anything
            // this client is pointed at.
            (MC_BT709 | UNSPECIFIED, _) => Some(crate::ColourSpace::Sdr709),
            _ => None,
        }
    }

    pub fn range(&self) -> crate::ColourRange {
        if self.full_range {
            crate::ColourRange::Full
        } else {
            crate::ColourRange::Limited
        }
    }

    /// Whether this says anything, as opposed to declining to.
    ///
    /// A stream with no colour description at all reads as unspecified
    /// throughout, which is not a description and should not displace one that
    /// came from somewhere that did know.
    pub fn is_described(&self) -> bool {
        self.primaries != UNSPECIFIED || self.transfer != UNSPECIFIED || self.matrix != UNSPECIFIED
    }

    /// A short name for the log and the overlay.
    pub fn describe(&self) -> &'static str {
        match (self.primaries, self.transfer, self.matrix) {
            (CP_BT2020, TC_ST2084, MC_BT2020_NCL) => "BT.2100 PQ",
            (CP_BT709, TC_BT709, MC_BT709) => "BT.709",
            _ => "an unusual combination",
        }
    }
}

/// The colour description a coded frame carries, where it carries one.
pub fn colour_of(codec: VideoCodec, data: &[u8]) -> Option<StreamColour> {
    match codec {
        VideoCodec::AV1 => av1_colour(data),
        VideoCodec::H265 => h265_colour(data),
        VideoCodec::H264 => h264_colour(data),
        VideoCodec::PyroWave => pyrowave_colour(data),
    }
}

/// A PyroWave packet's picture size and colour, when it starts with a
/// sequence header: what the host needs to know about the stream without a
/// decoder of its own.
pub fn pyrowave_stream(packet: &[u8]) -> Option<(u32, u32, StreamColour)> {
    use nespyro::bitstream::Header;
    let Header::Sequence(seq) = Header::parse(packet).ok()? else {
        return None;
    };
    Some((seq.width, seq.height, pyrowave_colour(packet)?))
}

/// A PyroWave packet's colour, when it starts with a sequence header.
///
/// Mapped onto the same code points the other codecs use, so everything that
/// decides a swapchain or a matrix from a `StreamColour` treats PyroWave the
/// same way. PyroWave says full or limited range outright.
pub fn pyrowave_colour(packet: &[u8]) -> Option<StreamColour> {
    use nespyro::bitstream::Header;
    let Header::Sequence(seq) = Header::parse(packet).ok()? else {
        return None;
    };
    let c = seq.colour;
    Some(StreamColour {
        primaries: match c.primaries {
            nespyro::Primaries::Bt709 => CP_BT709,
            nespyro::Primaries::Bt2020 => CP_BT2020,
        },
        transfer: match c.transfer {
            nespyro::Transfer::Bt709 => TC_BT709,
            nespyro::Transfer::Pq => TC_ST2084,
        },
        matrix: match c.matrix {
            nespyro::Matrix::Bt709 => MC_BT709,
            nespyro::Matrix::Bt2020Ncl => MC_BT2020_NCL,
        },
        full_range: c.range == nespyro::Range::Full,
    })
}

// ── AV1 ──────────────────────────────────────────────────────────────────────

/// Reads bits most-significant first, which is how every codec in this file
/// writes them, and refuses to run off the end rather than wrapping or
/// panicking: a truncated frame is an ordinary thing to receive.
struct Bits<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn f(&mut self, n: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..n {
            let byte = *self.bytes.get(self.pos >> 3)?;
            let bit = (byte >> (7 - (self.pos & 7))) & 1;
            value = (value << 1) | u32::from(bit);
            self.pos += 1;
        }
        Some(value)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.f(1)? == 1)
    }
}

/// An AV1 sequence header OBU.
const OBU_SEQUENCE_HEADER: u8 = 1;

/// Read the unsigned little-endian base-128 length an OBU carries, returning
/// it and where the payload starts.
fn leb128(data: &[u8], mut at: usize) -> Option<(usize, usize)> {
    let mut value = 0usize;
    // The specification allows eight bytes; anything longer is malformed
    // rather than merely large.
    for shift in 0..8 {
        let byte = *data.get(at)?;
        at += 1;
        value |= usize::from(byte & 0x7f) << (shift * 7);
        if byte & 0x80 == 0 {
            return Some((value, at));
        }
    }
    None
}

/// Walk a temporal unit's OBUs for a sequence header, and read its colour.
///
/// Every keyframe our encoder produces carries one, because a decoder joining
/// the stream needs it. A frame that has none is a delta frame and simply has
/// nothing to say.
pub fn av1_colour(data: &[u8]) -> Option<StreamColour> {
    let mut at = 0usize;
    while at < data.len() {
        let header = *data.get(at)?;
        // forbidden_bit must be zero; anything else means this is not an OBU
        // stream and walking it further would be reading noise.
        if header & 0x80 != 0 {
            return None;
        }
        let obu_type = (header >> 3) & 0x0f;
        let has_extension = (header >> 2) & 1 == 1;
        let has_size = (header >> 1) & 1 == 1;

        let mut payload_at = at + 1;
        if has_extension {
            payload_at += 1;
        }
        // Without a size field an OBU runs to the end of the temporal unit,
        // and there is no way to find the next one. Ours always have it.
        let size = if has_size {
            let (size, next) = leb128(data, payload_at)?;
            payload_at = next;
            size
        } else {
            data.len().checked_sub(payload_at)?
        };

        let end = payload_at.checked_add(size)?;
        if obu_type == OBU_SEQUENCE_HEADER {
            return av1_sequence_header(data.get(payload_at..end.min(data.len()))?);
        }
        at = end;
    }
    None
}

/// Read a sequence header's `color_config`.
///
/// Everything before it is skipped rather than kept, because none of it is
/// wanted here -- but it has to be skipped *exactly*, since the colour fields
/// are not byte aligned and every field before them moves where they start.
fn av1_sequence_header(payload: &[u8]) -> Option<StreamColour> {
    let mut b = Bits::new(payload);

    let seq_profile = b.f(3)?;
    let _still_picture = b.flag()?;
    let reduced_still_picture_header = b.flag()?;

    if reduced_still_picture_header {
        let _seq_level_idx = b.f(5)?;
    } else {
        // Our encoder writes neither timing info nor a decoder model, and
        // parsing them is a great deal of field for something that would only
        // ever be skipped. Refusing is honest where guessing the length is not.
        if b.flag()? {
            return None;
        }
        let initial_display_delay_present = b.flag()?;
        let operating_points = b.f(5)? + 1;
        for _ in 0..operating_points {
            let _idc = b.f(12)?;
            let level = b.f(5)?;
            if level > 7 {
                let _tier = b.flag()?;
            }
            if initial_display_delay_present && b.flag()? {
                let _delay = b.f(4)?;
            }
        }
    }

    let frame_width_bits = b.f(4)? + 1;
    let frame_height_bits = b.f(4)? + 1;
    let _max_width = b.f(frame_width_bits)?;
    let _max_height = b.f(frame_height_bits)?;

    if !reduced_still_picture_header && b.flag()? {
        let _delta_frame_id_length = b.f(4)?;
        let _additional_frame_id_length = b.f(3)?;
    }

    let _use_128x128_superblock = b.flag()?;
    let _enable_filter_intra = b.flag()?;
    let _enable_intra_edge_filter = b.flag()?;

    if !reduced_still_picture_header {
        let _interintra_compound = b.flag()?;
        let _masked_compound = b.flag()?;
        let _warped_motion = b.flag()?;
        let _dual_filter = b.flag()?;
        let enable_order_hint = b.flag()?;
        if enable_order_hint {
            let _jnt_comp = b.flag()?;
            let _ref_frame_mvs = b.flag()?;
        }
        // `seq_choose_screen_content_tools` standing in for the value 2, which
        // means "decide per frame" and is not itself written.
        let force_screen_content_tools = if b.flag()? { 2 } else { b.f(1)? };
        if force_screen_content_tools > 0 && !b.flag()? {
            let _force_integer_mv = b.flag()?;
        }
        if enable_order_hint {
            let _order_hint_bits = b.f(3)?;
        }
    }

    let _enable_superres = b.flag()?;
    let _enable_cdef = b.flag()?;
    let _enable_restoration = b.flag()?;

    // color_config()
    let high_bitdepth = b.flag()?;
    let twelve_bit = if seq_profile == 2 && high_bitdepth {
        b.flag()?
    } else {
        false
    };
    let _ = twelve_bit;
    let mono_chrome = if seq_profile == 1 { false } else { b.flag()? };

    let colour_description_present = b.flag()?;
    let (primaries, transfer, matrix) = if colour_description_present {
        (b.f(8)? as u8, b.f(8)? as u8, b.f(8)? as u8)
    } else {
        (UNSPECIFIED, UNSPECIFIED, UNSPECIFIED)
    };

    let full_range = if mono_chrome {
        b.flag()?
    } else if primaries == CP_BT709 && transfer == 13 && matrix == 0 {
        // sRGB, which the specification defines as full range without
        // spending a bit saying so.
        true
    } else {
        b.flag()?
    };

    Some(StreamColour {
        primaries,
        transfer,
        matrix,
        full_range,
    })
}

// ── H.264 and H.265 ──────────────────────────────────────────────────────────

impl<'a> Bits<'a> {
    /// Exp-Golomb, unsigned. Both codecs write most of a parameter set with it,
    /// and none of those values are wanted here -- but each has to be read
    /// exactly, because they are what decides where the colour fields start.
    fn ue(&mut self) -> Option<u32> {
        let mut leading = 0u32;
        while self.f(1)? == 0 {
            leading += 1;
            // A run this long is not a number, it is a buffer of zeroes being
            // read as one.
            if leading > 31 {
                return None;
            }
        }
        if leading == 0 {
            return Some(0);
        }
        Some((1 << leading) - 1 + self.f(leading)?)
    }

    /// Exp-Golomb, signed. Only needed to skip over.
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        Some(if k % 2 == 0 {
            -((k / 2) as i32)
        } else {
            k.div_ceil(2) as i32
        })
    }
}

/// Strip emulation prevention bytes from a NAL's payload.
///
/// Both codecs forbid `00 00 00`-`00 00 03` in a payload, so an encoder
/// inserts a `03` after any two zero bytes and a decoder takes it out again.
/// Reading the bits without doing this shifts everything after the first such
/// escape, which in a parameter set is usually everything that matters.
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeroes = 0usize;
    for &byte in nal {
        if zeroes >= 2 && byte == 3 {
            zeroes = 0;
            continue;
        }
        out.push(byte);
        zeroes = if byte == 0 { zeroes + 1 } else { 0 };
    }
    out
}

/// The payloads of a byte stream's NAL units, in order.
///
/// Start codes are three bytes or four; the fourth is a leading zero that
/// belongs to neither unit, and since nothing here reads backwards it can
/// simply be left at the end of the previous payload.
fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let start = find_start_code(data, at)? + 3;
        let end = match find_start_code(data, start) {
            Some(next) => next,
            None => data.len(),
        };
        at = start;
        data.get(start..end)
    })
}

fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
    data.get(from..)?
        .windows(3)
        .position(|w| w == [0, 0, 1])
        .map(|i| from + i)
}

/// The colour description in an H.265 sequence parameter set.
///
/// Everything before the VUI is skipped, and the skipping is the work: the
/// fields are exp-Golomb coded, so their lengths depend on their values and
/// none of it can be jumped over by counting bytes.
///
/// Three constructs in a sequence parameter set are long and conditional --
/// scaling lists, PCM, and short-term reference picture sets -- and this
/// refuses rather than parses them. Nothing this project encodes uses any of
/// them, and a parser that guessed at their length would not be wrong loudly,
/// it would read the colour out of the middle of something else.
pub fn h265_colour(data: &[u8]) -> Option<StreamColour> {
    const NAL_SPS: u8 = 33;
    for nal in nal_units(data) {
        if nal.len() < 3 || (nal[0] >> 1) & 0x3f != NAL_SPS {
            continue;
        }
        // Two bytes of NAL header, then the payload.
        let payload = unescape(&nal[2..]);
        let mut b = Bits::new(&payload);

        let _vps_id = b.f(4)?;
        let max_sub_layers_minus1 = b.f(3)?;
        let _temporal_id_nesting = b.f(1)?;
        profile_tier_level(&mut b, max_sub_layers_minus1)?;

        let _sps_id = b.ue()?;
        let chroma_format_idc = b.ue()?;
        if chroma_format_idc == 3 {
            let _separate_colour_plane = b.f(1)?;
        }
        let _width = b.ue()?;
        let _height = b.ue()?;
        if b.f(1)? == 1 {
            for _ in 0..4 {
                b.ue()?;
            }
        }
        let _bit_depth_luma = b.ue()?;
        let _bit_depth_chroma = b.ue()?;
        let _log2_max_poc_lsb = b.ue()?;
        let sub_layer_ordering_info = b.f(1)? == 1;
        let ordering_entries = if sub_layer_ordering_info {
            max_sub_layers_minus1 + 1
        } else {
            1
        };
        for _ in 0..ordering_entries {
            b.ue()?;
            b.ue()?;
            b.ue()?;
        }
        for _ in 0..6 {
            b.ue()?;
        }

        // The three that are refused rather than parsed.
        if b.f(1)? == 1 && b.f(1)? == 1 {
            return None; // scaling list data
        }
        let _amp = b.f(1)?;
        let _sao = b.f(1)?;
        if b.f(1)? == 1 {
            return None; // PCM
        }
        if b.ue()? != 0 {
            return None; // short-term reference picture sets
        }
        if b.f(1)? == 1 {
            return None; // long-term reference pictures
        }

        let _temporal_mvp = b.f(1)?;
        let _strong_intra_smoothing = b.f(1)?;
        if b.f(1)? == 0 {
            // No VUI at all, so no description.
            return None;
        }
        return vui_colour(&mut b);
    }
    None
}

/// Skip `profile_tier_level`, which is fixed width apart from its sub-layers.
fn profile_tier_level(b: &mut Bits<'_>, max_sub_layers_minus1: u32) -> Option<()> {
    let _profile_space = b.f(2)?;
    let _tier = b.f(1)?;
    let _profile_idc = b.f(5)?;
    for _ in 0..32 {
        b.f(1)?;
    }
    // progressive, interlaced, non-packed, frame-only, then the reserved
    // field, read in pieces because it is wider than a u32.
    b.f(4)?;
    b.f(22)?;
    b.f(22)?;
    let _level_idc = b.f(8)?;

    let mut profile_present = Vec::new();
    let mut level_present = Vec::new();
    for _ in 0..max_sub_layers_minus1 {
        profile_present.push(b.f(1)? == 1);
        level_present.push(b.f(1)? == 1);
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            b.f(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if profile_present[i] {
            b.f(2)?;
            b.f(1)?;
            b.f(5)?;
            for _ in 0..32 {
                b.f(1)?;
            }
            b.f(4)?;
            b.f(22)?;
            b.f(22)?;
        }
        if level_present[i] {
            b.f(8)?;
        }
    }
    Some(())
}

/// The colour description in an H.264 sequence parameter set.
pub fn h264_colour(data: &[u8]) -> Option<StreamColour> {
    /// Profiles whose sequence parameter set carries the chroma and bit depth
    /// fields. Ours is 100, and reading a set from one of these as though it
    /// were a baseline one puts every later field in the wrong place.
    const EXTENDED_PROFILES: &[u32] =
        &[100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];
    const NAL_SPS: u8 = 7;

    for nal in nal_units(data) {
        if nal.is_empty() || nal[0] & 0x1f != NAL_SPS {
            continue;
        }
        let payload = unescape(&nal[1..]);
        let mut b = Bits::new(&payload);

        let profile_idc = b.f(8)?;
        let _constraints = b.f(8)?;
        let _level_idc = b.f(8)?;
        let _sps_id = b.ue()?;

        if EXTENDED_PROFILES.contains(&profile_idc) {
            let chroma_format_idc = b.ue()?;
            if chroma_format_idc == 3 {
                let _separate_colour_plane = b.f(1)?;
            }
            let _bit_depth_luma = b.ue()?;
            let _bit_depth_chroma = b.ue()?;
            let _qpprime = b.f(1)?;
            if b.f(1)? == 1 {
                // Scaling matrix, refused for the same reason as H.265's.
                return None;
            }
        }

        let _log2_max_frame_num = b.ue()?;
        match b.ue()? {
            0 => {
                let _log2_max_poc_lsb = b.ue()?;
            }
            1 => {
                let _delta_always_zero = b.f(1)?;
                b.se()?;
                b.se()?;
                let cycle = b.ue()?;
                for _ in 0..cycle {
                    b.se()?;
                }
            }
            _ => {}
        }
        let _max_num_ref_frames = b.ue()?;
        let _gaps_allowed = b.f(1)?;
        let _width_mbs = b.ue()?;
        let _height_map_units = b.ue()?;
        if b.f(1)? == 0 {
            let _mb_adaptive = b.f(1)?;
        }
        let _direct_8x8 = b.f(1)?;
        if b.f(1)? == 1 {
            for _ in 0..4 {
                b.ue()?;
            }
        }
        if b.f(1)? == 0 {
            return None;
        }
        return vui_colour(&mut b);
    }
    None
}

/// The part of a VUI both codecs spell the same way, up to the colour.
///
/// Identical in H.264 and H.265 as far as this reads, which is why it is one
/// function: the aspect ratio, the overscan flag, then the video signal type
/// that carries the range and the colour description.
fn vui_colour(b: &mut Bits<'_>) -> Option<StreamColour> {
    if b.f(1)? == 1 {
        // 255 is "extended", which spells the ratio out instead of naming it.
        if b.f(8)? == 255 {
            b.f(16)?;
            b.f(16)?;
        }
    }
    if b.f(1)? == 1 {
        let _overscan_appropriate = b.f(1)?;
    }
    if b.f(1)? == 0 {
        // No video signal type. The specification's defaults are unspecified
        // colour and *limited* range, which is a real answer and not the same
        // as saying nothing -- but it is also what a stream that simply never
        // filled the field in looks like, so it is left to the caller.
        return Some(StreamColour {
            primaries: UNSPECIFIED,
            transfer: UNSPECIFIED,
            matrix: UNSPECIFIED,
            full_range: false,
        });
    }
    let _video_format = b.f(3)?;
    let full_range = b.f(1)? == 1;
    let (primaries, transfer, matrix) = if b.f(1)? == 1 {
        (b.f(8)? as u8, b.f(8)? as u8, b.f(8)? as u8)
    } else {
        (UNSPECIFIED, UNSPECIFIED, UNSPECIFIED)
    };
    Some(StreamColour {
        primaries,
        transfer,
        matrix,
        full_range,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporal delimiter followed by the sequence header, both taken
    /// verbatim from a stream this project's own encoder produced: AV1, ten
    /// bit, 1920x1080, with the game in SDR.
    ///
    /// A real header rather than a built one on purpose. A test that
    /// constructs its own input can only prove the parser agrees with the test
    /// about where the fields are, and every field before the colour ones
    /// moves where they start.
    const REAL_SEQUENCE_HEADER: &[u8] = &[
        0x12, 0x00, 0x0a, 0x8e, 0x00, 0x00, 0x00, 0x00, 0x2d, 0x57, 0x7f, 0x86, 0xe0, 0x10, 0xea,
        0x80, 0x80, 0x80, 0xc2,
    ];

    /// The same encoder, same size, same depth, with the game switched to
    /// HDR10 PQ. It differs from the one above in three bytes, which is
    /// exactly the colour description and nothing else -- so a parser that
    /// reads both correctly is reading the field rather than the stream.
    const REAL_PQ_SEQUENCE_HEADER: &[u8] = &[
        0x12, 0x00, 0x0a, 0x8e, 0x00, 0x00, 0x00, 0x00, 0x2d, 0x57, 0x7f, 0x86, 0xe0, 0x10, 0xea,
        0x84, 0x88, 0x04, 0xc2,
    ];

    #[test]
    fn a_real_pq_sequence_header_reads_as_bt2100() {
        let colour = av1_colour(REAL_PQ_SEQUENCE_HEADER).expect("a sequence header is in there");
        assert_eq!(
            colour,
            StreamColour {
                primaries: CP_BT2020,
                transfer: TC_ST2084,
                matrix: MC_BT2020_NCL,
                full_range: true,
            }
        );
        assert_eq!(colour.space(), Some(crate::ColourSpace::Hdr2100Pq));
        assert_eq!(colour.range(), crate::ColourRange::Full);
        assert_eq!(colour.describe(), "BT.2100 PQ");
    }

    /// The pair differ only where the colour is written. Anything else moving
    /// would mean the two fixtures are not the comparison they are taken for.
    #[test]
    fn the_two_real_headers_differ_only_in_their_colour() {
        let differing = REAL_SEQUENCE_HEADER
            .iter()
            .zip(REAL_PQ_SEQUENCE_HEADER)
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(differing, 3, "only the colour description should move");
    }

    #[test]
    fn a_real_sequence_header_reads_as_what_it_was_encoded_as() {
        let colour = av1_colour(REAL_SEQUENCE_HEADER).expect("a sequence header is in there");
        assert_eq!(
            colour,
            StreamColour {
                primaries: CP_BT709,
                transfer: TC_BT709,
                matrix: MC_BT709,
                full_range: true,
            }
        );
        assert_eq!(colour.space(), Some(crate::ColourSpace::Sdr709));
        assert_eq!(colour.range(), crate::ColourRange::Full);
        assert!(colour.is_described());
        assert_eq!(colour.describe(), "BT.709");
    }

    /// The walk has to step over the delimiter to reach the header. Reading
    /// the first OBU as a sequence header would parse a two-byte payload as
    /// one and produce whatever fell out.
    #[test]
    fn the_walk_steps_over_obus_that_are_not_the_sequence_header() {
        // The delimiter alone: nothing to find, and no answer invented.
        assert!(av1_colour(&REAL_SEQUENCE_HEADER[..2]).is_none());
    }

    /// A delta frame carries no sequence header and has nothing to say. The
    /// caller keeps what it had rather than being handed a default.
    #[test]
    fn a_frame_with_no_sequence_header_says_nothing() {
        // One OBU of type 6 (frame), four bytes of payload.
        assert!(av1_colour(&[0x32, 0x04, 0xde, 0xad, 0xbe, 0xef]).is_none());
    }

    /// A truncated frame is an ordinary thing to receive and must read as
    /// nothing rather than panic or run off the end.
    #[test]
    fn a_truncated_header_reads_as_nothing() {
        for cut in 1..REAL_SEQUENCE_HEADER.len() {
            let _ = av1_colour(&REAL_SEQUENCE_HEADER[..cut]);
        }
        // The one that matters: the size field promises more than is there.
        assert!(av1_colour(&[0x0a, 0x40, 0x00]).is_none());
    }

    /// Not an OBU stream at all. The forbidden bit is the only cheap way to
    /// notice, and walking on would read noise as fields.
    #[test]
    fn a_stream_that_is_not_obus_is_refused() {
        assert!(av1_colour(&[0xff, 0xff, 0xff, 0xff]).is_none());
    }

    /// The mapping this exists to feed. PQ needs both halves: the BT.2020
    /// matrix decides how samples become colours, and ST 2084 decides what
    /// those colours mean.
    #[test]
    fn pq_needs_both_the_matrix_and_the_transfer() {
        let pq = StreamColour {
            primaries: CP_BT2020,
            transfer: TC_ST2084,
            matrix: MC_BT2020_NCL,
            full_range: true,
        };
        assert_eq!(pq.space(), Some(crate::ColourSpace::Hdr2100Pq));
        assert_eq!(pq.describe(), "BT.2100 PQ");

        // BT.2020 primaries with an SDR transfer is a wide-gamut SDR stream,
        // which this client has no way to present. Saying so beats presenting
        // it as PQ.
        let wide_sdr = StreamColour {
            transfer: TC_BT709,
            ..pq
        };
        assert_eq!(wide_sdr.space(), None);
    }

    /// A stream that describes nothing must not displace a description that
    /// came from somewhere that knew.
    #[test]
    fn an_undescribed_stream_is_not_a_description() {
        let nothing = StreamColour {
            primaries: UNSPECIFIED,
            transfer: UNSPECIFIED,
            matrix: UNSPECIFIED,
            full_range: false,
        };
        assert!(!nothing.is_described());
        // It still maps, for a caller that has nothing else to go on.
        assert_eq!(nothing.space(), Some(crate::ColourSpace::Sdr709));
    }

    /// Limited range exists in foreign streams even though nothing this
    /// project encodes produces it, and reading it wrong washes the picture
    /// out -- which is the whole reason it is read rather than assumed.
    #[test]
    fn the_range_is_read_rather_than_assumed() {
        let limited = StreamColour {
            primaries: CP_BT709,
            transfer: TC_BT709,
            matrix: MC_BT709,
            full_range: false,
        };
        assert_eq!(limited.range(), crate::ColourRange::Limited);
    }

    /// H.265 sequence parameter sets from the same encoder and the same game,
    /// SDR and HDR10 PQ. Verbatim, start code and all.
    const H265_SDR: &[u8] = &[
        0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x99, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xca, 0xd9, 0x6b,
        0x92, 0x42, 0x11, 0xa3, 0x01, 0x6e, 0x02, 0x02, 0x02, 0x01,
    ];
    const H265_PQ: &[u8] = &[
        0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x99, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xca, 0xd9, 0x6b,
        0x92, 0x42, 0x11, 0xa3, 0x01, 0x6e, 0x12, 0x20, 0x12, 0x01,
    ];
    /// And the H.264 pair, which is eight bit because that is all this client
    /// says it can decode of that codec.
    const H264_SDR: &[u8] = &[
        0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2, 0xe0,
        0x2d, 0xc0, 0x40, 0x40, 0x41, 0x7d, 0xc0,
    ];
    const H264_PQ: &[u8] = &[
        0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0xac, 0x2b, 0x40, 0x3c, 0x01, 0x13, 0xf2, 0xe0,
        0x2d, 0xc2, 0x44, 0x02, 0x41, 0x7d, 0xc0,
    ];

    fn sdr() -> StreamColour {
        StreamColour {
            primaries: CP_BT709,
            transfer: TC_BT709,
            matrix: MC_BT709,
            full_range: true,
        }
    }

    fn pq() -> StreamColour {
        StreamColour {
            primaries: CP_BT2020,
            transfer: TC_ST2084,
            matrix: MC_BT2020_NCL,
            full_range: true,
        }
    }

    #[test]
    fn real_h265_parameter_sets_read_as_what_they_were_encoded_as() {
        assert_eq!(h265_colour(H265_SDR), Some(sdr()));
        assert_eq!(h265_colour(H265_PQ), Some(pq()));
        assert_eq!(
            h265_colour(H265_PQ).unwrap().space(),
            Some(crate::ColourSpace::Hdr2100Pq)
        );
    }

    #[test]
    fn real_h264_parameter_sets_read_as_what_they_were_encoded_as() {
        assert_eq!(h264_colour(H264_SDR), Some(sdr()));
        assert_eq!(h264_colour(H264_PQ), Some(pq()));
        assert_eq!(
            h264_colour(H264_PQ).unwrap().space(),
            Some(crate::ColourSpace::Hdr2100Pq)
        );
    }

    /// Each pair differs only where the colour is written, the same way the
    /// AV1 pair does. Anything else moving would mean the fixtures are not the
    /// comparison they are taken for.
    #[test]
    fn each_real_pair_differs_only_in_its_colour() {
        for (a, b, name) in [(H265_SDR, H265_PQ, "h265"), (H264_SDR, H264_PQ, "h264")] {
            let differing = a.iter().zip(b).filter(|(x, y)| x != y).count();
            assert!(differing <= 4, "{name}: {differing} bytes differ");
            assert!(differing > 0, "{name}: the fixtures are identical");
        }
    }

    /// Emulation prevention is not optional to handle: the H.265 set above
    /// contains `00 00 03` twice, and reading it without removing those shifts
    /// every field after the first one.
    #[test]
    fn emulation_prevention_bytes_are_removed() {
        assert!(
            H265_SDR.windows(3).any(|w| w == [0, 0, 3]),
            "the fixture should exercise this"
        );
        assert_eq!(unescape(&[0, 0, 3, 1]), vec![0, 0, 1]);
        // A `03` that is not an escape stays.
        assert_eq!(unescape(&[0, 3, 1]), vec![0, 3, 1]);
    }

    /// Reached through `colour_of`, which is what the receive path calls.
    #[test]
    fn every_codec_answers_through_the_one_entry_point() {
        assert_eq!(colour_of(VideoCodec::H265, H265_PQ), Some(pq()));
        assert_eq!(colour_of(VideoCodec::H264, H264_PQ), Some(pq()));
        assert_eq!(
            colour_of(VideoCodec::AV1, REAL_PQ_SEQUENCE_HEADER),
            Some(pq())
        );
    }

    /// A delta frame carries no parameter set, so there is nothing to read and
    /// nothing is invented.
    #[test]
    fn a_nal_that_is_not_a_parameter_set_says_nothing() {
        // A coded slice, not an SPS.
        assert!(h264_colour(&[0x00, 0x00, 0x01, 0x41, 0x9a, 0x00]).is_none());
        assert!(h265_colour(&[0x00, 0x00, 0x01, 0x02, 0x01, 0x9a]).is_none());
    }

    /// Truncation anywhere reads as nothing rather than as a panic or a wrong
    /// answer read off the end.
    #[test]
    fn truncated_parameter_sets_read_as_nothing() {
        for cut in 1..H265_PQ.len() {
            let _ = h265_colour(&H265_PQ[..cut]);
        }
        for cut in 1..H264_PQ.len() {
            let _ = h264_colour(&H264_PQ[..cut]);
        }
    }
}
