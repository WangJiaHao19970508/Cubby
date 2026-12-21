//! Cry 工具：从 Cryptomatte EXR 提取对象遮罩，按图层开关 / 相乘 / 打组，
//! 输出分层 PSD、单张 EXR（序列）或黑白遮罩（序列）。
//!
//! Cryptomatte 的约定（V-Ray / Cycles / Arnold 一致）：
//! - manifest 属性 `cryptomatte/<id>/manifest` 是 JSON：对象名 → 8 位十六进制哈希；
//! - 第 N 个 ID 层为 `<name>NN.R/G/B/A`，R 的 f32 位模式是哈希，G 是覆盖率；
//! - 同一像素可命中多个 ID 层，覆盖率相加后截到 1。

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

use exr::prelude::{
    read, AnyChannel, AnyChannels, AttributeValue, Encoding, FlatSamples, Image, Layer,
    LayerAttributes, MetaData, ReadChannels, ReadLayers, ReadSpecificChannel, Text, Vec2,
    WritableImage,
};
use gpui::{prelude::*, *};
use image::{Rgba, RgbaImage};

use crate::{backend::Entry, psd, render, win, Root};

const MAX_RANKS: usize = 6;
const MAX_CRYPTO_PIXELS: u64 = 80_000_000;
const MAX_SOURCE_PIXELS: u64 = 100_000_000;
const MAX_MASK_BYTES: u64 = 1_500_000_000;
const PREVIEW_W: u32 = 920;
const PREVIEW_H: u32 = 620;

#[derive(Clone, Debug)]
pub struct CryLayerMeta {
    pub name: String,
    pub hash: u32,
}

#[derive(Clone, Debug)]
pub struct CryMeta {
    pub width: usize,
    pub height: usize,
    pub layers: Vec<CryLayerMeta>,
    /// 每个 rank 的 (R 通道, G 通道)。
    pub rank_channels: Vec<(String, String)>,
    pub warning: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CryLayerState {
    pub visible: bool,
}

#[derive(Clone, Debug)]
pub struct CryGroupState {
    pub name: String,
    pub visible: bool,
    pub expanded: bool,
    pub members: Vec<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CryFormat {
    Psd,
    Exr,
    Png,
    Matte,
}

impl CryFormat {
    fn ext(self) -> &'static str {
        match self {
            Self::Psd => "psd",
            Self::Exr => "exr",
            Self::Matte | Self::Png => "png",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CryScope {
    Current,
    All,
}

#[derive(Clone, Debug)]
pub struct CryDoc {
    pub pairs: Vec<(PathBuf, PathBuf)>,
    pub meta: CryMeta,
    pub layers: Vec<CryLayerState>,
    pub groups: Vec<CryGroupState>,
    pub selected: HashSet<usize>,
    pub frame: usize,
    pub multiply: bool,
    pub format: CryFormat,
    pub scope: CryScope,
    pub output: PathBuf,
    pub split_mattes: bool,
    pub decoded: Option<DecodedFrame>,
    pub warning: Option<String>,
    pub source_width: usize,
    pub source_height: usize,
}

/// 一个像素里的一个 rank：命中哪个图层 + 覆盖率。
///
/// Cryptomatte 每像素最多 6 层嵌套，所以**不按图层存全尺寸遮罩** —— 那样 3000+
/// 个对象一帧就要几百 GB（用户 2026-12-10 的素材就是 3259 个对象，旧实现直接
/// 报「一次最多处理 64 个对象」）。这里按像素存 rank，内存只和分辨率有关。
#[derive(Clone, Copy, Debug)]
pub struct CryRank {
    /// 图层下标；`u16::MAX` = 这一格空着。
    pub layer: u16,
    pub cover: f32,
}

impl CryRank {
    const EMPTY: Self = Self { layer: u16::MAX, cover: 0.0 };
    fn is_empty(&self) -> bool { self.layer == u16::MAX || self.cover <= 0.0 }
}

#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub source: RgbaImage,
    /// 每像素 `MAX_RANKS` 个 rank（cryptomatte 分辨率）。
    pub ranks: Vec<[CryRank; MAX_RANKS]>,
    /// 图层总数：`ranks` 里的 `layer` 一定小于它。
    pub layer_count: usize,
    pub mask_width: usize,
    pub mask_height: usize,
}

impl DecodedFrame {
    /// 单层遮罩（cryptomatte 分辨率）。一趟扫完，不常驻。
    pub fn layer_mask(&self, layer: usize) -> Vec<f32> {
        if layer >= self.layer_count { return vec![0.0; self.ranks.len()]; }
        let layer = layer as u16;
        let mut out = vec![0.0f32; self.ranks.len()];
        for (pixel, slots) in self.ranks.iter().enumerate() {
            let mut sum = 0.0f32;
            for slot in slots {
                if slot.layer == layer && slot.cover > 0.0 { sum += slot.cover; }
            }
            if sum > 0.0 { out[pixel] = sum.min(1.0); }
        }
        out
    }

    /// 若干层的合并覆盖率（cryptomatte 分辨率）。
    pub fn layers_coverage(&self, members: &[usize]) -> Vec<f32> {
        let mut wanted = vec![false; self.layer_count];
        for member in members {
            if let Some(slot) = wanted.get_mut(*member) { *slot = true; }
        }
        self.coverage_enabled(&wanted)
    }

