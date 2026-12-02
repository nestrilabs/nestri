# nesrecon

The client reconstruction SDK: decode, the reconstruction pass chain, and the
present call as one boundary (decision 0039). `apps/nesvideo` is its harness.

Open work, and the numbers any change is judged against, are in
[TODO.md](TODO.md).

## Building

**Slang is a hard build dependency.** `build.rs` compiles every shader to
SPIR-V with `slangc` and embeds the result, so a shader that does not compile
fails the build here rather than the session on someone else's machine. Install
Slang 2026.14.1 or newer, or point `$SLANGC` at the binary.

```bash
slangc -v          # must print 2026.14.1 or newer
cargo build -p nesrecon
```

Shaders live in [`shaders/`](shaders). Every entry point the crate creates a
module from is listed in `build.rs`'s `ENTRY_POINTS` and exposed by
`src/vulkan/shaders.rs`; adding a shader means adding a line to each.

### Two Slang traps

**NDC handedness.** WGSL's NDC has **+Y up** and Vulkan's has **+Y down**.
`naga` inserted that flip on the way to SPIR-V; `slangc` does not. Every
position expression in this crate was written in the Y-up space, so `build.rs`
passes `-fvk-invert-y`. It is a compiler flag rather than a line in each vertex
shader because the failure is the whole frame upside down and a new shader would
have to remember. It also does not show up in a `--dump-frames` comparison of
the pass chain, because the passes are symmetric about it.

**`SV_VertexID` is not `gl_VertexIndex`.** HLSL excludes the draw's base vertex
where Vulkan includes it, so Slang lowers `SV_VertexID` as
`gl_VertexIndex - gl_BaseVertex` and the module declares the `DrawParameters`
capability. Every draw here passes a first vertex of zero, so the subtraction is
a no-op, but the capability is declared regardless — so the device enables
`shaderDrawParameters`. Without it the modules are undefined behaviour that
happens to work, which the validation layer reports as
`VUID-VkShaderModuleCreateInfo-pCode-08740`.
