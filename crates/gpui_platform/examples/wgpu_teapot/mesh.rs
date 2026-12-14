//! Turns the 32 Bézier patches into one indexed triangle mesh, once.

use crate::data::{PATCHES, POINTS};

/// Lid patches (20..28) are widened by 7.7% in x and y so the lid meets the rim
/// without a visible gap (Eric Haines' "fitLid" adjustment).
const LID: std::ops::Range<usize> = 20..28;
const LID_FIT: f32 = 1.077;

/// One vertex: position then unit normal, y up.
pub(crate) type Vertex = [f32; 6];

pub(crate) struct Mesh {
    pub(crate) vertices: Vec<Vertex>,
    pub(crate) indices: Vec<u32>,
    /// Axis-aligned bounds of all positions.
    pub(crate) min: [f32; 3],
    pub(crate) max: [f32; 3],
}

/// The cubic Bernstein basis and its derivative at `t`.
fn basis(t: f32) -> ([f32; 4], [f32; 4]) {
    let s = 1.0 - t;
    let b = [s * s * s, 3.0 * t * s * s, 3.0 * t * t * s, t * t * t];
    let d = [
        -3.0 * s * s,
        3.0 * s * (s - 2.0 * t),
        3.0 * t * (2.0 * s - t),
        3.0 * t * t,
    ];
    (b, d)
}

/// Control points of one patch, in the renderer's frame (y up).
pub(crate) fn control_points(patch: &[u16; 16], lid: bool) -> [[f32; 3]; 16] {
    let fit = if lid { LID_FIT } else { 1.0 };
    patch.map(|i| {
        let [x, y, z] = POINTS[i as usize];
        [x * fit, z, -y * fit]
    })
}

/// Position and the (unnormalised) derivatives along u and v.
fn eval(cp: &[[f32; 3]; 16], u: f32, v: f32) -> [[f32; 3]; 3] {
    let ((bu, du), (bv, dv)) = (basis(u), basis(v));
    let mut out = [[0.0; 3]; 3];
    for (i, row) in cp.chunks(4).enumerate() {
        for (j, p) in row.iter().enumerate() {
            let w = [bu[i] * bv[j], du[i] * bv[j], bu[i] * dv[j]];
            for (o, w) in out.iter_mut().zip(w) {
                for k in 0..3 {
                    o[k] += w * p[k];
                }
            }
        }
    }
    out
}

pub(crate) fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(crate) fn normalize(a: [f32; 3]) -> [f32; 3] {
    let l = (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt();
    if l > 0.0 { a.map(|x| x / l) } else { a }
}

/// Unit surface normal at (u, v). At the lid knob and the base centre one
/// derivative vanishes (the patch collapses to a point), so we step a little
/// inward and use the normal there: the limit of the normal at the cusp.
fn normal(cp: &[[f32; 3]; 16], u: f32, v: f32) -> [f32; 3] {
    let mut n = [0.0; 3];
    for step in [0.0, 1e-3, 1e-2] {
        let [_, du, dv] = eval(cp, u + step * (1.0 - 2.0 * u), v + step * (1.0 - 2.0 * v));
        n = cross(dv, du);
        if n.iter().map(|x| x * x).sum::<f32>() > 1e-12 {
            break;
        }
    }
    normalize(n)
}

/// Tessellates `patches` with `segments` × `segments` quads per patch.
/// Triangles collapsed to a line at a cusp are dropped.
pub(crate) fn tessellate(patches: &[[u16; 16]], segments: u32) -> Mesh {
    let n = segments;
    let mut mesh = Mesh {
        vertices: vec![],
        indices: vec![],
        min: [f32::MAX; 3],
        max: [f32::MIN; 3],
    };
    for (index, patch) in patches.iter().enumerate() {
        let cp = control_points(patch, LID.contains(&index));
        let base = mesh.vertices.len() as u32;
        for i in 0..=n {
            for j in 0..=n {
                let (u, v) = (i as f32 / n as f32, j as f32 / n as f32);
                let p = eval(&cp, u, v)[0];
                for k in 0..3 {
                    mesh.min[k] = mesh.min[k].min(p[k]);
                    mesh.max[k] = mesh.max[k].max(p[k]);
                }
                let nn = normal(&cp, u, v);
                mesh.vertices.push([p[0], p[1], p[2], nn[0], nn[1], nn[2]]);
            }
        }
        let at = |i: u32, j: u32| base + i * (n + 1) + j;
        for i in 0..n {
            for j in 0..n {
                let quad = [at(i, j), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1)];
                for tri in [[quad[0], quad[1], quad[2]], [quad[0], quad[2], quad[3]]] {
                    // At a cusp the corners agree only to rounding (the
                    // Bernstein weights sum to 1 only approximately).
                    let p = tri.map(|k| mesh.vertices[k as usize]);
                    let apart = |a: Vertex, b: Vertex| {
                        (0..3).map(|k| (a[k] - b[k]).powi(2)).sum::<f32>() > 1e-10
                    };
                    if apart(p[0], p[1]) && apart(p[1], p[2]) && apart(p[0], p[2]) {
                        mesh.indices.extend(tri);
                    }
                }
            }
        }
    }
    mesh
}

/// The full teapot: body, handle, spout, lid and bottom.
pub(crate) fn teapot(segments: u32) -> Mesh {
    tessellate(&PATCHES, segments)
}
