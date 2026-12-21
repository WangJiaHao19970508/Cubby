//! 全景投影：球面（equirectangular）/ 立方体 6 面 / 十字 / T 字 / 条带 / 圆柱。
//!
//! 2026-11-03 用户：「工具栏添加 360 功能，可以看 360 图片或者视频，还支持平板图
//! Flat、十字型 Cross、T 型 Tee、矩形球面投影 Equirectangular、立体面片 Cube faces、
//! 圆柱型 Cylinder 的转换」。
//!
//! **统一以立方体 6 面作中间表示**：任意布局先解成 6 面，再由 6 面生成目标布局，
//! 不用写 6×6 种转换。6 面顺序跟 OpenGL 立方体贴图一致：
//! `0=+X(右) 1=-X(左) 2=+Y(上) 3=-Y(下) 4=+Z(前) 5=-Z(后)`。
//!
//! 方向约定（右手系，y 朝上）：
//! - `u=0` 在经度 `-π`，`u=0.5` 正对 `+Z`（画面的「前」），`u=1` 是 `+π`（接缝）；
//! - `v=0` 是天顶（`+Y`），`v=1` 是天底。
//!
//! 采样一律**双线性**：经度方向环绕（接缝处不缝），纬度方向夹紧。

use image::{Rgba, RgbaImage};

/// 六种布局。`Flat` 是「原图直出」，不含球面信息 —— 它只能进、不能出。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Layout {
    /// 平板图：原样矩形，不做任何投影。
    Flat,
    /// 矩形球面投影（经纬展开，2:1）。
    #[default]
    Equirect,
    /// 双鱼眼：左右两只眼各一个圆盘（360 相机原始素材，常见 2:1 或 16:9）。
    DualFisheye,
    /// 立体面片：6 张面片，横向拼成一条 6:1。
    CubeFaces,
    /// 十字型（4×3，四角留空）。
    Cross,
    /// T 型（3×4）。
    Tee,
    /// 圆柱型（2:1，垂直方向按 tan 展开）。
    Cylinder,
}

impl Layout {
    pub const ALL: [Layout; 7] = [
        Layout::Flat,
        Layout::Equirect,
        Layout::DualFisheye,
        Layout::Cross,
        Layout::Tee,
        Layout::CubeFaces,
        Layout::Cylinder,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Layout::Flat => "平板图",
            Layout::Equirect => "球面投影",
            Layout::DualFisheye => "双鱼眼",
            Layout::Cross => "十字型",
            Layout::Tee => "T 型",
            Layout::CubeFaces => "立体面片",
            Layout::Cylinder => "圆柱型",
        }
    }

    /// 能不能当「球面」用：`Flat` 不行，其余都可以。
    pub fn is_spherical(self) -> bool {
        self != Layout::Flat
    }

    /// 测试/探针用：拼在文件名后面的后缀（`名字_球面.png`）。
    #[cfg(test)]
    pub fn suffix(self) -> &'static str {
        match self {
            Layout::Flat => "flat",
            Layout::Equirect => "equirect",
            Layout::DualFisheye => "dualfisheye",
            Layout::Cross => "cross",
            Layout::Tee => "tee",
            Layout::CubeFaces => "cubefaces",
            Layout::Cylinder => "cylinder",
        }
    }
}

/// 圆柱垂直方向展开到 ±这个角度（再大就接近天顶，拉伸得没边了）。
const CYLINDER_LIMIT: f32 = 70.0;

// ---------------------------------------------------------------- 方向 ↔ 坐标

/// 经度 / 纬度 → 单位方向向量。
fn dir_from_lon_lat(lon: f32, lat: f32) -> [f32; 3] {
    let (sin_lat, cos_lat) = lat.sin_cos();
    [cos_lat * lon.sin(), sin_lat, cos_lat * lon.cos()]
}

/// 球面（经纬）像素坐标 → 方向。
fn dir_from_equirect(u: f32, v: f32) -> [f32; 3] {
    let lon = (u - 0.5) * std::f32::consts::TAU;
    let lat = (0.5 - v) * std::f32::consts::PI;
    dir_from_lon_lat(lon, lat)
}

/// 方向 → 球面（经纬）像素坐标。经度绕回 `0..1`。
fn equirect_uv(dir: [f32; 3]) -> (f32, f32) {
    let lon = dir[0].atan2(dir[2]);
    let lat = dir[1].clamp(-1.0, 1.0).asin();
    (lon / std::f32::consts::TAU + 0.5, 0.5 - lat / std::f32::consts::PI)
}

/// 方向 → 立方面序号 + 面内 uv。
fn cube_face_uv(dir: [f32; 3]) -> (usize, f32, f32) {
    let [x, y, z] = dir;
    let (ax, ay, az) = (x.abs(), y.abs(), z.abs());
    if ax >= ay && ax >= az {
        if x > 0.0 {
            (0, (1.0 - z / ax) * 0.5, (1.0 - y / ax) * 0.5)
        } else {
            (1, (1.0 + z / ax) * 0.5, (1.0 - y / ax) * 0.5)
        }
    } else if ay >= az {
        if y > 0.0 {
            (2, (1.0 + x / ay) * 0.5, (1.0 + z / ay) * 0.5)
        } else {
            (3, (1.0 + x / ay) * 0.5, (1.0 - z / ay) * 0.5)
        }
    } else if z > 0.0 {
        (4, (1.0 + x / az) * 0.5, (1.0 - y / az) * 0.5)
    } else {
        (5, (1.0 - x / az) * 0.5, (1.0 - y / az) * 0.5)
    }
}

/// 立方面像素坐标 → 方向（[`cube_face_uv`] 的逆）。
///
/// **必须归一化**：`equirect_uv` 里用 `asin(y)` 求纬度，非单位向量会算出偏大的
/// 纬度（赤道正好看不出，越高纬偏得越狠）。
fn cube_direction(face: usize, u: f32, v: f32) -> [f32; 3] {
    let s = u * 2.0 - 1.0;
    let t = v * 2.0 - 1.0;
    let dir = match face {
        0 => [1.0, -t, -s],
        1 => [-1.0, -t, s],
        2 => [s, 1.0, t],
        3 => [s, -1.0, -t],
        4 => [s, -t, 1.0],
        _ => [-s, -t, -1.0],
    };
    let len = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt().max(1e-6);
    [dir[0] / len, dir[1] / len, dir[2] / len]
}

// ---------------------------------------------------------------- 采样

/// 双线性取样：x 方向环绕、y 方向夹紧。
fn sample_wrap_x(img: &RgbaImage, x: f32, y: f32) -> Rgba<u8> {
    let w = img.width() as i32;
    let h = img.height() as i32;
    if w <= 0 || h <= 0 {
        return Rgba([0, 0, 0, 0]);
    }
    let fy = y.floor();
    let fx = x.floor();
    let tx = x - fx;
    let ty = y - fy;
    let x0 = fx.rem_euclid(w as f32) as u32;
    let x1 = (fx as i32 + 1).rem_euclid(w) as u32;
    let y0 = fy.clamp(0.0, (h - 1) as f32) as u32;
    let y1 = (fy + 1.0).clamp(0.0, (h - 1) as f32) as u32;
    let lerp = |a: u8, b: u8, t: f32| a as f32 * (1.0 - t) + b as f32 * t;
    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = lerp(img.get_pixel(x0, y0)[c], img.get_pixel(x1, y0)[c], tx);
        let bottom = lerp(img.get_pixel(x0, y1)[c], img.get_pixel(x1, y1)[c], tx);
        out[c] = (top * (1.0 - ty) + bottom * ty).round().clamp(0.0, 255.0) as u8;
    }
    Rgba(out)
}

/// 双线性取样：两个方向都夹紧（立方体面片用）。
fn sample_clamp(img: &RgbaImage, x: f32, y: f32) -> Rgba<u8> {
    let w = img.width() as i32;
    let h = img.height() as i32;
    if w <= 0 || h <= 0 {
        return Rgba([0, 0, 0, 0]);
    }
    let fx = x.floor();
    let fy = y.floor();
    let tx = x - fx;
    let ty = y - fy;
    let x0 = (fx as i32).clamp(0, w - 1) as u32;
    let x1 = (fx as i32 + 1).clamp(0, w - 1) as u32;
    let y0 = (fy as i32).clamp(0, h - 1) as u32;
    let y1 = (fy as i32 + 1).clamp(0, h - 1) as u32;
    let lerp = |a: u8, b: u8, t: f32| a as f32 * (1.0 - t) + b as f32 * t;
    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = lerp(img.get_pixel(x0, y0)[c], img.get_pixel(x1, y0)[c], tx);
        let bottom = lerp(img.get_pixel(x0, y1)[c], img.get_pixel(x1, y1)[c], tx);
        out[c] = (top * (1.0 - ty) + bottom * ty).round().clamp(0.0, 255.0) as u8;
    }
    Rgba(out)
}

