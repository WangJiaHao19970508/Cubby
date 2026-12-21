//! HDRI 环境光：等距圆柱（equirectangular）HDR 贴图 → 漫反射辐照度 + 粗糙镜面反射近似。
//!
//! 纯 CPU：加载时预生成逐级下采样的 mip 链，最粗的一级当作"辐照度"给漫反射；
//! 镜面反射按粗糙度在 mip 链上挑模糊层级。够用来让模型有环境感，不做真 IBL 积分。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use crate::mesh::normalize;

/// 一个内置 HDRI 预设（Poly Haven，CC0）。
pub struct Preset {
    pub id: &'static str,
    pub name: &'static str,
    pub file: &'static str,
    pub bytes: &'static [u8],
}

/// 内置预设。默认用影棚柔光箱（与上游一致）。
pub const PRESETS: &[Preset] = &[
    Preset {
        id: "ferndale-studio-03",
        name: "影棚柔光箱",
        file: "ferndale_studio_03_1k.hdr",
        bytes: include_bytes!("../assets/hdri/ferndale_studio_03_1k.hdr"),
    },
    Preset {
        id: "pergola-walkway",
        name: "户外晴天",
        file: "pergola_walkway_1k.hdr",
        bytes: include_bytes!("../assets/hdri/pergola_walkway_1k.hdr"),
    },
];

pub const DEFAULT_PRESET: &str = "ferndale-studio-03";

pub fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

fn env_cache() -> &'static Mutex<HashMap<&'static str, Arc<Environment>>> {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, Arc<Environment>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 按预设 id 取环境贴图，带全局缓存（同一张 HDR 只解码一次）。
pub fn preset_environment(id: &str) -> Option<Arc<Environment>> {
    let preset = preset(id)?;
    let mut cache = env_cache().lock().ok()?;
    if let Some(env) = cache.get(preset.id) {
        return Some(env.clone());
    }
    let env = Environment::from_hdr(preset.bytes)?;
    cache.insert(preset.id, env.clone());
    Some(env)
}

struct Level {
    width: u32,
    height: u32,
    pixels: Vec<[f32; 3]>,
}

/// 已加载的环境贴图。
pub struct Environment {
    levels: Vec<Level>,
}

impl Environment {
    /// 从 HDR 字节解码。失败返回 `None`。
    pub fn from_hdr(bytes: &[u8]) -> Option<Arc<Environment>> {
        let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Hdr).ok()?;
        let rgb = image.to_rgb32f();
        let (width, height) = (rgb.width(), rgb.height());
        if width == 0 || height == 0 {
            return None;
        }
        let raw = rgb.as_raw();
        let base = Level {
            width,
            height,
            pixels: raw.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect(),
        };
        let mut levels = vec![base];
        // 逐级减半，直到长边 <= 16；最粗的一级当辐照度。
        while levels.last().map(|l| l.width.max(l.height)).unwrap_or(0) > 16 {
            let next = downsample(levels.last().unwrap());
            levels.push(next);
        }
        Some(Arc::new(Environment { levels }))
    }

    fn equirect(&self, level: &Level, dir: [f32; 3]) -> [f32; 3] {
        let d = normalize(dir);
        let u = 0.5 + d[0].atan2(-d[2]) / (2.0 * std::f32::consts::PI);
        let v = 0.5 - d[1].clamp(-1.0, 1.0).asin() / std::f32::consts::PI;
        sample_bilinear(level, u, v)
    }

    /// 漫反射辐照度（用最模糊的一级近似）。
    pub fn irradiance(&self, normal: [f32; 3]) -> [f32; 3] {
        let level = self.levels.last().unwrap();
        self.equirect(level, normal)
    }

    /// 粗糙镜面反射：按 `roughness` 在 mip 链上取对应模糊层级。
    pub fn specular(&self, dir: [f32; 3], roughness: f32) -> [f32; 3] {
        let max = self.levels.len().saturating_sub(1);
        let index = ((roughness.clamp(0.0, 1.0) * max as f32).round() as usize).min(max);
        self.equirect(&self.levels[index], dir)
    }

    /// 背景色（沿视线方向的辐射），用于给画布铺环境背景。
    pub fn background(&self, dir: [f32; 3]) -> [f32; 3] {
        // 用偏模糊的一级，视觉更柔和。
        let index = self.levels.len().saturating_sub(1).min(2);
        self.equirect(&self.levels[index], dir)
    }

    /// 环境平均亮度，用来归一化曝光。
    pub fn average(&self) -> f32 {
        let level = self.levels.last().unwrap();
        let sum: f32 = level
            .pixels
            .iter()
            .map(|p| 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2])
            .sum();
        (sum / level.pixels.len().max(1) as f32).max(1e-3)
    }

    /// 最清晰的一级（等距圆柱，线性 HDR）：`(宽, 高, 逐像素 RGB)`。
    ///
    /// 给 GPU 渲染器上传 GL 纹理用。CPU 版是自己逐级 downsample，GPU 侧上传这一级
    /// 再开 `glGenerateMipmap` —— 两者都是逐级 2×2 平均，模糊层级一一对应，
    /// 所以同一套 LOD 下标（见 [`Environment::level_count`]）在两边上取值一致。
    pub fn base_level(&self) -> (u32, u32, &[[f32; 3]]) {
        let level = &self.levels[0];
        (level.width, level.height, &level.pixels)
    }

    /// mip 链长度（`base_level` 是第 0 级，最粗一级是最后一级）。
    pub fn level_count(&self) -> usize {
        self.levels.len()
    }
}

fn downsample(level: &Level) -> Level {
    let width = (level.width / 2).max(1);
    let height = (level.height / 2).max(1);
    let mut pixels = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        for x in 0..width {
            let mut acc = [0.0f32; 3];
            let mut count = 0.0f32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let sx = (x * 2 + dx).min(level.width - 1);
                    let sy = (y * 2 + dy).min(level.height - 1);
                    let i = (sy * level.width + sx) as usize;
                    if let Some(p) = level.pixels.get(i) {
                        acc[0] += p[0];
                        acc[1] += p[1];
                        acc[2] += p[2];
                        count += 1.0;
                    }
                }
            }
            let inv = if count > 0.0 { 1.0 / count } else { 0.0 };
            pixels.push([acc[0] * inv, acc[1] * inv, acc[2] * inv]);
        }
    }
    Level { width, height, pixels }
}

fn sample_bilinear(level: &Level, u: f32, v: f32) -> [f32; 3] {
    let wrap = |t: f32, n: u32| -> f32 {
        let t = t - t.floor();
        (t * n as f32 - 0.5).rem_euclid(n as f32)
    };
    let x = wrap(u, level.width);
    let y = wrap(v, level.height);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let x1 = (x0 + 1) % level.width;
    let y1 = (y0 + 1) % level.height;
    let texel = |x: u32, y: u32| -> [f32; 3] {
        level
            .pixels
            .get((y * level.width + x) as usize)
            .copied()
            .unwrap_or([0.0; 3])
    };
    let c00 = texel(x0, y0);
    let c10 = texel(x1, y0);
    let c01 = texel(x0, y1);
    let c11 = texel(x1, y1);
    let mut out = [0.0f32; 3];
    for k in 0..3 {
        let top = c00[k] * (1.0 - fx) + c10[k] * fx;
        let bottom = c01[k] * (1.0 - fx) + c11[k] * fx;
        out[k] = top * (1.0 - fy) + bottom * fy;
    }
    out
}