    /// 按「开关表」算合并覆盖率：**一趟扫完**所有 rank，不按图层逐个铺图。
    ///
    /// 3000+ 个对象时这条是黑白/EXR 输出的唯一可行路径 —— 逐层算就是几千张
    /// 全尺寸 f32 遮罩。
    pub fn coverage_enabled(&self, enabled: &[bool]) -> Vec<f32> {
        let mut out = vec![0.0f32; self.ranks.len()];
        if !enabled.iter().any(|on| *on) { return out; }
        for (pixel, slots) in self.ranks.iter().enumerate() {
            let mut sum = 0.0f32;
            for slot in slots {
                if !slot.is_empty() && enabled.get(slot.layer as usize).copied().unwrap_or(false) {
                    sum += slot.cover;
                }
            }
            if sum > 0.0 { out[pixel] = sum.min(1.0); }
        }
        out
    }
}

#[derive(Clone, Debug)]
pub struct CryUnit {
    pub name: String,
    /// 这个输出来自哪些 Cryptomatte 图层（组会是多个）。
    pub members: Vec<usize>,
}

#[derive(Clone)]
struct CryJob {
    pairs: Vec<(PathBuf, PathBuf)>,
    meta: CryMeta,
    layers: Vec<CryLayerMeta>,
    groups: Vec<CryGroupState>,
    visible: Vec<bool>,
    multiply: bool,
    format: CryFormat,
    scope: CryScope,
    output: PathBuf,
    split_mattes: bool,
    current: usize,
}

pub struct CryState {
    pub source_frames: Vec<PathBuf>,
    pub doc: Option<CryDoc>,
    pub window: Option<WindowHandle<CryWindow>>,
    /// 侧栏两张卡片（0 = 原始图像，1 = Cryptomatte EXR）在本窗口里的真实绘制坐标
    /// `[左, 上, 右, 下]`；从素材库跨窗口拖进来时按它判定落点。
    pub hits: std::rc::Rc<std::cell::RefCell<[Option<[f32; 4]>; 2]>>,
    pub preview: Option<Arc<RenderImage>>,
    pub preview_dirty: bool,
    pub last_preview: Instant,
    pub load_rx: Option<mpsc::Receiver<(u64, Result<DecodedFrame, String>)>>,
    pub load_gen: u64,
    pub running: bool,
    pub progress: f32,
    pub progress_text: String,
    pub export_rx: Option<mpsc::Receiver<CryEvent>>,
    pub cancel: Option<Arc<AtomicBool>>,
    pub status: String,
    pub error: Option<String>,
    pub last_output: Option<PathBuf>,
}

impl Default for CryDoc {
    fn default() -> Self {
        Self {
            pairs: Vec::new(),
            meta: CryMeta { width: 0, height: 0, layers: Vec::new(), rank_channels: Vec::new(), warning: None },
            layers: Vec::new(),
            groups: Vec::new(),
            selected: HashSet::new(),
            frame: 0,
            multiply: true,
            format: CryFormat::Psd,
            scope: CryScope::Current,
            output: PathBuf::new(),
            split_mattes: true,
            decoded: None,
            warning: None,
            source_width: 0,
            source_height: 0,
        }
    }
}

impl Default for CryState {
    fn default() -> Self {
        Self {
            source_frames: Vec::new(),
            doc: None,
            window: None,
            hits: std::rc::Rc::new(std::cell::RefCell::new([None; 2])),
            preview: None,
            preview_dirty: false,
            last_preview: Instant::now() - Duration::from_secs(1),
            load_rx: None,
            load_gen: 0,
            running: false,
            progress: 0.0,
            progress_text: String::new(),
            export_rx: None,
            cancel: None,
            status: String::new(),
            error: None,
            last_output: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum CryEvent {
    Progress(f32, String),
    Done(String),
    Failed(String),
}

// ---------------------------------------------------------------- 读取 EXR 元数据

fn text_of(value: &AttributeValue) -> Option<String> {
    match value {
        AttributeValue::Text(text) => Some(String::from_utf8_lossy(text.as_slice()).into_owned()),
        _ => None,
    }
}

fn attr(map: &HashMap<Text, AttributeValue>, key: &str) -> Option<String> {
    map.iter().find(|(name, _)| name.as_slice() == key.as_bytes()).and_then(|(_, value)| text_of(value))
}

fn manifest_attribute(map: &HashMap<Text, AttributeValue>) -> Option<(String, String)> {
    for (key, value) in map {
        let key = String::from_utf8_lossy(key.as_slice());
        if key.starts_with("cryptomatte/") && key.ends_with("/manifest") {
            if let Some(text) = text_of(value) {
                return Some((key.trim_end_matches("/manifest").to_string(), text));
            }
        }
    }
    None
}

/// 读取 manifest、层名和实际存在的 rank 通道，不解码像素。
pub fn inspect_cryptomatte(path: &Path) -> Result<CryMeta, String> {
    let meta = MetaData::read_from_file(path, false)
        .map_err(|error| format!("{}：读取 EXR 失败：{error}", path.display()))?;
    let header = meta.headers.first().ok_or_else(|| "EXR 里没有图像头".to_string())?;
    let (width, height) = (header.layer_size.width(), header.layer_size.height());
    if width == 0 || height == 0 {
        return Err("Cryptomatte 尺寸为 0".into());
    }
    if width as u64 * height as u64 > MAX_CRYPTO_PIXELS {
        return Err(format!("Cryptomatte 太大（{width}×{height}）"));
    }

    let (namespace, manifest) = manifest_attribute(&header.own_attributes.other)
        .or_else(|| manifest_attribute(&header.shared_attributes.other))
        .ok_or_else(|| "这个 EXR 没有 Cryptomatte manifest".to_string())?;
    let crypt_name = attr(&header.own_attributes.other, &format!("{namespace}/name"))
        .or_else(|| attr(&header.shared_attributes.other, &format!("{namespace}/name")))
        .ok_or_else(|| "Cryptomatte 缺少 name 属性".to_string())?;

    let entries: BTreeMap<String, String> = serde_json::from_str(&manifest)
        .map_err(|error| format!("Cryptomatte manifest 解析失败：{error}"))?;
    let mut layers = Vec::with_capacity(entries.len());
    for (name, hash) in entries {
        let hash = hash.trim().trim_start_matches("0x");
        let hash = u32::from_str_radix(hash, 16)
            .map_err(|_| format!("Cryptomatte 哈希无效：{name}={hash}"))?;
        layers.push(CryLayerMeta { name, hash });
    }
    if layers.is_empty() {
        return Err("Cryptomatte manifest 是空的".into());
    }
    // 图层下标按 u16 存（3259 个对象这种量级完全够；再多也不会有人真去导 6 万层）。
    if layers.len() > u16::MAX as usize {
        return Err(format!("Cryptomatte 图层过多（{}），最多 {} 个对象", layers.len(), u16::MAX));
    }
    // 内存按「每像素 6 个 rank」估，而不是按图层数 × 全尺寸；3000+ 对象也能开。
    let rank_bytes = width as u64 * height as u64 * MAX_RANKS as u64 * std::mem::size_of::<CryRank>() as u64;
    if rank_bytes > MAX_MASK_BYTES {
        return Err(format!(
            "Cryptomatte 太大（{width}×{height}，解析需要 {:.1} GB）",
            rank_bytes as f64 / 1_073_741_824.0
        ));
    }

    let names: HashSet<String> = header
        .channels
        .list
        .iter()
        .map(|channel| String::from_utf8_lossy(channel.name.as_slice()).into_owned())
        .collect();
    let mut rank_channels = Vec::new();
    for rank in 0..MAX_RANKS {
        let r = format!("{crypt_name}{rank:02}.R");
        let g = format!("{crypt_name}{rank:02}.G");
        if names.contains(&r) && names.contains(&g) {
            rank_channels.push((r, g));
        }
    }
    if rank_channels.is_empty() {
        let r = format!("{crypt_name}.R");
        let g = format!("{crypt_name}.G");
        if names.contains(&r) && names.contains(&g) {
            rank_channels.push((r, g));
        }
    }
    if rank_channels.is_empty() {
        return Err(format!("找不到 {crypt_name} 的 Cryptomatte ID 通道"));
    }

    let warning = None;
    Ok(CryMeta { width, height, layers, rank_channels, warning })
}

// ---------------------------------------------------------------- 读取像素

/// 每个缺失 rank 必须使用唯一的通道名：exr 的 `specific_channels` 会拒绝重复名
/// （`optional` 用的是「找不到就用默认值」，但描述符本身不能重名）。
const MISSING_CHANNELS: [[&str; 2]; MAX_RANKS] = [
    ["__cubby_missing_r0", "__cubby_missing_g0"],
    ["__cubby_missing_r1", "__cubby_missing_g1"],
    ["__cubby_missing_r2", "__cubby_missing_g2"],
    ["__cubby_missing_r3", "__cubby_missing_g3"],
    ["__cubby_missing_r4", "__cubby_missing_g4"],
    ["__cubby_missing_r5", "__cubby_missing_g5"],
];

/// 第 `rank` 组的 R / G 通道名；缺失的 rank 给一个唯一占位名，读出来全是 0。
fn rank_channel(meta: &CryMeta, rank: usize, channel: usize) -> &str {
    meta.rank_channels
        .get(rank)
        .map(|pair| if channel == 0 { pair.0.as_str() } else { pair.1.as_str() })
        .unwrap_or(MISSING_CHANNELS[rank.min(MAX_RANKS - 1)][channel])
}

/// 解码一帧原图 + Cryptomatte 遮罩。遮罩保持 f32 覆盖率，导出时再缩放到原图尺寸。
pub fn decode_frame(source: &Path, crypto: &Path, meta: &CryMeta) -> Result<DecodedFrame, String> {
    let source = render::decode_raster(source)
        .map_err(|error| format!("{}：{error}", source.display()))?
        .to_rgba8();
    if source.width() as u64 * source.height() as u64 > MAX_SOURCE_PIXELS {
        return Err(format!("原图太大（{}×{}）", source.width(), source.height()));
    }
    if meta.rank_channels.is_empty() {
        let mask = render::decode_raster(crypto).map_err(|e|format!("{}：{e}",crypto.display()))?;
        let (w,h) = (mask.width(),mask.height());
        if (w as usize,h as usize) != (meta.width,meta.height) { return Err(format!("{} 遮罩尺寸发生变化",crypto.display())); }
        let rgba = mask.to_rgba32f();
        let use_alpha = rgba.pixels().any(|p| p[3] < 1.);
        let ranks = rgba.pixels().map(|p| {
            let cover = if use_alpha {p[3]} else {0.2126*p[0]+0.7152*p[1]+0.0722*p[2]};
            let mut row = [CryRank::EMPTY;MAX_RANKS];
            row[0] = CryRank {layer:0, cover:cover.clamp(0.,1.)};
            row
        }).collect();
        return Ok(DecodedFrame {source,ranks,layer_count:1,mask_width:w as usize,mask_height:h as usize});
    }

    let n = meta.layers.len();
    let lookup: Arc<HashMap<u32, usize>> = Arc::new(
        meta.layers.iter().enumerate().map(|(index, layer)| (layer.hash, index)).collect(),
    );
    let second_lookup = lookup;

    let image = read()
        .no_deep_data()
        .largest_resolution_level()
        .specific_channels()
        .optional(rank_channel(meta, 0, 0), 0.0f32).optional(rank_channel(meta, 0, 1), 0.0f32)
        .optional(rank_channel(meta, 1, 0), 0.0f32).optional(rank_channel(meta, 1, 1), 0.0f32)
        .optional(rank_channel(meta, 2, 0), 0.0f32).optional(rank_channel(meta, 2, 1), 0.0f32)
        .optional(rank_channel(meta, 3, 0), 0.0f32).optional(rank_channel(meta, 3, 1), 0.0f32)
        .optional(rank_channel(meta, 4, 0), 0.0f32).optional(rank_channel(meta, 4, 1), 0.0f32)
        .optional(rank_channel(meta, 5, 0), 0.0f32).optional(rank_channel(meta, 5, 1), 0.0f32)
        .collect_pixels(
            move |resolution: Vec2<usize>, _descriptions| MaskAccum {
                width: resolution.width(),
                height: resolution.height(),
                ranks: vec![[CryRank::EMPTY; MAX_RANKS]; resolution.width() * resolution.height()],
            },
            move |accum: &mut MaskAccum, position: Vec2<usize>, samples: (f32, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32)| {
                let pixel = position.y() * accum.width + position.x();
                let ranks = [
                    (samples.0, samples.1), (samples.2, samples.3), (samples.4, samples.5),
                    (samples.6, samples.7), (samples.8, samples.9), (samples.10, samples.11),
                ];
                let slots = &mut accum.ranks[pixel];
                for (rank, (hash, coverage)) in ranks.into_iter().enumerate() {
                    let coverage = if coverage.is_finite() { coverage.clamp(0.0, 1.0) } else { 0.0 };
                    if coverage <= 0.0001 { continue; }
                    let Some(&layer) = second_lookup.get(&hash.to_bits()) else { continue };
                    let layer = layer as u16;
                    // 同一图层在同一像素里出现两次（少见）：并到已有那一格。
                    if let Some(slot) = slots.iter_mut().find(|slot| slot.layer == layer) {
                        slot.cover = (slot.cover + coverage).min(1.0);
                    } else {
                        slots[rank] = CryRank { layer, cover: coverage };
                    }
                }
            },
        )
        .all_layers()
        .all_attributes()
        .from_file(crypto)
        .map_err(|error| format!("{}：Cryptomatte 解码失败：{error}", crypto.display()))?;
    let accum = image
        .layer_data
        .into_iter()
        .next()
        .map(|layer| layer.channel_data.pixels)
        .ok_or_else(|| "Cryptomatte 没有像素层".to_string())?;
    Ok(DecodedFrame {
        source,
        ranks: accum.ranks,
        layer_count: n,
        mask_width: accum.width,
        mask_height: accum.height,
    })
}

struct MaskAccum {
    width: usize,
    height: usize,
    ranks: Vec<[CryRank; MAX_RANKS]>,
}

// ---------------------------------------------------------------- 卡片 / 查看器的彩色预览

/// 这个 EXR 带不带 Cryptomatte manifest。资源卡片、查看器据此换掉色调映射预览。
pub fn has_manifest(path: &Path) -> bool {
    inspect_cryptomatte(path).is_ok()
}

/// Cryptomatte 的官方表示法：每个对象一种颜色，未覆盖区域透明。
/// 没有 manifest 的 EXR 返回 `None`，调用方退回普通 HDR 色调映射。
pub fn manifest_preview(path: &Path, edge: u32) -> Option<image::DynamicImage> {
    let meta = inspect_cryptomatte(path).ok()?;
    // 卡片是 320、查看器是 2048 上下：预览本身就是给「看清楚哪块是哪个对象」用的，
    // 再大只会拖慢解码，封顶 2048。
    let image = read_color_preview(path, &meta, edge.clamp(32, 2048))?;
    Some(image::DynamicImage::ImageRgba8(image))
}

/// 每个对象一种颜色。索引按 manifest 的字典序，同一份素材每次打开颜色都一致；
/// 黄金角步进让相邻层色相差 137.5°，几十层也不会撞色。
fn layer_color(index: usize) -> [f32; 3] {
    hsv_to_rgb((0.09 + index as f32 * 0.618_033_9).fract(), 0.62, 0.95)
}

fn hsv_to_rgb(hue: f32, saturation: f32, value: f32) -> [f32; 3] {
    let h = hue.fract() * 6.0;
    let sector = h.floor();
    let f = h - sector;
    let p = value * (1.0 - saturation);
    let q = value * (1.0 - saturation * f);
    let t = value * (1.0 - saturation * (1.0 - f));
    match sector as i32 % 6 {
        0 => [value, t, p],
        1 => [q, value, p],
        2 => [p, value, t],
        3 => [p, q, value],
        4 => [t, p, value],
        _ => [value, p, q],
    }
}

/// 彩色降采样累加器：每个输出格只留「覆盖率最高的那个对象」的颜色，
/// 格子内取平均，边缘平滑，不会把两个对象的边界混出第三种颜色。
struct ColorAcc {
    width: usize,
    height: usize,
    sx: f64,
    sy: f64,
    sum: Vec<[f32; 3]>,
    cover: Vec<f32>,
    count: Vec<u32>,
}

impl ColorAcc {
    fn new(source_width: usize, source_height: usize, edge: u32) -> Self {
        let longest = source_width.max(source_height).max(1) as f64;
        let scale = (f64::from(edge) / longest).min(1.0);
        let width = ((source_width as f64 * scale).round() as usize).max(1);
        let height = ((source_height as f64 * scale).round() as usize).max(1);
        Self {
            width,
            height,
            sx: width as f64 / source_width.max(1) as f64,
            sy: height as f64 / source_height.max(1) as f64,
            sum: vec![[0.0; 3]; width * height],
            cover: vec![0.0; width * height],
            count: vec![0; width * height],
        }
    }

    #[inline]
    fn add(&mut self, x: usize, y: usize, color: [f32; 3], coverage: f32) {
        let ox = (((x as f64 + 0.5) * self.sx) as usize).min(self.width - 1);
        let oy = (((y as f64 + 0.5) * self.sy) as usize).min(self.height - 1);
        let slot = oy * self.width + ox;
        let coverage = coverage.clamp(0.0, 1.0);
        let target = &mut self.sum[slot];
        target[0] += color[0] * coverage;
        target[1] += color[1] * coverage;
        target[2] += color[2] * coverage;
        self.cover[slot] += coverage;
        self.count[slot] += 1;
    }

    fn finish(&self) -> RgbaImage {
        let mut out = RgbaImage::new(self.width as u32, self.height as u32);
        for (index, pixel) in out.pixels_mut().enumerate() {
            let cover = self.cover[index];
            if cover <= 0.0 {
                // 没有对象的像素透明：卡片底色 / 查看器背景直接透出来，
                // 比铺一层纯黑更贴合现有缩略图的外观。
                *pixel = Rgba([0, 0, 0, 0]);
                continue;
            }
            let count = self.count[index].max(1) as f32;
            let alpha = (cover / count).clamp(0.0, 1.0);
            let rgb = [
                (self.sum[index][0] / cover).clamp(0.0, 1.0),
                (self.sum[index][1] / cover).clamp(0.0, 1.0),
                (self.sum[index][2] / cover).clamp(0.0, 1.0),
            ];
            *pixel = Rgba([
                (rgb[0] * 255.0 + 0.5) as u8,
                (rgb[1] * 255.0 + 0.5) as u8,
                (rgb[2] * 255.0 + 0.5) as u8,
                (alpha * 255.0 + 0.5) as u8,
            ]);
        }
        out
    }
}

/// 只读 Cryptomatte 的 ID / 覆盖率通道，边解边缩到目标尺寸 —— 不分配原尺寸遮罩。
///
/// 全分辨率遮罩要 `宽 × 高 × 层数 × 4B`（2560×1440 五层就 74 MB），资源卡片一次
/// 要出好几张，这条路上完全不值得。
fn read_color_preview(crypto: &Path, meta: &CryMeta, edge: u32) -> Option<RgbaImage> {
    let n = meta.layers.len();
    let lookup: Arc<HashMap<u32, usize>> = Arc::new(
        meta.layers.iter().enumerate().map(|(index, layer)| (layer.hash, index)).collect(),
    );
    let palette: Vec<[f32; 3]> = (0..n).map(layer_color).collect();
    let second_lookup = lookup;

    let image = read()
        .no_deep_data()
        .largest_resolution_level()
        .specific_channels()
        .optional(rank_channel(meta, 0, 0), 0.0f32).optional(rank_channel(meta, 0, 1), 0.0f32)
        .optional(rank_channel(meta, 1, 0), 0.0f32).optional(rank_channel(meta, 1, 1), 0.0f32)
        .optional(rank_channel(meta, 2, 0), 0.0f32).optional(rank_channel(meta, 2, 1), 0.0f32)
        .optional(rank_channel(meta, 3, 0), 0.0f32).optional(rank_channel(meta, 3, 1), 0.0f32)
        .optional(rank_channel(meta, 4, 0), 0.0f32).optional(rank_channel(meta, 4, 1), 0.0f32)
        .optional(rank_channel(meta, 5, 0), 0.0f32).optional(rank_channel(meta, 5, 1), 0.0f32)
        .collect_pixels(
            move |resolution: Vec2<usize>, _descriptions| {
                ColorAcc::new(resolution.width(), resolution.height(), edge)
            },
            move |accum: &mut ColorAcc, position: Vec2<usize>, samples: (f32, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32, f32)| {
                let ranks = [
                    (samples.0, samples.1), (samples.2, samples.3), (samples.4, samples.5),
                    (samples.6, samples.7), (samples.8, samples.9), (samples.10, samples.11),
                ];
                let mut best = (0.0f32, 0usize);
                for (hash, coverage) in ranks {
                    if !coverage.is_finite() { continue; }
                    let coverage = coverage.clamp(0.0, 1.0);
                    if coverage <= best.0 { continue; }
                    if let Some(&layer) = second_lookup.get(&hash.to_bits()) {
                        best = (coverage, layer);
                    }
                }
                let color = palette.get(best.1).copied().unwrap_or([0.0; 3]);
                accum.add(position.x(), position.y(), color, best.0);
            },
        )
        .all_layers()
        .all_attributes()
        .from_file(crypto)
        .ok()?;
    let accumulator = image
        .layer_data
        .into_iter()
        .next()
        .map(|layer| layer.channel_data.pixels)?;
    Some(accumulator.finish())
}

// ---------------------------------------------------------------- 文件序列配对

fn split_stem(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot + 1..]),
        _ => (name, ""),
    }
}

fn numbered(path: &Path) -> Option<(String, String, String, i64)> {
    let name = path.file_name()?.to_string_lossy();
    let (stem, ext) = split_stem(&name);
    let bytes = stem.as_bytes();
    let end = stem.strip_suffix(".cryptomatte").unwrap_or(stem).len();
    let mut start = end;
    while start > 0 && bytes[start - 1].is_ascii_digit() { start -= 1; }
    if start == end { return None; }
    let number = stem[start..end].parse::<i64>().ok()?;
    Some((stem[..start].to_string(), stem[end..].to_string(), ext.to_ascii_lowercase(), number))
}

fn contiguous_crypto_sequence(selected: &Path) -> Vec<PathBuf> {
    let Some((prefix, suffix, ext, chosen)) = numbered(selected) else {
        return vec![selected.to_path_buf()];
    };
    let Some(parent) = selected.parent() else { return vec![selected.to_path_buf()] };
    let Ok(read) = std::fs::read_dir(parent) else { return vec![selected.to_path_buf()] };
    let mut siblings: Vec<(i64, PathBuf)> = read
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let (p, s, e, n) = numbered(&path)?;
            (p == prefix && s == suffix && e == ext).then_some((n, path))
        })
        .collect();
    siblings.sort_by_key(|(number, _)| *number);
    if siblings.is_empty() { return vec![selected.to_path_buf()]; }
    let Some(pos) = siblings.iter().position(|(number, _)| *number == chosen) else {
        return vec![selected.to_path_buf()];
    };
    let mut start = pos;
    let mut end = pos + 1;
    while start > 0 && siblings[start - 1].0 + 1 == siblings[start].0 { start -= 1; }
    while end < siblings.len() && siblings[end].0 == siblings[end - 1].0 + 1 { end += 1; }
    siblings[start..end].iter().map(|(_, path)| path.clone()).collect()
}

/// 原图序列和 Cryptomatte 序列按帧号配对；找不到帧号时按排序后的顺序配对。
pub fn pair_frames(source_frames: &[PathBuf], selected_crypto: &Path) -> Result<(Vec<(PathBuf, PathBuf)>, Option<String>), String> {
    let masks = if source_frames.len() > 1 {contiguous_crypto_sequence(selected_crypto)} else {vec![selected_crypto.to_owned()]};
    pair_inputs(source_frames,&masks)
}

fn pair_inputs(source_frames:&[PathBuf], crypto:&[PathBuf]) -> Result<(Vec<(PathBuf, PathBuf)>, Option<String>),String> {
    if source_frames.is_empty() || crypto.is_empty() {return Err("请选择原图和遮罩".into())}
    for paths in [source_frames,crypto] {
        let mut numbers = HashSet::new();
        for p in paths {
            if let Some((_,_,_,n))=numbered(p) {
                if !numbers.insert(n) {return Err(format!("序列帧号重复：{n}"))}
            }
        }
    }
    if source_frames.len() == 1 {
        let warning = (crypto.len()>1).then(||"整段遮罩序列复用同一张原图".to_string());
        return Ok((crypto.iter().map(|p|(source_frames[0].clone(),p.clone())).collect(),warning));
    }
    let mut by_number: HashMap<i64, PathBuf> = HashMap::new();
    for path in crypto {
        if let Some((_, _, _, number)) = numbered(path) { by_number.insert(number, path.clone()); }
    }
    let mut exact = Vec::with_capacity(source_frames.len());
    let mut all_exact = true;
    for source in source_frames {
        match numbered(source).and_then(|(_, _, _, number)| by_number.get(&number).cloned()) {
            Some(path) => exact.push((source.clone(), path)),
            None => { all_exact = false; break; }
        }
    }
    if all_exact { return Ok((exact, None)); }
    if crypto.len() == 1 {
        return Ok((
            source_frames.iter().map(|source| (source.clone(), crypto[0].clone())).collect(),
            Some("Cryptomatte 只有一帧，序列每一帧都会复用这张遮罩".into()),
        ));
    }
    if crypto.len() != source_frames.len() || (!by_number.is_empty() && source_frames.iter().any(|p| numbered(p).is_some())) {
        return Err(format!("原图与遮罩帧号未对齐（{} / {} 帧），请检查缺帧或选择单张遮罩",source_frames.len(),crypto.len()));
    }
    Ok((source_frames.iter().cloned().zip(crypto.iter().cloned()).collect(),Some("无帧号，按文件顺序配对".into())))
}

fn clean_stem(path: &Path) -> String {
    let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    let trimmed = stem.trim_end_matches(|c: char| c.is_ascii_digit() || matches!(c, '.' | '_' | '-'));
    let trimmed = trimmed.trim_end_matches(|c: char| matches!(c, '.' | '_' | '-'));
    if trimmed.is_empty() { "cry".into() } else { trimmed.to_string() }
}

fn default_output(source: &Path) -> PathBuf {
    let dir = source.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!("{}_cry.psd", clean_stem(source)))
}

