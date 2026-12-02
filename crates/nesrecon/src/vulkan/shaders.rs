//! The SPIR-V this crate was built with.
//!
//! Every shader is compiled by `build.rs` with `slangc` and embedded here, so
//! a shader that does not compile fails the build rather than the session. The
//! previous arrangement parsed WGSL with `naga` at startup, which made a typo
//! in a shader a runtime error on someone else's machine.
//!
//! Names are `<source file>.<entry point>`, matching `ENTRY_POINTS` in
//! `build.rs`. The entry point name survives compilation
//! (`-fvk-use-entrypoint-name`), so it is also the name pipeline creation looks
//! up.

/// One compiled entry point.
pub struct Spirv(&'static [u8]);

impl Spirv {
    /// The module as the 32-bit words `vkCreateShaderModule` wants.
    ///
    /// SPIR-V is a word stream, but `include_bytes!` only promises byte
    /// alignment, so this copies rather than casting in place. It runs once per
    /// pipeline at startup and never on a frame path.
    pub fn words(&self) -> Vec<u32> {
        debug_assert_eq!(self.0.len() % 4, 0, "SPIR-V is a stream of 32-bit words");
        self.0
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }
}

macro_rules! spirv {
    ($name:literal) => {
        Spirv(include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".spv")))
    };
}

pub static CAS_VS: Spirv = spirv!("cas.vs");
pub static CAS_FS: Spirv = spirv!("cas.cas_fs");

pub static EASU_VS: Spirv = spirv!("easu.vs");
pub static EASU_FS: Spirv = spirv!("easu.easu_fs");

pub static DEBLOCK: Spirv = spirv!("deblock.deblock");
pub static DEBAND: Spirv = spirv!("deband.deband");

pub static BLIT_VS: Spirv = spirv!("blit.vs_main");
pub static BLIT_FS: Spirv = spirv!("blit.fs_main");

pub static YUV_TO_RGBA: Spirv = spirv!("yuv_convert.yuv_to_rgba");
pub static YUV_PLANAR_TO_RGBA: Spirv = spirv!("yuv_convert_planar.yuv_planar_to_rgba");

pub static CURSOR_DOT_VS: Spirv = spirv!("cursor_dot.cursor_vs");
pub static CURSOR_DOT_FS: Spirv = spirv!("cursor_dot.cursor_fs");
pub static CURSOR_TEX_VS: Spirv = spirv!("cursor_tex.cursor_tex_vs");
pub static CURSOR_TEX_FS: Spirv = spirv!("cursor_tex.cursor_tex_fs");

#[cfg(test)]
mod tests {
    use super::*;

    /// Every shader the crate can create a module from, so a test can check
    /// them all without naming each one twice.
    const ALL: &[(&str, &Spirv)] = &[
        ("cas.vs", &CAS_VS),
        ("cas.cas_fs", &CAS_FS),
        ("easu.vs", &EASU_VS),
        ("easu.easu_fs", &EASU_FS),
        ("deblock.deblock", &DEBLOCK),
        ("deband.deband", &DEBAND),
        ("blit.vs_main", &BLIT_VS),
        ("blit.fs_main", &BLIT_FS),
        ("yuv_convert.yuv_to_rgba", &YUV_TO_RGBA),
        ("yuv_convert_planar.yuv_planar_to_rgba", &YUV_PLANAR_TO_RGBA),
        ("cursor_dot.cursor_vs", &CURSOR_DOT_VS),
        ("cursor_dot.cursor_fs", &CURSOR_DOT_FS),
        ("cursor_tex.cursor_tex_vs", &CURSOR_TEX_VS),
        ("cursor_tex.cursor_tex_fs", &CURSOR_TEX_FS),
    ];

    /// A zero-length or truncated blob would be accepted by
    /// `vkCreateShaderModule`'s Rust wrapper and rejected by the driver at
    /// pipeline creation, which is a long way from the cause.
    #[test]
    fn every_module_is_spirv() {
        for (name, spirv) in ALL {
            let words = spirv.words();
            assert!(!words.is_empty(), "{name} is empty");
            assert_eq!(
                words[0], 0x0723_0203,
                "{name} does not start with the SPIR-V magic number"
            );
        }
    }
}