// ---------------------------------------------------------------- 立方体 6 面

/// 立方体 6 面全景。`faces[i]` 都是 `edge×edge`。
#[derive(Clone)]
pub struct Pano {
    faces: [RgbaImage; 6],
    edge: u32,
}

impl Pano {
    /// 由球面图生成 6 面。
    pub fn from_equirect(img: &RgbaImage, edge: u32) -> Self {
        let edge = edge.max(8);
        let mut faces: [RgbaImage; 6] = std::array::from_fn(|_| RgbaImage::new(edge, edge));
        for (index, face) in faces.iter_mut().enumerate() {
            for y in 0..edge {
                for x in 0..edge {
                    let u = (x as f32 + 0.5) / edge as f32;
                    let v = (y as f32 + 0.5) / edge as f32;
                    let dir = cube_direction(index, u, v);
                    let (eu, ev) = equirect_uv(dir);
                    let px = sample_wrap_x(img, eu * img.width() as f32 - 0.5, ev * img.height() as f32 - 0.5);
                    face.put_pixel(x, y, px);
                }
            }
        }
        Self { faces, edge }
    }

    /// 由 6 张面片还原（按 OpenGL 立方体贴图的顺序给）。
    #[cfg(test)]
    pub fn from_faces(list: [RgbaImage; 6]) -> Option<Self> {
        let edge = list[0].width();
        if list.iter().any(|img| img.width() != edge || img.height() != edge) {
            return None;
        }
        Some(Self { faces: list, edge })
    }

    /// 由十字布局（4×3，四角留空）还原。
    pub fn from_cross(img: &RgbaImage) -> Option<Self> {
        // 面序号 → (列, 行)
        let slots = [(2, 1), (0, 1), (1, 0), (1, 2), (1, 1), (3, 1)];
        Self::from_grid(img, 4, 3, &slots)
    }

    /// 由 T 型布局（3×4）还原。
    pub fn from_tee(img: &RgbaImage) -> Option<Self> {
        // 面序号 → (列, 行)
        let slots = [(2, 1), (0, 1), (1, 0), (1, 2), (1, 1), (1, 3)];
        Self::from_grid(img, 3, 4, &slots)
    }

    /// 由横向条带（6×1）还原。
    pub fn from_strip(img: &RgbaImage) -> Option<Self> {
        let slots = [(0, 0), (1, 0), (2, 0), (3, 0), (4, 0), (5, 0)];
        Self::from_grid(img, 6, 1, &slots)
    }

    fn from_grid(img: &RgbaImage, cols: u32, rows: u32, slots: &[(u32, u32); 6]) -> Option<Self> {
        let cell = (img.width() / cols).min(img.height() / rows);
        if cell < 8 {
            return None;
        }
        let mut faces: [RgbaImage; 6] = std::array::from_fn(|_| RgbaImage::new(cell, cell));
        for (index, (col, row)) in slots.iter().enumerate() {
            let sub = image::imageops::crop_imm(img, col * cell, row * cell, cell, cell).to_image();
            faces[index] = sub;
        }
        Some(Self { faces, edge: cell })
    }

    /// 生成球面图（宽 `width`，高 `width/2`）。
    pub fn to_equirect(&self, width: u32) -> RgbaImage {
        let width = width.max(16);
        let height = (width / 2).max(8);
        let mut out = RgbaImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let u = (x as f32 + 0.5) / width as f32;
                let v = (y as f32 + 0.5) / height as f32;
                out.put_pixel(x, y, self.sample(dir_from_equirect(u, v)));
            }
        }
        out
    }

    /// 生成十字布局（4×3，四角透明）。
    pub fn to_cross(&self) -> RgbaImage {
        let slots = [(2, 1), (0, 1), (1, 0), (1, 2), (1, 1), (3, 1)];
        self.to_grid(4, 3, &slots)
    }

    /// 生成 T 型布局（3×4，空位透明）。
    pub fn to_tee(&self) -> RgbaImage {
        let slots = [(2, 1), (0, 1), (1, 0), (1, 2), (1, 1), (1, 3)];
        self.to_grid(3, 4, &slots)
    }

    /// 生成横向条带（6×1）。
    pub fn to_strip(&self) -> RgbaImage {
        let slots = [(0, 0), (1, 0), (2, 0), (3, 0), (4, 0), (5, 0)];
        self.to_grid(6, 1, &slots)
    }

    fn to_grid(&self, cols: u32, rows: u32, slots: &[(u32, u32); 6]) -> RgbaImage {
        let cell = self.edge;
        let mut out = RgbaImage::from_pixel(
            cell * cols,
            cell * rows,
            Rgba([0, 0, 0, 0]),
        );
        for (index, (col, row)) in slots.iter().enumerate() {
            let face = &self.faces[index];
            for y in 0..cell {
                for x in 0..cell {
                    out.put_pixel(col * cell + x, row * cell + y, *face.get_pixel(x, y));
                }
            }
        }
        out
    }

    /// 生成圆柱展开图（宽 `width`，高 `width/2`；垂直按 `tan(纬度)` 展开）。
    pub fn to_cylinder(&self, width: u32) -> RgbaImage {
        let width = width.max(16);
        let height = (width / 2).max(8);
        let limit = (CYLINDER_LIMIT.to_radians()).tan();
        let mut out = RgbaImage::new(width, height);
        for y in 0..height {
            let t = ((y as f32 + 0.5) / height as f32) * 2.0 - 1.0;
            let lat = (t * limit).atan();
            for x in 0..width {
                let lon = ((x as f32 + 0.5) / width as f32 - 0.5) * std::f32::consts::TAU;
                out.put_pixel(x, y, self.sample(dir_from_lon_lat(lon, lat)));
            }
        }
        out
    }

    /// 由圆柱展开图还原。
    pub fn from_cylinder(img: &RgbaImage, edge: u32) -> Self {
        let edge = edge.max(8);
        let limit = (CYLINDER_LIMIT.to_radians()).tan();
        let mut faces: [RgbaImage; 6] = std::array::from_fn(|_| RgbaImage::new(edge, edge));
        for (index, face) in faces.iter_mut().enumerate() {
            for y in 0..edge {
                for x in 0..edge {
                    let u = (x as f32 + 0.5) / edge as f32;
                    let v = (y as f32 + 0.5) / edge as f32;
                    let dir = cube_direction(index, u, v);
                    // 方向 → 圆柱展开坐标：经度线性，纬度走 atan 的反函数。
                    let lon = dir[0].atan2(dir[2]);
                    let lat = dir[1].clamp(-1.0, 1.0).asin();
                    let cu = lon / std::f32::consts::TAU + 0.5;
                    let cv = (lat.tan() / limit + 1.0) * 0.5;
                    let px = sample_wrap_x(
                        img,
                        cu * img.width() as f32 - 0.5,
                        cv * img.height() as f32 - 0.5,
                    );
                    face.put_pixel(x, y, px);
                }
            }
        }
        Self { faces, edge }
    }

    fn sample(&self, dir: [f32; 3]) -> Rgba<u8> {
        let (face, u, v) = cube_face_uv(dir);
        let img = &self.faces[face];
        sample_clamp(img, u * img.width() as f32 - 0.5, v * img.height() as f32 - 0.5)
    }
}

// ---------------------------------------------------------------- 对外转换

