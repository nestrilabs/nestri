//! Compiles every shader to SPIR-V at build time.
//!
//! The shaders used to be WGSL strings handed to `naga` at *runtime*, which
//! meant a syntax error in a shader was a runtime failure on a customer's
//! machine rather than a build failure here. `slangc` is a hard build
//! dependency for exactly that reason: a build that cannot compile the shaders
//! must not produce a binary that discovers it later.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Every entry point the crate creates a shader module from, as
/// `(source file, entry point, stage)`.
///
/// Listed rather than discovered: a shader that stops being referenced should
/// stop being compiled, and a new entry point should be a deliberate line here.
const ENTRY_POINTS: &[(&str, &str, &str)] = &[
    ("cas.slang", "vs", "vertex"),
    ("cas.slang", "cas_fs", "fragment"),
    ("easu.slang", "vs", "vertex"),
    ("easu.slang", "easu_fs", "fragment"),
    ("deblock.slang", "deblock", "compute"),
    ("deband.slang", "deband", "compute"),
    ("blit.slang", "vs_main", "vertex"),
    ("blit.slang", "fs_main", "fragment"),
    ("yuv_convert.slang", "yuv_to_rgba", "compute"),
    ("yuv_convert_planar.slang", "yuv_planar_to_rgba", "compute"),
    ("cursor_dot.slang", "cursor_vs", "vertex"),
    ("cursor_dot.slang", "cursor_fs", "fragment"),
    ("cursor_tex.slang", "cursor_tex_vs", "vertex"),
    ("cursor_tex.slang", "cursor_tex_fs", "fragment"),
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
            // PSO creation looks the entry point up by the name written here,
            // so it must survive compilation.
            .arg("-fvk-use-entrypoint-name")
            // Shared POD structures are written by Rust and read by Slang; C
            // layout is what makes the two agree.
            .arg("-fvk-use-c-layout")
            // WGSL's NDC has +Y up and Vulkan's has +Y down. `naga` inserted
            // that flip on the way to SPIR-V and `slangc` does not, so every
            // position expression in these shaders — written in the Y-up space
            // they were ported from — needs inverting on the way out. As a
            // compiler flag rather than a line in each vertex shader, because
            // the failure is the whole frame upside down and a new shader would
            // have to remember.
            .arg("-fvk-invert-y")
            .args(["-matrix-layout-row-major"])
            .args(["-I", shader_dir.to_str().unwrap()])
            .args(["-entry", entry])
            .args(["-stage", stage])
            .args(["-o", out.to_str().unwrap()])
            .status()
            .unwrap_or_else(|e| {
                panic!(
                    "could not run `{slangc}`: {e}\n\
                     nesrecon compiles its shaders at build time, so Slang is \
                     required to build it. Install Slang 2026.14.1 or newer, or \
                     point $SLANGC at the binary."
                )
            });

        assert!(status.success(), "slangc failed on {file}:{entry}");
    }
}
