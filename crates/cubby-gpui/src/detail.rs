//! 详情面板增强（0.1.312）+ 右键菜单用到的图像统计与格式转换。
//!
//! 对照 Sooty 演示里「右侧检视面板」补的三块：
//! - 主色板（`images::palette` 已有，只是之前没展示）
//! - 5 星评分 + Notes 备注 + Source URL 来源（落在 `settings.ratings / notes / sources`）
//! - 直方图（RGB / 亮度 / R / G / B 叠加山形 + Clipped / Mean / Std dev / Median / Pixels）
//!
//! 直方图与色板都按文件解码后缩到 256 边再统计（够画、够准），结果按
//! 「路径 + 大小 + 修改时间」缓存；同一张图不再重复解码。统计/解码都放后台线程，
//! 回来时通过 `cx.spawn` 的 `this.update` 写回主线程（不能在那儿碰 Entity）。
use gpui::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use crate::render;
use crate::theme::Palette;

/// 直方图的 5 个通道。`Rgb` 是 R/G/B 三条叠在一起，其余各一条。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Channel {
    #[default]
    Rgb,
    Luma,
    R,
    G,
    B,
}

impl Channel {
    pub const ALL: [Channel; 5] = [Channel::Rgb, Channel::Luma, Channel::R, Channel::G, Channel::B];

    pub fn label(self) -> &'static str {
        match self {
            Channel::Rgb => "RGB",
            Channel::Luma => "亮度",
            Channel::R => "R",
            Channel::G => "G",
            Channel::B => "B",
        }
    }

}

/// 一条通道 64 根柱（0…255 分桶）；高度按该通道自己的峰值归一。
#[derive(Clone, Debug, Default)]
pub struct ImageStats {
    /// 桶号：0..3 = RGB 的 R/G/B（3 目前不用），4 = 亮度，5..7 = 单独的 R/G/B。
    pub bins: Vec<[u32; 64]>,
    pub pixels: u64,
    pub mean: f32,
    pub std_dev: f32,
    pub median: u8,
    /// 暗部溢出比例（亮度 ≤ 2，0…1）。
    pub clipped_shadows: f32,
    /// 亮部溢出比例（亮度 ≥ 253，0…1）。
    pub clipped_highlights: f32,
}

/// 面板要展示的一整包：色板 + 统计。
#[derive(Clone, Debug)]
pub struct DetailData {
    pub palette: Vec<[u8; 3]>,
    pub stats: ImageStats,
    /// 用哪份像素算的（路径 + 大小 + 修改时间），变了才重算。
    pub key: String,
    /// `true` = 原图没整张解（太大或解不开），这份统计是按缩略图估的，
    /// 像素数和剪裁比例只能参考。面板会照实标出来，不拿它冒充原图数据。
    pub approx: bool,
}

pub fn file_key(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    Some(format!("{}|{}|{}", path.display(), meta.len(), mtime))
}

/// 是不是能算出直方图/色板的位图（图片；视频不在这套里，缩略图节点里已注明）。
pub fn is_raster_for_stats(path: &Path) -> bool {
    let ext = render::ext_of(path);
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "jfif" | "webp" | "bmp" | "gif" | "tif" | "tiff" | "ico")
}

