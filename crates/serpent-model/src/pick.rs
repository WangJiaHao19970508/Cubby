//! 视口对象拾取：屏幕像素 → 世界射线 → 最近三角面。
//!
//! 和 CPU 光栅共用 [`crate::camera::Camera`] 的投影约定，所以点哪命中哪。
//! 纯函数、不碰 GPU，既能给查看器点击用，也能单测。

use crate::camera::{cross, dot, Camera};
use crate::mesh::Mesh;

/// 一次拾取的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    /// 命中的三角面下标（对应 `Mesh::triangles`）。
    pub triangle: usize,
    /// 该面的材质下标；`u32::MAX` / 越界表示无材质。
    pub material: Option<usize>,
    /// 射线参数，等于相机到命中点的距离。
    pub distance: f32,
    /// 世界坐标命中点。
    pub point: [f32; 3],
}

/// Möller–Trumbore 射线 / 三角形求交。
///
/// `origin` / `dir` 为世界射线（`dir` 不必归一化，返回的 t 与 `dir` 同尺度）。
/// 命中条件：`t > eps` 且重心坐标都在三角形内。背面同样命中（双面拾取）。
pub fn ray_triangle(
    origin: [f32; 3],
    dir: [f32; 3],
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
) -> Option<f32> {
    let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
    let p = cross(dir, e2);
    let det = dot(e1, p);
    if det.abs() < 1e-9 {
        return None; // 射线与三角形平行
    }
    let inv_det = 1.0 / det;
    let tvec = [origin[0] - a[0], origin[1] - a[1], origin[2] - a[2]];
    let u = dot(tvec, p) * inv_det;
    if u < -1e-5 || u > 1.0 + 1e-5 {
        return None;
    }
    let q = cross(tvec, e1);
    let v = dot(dir, q) * inv_det;
    if v < -1e-5 || u + v > 1.0 + 1e-5 {
        return None;
    }
    let t = dot(e2, q) * inv_det;
    if t > 1e-4 { Some(t) } else { None }
}

/// 在整张网格上拾取离相机最近的三角面。
///
/// `px` / `py` 是渲染图里的像素坐标（左上原点），`width` / `height` 是渲染尺寸；
/// 调用方负责把视口点击位置按 `fit_scale` 反算成这两个值。
pub fn pick(
    mesh: &Mesh,
    camera: &Camera,
    px: f32,
    py: f32,
    width: u32,
    height: u32,
) -> Option<Hit> {
    if width == 0 || height == 0 || mesh.triangles.is_empty() {
        return None;
    }
    let (origin, dir) = camera.ray(px, py, width, height);
    let mut best: Option<(f32, usize)> = None;
    for (index, tri) in mesh.triangles.iter().enumerate() {
        let (Some(a), Some(b), Some(c)) = (
            mesh.positions.get(tri[0] as usize),
            mesh.positions.get(tri[1] as usize),
            mesh.positions.get(tri[2] as usize),
        ) else { continue };
        if let Some(t) = ray_triangle(origin, dir, *a, *b, *c) {
            if best.is_none_or(|(distance, _)| t < distance) {
                best = Some((t, index));
            }
        }
    }
    let (distance, triangle) = best?;
    let point = [
        origin[0] + dir[0] * distance,
        origin[1] + dir[1] * distance,
        origin[2] + dir[2] * distance,
    ];
    let material = mesh.tri_material.get(triangle).copied().and_then(|m| {
        (m != u32::MAX).then_some(m as usize)
    });
    Some(Hit { triangle, material, distance, point })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::DEFAULT_FOV;
    use crate::mesh::Material;

    fn quad() -> Mesh {
        // XY 平面上一张 2×2 的方片，z=0，朝向 +Z（相机在 +Z 侧看向原点）。
        let mut mesh = Mesh::default();
        mesh.positions = vec![
            [-1., -1., 0.], [1., -1., 0.], [1., 1., 0.], [-1., 1., 0.],
        ];
        mesh.triangles = vec![[0, 1, 2], [0, 2, 3]];
        mesh.tri_material = vec![0, 1];
        mesh.materials = vec![
            Material { name: "left".into(), ..Material::default() },
            Material { name: "right".into(), ..Material::default() },
        ];
        mesh
    }

    fn front_camera() -> Camera {
        Camera {
            target: [0., 0., 0.],
            distance: 5.0,
            yaw: 0.0,
            pitch: 0.0,
            fov: DEFAULT_FOV,
        }
    }

    #[test]
    fn ray_hits_triangle_at_center() {
        let t = ray_triangle(
            [0., 0., 5.], [0., 0., -1.],
            [-1., -1., 0.], [1., -1., 0.], [0., 1., 0.],
        );
        assert_eq!(t, Some(5.0));
    }

    #[test]
    fn ray_misses_when_parallel_or_outside() {
        // 平行
        assert_eq!(ray_triangle(
            [0., 0., 5.], [1., 0., 0.],
            [-1., -1., 0.], [1., -1., 0.], [0., 1., 0.],
        ), None);
        // 打到三角形外
        assert_eq!(ray_triangle(
            [5., 5., 5.], [0., 0., -1.],
            [-1., -1., 0.], [1., -1., 0.], [0., 1., 0.],
        ), None);
    }

    #[test]
    fn center_pixel_picks_quad_and_reports_material() {
        let mesh = quad();
        let camera = front_camera();
        let hit = pick(&mesh, &camera, 400., 300., 800, 600).unwrap();
        assert!(hit.distance > 0.0);
        assert!((hit.distance - 5.0).abs() < 1e-3);
        assert!(hit.point.iter().all(|v| v.abs() < 1e-3));
        assert!(hit.material.is_some());
    }

    #[test]
    fn corner_pixel_misses_quad() {
        let mesh = quad();
        let camera = front_camera();
        assert!(pick(&mesh, &camera, 2., 2., 800, 600).is_none());
    }

    #[test]
    fn pick_uses_posed_vertices_not_rest_mesh() {
        // 变形后的网格顶点被搬走，拾取必须跟着变形结果走。
        let mut mesh = quad();
        for p in &mut mesh.positions { p[0] += 10.0; }
        let camera = front_camera();
        assert!(pick(&mesh, &camera, 400., 300., 800, 600).is_none());
    }
}
