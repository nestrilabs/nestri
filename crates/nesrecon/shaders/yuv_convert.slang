[[vk::binding(0, 0)]] Texture2D<float4> y_tex;
[[vk::binding(1, 0)]] Texture2D<float4> uv_tex;
[[vk::binding(2, 0)]] [[vk::image_format("rgba16f")]] RWTexture2D<float4> rgba_out;

struct Params {
    uint content_width;
    uint content_height;
    // Matches `ColourSpace::matrix_id`.
    uint matrix;
    uint _pad;
    // How to get from stored samples to signal values, as
    // (luma offset, luma scale, chroma centre, chroma scale). Derived on the
    // CPU by `range_coefficients` from the range and the bit depth, because
    // the limited-range chroma centre depends on the depth and the shader
    // cannot see it. Full range is (0, 1, 0.5, 1), which is a no-op.
    float4 range;
};

[[vk::binding(3, 0)]] ConstantBuffer<Params> params;

// The brightest colour component seen in any frame so far, as the signal value
// times 65535.
//
// A running maximum, never cleared, which is exactly what maximum content light
// level means: the brightest pixel the content contains. Monotonic, so it needs
// no synchronisation to read -- a torn read can only be behind, never wrong,
// and the next frame corrects it.
[[vk::binding(4, 0)]] RWStructuredBuffer<uint> peak;

[shader("compute")]
[numthreads(8, 8, 1)]
void yuv_to_rgba(uint3 gid : SV_DispatchThreadID) {
    let x = gid.x;
    let y = gid.y;
    if (x >= params.content_width || y >= params.content_height) {
        return;
    }

    let y_raw = y_tex.Load(int3(int(x), int(y), 0)).r;
    let uv_raw = uv_tex.Load(int3(int(x / 2u), int(y / 2u), 0)).rg;

    // One expression for both ranges: full range passes luma through and only
    // unbiases chroma, limited range additionally expands 16..235 and 16..240.
    // Branching here would cost more than the two multiplies it saved.
    let y_val = (y_raw - params.range.x) * params.range.y;
    let u = (uv_raw.r - params.range.z) * params.range.w;
    let v = (uv_raw.g - params.range.z) * params.range.w;

    float r;
    float g;
    float b;
    if (params.matrix == 1u) {
        // BT.2020 non-constant-luminance, which is what BT.2100 carries. Only
        // the matrix lives here; the PQ transfer stays in the signal, for the
        // swapchain colour space to interpret.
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

    // The per-pixel light level is the largest component, which is how
    // CTA-861 defines the thing this feeds. Alpha is not colour and is left
    // out; it is 1.0 on every frame and would pin the peak at maximum.
    let light = max(out_rgb.r, max(out_rgb.g, out_rgb.b));
    uint previous;
    InterlockedMax(peak[0], uint(light * 65535.0 + 0.5), previous);
}
