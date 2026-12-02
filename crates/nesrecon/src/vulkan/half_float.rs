//! Decoding IEEE 754 binary16, for reading `R16G16B16A16_SFLOAT` images back.
//!
//! **Replace this with the standard `f16` once it stabilises.** The whole module
//! is a delete at that point: `F16::to_f32` becomes `f32::from(f16::from_bits(b))`
//! and nothing else here has a reason to exist. It was written because `f16` is
//! still unstable (checked against the pinned 1.98) and taking a dependency for
//! one decode on an offline path was worse value than a few lines that can be
//! checked against every input there is.
//!
//! Decoding only, deliberately. Nothing in this crate computes in half precision
//! or produces it — the readback path reads sixteen bits, widens to `f32`, and is
//! done. That narrowness is most of why hand-rolling it is defensible.

/// One IEEE 754 binary16 value, as stored in an `R16G16B16A16_SFLOAT` image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct F16(u16);

impl F16 {
    /// Wrap the raw sixteen bits as they sit in mapped image memory.
    pub(crate) fn from_bits(bits: u16) -> Self {
        Self(bits)
    }

    /// Widen to `f32`, exactly. Every binary16 value is representable in
    /// binary32, so this loses nothing and cannot round.
    pub(crate) fn to_f32(self) -> f32 {
        let bits = self.0 as u32;
        let sign = (bits & 0x8000) << 16;
        let exp = (bits >> 10) & 0x1f;
        let mant = bits & 0x03ff;

        match exp {
            // Zero and subnormals. A half subnormal is below 2^-14 and worth
            // `mant * 2^-24`, which is small enough that everything downstream
            // rounds it away — but it is two lines to get right, so it is right.
            0 => {
                let magnitude = (mant as f32) * (1.0 / 16_777_216.0); // 2^-24
                f32::from_bits(sign | magnitude.to_bits())
            }
            // Infinity and NaN keep their shape: exponent all ones, and the
            // mantissa carried across so a quiet NaN stays quiet.
            0x1f => f32::from_bits(sign | 0x7f80_0000 | (mant << 13)),
            // Normals: rebias the exponent from 15 to 127, left-align the
            // mantissa from ten bits to twenty-three.
            _ => f32::from_bits(sign | ((exp + 112) << 23) | (mant << 13)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The definition, computed arithmetically instead of by moving bits.
    /// Slow and obviously correct, which is the only thing a reference has to
    /// be — and it shares no code with the implementation, so agreement between
    /// the two means something.
    fn reference(bits: u16) -> f32 {
        let sign = if bits & 0x8000 != 0 { -1.0f32 } else { 1.0 };
        let exp = ((bits >> 10) & 0x1f) as i32;
        let mant = (bits & 0x03ff) as f32;
        match exp {
            0 => sign * mant * 2f32.powi(-24),
            0x1f => {
                if mant == 0.0 {
                    sign * f32::INFINITY
                } else {
                    f32::NAN
                }
            }
            _ => sign * (1.0 + mant / 1024.0) * 2f32.powi(exp - 15),
        }
    }

    #[test]
    fn known_values() {
        for (bits, expected) in [
            (0x0000u16, 0.0f32),
            (0x3c00, 1.0),
            (0xbc00, -1.0),
            (0x4000, 2.0),
            (0x3800, 0.5),
            (0x3555, 0.333_251_95),   // nearest half to 1/3
            (0x7bff, 65504.0),        // largest finite half
            (0x0400, 6.103_515_6e-5), // smallest normal
            (0x0001, 5.960_464_5e-8), // smallest subnormal
        ] {
            assert_eq!(F16::from_bits(bits).to_f32(), expected, "bits {bits:#06x}");
        }
    }

    #[test]
    fn signed_zeroes_keep_their_sign() {
        assert_eq!(F16::from_bits(0x0000).to_f32().to_bits(), 0.0f32.to_bits());
        assert_eq!(
            F16::from_bits(0x8000).to_f32().to_bits(),
            (-0.0f32).to_bits()
        );
    }

    #[test]
    fn infinities_and_nan() {
        assert_eq!(F16::from_bits(0x7c00).to_f32(), f32::INFINITY);
        assert_eq!(F16::from_bits(0xfc00).to_f32(), f32::NEG_INFINITY);
        assert!(F16::from_bits(0x7e00).to_f32().is_nan());
    }

    /// There are only 65536 of them, so "correct for the inputs we tried" is not
    /// a compromise anyone has to make here.
    #[test]
    fn every_bit_pattern_matches_the_definition() {
        for bits in 0..=u16::MAX {
            let got = F16::from_bits(bits).to_f32();
            let want = reference(bits);
            if want.is_nan() {
                assert!(got.is_nan(), "bits {bits:#06x}: expected NaN, got {got}");
            } else {
                assert_eq!(
                    got.to_bits(),
                    want.to_bits(),
                    "bits {bits:#06x}: got {got}, want {want}"
                );
            }
        }
    }
}
