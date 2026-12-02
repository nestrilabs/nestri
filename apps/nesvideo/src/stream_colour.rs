//! What the host says the stream's colour is, applied to the renderer.
//!
//! Two things follow from one message. The colour space decides the matrix the
//! converter uses and the swapchain the picture is presented through; the
//! mastering luminances decide what this client tells its own compositor about
//! how bright the picture goes.
//!
//! Read from the stream rather than chosen locally. A flag saying `hdr` over an
//! SDR stream oversaturates, and the same flag missing from an HDR one presents
//! PQ as if it were sRGB — both were reachable before this, and neither is
//! something a person should have to get right by hand.

/// Which colour space a `SurfaceColor` names.
pub fn colour_space_of(space: u8) -> nesrecon::ColourSpace {
    match space {
        nesprotocol::SURFACE_COLOR_BT2020_PQ => nesrecon::ColourSpace::Hdr2100Pq,
        // Including anything a newer host might send. An unknown space read as
        // SDR is a picture that looks wrong; read as HDR it is a picture
        // presented through a swapchain the values were never meant for.
        _ => nesrecon::ColourSpace::Sdr709,
    }
}

/// The mastering metadata a `SurfaceColor` carries, in nits.
///
/// The protocol carries luminances in units of 0.0001 cd/m², which is how both
/// the Wayland colour-management protocol and ST 2086 express them; the light
/// levels are already whole nits, as CTA-861 defines them.
pub fn metadata_of(colour: &nesprotocol::SurfaceColor) -> nesrecon::HdrMetadata {
    nesrecon::HdrMetadata {
        min_luminance: colour.min_luminance as f32 / 10_000.0,
        max_luminance: colour.max_luminance as f32 / 10_000.0,
        max_content_light_level: colour.max_cll as f32,
        max_frame_average_light_level: colour.max_fall as f32,
    }
}

/// How much brighter the measured peak has to be than the declared one
/// before it is worth saying again.
///
/// The peak discovers itself over the first seconds of a stream, and every
/// step is a message to the compositor and a line in the log. Five percent is
/// below what anyone could see and above the noise of one frame finding a
/// slightly brighter pixel than the last.
const WORTH_SAYING: f32 = 1.05;

/// Applies the host's declaration, once per change, and corrects the part of
/// it that can be measured here.
#[derive(Default)]
pub struct StreamColour {
    applied: Option<nesprotocol::SurfaceColor>,
    metadata: Option<nesrecon::HdrMetadata>,
    /// What the bitstream last said about itself.
    ///
    /// Once it has said anything it decides the space and the range, and the
    /// host's declaration is left to the mastering luminances -- which the
    /// bitstream does not carry and the compositor does.
    from_stream: Option<nesrecon::StreamColour>,
}

impl StreamColour {
    /// Whether this declaration is new. Split out so the decision is testable
    /// without a renderer.
    pub fn is_new(&self, colour: &nesprotocol::SurfaceColor) -> bool {
        self.applied.as_ref() != Some(colour)
    }

    /// Apply it, if it says anything the renderer has not already been told.
    ///
    /// Both halves go together because they describe the same stream, and a
    /// swapchain that changes colour space discards its metadata — so setting
    /// the space second would silently drop what was just set.
    pub fn apply(
        &mut self,
        colour: nesprotocol::SurfaceColor,
        renderer: &mut nesrecon::Reconstructor,
    ) {
        if !self.is_new(&colour) {
            return;
        }
        self.applied = Some(colour);
        // First, because changing it may reset what has been measured: the
        // peak describes a stream, and a new colour space is a new one.
        //
        // Skipped once the bitstream has spoken: it describes the frames it
        // arrives with, where this describes a surface on another machine and
        // can be a moment behind the frames it is about.
        if self.from_stream.is_none() {
            renderer.set_colour_space(colour_space_of(colour.space));
        }
        let metadata = declaration_with_peak(&colour, renderer.measured_peak_nits());
        self.metadata = Some(metadata);
        renderer.set_hdr_metadata(metadata);
    }