fn extension_of(path: &Path) -> String {
    path.extension().map(|ext| ext.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

fn mask_meta(path:&Path) -> Result<CryMeta,String> {
    if extension_of(path)=="exr" {return inspect_cryptomatte(path)}
    if !matches!(extension_of(path).as_str(),"png"|"jpg"|"jpeg"|"tif"|"tiff"|"bmp"|"webp") {
        return Err("请选择 Cryptomatte EXR 或灰度 / Alpha 遮罩图片".into())
    }
    let (w,h)=image::image_dimensions(path).map_err(|e|e.to_string())?;
    if w as u64*h as u64*std::mem::size_of::<[CryRank;MAX_RANKS]>() as u64 > MAX_MASK_BYTES {
        return Err("遮罩尺寸过大".into())
    }
    Ok(CryMeta {width:w as usize,height:h as usize,layers:vec![CryLayerMeta{name:"遮罩".into(),hash:0}],
        rank_channels:vec![],warning:None})
}

fn with_format(path: &Path, format: CryFormat) -> PathBuf {
    path.with_extension(format.ext())
}

fn auto_crypto(source: &Path) -> Option<PathBuf> {
    let parent = source.parent()?;
    let mut found: Vec<PathBuf> = std::fs::read_dir(parent)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| extension_of(path) == "exr")
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
            name.contains("cryptomatte") || name.contains("crypto")
        })
        .collect();
    found.sort();
    (found.len() == 1).then(|| found.remove(0))
}

// ---------------------------------------------------------------- 状态 / 分组

impl CryDoc {
    pub fn new(source_frames: Vec<PathBuf>, crypto: PathBuf) -> Result<Self, String> {
        let (pairs, warning) = pair_frames(&source_frames,&crypto)?;
        Self::from_pairs(pairs, warning)
    }
    fn from_pairs(pairs:Vec<(PathBuf,PathBuf)>,pair_warning:Option<String>) -> Result<Self,String> {
        let meta = mask_meta(&pairs[0].1)?;
        let output = default_output(&pairs[0].0);
        let first_source = &pairs[0].0;
        let (source_width, source_height) = image::image_dimensions(first_source)
            .map_err(|error| format!("{}：{error}", first_source.display()))?;
        let mut warning = meta.warning.clone();
        if source_width as usize != meta.width || source_height as usize != meta.height {
            let aspect = source_width as usize * meta.height != source_height as usize * meta.width;
            let msg = if aspect {"宽高比不同，遮罩将拉伸到原图尺寸，请检查边缘"} else {"遮罩将缩放到原图尺寸"};
            warning = Some([warning.unwrap_or_default(),msg.to_owned()].into_iter().filter(|v|!v.is_empty()).collect::<Vec<_>>().join(" · "));
        }
        if let Some(pair_warning) = pair_warning {
            warning = Some(match warning {
                Some(existing) => format!("{existing}；{pair_warning}"),
                None => pair_warning,
            });
        }
        let layers = meta.layers.iter().map(|_| CryLayerState { visible: true }).collect();
        Ok(Self {
            scope: if pairs.len()>1 {CryScope::All} else {CryScope::Current},
            pairs,
            output,
            source_width: source_width as usize,
            source_height: source_height as usize,
            meta,
            layers,
            warning,
            ..Self::default()
        })
    }

    pub fn current_source(&self) -> Option<&Path> { self.pairs.get(self.frame).map(|(source, _)| source.as_path()) }
    pub fn current_crypto(&self) -> Option<&Path> { self.pairs.get(self.frame).map(|(_, crypto)| crypto.as_path()) }

    pub fn set_format(&mut self, format: CryFormat) {
        self.format = format;
        self.output = with_format(&self.output, format);
    }

    pub fn group_of(&self, layer: usize) -> Option<usize> {
        self.groups.iter().position(|group| group.members.contains(&layer))
    }

    pub fn units(&self) -> Vec<CryUnit> {
        let mut units = Vec::new();
        for group in &self.groups {
            if !group.visible { continue; }
            let members: Vec<usize> = group.members.iter().copied().filter(|layer| self.layers.get(*layer).is_some_and(|state| state.visible)).collect();
            if !members.is_empty() {
                units.push(CryUnit { name: if group.name.is_empty() { "Cry 组".into() } else { group.name.clone() }, members });
            }
        }
        for (index, state) in self.layers.iter().enumerate() {
            if !state.visible || self.group_of(index).is_some() { continue; }
            units.push(CryUnit { name: self.meta.layers[index].name.clone(), members: vec![index] });
        }
        units
    }

    pub fn make_group(&mut self) -> bool {
        let mut members: Vec<usize> = self.selected.iter().copied()
            .filter(|layer| *layer < self.layers.len() && self.group_of(*layer).is_none())
            .collect();
        members.sort_unstable();
        if members.is_empty() { return false; }
        let name = if members.len() == 1 {
            self.meta.layers[members[0]].name.clone()
        } else {
            format!("组 {} · {} 个对象", self.groups.len() + 1, members.len())
        };
        self.groups.push(CryGroupState { name, visible: true, expanded: true, members });
        self.selected.clear();
        true
    }

    pub fn ungroup(&mut self, group: usize) {
        if group < self.groups.len() { self.groups.remove(group); }
    }

    pub fn all_visible(&mut self, visible: bool) {
        for layer in &mut self.layers { layer.visible = visible; }
        for group in &mut self.groups { group.visible = visible; }
    }

    fn toggle_layer(&mut self, index: usize) {
        if let Some(layer) = self.layers.get_mut(index) { layer.visible = !layer.visible; }
    }
    fn toggle_group(&mut self, index: usize) {
        if let Some(group) = self.groups.get_mut(index) { group.visible = !group.visible; }
    }
    fn toggle_selected(&mut self, index: usize) {
        if self.selected.contains(&index) { self.selected.remove(&index); } else if self.group_of(index).is_none() { self.selected.insert(index); }
    }
    fn set_frame(&mut self, frame: usize) -> bool {
        let frame = frame.min(self.pairs.len().saturating_sub(1));
        if frame == self.frame { return false; }
        self.frame = frame;
        self.decoded = None;
        true
    }
}

// ---------------------------------------------------------------- 预览合成

fn resample_mask(mask: &[f32], source_width: usize, source_height: usize, target_width: usize, target_height: usize) -> Vec<f32> {
    if source_width == 0 || source_height == 0 { return vec![0.0; target_width * target_height]; }
    if source_width == target_width && source_height == target_height { return mask.to_vec(); }
    let mut out = vec![0.0f32; target_width * target_height];
    let sx = source_width as f32 / target_width as f32;
    let sy = source_height as f32 / target_height as f32;
    for y in 0..target_height {
        let fy = ((y as f32 + 0.5) * sy - 0.5).max(0.0);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(source_height - 1);
        let wy = fy - y0 as f32;
        for x in 0..target_width {
            let fx = ((x as f32 + 0.5) * sx - 0.5).max(0.0);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(source_width - 1);
            let wx = fx - x0 as f32;
            let a = mask[y0 * source_width + x0] * (1.0 - wx) + mask[y0 * source_width + x1] * wx;
            let b = mask[y1 * source_width + x0] * (1.0 - wx) + mask[y1 * source_width + x1] * wx;
            out[y * target_width + x] = a * (1.0 - wy) + b * wy;
        }
    }
    out
}

fn checkerboard(width: u32, height: u32) -> RgbaImage {
    let mut image = RgbaImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let value = if ((x / 12) + (y / 12)) % 2 == 0 { 46 } else { 54 };
            image.put_pixel(x, y, Rgba([value, value, value, 255]));
        }
    }
    image
}

fn build_preview(doc: &CryDoc, decoded: &DecodedFrame) -> RgbaImage {
    let scale = (PREVIEW_W as f32 / decoded.source.width() as f32)
        .min(PREVIEW_H as f32 / decoded.source.height() as f32)
        .min(1.0);
    let width = ((decoded.source.width() as f32 * scale).round() as u32).max(1);
    let height = ((decoded.source.height() as f32 * scale).round() as u32).max(1);
    let source = image::imageops::resize(&decoded.source, width, height, image::imageops::FilterType::Triangle);
    let mut output = checkerboard(width, height);
    // 打开了哪些图层（打组的成员也算，按组开关走）。这里**按像素**累加覆盖率，
    // 不再逐图层扫全图：3000+ 个对象时后者是 3000 张全尺寸遮罩，根本跑不完。
    let units = doc.units();
    let mut enabled = vec![false; decoded.layer_count];
    for unit in &units {
        for member in &unit.members {
            if let Some(slot) = enabled.get_mut(*member) { *slot = true; }
        }
    }
    if !enabled.iter().any(|on| *on) { return output; }
    let (mask_w, mask_h) = (decoded.mask_width.max(1), decoded.mask_height.max(1));
    for y in 0..height {
        let my = ((y as f32 + 0.5) / height as f32 * mask_h as f32).floor().min((mask_h - 1) as f32) as usize;
        for x in 0..width {
            let mx = ((x as f32 + 0.5) / width as f32 * mask_w as f32).floor().min((mask_w - 1) as f32) as usize;
            let Some(slots) = decoded.ranks.get(my * mask_w + mx) else { continue };
            let mut alpha = 0.0f32;
            for slot in slots {
                if slot.is_empty() { continue; }
                if enabled.get(slot.layer as usize).copied().unwrap_or(false) { alpha += slot.cover; }
            }
            let alpha = alpha.min(1.0);
            if alpha <= 0.001 { continue; }
            let fg = if doc.multiply { source.get_pixel(x, y).0 } else { [255, 255, 255, 255] };
            let dst = output.get_pixel_mut(x, y);
            for c in 0..3 { dst[c] = (fg[c] as f32 * alpha + dst[c] as f32 * (1.0 - alpha)).round() as u8; }
        }
    }
    output
}

// ---------------------------------------------------------------- 导出计划

#[derive(Clone)]
struct Target {
    path: PathBuf,
    unit: Option<usize>,
}

#[derive(Clone)]
struct PlannedFrame {
    frame: usize,
    targets: Vec<Target>,
}

fn sanitize_name(name: &str) -> String {
    let mut out: String = name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    out = out.trim_matches('_').to_string();
    if out.is_empty() { "cry".into() } else { out }
}

fn frame_number(path: &Path, fallback: usize) -> String {
    numbered(path).map(|(_, _, _, number)| format!("{number:04}")).unwrap_or_else(|| format!("{:04}", fallback + 1))

}

fn ensure_unique_file(path: PathBuf) -> PathBuf {
    if !path.exists() { return path; }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = path.extension().map(|ext| ext.to_string_lossy().to_string()).unwrap_or_default();
    for index in 2..10000 {
        let candidate = parent.join(if ext.is_empty() { format!("{stem}_{index}") } else { format!("{stem}_{index}.{ext}") });
        if !candidate.exists() { return candidate; }
    }
    path
}

fn pair_number(job:&CryJob,index:usize) -> String {
    let pair=&job.pairs[index];
    let static_source=job.pairs.len()>1 && job.pairs[0].0==job.pairs[1].0;
    frame_number(if static_source {&pair.1} else {&pair.0},index)
}

fn plan_targets(job: &CryJob) -> Result<Vec<PlannedFrame>, String> {
    if job.pairs.is_empty() { return Err("没有可导出的帧".into()); }
    let units = job_units(job);
    if units.is_empty() { return Err("没有打开的 Cryptomatte 图层".into()); }
    let frames: Vec<usize> = if job.scope == CryScope::All {
        (0..job.pairs.len()).collect()
    } else {
        vec![job.current.min(job.pairs.len().saturating_sub(1))]
    };
    let multi = frames.len() > 1;

    if job.format == CryFormat::Matte {
        let split = job.split_mattes && units.len() > 1;
        if !multi && !split {
            return Ok(vec![PlannedFrame {
                frame: frames[0],
                targets: vec![Target {
                    path: ensure_unique_file(with_format(&job.output, CryFormat::Matte)),
                    unit: None,
                }],
            }]);
        }
        let stem = job.output.file_stem().unwrap_or_default().to_string_lossy().to_string();
        let dir = job.output.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
        let mut folder = dir.join(format!("{stem}_matte"));
        for index in 2..10000 {
            if !folder.exists() { break; }
            folder = dir.join(format!("{stem}_matte_{index}"));
        }
        let mut plan = Vec::new();
        for frame_index in frames {
            
            let number = pair_number(job, frame_index);
            let mut targets = Vec::new();
            if split {
                for (unit_index, unit) in units.iter().enumerate() {
                    let name = if multi {
                        format!("{}_{}", sanitize_name(&unit.name), number)
                    } else {
                        sanitize_name(&unit.name)
                    };
                    targets.push(Target { path: folder.join(format!("{name}.png")), unit: Some(unit_index) });
                }
            } else {
                let name = if multi { format!("{stem}_{number}.png") } else { format!("{stem}.png") };
                targets.push(Target { path: folder.join(name), unit: None });
            }
            plan.push(PlannedFrame { frame: frame_index, targets });
        }
        return Ok(plan);
    }

    let ext = job.format.ext();
    let stem = job.output.file_stem().unwrap_or_default().to_string_lossy().to_string();
    let dir = job.output.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    let mut desired: Vec<(usize, PathBuf)> = Vec::new();
    for frame_index in frames {
        
        let path = if multi {
            let number = pair_number(job, frame_index);
            dir.join(format!("{stem}_{number}.{ext}"))
        } else {
            dir.join(format!("{stem}.{ext}"))
        };
        desired.push((frame_index, path));
    }
    if desired.iter().any(|(_, path)| path.exists()) {
        for suffix in 2..10000 {
            let candidate: Vec<(usize, PathBuf)> = desired.iter().map(|(frame, path)| {
                let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                (*frame, dir.join(format!("{stem}_{suffix}.{ext}")))
            }).collect();
            if candidate.iter().all(|(_, path)| !path.exists()) {
                return Ok(candidate.into_iter().map(|(frame, path)| PlannedFrame {
                    frame,
                    targets: vec![Target { path, unit: None }],
                }).collect());
            }
        }
        return Err("输出文件名冲突，找不到可用名字".into());
    }
    Ok(desired.into_iter().map(|(frame, path)| PlannedFrame {
        frame,
        targets: vec![Target { path, unit: None }],
    }).collect())
}

