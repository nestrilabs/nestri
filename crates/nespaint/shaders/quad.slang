#include "common.slangh"

struct Quad {
    Bounds bounds;
    Corners corners;
    float border_width;
    float has_side_border;
    float2 _pad;
    Fill background;
    Fill border;
    float4 side_border;
    // edge, edge_width, glow, glow_depth; angle, spread, pad, pad
    float4 specular;
    float4 specular2;
};

static const float SQRT2 = 1.41421356;

// aave's liquid-glass highlight (aave.design, `function o`): a rim brightest
// where the edge normal lines up with the light, and a glow lobe at the lit
// corners. `d` is the signed distance in pixels, negative inside.
float specular(Quad q, float2 p, Bounds b, float4 radii, float d) {
    float edge_s = q.specular.x;
    float glow_s = q.specular.z;
    if (edge_s == 0.0 && glow_s == 0.0) {
        return 0.0;
    }
    float2 half_size = b.size * 0.5;
    float2 c = p - (b.origin + half_size);
    float2 light = float2(cos(q.specular2.x), sin(q.specular2.x));

    // The edge's outward normal: through a corner's arc, from its centre.
    float r = min(pick_radius(c, radii), min(half_size.x, half_size.y));
    float2 cc = abs(c) - (half_size - r);
    float2 n;
    if (cc.x > 0.0 && cc.y > 0.0) {
        n = normalize(cc) * sign(c);
    } else {
        n = cc.x > cc.y ? float2(sign(c.x), 0.0) : float2(0.0, sign(c.y));
    }
    float rim_w = max(q.specular.y * globals.scale, 1e-3);
    float rim = abs(edge_s) * saturate(1.0 + d / rim_w) * pow(abs(dot(n, light)), 1.5);

    // The glow uses the point's position over the half-size, as aave does, so
    // it peaks at the corners on the light's diagonal.
    float spread = max(q.specular2.y, 1e-3);
    float e = abs(dot(clamp(c / half_size, -1.0, 1.0), light));
    float depth = max(q.specular.w * globals.scale, 1e-3);
    float band = saturate(1.0 + d / depth);
    float glow = abs(glow_s) * pow(saturate((e - (1.0 - spread) * SQRT2) / (spread * SQRT2)), 1.5) * band;
    return min(1.0, rim + glow) * (edge_s + glow_s < 0.0 ? -1.0 : 1.0);
}

[[vk::binding(0, 0)]] StructuredBuffer<Quad> quads;

struct QuadVarying {
    float4 position : SV_Position;
    nointerpolation uint id : ID;
};

[shader("vertex")]
QuadVarying vs_quad(uint vertex_id: SV_VertexID, uint instance_id: SV_VulkanInstanceID) {
    Quad q = quads[instance_id];
    Bounds b = scaled(q.bounds);
    // One pixel of margin so the antialiased edge is not cut by the geometry.
    float2 p = b.origin - 1.0 + unit_vertex(vertex_id) * (b.size + 2.0);
    QuadVarying o;
    o.position = to_clip(p);
    o.id = instance_id;
    return o;
}

[shader("fragment")]
float4 fs_quad(QuadVarying input) : SV_Target {
    Quad q = quads[input.id];
    float2 p = input.position.xy;
    Bounds b = scaled(q.bounds);
    float4 radii = q.corners.radii * globals.scale;
    float n = q.corners.exponent;

    float sdf = rounded_rect_sdf(p, b, radii, n);
    float outer = coverage(sdf);
    float4 color = premultiply(sample_fill(q.background, p, b));

    if (q.border_width > 0.0) {
        float bw = q.border_width * globals.scale;
        Bounds inner_b;
        inner_b.origin = b.origin + bw;
        inner_b.size = b.size - 2.0 * bw;
        float inner = coverage(rounded_rect_sdf(p, inner_b, max(radii - bw, 0.0), n));
        float4 border = premultiply(sample_fill(q.border, p, b));
        if (q.has_side_border > 0.0) {
            // How much this point belongs to a left or right edge: 1 along
            // them, 0 along the top and bottom, by angle through a corner.
            float2 half_size = b.size * 0.5;
            float2 c = abs(p - (b.origin + half_size));
            float r = pick_radius(p - (b.origin + half_size), radii);
            float2 cc = max(c - (half_size - r), 0.0);
            float side;
            if (cc.x > 0.0 && cc.y > 0.0) {
                side = cc.x / (cc.x + cc.y);
            } else {
                side = (half_size.x - c.x) < (half_size.y - c.y) ? 1.0 : 0.0;
            }
            border = lerp(border, premultiply(q.side_border), side);
        }
        // The border is what lies between the two edges; the background shows
        // through only inside the inner one.
        color = lerp(border, color, inner);
    }
    float h = specular(q, p, b, radii, sdf);
    if (h > 0.0) {
        color = float4(h, h, h, h) + color * (1.0 - h);
    } else if (h < 0.0) {
        color = float4(color.rgb * (1.0 + h), color.a);
    }
    return color * (outer * edge_fade(p));
}
