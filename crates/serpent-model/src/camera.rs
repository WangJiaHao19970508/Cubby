//! Orbit 相机：绕目标点旋转 / 平移 / 缩放。

use crate::mesh::{normalize, Bounds};

#[derive(Clone, Copy, Debug)]
pub struct Camera {
    pub target: [f32; 3],
    pub distance: f32,
    /// 绕 Y 轴的角度（弧度）。
    pub yaw: f32,
    /// 俯仰角（弧度），约 ±1.5。
    pub pitch: f32,
    /// 竖直视场角（弧度）。
    pub fov: f32,
}

pub const DEFAULT_FOV: f32 = 45.0 * std::f32::consts::PI / 180.0;

impl Camera {
    pub fn fit(bounds: &Bounds) -> Self {
        let center = bounds.center();
        let radius = bounds.radius().max(1e-3);
        let distance = radius / (DEFAULT_FOV * 0.5).tan() * 1.7;
        Self {
            target: center,
            distance,
            yaw: 0.6,
            pitch: 0.35,
            fov: DEFAULT_FOV,
        }
    }

    pub fn eye(&self) -> [f32; 3] {
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = self.pitch.sin_cos();
        [
            self.target[0] + self.distance * cp * sy,
            self.target[1] + self.distance * sp,
            self.target[2] + self.distance * cp * cy,
        ]
    }

    pub fn basis(&self) -> Basis {
        let eye = self.eye();
        // 用角度直接建正交基，正顶/底视图也有确定的屏幕右方向。
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = self.pitch.sin_cos();
        let forward = [-cp * sy, -sp, -cp * cy];
        let right = [cy, 0., -sy];
        let up = cross(right, forward);
        Basis { eye, forward, right, up }
    }

    /// 拖动旋转。
    pub fn orbit(&mut self, dx: f32, dy: f32) {
        self.yaw -= dx;
        self.pitch = (self.pitch + dy).clamp(-std::f32::consts::FRAC_PI_2, std::f32::consts::FRAC_PI_2);
    }

    /// 平移（沿视平面）。
    pub fn pan(&mut self, dx: f32, dy: f32) {
        let basis = self.basis();
        let scale = self.distance * self.fov.tan() * 2.0;
        for i in 0..3 {
            self.target[i] += basis.right[i] * dx * scale + basis.up[i] * dy * scale;
        }
    }

    /// 鼠标拖动多少逻辑像素，焦平面上的点就跟随多少像素。
    pub fn pan_pixels(&mut self, dx: f32, dy: f32, height: f32) {
        let basis = self.basis();
        let per_px = 2. * self.distance * (0.5 * self.fov).tan() / height.max(1.);
        for i in 0..3 {
            self.target[i] += (basis.up[i] * dy - basis.right[i] * dx) * per_px;
        }
    }

    /// 缩放（对数）。
    pub fn zoom(&mut self, factor: f32) {
        self.distance = (self.distance * factor).clamp(1e-3, 1e7);
    }

    pub fn reset(&mut self, bounds: &Bounds) {
        *self = Self::fit(bounds);
    }

    /// 把世界坐标投到像素坐标（左上为原点），在相机背后返回 `None`。
    /// 骨骼/相机辅助线和 CPU 光栅共用同一套投影公式。
    pub fn project(&self, p: [f32; 3], width: u32, height: u32) -> Option<[f32; 2]> {
        let basis = self.basis();
        let rel = [p[0] - basis.eye[0], p[1] - basis.eye[1], p[2] - basis.eye[2]];
        let cz = dot(rel, basis.forward);
        if cz <= 1e-4 || width == 0 || height == 0 { return None; }
        let tan_half = (self.fov * 0.5).tan().max(1e-4);
        let aspect = width as f32 / height as f32;
        let ndc_x = dot(rel, basis.right) / (cz * tan_half * aspect);
        let ndc_y = dot(rel, basis.up) / (cz * tan_half);
        Some([(ndc_x * 0.5 + 0.5) * width as f32, (0.5 - ndc_y * 0.5) * height as f32])
    }

    /// 屏幕像素 → 世界射线（与 [`Camera::project`] 严格互逆）。
    ///
    /// 返回 `(origin, direction)`，`direction` 已归一化。拾取时先用
    /// [`Camera::ray`] 造射线，再走 [`crate::pick::ray_triangle`] 求最近命中。
    pub fn ray(&self, px: f32, py: f32, width: u32, height: u32) -> ([f32; 3], [f32; 3]) {
        let basis = self.basis();
        let tan_half = (self.fov * 0.5).tan().max(1e-4);
        let aspect = (width as f32 / height.max(1) as f32).max(1e-4);
        let ndc_x = (px / width.max(1) as f32 * 2.0 - 1.0) * tan_half * aspect;
        let ndc_y = (1.0 - py / height.max(1) as f32 * 2.0) * tan_half;
        let dir = normalize([
            basis.forward[0] + basis.right[0] * ndc_x + basis.up[0] * ndc_y,
            basis.forward[1] + basis.right[1] * ndc_x + basis.up[1] * ndc_y,
            basis.forward[2] + basis.right[2] * ndc_x + basis.up[2] * ndc_y,
        ]);
        (basis.eye, dir)
    }

    /// 设定一个预设视角：`yaw`/`pitch`（弧度）。
    pub fn set_view(&mut self, bounds: &Bounds, yaw: f32, pitch: f32) {
        let center = bounds.center();
        let radius = bounds.radius().max(1e-3);
        self.target = center;
        self.yaw = yaw;
        self.pitch = pitch;
        self.distance = radius / (self.fov * 0.5).tan() * 1.7;
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;

    #[test]
    fn pixel_pan_tracks_cursor_even_in_top_view() {
        for pitch in [0.35, std::f32::consts::FRAC_PI_2, -std::f32::consts::FRAC_PI_2] {
            for (w,h) in [(900,600), (450,840)] {
                let mut c = Camera { target: [0.;3], distance: 8., yaw: 0.8, pitch, fov: DEFAULT_FOV };
                c.pan_pixels(48., -35., h as f32);
                let [x,y] = c.project([0.;3],w,h).unwrap();
                assert!((x - w as f32 / 2. - 48.).abs() < 0.001);
                assert!((y - h as f32 / 2. + 35.).abs() < 0.001);
            }
        }
    }
}

pub struct Basis {
    pub eye: [f32; 3],
    pub forward: [f32; 3],
    pub right: [f32; 3],
    pub up: [f32; 3],
}

pub fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

/// 反射向量。
pub fn reflect(i: [f32; 3], n: [f32; 3]) -> [f32; 3] {
    let d = dot(i, n);
    [i[0] - 2.0 * d * n[0], i[1] - 2.0 * d * n[1], i[2] - 2.0 * d * n[2]]
}