fn job_units(job: &CryJob) -> Vec<CryUnit> {
    let mut units = Vec::new();
    for group in &job.groups {
        if !group.visible { continue; }
        let members: Vec<usize> = group.members.iter().copied().filter(|index| job.visible.get(*index).copied().unwrap_or(false)).collect();
        if !members.is_empty() {
            units.push(CryUnit { name: if group.name.is_empty() { "Cry 组".into() } else { group.name.clone() }, members });
        }
    }
    for (index, visible) in job.visible.iter().enumerate() {
        if !visible || job.groups.iter().any(|group| group.members.contains(&index)) { continue; }
        units.push(CryUnit { name: job.layers.get(index).map(|layer| layer.name.clone()).unwrap_or_else(|| format!("图层 {index}")), members: vec![index] });
    }
    units
}

/// 导出时按需生成遮罩，并且缓存成**原图尺寸**（PSD / EXR / 黑白图都按原图写）。
///
/// 以前是一进来就把所有图层的遮罩铺开并缩放一遍：几千个对象时那是几千张全尺寸
/// f32 图，光内存就上百 GB（用户 2026-12-10 的素材有 3259 个对象）。
struct MaskCache<'a> {
    decoded: &'a DecodedFrame,
    cached: Vec<Option<Vec<f32>>>,
}

impl<'a> MaskCache<'a> {
    fn new(decoded: &'a DecodedFrame) -> Self {
        Self {
            decoded,
            cached: (0..decoded.layer_count).map(|_| None).collect(),
        }
    }

    fn get(&mut self, index: usize) -> Option<&Vec<f32>> {
        if index >= self.cached.len() { return None; }
        if self.cached[index].is_none() {
            let raw = self.decoded.layer_mask(index);
            let resampled = resample_mask(
                &raw,
                self.decoded.mask_width,
                self.decoded.mask_height,
                self.decoded.source.width() as usize,
                self.decoded.source.height() as usize,
            );
            self.cached[index] = Some(resampled);
        }
        self.cached[index].as_ref()
    }
}

fn layer_rgba(decoded: &DecodedFrame, mask: &[f32], multiply: bool) -> RgbaImage {
    let mut out = RgbaImage::new(decoded.source.width(), decoded.source.height());
    for (index, alpha) in mask.iter().enumerate() {
        let alpha = alpha.clamp(0.0, 1.0);
        let source = decoded.source.get_pixel(index as u32 % decoded.source.width(), index as u32 / decoded.source.width());
        let rgb = if multiply { [source[0], source[1], source[2]] } else { [255, 255, 255] };
        out.put_pixel(index as u32 % out.width(), index as u32 / out.width(), Rgba([rgb[0], rgb[1], rgb[2], (alpha * 255.0).round() as u8]));
    }
    out
}

fn write_exr_image(path: &Path, image: &RgbaImage) -> Result<(), String> {
    let width = image.width() as usize;
    let height = image.height() as usize;
    let mut r = Vec::with_capacity(width * height);
    let mut g = Vec::with_capacity(width * height);
    let mut b = Vec::with_capacity(width * height);
    let mut a = Vec::with_capacity(width * height);
    for pixel in image.pixels() {
        r.push(pixel[0] as f32 / 255.0);
        g.push(pixel[1] as f32 / 255.0);
        b.push(pixel[2] as f32 / 255.0);
        a.push(pixel[3] as f32 / 255.0);
    }
    let channels: exr::prelude::SmallVec<[AnyChannel<FlatSamples>; 4]> = exr::prelude::SmallVec::from_vec(vec![
        AnyChannel::new("R", FlatSamples::F32(r)),
        AnyChannel::new("G", FlatSamples::F32(g)),
        AnyChannel::new("B", FlatSamples::F32(b)),
        AnyChannel::new("A", FlatSamples::F32(a)),
    ]);
    let layer = Layer::new(
        (width, height),
        LayerAttributes::named("Cry"),
        Encoding::default(),
        AnyChannels::sort(channels),
    );
    Image::from_layer(layer)
        .write()
        .to_file(path)
        .map_err(|error| format!("写 EXR 失败：{error}"))
}

fn psd_nodes(job: &CryJob, decoded: &DecodedFrame, cache: &mut MaskCache) -> Vec<psd::Node> {
    let mut nodes = Vec::new();
    for group in &job.groups {
        if !group.visible { continue; }
        let mut children = Vec::new();
        for member in &group.members {
            if !job.visible.get(*member).copied().unwrap_or(false) { continue; }
            let Some(mask) = cache.get(*member) else { continue };
            let name = job.layers.get(*member).map(|layer| layer.name.clone()).unwrap_or_else(|| format!("图层 {member}"));
            children.push(psd::Node::Layer {
                layer: psd::Layer { name, x: 0, y: 0, image: layer_rgba(decoded, mask, job.multiply) },
                visible: true,
            });
        }
        if !children.is_empty() {
            nodes.push(psd::Node::Group { name: group.name.clone(), visible: true, children });
        }
    }
    for (index, visible) in job.visible.iter().enumerate() {
        if !visible || job.groups.iter().any(|group| group.members.contains(&index)) { continue; }
        let Some(mask) = cache.get(index) else { continue };
        nodes.push(psd::Node::Layer {
            layer: psd::Layer {
                name: job.layers.get(index).map(|layer| layer.name.clone()).unwrap_or_else(|| format!("图层 {index}")),
                x: 0, y: 0, image: layer_rgba(decoded, mask, job.multiply),
            },
            visible: true,
        });
    }
    nodes.push(psd::Node::Layer {
        layer: psd::Layer { name: "原始图像".into(), x: 0, y: 0, image: decoded.source.clone() },
        visible: true,
    });
    nodes
}

fn run_export(job: CryJob, cancel: Arc<AtomicBool>, tx: mpsc::Sender<CryEvent>) -> Result<String, String> {
    let plan = plan_targets(&job)?;
    let total = plan.iter().map(|frame| frame.targets.len()).sum::<usize>().max(1);
    let mut done = 0usize;
    let units = job_units(&job);
    // 拆开输出 = 每个图层扫一遍全图；几千个对象时慢到没有意义，先拦住。
    if job.format == CryFormat::Matte && job.split_mattes && units.len() > 256 {
        return Err(format!(
            "拆开输出太多（{} 个图层）：请先关掉不需要的图层或打组；合并输出不需要拆开",
            units.len()
        ));
    }
    let mut last = String::new();
    for planned in &plan {
        if cancel.load(Ordering::Acquire) { return Err("已取消".into()); }
        let pair = &job.pairs[planned.frame.min(job.pairs.len() - 1)];
        let decoded = decode_frame(&pair.0, &pair.1, &job.meta)?;
        let width = decoded.source.width() as usize;
        let height = decoded.source.height() as usize;
        let mut cache = MaskCache::new(&decoded);
        // 输出用到的图层开关（合并成一趟扫描；不按 unit 逐个铺遮罩）。
        let mut enabled = vec![false; decoded.layer_count];
        for unit in &units {
            for member in unit.members.iter() {
                if let Some(slot) = enabled.get_mut(*member) { *slot = true; }
            }
        }
        let union_coverage = |decoded: &DecodedFrame, enabled: &[bool]| {
            resample_mask(
                &decoded.coverage_enabled(enabled),
                decoded.mask_width,
                decoded.mask_height,
                width,
                height,
            )
        };

        if job.format == CryFormat::Psd {
            // 分层 PSD 每层一张原图尺寸的 RGBA：几千层就是几百 GB，写之前先拦住。
            let layers = job.visible.iter().filter(|visible| **visible).count().max(1) + 1;
            let bytes = layers as u64 * width as u64 * height as u64 * 4;
            if bytes > MAX_MASK_BYTES {
                return Err(format!(
                    "PSD 图层太多（{layers} 层，约 {:.1} GB）：请先关掉不需要的图层，或改用黑白遮罩输出",
                    bytes as f64 / 1_073_741_824.0
                ));
            }
            let nodes = psd_nodes(&job, &decoded, &mut cache);
            let path = &planned.targets[0].path;
            psd::write_tree(path, decoded.source.width(), decoded.source.height(), &decoded.source, &nodes)
                .map_err(|error| format!("写 PSD 失败：{error}"))?;
            last = path.display().to_string();
            done += 1;
            let _ = tx.send(CryEvent::Progress((done as f32 / total as f32).min(1.0), path.file_name().unwrap_or_default().to_string_lossy().into_owned()));
        } else if matches!(job.format,CryFormat::Exr|CryFormat::Png) {
            let mut rgba = decoded.source.clone();
            let all = union_coverage(&decoded, &enabled);
            for (index, coverage) in all.iter().enumerate() {
                let x = index as u32 % rgba.width();
                let y = index as u32 / rgba.width();
                let source = rgba.get_pixel(x, y).0;
                let rgb = if job.multiply || job.format == CryFormat::Png {
                    [source[0], source[1], source[2]]
                } else {
                    let value = (coverage * 255.0).round() as u8;
                    [value, value, value]
                };
                let alpha = if job.format == CryFormat::Png { (coverage * source[3] as f32).round() as u8 }
                    else if job.multiply { (coverage * 255.0).round() as u8 } else { 255 };
                rgba.put_pixel(x, y, Rgba([rgb[0], rgb[1], rgb[2], alpha]));
            }
            let path = &planned.targets[0].path;
            if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|error| error.to_string())?; }
            if job.format==CryFormat::Png {rgba.save(path).map_err(|e|e.to_string())?;} else {write_exr_image(path, &rgba)?;}
            last = path.display().to_string();
            done += 1;
            let _ = tx.send(CryEvent::Progress((done as f32 / total as f32).min(1.0), path.file_name().unwrap_or_default().to_string_lossy().into_owned()));
        } else {
            for target in &planned.targets {
                if cancel.load(Ordering::Acquire) { return Err("已取消".into()); }
                let coverage = if let Some(unit_index) = target.unit {
                    units.get(unit_index).map(|unit| resample_mask(
                        &decoded.layers_coverage(&unit.members),
                        decoded.mask_width, decoded.mask_height, width, height,
                    )).unwrap_or_default()
                } else {
                    union_coverage(&decoded, &enabled)
                };
                let mut image = RgbaImage::new(decoded.source.width(), decoded.source.height());
                for (index, alpha) in coverage.iter().enumerate() {
                    let value = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
                    image.put_pixel(index as u32 % image.width(), index as u32 / image.width(), Rgba([value, value, value, 255]));
                }
                if let Some(parent) = target.path.parent() { std::fs::create_dir_all(parent).map_err(|error| error.to_string())?; }
                image.save(&target.path).map_err(|error| format!("写 PNG 失败：{error}"))?;
                last = target.path.display().to_string();
                done += 1;
                let _ = tx.send(CryEvent::Progress((done as f32 / total as f32).min(1.0), target.path.file_name().unwrap_or_default().to_string_lossy().into_owned()));
            }
        }
    }
    Ok(last)
}

// ---------------------------------------------------------------- 窗口 / 主窗接口

pub(crate) struct CryWindow {
    root: Entity<Root>,
    _watch: Subscription,
}

impl Render for CryWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = self.root.read(cx).pal();
        win::sync_chrome(window, pal.bg);
        let scale = window.scale_factor();
        win::set_drag_zones(window, win::DragZones {
            title_h: 42.0 * scale,
            left_end: 0.0,
            tabs: (0.0, 0.0),
            right_start: (f32::from(window.viewport_size().width) - 38.0) * scale,
        });
        let panel = self.root.clone().update(cx, |root, cx| {
            root.cry_tick(cx);
            root.cry_panel(window, cx)
        });
        let busy = {
            let state = &self.root.read(cx).export_state.cry;
            state.running || state.load_rx.is_some() || state.preview_dirty
        };
        if busy { window.request_animation_frame(); }
        div()
            .size_full()
            .font_family("Microsoft YaHei UI")
            .text_size(px(13.))
            .text_color(rgb(pal.text))
            .bg(rgb(pal.bg))
            .child(panel)
    }
}

