struct Globals {
    size: vec2<f32>,
    scale: f32,
    time: f32,
    // Rounded clip for the treemap canvas: x, y, w, h.
    clip: vec4<f32>,
    // x = clip radius, y = clip enabled, z = dark (1) / light (0), w = unused.
    extra: vec4<f32>,
};

@group(0) @binding(0) var<uniform> g: Globals;

fn sd_round_box(p: vec2<f32>, half_size: vec2<f32>, r: f32) -> f32 {
    let rr = min(r, min(half_size.x, half_size.y));
    let q = abs(p) - half_size + vec2<f32>(rr, rr);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - rr;
}

fn clip_cover(px: vec2<f32>) -> f32 {
    if (g.extra.y < 0.5) {
        return 1.0;
    }
    let c = g.clip.xy + g.clip.zw * 0.5;
    let d = sd_round_box(px - c, g.clip.zw * 0.5, g.extra.x);
    return clamp(0.5 - d, 0.0, 1.0);
}

fn to_ndc(px: vec2<f32>) -> vec4<f32> {
    return vec4<f32>(px.x / g.size.x * 2.0 - 1.0, 1.0 - px.y / g.size.y * 2.0, 0.0, 1.0);
}

fn quad_corner(vi: u32) -> vec2<f32> {
    let x = select(0.0, 1.0, vi == 1u || vi == 4u || vi == 5u);
    let y = select(0.0, 1.0, vi == 2u || vi == 3u || vi == 5u);
    return vec2<f32>(x, y);
}

fn hash21(p: vec2<f32>) -> f32 {
    var q = fract(p * vec2<f32>(123.34, 456.21));
    q = q + dot(q, q + 45.32);
    return fract(q.x * q.y);
}
