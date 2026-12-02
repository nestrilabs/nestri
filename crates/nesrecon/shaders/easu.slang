#include "fullscreen.slangh"

struct EASUUniforms {
    /// FSR1's first constant vector: `xy` is the input-to-output scale and `zw`
    /// the half-pixel term that turns an integer output index into a source
    /// coordinate. FSR1 derives four such vectors; this filter reads only the
    /// first, so the other three are not carried.
    float4 con0;
    float2 output_resolution;
    float2 _pad;
};

[[vk::binding(0, 0)]] Texture2D<float4> input_tex;
// Declared to match the descriptor set layout; EASU reads exact texels only —
// see `easu_texel`.
[[vk::binding(1, 0)]] SamplerState input_sampler;
// The pass root: one small payload copied with the draw, rather than a uniform
// buffer with its own allocation, mapping and dirty flag. Nothing here outlives
// the command that carries it.
[[vk::push_constant]] ConstantBuffer<EASUUniforms> u;

/// One tap, as an exact texel.
///
/// This was a LINEAR sample at `p0 ± half a texel` — an attempt to emulate
/// `textureGather` with four ordinary samples. It does not emulate it: a
/// bilinear sample taken exactly on a texel corner returns the *average of the
/// four surrounding texels*, so every one of EASU's twelve taps was a 2x2 box
/// blur of the tap it was supposed to be.
///
/// Two consequences, both measured. The filter came out much softer than EASU
/// is, losing to a plain bilinear upscale by ~6 dB. And `min4`/`max4` — the
/// deringing clamp's bounds — were averages rather than texel values, so the
/// clamp bounded the output to an interval unrelated to the real local range:
/// 2.1% of output pixels landed outside the source's 2x2 range, by up to 179
/// levels, in a filter whose last operation exists to make that impossible.
///
/// `Load` is what the gather variant does, exactly, with no sampler.
float3 easu_texel(int2 base, int2 d, int2 dims) {
    let c = clamp(base + d, int2(0, 0), dims - int2(1, 1));
    return input_tex.Load(int3(c, 0)).rgb;
}

void easu_tap(
    inout float3 aC,
    inout float aW,
    float2 off, float2 dir, float2 len,
    float lob, float clp, float3 c
) {
    let v = float2(dot(off, dir), dot(off, float2(-dir.y, dir.x))) * len;
    let d2 = min(dot(v, v), clp);
    let wB = 0.4 * d2 - 1.0;
    let wA = lob * d2 - 1.0;
    let w = (1.5625 * wB * wB - 0.5625) * wA * wA;
    aC += c * w;
    aW += w;
}

void easu_set(
    inout float2 dir,
    inout float len,
    float w, float lA, float lB, float lC, float lD, float lE
) {
    let lenX = max(abs(lD - lC), abs(lC - lB));
    let dirX = lD - lB;
    dir.x += dirX * w;
    let lx = clamp(abs(dirX) / lenX, 0.0, 1.0);
    len += lx * lx * w;

    let lenY = max(abs(lE - lC), abs(lC - lA));
    let dirY = lE - lA;
    dir.y += dirY * w;
    let ly = clamp(abs(dirY) / lenY, 0.0, 1.0);
    len += ly * ly * w;
}

float approx_luma(float3 c) {
    return c.g + 0.5 * (c.r + c.b);
}

[shader("vertex")]
VSOut vs(uint i : SV_VertexID) {
    return fullscreen_triangle(i);
}