impl Root {
    pub(crate) fn open_cry_window(&mut self, entry: Entry, cx: &mut Context<Self>) {
        if entry.dir { return; }
        self.menu.menu_at = None;
        let frames = entry.sequence.as_ref().map(|sequence| sequence.files.clone()).unwrap_or_else(|| vec![entry.path.clone()]);
        if frames.is_empty() { return; }

        if let Some(handle) = self.export_state.cry.window {
            if handle.update(cx, |_, window, _| window.activate_window()).is_ok() {
                self.cry_load_source(frames, cx);
                cx.notify();
                return;
            }
            self.export_state.cry.window = None;
        }

        let mut state = CryState { source_frames: frames.clone(), ..CryState::default() };
        if let Some(crypto) = auto_crypto(&frames[0]) {
            match CryDoc::new(frames, crypto) {
                Ok(doc) => state.doc = Some(doc),
                Err(error) => state.error = Some(error),
            }
        }
        self.cry_replace_state(state, cx);
        self.cry_start_load(cx);

        let root = cx.entity();
        let owner = self.main_hwnd;
        cx.defer(move |app: &mut App| {
            let bounds = Bounds::centered(None, size(px(1180.), px(780.)), app);
            let build = root.clone();
            let opened = app.open_window(WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Cry 工具".into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                kind: WindowKind::Floating,
                window_min_size: Some(size(px(940.), px(620.))),
                is_resizable: true,
                ..Default::default()
            }, move |window, cx| {
                if let Some(hwnd) = win::hwnd(window) { win::set_owned(hwnd, owner); }
                let closing = build.clone();
                window.on_window_should_close(cx, move |_, app| {
                    let _ = closing.update(app, |root, cx| {
                        let old = std::mem::take(&mut root.export_state.cry);
                        if let Some(image) = old.preview {
                            cx.defer(move |app| app.drop_image(image, None));
                        }
                        cx.notify();
                    });
                    true
                });
                cx.new(|cx| {
                    let watch = cx.observe(&build, |_, _, cx| cx.notify());
                    CryWindow { root: build.clone(), _watch: watch }
                })
            });
            if let Ok(handle) = opened {
                let _ = root.update(app, |root, _| root.export_state.cry.window = Some(handle));
            }
        });
        cx.notify();
    }

    fn cry_replace_state(&mut self, state: CryState, cx: &mut Context<Self>) {
        let old = std::mem::replace(&mut self.export_state.cry, state);
        if let Some(image) = old.preview {
            cx.defer(move |app| app.drop_image(image, None));
        }
    }

    /// Cry 工具窗口的 HWND（没开就是 None）；跨窗口拖放按它判断落点。
    pub(crate) fn cry_hwnd(&self, cx: &mut Context<Self>) -> Option<isize> {
        let handle = self.export_state.cry.window?;
        let hwnd = handle.update(cx, |_, window, _| win::hwnd(window).unwrap_or(0)).ok()?;
        (hwnd != 0).then_some(hwnd)
    }

    pub(crate) fn cry_load_source(&mut self, frames: Vec<PathBuf>, cx: &mut Context<Self>) {
        if frames.is_empty() || self.export_state.cry.running {return}
        let mut frames=frames;
        frames.sort_by_key(|p|numbered(p).map(|v|v.3));
        let mut masks:Vec<_>=self.export_state.cry.doc.iter().flat_map(|d|d.pairs.iter().map(|p|p.1.clone())).collect();
        masks.dedup();
        let window=self.export_state.cry.window;
        let hits=self.export_state.cry.hits.clone();
        let mut state=CryState {source_frames:frames.clone(),window,hits,..CryState::default()};
        if let Some(crypto) = masks.first().cloned().or_else(||auto_crypto(&frames[0])) {
            let result=if masks.len()>1 { pair_inputs(&frames,&masks).and_then(|(p,w)|CryDoc::from_pairs(p,w)) }
                else {CryDoc::new(frames,crypto)};
            match result {
                Ok(doc) => state.doc = Some(doc),
                Err(error) => state.error = Some(error),
            }
        }
        self.cry_replace_state(state, cx);
        self.cry_start_load(cx);
    }

    fn cry_pick_input(&mut self, mask:bool, sequence:bool, cx:&mut Context<Self>) {
        let prompt=cx.prompt_for_paths(PathPromptOptions {files:true,directories:false,multiple:sequence,
            prompt:Some(if sequence {"选择序列中的一帧或多帧".into()} else {"选择单张".into()})});
        cx.spawn(async move |this,cx|{
            let Ok(Ok(Some(mut paths)))=prompt.await else {return};
            if sequence && paths.len()==1 {paths=contiguous_crypto_sequence(&paths[0]);}
            let _=this.update(cx,|s,cx|{
                if sequence && paths.len()<2 {
                    s.export_state.cry.error=Some("未找到连续编号的序列，请多选帧文件".into());
                } else if mask {s.cry_masks(paths,cx)} else {s.cry_load_source(paths,cx)}
                cx.notify();
            });
        }).detach();
    }
    pub(crate) fn cry_masks(&mut self, mut paths:Vec<PathBuf>, cx:&mut Context<Self>) {
        if self.export_state.cry.running {return}
        paths.sort_by_key(|p|numbered(p).map(|v|v.3));
        let frames = self.export_state.cry.source_frames.clone();
        if frames.is_empty() {
            self.export_state.cry.error = Some("先选择原始图像".into());
            cx.notify();
            return;
        }
        match pair_inputs(&frames,&paths).and_then(|(p,w)|CryDoc::from_pairs(p,w)) {
            Ok(doc) => {
                self.export_state.cry.doc = Some(doc);
                self.export_state.cry.error = None;
                self.export_state.cry.status = "已读取遮罩".into();
                self.export_state.cry.preview_dirty = false;
                self.export_state.cry.load_gen += 1;
                self.export_state.cry.load_rx = None;
                if let Some(image) = self.export_state.cry.preview.take() {
                    cx.defer(move |app| app.drop_image(image, None));
                }
                self.cry_start_load(cx);
            }
            Err(error) => {
                self.export_state.cry.doc = None;
                self.export_state.cry.error = Some(error);
            }
        }
        cx.notify();
    }

    fn cry_start_load(&mut self, _cx: &mut Context<Self>) {
        let Some(doc) = self.export_state.cry.doc.as_ref() else { return };
        let Some(source) = doc.current_source().map(Path::to_path_buf) else { return };
        let Some(crypto) = doc.current_crypto().map(Path::to_path_buf) else { return };
        let meta = doc.meta.clone();
        self.export_state.cry.load_gen += 1;
        let generation = self.export_state.cry.load_gen;
        let (tx, rx) = mpsc::channel();
        self.export_state.cry.load_rx = Some(rx);
        self.export_state.cry.error = None;
        self.export_state.cry.status = "正在读取 Cryptomatte 帧…".into();
        std::thread::Builder::new()
            .name("cry-decode".into())
            .spawn(move || {
                crate::win::lower_current_thread();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    decode_frame(&source, &crypto, &meta)
                })).unwrap_or_else(|_| Err("Cryptomatte 解码异常，文件可能损坏".into()));
                let _ = tx.send((generation, result));
            })
            .ok();
    }

    fn cry_set_preview(&mut self, mut pixels: RgbaImage, cx: &mut Context<Self>) {
        for pixel in pixels.pixels_mut() { pixel.0.swap(0, 2); }
        let image = Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(pixels)]));
        if let Some(old) = self.export_state.cry.preview.replace(image) {
            cx.defer(move |app| app.drop_image(old, None));
        }
        self.export_state.cry.preview_dirty = false;
        self.export_state.cry.last_preview = Instant::now();
    }

    pub(crate) fn cry_tick(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        let mut loaded = None;
        {
            let state = &mut self.export_state.cry;
            if let Some(rx) = &state.load_rx {
                match rx.try_recv() {
                    Ok(result) => loaded = Some(result),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        state.load_rx = None;
                        state.error = Some("Cryptomatte 解码线程意外退出".into());
                        state.status.clear();
                        changed = true;
                    }
                }
            }
        }
        if let Some((generation, result)) = loaded {
            let state = &mut self.export_state.cry;
            if generation == state.load_gen {
                state.load_rx = None;
                match result {
                    Ok(decoded) => {
                        if let Some(doc) = &mut state.doc {
                            doc.decoded = Some(decoded);
                            state.preview_dirty = true;
                            state.status.clear();
                        }
                    }
                    Err(error) => state.error = Some(error),
                }
                changed = true;
            }
        }
        if self.export_state.cry.preview_dirty && self.export_state.cry.last_preview.elapsed() >= Duration::from_millis(16) {
            let preview = self.export_state.cry.doc.as_ref().and_then(|doc| {
                doc.decoded.as_ref().map(|decoded| build_preview(doc, decoded))
            });
            if let Some(preview) = preview {
                self.cry_set_preview(preview, cx);
                changed = true;
            }
        }

        let mut events = Vec::new();
        {
            let state = &mut self.export_state.cry;
            if let Some(rx) = &state.export_rx {
                loop {
                    match rx.try_recv() {
                        Ok(event) => events.push(event),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            state.export_rx = None;
                            break;
                        }
                    }
                }
            }
        }
        for event in events {
            match event {
                CryEvent::Progress(ratio, text) => {
                    self.export_state.cry.progress = ratio;
                    self.export_state.cry.progress_text = text;
                    changed = true;
                }
                CryEvent::Done(path) => {
                    self.export_state.cry.running = false;
                    self.export_state.cry.progress = 1.0;
                    self.export_state.cry.export_rx = None;
                    self.export_state.cry.cancel = None;
                    self.export_state.cry.status = format!("已输出：{path}");
                    self.export_state.cry.last_output = Some(PathBuf::from(&path));
                    self.log_task("Cry 工具", format!("已输出 {path}"), true);
                    changed = true;
                }
                CryEvent::Failed(error) => {
                    self.export_state.cry.running = false;
                    self.export_state.cry.export_rx = None;
                    self.export_state.cry.cancel = None;
                    if error == "已取消" {
                        self.export_state.cry.status = error.clone();
                        self.export_state.cry.error = None;
                    } else {
                        self.export_state.cry.error = Some(error.clone());
                        self.export_state.cry.status.clear();
                    }
                    self.log_task("Cry 工具", error, false);
                    changed = true;
                }
            }
        }
        if changed { cx.notify(); }
    }

    fn cry_start_export(&mut self, cx: &mut Context<Self>) {
        if self.export_state.cry.running { return; }
        let Some(doc) = self.export_state.cry.doc.as_ref() else {
            self.export_state.cry.error = Some("没有可导出的 Cryptomatte".into());
            cx.notify();
            return;
        };
        if doc.units().is_empty() {
            self.export_state.cry.error = Some("没有打开的图层".into());
            cx.notify();
            return;
        }
        if doc.output.as_os_str().is_empty() {
            self.export_state.cry.error = Some("先选择输出路径".into());
            cx.notify();
            return;
        }
        let job = CryJob {
            pairs: doc.pairs.clone(),
            meta: doc.meta.clone(),
            layers: doc.meta.layers.clone(),
            groups: doc.groups.clone(),
            visible: doc.layers.iter().map(|layer| layer.visible).collect(),
            multiply: doc.multiply,
            format: doc.format,
            scope: doc.scope,
            output: doc.output.clone(),
            split_mattes: doc.split_mattes,
            current: doc.frame,
        };
        if let Err(error) = plan_targets(&job) {
            self.export_state.cry.error = Some(error);
            cx.notify();
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.export_state.cry.running = true;
        self.export_state.cry.progress = 0.0;
        self.export_state.cry.progress_text = "准备导出".into();
        self.export_state.cry.status.clear();
        self.export_state.cry.error = None;
        self.export_state.cry.export_rx = Some(rx);
        self.export_state.cry.cancel = Some(cancel);
        std::thread::Builder::new()
            .name("cry-export".into())
            .spawn(move || {
                crate::win::lower_current_thread();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_export(job, stop, tx.clone())
                })).unwrap_or_else(|_| Err("Cry 导出线程异常退出".into()));
                match result {
                    Ok(path) => { let _ = tx.send(CryEvent::Done(path)); }
                    Err(error) => { let _ = tx.send(CryEvent::Failed(error)); }
                }
            })
            .ok();
        cx.notify();
    }

    fn cry_cancel_export(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.export_state.cry.cancel {
            cancel.store(true, Ordering::Release);
            self.export_state.cry.status = "正在取消…".into();
            cx.notify();
        }
    }

    fn cry_pick_output(&mut self, cx: &mut Context<Self>) {
        let (directory, name, ext) = match &self.export_state.cry.doc {
            Some(doc) => (
                doc.output.parent().unwrap_or_else(|| Path::new(".")).to_path_buf(),
                doc.output.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| format!("cry.{}", doc.format.ext())),
                doc.format.ext(),
            ),
            None => (std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")), "cry.psd".into(), "psd"),
        };
        let prompt = cx.prompt_for_new_path(&directory, Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = prompt.await else { return };
            let path = if extension_of(&path) == ext { path } else { path.with_extension(ext) };
            let _ = this.update(cx, |root, cx| {
                if let Some(doc) = &mut root.export_state.cry.doc { doc.output = path; }
                cx.notify();
            });
        })
        .detach();
    }

    fn close_cry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.export_state.cry.cancel { cancel.store(true, Ordering::Release); }
        let old = std::mem::take(&mut self.export_state.cry);
        if let Some(image) = old.preview {
            cx.defer(move |app| app.drop_image(image, None));
        }
        if let Some(hwnd) = win::hwnd(window) { win::close(hwnd); }
        cx.notify();
    }
}

// ---------------------------------------------------------------- 面板绘制

/// 一张卡片在窗口里的落点矩形 `[左, 上, 右, 下]`（逻辑像素）。
///
/// 取所有子元素的并集：卡片本身带内边距，只记第一个子元素会漏掉下面那行文件名，
/// 拖到卡片下半截就判不出落点。祖先滚动偏移由 `element_offset` 补上。
fn card_bounds(children: &[Bounds<Pixels>], window: &Window) -> Option<[f32; 4]> {
    let offset = window.element_offset();
    let mut union: Option<[f32; 4]> = None;
    for child in children {
        let left = f32::from(child.left() + offset.x);
        let top = f32::from(child.top() + offset.y);
        let right = f32::from(child.right() + offset.x);
        let bottom = f32::from(child.bottom() + offset.y);
        union = Some(match union {
            Some([l, t, r, b]) => [l.min(left), t.min(top), r.max(right), b.max(bottom)],
            None => [left, top, right, bottom],
        });
    }
    union
}

impl Root {
    fn cry_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let pal = self.pal();
        let viewport = window.viewport_size();
        let width = f32::from(viewport.width).max(940.);
        let height = f32::from(viewport.height).max(620.);
        let top = 42.0;
        let side = 344.0;
        let preview_w = (width - side).max(200.);
        let preview_h = (height - top).max(200.);

        let state = &self.export_state.cry;
        let source_name = state.source_frames.first().map(|path| path.file_name().unwrap_or_default().to_string_lossy().into_owned()).unwrap_or_else(|| "未选择原始图像".into());
        let source_meta = match &state.doc {
            Some(doc) if doc.source_width > 0 => format!(
                "{}×{} · {}",
                doc.source_width, doc.source_height,
                if state.source_frames.len() > 1 { format!("{} 帧", state.source_frames.len()) } else { "单张".into() }
            ),
            _ => if state.source_frames.len() > 1 { format!("{} 帧", state.source_frames.len()) } else { "单张图片".into() },
        };
        let (crypto_name, crypto_meta, layer_count, warning, error, status) = match &state.doc {
            Some(doc) => (
                doc.pairs[0].1.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
                format!("{}×{} · {} 层", doc.meta.width, doc.meta.height, doc.meta.layers.len()),
                doc.meta.layers.len(),
                doc.warning.clone(),
                state.error.clone(),
                state.status.clone(),
            ),
            None => ("未选择遮罩".into(), "EXR / 灰度 / Alpha".into(), 0, None, state.error.clone(), state.status.clone()),
        };
        let loading = state.load_rx.is_some();
        let running = state.running;
        let progress = state.progress;
        let progress_text = state.progress_text.clone();
        let preview = state.preview.clone();
        let frame = state.doc.as_ref().map(|doc| doc.frame).unwrap_or(0);
        let frames = state.doc.as_ref().map(|doc| doc.pairs.len()).unwrap_or(0);
        let has_doc = state.doc.is_some();

