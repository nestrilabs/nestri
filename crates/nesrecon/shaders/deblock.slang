// Deblocking: removing the steps a block transform leaves at its own edges.
//
// The thing that makes this tractable is that a blocking artefact has a known
// *position*. It appears where a transform block ended and the next began, and
// nowhere else. Content cannot tell you the same thing: a faint step in a smooth
// region and a faint texture in a smooth region are the same signal, so a filter
// that decides from content alone has to blur both. That is what the previous
// version of this shader did — a 7x7 bilateral over every pixel, gated on
// variance and laplacian scores — and it is why detail went missing in exactly
// the low-contrast places worth keeping. Sharpening afterwards cannot bring it
// back; the information was gone before CAS ran.
//
// So this filters only across block boundaries, only pixels immediately either
// side of one, and only when the signal has the specific shape a blocking
// artefact has: a step at the boundary with flat ground on both sides. Block
// interiors are never read into an average and never written to. Whatever detail
// lives there is safe by construction rather than by heuristic.
//
// The decision and the correction are H.264's own (8.7.2.3, the normal filter),
// which is the same test the encoder's in-loop filter applied — this is cleaning
// up what that left behind, so it may as well use the same notion of "edge".

struct Params {
    float2 resolution;
    float strength;
    float edge_threshold;
    /// Smallest grid the stream's own loop filter works on, in pixels. H.264
    /// and AV1 filter 4x4 edges; H.265 never does, so filtering at 4 there
    /// touches pixels that cannot carry a boundary.
    float grid_min;
    /// Largest coding unit: 16 for a macroblock, 64 for a CTU or superblock.
    /// Its edges carry the worst discontinuities and take the full correction.
    float grid_max;
    float2 _pad;
};

[[vk::binding(0, 0)]] Texture2D<float4> input_tex;
[[vk::binding(1, 0)]] [[vk::image_format("rgba16f")]] RWTexture2D<float4> output;
// The pass root: one small payload copied with the draw, rather than a uniform
// buffer with its own allocation, mapping and dirty flag. Nothing here outlives
// the command that carries it.
[[vk::push_constant]] ConstantBuffer<Params> params;

float luma(float3 c) {
    return dot(c, float3(0.2126, 0.7152, 0.0722));
}

float3 load(int2 pos) {
    let hi = int2(params.resolution) - int2(1, 1);
    return input_tex.Load(int3(clamp(pos, int2(0, 0), hi), 0)).rgb;
}

/// How much of a boundary sits at coordinate `c`.
///
/// Every codec here splits the picture on nested powers of two, so the largest
/// power of two dividing `c` says which level of the hierarchy this boundary
/// belongs to: a coding-unit edge, or a small transform edge inside one. The
/// bigger the unit, the bigger the discontinuity it can leave, so the weight
/// rises with it — logarithmically, because the hierarchy is.
///
/// The bounds come from the stream's codec rather than being hardcoded, because
/// they genuinely differ: a 4-pixel boundary is real in H.264 and AV1 and does
/// not exist in H.265, and a 64-pixel one is a CTU edge in H.265 but nothing in
/// particular in H.264.
float boundary_weight(int c) {
    // There is no block before the first sample, so no boundary either.
    if (c == 0) {
        return 0.0;
    }
    let mn = int(params.grid_min);
    let mx = int(params.grid_max);
    if (c % mn != 0) {
        return 0.0;
    }
    int g = mn;
    while (g * 2 <= mx && c % (g * 2) == 0) {
        g = g * 2;
    }
    if (mx <= mn) {
        return 1.0;
    }
    let t = log2(float(g) / float(mn)) / log2(float(mx) / float(mn));
    return lerp(0.35, 1.0, t);
}

/// The correction this pixel receives from the boundary on one axis, or zero.
///
/// `step` is the unit vector across the boundary. A pixel is either `q0` (the
/// first sample after a boundary) or `p0` (the last before one) and cannot be
/// both, since the smallest grid checked is four wide.
float3 edge_delta(int2 pos, int2 step, int coord) {
    float w = boundary_weight(coord);
    bool is_q0 = true;
    if (w == 0.0) {
        w = boundary_weight(coord + 1);
        is_q0 = false;
        if (w == 0.0) {
            return float3(0.0);
        }
    }

    float3 p0;
    float3 p1;
    float3 q0;
    float3 q1;
    if (is_q0) {
        q0 = load(pos);
        q1 = load(pos + step);
        p0 = load(pos - step);
        p1 = load(pos - step * 2);
    } else {
        p0 = load(pos);
        p1 = load(pos - step);
        q0 = load(pos + step);
        q1 = load(pos + step * 2);
    }

    // Decisions on luma only. Letting a chroma channel be filtered while its
    // neighbours are not shifts hue, which is more visible than the step being
    // removed — the same reason deband decides once for all three.
    let d = abs(luma(q0) - luma(p0));   // the step across the boundary
    let dp = abs(luma(p1) - luma(p0));  // variation inside the near block
    let dq = abs(luma(q1) - luma(q0));  // variation inside the far block

    let alpha = params.edge_threshold;
    let beta = alpha * 0.4;  // H.264's tables sit near this ratio

    // Three ways to not be a blocking artefact, and a real edge fails the first
    // one. Texture inside the blocks fails the next two. A gradient that simply
    // continues through the boundary fails the last, because it varies as much
    // inside a block as it does across the edge — which is precisely what
    // separates a gradient from a step, and what a variance test cannot see.
    if (d >= alpha || dp >= beta || dq >= beta || d <= max(dp, dq)) {
        return float3(0.0);
    }

    // H.264's normal filter. The clamp is what keeps this from being a blur:
    // no pixel can move further than `tc`, however wrong the estimate is.
    let tc = alpha * 0.5 * params.strength * w;
    let delta = clamp((4.0 * (q0 - p0) + (p1 - q1)) / 8.0, float3(-tc), float3(tc));

    // p0 moves toward q0, q0 toward p0, by the same amount.
    if (is_q0) {
        return -delta;
    }
    return delta;
}

[shader("compute")]
[numthreads(8, 8, 1)]
void deblock(uint3 id : SV_DispatchThreadID) {
    let pos = int2(id.xy);
    if (pos.x >= int(params.resolution.x) || pos.y >= int(params.resolution.y)) {
        return;
    }

    let centre = input_tex.Load(int3(pos, 0));

    // Vertical and horizontal boundaries are independent, and a pixel in a block
    // corner sits on one of each. Summing the two corrections rather than
    // filtering in sequence costs a little accuracy exactly at corners and saves
    // a second pass over the whole frame.
    float3 value = centre.rgb;
    value += edge_delta(pos, int2(1, 0), pos.x);
    value += edge_delta(pos, int2(0, 1), pos.y);

    output[pos] = float4(value, centre.a);
}
