// Fullscreen helpers: blit, separable blur, simulated desktop backdrop.
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;

struct BlurParams {
    dir: vec2<f32>,   // texel step (already divided by source size)
    spread: f32,
    _pad: f32,
};
@group(1) @binding(0) var<uniform> bp: BlurParams;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> VOut {
    let x = f32((vi << 1u) & 2u);
    let y = f32(vi & 2u);
    var o: VOut;
    o.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    o.uv = vec2<f32>(x, y);
    return o;
}

@fragment
fn fs_blit(in: VOut) -> @location(0) vec4<f32> {
    return textureSampleLevel(src_tex, samp, in.uv, 0.0);
}

@fragment
fn fs_blur(in: VOut) -> @location(0) vec4<f32> {
    var w = array<f32, 5>(0.2270270, 0.1945946, 0.1216216, 0.0540540, 0.0162162);
    var acc = textureSampleLevel(src_tex, samp, in.uv, 0.0) * w[0];
    for (var i = 1; i < 5; i = i + 1) {
        let o = bp.dir * (f32(i) * bp.spread);
        acc = acc + textureSampleLevel(src_tex, samp, in.uv + o, 0.0) * w[i];
        acc = acc + textureSampleLevel(src_tex, samp, in.uv - o, 0.0) * w[i];
    }
    return acc;
}

// Simulated desktop wallpaper behind a frosted window (headless renders only): soft color
// blobs, already blurred, plus a Mica-like tint.
fn blob(p: vec2<f32>, c: vec2<f32>, r: f32) -> f32 {
    let d = length(p - c) / r;
    return exp(-d * d * 1.6);
}

@fragment
fn fs_backdrop(in: VOut) -> @location(0) vec4<f32> {
    let aspect = g.size.x / g.size.y;
    let p = vec2<f32>(in.uv.x * aspect, in.uv.y);
    var col: vec3<f32>;
    if (g.extra.z > 0.5) {
        col = vec3<f32>(0.055, 0.062, 0.085);
        col = col + vec3<f32>(0.10, 0.22, 0.46) * blob(p, vec2<f32>(0.25 * aspect, 0.22), 0.55);
        col = col + vec3<f32>(0.42, 0.12, 0.40) * blob(p, vec2<f32>(0.78 * aspect, 0.30), 0.50);
        col = col + vec3<f32>(0.05, 0.36, 0.34) * blob(p, vec2<f32>(0.55 * aspect, 0.85), 0.60);
        col = col + vec3<f32>(0.40, 0.22, 0.08) * blob(p, vec2<f32>(0.08 * aspect, 0.92), 0.45);
    } else {
        col = vec3<f32>(0.86, 0.88, 0.92);
        col = col + vec3<f32>(-0.10, -0.02, 0.08) * blob(p, vec2<f32>(0.25 * aspect, 0.22), 0.55);
        col = col + vec3<f32>(0.06, -0.10, 0.02) * blob(p, vec2<f32>(0.78 * aspect, 0.30), 0.50);
        col = col + vec3<f32>(-0.12, 0.04, -0.02) * blob(p, vec2<f32>(0.55 * aspect, 0.85), 0.60);
    }
    let n = (hash21(floor(in.pos.xy)) - 0.5) * 0.012;
    col = clamp(col + vec3<f32>(n), vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(col, 1.0);
}