        let mut preview_area = div()
            .w(px(preview_w))
            .h(px(preview_h))
            .relative()
            .overflow_hidden()
            .bg(rgb(pal.well))
            .flex()
            .items_center()
            .justify_center();
        if let Some(image) = preview {
            preview_area = preview_area.child(img(image).object_fit(ObjectFit::Contain).max_w_full().max_h_full());
        } else if has_doc {
            preview_area = preview_area.child(if loading {
                crate::spinner::medium("正在读取 Cryptomatte 帧…")
            } else {
                div().text_size(px(12.5)).text_color(rgb(pal.weak)).child("选择图层后显示遮罩预览")
            });
        } else {
            preview_area = preview_area.child(div().flex().flex_col().items_center().gap(px(8.)).child(crate::icon("layers", 36., pal.weak)).child(div().text_size(px(13.)).text_color(rgb(pal.weak)).child("选择原图和 Cryptomatte EXR")));
        }
        if has_doc {
            let mut chips = div().absolute().left(px(14.)).top(px(12.)).flex().gap(px(6.));
            chips = chips.child(div().px(px(8.)).py(px(4.)).rounded(px(4.)).bg(rgba(0x000000b0)).text_size(px(10.5)).text_color(rgb(0xd9dde2)).child(format!("帧 {}/{} · {} 层", frame + 1, frames.max(1), layer_count)));
            if self.export_state.cry.doc.as_ref().is_some_and(|doc| doc.multiply) {
                chips = chips.child(div().px(px(8.)).py(px(4.)).rounded(px(4.)).bg(rgba(0x000000b0)).text_size(px(10.5)).text_color(rgb(0x8fd3ff)).child("原图 × 遮罩"));
            }
            preview_area = preview_area.child(chips);
        }
        if loading {
            preview_area = preview_area.child(div().absolute().right(px(14.)).top(px(12.)).px(px(8.)).py(px(4.)).rounded(px(4.)).bg(rgba(0x000000b0)).text_size(px(10.5)).text_color(rgb(0xd9dde2)).child(crate::spinner::inline("读取中…")));
        }
        if let Some(message) = error.clone() {
            preview_area = preview_area.child(div().absolute().left(px(14.)).right(px(14.)).bottom(px(14.)).p(px(8.)).rounded(px(5.)).bg(rgb(pal.widget)).text_size(px(11.)).text_color(rgb(pal.danger)).child(message));
        }

        let side_panel = self.cry_sidebar(width, preview_w, top, height, source_name, source_meta, crypto_name, crypto_meta, warning, status, running, progress, progress_text, cx);
        let header = div().h(px(top)).flex_shrink_0().px(px(14.)).flex().items_center().gap(px(8.))
            .border_b_1().border_color(rgb(pal.line))
            .child(crate::icon("layers", 16., pal.accent))
            .child(div().text_size(px(14.)).child("Cry 工具"))
            .child(div().text_size(px(10.5)).text_color(rgb(pal.weak)).child("Cryptomatte 图层 / 打组 / PSD · EXR · 黑白序列"))
            .child(div().flex_1())
            .child(div().id("cry-close").occlude().w(px(26.)).h(px(26.)).rounded(px(5.)).flex().items_center().justify_center().cursor_pointer().text_color(rgb(pal.weak)).hover(move |s| s.bg(rgb(pal.hover))).on_click(cx.listener(|s, _, window, cx| s.close_cry(window, cx))).child("×"));