/// 按长宽比 + 空位猜布局（打开图片时用；猜错可以在下拉里手动改）。
///
/// 4:3 / 3:4 是**普通照片也常有的比例**，光看比例会把一张普通照片当成十字图，
/// 所以还要看那几个角落是不是真的空着（透明或纯黑）。
pub fn guess_layout(img: &RgbaImage) -> Layout {
    let (width, height) = (img.width(), img.height());
    if width == 0 || height == 0 {
        return Layout::Flat;
    }
    let ratio = width as f32 / height as f32;
    // **2:1 一律是等距柱面，绝不猜双鱼眼。**
    // 360 相机/播放器写进视频的元数据就是 `projection=equirectangular`（实测
    // 实验室_20210115102246.mp4 = 7680×3840 + Spherical Mapping equirectangular）。
    // 以前这里用「四角比中心暗」抢判双鱼眼：室内、夜景、洞窟素材的天地本来就比
    // 赤道暗，一旦误判就把一帧硬摊成两只圆盘，两眼交界处出现半透明重影带 ——
    // 这正是用户 2026-11-21 第三次反馈「全景视频接缝还是老样子」的形状。
    // 真 2:1 双圆盘素材请在 360 菜单里显式选「双鱼眼」，别让程序替用户赌。
    if (ratio - 2.0).abs() < 0.12 {
        return Layout::Equirect;
    }
    if (ratio - 6.0).abs() < 0.2 {
        return Layout::CubeFaces;
    }
    if (ratio - 4.0 / 3.0).abs() < 0.05 {
        let cell = (width / 4).min(height / 3);
        // 十字的四角：左上 / 右上 / 左下 / 右下
        if cell >= 8
            && tile_is_empty(img, 0, 0, cell)
            && tile_is_empty(img, 3 * cell, 0, cell)
            && tile_is_empty(img, 0, 2 * cell, cell)
            && tile_is_empty(img, 3 * cell, 2 * cell, cell)
        {
            return Layout::Cross;
        }
    }
    if (ratio - 3.0 / 4.0).abs() < 0.05 {
        let cell = (width / 3).min(height / 4);
        // T 型的空位：左上 / 右上 / 左下 / 右下
        if cell >= 8
            && tile_is_empty(img, 0, 0, cell)
            && tile_is_empty(img, 2 * cell, 0, cell)
            && tile_is_empty(img, 0, 3 * cell, cell)
            && tile_is_empty(img, 2 * cell, 3 * cell, cell)
        {
            return Layout::Tee;
        }
    }
    // 非 2:1 也只在「四角确实是圆盘外的黑底」证据确凿时才判双鱼眼。
    // 16:9 的普通视频、被裁过的经纬图、暗场素材都不能光凭比例就摊平 ——
    // 摊错会凭空造出一条竖直拼接带（两眼交界），比不识别糟糕得多。
    // 猜不出就当普通图，视频路径会按等距柱面照投、不拒绝。
    if (1.45..=1.95).contains(&ratio) && looks_dual_fisheye(img) {
        return Layout::DualFisheye;
    }
    Layout::Flat
}

// ---------------------------------------------------------------- 双鱼眼

/// 亮度（Rec.601 定点近似）：判断「黑边」只要相对值，不需要精确。
fn luminance(pixel: &Rgba<u8>) -> u32 {
    (u32::from(pixel[0]) * 30 + u32::from(pixel[1]) * 59 + u32::from(pixel[2]) * 11) / 100
}

/// 左右两半各取 4 个角 + 中心，判断是不是「两只圆形鱼眼、四角发黑」。
///
/// 只做粗判（每块 1/8 格采样），每帧都要跑，不能做全图扫描。
fn looks_dual_fisheye(img: &RgbaImage) -> bool {
    let (w, h) = (img.width(), img.height());
    if w < 64 || h < 32 || w < h {
        return false;
    }
    let half = w / 2;
    let cell_w = (half / 10).max(4);
    let cell_h = (h / 10).max(4);
    let patch = |x: u32, y: u32| -> f32 {
        let step_x = (cell_w / 4).max(1);
        let step_y = (cell_h / 4).max(1);
        let mut sum = 0u32;
        let mut count = 0u32;
        let mut yy = y;
        while yy < y + cell_h && yy < h {
            let mut xx = x;
            while xx < x + cell_w && xx < w {
                sum += luminance(img.get_pixel(xx, yy));
                count += 1;
                xx += step_x;
            }
            yy += step_y;
        }
        if count == 0 { 0.0 } else { sum as f32 / count as f32 }
    };
    for eye in 0..2 {
        let x0 = eye * half;
        let center = patch(x0 + half / 2 - cell_w / 2, h / 2 - cell_h / 2);
        if center < 6.0 {
            return false;
        }
        // 四角必须是**接近纯黑的圆盘外底**，不能只是「比中心暗」：
        // 普通全景的天顶/地面、暗场视频的角落都比中心暗，用相对阈值会大批误判，
        // 把一张正常的等距柱面图摊成两只圆盘（凭空多出一条拼接带）。
        for (cx, cy) in [
            (x0, 0),
            (x0 + half - cell_w, 0),
            (x0, h - cell_h),
            (x0 + half - cell_w, h - cell_h),
        ] {
            if patch(cx, cy) > 10.0 {
                return false;
            }
        }
    }
    true
}

/// 找每只眼的圆盘：在那一半里取「非黑像素」的外接框，框接近正方形才算数。
fn fisheye_circles(img: &RgbaImage) -> Option<[(f32, f32, f32); 2]> {
    let (w, h) = (img.width(), img.height());
    let half = w / 2;
    let mut peak = 0u32;
    for y in (0..h).step_by((h as usize / 48).max(1)) {
        for x in (0..w).step_by((w as usize / 96).max(1)) {
            peak = peak.max(luminance(img.get_pixel(x, y)));
        }
    }
    if peak < 12 {
        return None;
    }
    let cut = (peak as f32 * 0.16).max(4.0);
    let mut out = [(0.0f32, 0.0f32, 0.0f32); 2];
    for eye in 0..2 {
        let x0 = eye * half;
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (u32::MAX, 0u32, u32::MAX, 0u32);
        for y in 0..h {
            for x in x0..x0 + half {
                if luminance(img.get_pixel(x, y)) as f32 > cut {
                    if x < min_x { min_x = x; }
                    if x > max_x { max_x = x; }
                    if y < min_y { min_y = y; }
                    if y > max_y { max_y = y; }
                }
            }
        }
        if min_x == u32::MAX {
            return None;
        }
        let bw = (max_x - min_x + 1) as f32;
        let bh = (max_y - min_y + 1) as f32;
        // 圆的外接框该是方的；差太多说明不是「圆盘」而是别的东西。
        if !(0.7..=1.4).contains(&(bw / bh)) {
            return None;
        }
        out[eye as usize] = (min_x as f32 + bw / 2.0, min_y as f32 + bh / 2.0, bw.min(bh) / 2.0);
    }
    Some(out)
}

/// 预先算好的「输出像素 → 源图坐标」表。
///
/// 一张 1280×640 的经纬图有 82 万个像素，每个都算 acos/sin/cos 的话一帧要上百毫秒，
/// 30fps 视频根本放不动；圆盘位置对同一段视频是固定的，所以只算一次。
struct DualLut {
    key: (u32, u32),
    xs: Vec<f32>,
    ys: Vec<f32>,
}

static DUAL_LUT: std::sync::Mutex<Option<DualLut>> = std::sync::Mutex::new(None);

fn dual_fisheye_to_equirect(src: &RgbaImage) -> RgbaImage {
    let (sw, sh) = (src.width(), src.height());
    let ow = sw.max(64);
    let oh = (ow / 2).max(2);
    let key = (sw, sh);
    let mut guard = DUAL_LUT.lock().unwrap_or_else(|error| error.into_inner());
    let stale = guard.as_ref().map(|lut| lut.key != key).unwrap_or(true);
    if stale {
        let circles = fisheye_circles(src).unwrap_or([
            (sw as f32 * 0.25, sh as f32 * 0.5, sw.min(sh) as f32 * 0.25),
            (sw as f32 * 0.75, sh as f32 * 0.5, sw.min(sh) as f32 * 0.25),
        ]);
        let mut xs = Vec::with_capacity((ow * oh) as usize);
        let mut ys = Vec::with_capacity((ow * oh) as usize);
        for oy in 0..oh {
            let lat = (0.5 - (oy as f32 + 0.5) / oh as f32) * std::f32::consts::PI;
            let (sin_lat, cos_lat) = lat.sin_cos();
            for ox in 0..ow {
                let lon = ((ox as f32 + 0.5) / ow as f32 - 0.5) * std::f32::consts::TAU;
                let (sin_lon, cos_lon) = lon.sin_cos();
                let dir = [cos_lat * sin_lon, sin_lat, cos_lat * cos_lon];
                let (eye, dz) = if dir[2] >= 0.0 { (0usize, dir[2]) } else { (1usize, -dir[2]) };
                let theta = dz.clamp(-1.0, 1.0).acos();
                let sin_theta = theta.sin();
                let (mut rx, mut ry) = if sin_theta > 1e-5 {
                    (dir[0] / sin_theta, dir[1] / sin_theta)
                } else {
                    (0.0, 0.0)
                };
                // 后眼是绕竖轴转 180° 拍的：它的「右」是世界的 -X。
                if eye == 1 {
                    rx = -rx;
                }
                let radius = circles[eye].2 * theta / std::f32::consts::FRAC_PI_2;
                xs.push(circles[eye].0 + radius * rx);
                ys.push(circles[eye].1 - radius * ry);
            }
        }
        *guard = Some(DualLut { key, xs, ys });
    }
    let lut = guard.as_ref().expect("刚建好的表");
    let mut out = RgbaImage::new(ow, oh);
    for oy in 0..oh {
        for ox in 0..ow {
            let index = (oy * ow + ox) as usize;
            let pixel = sample_bilinear_clamp(src, lut.xs[index], lut.ys[index]);
            out.put_pixel(ox, oy, pixel);
        }
    }
    out
}

