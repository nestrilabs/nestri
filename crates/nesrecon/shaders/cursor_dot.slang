struct CursorUniforms {
    float2 pos_ndc;
    float2 size_ndc;
};

struct VSOut {
    float4 pos : SV_Position;
    [[vk::location(0)]] float2 uv : TEXCOORD0;
};

[[vk::binding(0, 0)]] ConstantBuffer<CursorUniforms> cursor;

// The arrow is inset within the quad so its outline has room to draw without
// being clipped at the edge. This is where the tip sits in UV space, and both
// stages need it: the vertex stage to place the quad, the shape to match.
static const float2 ARROW_TIP = float2(0.050, 0.045);

[shader("vertex")]
VSOut cursor_vs(uint vid : SV_VertexID) {
    let u = float(vid & 1u);
    let v = float((vid >> 1u) & 1u);
    VSOut out;
    // Offset so the arrow's tip, not the quad's corner, lands on the pointer.
    // NDC y points up, so growing downward on screen means subtracting.
    let from_tip = float2(u, -v) - float2(ARROW_TIP.x, -ARROW_TIP.y);
    out.pos = float4(cursor.pos_ndc + from_tip * cursor.size_ndc, 0.0, 1.0);
    out.uv = float2(u, v);
    return out;
}

// A classic pointer outline, traced from the tip. UV space, y downward.
static const float2 ARROW[7] = {
    float2(0.050, 0.045),
    float2(0.050, 0.781),
    float2(0.229, 0.620),
    float2(0.349, 0.901),
    float2(0.482, 0.838),
    float2(0.367, 0.567),
    float2(0.579, 0.567)
};

// Signed distance to the arrow: negative inside, positive outside.
float sd_arrow(float2 p) {
    float d = dot(p - ARROW[0], p - ARROW[0]);
    float s = 1.0;
    for (uint i = 0u; i < 7u; i = i + 1u) {
        let j = (i + 6u) % 7u;
        let e = ARROW[j] - ARROW[i];
        let w = p - ARROW[i];
        let b = w - e * clamp(dot(w, e) / dot(e, e), 0.0, 1.0);
        d = min(d, dot(b, b));
        // Crossing test, which fixes the sign without caring about winding.
        let below = p.y >= ARROW[i].y;
        let above = p.y < ARROW[j].y;
        let right = e.x * w.y > e.y * w.x;
        if ((below && above && right) || (!below && !above && !right)) { s = -s; }
    }
    return s * sqrt(d);
}

[shader("fragment")]
float4 cursor_fs(VSOut input) : SV_Target {
    let uv = input.uv;
    let d = sd_arrow(uv);
    // One pixel of softness, whatever a pixel happens to be at this size.
    let aa = max(fwidth(d), 0.0001);
    let rim = 0.035;

    let body = float3(0.953, 0.275, 0.106); // #f3461b
    let edge = float3(1.0, 1.0, 1.0);

    // A white rim keeps the arrow legible over game content of any colour —
    // including content that happens to be the same orange.
    let body_a = 1.0 - smoothstep(-aa, aa, d);
    let alpha = 1.0 - smoothstep(rim - aa, rim + aa, d);
    let rgb = lerp(edge, body, body_a);

    // The pipeline blends premultiplied (ONE, ONE_MINUS_SRC_ALPHA).
    return float4(rgb * alpha, alpha);
}