/// 亮度（Rec.601 加权）。**必须用 `u32`**：`255 × 587` 已经超出 `u16`，原来的 `u16`
/// 版本在 debug 构建里直接 panic、在 release 里静默回绕，亮部的亮度/均值/中位数/剪裁
/// 全是错的（0.1.312 的两个单测就是被这里打断的）。
fn luma(r: u8, g: u8, b: u8) -> u8 {
    ((u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000) as u8
}

/// 统计一张已经解码好的缩略图（RGB/RGBA 都行）。
pub fn stats_of(image: &image::DynamicImage) -> (Vec<[u8; 3]>, ImageStats) {
    let palette = render::palette(image, 6);
    let rgba = image.to_rgba8();
    let mut bins: Vec<[u32; 64]> = vec![[0; 64]; 8];
    let mut n: u64 = 0;
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut hist = [0u64; 256];
    let mut shadows = 0u64;
    let mut highlights = 0u64;
    for px in rgba.pixels() {
        if px[3] < 128 {
            continue;
        }
        let (r, g, b) = (px[0], px[1], px[2]);
        let y = luma(r, g, b);
        let (br, bg, bb, by) = ((r >> 2) as usize, (g >> 2) as usize, (b >> 2) as usize, (y >> 2) as usize);
        bins[0][br] += 1;
        bins[1][bg] += 1;
        bins[2][bb] += 1;
        bins[4][by] += 1;
        bins[5][br] += 1;
        bins[6][bg] += 1;
        bins[7][bb] += 1;
        hist[y as usize] += 1;
        n += 1;
        let f = f64::from(y);
        sum += f;
        sum_sq += f * f;
        if y <= 2 { shadows += 1; }
        if y >= 253 { highlights += 1; }
    }
    let mut stats = ImageStats {
        bins,
        pixels: n,
        mean: 0.0,
        std_dev: 0.0,
        median: 0,
        clipped_shadows: 0.0,
        clipped_highlights: 0.0,
    };
    if n > 0 {
        let mean = sum / n as f64;
        let variance = (sum_sq / n as f64 - mean * mean).max(0.0);
        stats.mean = mean as f32;
        stats.std_dev = variance.sqrt() as f32;
        stats.clipped_shadows = shadows as f32 / n as f32;
        stats.clipped_highlights = highlights as f32 / n as f32;
        // 中位数：累计像素数到「一半」的那一桶；像素数为偶数时取靠下的那个
        // （两像素一黑一白算 0，不算 255）。
        let half = (n + 1) / 2;
        let mut acc = 0u64;
        for (value, count) in hist.iter().enumerate() {
            acc += count;
            if acc >= half {
                stats.median = value as u8;
                break;
            }
        }
    }
    (palette, stats)
}

/// 存进 `shared` 的一包：算的是哪张文件也带上，主线程按它落回缓存。
/// `Err` 说明这张图算不出来（读不到 / 解不开），主线程要把它记成「失败」，
/// 而不是让面板一直停在「正在计算」。
#[derive(Clone, Debug)]
pub struct SharedEntry {
    pub path: PathBuf,
    pub result: Result<DetailData, String>,
}

/// 把后台算好的结果取出来交还给调用方（主线程）。返回空说明还没好。
pub fn take_shared(shared: &Arc<std::sync::Mutex<Vec<SharedEntry>>>) -> Vec<SharedEntry> {
    shared.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
}

/// 后台把直方图/色板算出来，结果推进 `shared`（用 `Mutex` 而不是直接改 Entity：
/// 回调里只拿得到 `App`，够不着 `Root` 的字段）。主线程的 pump 每拍来取并落回缓存。
pub fn spawn_shared(path: PathBuf, thumb: Option<PathBuf>, shared: &Arc<std::sync::Mutex<Vec<SharedEntry>>>, cx: &mut App) {
    let sink = shared.clone();
    cx.background_executor()
        .spawn(async move {
            // 后台线程里一旦 panic，`pending` 就永远清不掉、面板会一直转圈；
            // 兜一层，把 panic 也当成「算不出来」交回主线程。
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compute(&path, thumb.as_deref())))
                .unwrap_or_else(|_| Err("统计这张图时出错（内部错误）".to_string()));
            if let Ok(mut queue) = sink.lock() {
                queue.push(SharedEntry { path, result });
            }
        })
        .detach();
}

/// 整图解码的像素上限：超过就不整张解（一张 1 亿像素的图解成 RGBA 要 400 MB，
/// 详情面板不该为几条统计把内存打爆），退到缩略图并标成估算。
const MAX_FULL_PIXELS: u64 = 40_000_000;

/// 后台解码算好的一包。整图解不开（太大 / 怪格式）就退到缩略图缓存里的图并标成
/// `approx`；两边都解不开就返回 `Err`，主线程据此把面板换成原因而不是一直转圈。
pub fn compute(path: &Path, thumb: Option<&Path>) -> Result<DetailData, String> {
    let key = file_key(path).ok_or_else(|| "读不到这个文件".to_string())?;
    let too_big = image::image_dimensions(path)
        .map(|(w, h)| u64::from(w) * u64::from(h) > MAX_FULL_PIXELS)
        .unwrap_or(false);
    let full = if too_big { None } else { render::decode_raster(path).ok() };
    let approx = full.is_none();
    let image = full
        .or_else(|| thumb.and_then(|t| render::decode_raster(t).ok()))
        .ok_or_else(|| if too_big { "图片太大，也没有可用的缩略图".to_string() } else { "这张图解不开（格式不支持或文件已损坏）".to_string() })?;
    let (palette, stats) = stats_of(&image);
    Ok(DetailData { palette, stats, key, approx })
}

