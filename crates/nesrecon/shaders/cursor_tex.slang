struct CursorUniforms {
    float2 pos_ndc;
    float2 size_ndc;
};

struct VSOut {
    float4 pos : SV_Position;
    [[vk::location(0)]] float2 uv : TEXCOORD0;
};

[[vk::binding(0, 0)]] ConstantBuffer<CursorUniforms> cursor;
[[vk::binding(1, 0)]] Texture2D<float4> cursor_tex;
[[vk::binding(2, 0)]] SamplerState cursor_samp;

[shader("vertex")]
VSOut cursor_tex_vs(uint vid : SV_VertexID) {
    let x = float(vid & 1u) * 2.0 - 1.0;
    let y = 1.0 - float((vid >> 1u) & 1u) * 2.0;
    VSOut out;
    out.pos = float4(cursor.pos_ndc + float2(x, y) * cursor.size_ndc * 0.5, 0.0, 1.0);
    out.uv = float2(0.5 + 0.5 * x, 0.5 + 0.5 * y);
    return out;
}

[shader("fragment")]
float4 cursor_tex_fs(VSOut input) : SV_Target {
    return cursor_tex.Sample(cursor_samp, input.uv);
}