    /// Take the space and the range from the stream's own sequence header.
    ///
    /// This is the authority wherever it exists. The header travels *as* the
    /// frames, so it cannot be a moment ahead of or behind the pictures it
    /// describes -- which the host's declaration can, and has been: every
    /// colour bug in this path has lived in that window.
    ///
    /// The range in particular has never been read before. It was assumed full
    /// because everything this project encodes is full, which left a foreign
    /// stream -- a file, the comparison corpus -- washed out with no way to
    /// say so.
    pub fn apply_bitstream(
        &mut self,
        colour: nesrecon::StreamColour,
        renderer: &mut nesrecon::Reconstructor,
    ) {
        if self.from_stream == Some(colour) {
            return;
        }
        let Some(space) = colour.space() else {
            // Something this client cannot present. Saying so once beats
            // presenting it as though it were one of the two that it can.
            tracing::warn!(
                "the stream describes {} (primaries {}, transfer {}, matrix {}), which this client cannot present; keeping what the host said",
                colour.describe(),
                colour.primaries,
                colour.transfer,
                colour.matrix
            );
            return;
        };
        let first = self.from_stream.is_none();
        self.from_stream = Some(colour);
        renderer.set_colour_space(space);
        renderer.set_colour_range(colour.range());
        tracing::info!(
            "the stream says it is {} {:?}{}",
            colour.describe(),
            colour.range(),
            if first {
                "; reading its own description from here on"
            } else {
                ""
            }
        );
    }

    /// Raise the declared peak to what the stream turns out to contain.
    ///
    /// The declaration is a claim about the content made by something that has
    /// not looked at it: a game states what it graded for, or the host states
    /// what it told the game it could do. Neither is the brightest pixel that
    /// actually arrived, and measuring found a stream declared at 400 nits
    /// carrying 706. A compositor told the smaller number either clips those
    /// highlights or maps as though they are not there -- which throws away
    /// the one thing the extra range was for.
    ///
    /// Only upwards. A peak is a maximum over the content, so it cannot fall
    /// while the content is still playing, and letting it drift down would
    /// make the declaration follow the scene rather than describe the stream.
    pub fn refresh_peak(&mut self, renderer: &mut nesrecon::Reconstructor) {
        let Some(measured) = renderer.measured_peak_nits() else {
            return;
        };
        let Some(current) = self.metadata else {
            return;
        };
        if measured <= current.max_content_light_level * WORTH_SAYING {
            return;
        }
        let raised = raise_peak(current, measured);
        self.metadata = Some(raised);
        renderer.set_hdr_metadata(raised);
    }
}

/// A fresh declaration, already carrying whatever has been measured.
///
/// Folded in here rather than left to the next refresh so a mode change says
/// one thing once. Switching a game between its two HDR modes re-declares the
/// stream while the measurement still stands -- both modes are the same
/// content through the same converter -- and applying the declaration first
/// would announce a peak that was already known to be wrong, then correct it
/// in the same millisecond.
fn declaration_with_peak(
    colour: &nesprotocol::SurfaceColor,
    measured: Option<f32>,
) -> nesrecon::HdrMetadata {
    let declared = metadata_of(colour);
    match measured {
        Some(peak) if peak > declared.max_content_light_level => raise_peak(declared, peak),
        _ => declared,
    }
}

/// The declaration with its peak raised to `measured`.
///
/// The mastering range goes with it where it would otherwise be exceeded: a
/// content light level above the display volume the content was graded in
/// describes nothing, and the protocol's own rule is that the range has to
/// contain what is in it.
pub fn raise_peak(current: nesrecon::HdrMetadata, measured: f32) -> nesrecon::HdrMetadata {
    nesrecon::HdrMetadata {
        max_content_light_level: measured,
        max_luminance: current.max_luminance.max(measured),
        ..current
    }
}

#[cfg(test)]
mod tests {
    use super::{StreamColour, colour_space_of, metadata_of};
    use nesprotocol::SurfaceColor;

    fn hdr() -> SurfaceColor {
        SurfaceColor {
            space: nesprotocol::SURFACE_COLOR_BT2020_PQ,
            max_cll: 1000,
            max_fall: 600,
            min_luminance: 50,
            max_luminance: 10_000_000,
        }
    }

    #[test]
    fn a_pq_stream_is_read_as_pq() {
        assert_eq!(
            colour_space_of(nesprotocol::SURFACE_COLOR_BT2020_PQ),
            nesrecon::ColourSpace::Hdr2100Pq
        );
    }

