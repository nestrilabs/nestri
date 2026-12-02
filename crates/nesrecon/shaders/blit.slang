[[vk::binding(0, 0)]] Texture2D<float4> tex;
[[vk::binding(1, 0)]] SamplerState samp;

struct VSOut {
    float4 pos : SV_Position;
    [[vk::location(0)]] float2 uv : TEXCOORD0;
};

[shader("vertex")]
VSOut vs_main(uint i : SV_VertexID) {
    VSOut out;
    float x = float(int(i & 1u)) * 4.0 - 1.0;
    float y = float(int(i >> 1u)) * 4.0 - 1.0;
    out.pos = float4(x, y, 0.0, 1.0);
    out.uv = float2((x + 1.0) * 0.5, 1.0 - (y + 1.0) * 0.5);
    return out;
}

[shader("fragment")]
float4 fs_main(VSOut input) : SV_Target {
    return tex.Sample(samp, input.uv);
}
