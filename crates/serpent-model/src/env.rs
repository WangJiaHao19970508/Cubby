//! HDRI 环境光：等距圆柱（equirectangular）HDR 贴图 → 漫反射辐照度 + 粗糙镜面反射近似。
//!
//! 对半球按余弦和立体角积分，得到以 π 归一化的漫反射辐照度。CPU 与 GPU 共用。
use std::sync::atomic::{AtomicUsize, Ordering};
use std::f32::consts::{PI, TAU};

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
    let image = image::load_from_memory_with_format(preset.bytes, image::ImageFormat::Hdr).ok()?;
    let env = Environment::prepare(image.into_rgb32f(), true)?;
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
    diffuse: Level,
    id: usize,
}

impl Environment {
    /// 从 HDR 字节解码。失败返回 `None`。
    pub fn from_hdr(bytes: &[u8]) -> Option<Arc<Environment>> {
        let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Hdr).ok()?;
        Self::prepare(image.into_rgb32f(), false)
    }

    pub fn id(&self) -> usize { self.id }

    /// 中性柔光，保留明暗方向，但避免硬灯箱边缘。
    pub fn soft_light() -> Arc<Self> {
        static SOFT: OnceLock<Arc<Environment>> = OnceLock::new();
        SOFT.get_or_init(|| {
            let rgb = image::Rgb32FImage::from_fn(256, 128, |x, y| {
                let [dx,dy,dz] = direction(x,y,256,128);
                let key = (-0.50*dx + 0.70*dy + 0.51*dz).max(0.).powi(8);
                let rim = (0.84*dx + 0.32*dy - 0.44*dz).max(0.).powi(12);
                image::Rgb([0.45 + 0.24*dy + 5.5*key + 3.0*rim;3])
            });
            Self::prepare(rgb, false).unwrap()
        }).clone()
    }

    pub fn from_file(path: &std::path::Path) -> Result<Arc<Self>, String> {
        let reader = image::ImageReader::open(path).map_err(|e| e.to_string())?;
        if !matches!(reader.format(), Some(image::ImageFormat::Hdr | image::ImageFormat::OpenExr)) {
            return Err("请选择 HDR 或 EXR 环境图".into());
        }
        let decoder = reader.into_decoder().map_err(|e| e.to_string())?;
        let (w,h) = image::ImageDecoder::dimensions(&decoder);
        if w == 0 || h == 0 || u64::from(w)*u64::from(h) > 8192*4096 {
            return Err("环境图无效或超过 8192 × 4096 像素上限".into());
        }
        let img = image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
        let rgb = img.into_rgb32f();
        let rgb = if w.max(h)>2048 {
            let scale = 2048. / w.max(h) as f32;
            image::imageops::resize(&rgb, (w as f32*scale).round().max(1.) as u32,
                (h as f32*scale).round().max(1.) as u32, image::imageops::FilterType::Triangle)
        } else { rgb };
        Self::prepare(rgb, false).ok_or_else(|| "环境图没有有效光照".into())
    }

    fn prepare(rgb: image::Rgb32FImage, neutral: bool) -> Option<Arc<Self>> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let (width,height) = rgb.dimensions();
        if width==0 || height==0 { return None; }
        let mut pixels = Vec::with_capacity((width*height) as usize);
        let mut sum = 0.0f64;
        let mut area = 0.0f64;
        for (y,row) in rgb.rows().enumerate() {
            let weight = (PI*(y as f32+0.5)/height as f32).sin() as f64;
            for pixel in row {
                let c = pixel.0.map(|v| if v.is_finite() { v.clamp(0.,65504.) } else { 0. });
                let luma = 0.2126*c[0]+0.7152*c[1]+0.0722*c[2];
                sum += luma as f64*weight;
                area += weight;
                pixels.push(if neutral { [luma;3] } else { c });
            }
        }
        if sum <= 0. { return None; }
        let gain = (area/sum).min(1e8) as f32;
        for c in &mut pixels {
            *c = c.map(|v| (v*gain).min(65504.));
        }
        let mut levels = vec![Level {width, height, pixels}];
        while levels.last()?.width.max(levels.last()?.height) > 16 {
            levels.push(downsample(levels.last()?));
        }
        let source = levels.iter().find(|l| l.width.max(l.height)<=64)?;
        let diffuse = convolve(source);
        Some(Arc::new(Self {levels, diffuse, id:NEXT.fetch_add(1,Ordering::Relaxed)}))
    }

    fn equirect(&self, level: &Level, dir: [f32; 3]) -> [f32; 3] {
        let d = normalize(dir);
        let u = 0.5 + d[0].atan2(-d[2]) / (2.0 * std::f32::consts::PI);
        let v = 0.5 - d[1].clamp(-1.0, 1.0).asin() / std::f32::consts::PI;
        sample_bilinear(level, u, v)
    }

    pub fn irradiance(&self, normal: [f32; 3]) -> [f32; 3] {
        self.equirect(&self.diffuse, normal)
    }

    pub fn specular(&self, dir: [f32; 3], roughness: f32) -> [f32; 3] {
        let r = roughness.clamp(0.,1.);
        let max = self.levels.len()-1;
        let lod = (r*(2.-r))*max as f32;
        let i = (lod as usize).min(max);
        let a = self.equirect(&self.levels[i],dir);
        let b = self.equirect(&self.levels[(i+1).min(max)],dir);
        let soft = self.irradiance(dir);
        std::array::from_fn(|k| {
            let v = a[k]+(b[k]-a[k])*lod.fract();
            v + (soft[k]-v)*r*r*(3.-2.*r)
        })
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

fn direction(x:u32,y:u32,w:u32,h:u32) -> [f32;3] {
    let theta = ((x as f32+0.5)/w as f32-0.5)*TAU;
    let phi = (0.5-(y as f32+0.5)/h as f32)*PI;
    [phi.cos()*theta.sin(),phi.sin(),-phi.cos()*theta.cos()]
}

fn convolve(src:&Level) -> Level {
    let samples: Vec<_> = src.pixels.iter().enumerate().map(|(i,c)| {
        let d = direction(i as u32%src.width,i as u32/src.width,src.width,src.height);
        (d, (1.-d[1]*d[1]).max(0.).sqrt(), c)
    }).collect();
    let (width,height) = (32,16);
    let pixels = (0..width*height).map(|i| {
        let n = direction(i%width,i/width,width,height);
        let mut sum = [0.;3];
        let mut total = 0.;
        for &(d,area,c) in &samples {
            let weight = crate::mesh::dot(n,d).max(0.)*area;
            for k in 0..3 { sum[k] += weight*c[k]; }
            total += weight;
        }
        if total>0. {sum.map(|v|v/total)} else {src.pixels[0]}
    }).collect();
    Level {width,height,pixels}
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
    let y = (v * level.height as f32 - 0.5).clamp(0., (level.height-1) as f32);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let x1 = (x0 + 1) % level.width;
    let y1 = (y0 + 1).min(level.height - 1);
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn soft_diffuse_and_neutral_presets() {
        for p in PRESETS {
            let env = preset_environment(p.id).unwrap();
            let mut prev = env.irradiance([0.,0.,1.])[0];
            for i in 1..=360 {
                let t = i as f32 * TAU / 360.;
                let n = [t.sin(),0.,t.cos()];
                let [r,g,b] = env.irradiance(n);
                assert!((r-prev).abs()<0.09 && r==g && r==b);
                assert!((env.specular(n,1.)[0]-r).abs()<0.001);
                prev = r;
            }
        }
    }
    #[test]
    fn custom_hdr_and_exr_preserve_colour() {
        let temp = tempfile::tempdir().unwrap();
        let rgb = image::Rgb32FImage::from_pixel(16,8,image::Rgb([2.,1.,0.5]));
        for name in ["test.hdr","test.exr"] {
            let path = temp.path().join(name);
            rgb.save(&path).unwrap();
            let env = Environment::from_file(&path).unwrap();
            let [r,g,b] = env.irradiance([0.,1.,0.]);
            assert!((r-2.*g).abs()<0.01 && (g-2.*b).abs()<0.01);
            std::fs::write(&path,b"invalid").unwrap();
            assert!(Environment::from_file(&path).is_err());
        }
    }
}
