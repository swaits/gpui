// Studio render of a glazed teapot: background, floor with a soft shadow, teapot.
// All lighting is in linear colour; `encode` turns it into the target's encoding.

struct Scene {
    view_proj: mat4x4<f32>,
    eye: vec4<f32>,     // xyz camera position, w = 1 when the target needs sRGB encoding
    key: vec4<f32>,     // xyz direction towards the key light (follows the camera)
    rim: vec4<f32>,     // xyz direction towards the cool rim light
    floor: vec4<f32>,   // xy floor centre (x, z), zw shadow radii (x, z)
    extent: vec4<f32>,  // x floor half size, y teapot height
};
@group(0) @binding(0) var<uniform> scene: Scene;

fn encode(c: vec3<f32>) -> vec4<f32> {
    // Tone map (a smooth shoulder) then, for a non-sRGB target, the sRGB curve.
    // Extended Reinhard: linear in the darks, a soft shoulder up to white at 4.
    let t = c * (1.0 + c / 16.0) / (1.0 + c);
    if scene.eye.w < 0.5 {
        return vec4(t, 1.0);
    }
    let lo = t * 12.92;
    let hi = 1.055 * pow(t, vec3(1.0 / 2.4)) - 0.055;
    return vec4(select(hi, lo, t <= vec3(0.0031308)), 1.0);
}

// ---- background: a neutral midnight backdrop with a soft glow behind the teapot.

struct Screen {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn background_vs(@builtin(vertex_index) i: u32) -> Screen {
    let uv = vec2(f32((i << 1u) & 2u), f32(i & 2u));
    return Screen(vec4(uv * 2.0 - 1.0, 0.0, 1.0), uv);
}

@fragment
fn background_fs(in: Screen) -> @location(0) vec4<f32> {
    let d = length((in.uv - vec2(0.5, 0.45)) * vec2(1.2, 1.0));
    let top = vec3(0.005, 0.006, 0.010);
    let glow = vec3(0.024, 0.027, 0.036);
    return encode(mix(glow, top, smoothstep(0.0, 0.85, d)) + (fract(sin(dot(in.clip.xy, vec2(12.9898, 78.233))) * 43758.5453) - 0.5) * 0.0012);
}

// ---- floor: a pool of light on the ground that fades into the backdrop, with the shadow.

struct Floor {
    @builtin(position) clip: vec4<f32>,
    @location(0) ground: vec2<f32>,
};

@vertex
fn floor_vs(@builtin(vertex_index) i: u32) -> Floor {
    let corner = array(vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(1.0, 1.0), vec2(-1.0, -1.0), vec2(1.0, 1.0), vec2(-1.0, 1.0));
    let g = scene.floor.xy + corner[i] * scene.extent.x;
    return Floor(scene.view_proj * vec4(g.x, 0.0, g.y, 1.0), g);
}

@fragment
fn floor_fs(in: Floor) -> @location(0) vec4<f32> {
    let q = (in.ground - scene.floor.xy) / scene.floor.zw;
    let r2 = dot(q, q);
    // A wide penumbra plus a tighter contact shadow right under the body.
    let shadow = 0.8 * exp(-2.0 * r2) + 0.3 * exp(-8.0 * r2);
    let pool = 1.0 - smoothstep(0.25, 1.0, length(in.ground - scene.floor.xy) / scene.extent.x);
    let lit = vec3(0.036, 0.039, 0.047) * (1.0 - min(shadow, 0.95));
    let c = encode(lit);
    return vec4(c.rgb, pool);
}

// ---- teapot: teal glaze with a warm key, a soft studio reflection and a cool rim.

struct Surface {
    @builtin(position) clip: vec4<f32>,
    @location(0) world: vec3<f32>,
    @location(1) normal: vec3<f32>,
};

@vertex
fn teapot_vs(@location(0) position: vec3<f32>, @location(1) normal: vec3<f32>) -> Surface {
    return Surface(scene.view_proj * vec4(position, 1.0), position, normal);
}

@fragment
fn teapot_fs(in: Surface) -> @location(0) vec4<f32> {
    let v = normalize(scene.eye.xyz - in.world);
    var n = normalize(in.normal);
    // The inside of the spout and of the body show the other side of a patch.
    n = select(n, -n, dot(n, v) < 0.0);
    let base = vec3(0.010, 0.118, 0.124);
    let warm = vec3(1.0, 0.86, 0.68);

    let key = normalize(scene.key.xyz);
    let wrap = max((dot(n, key) + 0.25) / 1.25, 0.0);
    let sky = mix(vec3(0.020, 0.018, 0.016), vec3(0.060, 0.075, 0.095), n.y * 0.5 + 0.5);
    // Darken towards the floor: a cheap contact occlusion.
    let occlusion = mix(0.45, 1.0, smoothstep(0.0, 0.35 * scene.extent.y, in.world.y));
    var c = base * (warm * 3.0 * wrap + sky * 1.8) * occlusion;

    // Clear glaze: Schlick Fresnel, a tight warm highlight and a broad sheen.
    let h = normalize(key + v);
    let fresnel = 0.04 + 0.96 * pow(1.0 - max(dot(n, v), 0.0), 5.0);
    let spec = pow(max(dot(n, h), 0.0), 220.0) * 14.0 + pow(max(dot(n, h), 0.0), 28.0) * 0.35;
    c += warm * spec * (0.25 + fresnel) * step(0.0, dot(n, key));
    // A soft-box overhead seen in reflection, dim below the horizon.
    let r = reflect(-v, n);
    let softbox = smoothstep(0.35, 0.8, r.y) * 0.55 + smoothstep(-0.2, 0.3, r.y) * 0.05;
    c += vec3(0.95, 0.92, 0.88) * softbox * fresnel * occlusion;
    // Cool rim light to separate the silhouette from the backdrop.
    let rim = pow(1.0 - max(dot(n, v), 0.0), 3.0) * max(dot(n, normalize(scene.rim.xyz)), 0.0);
    c += vec3(0.20, 0.32, 0.42) * rim * 0.6;
    return encode(c);
}
