// Sunburst arcs as a triangle mesh with a bulge shading term.
struct VIn {
    @location(0) pos: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) uv: vec2<f32>,   // radial 0..1, angular 0..1
    @location(3) params: vec2<f32>, // highlight, dim
};
struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) px: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) params: vec2<f32>,
};

@vertex
fn vs(v: VIn) -> VOut {
    var o: VOut;
    o.pos = to_ndc(v.pos);
    o.px = v.pos;
    o.color = v.color;
    o.uv = v.uv;
    o.params = v.params;
    return o;
}

@fragment
fn fs(in: VOut) -> @location(0) vec4<f32> {
    let r = in.uv.x * 2.0 - 1.0;
    let ta = in.uv.y * 2.0 - 1.0;
    // Treat each arc as a short cylinder along its radial axis plus mild angular roundness.
    let nz = sqrt(max(1.0 - 0.80 * r * r - 0.10 * ta * ta, 0.05));
    let n = normalize(vec3<f32>(-0.55 * r, -0.12 * ta, nz));
    let l = normalize(vec3<f32>(-0.55, -0.7, 1.0));
    let diff = max(dot(n, l), 0.0);
    let ambient = select(0.50, 0.58, g.extra.z < 0.5);
    let bright = ambient + (1.0 - ambient) * diff * 1.18;
    let h = normalize(l + vec3<f32>(0.0, 0.0, 1.0));
    let spec = pow(max(dot(n, h), 0.0), 38.0) * 0.14;
    var rgb = in.color.rgb * bright + vec3<f32>(spec);
    let hl = in.params.x;
    rgb = mix(rgb, vec3<f32>(1.0), 0.28 * hl);
    let luma = dot(rgb, vec3<f32>(0.299, 0.587, 0.114));
    rgb = mix(rgb, vec3<f32>(luma * 0.55), in.params.y);
    let a = in.color.a * (1.0 - in.params.y * 0.25);
    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)) * a, a);
}