    /// An unknown space read as SDR is a picture that looks wrong. Read as HDR
    /// it is a picture presented through a swapchain its values were never
    /// meant for, which is worse.
    #[test]
    fn an_unknown_space_falls_back_to_sdr() {
        assert_eq!(colour_space_of(0), nesrecon::ColourSpace::Sdr709);
        assert_eq!(colour_space_of(200), nesrecon::ColourSpace::Sdr709);
    }

    /// The protocol carries luminance in 0.0001 cd/m² and light levels in whole
    /// nits. Mixing the two up by a factor of ten thousand would be invisible
    /// in the code and obvious on the screen.
    #[test]
    fn luminances_are_converted_and_light_levels_are_not() {
        let m = metadata_of(&hdr());
        assert_eq!(m.min_luminance, 0.005);
        assert_eq!(m.max_luminance, 1000.0);
        assert_eq!(m.max_content_light_level, 1000.0);
        assert_eq!(m.max_frame_average_light_level, 600.0);
    }

    /// The host sends this every second whether or not it changed, so acting
    /// on it every time would recreate the swapchain once a second.
    /// The bug this exists for, with the numbers that were measured: a
    /// session advertised at 400 nits, whose stream carried 706.
    #[test]
    fn a_brighter_stream_than_was_declared_raises_the_peak() {
        let declared = metadata_of(&SurfaceColor {
            max_cll: 400,
            max_fall: 400,
            min_luminance: 50,
            max_luminance: 4_000_000,
            ..hdr()
        });
        assert_eq!(declared.max_content_light_level, 400.0);
        assert_eq!(declared.max_luminance, 400.0);

        let raised = super::raise_peak(declared, 706.0);
        assert_eq!(raised.max_content_light_level, 706.0);
        // And the volume grows with it, because a content light level outside
        // the mastering range describes nothing.
        assert_eq!(raised.max_luminance, 706.0);
    }

    /// A peak inside the declared volume leaves the volume alone: the content
    /// was graded for a brighter display than it happens to use.
    #[test]
    fn a_peak_inside_the_declared_volume_does_not_grow_it() {
        let declared = metadata_of(&hdr());
        let raised = super::raise_peak(declared, 200.0);
        assert_eq!(raised.max_content_light_level, 200.0);
        assert_eq!(raised.max_luminance, 1000.0);
        assert_eq!(raised.min_luminance, declared.min_luminance);
    }

    /// A mode switch re-declares the stream while the measurement still
    /// stands. Announcing the declaration and then correcting it in the same
    /// millisecond is two messages saying one thing.
    #[test]
    fn a_fresh_declaration_keeps_a_peak_already_measured() {
        // Cyberpunk's own numbers, switching back to its HDR10 mode after the
        // scRGB one had already been measured at 872 nits.
        let redeclared = SurfaceColor {
            max_cll: 500,
            max_fall: 100,
            min_luminance: 1000,
            max_luminance: 5_000_000,
            ..hdr()
        };
        let folded = super::declaration_with_peak(&redeclared, Some(872.0));
        assert_eq!(folded.max_content_light_level, 872.0);
        assert_eq!(folded.max_luminance, 872.0);
    }

    /// And a measurement below the declaration does not pull it down: the
    /// content was graded for more than it happens to use.
    #[test]
    fn a_dimmer_measurement_does_not_lower_the_declaration() {
        let folded = super::declaration_with_peak(&hdr(), Some(120.0));
        assert_eq!(folded.max_content_light_level, 1000.0);
    }

    #[test]
    fn nothing_measured_yet_leaves_the_declaration_alone() {
        let folded = super::declaration_with_peak(&hdr(), None);
        assert_eq!(folded, metadata_of(&hdr()));
    }

    #[test]
    fn the_same_declaration_twice_is_applied_once() {
        let mut state = StreamColour::default();
        assert!(state.is_new(&hdr()));
        state.applied = Some(hdr());
        assert!(!state.is_new(&hdr()));
        assert!(state.is_new(&SurfaceColor {
            max_cll: 400,
            ..hdr()
        }));
    }
}
