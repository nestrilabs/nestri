// Glyph and image sprites. Both atlases are storage buffers of packed bytes
// (see atlas.rs), read by index: no image, no sampler, no layout transition.

#include "common.slangh"

// --- contrast and gamma correction ----------------------------------------
// Ported from gpui (gpui_wgpu/src/shaders.wgsl, Apache-2.0), which adapted it
// from Windows Terminal's dwrite.hlsl (MIT). It exists for a target blended in
// its encoded values rather than linear light — which is exactly this one.

float color_brightness(float3 color) {
    return dot(color, float3(0.30, 0.59, 0.11));
}

float light_on_dark_contrast(float enhanced_contrast, float3 color) {
    float brightness = color_brightness(color);
    float multiplier = saturate(4.0 * (0.75 - brightness));
    return enhanced_contrast * multiplier;
}

float enhance_contrast(float alpha, float k) {
    return alpha * (k + 1.0) / (alpha * k + 1.0);
}

float apply_alpha_correction(float a, float b, float4 g) {
    float brightness_adjustment = g.x * b + g.y;
    float correction = brightness_adjustment * a + (g.z * b + g.w);
    return a + a * (1.0 - a) * correction;
}

float apply_contrast_and_gamma_correction(float sample, float3 color, float enhanced_contrast_factor, float4 gamma_ratios) {
    float enhanced_contrast = light_on_dark_contrast(enhanced_contrast_factor, color);
    float brightness = color_brightness(color);
    float contrasted = enhance_contrast(sample, enhanced_contrast);
    return apply_alpha_correction(contrasted, brightness, gamma_ratios);
}

// --- glyphs ------------------------------------------------------------------

struct GlyphSprite {
    Bounds bounds;
    float4 color;
    uint4 tile;
};

[[vk::binding(0, 0)]] StructuredBuffer<GlyphSprite> glyphs;
[[vk::binding(0, 1)]] StructuredBuffer<uint> mask_atlas;

struct SpriteVarying {
    float4 position : SV_Position;
    nointerpolation uint id : ID;
};

[shader("vertex")]
SpriteVarying vs_glyph(uint vertex_id: SV_VertexID, uint instance_id: SV_VulkanInstanceID) {
    Bounds b = scaled(glyphs[instance_id].bounds);
    SpriteVarying o;
    o.position = to_clip(b.origin + unit_vertex(vertex_id) * b.size);
    o.id = instance_id;
    return o;
}

uint mask_texel(uint x, uint y) {
    uint i = y * globals.mask_width + x;
    return (mask_atlas[i >> 2] >> ((i & 3u) * 8u)) & 0xffu;
}

[shader("fragment")]
float4 fs_glyph(SpriteVarying input) : SV_Target {
    GlyphSprite g = glyphs[input.id];
    Bounds b = scaled(g.bounds);
    int2 t = int2(floor(input.position.xy - round(b.origin)));
    t = clamp(t, int2(0, 0), int2(g.tile.zw) - 1);
    float sample = float(mask_texel(g.tile.x + uint(t.x), g.tile.y + uint(t.y))) / 255.0;
    float alpha = apply_contrast_and_gamma_correction(sample, g.color.rgb, globals.grayscale_contrast, globals.gamma_ratios);
    return premultiply(float4(g.color.rgb, g.color.a * alpha)) * edge_fade(input.position.xy);
}

// --- images ------------------------------------------------------------------

struct ImageSprite {
    Bounds bounds;
    Corners corners;
    uint4 tile;
    float opacity;
    float3 _pad;
};

[[vk::binding(0, 0)]] StructuredBuffer<ImageSprite> images;
[[vk::binding(0, 1)]] StructuredBuffer<uint> image_atlas;

[shader("vertex")]
SpriteVarying vs_image(uint vertex_id: SV_VertexID, uint instance_id: SV_VulkanInstanceID) {
    Bounds b = scaled(images[instance_id].bounds);
    float2 p = b.origin - 1.0 + unit_vertex(vertex_id) * (b.size + 2.0);
    SpriteVarying o;
    o.position = to_clip(p);
    o.id = instance_id;
    return o;
}

float4 image_texel(int2 t, uint4 tile) {
    t = clamp(t, int2(0, 0), int2(tile.zw) - 1);
    uint w = image_atlas[(tile.y + uint(t.y)) * globals.image_width + tile.x + uint(t.x)];
    return float4(float(w & 0xffu), float((w >> 8u) & 0xffu), float((w >> 16u) & 0xffu), float(w >> 24u)) / 255.0;
}

[shader("fragment")]
float4 fs_image(SpriteVarying input) : SV_Target {
    ImageSprite s = images[input.id];
    Bounds b = scaled(s.bounds);
    float2 p = input.position.xy;
    float cover = coverage(rounded_rect_sdf(p, b, s.corners.radii * globals.scale, s.corners.exponent));
    // Texel-centre bilinear, clamped inside the tile so a neighbour never bleeds in.
    float2 uv = (p - b.origin) / b.size * float2(s.tile.zw) - 0.5;
    int2 i = int2(floor(uv));
    float2 f = uv - float2(i);
    float4 c = lerp(lerp(image_texel(i, s.tile), image_texel(i + int2(1, 0), s.tile), f.x),
                    lerp(image_texel(i + int2(0, 1), s.tile), image_texel(i + int2(1, 1), s.tile), f.x), f.y);
    return c * (s.opacity * cover * edge_fade(p));
}