/// 把直方图缓存放进根部（`Root::detail_cache`）。
#[derive(Default)]
pub struct DetailCache {
    pub data: HashMap<PathBuf, DetailData>,
    /// 正在后台算的路径（避免同一张图每次重绘都再起一个线程）。
    pub pending: std::collections::HashSet<PathBuf>,
    /// 算不出来的图：路径 →（当时的 key, 原因）。文件没变就不再重试，
    /// 面板也不再停在「正在计算」。
    pub failed: HashMap<PathBuf, (String, String)>,
    /// 插入顺序，超过 `CAPACITY` 时按它淘汰最旧的。
    order: Vec<PathBuf>,
}

impl DetailCache {
    /// 最多留这么多份（一份约 2 KB 统计 + 路径字符串）；翻久了也不会一直涨。
    pub const CAPACITY: usize = 96;

    /// 这份缓存是不是已经对应当前文件；不是就返回要（重新）算的那把 key。
    /// 「算不出来」也按 key 记住，文件没变就不会每帧重试。
    ///
    /// 缩略图算出来的估算版（`approx`）**不算数**：还得补一次整图统计。
    pub fn needs(&self, path: &Path) -> Option<String> {
        let key = file_key(path)?;
        if self.data.get(path).is_some_and(|data| data.key == key && !data.approx) {
            return None;
        }
        if self.failed.get(path).is_some_and(|(failed_key, _)| *failed_key == key) {
            return None;
        }
        Some(key)
    }

    /// 后台算好的一包落进缓存（顺手把旧的失败记录清掉）。
    pub fn put(&mut self, path: PathBuf, data: DetailData) {
        self.failed.remove(&path);
        if !self.data.contains_key(&path) {
            self.order.push(path.clone());
        }
        self.data.insert(path, data);
        while self.order.len() > Self::CAPACITY {
            let oldest = self.order.remove(0);
            self.data.remove(&oldest);
            self.failed.remove(&oldest);
        }
    }

    /// 记下这张图算不出来（原因给面板显示）。文件没变就不再重试。
    pub fn mark_failed(&mut self, path: &Path, reason: String) {
        let key = file_key(path).unwrap_or_default();
        // 不删 `data`：缩略图那份估算还得留在面板上，整图算不出来只是没法更准。
        // （只有连缩略图都没有时，面板才会显示这里记下的原因。）
        self.failed.insert(path.to_path_buf(), (key, reason));
        if self.failed.len() > Self::CAPACITY {
            self.failed.clear();
        }
    }

    /// 这张图上次算不出来的原因（文件没变才有）。
    pub fn failure(&self, path: &Path) -> Option<&str> {
        let key = file_key(path)?;
        self.failed
            .get(path)
            .and_then(|(failed_key, reason)| (failed_key == &key).then_some(reason.as_str()))
    }
}

// ---------------------------------------------------------------------------
// 右键菜单下拉样式
// ---------------------------------------------------------------------------

/// 给 `menu_item_key` 用：拿到菜单里「右对齐快捷键」的小胶囊。
pub fn menu_hint(pal: &Palette, hint: &str) -> Div {
    div()
        .flex_shrink_0()
        .px(px(5.))
        .h(px(18.))
        .flex()
        .items_center()
        .rounded(px(4.))
        .bg(rgba((pal.widget << 8) | 0x88))
        .text_size(px(10.5))
        .text_color(rgb(pal.weak))
        .child(hint.to_string())
}

// ---------------------------------------------------------------------------
// 图片格式转换（右键「转换为 PNG / WebP」）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConvertTarget {
    Png,
    Webp,
    Jpeg,
    Tiff,
    Bmp,
    Tx,
    NormalRg,
    NormalRgFlip,
    NormalFlip,
}

