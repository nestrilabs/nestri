// Three-plane YCbCr to RGBA, for PyroWave's planes: Y, Cb and Cr as separate
// single-component images, chroma at full resolution (4:4:4) or half in both
// directions (4:2:0).
//
// The two-plane converter beside this reads interleaved chroma, which is the
// shape every hardware decoder produces; nespyro produces planes. A second
// entry point rather than a branch in the first, so the hardware path's output
// cannot move because this one exists.
//
// The planes are padded to the codec's alignment. Loads are by texel
// coordinate, so the padding is simply never read.

[[vk::binding(0, 0)]] Texture2D<float4> y_tex;
[[vk::binding(1, 0)]] Texture2D<float4> cb_tex;
[[vk::binding(2, 0)]] Texture2D<float4> cr_tex;
[[vk::binding(3, 0)]] [[vk::image_format("rgba16f")]] RWTexture2D<float4> rgba_out;

struct Params {
    uint content_width;
    uint content_height;
    // Matches `ColourSpace::matrix_id`.
    uint matrix;
    // How far chroma is subsampled, as a shift: 0 for 4:4:4, 1 for 4:2:0.
    uint chroma_shift;
    // (luma offset, luma scale, chroma centre, chroma scale), as the two-plane
    // converter takes it; see `range_coefficients`.
    float4 range;
};

[[vk::binding(4, 0)]] ConstantBuffer<Params> params;

// The running peak, shared with the two-plane converter: it describes the
// stream, not the path a frame took.
[[vk::binding(5, 0)]] RWStructuredBuffer<uint> peak;

[shader("compute")]
[numthreads(8, 8, 1)]
void yuv_planar_to_rgba(uint3 gid : SV_DispatchThreadID) {
    let x = gid.x;
    let y = gid.y;
    if (x >= params.content_width || y >= params.content_height) {
        return;
    }

    let shift = params.chroma_shift;
    let y_raw = y_tex.Load(int3(int(x), int(y), 0)).r;
    let cb_raw = cb_tex.Load(int3(int(x >> shift), int(y >> shift), 0)).r;
    let cr_raw = cr_tex.Load(int3(int(x >> shift), int(y >> shift), 0)).r;

    let y_val = (y_raw - params.range.x) * params.range.y;
    let u = (cb_raw - params.range.z) * params.range.w;
    let v = (cr_raw - params.range.z) * params.range.w;

    float r;
    float g;
    float b;
    if (params.matrix == 1u) {
        // BT.2020 non-constant-luminance.
        r = y_val + 1.4746 * v;
        g = y_val - 0.16455313 * u - 0.57135313 * v;
        b = y_val + 1.8814 * u;
    } else {
        // BT.709.
        r = y_val + 1.5748 * v;
        g = y_val - 0.1873 * u - 0.4681 * v;
        b = y_val + 1.8556 * u;
    }

    let out_rgb = float3(clamp(r, 0.0, 1.0), clamp(g, 0.0, 1.0), clamp(b, 0.0, 1.0));
    rgba_out[int2(int(x), int(y))] = float4(out_rgb, 1.0);

    let light = max(out_rgb.r, max(out_rgb.g, out_rgb.b));
    uint previous;
    InterlockedMax(peak[0], uint(light * 65535.0 + 0.5), previous);
}