        div().size_full().flex().flex_col()
            .child(header)
            .child(div().w(px(width)).h(px(height - top)).flex().flex_row().child(preview_area).child(side_panel))
    }

    #[allow(clippy::too_many_arguments)]
    fn cry_sidebar(
        &mut self,
        width: f32,
        preview_w: f32,
        top: f32,
        viewport_height: f32,
        source_name: String,
        source_meta: String,
        crypto_name: String,
        crypto_meta: String,
        warning: Option<String>,
        status: String,
        running: bool,
        progress: f32,
        progress_text: String,
        cx: &mut Context<Self>,
    ) -> Div {
        let pal = self.pal();
        let side = (width - preview_w).max(300.);
        let height = viewport_height.max(620.) - top;
        let source_hits = self.export_state.cry.hits.clone();
        let crypto_hits = self.export_state.cry.hits.clone();
        let source_hovered = self.drag.drag_target == crate::DropTarget::CrySource;
        let crypto_hovered = self.drag.drag_target == crate::DropTarget::CryCrypto;
        let picker = |mask:bool,seq:bool,cx:&mut Context<Self>| {
            div().id(SharedString::from(format!("cry-input-{mask}-{seq}"))).px(px(6.)).py(px(3.)).rounded(px(4.))
                .bg(rgb(pal.widget)).text_size(px(10.)).text_color(rgb(pal.text)).cursor_pointer()
                .hover(move|d|d.bg(rgb(pal.hover))).on_click(cx.listener(move|s,_,_,cx|s.cry_pick_input(mask,seq,cx)))
                .child(if seq {"序列"} else {"单张"})
        };
        let source_card = div().p(px(9.)).rounded(px(6.)).bg(rgb(pal.card)).border_1().border_color(rgb(if source_hovered { pal.accent } else { pal.line })).flex().flex_col().gap(px(5.))
            .on_children_prepainted(move |children, window, _| {
                if let Some(slot) = card_bounds(&children, window) {
                    if let Ok(mut hits) = source_hits.try_borrow_mut() { hits[0] = Some(slot); }
                }
            })
            .on_drop(cx.listener(|s, paths: &ExternalPaths, _, cx| {
                let frames: Vec<PathBuf> = paths.paths().iter().filter(|path| crate::tile::is_image(path)).cloned().collect();
                if frames.is_empty() {
                    s.export_state.cry.error = Some("原始图像必须是图片".into());
                } else {
                    s.cry_load_source(frames, cx);
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .child(div().flex().items_center().gap(px(6.))
                .child(crate::icon("image", 14., pal.accent))
                .child(div().text_size(px(11.5)).text_color(rgb(pal.text)).child("原始图像"))
                .child(div().flex_1())
                .child(picker(false,false,cx)).child(picker(false,true,cx)))
            .child(div().flex().items_center().gap(px(6.))
                .child(div().flex_1().min_w_0().text_size(px(10.5)).text_color(rgb(pal.text)).overflow_hidden().text_ellipsis().whitespace_nowrap().child(source_name))
                .child(div().text_size(px(10.)).text_color(rgb(pal.weak)).child(source_meta)));
        let crypto_card = div().p(px(9.)).rounded(px(6.)).bg(rgb(pal.card)).border_1().border_color(rgb(if crypto_hovered { pal.accent } else if self.export_state.cry.doc.is_some() { pal.line } else { pal.accent })).flex().flex_col().gap(px(5.))
            .on_children_prepainted(move |children, window, _| {
                if let Some(slot) = card_bounds(&children, window) {
                    if let Ok(mut hits) = crypto_hits.try_borrow_mut() { hits[1] = Some(slot); }
                }
            })
            .on_drop(cx.listener(|s, paths: &ExternalPaths, _, cx| {
                s.cry_masks(paths.paths().to_vec(),cx);
                cx.stop_propagation();
                cx.notify();
            }))
            .child(div().flex().items_center().gap(px(6.))
                .child(crate::icon("channels", 14., pal.accent))
                .child(div().text_size(px(11.5)).text_color(rgb(pal.text)).child("遮罩 / Cryptomatte"))
                .child(div().flex_1())
                .child(picker(true,false,cx)).child(picker(true,true,cx)))
            .child(div().flex().items_center().gap(px(6.))
                .child(div().flex_1().min_w_0().text_size(px(10.5)).text_color(rgb(pal.text)).overflow_hidden().text_ellipsis().whitespace_nowrap().child(crypto_name))
                .child(div().text_size(px(10.)).text_color(rgb(pal.weak)).child(crypto_meta)));

        let mut body = div().id("cry-layer-scroll").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().gap(px(8.)).pr(px(3.));
        if let Some(doc) = &self.export_state.cry.doc {
            let frame = doc.frame;
            let frames = doc.pairs.len();
            if frames > 1 {
                let prev = frame.saturating_sub(1);
                let next = (frame + 1).min(frames - 1);
                body = body.child(div().flex().items_center().gap(px(5.))
                    .child(div().id("cry-frame-prev").w(px(24.)).h(px(24.)).flex().items_center().justify_center().rounded(px(4.)).cursor_pointer().hover(move |s| s.bg(rgb(pal.hover))).on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { if doc.set_frame(prev) { s.cry_start_load(cx); } cx.notify(); } })).child(crate::icon("chevron-left", 13., pal.text)))
                    .child(div().flex_1().text_size(px(11.)).text_color(rgb(pal.weak)).child(format!("帧 {} / {}", frame + 1, frames)))
                    .child(div().id("cry-frame-next").w(px(24.)).h(px(24.)).flex().items_center().justify_center().rounded(px(4.)).cursor_pointer().hover(move |s| s.bg(rgb(pal.hover))).on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { if doc.set_frame(next) { s.cry_start_load(cx); } cx.notify(); } })).child(crate::icon("chevron-right", 13., pal.text))));
            }
            let multiply = doc.multiply;
            let all_on = doc.layers.iter().all(|layer| layer.visible) && doc.groups.iter().all(|group| group.visible);
            body = body.child(div().flex().items_center().gap(px(6.))
                .child(div().id("cry-multiply").flex().items_center().gap(px(5.)).px(px(7.)).py(px(4.)).rounded(px(4.)).cursor_pointer().bg(rgb(if multiply { pal.active } else { pal.widget })).on_click(cx.listener(|s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { doc.multiply = !doc.multiply; s.export_state.cry.preview_dirty = true; } cx.notify(); }))
                    .child(crate::icon("layers", 12., if multiply { pal.accent } else { pal.weak }))
                    .child(div().text_size(px(10.5)).text_color(rgb(if multiply { pal.text } else { pal.weak })).child("相乘原图")))
                .child(div().flex_1())
                .child(div().id("cry-all").px(px(6.)).py(px(4.)).rounded(px(4.)).cursor_pointer().text_size(px(10.)).text_color(rgb(pal.weak)).hover(move |s| s.bg(rgb(pal.hover))).on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { doc.all_visible(!all_on); s.export_state.cry.preview_dirty = true; } cx.notify(); })).child(if all_on { "全关" } else { "全开" })));

            let groups = doc.groups.clone();
            let layers = doc.meta.layers.clone();
            let states = doc.layers.clone();
            let selected = doc.selected.len();
            for (group_index, group) in groups.iter().enumerate() {
                let visible = group.visible;
                let name = group.name.clone();
                let expanded = group.expanded;
                let count = group.members.len();
                body = body.child(div().flex().items_center().gap(px(5.)).h(px(28.)).px(px(4.)).rounded(px(4.)).bg(rgb(pal.widget))
                    .child(div().id(SharedString::from(format!("cry-group-expand-{group_index}"))).w(px(18.)).h(px(18.)).flex().items_center().justify_center().cursor_pointer().on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { if let Some(group) = doc.groups.get_mut(group_index) { group.expanded = !group.expanded; } } cx.notify(); })).child(crate::icon(if expanded { "chevron-down" } else { "chevron-right" }, 12., pal.weak)))
                    .child(div().id(SharedString::from(format!("cry-group-eye-{group_index}"))).w(px(20.)).h(px(20.)).flex().items_center().justify_center().rounded(px(3.)).cursor_pointer().hover(move |s| s.bg(rgb(pal.hover))).on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { doc.toggle_group(group_index); s.export_state.cry.preview_dirty = true; } cx.notify(); })).child(crate::icon("eye", 13., if visible { pal.text } else { pal.weak })))
                    .child(div().flex_1().min_w_0().text_size(px(10.5)).text_color(rgb(if visible { pal.text } else { pal.weak })).overflow_hidden().text_ellipsis().whitespace_nowrap().child(name))
                    .child(div().text_size(px(9.5)).text_color(rgb(pal.weak)).child(format!("{count}")))
                    .child(div().id(SharedString::from(format!("cry-ungroup-{group_index}"))).px(px(5.)).py(px(2.)).rounded(px(3.)).cursor_pointer().text_size(px(9.)).text_color(rgb(pal.weak)).hover(move |s| s.bg(rgb(pal.hover)).text_color(rgb(pal.text))).on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { doc.ungroup(group_index); s.export_state.cry.preview_dirty = true; } cx.notify(); })).child("解组")));
                if expanded {
                    for member in &group.members {
                        if let (Some(layer), Some(state)) = (layers.get(*member), states.get(*member)) {
                            let visible = state.visible;
                            let name = layer.name.clone();
                            let index = *member;
                            body = body.child(div().flex().items_center().gap(px(5.)).h(px(24.)).pl(px(22.)).pr(px(4.)).rounded(px(3.)).hover(move |s| s.bg(rgb(pal.hover)))
                                .child(div().id(SharedString::from(format!("cry-child-eye-{index}"))).w(px(20.)).h(px(20.)).flex().items_center().justify_center().cursor_pointer().on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { doc.toggle_layer(index); s.export_state.cry.preview_dirty = true; } cx.notify(); })).child(crate::icon("eye", 12., if visible { pal.text } else { pal.weak })))
                                .child(div().flex_1().min_w_0().text_size(px(10.)).text_color(rgb(if visible { pal.text } else { pal.weak })).overflow_hidden().text_ellipsis().whitespace_nowrap().child(name)));
                        }
                    }
                }
            }
            for (index, layer) in layers.iter().enumerate() {
                if doc.group_of(index).is_some() { continue; }
                let visible = states.get(index).is_some_and(|state| state.visible);
                let selected_now = doc.selected.contains(&index);
                let name = layer.name.clone();
                body = body.child(div().flex().items_center().gap(px(5.)).h(px(25.)).px(px(4.)).rounded(px(3.)).hover(move |s| s.bg(rgb(pal.hover)))
                    .child(div().id(SharedString::from(format!("cry-select-{index}"))).w(px(18.)).h(px(18.)).flex().items_center().justify_center().cursor_pointer().on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { doc.toggle_selected(index); } cx.notify(); })).child(if selected_now { div().w(px(16.)).h(px(16.)).flex().items_center().justify_center().child(crate::icon("check", 12., pal.accent)) } else { div().w(px(11.)).h(px(11.)).rounded(px(2.)).border_1().border_color(rgb(pal.weak)) }))
                    .child(div().id(SharedString::from(format!("cry-eye-{index}"))).w(px(20.)).h(px(20.)).flex().items_center().justify_center().cursor_pointer().on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { doc.toggle_layer(index); s.export_state.cry.preview_dirty = true; } cx.notify(); })).child(crate::icon("eye", 13., if visible { pal.text } else { pal.weak })))
                    .child(div().flex_1().min_w_0().text_size(px(10.5)).text_color(rgb(if visible { pal.text } else { pal.weak })).overflow_hidden().text_ellipsis().whitespace_nowrap().child(name)));
            }
            body = body.child(div().flex().items_center().gap(px(5.))
                .child(div().id("cry-group").px(px(8.)).py(px(4.)).rounded(px(4.)).cursor_pointer().bg(rgb(if selected > 0 { pal.active } else { pal.widget })).text_size(px(10.)).text_color(rgb(if selected > 0 { pal.text } else { pal.weak })).on_click(cx.listener(|s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { if doc.make_group() { s.export_state.cry.preview_dirty = true; } } cx.notify(); })).child(if selected > 0 { format!("打组（{selected}）") } else { "打组".into() }))
                .child(div().flex_1())
                .child(div().text_size(px(9.5)).text_color(rgb(pal.weak)).child(format!("{} 个 ID", layers.len()))));
        } else {
            body = body.child(div().py(px(18.)).text_size(px(11.)).text_color(rgb(pal.weak)).child("选择或拖入原图与遮罩。支持 Cryptomatte EXR、灰度图和透明图片。"));
        }
        if let Some(warning) = warning {
            body = body.child(div().p(px(7.)).rounded(px(4.)).bg(rgb(pal.widget)).text_size(px(10.)).text_color(rgb(0xd8b46a)).child(warning));
        }

        let mut export = div().flex_shrink_0().pt(px(8.)).border_t_1().border_color(rgb(pal.line)).flex().flex_col().gap(px(6.));
        if let Some(doc) = &self.export_state.cry.doc {
            let format = doc.format;
            let scope = doc.scope;
            let frames = doc.pairs.len();
            let split = doc.split_mattes;
            let output = doc.output.display().to_string();
            let format_button = |format_value: CryFormat, label: &'static str| {
                let active = format == format_value;
                div().id(SharedString::from(format!("cry-format-{}", label))).flex_1().h(px(24.)).flex().items_center().justify_center().rounded(px(4.)).cursor_pointer().bg(rgb(if active { pal.active } else { pal.widget })).text_size(px(10.)).text_color(rgb(if active { pal.text } else { pal.weak })).on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { doc.set_format(format_value); } cx.notify(); })).child(label)
            };
            export = export.child(div().text_size(px(11.)).text_color(rgb(pal.text)).child("输出"));
            export = export.child(div().flex().gap(px(3.))
                .child(format_button(CryFormat::Psd, "分层 PSD"))
                .child(format_button(CryFormat::Exr, "EXR"))
                .child(format_button(CryFormat::Png, "透明 PNG"))
                .child(format_button(CryFormat::Matte, "遮罩 PNG")));
            if frames > 1 {
                let scope_button = |value: CryScope, label: &'static str| {
                    let active = scope == value;
                    div().id(SharedString::from(format!("cry-scope-{}", label))).flex_1().h(px(22.)).flex().items_center().justify_center().rounded(px(4.)).cursor_pointer().bg(rgb(if active { pal.active } else { pal.widget })).text_size(px(10.)).text_color(rgb(if active { pal.text } else { pal.weak })).on_click(cx.listener(move |s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { doc.scope = value; } cx.notify(); })).child(label)
                };
                export = export.child(div().flex().gap(px(3.)).child(scope_button(CryScope::Current,"当前帧")).child(scope_button(CryScope::All,"导出序列")));
            }
            if format == CryFormat::Matte {
                export = export.child(div().id("cry-split").flex().items_center().gap(px(5.)).cursor_pointer().text_size(px(10.)).text_color(rgb(pal.weak)).on_click(cx.listener(|s, _, _, cx| { if let Some(doc) = &mut s.export_state.cry.doc { doc.split_mattes = !doc.split_mattes; } cx.notify(); })).child(if split { div().w(px(16.)).h(px(16.)).flex().items_center().justify_center().child(crate::icon("check", 12., pal.accent)) } else { div().w(px(11.)).h(px(11.)).rounded(px(2.)).border_1().border_color(rgb(pal.weak)) }).child("每个图层单独输出"));
            }
            export = export.child(div().flex().items_center().gap(px(4.)).p(px(6.)).rounded(px(5.)).bg(rgb(pal.widget))
                .child(div().flex_1().min_w_0().flex().flex_col()
                    .child(div().text_size(px(9.5)).text_color(rgb(pal.weak)).child("输出到"))
                    .child(div().text_size(px(10.5)).text_color(rgb(pal.text)).overflow_hidden().text_ellipsis().whitespace_nowrap().child(output)))
                .child(div().id("cry-output").px(px(6.)).py(px(3.)).rounded(px(4.)).cursor_pointer().text_size(px(9.5)).text_color(rgb(pal.accent)).hover(move |s| s.bg(rgb(pal.hover))).on_click(cx.listener(|s, _, _, cx| s.cry_pick_output(cx))).child("选择…")));
            if running {
                export = export.child(div().h(px(4.)).w_full().rounded(px(2.)).bg(rgb(pal.widget)).child(div().h(px(4.)).w(px((side - 20.).max(20.) * progress.clamp(0., 1.))).rounded(px(2.)).bg(rgb(pal.accent))));
                export = export.child(div().flex().items_center().gap(px(6.))
                    .child(div().flex_1().text_size(px(9.5)).text_color(rgb(pal.weak)).child(progress_text))
                    .child(div().id("cry-cancel").px(px(6.)).py(px(3.)).rounded(px(4.)).cursor_pointer().text_size(px(10.)).text_color(rgb(pal.danger)).hover(move |s| s.bg(rgb(pal.hover))).on_click(cx.listener(|s, _, _, cx| s.cry_cancel_export(cx))).child("取消")));
            } else {
                export = export.child(div().id("cry-export").w_full().h(px(28.)).flex().items_center().justify_center().rounded(px(5.)).cursor_pointer().bg(rgb(pal.accent)).text_size(px(11.5)).text_color(rgb(0xffffff)).on_click(cx.listener(|s, _, _, cx| s.cry_start_export(cx))).child("导出"));
            }
        }
        if !status.is_empty() {
            export = export.child(div().text_size(px(9.5)).text_color(rgb(pal.weak)).overflow_hidden().text_ellipsis().whitespace_nowrap().child(status));
        }

        div().w(px(side)).h(px(height)).flex_shrink_0().border_l_1().border_color(rgb(pal.line)).p(px(12.)).flex().flex_col().gap(px(8.))
            .child(source_card)
            .child(crypto_card)
            .child(body)
            .child(export)
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use exr::prelude::SmallVec;

    fn write_crypto(path: &Path, width: usize, height: usize, ids: &[(u32, f32)]) {
        let mut attrs = LayerAttributes::named("test");
        attrs.other.insert(Text::new_or_panic("cryptomatte/test/name"), AttributeValue::Text(Text::new_or_panic("CryptoObject")));
        let manifest = format!(r#"{{"box":"{:08x}","ball":"{:08x}"}}"#, ids[0].0, ids[1].0);
        attrs.other.insert(Text::new_or_panic("cryptomatte/test/manifest"), AttributeValue::Text(Text::new_or_panic(manifest)));
        let mut r = vec![0.0f32; width * height];
        let mut g = vec![0.0f32; width * height];
        for y in 0..height {
            for x in 0..width {
                let pixel = y * width + x;
                let (hash, coverage) = if x < width / 2 { ids[0] } else { ids[1] };
                r[pixel] = f32::from_bits(hash);
                g[pixel] = coverage;
            }
        }
        let channels: SmallVec<[AnyChannel<FlatSamples>; 4]> = SmallVec::from_vec(vec![
            AnyChannel::new("CryptoObject00.R", FlatSamples::F32(r)),
            AnyChannel::new("CryptoObject00.G", FlatSamples::F32(g)),
        ]);
        let layer = Layer::new((width, height), attrs, Encoding::default(), AnyChannels::sort(channels));
        Image::from_layer(layer).write().to_file(path).unwrap();
    }

    fn source_png(path: &Path, width: u32, height: u32) {
        let mut image = RgbaImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                image.put_pixel(x, y, Rgba([if x < width / 2 { 200 } else { 20 }, 80, 30, 255]));
            }
        }
        image.save(path).unwrap();
    }

    /// 用户 2026-12-10 的素材有 3259 个对象，旧实现直接报「一次最多处理 64 个对象」。
    /// 这个用例确认：几千个对象能解析、能解码、能出合并遮罩（不再按图层铺遮罩）。
    #[core::prelude::v1::test]
    fn thousands_of_objects_are_supported() {
        let dir = tempfile::tempdir().unwrap();
        let crypto = dir.path().join("many.cryptomatte.exr");
        let source = dir.path().join("many.png");
        let count = 3259usize;
        let (width, height) = (8usize, 4usize);
        // manifest：3259 个对象名 → 哈希（用 1.0 附近的位模式，保证是正常 f32）。
        let hash_of = |index: usize| 0x3f80_0000u32 + index as u32;
        let entries: Vec<String> = (0..count)
            .map(|index| format!(r#""obj{index}":"{:08x}""#, hash_of(index)))
            .collect();
        let manifest = format!("{{{}}}", entries.join(","));
        let mut attrs = LayerAttributes::named("many");
        attrs.other.insert(Text::new_or_panic("cryptomatte/many/name"), AttributeValue::Text(Text::new_or_panic("CryptoObject")));
        attrs.other.insert(Text::new_or_panic("cryptomatte/many/manifest"), AttributeValue::Text(Text::new_or_panic(manifest)));
        let mut r = vec![0.0f32; width * height];
        let mut g = vec![0.0f32; width * height];
        for y in 0..height {
            for x in 0..width {
                let pixel = y * width + x;
                // 左半是第 0 个对象，右半是最后一个对象。
                let index = if x < width / 2 { 0 } else { count - 1 };
                r[pixel] = f32::from_bits(hash_of(index));
                g[pixel] = 1.0;
            }
        }
        let channels: SmallVec<[AnyChannel<FlatSamples>; 4]> = SmallVec::from_vec(vec![
            AnyChannel::new("CryptoObject00.R", FlatSamples::F32(r)),
            AnyChannel::new("CryptoObject00.G", FlatSamples::F32(g)),
        ]);
        let layer = Layer::new((width, height), attrs, Encoding::default(), AnyChannels::sort(channels));
        Image::from_layer(layer).write().to_file(&crypto).unwrap();
        source_png(&source, width as u32, height as u32);

        let meta = inspect_cryptomatte(&crypto).expect("几千个对象也必须能解析");
        assert_eq!(meta.layers.len(), count);
        let decoded = decode_frame(&source, &crypto, &meta).unwrap();
        assert_eq!(decoded.layer_count, count);
        // manifest 是**按名字字典序**进 BTreeMap 的（obj10 < obj2），所以下标不能自己算。
        let last = meta.layers.iter().position(|layer| layer.hash == hash_of(count - 1))
            .expect("最后一个对象应当在 manifest 里");
        assert!(decoded.layer_mask(0)[0] > 0.9);
        assert!(decoded.layer_mask(last)[width - 1] > 0.9);
        // 合并遮罩一趟扫完（黑白 / EXR 输出走这条）。
        let union = decoded.coverage_enabled(&vec![true; count]);
        assert!(union.iter().all(|value| *value > 0.9), "每个像素都该被某个对象覆盖");

        // 合并输出：默认全部图层可见，走的是一条 union 路径，不会被图层数拖垮。
        let mut doc = CryDoc::new(vec![source.clone()], crypto.clone()).unwrap();
        doc.format = CryFormat::Matte;
        doc.output = dir.path().join("many.png");
        let job = CryJob {
            pairs: doc.pairs.clone(), meta: doc.meta.clone(), layers: doc.meta.layers.clone(),
            groups: doc.groups.clone(), visible: doc.layers.iter().map(|layer| layer.visible).collect(),
            multiply: true, format: CryFormat::Matte, scope: CryScope::Current,
            output: doc.output.clone(), split_mattes: false, current: 0,
        };
        let (tx, _rx) = mpsc::channel();
        let started = Instant::now();
        run_export(job, Arc::new(AtomicBool::new(false)), tx).unwrap();
        assert!(doc.output.is_file(), "合并遮罩没有落盘");
        assert!(started.elapsed() < Duration::from_secs(10), "合并遮罩不该因为图层多而变慢");
    }

    #[core::prelude::v1::test]
    fn reads_manifest_and_masks_from_a_real_cryptomatte_layout() {
        let dir = tempfile::tempdir().unwrap();
        let crypto = dir.path().join("shot.cryptomatte.exr");
        let source = dir.path().join("shot.png");
        write_crypto(&crypto, 8, 4, &[(0x98a93cb1, 1.0), (0xcddbfe07, 1.0)]);
        source_png(&source, 8, 4);
        let meta = inspect_cryptomatte(&crypto).unwrap();
        assert_eq!(meta.layers.len(), 2);
        assert_eq!(meta.rank_channels.len(), 1);
        let decoded = decode_frame(&source, &crypto, &meta).unwrap();
        assert_eq!(decoded.source.dimensions(), (8, 4));
        assert_eq!(decoded.layer_count, 2);
        let first = decoded.layer_mask(0);
        let second = decoded.layer_mask(1);
        assert!(second[1] > 0.9);
        assert!(first[6] > 0.9);
        assert_eq!(second[6], 0.0);
    }

    #[core::prelude::v1::test]
    fn grouping_merges_members_and_removes_them_from_solo_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let crypto = dir.path().join("g.cryptomatte.exr");
        write_crypto(&crypto, 4, 2, &[(1, 1.0), (2, 1.0)]);
        let source = dir.path().join("g.png");
        source_png(&source, 4, 2);
        let mut doc = CryDoc::new(vec![source], crypto).unwrap();
        doc.selected.extend([0, 1]);
        assert!(doc.make_group());
        let units = doc.units();
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].members, vec![0, 1]);
        doc.ungroup(0);
        assert_eq!(doc.units().len(), 2);
    }

    #[core::prelude::v1::test]
    fn black_white_export_writes_opaque_masks() {
        let dir = tempfile::tempdir().unwrap();
        let crypto = dir.path().join("m.cryptomatte.exr");
        write_crypto(&crypto, 6, 2, &[(1, 1.0), (2, 1.0)]);
        let source = dir.path().join("m.png");
        source_png(&source, 6, 2);
        let meta = inspect_cryptomatte(&crypto).unwrap();
        let decoded = decode_frame(&source, &crypto, &meta).unwrap();
        let job = CryJob {
            pairs: vec![(source.clone(), crypto.clone())],
            meta,
            layers: vec![CryLayerMeta { name: "a".into(), hash: 1 }, CryLayerMeta { name: "b".into(), hash: 2 }],
            groups: Vec::new(),
            visible: vec![true, true],
            multiply: true,
            format: CryFormat::Matte,
            scope: CryScope::Current,
            output: dir.path().join("out.png"),
            split_mattes: false,
            current: 0,
        };
        let units = job_units(&job);
        let mut image = RgbaImage::new(6, 2);
        let mut coverage = vec![0.0f32; 12];
        for unit in &units {
            let merged = decoded.layers_coverage(&unit.members);
            let merged = resample_mask(&merged, decoded.mask_width, decoded.mask_height, 6, 2);
            for (slot, value) in coverage.iter_mut().zip(merged) { *slot = (*slot + value).min(1.0); }
        }
        for (index, alpha) in coverage.iter().enumerate() {
            let value = (alpha * 255.0) as u8;
            image.put_pixel(index as u32 % 6, index as u32 / 6, Rgba([value, value, value, 255]));
        }
        assert_eq!(image.get_pixel(0, 0)[0], 255);
        assert_eq!(image.get_pixel(5, 0)[0], 255);
        assert_eq!(image.get_pixel(5, 0)[3], 255);
    }

    #[core::prelude::v1::test]
    fn export_paths_write_grouped_psd_exr_and_matte() {
        let dir = tempfile::tempdir().unwrap();
        let crypto = dir.path().join("shot.cryptomatte.exr");
        write_crypto(&crypto, 8, 4, &[(0x1111_1111, 1.0), (0x2222_2222, 1.0)]);
        let source = dir.path().join("shot.png");
        source_png(&source, 8, 4);
        let mut doc = CryDoc::new(vec![source.clone()], crypto.clone()).unwrap();
        doc.selected.extend([0, 1]);
        assert!(doc.make_group());
        let job = |format: CryFormat, output: PathBuf| CryJob {
            pairs: doc.pairs.clone(), meta: doc.meta.clone(), layers: doc.meta.layers.clone(),
            groups: doc.groups.clone(), visible: doc.layers.iter().map(|layer| layer.visible).collect(),
            multiply: true, format, scope: CryScope::Current, output, split_mattes: false, current: 0,
        };

        let psd_path = dir.path().join("out.psd");
        let mut psd_job = job(CryFormat::Psd, psd_path.clone());
        psd_job.format = CryFormat::Psd;
        let (tx, _rx) = mpsc::channel();
        run_export(psd_job, Arc::new(AtomicBool::new(false)), tx).unwrap();
        let stack = serpent_thumb::psd::decode_layers_file(&psd_path).unwrap();
        assert!(stack.layers.iter().any(|layer| layer.is_group));
        assert!(stack.layers.iter().any(|layer| layer.name == "原始图像"));

        let exr_path = dir.path().join("out.exr");
        let (tx, _rx) = mpsc::channel();
        run_export(job(CryFormat::Exr, exr_path.clone()), Arc::new(AtomicBool::new(false)), tx).unwrap();
        let exr_meta = MetaData::read_from_file(&exr_path, false).unwrap();
        assert_eq!(exr_meta.headers[0].layer_size, Vec2(8, 4));

        let matte_path = dir.path().join("out.png");
        let (tx, _rx) = mpsc::channel();
        run_export(job(CryFormat::Matte, matte_path.clone()), Arc::new(AtomicBool::new(false)), tx).unwrap();
        let matte = image::open(&matte_path).unwrap().into_rgba8();
        assert_eq!(matte.dimensions(), (8, 4));
        assert_eq!(matte.get_pixel(0, 0)[3], 255);
    }

    #[core::prelude::v1::test]
    fn manifest_preview_paints_each_object_with_its_own_color() {
        let dir = tempfile::tempdir().unwrap();
        let crypto = dir.path().join("color.cryptomatte.exr");
        write_crypto(&crypto, 8, 4, &[(0x98a93cb1, 1.0), (0xcddbfe07, 1.0)]);
        let image = manifest_preview(&crypto, 64).unwrap().to_rgba8();
        assert_eq!(image.dimensions(), (8, 4));
        // 左半 box、右半 ball：两种颜色且完全不透明。
        let left = image.get_pixel(1, 1).0;
        let right = image.get_pixel(6, 1).0;
        assert_eq!(left[3], 255);
        assert_eq!(right[3], 255);
        assert_ne!(left[..3], right[..3], "不同对象必须用不同颜色");

        // 没有 manifest 的普通 EXR 不能被当成 Cryptomatte。
        let plain = dir.path().join("plain.exr");
        let channels: SmallVec<[AnyChannel<FlatSamples>; 4]> = SmallVec::from_vec(vec![
            AnyChannel::new("R", FlatSamples::F32(vec![0.2; 8])),
            AnyChannel::new("G", FlatSamples::F32(vec![0.2; 8])),
            AnyChannel::new("B", FlatSamples::F32(vec![0.2; 8])),
        ]);
        let layer = Layer::new((4, 2), LayerAttributes::named("plain"), Encoding::default(), AnyChannels::sort(channels));
        Image::from_layer(layer).write().to_file(&plain).unwrap();
        assert!(!has_manifest(&plain));
        assert!(manifest_preview(&plain, 64).is_none());
    }

    #[core::prelude::v1::test]
    fn color_accumulator_leaves_uncovered_pixels_transparent() {
        let mut accum = ColorAcc::new(2, 1, 64);
        accum.add(0, 0, [0.9, 0.2, 0.1], 1.0);
        let image = accum.finish();
        assert_eq!(image.dimensions(), (2, 1));
        assert_eq!(image.get_pixel(0, 0)[3], 255);
        assert_eq!(image.get_pixel(1, 0)[3], 0, "没有对象的格子必须透明");
    }

    /// 合成素材的视觉探针：`cargo test -p cubby-gpui synthetic_color_preview_probe -- --ignored --nocapture`
    ///
    /// 不依赖用户的真实文件，用来确认「多个对象 → 多种颜色、背景透明」这条渲染链。
    #[core::prelude::v1::test]
    #[ignore]
    fn synthetic_color_preview_probe() {
        let width = 480usize;
        let height = 270usize;
        let ids = [
            ("ring", 0x1111_1111u32),
            ("sphere", 0x2222_2222u32),
            ("floor", 0x3333_3333u32),
        ];
        let shapes = [(0.30f32, 0.45f32, 0.16f32), (0.62, 0.55, 0.20), (0.50, 0.92, 0.42)];
        let mut r = vec![0.0f32; width * height];
        let mut g = vec![0.0f32; width * height];
        for y in 0..height {
            for x in 0..width {
                let fx = x as f32 / width as f32;
                let fy = y as f32 / height as f32;
                let mut best = (0.0f32, 0usize);
                for (index, (cx, cy, radius)) in shapes.iter().enumerate() {
                    let d = (((fx - cx) / radius).powi(2) + ((fy - cy) / radius).powi(2)).sqrt();
                    // 边缘做 1~0 的过渡，模拟真实覆盖率（抗锯齿）。
                    let coverage = ((1.0 - d) * 14.0).clamp(0.0, 1.0);
                    if coverage > best.0 { best = (coverage, index); }
                }
                if best.0 > 0.0 {
                    let pixel = y * width + x;
                    r[pixel] = f32::from_bits(ids[best.1].1);
                    g[pixel] = best.0;
                }
            }
        }
        let mut attrs = LayerAttributes::named("probe");
        attrs.other.insert(Text::new_or_panic("cryptomatte/probe/name"), AttributeValue::Text(Text::new_or_panic("CryptoObject")));
        let manifest = format!(
            r#"{{"{}":"{:08x}","{}":"{:08x}","{}":"{:08x}"}}"#,
            ids[0].0, ids[0].1, ids[1].0, ids[1].1, ids[2].0, ids[2].1
        );
        attrs.other.insert(Text::new_or_panic("cryptomatte/probe/manifest"), AttributeValue::Text(Text::new_or_panic(manifest)));
        let channels: SmallVec<[AnyChannel<FlatSamples>; 4]> = SmallVec::from_vec(vec![
            AnyChannel::new("CryptoObject00.R", FlatSamples::F32(r)),
            AnyChannel::new("CryptoObject00.G", FlatSamples::F32(g)),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let crypto = dir.path().join("synthetic.cryptomatte.exr");
        Image::from_layer(Layer::new((width, height), attrs, Encoding::default(), AnyChannels::sort(channels)))
            .write().to_file(&crypto).unwrap();

        let image = manifest_preview(&crypto, 320).unwrap().to_rgba8();
        assert_eq!(image.dimensions(), (320, 180));
        assert_eq!(image.get_pixel(0, 0)[3], 0, "背景必须透明");
        let mut colors = HashSet::new();
        let mut opaque = 0usize;
        for pixel in image.pixels() {
            if pixel[3] == 255 {
                opaque += 1;
                colors.insert([pixel[0] / 24, pixel[1] / 24, pixel[2] / 24]);
            }
        }
        println!("预览 {}x{}，不透明像素 {opaque}，量化颜色 {} 种", image.width(), image.height(), colors.len());
        assert!(opaque > image.width() as usize * image.height() as usize / 4);
        assert!(colors.len() >= 3, "每个对象应当各有颜色：{colors:?}");

        let output = PathBuf::from("../../build-logs/cry-probe");
        std::fs::create_dir_all(&output).unwrap();
        image.save(output.join("synthetic-color-preview.png")).unwrap();
        // 同一份 EXR 留给发布版做 `--media-check`（查看器链路）验证。
        std::fs::copy(&crypto, output.join("synthetic.cryptomatte.exr")).unwrap();
        println!("探针输出：{}", output.display());
    }

    #[core::prelude::v1::test]
    fn viewer_shows_cryptomatte_as_color_preview_without_exposure() {
        let dir = tempfile::tempdir().unwrap();
        let crypto = dir.path().join("view.cryptomatte.exr");
        write_crypto(&crypto, 8, 4, &[(0x98a93cb1, 1.0), (0xcddbfe07, 1.0)]);
        let clip = crate::preview::decode(&crypto, &AtomicBool::new(false)).unwrap();
        assert!(clip.description.contains("Cryptomatte"), "{}", clip.description);
        // ID 图没有「线性颜色」，不该出现曝光滑块。
        assert!(clip.hdr.is_none());
        assert_eq!(clip.frames[0].dimensions(), (8, 4));
        assert_eq!(clip.frames[0].get_pixel(0, 0)[3], 255);
    }

    /// 手动验收真实素材：设置 `CUBBY_CRY_SAMPLE` 后运行
    /// `cargo test -p cubby-gpui real_cryptomatte_probe -- --ignored --nocapture`。
    #[core::prelude::v1::test]
    #[ignore]
    fn real_cryptomatte_probe() {
        let Ok(crypto) = std::env::var("CUBBY_CRY_SAMPLE") else { return };
        let crypto = PathBuf::from(crypto);
        let source = crypto.with_file_name(crypto.file_name().unwrap_or_default().to_string_lossy().replace(".cryptomatte.exr", ".png"));
        let meta = inspect_cryptomatte(&crypto).unwrap();
        println!("manifest {} 层 / {} ranks", meta.layers.len(), meta.rank_channels.len());
        assert!(meta.layers.len() >= 2);
        let decoded = decode_frame(&source, &crypto, &meta).unwrap();
        println!("source {}x{} / crypto {}x{}", decoded.source.width(), decoded.source.height(), decoded.mask_width, decoded.mask_height);
        let covered: usize = (0..decoded.layer_count)
            .map(|layer| decoded.layer_mask(layer).iter().filter(|value| **value > 0.01).count())
            .sum();
        println!("非零遮罩样本：{covered}");
        assert!(covered > 0);

        let output = PathBuf::from("../../build-logs/cry-probe");
        std::fs::create_dir_all(&output).unwrap();
        // 资源卡片 / 查看器实际会显示的那张彩色 ID 预览。
        let card = manifest_preview(&crypto, 640).unwrap();
        println!("彩色预览 {}x{}", card.width(), card.height());
        card.save(output.join("cryptomatte-preview.png")).unwrap();
        let mut doc = CryDoc::new(vec![source.clone()], crypto.clone()).unwrap();
        let preview = build_preview(&doc, &decoded);
        preview.save(output.join("preview.png")).unwrap();
        // 打组验证：前两层一组，其余各层分开，输出 PSD 后可用上方解析器复查。
        doc.selected.extend(0..doc.meta.layers.len().min(2));
        doc.make_group();
        let job = CryJob {
            pairs: doc.pairs.clone(), meta: doc.meta.clone(), layers: doc.meta.layers.clone(),
            groups: doc.groups.clone(), visible: doc.layers.iter().map(|layer| layer.visible).collect(),
            multiply: true, format: CryFormat::Psd, scope: CryScope::Current,
            output: output.join("probe.psd"), split_mattes: false, current: 0,
        };
        let (tx, _rx) = mpsc::channel();
        run_export(job, Arc::new(AtomicBool::new(false)), tx).unwrap();
        let stack = serpent_thumb::psd::decode_layers_file(&output.join("probe.psd")).unwrap();
        println!("PSD 图层 {} 个，组 {} 个", stack.layers.len(), stack.layers.iter().filter(|layer| layer.is_group).count());
        assert!(stack.layers.iter().any(|layer| layer.is_group));
        let visible = vec![true; stack.layers.len()];
        serpent_thumb::psd::composite_layers(&stack, &visible).save(output.join("probe-psd-composite.png")).unwrap();
        println!("探针输出：{}", output.display());
    }

    #[core::prelude::v1::test]
    fn sequence_export_plan_keeps_frame_numbers_and_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let pairs = (1..=3).map(|index| (
            dir.path().join(format!("beauty.{index:04}.png")),
            dir.path().join(format!("crypto.{index:04}.exr")),
        )).collect();
        let job = CryJob {
            pairs,
            meta: CryMeta { width: 8, height: 4, layers: vec![CryLayerMeta { name: "a".into(), hash: 1 }], rank_channels: vec![("a.R".into(), "a.G".into())], warning: None },
            layers: vec![CryLayerMeta { name: "a".into(), hash: 1 }],
            groups: Vec::new(),
            visible: vec![true],
            multiply: true,
            format: CryFormat::Exr,
            scope: CryScope::All,
            output: dir.path().join("result.exr"),
            split_mattes: false,
            current: 0,
        };
        let plan = plan_targets(&job).unwrap();
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[2].targets[0].path.file_name().unwrap().to_string_lossy(), "result_0003.exr");
        let mut current = job.clone();
        current.scope = CryScope::Current;
        current.current = 1;
        assert_eq!(plan_targets(&current).unwrap().len(), 1);
    }

    #[core::prelude::v1::test]
    fn sequence_pairs_by_frame_number() {
        let dir = tempfile::tempdir().unwrap();
        let mut sources = Vec::new();
        for index in [1, 2, 3] {
            let path = dir.path().join(format!("beauty.{index:04}.png"));
            std::fs::write(&path, b"x").unwrap();
            sources.push(path);
            std::fs::write(dir.path().join(format!("crypto.{index:04}.exr")), b"x").unwrap();
        }
        let (pairs, _) = pair_frames(&sources, &dir.path().join("crypto.0001.exr")).unwrap();
        assert_eq!(pairs.len(), 3);
        assert_eq!(pairs[2].1.file_name().unwrap().to_string_lossy(), "crypto.0003.exr", "pairs={pairs:?}");
    }
    #[core::prelude::v1::test]
    fn raster_masks_export_numbered_alpha_and_mattes() {
        let tmp=tempfile::tempdir().unwrap();
        let source=tmp.path().join("base.png");
        RgbaImage::from_pixel(2,1,Rgba([20,30,40,200])).save(&source).unwrap();
        let masks:Vec<_>=[(12,128),(13,255)].into_iter().map(|(i,a)| {
            let path=tmp.path().join(format!("mask_{i}.png"));
            RgbaImage::from_pixel(2,1,Rgba([a,a,a,255])).save(&path).unwrap();
            path
        }).collect();
        let (pairs,warning)=pair_inputs(&[source],&masks).unwrap();
        let doc=CryDoc::from_pairs(pairs,warning).unwrap();
        let mut job=CryJob {pairs:doc.pairs, layers:doc.meta.layers.clone(),meta:doc.meta, groups:vec![],visible:vec![true],
            multiply:true,format:CryFormat::Png,scope:CryScope::All,output:tmp.path().join("cut.png"),split_mattes:false,current:0};
        for format in [CryFormat::Png,CryFormat::Matte] {
            job.format=format;
            let plan=plan_targets(&job).unwrap();
            run_export(job.clone(),Arc::new(AtomicBool::new(false)),mpsc::channel().0).unwrap();
            for (i,p) in plan.iter().enumerate() {
                assert!(p.targets[0].path.ends_with(format!("cut_{:04}.png",i+12)));
                let pixel=image::open(&p.targets[0].path).unwrap().into_rgba8().get_pixel(0,0).0;
                if format==CryFormat::Png {assert_eq!(pixel,[20,30,40,[100,200][i]])}
                else {assert_eq!(pixel[0],[128,255][i])}
            }
        }
        assert!(pair_inputs(&["a12.png".into(),"a14.png".into()],&masks).is_err());
    }
}
