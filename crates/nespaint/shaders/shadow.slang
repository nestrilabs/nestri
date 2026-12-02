// A Gaussian-blurred rounded rectangle, ported from gpui's `fs_shadow`
// (gpui_wgpu/src/shaders.wgsl, Apache-2.0): exact along X by the error
// function, four samples along Y. Its corner is circular; a superellipse
// corner under a blur of this size is not distinguishable, and the reference's
// shadows fit this model to under 0.4 of an 8-bit alpha step.

#include "common.slangh"

struct Shadow {
    Bounds bounds;
    Corners corners;
    float4 color;
    float sigma;
    float inset;
    float2 offset;
    float spread;
    float3 _pad;
};

[[vk::binding(0, 0)]] StructuredBuffer<Shadow> shadows;

static const float PI = 3.14159265358979;

float gaussian(float x, float sigma) {
    return exp(-(x * x) / (2.0 * sigma * sigma)) / (sqrt(2.0 * PI) * sigma);
}

float2 erf2(float2 v) {
    float2 s = sign(v);
    float2 a = abs(v);
    float2 r1 = 1.0 + (0.278393 + (0.230389 + (0.000972 + 0.078108 * a) * a) * a) * a;
    float2 r2 = r1 * r1;
    return s - s / (r2 * r2);
}

float blur_along_x(float x, float y, float sigma, float corner, float2 half_size) {
    float delta = min(half_size.y - corner - abs(y), 0.0);
    float curved = half_size.x - corner + sqrt(max(0.0, corner * corner - delta * delta));
    float2 integral = 0.5 + 0.5 * erf2((x + float2(-curved, curved)) * (sqrt(0.5) / sigma));
    return integral.y - integral.x;
}

struct ShadowVarying {
    float4 position : SV_Position;
    nointerpolation uint id : ID;
};

[shader("vertex")]
ShadowVarying vs_shadow(uint vertex_id: SV_VertexID, uint instance_id: SV_VulkanInstanceID) {
    Shadow s = shadows[instance_id];
    Bounds b = scaled(s.bounds);
    // Room for the tail: past 3σ the Gaussian is below one 8-bit step. An
    // inner shadow never leaves its shape.
    float margin = s.inset != 0.0 ? 1.0 : 3.0 * s.sigma * globals.scale + 1.0;
    float2 p = b.origin - margin + unit_vertex(vertex_id) * (b.size + 2.0 * margin);
    ShadowVarying o;
    o.position = to_clip(p);
    o.id = instance_id;
    return o;
}

// How much of a blurred rounded rectangle covers `p`; all in pixels.
float blurred(float2 p, Bounds b, float4 radii, float sigma) {
    if (sigma <= 0.0) {
        return coverage(rounded_rect_sdf(p, b, radii, 2.0));
    }
    float2 half_size = b.size * 0.5;
    float2 center_to_point = p - (b.origin + half_size);
    float corner = min(pick_radius(center_to_point, radii), min(half_size.x, half_size.y));
    float low = center_to_point.y - half_size.y;
    float high = center_to_point.y + half_size.y;
    float start = clamp(-3.0 * sigma, low, high);
    float end = clamp(3.0 * sigma, low, high);
    float step = (end - start) / 4.0;
    float y = start + step * 0.5;
    float alpha = 0.0;
    for (int i = 0; i < 4; i++) {
        alpha += blur_along_x(center_to_point.x, center_to_point.y - y, sigma, corner, half_size)
            * gaussian(y, sigma) * step;
        y += step;
    }
    return alpha;
}

[shader("fragment")]
float4 fs_shadow(ShadowVarying input) : SV_Target {
    Shadow s = shadows[input.id];
    float2 p = input.position.xy;
    Bounds b = scaled(s.bounds);
    float sigma = s.sigma * globals.scale;
    float4 radii = s.corners.radii * globals.scale;
    float alpha;
    if (s.inset != 0.0) {
        // Inside the shape, outside its blurred, moved, shrunk copy.
        float spread = s.spread * globals.scale;
        Bounds hole;
        hole.origin = b.origin + s.offset * globals.scale + spread;
        hole.size = max(b.size - 2.0 * spread, 0.0);
        float inside = coverage(rounded_rect_sdf(p, b, radii, s.corners.exponent));
        alpha = inside * (1.0 - blurred(p, hole, max(radii - spread, 0.0), sigma));
    } else {
        alpha = blurred(p, b, radii, sigma);
    }
    return premultiply(float4(s.color.rgb, s.color.a * alpha)) * edge_fade(p);
}