impl ConvertTarget {
    pub const ALL: [Self;6] = [Self::Png, Self::Jpeg, Self::Webp, Self::Tiff, Self::Bmp, Self::Tx];
    pub const NORMAL: [Self;3] = [Self::NormalRg, Self::NormalRgFlip, Self::NormalFlip];
    pub fn suffix(self) -> &'static str {
        match self {
            Self::NormalRg => "_normal",
            Self::NormalRgFlip => "_flipG_normal",
            Self::NormalFlip => "_flipG",
            _ => "",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG", Self::Webp => "WebP",
            Self::Jpeg => "JPG", Self::Tiff => "TIFF", Self::Bmp => "BMP", Self::Tx => "TX",
            Self::NormalRg => "黄绿转蓝", Self::NormalRgFlip => "转蓝并反转 G", Self::NormalFlip => "仅反转 G",
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            ConvertTarget::Png => "png",
            ConvertTarget::Webp => "webp",
            Self::Jpeg => "jpg", Self::Tiff => "tiff", Self::Bmp => "bmp", Self::Tx => "tx",
            Self::NormalRg | Self::NormalRgFlip | Self::NormalFlip => "png",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Resize {
    pub width: u32,
    pub height: u32,
    pub mode: u8, // 适应、填充、拉伸
    pub shrink_only: bool,
}

impl Resize {
    pub fn output(self, w:u32, h:u32) -> (u32,u32) {
        let (mut x,mut y)=(self.width,self.height);
        if self.mode==0 {
            let scale=(x as f64/w as f64).min(y as f64/h as f64);
            x=(w as f64*scale).round().max(1.) as u32;
            y=(h as f64*scale).round().max(1.) as u32;
        }
        if self.shrink_only && (x>w || y>h) { return (w,h); }
        (x,y)
    }
}

#[cfg(test)]
#[core::prelude::v1::test]
fn resize_copies_preserve_source_and_dimensions() {
    let source=std::env::temp_dir().join(format!("cubby-resize-{}.png",std::process::id()));
    image::RgbaImage::new(80,40).save(&source).unwrap();
    let mut rule=Resize{width:24,height:24,mode:0,shrink_only:false};
    for (mode,expected) in [(0,(24,12)),(1,(24,24)),(2,(24,24))] {
        rule.mode=mode;
        let (out,_)=convert_sized(&source,ConvertTarget::Png,Some(rule)).unwrap();
        assert_ne!(source,out);
        assert_eq!(image::image_dimensions(&out).unwrap(),expected);
        std::fs::remove_file(out).unwrap();
    }
    rule.shrink_only=true;
    assert_eq!(rule.output(12,10),(12,10));
    assert_eq!(image::image_dimensions(&source).unwrap(),(80,40));
    std::fs::remove_file(source).unwrap();
}

/// 转换结果：新文件路径 + 给用户看的一句话。
pub fn convert_image(source: &Path, target: ConvertTarget) -> Result<(PathBuf, String), String> {
    convert_sized(source,target,None)
}

pub fn convert_sized(source:&Path, mut target:ConvertTarget, resize:Option<Resize>) -> Result<(PathBuf,String),String> {
    let mut image = if render::ext_of(source) == "tx" {
        // Read the top mip. The custom decoder handles shared JPEG tables,
        // the regular reader handles other TIFF compression and EXR containers.
        serpent_thumb::tx::decode(source,u32::MAX).or_else(|tx_error|
            serpent_thumb::decode_oriented(source).map_err(|e|format!("TX 解码失败：{tx_error} · {e}")))?
    } else if render::ext_of(source) == "svg" {
        image::DynamicImage::ImageRgba8(crate::tile::decode_source(source).map_err(|e| e.to_string())?)
    } else {
        serpent_thumb::decode_oriented(source).map_err(|e|format!("解码失败：{e}"))?
    };
    let mut suffix=target.suffix().to_string();
    if ConvertTarget::NORMAL.contains(&target) {
        let mut pixels=image.into_rgba8();
        for p in pixels.pixels_mut() {
            if target!=ConvertTarget::NormalRg { p[1]=255-p[1]; }
            if target!=ConvertTarget::NormalFlip {
                let x=p[0] as f32/127.5-1.;
                let y=p[1] as f32/127.5-1.;
                let len=x.hypot(y);
                if len>1. {
                    p[0]=((x/len+1.)*127.5).round() as u8;
                    p[1]=((y/len+1.)*127.5).round() as u8;
                }
                p[2]=((1.+(1.-x*x-y*y).max(0.).sqrt())*127.5).round() as u8;
            }
        }
        image=image::DynamicImage::ImageRgba8(pixels);
    }
    if let Some(rule)=resize {
        target=match render::ext_of(source).as_str() {
            "jpg"|"jpeg"=>ConvertTarget::Jpeg, "webp"=>ConvertTarget::Webp,
            "bmp"=>ConvertTarget::Bmp,"tif"|"tiff"=>ConvertTarget::Tiff,_=>ConvertTarget::Png,
        };
        let (w,h)=(image.width(),image.height());
        let (x,y)=rule.output(w,h);
        if x==0 || y==0 || x as u64*y as u64>100_000_000 {return Err("输出尺寸超出限制".into());}
        suffix=format!("_{x}x{y}");
        if (x,y)!=(w,h) {
            if rule.mode==1 {
                let cw=((h as u64*x as u64/y as u64).max(1).min(w as u64)) as u32;
                let ch=((w as u64*y as u64/x as u64).max(1).min(h as u64)) as u32;
                image=image.crop_imm((w-cw)/2,(h-ch)/2,cw,ch);
            }
            image=image.resize_exact(x,y,image::imageops::FilterType::Lanczos3);
        }
    }
    if matches!(target,ConvertTarget::Jpeg | ConvertTarget::Bmp) {
        let mut rgba = image.into_rgba8();
        for p in rgba.pixels_mut() {
            let a=p[3] as u32;
            for c in &mut p.0[..3] { *c=((*c as u32*a+255*(255-a)+127)/255) as u8; }
        }
        image = image::DynamicImage::ImageRgb8(image::DynamicImage::ImageRgba8(rgba).into_rgb8());
    }
    let dir = source.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
    // 目标已存在就加 `_1`、`_2`…，不覆盖原文件也不覆盖别人转出来的。
    let stem=format!("{stem}{suffix}");
    let mut out = dir.join(format!("{stem}.{}", target.ext()));
    let mut index = 1;
    while out.exists() || out == source {
        out = dir.join(format!("{stem}_{index}.{}", target.ext()));
        index += 1;
    }
    let result = match target {
        ConvertTarget::Tx => {
            let tmp=tempfile::Builder::new().prefix(".cubby-tmp-").tempdir_in(dir).map_err(|e|e.to_string())?;
            let file=tmp.path().join("texture.tx");
            crate::tx_export::write(&file,image).map_err(|e|format!("TX 写入失败：{e}"))?;
            std::fs::rename(file,&out).map_err(|e|format!("TX 保存失败：{e}"))?;
            Ok(())
        },
        ConvertTarget::NormalRg | ConvertTarget::NormalRgFlip | ConvertTarget::NormalFlip |
        ConvertTarget::Png => {
            if matches!(image,image::DynamicImage::ImageRgb32F(_)|image::DynamicImage::ImageRgba32F(_)) {
                image=image::DynamicImage::ImageRgba16(image.into_rgba16());
            }
            image.save_with_format(&out, image::ImageFormat::Png)
        },
        ConvertTarget::Webp => image.to_rgba8().save_with_format(&out, image::ImageFormat::WebP),
        ConvertTarget::Jpeg => image.save_with_format(&out,image::ImageFormat::Jpeg),
        ConvertTarget::Tiff => image.save_with_format(&out,image::ImageFormat::Tiff),
        ConvertTarget::Bmp => image.save_with_format(&out,image::ImageFormat::Bmp),
    };
    match result {
        Ok(()) => Ok((out.clone(), format!("已生成 {}", out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))),
        Err(error) => {
            let _ = std::fs::remove_file(&out);
            Err(format!("转换失败：{error}"))
        }
    }
}

/// 给 `detail` 面板渲染「直方图」时用：把 64 桶按像素宽度合并成 `bars` 根柱子，
/// 高度按该通道峰值归一。返回每条通道的柱高（0..1），顺序同 `Channel::ALL`。
/// `Rgb` 返回 3 条（R / G / B），其余通道各 1 条。
pub fn histogram_bars(stats: &ImageStats, channel: Channel, bars: usize) -> Vec<Vec<f32>> {
    let bars = bars.max(8).min(64);
    let compress = |bins: &[u32; 64]| -> Vec<f32> {
        let mut out = vec![0f32; bars];
        for (i, value) in bins.iter().enumerate() {
            let slot = (i * bars / 64).min(bars - 1);
            out[slot] += *value as f32;
        }
        let peak = out.iter().copied().fold(0f32, f32::max).max(1.0);
        out.into_iter().map(|v| (v / peak).clamp(0.0, 1.0)).collect()
    };
    let get = |index: usize| stats.bins.get(index).copied().unwrap_or([0; 64]);
    match channel {
        Channel::Rgb => vec![compress(&get(0)), compress(&get(1)), compress(&get(2))],
        Channel::Luma => vec![compress(&get(4))],
        Channel::R => vec![compress(&get(5))],
        Channel::G => vec![compress(&get(6))],
        Channel::B => vec![compress(&get(7))],
    }
}


#[cfg(test)]
mod tests {
    // 注意：这里不能写 `use super::*;`——它会把本文件顶部的 `use gpui::*;` 一起带进来，
    // 而 gpui 自己导出了一个 `test` 属性宏（`#[gpui::test]`），会把 `#[test]` 抢走并
    // 递归展开，编译测试目标时直接把 rustc 的栈撑爆（0.1.312 实测：`cargo check --tests`
    // 栈溢出、`cargo check` 正常）。显式导入要用的东西就没事。
    use super::{compute, convert_image, file_key, histogram_bars, stats_of, Channel, ConvertTarget, DetailCache, DetailData, ImageStats};
    use std::path::{Path, PathBuf};

    fn flat(w: u32, h: u32, rgb: [u8; 3]) -> image::DynamicImage {
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(w, h, image::Rgb(rgb)))
    }

    #[test]
    fn normal_conversion_preserves_alpha_and_source() {
        let temp=tempfile::tempdir().unwrap();
        let src=temp.path().join("map.png");
        image::RgbaImage::from_pixel(3,2,image::Rgba([128,204,0,80])).save(&src).unwrap();
        for (mode,expected) in [(ConvertTarget::NormalRg,[128,204,229,80]),(ConvertTarget::NormalRgFlip,[128,51,229,80]),(ConvertTarget::NormalFlip,[128,51,0,80])] {
            let out=convert_image(&src,mode).unwrap().0;
            let got=image::open(&out).unwrap().to_rgba8();
            assert_eq!(got.dimensions(),(3,2));
            assert_eq!(got[ (0,0) ].0,expected);
            assert_ne!(out,convert_image(&src,mode).unwrap().0);
        }
        assert_eq!(image::open(src).unwrap().to_rgba8()[(0,0)].0,[128,204,0,80]);
    }

    #[test]
    fn stats_of_flat_color() {
        let (palette, stats) = stats_of(&flat(10, 10, [255, 0, 0]));
        assert_eq!(stats.pixels, 100);
        assert_eq!(stats.mean.round() as i32, 76); // 0.299*255
        assert!(stats.std_dev < 0.01);
        // 纯红：R 桶在 255 那一档（63），G/B 在 0 档。
        assert_eq!(stats.bins[5][63], 100);
        assert_eq!(stats.bins[6][0], 100);
        assert!(!palette.is_empty());
        assert!(palette.iter().any(|c| c[0] > 200 && c[1] < 40));
        // 亮部溢出？红不算，只有亮度 ≥253 才算，所以应为 0。
        assert_eq!(stats.clipped_highlights, 0.0);
    }

    #[test]
    fn stats_of_black_and_white() {
        let mut img = image::RgbImage::new(2, 1);
        img.put_pixel(0, 0, image::Rgb([0, 0, 0]));
        img.put_pixel(1, 0, image::Rgb([255, 255, 255]));
        let (_, stats) = stats_of(&image::DynamicImage::ImageRgb8(img));
        assert_eq!(stats.clipped_shadows, 0.5);
        assert_eq!(stats.clipped_highlights, 0.5);
        assert_eq!(stats.median, 0); // 累计过半在 0 档
    }

    #[test]
    fn convert_all_formats_and_flatten_jpeg() {
        let d=tempfile::tempdir().unwrap();
        let src=d.path().join("透明.png");
        image::RgbaImage::new(8,6).save(&src).unwrap();
        for fmt in ConvertTarget::ALL {
            let (out,_) = convert_image(&src,fmt).unwrap();
            let decoded = image::ImageReader::open(out).unwrap().with_guessed_format().unwrap().decode().unwrap().to_rgba8();
            assert_eq!(decoded.dimensions(),(8,6));
            if fmt==ConvertTarget::Jpeg {assert!(decoded.get_pixel(0,0)[0]>250);}
        }
    }
    #[test]
    fn convert_writes_new_file_without_clobbering() {
        let dir = std::env::temp_dir().join(format!("cubby-conv-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("a.png");
        flat(4, 4, [10, 20, 30]).save(&src).unwrap();
        let (out, _) = convert_image(&src, ConvertTarget::Webp).unwrap();
        assert!(out.exists());
        assert_eq!(out.extension().and_then(|e| e.to_str()), Some("webp"));
        let (out2, _) = convert_image(&src, ConvertTarget::Webp).unwrap();
        assert_ne!(out, out2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn histogram_bars_normalize_to_peak() {
        let stats = ImageStats { bins: vec![[5; 64]; 8], pixels: 320, ..ImageStats::default() };
        let bars = histogram_bars(&stats, Channel::Rgb, 32);
        assert_eq!(bars.len(), 3);
        assert_eq!(bars[0].len(), 32);
        assert!(bars[0].iter().all(|v| (*v - 1.0).abs() < 1e-6));
        let luma = histogram_bars(&stats, Channel::Luma, 64);
        assert_eq!(luma.len(), 1);
        assert_eq!(luma[0].len(), 64);
    }

    fn sample_data(key: String) -> DetailData {
        DetailData { palette: Vec::new(), stats: ImageStats::default(), key, approx: false }
    }

    #[test]
    fn needs_recomputes_after_file_changes() {
        let dir = std::env::temp_dir().join(format!("cubby-needs-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("a.bin");
        std::fs::write(&file, b"12345").unwrap();
        let mut cache = DetailCache::default();
        cache.put(file.clone(), sample_data(file_key(&file).unwrap()));
        assert!(cache.needs(&file).is_none());
        // 文件被改过（大小变了）→ 缓存作废，要重算。
        std::fs::write(&file, b"1234567890").unwrap();
        assert!(cache.needs(&file).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failure_is_remembered_until_file_changes() {
        let dir = std::env::temp_dir().join(format!("cubby-fail-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("b.bin");
        std::fs::write(&file, b"12345").unwrap();
        let mut cache = DetailCache::default();
        cache.mark_failed(&file, "解不开".to_string());
        // 记过失败就不再每帧重试，面板拿得到原因。
        assert!(cache.needs(&file).is_none());
        assert_eq!(cache.failure(&file), Some("解不开"));
        // 文件变了才重新试一次。
        std::fs::write(&file, b"1234567890").unwrap();
        assert!(cache.needs(&file).is_some());
        assert_eq!(cache.failure(&file), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_evicts_oldest_beyond_capacity() {
        let mut cache = DetailCache::default();
        for index in 0..(DetailCache::CAPACITY + 4) {
            cache.put(PathBuf::from(format!("C:/x/{index}.png")), sample_data(format!("k{index}")));
        }
        assert_eq!(cache.data.len(), DetailCache::CAPACITY);
        assert!(!cache.data.contains_key(&PathBuf::from("C:/x/0.png")));
        assert!(cache.data.contains_key(&PathBuf::from(format!("C:/x/{}.png", DetailCache::CAPACITY + 3))));
    }

    #[test]
    fn luma_handles_full_brightness() {
        // 255×587 = 149685，u16 装不下：这条以前必 panic / 回绕。
        assert_eq!(super::luma(255, 255, 255), 255);
        assert_eq!(super::luma(255, 0, 0), 76);
        assert_eq!(super::luma(0, 255, 0), 149);
        assert_eq!(super::luma(0, 0, 255), 29);
        assert_eq!(super::luma(0, 0, 0), 0);
    }

    #[test]
    fn white_image_stats_are_not_wrapped() {
        let (_, stats) = stats_of(&flat(4, 4, [255, 255, 255]));
        assert_eq!(stats.pixels, 16);
        assert_eq!(stats.mean.round() as i32, 255);
        assert_eq!(stats.median, 255);
        assert_eq!(stats.clipped_highlights, 1.0);
        assert_eq!(stats.clipped_shadows, 0.0);
    }

    #[test]
    fn compute_reports_missing_file() {
        let result = compute(Path::new("C:/cubby-not-here/no-such-image.png"), None);
        assert!(result.is_err());
    }
}