/// 双线性采样，越界按边缘夹紧（圆盘外面就是黑的，夹紧比环绕合理）。
fn sample_bilinear_clamp(img: &RgbaImage, x: f32, y: f32) -> Rgba<u8> {
    let (w, h) = (img.width() as i32, img.height() as i32);
    if w <= 0 || h <= 0 {
        return Rgba([0, 0, 0, 255]);
    }
    let fx = x.max(0.0);
    let fy = y.max(0.0);
    let x0 = fx.floor() as i32;
    let y0 = fy.floor() as i32;
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let x0 = x0.clamp(0, w - 1);
    let y0 = y0.clamp(0, h - 1);
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let p00 = img.get_pixel(x0 as u32, y0 as u32);
    let p10 = img.get_pixel(x1 as u32, y0 as u32);
    let p01 = img.get_pixel(x0 as u32, y1 as u32);
    let p11 = img.get_pixel(x1 as u32, y1 as u32);
    let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let mut out = [0u8; 4];
    for channel in 0..4 {
        let top = mix(f32::from(p00[channel]), f32::from(p10[channel]), tx);
        let bottom = mix(f32::from(p01[channel]), f32::from(p11[channel]), tx);
        out[channel] = mix(top, bottom, ty).round().clamp(0.0, 255.0) as u8;
    }
    Rgba(out)
}

/// 修等距柱面左右边缘（u=0 / u=1，即正后方）的**曝光断层**。
///
/// 双镜头拼接的视频常在这里留一条亮度/色温突变的硬缝：两路 sensor 曝光不一致，
/// 投影时经度虽然环绕了，颜色却接不上。只在检测到断层时，把左右各 `n` 列的颜色
/// 渐变到同一个中间值 —— 纹理保留、几何不动；本来就无缝的图原样返回，不伤画质。
///
/// 只管边缘缝。相机在别的经度留下的视差重影是两幅图像叠加，不是颜色问题，
/// 这个函数不碰（那种只能靠正确的源布局判定来避免）。
#[cfg(test)]
pub fn heal_equirect_seam(src: &RgbaImage) -> RgbaImage {
    heal_equirect_seam_owned(src.clone())
}

