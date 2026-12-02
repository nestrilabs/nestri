// Backdrop blur: what is already drawn under a shape, blurred, painted back
// inside it. After zui's (gpui_wgpu/src/shaders.wgsl, `fs_blur_pass`; Apache-2.0):
// the region is copied out downsampled, blurred by a separable Gaussian in two
// passes between two scratch images, and composited back through the shape's
// rounded rectangle. See backdrop.rs for the passes around these shaders.

#include "sdf.slangh"

[[vk::binding(0, 0)]] Sampler2D source;

// --- the two blur passes -------------------------------------------------------

struct BlurPush {
    // (1, 0) then (0, 1).
    float2 direction;
    // One scratch texel in UV.
    float2 texel;
    // The region's far corner in UV: the scratch is larger than any one region.
    float2 uv_max;
    float sigma;
    float radius;
};

[[vk::push_constant]] ConstantBuffer<BlurPush> blur;

struct Varying {
    float4 position : SV_Position;
};

// The four corners of the viewport, as a strip.
[shader("vertex")]
Varying vs_blur(uint vertex_id: SV_VertexID) {
    float2 u = float2(float(vertex_id & 1u), float((vertex_id >> 1u) & 1u));
    Varying o;
    o.position = float4(u * 2.0 - 1.0, 0.0, 1.0);
    return o;
}

[shader("fragment")]
float4 fs_blur(Varying input) : SV_Target {
    float2 uv = input.position.xy * blur.texel;
    float2 lo = blur.texel * 0.5;
    float2 hi = blur.uv_max - blur.texel * 0.5;
    float4 sum = float4(0.0);
    float total = 0.0;
    int r = int(blur.radius);
    for (int i = -r; i <= r; i++) {
        float w = exp(-float(i * i) / (2.0 * blur.sigma * blur.sigma));
        sum += source.SampleLevel(clamp(uv + blur.direction * blur.texel * float(i), lo, hi), 0.0) * w;
        total += w;
    }
    return sum / total;
}

// --- compositing back through the shape ---------------------------------------

struct CompositePush {
    float2 viewport;
    float2 _pad;
    // The shape, in target pixels.
    float4 bounds;
    float4 radii;
    float exponent;
    float3 _pad2;
    // The region that was copied out, in target pixels, and how much of the
    // scratch it fills in UV.
    float4 region;
    float2 uv_max;
    float2 _pad3;
};

[[vk::push_constant]] ConstantBuffer<CompositePush> composite;

[shader("vertex")]
Varying vs_composite(uint vertex_id: SV_VertexID) {
    float2 u = float2(float(vertex_id & 1u), float((vertex_id >> 1u) & 1u));
    float2 p = composite.bounds.xy - 1.0 + u * (composite.bounds.zw + 2.0);
    Varying o;
    o.position = float4(p / composite.viewport * 2.0 - 1.0, 0.0, 1.0);
    return o;
}

[shader("fragment")]
float4 fs_composite(Varying input) : SV_Target {
    float2 p = input.position.xy;
    Bounds b;
    b.origin = composite.bounds.xy;
    b.size = composite.bounds.zw;
    float cover = coverage(rounded_rect_sdf(p, b, composite.radii, composite.exponent));
    float2 uv = (p - composite.region.xy) / composite.region.zw * composite.uv_max;
    return source.SampleLevel(uv, 0.0) * cover;
}
