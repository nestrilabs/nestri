//! Compiles every shader to SPIR-V at build time, for the reason `nesrecon`'s
//! `build.rs` gives: a shader that does not compile must fail this build, not a
//! customer's first frame.
//!
//! Unlike `nesrecon`, there is no `-fvk-invert-y`. These shaders were written
//! against Vulkan's own clip space (+Y down) rather than ported from WGSL, so
//! there is nothing to flip.

use std::path::{Path, PathBuf};
use std::process::Command;

/// `(source file, entry point, stage)`. Listed, not discovered: see `nesrecon`.
const ENTRY_POINTS: &[(&str, &str, &str)] = &[
    ("quad.slang", "vs_quad", "vertex"),
    ("quad.slang", "fs_quad", "fragment"),
    ("shadow.slang", "vs_shadow", "vertex"),
    ("shadow.slang", "fs_shadow", "fragment"),
    ("sprite.slang", "vs_glyph", "vertex"),
    ("sprite.slang", "fs_glyph", "fragment"),
    ("sprite.slang", "vs_image", "vertex"),
    ("sprite.slang", "fs_image", "fragment"),
    ("backdrop.slang", "vs_blur", "vertex"),
    ("backdrop.slang", "fs_blur", "fragment"),
    ("backdrop.slang", "vs_composite", "vertex"),
    ("backdrop.slang", "fs_composite", "fragment"),
];

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let shader_dir = manifest.join("shaders");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    println!("cargo:rerun-if-changed={}", shader_dir.display());
    println!("cargo:rerun-if-env-changed=SLANGC");

    let slangc = std::env::var("SLANGC").unwrap_or_else(|_| "slangc".into());

    for (file, entry, stage) in ENTRY_POINTS {
        let src = shader_dir.join(file);
        let stem = Path::new(file).file_stem().unwrap().to_str().unwrap();
        let out = out_dir.join(format!("{stem}.{entry}.spv"));

        let status = Command::new(&slangc)
            .arg(&src)
            .args(["-target", "spirv"])
            .args(["-profile", "spirv_1_5"])
            .arg("-emit-spirv-directly")
            .arg("-fvk-use-entrypoint-name")
            // The primitives are `#[repr(C)]` structs written by Rust and read
            // here as a structured buffer; C layout is what makes them agree.
            .arg("-fvk-use-c-layout")
            .args(["-I", shader_dir.to_str().unwrap()])
            .args(["-entry", entry])
            .args(["-stage", stage])
            .args(["-o", out.to_str().unwrap()])
            .status()
            .unwrap_or_else(|e| {
                panic!(
                    "could not run `{slangc}`: {e}\n\
                     nespaint compiles its shaders at build time, so Slang is \
                     required to build it. Install Slang 2026.14.1 or newer, or \
                     point $SLANGC at the binary."
                )
            });

        assert!(status.success(), "slangc failed on {file}:{entry}");
    }
}