/// 修边缘曝光断层，但直接改写拿到的这张图 —— 视频每帧都调，无缝时**一次拷贝都不做**
/// （2560×1280 的帧每帧克隆一遍就是 13 MB 的无谓搬运）。
pub fn heal_equirect_seam_owned(mut out: RgbaImage) -> RgbaImage {
    let (w, h) = out.dimensions();
    if w < 64 || h < 8 {
        return out;
    }
    let n = ((w / 96).clamp(6, 48)) as u32;
    let step = (h / 64).max(1);
    let mut left = [0f64; 3];
    let mut right = [0f64; 3];
    let mut rows = 0f64;
    for y in (0..h).step_by(step as usize) {
        for x in 0..n {
            for c in 0..3 {
                left[c] += f64::from(out.get_pixel(x, y).0[c]);
                right[c] += f64::from(out.get_pixel(w - 1 - x, y).0[c]);
            }
        }
        rows += 1.0;
    }
    if rows == 0.0 {
        return out;
    }
    let mut delta = [0f64; 3];
    let mut biggest = 0f64;
    for c in 0..3 {
        let (l, r) = (left[c] / (rows * n as f64), right[c] / (rows * n as f64));
        delta[c] = (l - r) * 0.5;
        biggest = biggest.max(delta[c].abs());
    }
    // 小于 6/255 的差是压缩噪声，不是缝；别动，免得把画质越修越糊。
    if biggest < 6.0 {
        return out;
    }
    for y in 0..h {
        for x in 0..n {
            let t = 1.0 - x as f64 / n as f64;
            let px = out.get_pixel_mut(x, y);
            for c in 0..3 {
                px.0[c] = (f64::from(px.0[c]) - delta[c] * t).clamp(0.0, 255.0) as u8;
            }
        }
        for k in 0..n {
            let x = w - 1 - k;
            let t = 1.0 - k as f64 / n as f64;
            let px = out.get_pixel_mut(x, y);
            for c in 0..3 {
                px.0[c] = (f64::from(px.0[c]) + delta[c] * t).clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// 这一格里是不是「空的」：全透明，或者 RGB 全是黑的（有些工具导出的空位是黑底）。
fn tile_is_empty(img: &RgbaImage, x0: u32, y0: u32, cell: u32) -> bool {
    let step = (cell / 8).max(1);
    let mut y = y0 + step / 2;
    while y < y0 + cell {
        let mut x = x0 + step / 2;
        while x < x0 + cell {
            let px = img.get_pixel(x.min(img.width() - 1), y.min(img.height() - 1));
            let [r, g, b, a] = px.0;
            if a > 8 && (r > 8 || g > 8 || b > 8) {
                return false;
            }
            x += step;
        }
        y += step;
    }
    true
}

/// 把 `src` 从 `from` 布局转成 `to` 布局。
///
/// `Flat` 是「原图直出」，不含球面信息：目标要它就把源原样复制，源是它就不能转
/// 成别的球面布局（会给出明确的错误，而不是悄悄当成球面图拉变形）。
pub fn convert(src: &RgbaImage, from: Layout, to: Layout) -> Result<RgbaImage, String> {
    if to == Layout::Flat {
        return Ok(src.clone());
    }
    if from == Layout::Flat {
        return Err("平板图不含球面信息，不能转成球面布局".to_string());
    }
    if from == to {
        return Ok(src.clone());
    }
    // 双鱼眼 → 经纬图：直接按球面反查两个圆盘，不用先糊一层面片。
    if from == Layout::DualFisheye {
        if to != Layout::Equirect {
            return Err("双鱼眼只能转成球面投影".to_string());
        }
        return Ok(dual_fisheye_to_equirect(src));
    }
    // 面片边长：目标要 6 面就按条带宽度，否则按目标宽度的 1/4（够细但不至于太慢）。
    let edge = match to {
        Layout::CubeFaces => src.width().max(src.height()) / 6,
        _ => src.width().max(64) / 4,
    }
    .clamp(64, 1024);
    let pano = match from {
        Layout::Equirect => Pano::from_equirect(src, edge),
        Layout::Cross => {
            Pano::from_cross(src).ok_or_else(|| "十字型图片尺寸不对（应为 4×3 网格）".to_string())?
        }
        Layout::Tee => {
            Pano::from_tee(src).ok_or_else(|| "T 型图片尺寸不对（应为 3×4 网格）".to_string())?
        }
        Layout::CubeFaces => {
            Pano::from_strip(src).ok_or_else(|| "立体面片条带尺寸不对（应为 6×1）".to_string())?
        }
        Layout::Cylinder => Pano::from_cylinder(src, edge),
        Layout::DualFisheye | Layout::Flat => unreachable!("上面已经拦掉了"),
    };
    Ok(match to {
        Layout::Equirect => pano.to_equirect(src.width().max(64)),
        Layout::Cross => pano.to_cross(),
        Layout::Tee => pano.to_tee(),
        Layout::CubeFaces => pano.to_strip(),
        Layout::Cylinder => pano.to_cylinder(src.width().max(64)),
        Layout::DualFisheye | Layout::Flat => unreachable!("上面已经拦掉了"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 方向 → 面内 uv → 方向 必须回到原方向（6 个面逐个验）。
    #[test]
    fn cube_uv_round_trips() {
        for face in 0..6 {
            for (u, v) in [(0.1f32, 0.2f32), (0.5, 0.5), (0.9, 0.85), (0.35, 0.65)] {
                let dir = cube_direction(face, u, v);
                let (back, u2, v2) = cube_face_uv(dir);
                assert_eq!(back, face, "面 {face} 回来了 {back}");
                assert!((u - u2).abs() < 1e-3, "u {u} → {u2}");
                assert!((v - v2).abs() < 1e-3, "v {v} → {v2}");
            }
        }
    }

    /// 每张面片的中心方向必须落在它自己的面上（不能串面）。
    #[test]
    fn face_centers_land_on_themselves() {
        for face in 0..6 {
            let dir = cube_direction(face, 0.5, 0.5);
            let (got, u, v) = cube_face_uv(dir);
            assert_eq!(got, face);
            assert!((u - 0.5).abs() < 1e-3 && (v - 0.5).abs() < 1e-3);
        }
    }

    /// 球面 → 6 面 → 球面：**中纬度**要能回到原样（天顶/天底附近本来就摊得没边，
    /// 双线性在极点附近误差大，那里不验）。
    #[test]
    fn equirect_round_trip_keeps_colors() {
        let (w, h) = (256u32, 128u32);
        let mut src = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                // 全用平滑渐变：方块这种高频内容过一遍粗网格立方体会被采样糊掉，
                // 那是分辨率损失，不是映射错了（映射由下面那条「面片染色」测）。
                let r = (x * 255 / (w - 1)) as u8;
                let g = (y * 255 / (h - 1)) as u8;
                let b = ((x as f32 / w as f32 * std::f32::consts::PI).sin() * 0.5 + 0.5) * 255.0;
                src.put_pixel(x, y, Rgba([r, g, b as u8, 255]));
            }
        }
        let pano = Pano::from_equirect(&src, 96);
        let back = pano.to_equirect(w);
        let mut worst = 0i32;
        for y in (h / 4)..(h * 3 / 4) {
            for x in 0..w {
                let a = src.get_pixel(x, y);
                let b = back.get_pixel(x, y);
                for c in 0..3 {
                    worst = worst.max((a[c] as i32 - b[c] as i32).abs());
                }
            }
        }
        assert!(worst <= 24, "中纬度最大通道差 {worst}");
    }

    /// 每张面片单独染色时，球面图上对应那个方向必须是它 —— 直接验方向映射对不对。
    #[test]
    fn each_face_lands_where_its_direction_points() {
        for face in 0..6 {
            let mut faces: [RgbaImage; 6] = std::array::from_fn(|_| RgbaImage::new(64, 64));
            let color = Rgba([250, 0, 0, 255]);
            for px in faces[face].pixels_mut() {
                *px = color;
            }
            let pano = Pano::from_faces(faces).unwrap();
            let equirect = pano.to_equirect(256);
            for (u, v) in [(0.5f32, 0.5f32), (0.25, 0.5), (0.75, 0.5), (0.5, 0.25), (0.5, 0.75)] {
                let dir = cube_direction(face, u, v);
                let (eu, ev) = equirect_uv(dir);
                let x = (eu * equirect.width() as f32) as u32 % equirect.width();
                let y = (ev * equirect.height() as f32).min(equirect.height() as f32 - 1.0) as u32;
                let px = equirect.get_pixel(x, y);
                assert!(
                    px[0] > 100,
                    "面 {face} 在球面 (u={eu:.3},v={ev:.3}) 应该是红的，实际 {px:?}"
                );
            }
        }
    }

    /// 十字布局：面片必须落在约定的格子里，四角是透明的。
    #[test]
    fn cross_slots_are_where_we_claim() {
        let mut faces: [RgbaImage; 6] = std::array::from_fn(|_| RgbaImage::new(8, 8));
        for (index, face) in faces.iter_mut().enumerate() {
            for px in face.pixels_mut() {
                *px = Rgba([index as u8 * 10, 0, 0, 255]);
            }
        }
        let pano = Pano::from_faces(faces).unwrap();
        let cross = pano.to_cross();
        assert_eq!(cross.width(), 32);
        assert_eq!(cross.height(), 24);
        // +X 在 (2,1)、-X 在 (0,1)、+Y 在 (1,0)、-Y 在 (1,2)、+Z 在 (1,1)、-Z 在 (3,1)
        let at = |col: u32, row: u32| cross.get_pixel(col * 8 + 4, row * 8 + 4)[0];
        assert_eq!(at(2, 1), 0);
        assert_eq!(at(0, 1), 10);
        assert_eq!(at(1, 0), 20);
        assert_eq!(at(1, 2), 30);
        assert_eq!(at(1, 1), 40);
        assert_eq!(at(3, 1), 50);
        // 四角留空
        assert_eq!(cross.get_pixel(4, 4)[3], 0);
        assert_eq!(cross.get_pixel(28, 20)[3], 0);
    }

    /// T 型：3×4，且能从十字再转回来（面片内容不变）。
    #[test]
    fn tee_matches_cross_through_faces() {
        let mut faces: [RgbaImage; 6] = std::array::from_fn(|_| RgbaImage::new(8, 8));
        for (index, face) in faces.iter_mut().enumerate() {
            for px in face.pixels_mut() {
                *px = Rgba([index as u8 * 10, 0, 0, 255]);
            }
        }
        let pano = Pano::from_faces(faces).unwrap();
        let tee = pano.to_tee();
        assert_eq!((tee.width(), tee.height()), (24, 32));
        let back = Pano::from_tee(&tee).unwrap();
        let cross = back.to_cross();
        let at = |col: u32, row: u32| cross.get_pixel(col * 8 + 4, row * 8 + 4)[0];
        assert_eq!(at(2, 1), 0);
        assert_eq!(at(0, 1), 10);
        assert_eq!(at(1, 1), 40);
        assert_eq!(at(3, 1), 50);
    }

    /// 平面图不能当球面用。
    #[test]
    fn flat_cannot_be_projected() {
        let src = RgbaImage::new(64, 32);
        assert!(convert(&src, Layout::Flat, Layout::Equirect).is_err());
        // 目标是平板图则原样复制
        let out = convert(&src, Layout::Equirect, Layout::Flat).unwrap();
        assert_eq!((out.width(), out.height()), (64, 32));
    }

    /// 圆柱往返：垂直方向 tan 展开后还能回得来（中心纬线附近误差最小）。
    #[test]
    fn cylinder_round_trip_is_close() {
        let mut src = RgbaImage::new(256, 128);
        for y in 0..128 {
            for x in 0..256 {
                src.put_pixel(x, y, Rgba([(x % 256) as u8, (y * 2) as u8, 128, 255]));
            }
        }
        let pano = Pano::from_equirect(&src, 64);
        let cyl = pano.to_cylinder(256);
        let back = Pano::from_cylinder(&cyl, 64).to_equirect(256);
        // 只验赤道附近（远离天顶，atan 展开误差小）
        for (x, y) in [(64u32, 62u32), (128, 64), (192, 66)] {
            let a = src.get_pixel(x, y);
            let b = back.get_pixel(x, y);
            for c in 0..3 {
                let diff = (a[c] as i32 - b[c] as i32).abs();
                assert!(diff <= 40, "({x},{y}) 第 {c} 通道差 {diff}");
            }
        }
    }

    /// 长宽比 + 空位猜布局。
    #[test]
    fn guesses_layouts_by_ratio_and_empty_corners() {
        let filled = |w: u32, h: u32| {
            let mut img = RgbaImage::from_pixel(w, h, Rgba([120, 130, 140, 255]));
            // 随便点几笔，避免被当成纯色
            img.put_pixel(0, 0, Rgba([200, 200, 200, 255]));
            img
        };
        assert_eq!(guess_layout(&filled(4096, 2048)), Layout::Equirect);
        assert_eq!(guess_layout(&filled(3072, 512)), Layout::CubeFaces);
        // 4:3 / 3:4 但角落有内容 → 普通照片，不能当十字/T 型
        assert_eq!(guess_layout(&filled(1024, 768)), Layout::Flat);
        assert_eq!(guess_layout(&filled(768, 1024)), Layout::Flat);
        assert_eq!(guess_layout(&filled(800, 600)), Layout::Flat);

        // 真十字图：四角空着
        let mut cross = RgbaImage::from_pixel(1024, 768, Rgba([120, 130, 140, 255]));
        for (col, row) in [(0u32, 0u32), (3, 0), (0, 2), (3, 2)] {
            for y in row * 256..(row + 1) * 256 {
                for x in col * 256..(col + 1) * 256 {
                    cross.put_pixel(x, y, Rgba([0, 0, 0, 0]));
                }
            }
        }
        assert_eq!(guess_layout(&cross), Layout::Cross);

        // 真 T 型图：3×4，空位 (0,0) (2,0) (0,3) (2,3)
        let mut tee = RgbaImage::from_pixel(768, 1024, Rgba([120, 130, 140, 255]));
        for (col, row) in [(0u32, 0u32), (2, 0), (0, 3), (2, 3)] {
            for y in row * 256..(row + 1) * 256 {
                for x in col * 256..(col + 1) * 256 {
                    tee.put_pixel(x, y, Rgba([0, 0, 0, 0]));
                }
            }
        }
        assert_eq!(guess_layout(&tee), Layout::Tee);
    }
}


// ---------------------------------------------------------------- 交互视图（GPUI）

/// 交互视图的相机状态：水平角 / 俯仰角 / 视野角（度）。
#[derive(Debug, Clone, Copy)]
pub struct View {
    pub yaw: f32,
    pub pitch: f32,
    pub fov: f32,
}

impl Default for View {
    fn default() -> Self {
        // 和 egui 版 `pano_gl::View::default()` 同一档 75°：90° 太广，
        // 画面两边被拉得厉害（用户：「360 的还是不对」）。
        Self { yaw: 0.0, pitch: 0.0, fov: 75.0 }
    }
}

impl View {
    pub fn clamp(&mut self) {
        // 俯仰夹在 ±88°，别让画面翻过头顶。
        self.pitch = self.pitch.clamp(-88.0_f32.to_radians(), 88.0_f32.to_radians());
        self.fov = self.fov.clamp(10.0, 120.0);
        let tau = std::f32::consts::TAU;
        self.yaw = (self.yaw + std::f32::consts::PI).rem_euclid(tau) - std::f32::consts::PI;
    }
    /// 拖动改朝向。**手感按「抓住画面拖」**，和 egui 版一致：
    /// 拖右 → 视角左转、拖下 → 视角上抬；每像素角度按垂直视野角与视口高度换算，
    /// 缩放后手感不变（egui 的 `fov / area.height`）。
    pub fn orbit(&mut self, dx: f32, dy: f32, viewport_h: f32) {
        let per_pixel = self.fov.to_radians() / viewport_h.max(1.0);
        self.yaw -= dx * per_pixel;
        self.pitch += dy * per_pixel;
        self.clamp();
    }
    /// 滚轮改视野角（`scroll` 是像素增量，上滚为正 = 拉近）。
    pub fn zoom(&mut self, scroll: f32) {
        self.fov = (self.fov * (-scroll * 0.0015).exp()).clamp(10.0, 120.0);
    }
}

/// `atan2` 的快速版：七次多项式 + 象限修正，`|z| ≤ 1` 上最大误差 **3.8e-8 rad**。
///
/// 为什么要自己写：mingw 下 `f32::atan2` 走 libm 的软件实现、不内联，实测
/// **一对 sin/atan2 要 97 ns**，92 万像素光三角函数就是 90 ms —— 拖动会卡成幻灯片。
///
/// **系数必须覆盖到 `z = 1`，不能只图 `|z| ≤ tan(π/8)` 收敛好**：`y`/`x` 谁大谁小
/// 要交换、交换分支靠 `π/2 - a` 补回，两支在 `|y| == |x|`（正 45° 对角线）处能对上
/// 的唯一条件是 `poly(1) == π/4`。旧系数在 `z = 1` 处偏 0.0117 rad，两支相差
/// **1.34° 经度**，投影时表现为一条竖直硬缝：左边内容被多画/错位一截，右边接不上。
/// 用户 2026-11-21 三次反馈的「全景接缝」就是它 —— 转到经度 135°/225° 方向
/// （实验室里正好是净化台、两个人）就正对这条缝，转到门口（经度 0°）则看不到。
#[inline]
fn fast_atan2(y: f32, x: f32) -> f32 {
    let (ay, ax) = (y.abs(), x.abs());
    // 把参数压到 |z| ≤ 1，事后再补回 π/2。
    let (z, swapped) = if ay > ax {
        (ax / ay.max(1e-20), true)
    } else {
        (ay / ax.max(1e-20), false)
    };
    let z2 = z * z;
    // 七次 minimax：`poly(1) = 0.785398126`，和 π/4 差 4e-8，交换分支因此严丝合缝。
    let mut a = z
        * (0.999_999_33
            + z2 * (-0.333_298_56
                + z2 * (0.199_465_36
                    + z2 * (-0.139_085_34
                        + z2 * (0.096_420_04
                            + z2 * (-0.055_909_89 + z2 * (0.021_861_23 + z2 * -0.004_054_06)))))));
    if swapped {
        a = std::f32::consts::FRAC_PI_2 - a;
    }
    if x < 0.0 {
        a = std::f32::consts::PI - a;
    }
    if y < 0.0 {
        a = -a;
    }
    a
}

/// 把一个球面（等距柱面 2:1）投成透视画面。
///
/// 逐像素：屏幕坐标 → 相机空间射线（`sx, sy, 1`）→ 乘 `Ry(yaw)·Rx(pitch)` 得世界方向
/// → 经纬 uv → 双线性采样。和 egui 版 `pano_gl.rs` 的片元着色器是同一套式子，
/// 唯一区别是这里在 CPU 上跑。
///
/// 三个必须守住的点：
/// 1. **纬度/经度要用 `atan2` 求**，不能拿未归一化的 `dir[1]` 直接 `asin`。
///    `asin` 假设 `|dir| = 1`，边缘处 |dir| > 1 会让纬度偏大、画面往极点「卷」成鱼眼
///    （2026-11-17 用户：「新版和旧版的全景差距很大」就是这个）。
///    `atan2(dy, sqrt(dx²+dz²))` 对长度不敏感，天然不会出这个错，还省掉一次归一化。
/// 2. 三角函数用 [`fast_atan2`]：libm 的 `atan2/asin` 实测 97 ns 一对，顶不住。
/// 3. 采样直接读写字节缓冲，`get_pixel` 每次带边界检查，92 万像素要多花几十毫秒。
#[cfg(test)]
pub fn view_equirect(src: &RgbaImage, view: View, width: u32, height: u32) -> RgbaImage {
    project(src, view, width, height, false)
}

/// 投影同一视角，但输出按 **BGRA** 写（GPUI 的 `RenderImage` 要这个顺序）。
///
/// 单独开一条路是为了省掉「投完再把整张图逐像素 swap 一遍」——1600×1000 的输出
/// 那一遍就是 3~4 ms，视频每帧都白花。
pub fn view_equirect_bgra(src: &RgbaImage, view: View, width: u32, height: u32) -> RgbaImage {
    project(src, view, width, height, true)
}

fn project(src: &RgbaImage, view: View, width: u32, height: u32, swap_out: bool) -> RgbaImage {
    let width = width.max(2) as usize;
    let height = height.max(2) as usize;
    let mut out = RgbaImage::new(width as u32, height as u32);
    if src.width() == 0 || src.height() == 0 {
        return out;
    }
    let forward = dir_from_lon_lat(view.yaw, view.pitch);
    // 右向量 = 世界上方 (0,1,0) × forward = [f.z, 0, -f.x]（正对 +Z 时是 +X）。
    let right = {
        let len = (forward[2] * forward[2] + forward[0] * forward[0]).sqrt();
        if len < 1e-6 { [1.0, 0.0, 0.0] } else { [forward[2] / len, 0.0, -forward[0] / len] }
    };
    // 相机上向量 = forward × right（正对 +Z 时是 +Y）。
    let up = [
        forward[1] * right[2] - forward[2] * right[1],
        forward[2] * right[0] - forward[0] * right[2],
        forward[0] * right[1] - forward[1] * right[0],
    ];
    let aspect = width as f32 / height as f32;
    let tan_half = (view.fov.to_radians() * 0.5).tan();
    let (sw, sh) = (src.width() as usize, src.height() as usize);
    let sraw = src.as_raw();
    let ow = width;
    let obuf: &mut [u8] = out.as_mut();
    // 一帧 92 万像素、纯标量运算要 35 ms，单线程顶不住 30fps 全景视频：
    // 按行分带、每带一个线程（`chunks_mut` 天然切出不相交的 &mut [u8]）。
    // 小图（拖动时的低分辨率预览）不值得开线程，直接自己算。
    let threads = if width * height < 150_000 {
        1
    } else {
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 16)
    };
    if threads == 1 {
        render_band(sraw, sw, sh, forward, right, up, tan_half, aspect, width, height, 0, obuf, swap_out);
    } else {
        let band_rows = height.div_ceil(threads);
        std::thread::scope(|scope| {
            for (index, band) in obuf.chunks_mut(band_rows * ow * 4).enumerate() {
                let y_start = index * band_rows;
                scope.spawn(move || {
                    render_band(sraw, sw, sh, forward, right, up, tan_half, aspect, width, height, y_start, band, swap_out);
                });
            }
        });
    }
    out
}

/// 把 `band`（从第 `y_start` 行开始的一段输出）填满。
#[allow(clippy::too_many_arguments)]
fn render_band(
    sraw: &[u8],
    sw: usize,
    sh: usize,
    forward: [f32; 3],
    right: [f32; 3],
    up: [f32; 3],
    tan_half: f32,
    aspect: f32,
    width: usize,
    height: usize,
    y_start: usize,
    band: &mut [u8],
    swap_out: bool,
) {
    let inv_tau = 1.0 / std::f32::consts::TAU;
    let inv_pi = 1.0 / std::f32::consts::PI;
    let ow = width;
    for (row, dst) in band.chunks_mut(ow * 4).enumerate() {
        let y = y_start + row;
        if y >= height {
            break;
        }
        let ndc_y = 1.0 - 2.0 * (y as f32 + 0.5) / height as f32;
        let sy = ndc_y * tan_half;
        for x in 0..width {
            let ndc_x = 2.0 * (x as f32 + 0.5) / width as f32 - 1.0;
            let sx = ndc_x * tan_half * aspect;
            let dx = forward[0] + right[0] * sx + up[0] * sy;
            let dy = forward[1] + right[1] * sx + up[1] * sy;
            let dz = forward[2] + right[2] * sx + up[2] * sy;
            let horiz = (dx * dx + dz * dz).sqrt();
            let lon = fast_atan2(dx, dz);
            let lat = fast_atan2(dy, horiz);
            let u = lon * inv_tau + 0.5;
            let v = 0.5 - lat * inv_pi;
            // 双线性：经度方向环绕、纬度方向夹紧（和 `sample_wrap_x` 同一语义）。
            let fx = u * sw as f32 - 0.5;
            let fy = v * sh as f32 - 0.5;
            // `f32::floor()` 在 SSE2 目标上也是 libm 调用，用截断 + 修正代替。
            let fx0i = {
                let t = fx as i32;
                if t as f32 > fx { t - 1 } else { t }
            };
            let fy0i = {
                let t = fy as i32;
                if t as f32 > fy { t - 1 } else { t }
            };
            let tx = fx - fx0i as f32;
            let ty = fy - fy0i as f32;
            let x0 = {
                // u ∈ (0, 1] ⇒ fx0 ∈ [-1, sw-1]，一次条件收紧就够。
                // 千万别用 `rem_euclid`：i64 取余是硬件除法，92 万像素能耗掉一半时间。
                let mut xi = fx0i;
                if xi < 0 {
                    xi += sw as i32;
                } else if xi >= sw as i32 {
                    xi -= sw as i32;
                }
                xi as usize
            };
            let x1 = if x0 + 1 == sw { 0 } else { x0 + 1 };
            let y0 = fy0i.clamp(0, sh as i32 - 1) as usize;
            let y1 = if y0 + 1 == sh { y0 } else { y0 + 1 };
            let (i00, i10) = ((y0 * sw + x0) * 4, (y0 * sw + x1) * 4);
            let (i01, i11) = ((y1 * sw + x0) * 4, (y1 * sw + x1) * 4);
            // 双线性走 8 位定点（权重和 = 256）：`f32::round()` 在 mingw 上是 libm
            // 调用，四通道各来一次就能吃掉一半时间。
            let w00 = ((1.0 - tx) * (1.0 - ty) * 256.0) as u32;
            let w10 = (tx * (1.0 - ty) * 256.0) as u32;
            let w01 = ((1.0 - tx) * ty * 256.0) as u32;
            let w11 = (tx * ty * 256.0) as u32;
            let o = x * 4;
            for c in 0..4 {
                let acc = sraw[i00 + c] as u32 * w00
                    + sraw[i10 + c] as u32 * w10
                    + sraw[i01 + c] as u32 * w01
                    + sraw[i11 + c] as u32 * w11;
                let at = if swap_out && (c == 0 || c == 2) { o + 2 - c } else { o + c };
                dst[at] = ((acc + 128) >> 8).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod view_tests {
    use super::*;
    #[test]
    fn view_centre_reads_the_forward_pixel() {
        // 2:1 球面图，正前方（u=0.5, v=0.5）涂红，其余涂黑。
        let mut src = RgbaImage::from_pixel(64, 32, Rgba([0, 0, 0, 255]));
        src.put_pixel(32, 16, Rgba([255, 0, 0, 255]));
        let out = view_equirect(&src, View::default(), 32, 32);
        let centre = out.get_pixel(16, 16).0;
        assert!(centre[0] > 40, "中心应取到正前方那块像素，实际 {centre:?}");
        let view = View { yaw: std::f32::consts::PI, ..View::default() };
        let behind = view_equirect(&src, view, 32, 32);
        assert!(behind.get_pixel(16, 16).0[0] < centre[0]);
    }
    /// **和 egui 版着色器逐像素对齐**：拿 `pano_gl.rs` 的片元着色器式子
    /// （真实 `atan2` / `asin`）当参考，`view_equirect` 的结果必须一致。
    ///
    /// 这是「新版和旧版全景差距很大」那条的回归测试：以前这里用未归一化的方向
    /// 直接 `asin(y)`，边缘纬度偏大，画面像鱼眼。
    #[test]
    fn matches_the_egui_shader_pixel_for_pixel() {
        let (sw, sh) = (256u32, 128u32);
        let mut src = RgbaImage::new(sw, sh);
        for y in 0..sh {
            for x in 0..sw {
                let r = (x * 255 / (sw - 1)) as u8;
                let g = (y * 255 / (sh - 1)) as u8;
                // 蓝也必须是**连续**的：早先写 `((x + y) % 97) * 2` 是锯齿，
                // 采样点差半个像素就会跨过断崖差出 190，测出来全是假阳性。
                let b = (((x * 3 + y * 5) * 255) / (sw * 3 + sh * 5)) as u8;
                src.put_pixel(x, y, Rgba([r, g, b, 255]));
            }
        }
        for (yaw, pitch, fov) in [(0.0f32, 0.0f32, 75.0f32), (0.7, 0.4, 60.0), (-1.2, -0.5, 100.0)] {
            let (ow, oh) = (96u32, 72u32);
            let out = view_equirect(&src, View { yaw, pitch, fov }, ow, oh);
            let aspect = ow as f32 / oh as f32;
            let tan_half = (fov.to_radians() * 0.5).tan();
            let (sp, cp) = pitch.sin_cos();
            let (sy, cy) = yaw.sin_cos();
            let mut worst = 0i32;
            let mut probe = (0u32, 0u32, [0u8; 4], [0u8; 4]);
            for y in 0..oh {
                for x in 0..ow {
                    let ndc_x = 2.0 * (x as f32 + 0.5) / ow as f32 - 1.0;
                    let ndc_y = 1.0 - 2.0 * (y as f32 + 0.5) / oh as f32;
                    let v = [ndc_x * aspect * tan_half, ndc_y * tan_half, 1.0];
                    let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
                    let v = [v[0] / n, v[1] / n, v[2] / n];
                    // Ry(yaw)·Rx(pitch)（着色器顺序）；GPUI 的 pitch 符号与之相反。
                    let p = [v[0], cp * v[1] + sp * v[2], -sp * v[1] + cp * v[2]];
                    let d = [cy * p[0] + sy * p[2], p[1], -sy * p[0] + cy * p[2]];
                    let lon = d[0].atan2(d[2]);
                    let lat = d[1].clamp(-1.0, 1.0).asin();
                    let u = lon / std::f32::consts::TAU + 0.5;
                    let vv = 0.5 - lat / std::f32::consts::PI;
                    let want = sample_wrap_x(&src, u * sw as f32 - 0.5, vv * sh as f32 - 0.5);
                    let got = out.get_pixel(x, y);
                    for c in 0..3 {
                        let diff = (want[c] as i32 - got[c] as i32).abs();
                        if diff > worst {
                            worst = diff;
                            probe = (x, y, want.0, got.0);
                        }
                    }
                }
            }
            assert!(worst <= 3, "yaw={yaw} pitch={pitch} fov={fov}: 最大通道差 {worst} @ {probe:?}");
        }
    }

    /// 双鱼眼素材：左眼红、右眼蓝，转成经纬图后「正面」该是红、「背面」该是蓝。
    fn dual_fisheye_pair() -> RgbaImage {
        let mut img = RgbaImage::from_pixel(800, 400, Rgba([0, 0, 0, 255]));
        for (cx, color) in [(200u32, [220u8, 30, 30]), (600u32, [30, 30, 220])] {
            for y in 0..400u32 {
                for x in 0..800u32 {
                    let dx = x as f32 - cx as f32;
                    let dy = y as f32 - 200.0;
                    if (dx * dx + dy * dy).sqrt() <= 190.0 {
                        img.put_pixel(x, y, Rgba([color[0], color[1], color[2], 255]));
                    }
                }
            }
        }
        img
    }

    #[test]
    fn two_to_one_is_always_equirect_and_16_by_9_needs_black_corners() {
        // 2:1 无条件经纬图：连真双圆盘也不自动摊平，避免亮度误判造出拼接带。
        let img = dual_fisheye_pair();
        assert_eq!(guess_layout(&img), Layout::Equirect);
        let equirect = RgbaImage::from_pixel(800, 400, Rgba([120, 120, 120, 255]));
        assert_eq!(guess_layout(&equirect), Layout::Equirect);

        // 16:9 且四角是纯黑圆盘底 → 才自动识别为双鱼眼。
        let mut pair = RgbaImage::from_pixel(800, 450, Rgba([0, 0, 0, 255]));
        for (cx, color) in [(200u32, [220u8, 30, 30]), (600u32, [30, 30, 220])] {
            for y in 0..450u32 {
                for x in 0..800u32 {
                    let dx = x as f32 - cx as f32;
                    let dy = y as f32 - 225.0;
                    if (dx * dx + dy * dy).sqrt() <= 210.0 {
                        pair.put_pixel(x, y, Rgba([color[0], color[1], color[2], 255]));
                    }
                }
            }
        }
        assert_eq!(guess_layout(&pair), Layout::DualFisheye);
        // 16:9 普通画面（四角不黑）→ Flat，视频路径会按经纬图照投、不摊平。
        let plain = RgbaImage::from_pixel(800, 450, Rgba([120, 120, 120, 255]));
        assert_eq!(guess_layout(&plain), Layout::Flat);
    }

    #[test]
    fn seam_healing_only_touches_discontinuous_edges() {
        let (w, h) = (256u32, 128u32);
        // 左半比右半亮 60：模拟两镜头曝光不一致的背面硬缝。
        let mut src = RgbaImage::from_pixel(w, h, Rgba([100, 110, 120, 255]));
        for x in 0..w / 2 {
            for y in 0..h {
                src.put_pixel(x, y, Rgba([160, 110, 120, 255]));
            }
        }
        let gap = |img: &RgbaImage| {
            (img.get_pixel(0, 64).0[0] as i32 - img.get_pixel(w - 1, 64).0[0] as i32).abs()
        };
        let out = heal_equirect_seam(&src);
        assert_eq!(out.get_pixel(128, 64).0, src.get_pixel(128, 64).0, "中段不能被改动");
        assert!(gap(&out) < gap(&src) / 2, "边缘缝没收敛：{} → {}", gap(&src), gap(&out));
        // 本来就无缝的图必须原样返回，不能把画质越修越糊。
        let clean = RgbaImage::from_pixel(w, h, Rgba([100, 110, 120, 255]));
        assert_eq!(heal_equirect_seam(&clean).as_raw(), clean.as_raw());
    }

    /// `fast_atan2` 必须**处处贴合真 atan2**，尤其是 `|y| == |x|`（正 45° 对角线）。
    ///
    /// 旧五次多项式只在 `|z| ≤ tan(π/8)` 内准，`z` 逼近 1 时偏 0.0117 rad；而交换
    /// 分支要靠 `π/2 - a` 补回，两支在 45° 处相差 **0.0234 rad = 1.34° 经度** →
    /// 投影出来就是一条竖直硬缝，左边内容多画一截、右边接不上。
    /// 用户 2026-11-21 反复反馈的「全景接缝」正是这条（对着经度 135°/225° 才看得见）。
    #[test]
    fn fast_atan2_is_continuous_across_the_diagonal() {
        let mut worst = 0f32;
        for i in 0..=7200 {
            let angle = i as f32 / 7200.0 * std::f32::consts::TAU - std::f32::consts::PI;
            let (sin, cos) = angle.sin_cos();
            let got = fast_atan2(sin, cos);
            let mut diff = (got - sin.atan2(cos)).abs();
            if diff > std::f32::consts::PI { diff = std::f32::consts::TAU - diff; }
            worst = worst.max(diff);
        }
        assert!(worst < 1e-5, "fast_atan2 与真 atan2 最大相差 {worst} rad");
        // 从 44.95° 扫到 45.05°：角度只差 0.1°，结果也必须只差 0.1°。
        // 旧系数在这一步会多跳 1.34°（≈0.0234 rad），正是那条竖缝。
        let below = fast_atan2(44.95f32.to_radians().tan(), 1.0).to_degrees();
        let above = fast_atan2(45.05f32.to_radians().tan(), 1.0).to_degrees();
        assert!(((above - below) - 0.1).abs() < 0.01, "45° 处跳变：{below}° → {above}°");
    }

    /// 窄视场透视视图**不能有竖直硬缝**：给一张高对比正弦条纹的球面图，
    /// 朝 135°（对角线）看过去，相邻列之间只允许平滑变化。
    /// 旧 `fast_atan2` 在这里把采样点挪了近一列源像素，条纹会突然错位一段。
    #[test]
    fn narrow_perspective_view_has_no_vertical_seam() {
        let (sw, sh) = (512u32, 256u32);
        let mut src = RgbaImage::new(sw, sh);
        for y in 0..sh {
            for x in 0..sw {
                let value = (127.5 + 120.0 * (std::f32::consts::TAU * x as f32 / 8.0).sin()) as u8;
                src.put_pixel(x, y, Rgba([value, value, value, 255]));
            }
        }
        let out = view_equirect(
            &src,
            View { yaw: 135f32.to_radians(), pitch: 0.0, fov: 6.0 },
            480,
            270,
        );
        let mut worst = 0i32;
        let mut at = 0u32;
        for y in (0..270u32).step_by(9) {
            for x in 1..480u32 {
                let step = (out.get_pixel(x, y).0[0] as i32 - out.get_pixel(x - 1, y).0[0] as i32).abs();
                if step > worst { worst = step; at = x; }
            }
        }
        assert!(worst < 20, "第 {at} 列出现 {worst} 的跳变（条纹应连续）");
    }

    #[test]
    fn dual_fisheye_unwraps_to_equirect_with_the_right_eyes() {
        let img = dual_fisheye_pair();
        let out = convert(&img, Layout::DualFisheye, Layout::Equirect).expect("转不了");
        assert_eq!(out.dimensions(), (800, 400));
        let front = out.get_pixel(400, 200);
        let back = out.get_pixel(2, 200);
        assert!(front[0] > 120 && front[2] < 100, "正前方该是左眼（红），实际 {front:?}");
        assert!(back[2] > 120 && back[0] < 100, "背面该是右眼（蓝），实际 {back:?}");
    }

    #[test]
    fn view_clamps_pitch_and_fov() {
        let mut view = View { pitch: 5.0, fov: 400.0, yaw: 9.0 };
        view.clamp();
        assert!(view.pitch <= 88.0_f32.to_radians() + 1e-4 && view.fov <= 120.0);
        assert!(view.yaw > -4.0 && view.yaw < 4.0);
    }

    /// 离屏投影一张，用来肉眼查接缝：`CUBBY_PANO_DUMP=<图> CUBBY_PANO_OUT=<出图> [CUBBY_PANO_YAW=度]`
    /// 跑 `cargo test -p cubby-gpui dump_projection -- --ignored --nocapture`。
    #[test]
    #[ignore]
    fn dump_projection() {
        let (Ok(source), Ok(out)) = (
            std::env::var("CUBBY_PANO_DUMP"),
            std::env::var("CUBBY_PANO_OUT"),
        ) else {
            return;
        };
        let yaw: f32 = std::env::var("CUBBY_PANO_YAW")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0.0);
        let mut rgba = image::open(&source).expect("读不了源图").to_rgba8();
        // 视频帧进来是 BGRA：先换回去，模拟 `video_equirect`。
        for pixel in rgba.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        // 走一遍真实链路：自动判布局 → 转成经纬图（双鱼眼就靠这一步摊开）。
        let layout = std::env::var("CUBBY_PANO_LAYOUT")
            .ok()
            .and_then(|name| Layout::ALL.into_iter().find(|l| l.suffix() == name))
            .unwrap_or_else(|| guess_layout(&rgba));
        let rgba = if layout == Layout::Equirect || !layout.is_spherical() {
            rgba
        } else {
            convert(&rgba, layout, Layout::Equirect).expect("转不成经纬图")
        };
        println!("LAYOUT {}", layout.suffix());
        let fov: f32 = std::env::var("CUBBY_PANO_FOV")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(75.0);
        let view = View { yaw: yaw.to_radians(), pitch: 0.0, fov };
        let mut projected = view_equirect_bgra(&rgba, view, 1600, 900);
        // 输出同样是 BGRA，存 PNG 前换回 RGB。
        for pixel in projected.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        projected.save(&out).expect("存不了输出");
        println!("DUMPED {out} yaw={yaw}");
    }
}
