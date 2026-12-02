#include "fullscreen.slangh"

struct CASUniforms {
    float2 resolution;
    float sharpness;
    float _pad;
};

[[vk::binding(0, 0)]] Texture2D<float4> input_tex;
// Bound by the descriptor set but never sampled: CAS reads exact texels. The
// declaration stays so the shader's interface matches the layout it is created
// against rather than matching by accident.
[[vk::binding(1, 0)]] SamplerState input_sampler;
// The pass root: one small payload copied with the draw, rather than a uniform
// buffer with its own allocation, mapping and dirty flag. Nothing here outlives
// the command that carries it.
[[vk::push_constant]] ConstantBuffer<CASUniforms> u;

float luma(float3 c) {
    return dot(c, float3(0.2126, 0.7152, 0.0722));
}

float3 load_at(int2 pos) {
    return input_tex.Load(int3(pos, 0)).rgb;
}

[shader("vertex")]
VSOut vs(uint i : SV_VertexID) {
    return fullscreen_triangle(i);
}

[shader("fragment")]
float4 cas_fs(VSOut input) : SV_Target {
    let uv = input.uv;
    let pos = int2(uv * u.resolution);

    let a  = load_at(pos + int2( 0, -1));
    let b  = load_at(pos + int2(-1,  0));
    let c  = load_at(pos);
    let d  = load_at(pos + int2( 1,  0));
    let e  = load_at(pos + int2( 0,  1));

    let a2 = load_at(pos + int2( 0, -2));
    let b2 = load_at(pos + int2(-2,  0));
    let d2 = load_at(pos + int2( 2,  0));
    let e2 = load_at(pos + int2( 0,  2));

    let tl = load_at(pos + int2(-1, -1));
    let tr = load_at(pos + int2( 1, -1));
    let bl = load_at(pos + int2(-1,  1));
    let br = load_at(pos + int2( 1,  1));

    let mn = min(a, min(b, min(d, min(e, min(tl, min(tr, min(bl, br)))))));
    let mx = max(a, max(b, max(d, max(e, max(tl, max(tr, max(bl, br)))))));

    let contrast = luma(mx) - luma(mn);
    let adapt = 1.0 - smoothstep(0.05, 0.4, contrast);

    let inner_avg = (a + b + d + e) * 0.25;
    let outer_avg = (a2 + b2 + d2 + e2) * 0.25;
    let diag_avg = (tl + tr + bl + br) * 0.25;
    let blur = inner_avg * 0.5 + diag_avg * 0.3 + outer_avg * 0.2;

    let detail = c - blur;
    let strength = u.sharpness * (0.5 + 2.0 * adapt);
    let result = c + detail * strength;

    let overshoot = 0.05 * u.sharpness;
    let clamp_min = mn - overshoot;
    let clamp_max = mx + overshoot;

    return float4(clamp(result, clamp_min, clamp_max), 1.0);
}
