// Debanding: reconstructing gradients the encoder flattened into steps.
//
// A band is a step edge in a region that should have been smooth. The test for
// "should have been smooth" is that every neighbour at some distance agrees
// with the centre to within a threshold — if they do, the region carries no
// detail worth keeping and the average is a better estimate of the original
// gradient than the quantised centre is. If they do not, this is real content
// and nothing is touched.
//
// This removes the steps. It does not stop new ones appearing: that is dither's
// job, at the other end of the chain, where the quantisation actually happens.

struct Params {
    float2 resolution;
    float threshold;
    float radius;
};

[[vk::binding(0, 0)]] Texture2D<float4> input_tex;
[[vk::binding(1, 0)]] [[vk::image_format("rgba16f")]] RWTexture2D<float4> output;
// The pass root: one small payload copied with the draw, rather than a uniform
// buffer with its own allocation, mapping and dirty flag. Nothing here outlives
// the command that carries it.
[[vk::push_constant]] ConstantBuffer<Params> params;
[[vk::binding(2, 0)]] Texture2D<float4> noise_tex;

static const float TAU = 6.28318530718;

float maxc(float3 v) {
    return max(v.x, max(v.y, v.z));
}

float3 sample_at(int2 pos) {
    let hi = int2(params.resolution) - int2(1, 1);
    return input_tex.Load(int3(clamp(pos, int2(0, 0), hi), 0)).rgb;
}

[shader("compute")]
[numthreads(8, 8, 1)]
void deband(uint3 gid : SV_DispatchThreadID) {
    if (float(gid.x) >= params.resolution.x || float(gid.y) >= params.resolution.y) {
        return;
    }
    let pos = int2(int(gid.x), int(gid.y));
    let centre = input_tex.Load(int3(pos, 0));

    // Each pixel samples along its own axis. A fixed orientation would make the
    // reconstruction itself a visible pattern, and blue noise spreads the
    // orientations without clustering them the way a hash would.
    let angle = noise_tex.Load(int3(pos.x & 63, pos.y & 63, 0)).r * TAU;
    let dir = float2(cos(angle), sin(angle));
    let perp = float2(-dir.y, dir.x);

    float3 value = centre.rgb;

    // Two reaches. The short one repairs narrow steps; the long one spans the
    // wide, shallow gradients where banding is most visible. The threshold
    // tightens as the reach grows, because over a longer distance even real
    // content varies more, and a fixed threshold would start smearing it.
    for (int it = 1; it <= 2; it++) {
        let r = params.radius * float(it) * 0.5;
        let t = params.threshold / float(it);

        let a = sample_at(pos + int2(round(dir * r)));
        let b = sample_at(pos - int2(round(dir * r)));
        let c = sample_at(pos + int2(round(perp * r)));
        let d = sample_at(pos - int2(round(perp * r)));

        // One flatness decision for all three channels, not three independent
        // ones: letting a channel move while its neighbours hold shifts hue,
        // which is far more visible than the banding being removed.
        let deviation = max(
            max(maxc(abs(a - value)), maxc(abs(b - value))),
            max(maxc(abs(c - value)), maxc(abs(d - value)))
        );
        if (deviation < t) {
            value = (a + b + c + d) * 0.25;
        }
    }

    output[pos] = float4(value, centre.a);
}