[shader("fragment")]
float4 easu_fs(VSOut input) : SV_Target {
    let uv = input.uv;

    // FSR1 takes `ip` as the *integer* pixel index; `con0.zw` carries the
    // half-pixel term that turns it into the output pixel's centre. `uv` is
    // interpolated at pixel centres, so `uv * res` is `px + 0.5` and passing it
    // straight through applied the half-pixel offset twice.
    let ip = floor(uv * u.output_resolution);
    let pp_full = ip * u.con0.xy + u.con0.zw;
    let fp = floor(pp_full);
    let pp = pp_full - fp;

    uint2 dim;
    input_tex.GetDimensions(dim.x, dim.y);
    let dims = int2(dim);
    let base = int2(fp);

    //     b c
    //   e f g h
    //   i j k l
    //     n o
    let bC = easu_texel(base, int2( 0, -1), dims); let bL = approx_luma(bC);
    let cC = easu_texel(base, int2( 1, -1), dims); let cL = approx_luma(cC);
    let eC = easu_texel(base, int2(-1,  0), dims); let eL = approx_luma(eC);
    let fC = easu_texel(base, int2( 0,  0), dims); let fL = approx_luma(fC);
    let gC = easu_texel(base, int2( 1,  0), dims); let gL = approx_luma(gC);
    let hC = easu_texel(base, int2( 2,  0), dims); let hL = approx_luma(hC);
    let iC = easu_texel(base, int2(-1,  1), dims); let iL = approx_luma(iC);
    let jC = easu_texel(base, int2( 0,  1), dims); let jL = approx_luma(jC);
    let kC = easu_texel(base, int2( 1,  1), dims); let kL = approx_luma(kC);
    let lC = easu_texel(base, int2( 2,  1), dims); let lL = approx_luma(lC);
    let nC = easu_texel(base, int2( 0,  2), dims); let nL = approx_luma(nC);
    let oC = easu_texel(base, int2( 1,  2), dims); let oL = approx_luma(oC);

    float2 dir = float2(0.0);
    float len = 0.0;

    easu_set(dir, len, (1.0 - pp.x) * (1.0 - pp.y), bL, eL, fL, gL, jL);
    easu_set(dir, len, pp.x * (1.0 - pp.y), cL, fL, gL, hL, kL);
    easu_set(dir, len, (1.0 - pp.x) * pp.y, fL, iL, jL, kL, nL);
    easu_set(dir, len, pp.x * pp.y, gL, jL, kL, lL, oL);

    let dir2 = dir * dir;
    let dirR_sq = dir2.x + dir2.y;
    let zro = dirR_sq < (1.0 / 32768.0);
    let dirR = zro ? 1.0 : rsqrt(dirR_sq);
    dir = (zro ? float2(1.0, dir.y) : dir) * dirR;

    len = len * 0.5;
    len *= len;

    let stretch = dot(dir, dir) / max(abs(dir.x), abs(dir.y));
    let len2 = float2(1.0 + (stretch - 1.0) * len, 1.0 - 0.5 * len);
    let lob = 0.5 - 0.29 * len;
    let clp = 1.0 / lob;

    let min4 = min(min(fC, gC), min(jC, kC));
    let max4 = max(max(fC, gC), max(jC, kC));

    float3 aC = float3(0.0);
    float aW = 0.0;

    easu_tap(aC, aW, float2( 0, -1) - pp, dir, len2, lob, clp, bC);
    easu_tap(aC, aW, float2( 1, -1) - pp, dir, len2, lob, clp, cC);
    easu_tap(aC, aW, float2(-1,  1) - pp, dir, len2, lob, clp, iC);
    easu_tap(aC, aW, float2( 0,  1) - pp, dir, len2, lob, clp, jC);
    easu_tap(aC, aW, float2( 0,  0) - pp, dir, len2, lob, clp, fC);
    easu_tap(aC, aW, float2(-1,  0) - pp, dir, len2, lob, clp, eC);
    easu_tap(aC, aW, float2( 1,  1) - pp, dir, len2, lob, clp, kC);
    easu_tap(aC, aW, float2( 2,  1) - pp, dir, len2, lob, clp, lC);
    easu_tap(aC, aW, float2( 2,  0) - pp, dir, len2, lob, clp, hC);
    easu_tap(aC, aW, float2( 1,  0) - pp, dir, len2, lob, clp, gC);
    easu_tap(aC, aW, float2( 1,  2) - pp, dir, len2, lob, clp, oC);
    easu_tap(aC, aW, float2( 0,  2) - pp, dir, len2, lob, clp, nC);

    let pix = min(max4, max(min4, aC / aW));
    return float4(pix, 1.0);
}
