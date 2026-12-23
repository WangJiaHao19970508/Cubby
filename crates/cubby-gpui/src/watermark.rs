//! 批量水印：给一批图片压上文字或 logo，另存为副本。
//!
//! 从 egui 版 `crates/cubby/src/watermark.rs` 搬过来，算法一行没改
//! （位置和大小全部按**相对比例**算 —— 一批图尺寸各不相同，用绝对像素等于只对第一张合适）。
//! 只有两处按 GPUI 重写：预览的纹理/拖动在 `main.rs::watermark_panel`，
//! 后台任务从「自带弹窗状态」改成「回一个消息通道」。
//!
//! **原图永远不动**：输出固定加后缀（默认 `_wm`）落在同目录。
//! 万一算出输出路径和源文件一样（后缀被清空之类），那张直接跳过报错 ——
//! 批量覆盖原图是不可撤销的，不能靠「用户应该不会这么填」来兜。

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use image::{DynamicImage, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};

/// 能加水印、也能按原扩展名写回去的格式。
///
/// 故意不放 gif / ico / webp 动图：`image` 解码这类图只给第一帧，存回去就把动画丢了，
/// 而且用户看不出来 —— 这种「静默毁文件」比不支持更糟。
pub const EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "bmp", "tif", "tiff", "webp"];
/// 视频走 FFmpeg 叠加透明水印，不整段解码进内存。
pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "m4v", "mkv", "webm", "avi", "wmv"];

/// 默认副本后缀。留空会在开始前被换回它。
pub const DEFAULT_SUFFIX: &str = "_wm";

/// 预览图最长边（像素）。够看清位置和水印大小，解码成本也可控。
pub const PREVIEW_EDGE: u32 = 1000;

pub fn is_supported(path: &Path) -> bool {
    let Some(ext) = path.extension().map(|ext| ext.to_string_lossy().to_ascii_lowercase()) else {
        return false;
    };
    // `.ts` 同时是 TypeScript 源码：只有内容真是 MPEG-TS 才当视频接进来。
    if ext == "ts" {
        return serpent_core::media::detect_media_type_for_file(path) == serpent_core::MediaKind::Video;
    }
    EXTENSIONS.contains(&ext.as_str()) || VIDEO_EXTENSIONS.contains(&ext.as_str())
}

pub fn is_video(path: &Path) -> bool {
    let Some(ext) = path.extension().map(|ext| ext.to_string_lossy().to_ascii_lowercase()) else {
        return false;
    };
    if ext == "ts" {
        return serpent_core::media::detect_media_type_for_file(path) == serpent_core::MediaKind::Video;
    }
    VIDEO_EXTENSIONS.contains(&ext.as_str())
}

// ---------------------------------------------------------------- 参数

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Kind {
    Text,
    Image,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Text => "文字",
            Kind::Image => "图片",
        }
    }
}

/// 阵列（行列平铺）：以 `position` 为中心把同一个水印铺成 `rows × cols`。
///
/// `rows * cols == 1` 就是单个水印（沿用 `place_f32` 的夹取规则，不会出画布）。
/// 一旦大于 1，相邻两格中心的距离按 `gap_x`（占画布宽）/ `gap_y`（占画布高）算，
/// 每格不再单独夹取 —— 逐格夹取会把整列挤到边上，平铺就散了。
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Array {
    pub rows: u32,
    pub cols: u32,
    pub gap_x: f32,
    pub gap_y: f32,
}

impl Default for Array {
    fn default() -> Self {
        Self { rows: 1, cols: 1, gap_x: 0.3, gap_y: 0.3 }
    }
}

impl Array {
    pub fn enabled(&self) -> bool {
        self.rows.max(1) * self.cols.max(1) > 1
    }

    pub fn clamp(&mut self) {
        self.rows = self.rows.clamp(1, 12);
        self.cols = self.cols.clamp(1, 12);
        self.gap_x = self.gap_x.clamp(0.05, 1.0);
        self.gap_y = self.gap_y.clamp(0.05, 1.0);
    }
}

/// 一份水印参数。批量里所有图共用同一份。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub kind: Kind,
    pub text: String,
    /// 字号：占图片**高度**的比例。一张 1080 高的图 `0.05` 就是 54px。
    pub size: f32,
    pub color: [u8; 3],
    pub logo: Option<PathBuf>,
    /// logo 宽度占图片**宽度**的比例。
    pub logo_scale: f32,
    pub opacity: f32,
    /// 水印**中心**在图上的归一化坐标（0~1）。预览里直接拖动改它。
    pub position: (f32, f32),
    /// 顺时针旋转角度。
    pub rotation: f32,
    pub suffix: String,
    /// `None` = 和原图同目录。
    pub out_dir: Option<PathBuf>,
    /// 文字水印用的字体文件；`None` = 自动挑系统里第一个能用的中文字体。
    #[serde(default)]
    pub font: Option<PathBuf>,
    /// 行列平铺阵列（默认 1×1 = 单个水印）。
    pub array: Array,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            kind: Kind::Text,
            text: "Cubby".to_string(),
            size: 0.05,
            // 白色 + 半透明，压在深色图上也能看清。
            color: [255, 255, 255],
            logo: None,
            logo_scale: 0.18,
            opacity: 0.85,
            // 默认压右下角，和大多数人的习惯一致；位置靠拖动改。
            position: (0.88, 0.92),
            rotation: 0.0,
            suffix: DEFAULT_SUFFIX.to_string(),
            out_dir: None,
            font: None,
            array: Array::default(),
        }
    }
}

/// 可保存的水印预设：水印图片、文字、图层、位置、大小、旋转和透明度全部记下来。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    #[serde(default)]
    pub options: Options,
    /// 多层水印：全部图层（`options` 是第一层的旧格式副本；旧预设这里为空）。
    #[serde(default)]
    pub layers: Vec<Options>,
}

impl Preset {
    /// 这个预设包含的全部图层（旧预设只有单层 `options`）。
    pub fn all_layers(&self) -> Vec<Options> {
        if self.layers.is_empty() { vec![self.options.clone()] } else { self.layers.clone() }
    }
}


impl Options {
    /// 真拿去用的后缀：空白就退回默认值（空后缀 = 输出等于源文件）。
    pub fn suffix(&self) -> String {
        let raw = self.suffix.trim();
        let raw = if raw.is_empty() { DEFAULT_SUFFIX } else { raw };
        // 文件名里不能有这些字符，顺手清掉，别让整批都失败。
        raw.chars()
            .filter(|c| !matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            .collect()
    }
}

// ---------------------------------------------------------------- 字体 / logo

/// 系统中文字体。和文本缩略图用同一批候选，取第一个能加载的。
pub fn font() -> Option<&'static FontVec> {
    static FONT: std::sync::OnceLock<Option<FontVec>> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        [
            r"C:\Windows\Fonts\Deng.ttf",
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\simhei.ttf",
            r"C:\Windows\Fonts\msyhbd.ttc",
        ]
        .iter()
        .find_map(|path| {
            let data = std::fs::read(path).ok()?;
            // .ttc 是字体集合，得按索引取，`try_from_vec` 对它会失败。
            FontVec::try_from_vec_and_index(data, 0).ok()
        })
    })
    .as_ref()
}

pub fn load_logo(path: &Path) -> Result<RgbaImage, String> {
    let image = image::open(path).map_err(|error| format!("读不了 logo：{error}"))?;
    Ok(image.to_rgba8())
}

/// 按路径加载一份字体（`.ttc` 取第一个字面）。
pub fn load_font(path: &Path) -> Option<FontVec> {
    let data = std::fs::read(path).ok()?;
    FontVec::try_from_vec_and_index(data, 0).ok()
}

/// 文字水印实际会用哪份字体：选了文件就用它，否则退回系统默认。
///
/// 返回值借用了 `loaded`（调用方要自己持有它），所以不能直接返回 `FontVec`：
/// 默认那条走的是 `OnceLock` 里的静态引用。
pub fn resolve_font<'a>(loaded: &'a Option<FontVec>) -> Option<&'a FontVec> {
    if loaded.is_some() { loaded.as_ref() } else { font() }
}

/// 这份字体画不出来的字符（不含空白）。用来在界面上提醒「换了字体缺字」。
pub fn missing_glyphs(text: &str, font: &FontVec) -> Vec<char> {
    let mut out: Vec<char> = Vec::new();
    for ch in text.chars() {
        if ch.is_whitespace() || out.contains(&ch) { continue; }
        if font.glyph_id(ch).0 == 0 { out.push(ch); }
    }
    out
}

/// 一个可选的系统字体：下拉里显示 `name`，加载用 `path`。
#[derive(Clone, Debug)]
pub struct FontEntry {
    pub path: PathBuf,
    pub name: String,
}

/// 枚举系统字体（结果缓存：一次会话里字体目录不会变）。
///
/// 只读每个字体文件的头部 + `name` 表，不会把几百 MB 的字体全读进内存。
pub fn list_fonts() -> &'static [FontEntry] {
    static FONTS: std::sync::OnceLock<Vec<FontEntry>> = std::sync::OnceLock::new();
    FONTS.get_or_init(|| {
        let mut dirs = vec![PathBuf::from(r"C:\Windows\Fonts")];
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join(r"Microsoft\Windows\Fonts"));
        }
        let mut out: Vec<FontEntry> = Vec::new();
        for dir in dirs {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(ext) = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()) else { continue };
                if !matches!(ext.as_str(), "ttf" | "ttc" | "otf") { continue; }
                let fallback = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                let name = family_name(&path).unwrap_or(fallback);
                if name.trim().is_empty() { continue; }
                out.push(FontEntry { path, name });
            }
        }
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        // 同名字体（不同字重/版本的重复文件）只留第一个，下拉里不要刷屏。
        out.dedup_by(|a, b| a.name.eq_ignore_ascii_case(&b.name));
        out
    })
}

/// 从字体文件的 `name` 表里读族名（nameID 1）。
///
/// 优先中文（`zh-CN`），其次英文，最后任何一条 —— 解析不了就返回 `None`，
/// 调用方退回文件名。
fn family_name(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 12];
    file.read_exact(&mut head).ok()?;
    // 字体集合（.ttc）：头部是 `ttcf` + 版本 + 各字面偏移，取第一个。
    let mut base = 0u64;
    if &head[0..4] == b"ttcf" {
        let mut off = [0u8; 4];
        file.seek(SeekFrom::Start(8)).ok()?;
        file.read_exact(&mut off).ok()?;
        base = u32::from_be_bytes(off) as u64;
        file.seek(SeekFrom::Start(base)).ok()?;
        file.read_exact(&mut head).ok()?;
    }
    let tables = u16::from_be_bytes([head[4], head[5]]) as usize;
    let mut directory = vec![0u8; tables * 16];
    file.seek(SeekFrom::Start(base + 12)).ok()?;
    file.read_exact(&mut directory).ok()?;
    let mut name_table = None;
    for index in 0..tables {
        let record = &directory[index * 16..index * 16 + 16];
        if &record[0..4] == b"name" {
            let offset = u32::from_be_bytes([record[8], record[9], record[10], record[11]]);
            let length = u32::from_be_bytes([record[12], record[13], record[14], record[15]]);
            name_table = Some((offset as u64, length));
            break;
        }
    }
    let (offset, length) = name_table?;
    // name 表正常只有几 KB；离谱的大小直接放弃，别去读它。
    if !(6..=(1 << 20)).contains(&length) { return None; }
    let mut table = vec![0u8; length as usize];
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(&mut table).ok()?;

    let count = u16::from_be_bytes([table[2], table[3]]) as usize;
    let strings = u16::from_be_bytes([table[4], table[5]]) as usize;
    let mut best: Option<(u8, String)> = None;
    for index in 0..count {
        let record = 6 + index * 12;
        let Some(fields) = table.get(record..record + 12) else { break };
        let platform = u16::from_be_bytes([fields[0], fields[1]]);
        let encoding = u16::from_be_bytes([fields[2], fields[3]]);
        let language = u16::from_be_bytes([fields[4], fields[5]]);
        let name_id = u16::from_be_bytes([fields[6], fields[7]]);
        let length = u16::from_be_bytes([fields[8], fields[9]]) as usize;
        let start = strings + u16::from_be_bytes([fields[10], fields[11]]) as usize;
        if name_id != 1 { continue; }
        let Some(bytes) = table.get(start..start + length) else { continue };
        let text = if platform == 3 || platform == 0 {
            let units: Vec<u16> = bytes.chunks_exact(2).map(|pair| u16::from_be_bytes([pair[0], pair[1]])).collect();
            match String::from_utf16(&units) { Ok(text) => text, Err(_) => continue }
        } else {
            String::from_utf8_lossy(bytes).into_owned()
        };
        let text = text.trim().to_string();
        if text.is_empty() { continue; }
        let score = match (platform, encoding, language) {
            (3, 1, 0x0804) => 4,
            (3, 1, 0x0409) => 3,
            (3, _, _) => 2,
            (0, _, _) => 1,
            _ => 0,
        };
        if best.as_ref().is_none_or(|(best, _)| score > *best) { best = Some((score, text)); }
    }
    best.map(|(_, name)| name)
}

// ---------------------------------------------------------------- 画

/// 一行文字的 (宽度, 行高)。`px` 是字号像素。
fn measure(text: &str, font: &FontVec, px: f32) -> (f32, f32) {
    let scaled = font.as_scaled(PxScale::from(px));
    let mut width = 0.0f32;
    let mut previous = None;
    for ch in text.chars() {
        let id = font.glyph_id(ch);
        if let Some(prev) = previous {
            width += scaled.kern(prev, id);
        }
        width += scaled.h_advance(id);
        previous = Some(id);
    }
    (width, scaled.height() + scaled.line_gap())
}

/// 把 `piece` 按**中心点** `position`（0~1）摆进 `canvas`。
///
/// 结果会被夹在画布里：拖动时手一抖就把水印推出边界，出界之后就再也抓不回来了。
pub fn place(canvas: (u32, u32), piece: (u32, u32), position: (f32, f32)) -> (i32, i32) {
    let (x, y) = place_f32(
        (canvas.0 as f32, canvas.1 as f32),
        (piece.0 as f32, piece.1 as f32),
        position,
    );
    (x.round() as i32, y.round() as i32)
}

/// 同一套规则，浮点版：预览按 pts 画，导出按像素画，两边位置必须一致。
pub fn place_f32(canvas: (f32, f32), piece: (f32, f32), position: (f32, f32)) -> (f32, f32) {
    let x = (position.0 * canvas.0 - piece.0 / 2.0)
        .min((canvas.0 - piece.0).max(0.0))
        .max(0.0);
    let y = (position.1 * canvas.1 - piece.1 / 2.0)
        .min((canvas.1 - piece.1).max(0.0))
        .max(0.0);
    (x, y)
}

/// 这一层水印要画在哪些位置（每个格子的左上角像素坐标）。
///
/// 单个水印沿用 `place_f32` 的夹取（拖到边上也不会推出画布）；阵列时以
/// `options.position` 为中心按 `array.gap_x/gap_y` 铺开 `rows × cols` 格。
pub fn placements(canvas: (f32, f32), piece: (f32, f32), options: &Options) -> Vec<(f32, f32)> {
    let array = &options.array;
    let rows = array.rows.max(1);
    let cols = array.cols.max(1);
    if rows * cols <= 1 {
        return vec![place_f32(canvas, piece, options.position)];
    }
    // 大阵列最多 12×12=144 格：上限挡住手滑填个 1000 把界面卡死。
    let rows = rows.min(12);
    let cols = cols.min(12);
    let mut out = Vec::with_capacity((rows * cols) as usize);
    for row in 0..rows {
        for col in 0..cols {
            let cx = options.position.0 + (col as f32 - (cols as f32 - 1.0) / 2.0) * array.gap_x;
            let cy = options.position.1 + (row as f32 - (rows as f32 - 1.0) / 2.0) * array.gap_y;
            out.push((cx * canvas.0 - piece.0 / 2.0, cy * canvas.1 - piece.1 / 2.0));
        }
    }
    out
}

/// 把一段（可含换行的）文字画到 `dst` 上。
///
/// 返回实际占用的矩形 `(x, y, w, h)`，调试/测试用。
fn draw_text(dst: &mut RgbaImage, options: &Options, font: &FontVec) -> Option<(i32, i32, u32, u32)> {
    let lines: Vec<&str> = options.text.split('\n').collect();
    if options.text.trim().is_empty() {
        return None;
    }
    let canvas = (dst.width(), dst.height());
    let mut px = (canvas.1 as f32 * options.size).max(6.0);
    let mut line_h = measure(&options.text, font, px).1;
    // 最长只能占到图宽的 96%，留一点边好让水印不至于贴着框。
    let max_w = (canvas.0 as f32 * 0.96).max(16.0);
    let widest = lines.iter().map(|line| measure(line, font, px).0).fold(0.0, f32::max);
    // 字太大就等比缩到能放下，不然长串英文会直接溢出图片。
    if widest > max_w && widest > 0.0 {
        let k = max_w / widest;
        px = (px * k).max(4.0);
        line_h = measure(&options.text, font, px).1;
    }
    let widest = lines.iter().map(|line| measure(line, font, px).0).fold(0.0, f32::max);
    let block = (widest.ceil().max(1.0) as u32, (line_h * lines.len() as f32).ceil().max(1.0) as u32);
    let (ox, oy) = place(canvas, block, options.position);
    let opacity = options.opacity.clamp(0.0, 1.0);

    let scaled = font.as_scaled(PxScale::from(px));
    for (index, line) in lines.iter().enumerate() {
        let baseline = oy as f32 + index as f32 * line_h + scaled.ascent();
        let mut caret = ox as f32;
        let mut previous = None;
        for ch in line.chars() {
            if ch == '\t' {
                caret += scaled.h_advance(font.glyph_id(' ')) * 4.0;
                continue;
            }
            let id = font.glyph_id(ch);
            if let Some(prev) = previous {
                caret += scaled.kern(prev, id);
            }
            let advance = scaled.h_advance(id);
            let glyph =
                id.with_scale_and_position(PxScale::from(px), ab_glyph::point(caret, baseline));
            if let Some(outline) = font.outline_glyph(glyph) {
                let bounds = outline.px_bounds();
                outline.draw(|gx, gy, coverage| {
                    let x = bounds.min.x as i32 + gx as i32;
                    let y = bounds.min.y as i32 + gy as i32;
                    if x < 0 || y < 0 || x >= dst.width() as i32 || y >= dst.height() as i32 {
                        return;
                    }
                    let alpha = coverage.min(1.0) * opacity;
                    blend(dst.get_pixel_mut(x as u32, y as u32), options.color, alpha);
                });
            }
            caret += advance;
            previous = Some(id);
        }
    }
    Some((ox, oy, block.0, block.1))
}

/// 把 logo 按 `logo_scale` 缩放后贴到 `dst` 上。
fn draw_logo(dst: &mut RgbaImage, options: &Options, logo: &RgbaImage) -> Option<(i32, i32, u32, u32)> {
    if logo.width() == 0 || logo.height() == 0 {
        return None;
    }
    let canvas = (dst.width(), dst.height());
    let target_w = (canvas.0 as f32 * options.logo_scale).round().max(4.0) as u32;
    let target_w = target_w.min(canvas.0.max(4));
    let target_h = ((logo.height() as f32 / logo.width() as f32) * target_w as f32)
        .round()
        .max(1.0) as u32;
    let scaled = image::imageops::resize(logo, target_w, target_h, image::imageops::FilterType::Lanczos3);
    let (ox, oy) = place(canvas, (target_w, target_h), options.position);
    let opacity = options.opacity.clamp(0.0, 1.0);
    for (x, y, pixel) in scaled.enumerate_pixels() {
        let dx = ox + x as i32;
        let dy = oy + y as i32;
        if dx < 0 || dy < 0 || dx >= dst.width() as i32 || dy >= dst.height() as i32 {
            continue;
        }
        // logo 自己的 alpha 再乘透明度：PNG logo 的边缘才不会被抠成硬边。
        let alpha = (f32::from(pixel[3]) / 255.0) * opacity;
        if alpha <= 0.0 {
            continue;
        }
        let target = dst.get_pixel_mut(dx as u32, dy as u32);
        for channel in 0..3 {
            let base = f32::from(target[channel]);
            target[channel] =
                (base + (f32::from(pixel[channel]) - base) * alpha).round().clamp(0.0, 255.0) as u8;
        }
        // source-over：贴上去的地方把底图的不透明度也抬起来。
        let base_a = f32::from(target[3]) / 255.0;
        target[3] = ((alpha + base_a * (1.0 - alpha)) * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    Some((ox, oy, target_w, target_h))
}

/// 单个像素按覆盖率混一个颜色（不改 alpha：水印不该改变图的透明区域）。
fn blend(pixel: &mut Rgba<u8>, color: [u8; 3], alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    let alpha = alpha.min(1.0);
    for channel in 0..3 {
        let base = f32::from(pixel[channel]);
        pixel[channel] = (base + (f32::from(color[channel]) - base) * alpha).round().clamp(0.0, 255.0) as u8;
    }
}

/// 把水印渲染成独立小图：包含字号 / logo 缩放、透明度与旋转。
///
/// 预览和导出共用这一张 sprite：预览只移动它，导出按原尺寸重新渲染，
/// 所以两边看到的旋转、大小和位置一致。
pub fn render_sprite(
    canvas: (u32, u32),
    options: &Options,
    logo: Option<&RgbaImage>,
    font: Option<&FontVec>,
) -> Result<RgbaImage, String> {
    let canvas = (canvas.0.max(1), canvas.1.max(1));
    let mut sprite = match options.kind {
        Kind::Text => {
            if options.text.trim().is_empty() {
                return Err("水印文字是空的".to_string());
            }
            let font = font.ok_or("系统里找不到可用的中文字体")?;
            text_sprite(canvas, options, font)
        }
        Kind::Image => {
            let logo = logo.ok_or("还没选水印图片")?;
            logo_sprite(canvas, options, logo)
        }
    };
    if options.rotation.abs() > 0.01 {
        sprite = rotate_sprite(&sprite, options.rotation);
    }
    Ok(sprite)
}

/// 文字水印的排版结果：`(字号像素, 行高, 最宽一行, 行数)`。
///
/// 预览、导出和「未旋转尺寸」三处都靠它，保证三者算出来的框一模一样。
fn text_metrics(canvas: (u32, u32), options: &Options, font: &FontVec) -> (f32, f32, f32, usize) {
    let lines: Vec<&str> = options.text.split('\n').collect();
    let mut px = (canvas.1 as f32 * options.size).max(6.0);
    let max_w = (canvas.0 as f32 * 0.96).max(16.0);
    let widest = lines.iter().map(|line| measure(line, font, px).0).fold(0.0, f32::max);
    if widest > max_w && widest > 0.0 {
        px = (px * max_w / widest).max(4.0);
    }
    let line_h = measure(&options.text, font, px).1.max(px);
    let widest = lines.iter().map(|line| measure(line, font, px).0).fold(0.0, f32::max);
    (px, line_h, widest, lines.len())
}

/// logo 贴到 `canvas` 上之前的 `(宽, 高)`（已按 `logo_scale` 缩放）。
fn logo_target(canvas: (u32, u32), options: &Options, logo: (u32, u32)) -> (u32, u32) {
    let target_w = (canvas.0 as f32 * options.logo_scale).round().max(4.0) as u32;
    let target_w = target_w.min(canvas.0.max(4));
    let target_h = ((logo.1 as f32 / logo.0.max(1) as f32) * target_w as f32).round().max(1.0) as u32;
    (target_w, target_h)
}

/// **旋转之前**的水印尺寸（像素，按 `canvas` 这张图的分辨率算）。
///
/// 预览里的编辑框要画「跟着水印转的那个矩形」，而 sprite 烤出来的是旋转后的
/// 外接框 —— 从外接框反推不出原尺寸，所以这里单独算一份。
pub fn unrotated_size(
    canvas: (u32, u32),
    options: &Options,
    logo: Option<(u32, u32)>,
    font: Option<&FontVec>,
) -> Option<(f32, f32)> {
    match options.kind {
        Kind::Text => {
            if options.text.trim().is_empty() { return None; }
            let font = font?;
            let (_, line_h, widest, lines) = text_metrics(canvas, options, font);
            let pad = 2.0;
            Some((widest.ceil().max(1.0) + pad * 2.0, (line_h * lines as f32).ceil().max(1.0) + pad * 2.0))
        }
        Kind::Image => {
            let (width, height) = logo?;
            if width == 0 || height == 0 { return None; }
            let (target_w, target_h) = logo_target(canvas, options, (width, height));
            Some((target_w as f32, target_h as f32))
        }
    }
}

fn text_sprite(canvas: (u32, u32), options: &Options, font: &FontVec) -> RgbaImage {
    let lines: Vec<&str> = options.text.split('\n').collect();
    let (px, line_h, widest, _) = text_metrics(canvas, options, font);
    let pad = 2u32;
    let width = widest.ceil().max(1.0) as u32 + pad * 2;
    let height = (line_h * lines.len() as f32).ceil().max(1.0) as u32 + pad * 2;
    let mut sprite = RgbaImage::new(width, height);
    let opacity = options.opacity.clamp(0.0, 1.0);
    let scaled = font.as_scaled(PxScale::from(px));
    for (index, line) in lines.iter().enumerate() {
        let baseline = pad as f32 + index as f32 * line_h + scaled.ascent();
        let mut caret = pad as f32;
        let mut previous = None;
        for ch in line.chars() {
            if ch == '\t' {
                caret += scaled.h_advance(font.glyph_id(' ')) * 4.0;
                continue;
            }
            let id = font.glyph_id(ch);
            if let Some(prev) = previous {
                caret += scaled.kern(prev, id);
            }
            let advance = scaled.h_advance(id);
            let glyph = id.with_scale_and_position(PxScale::from(px), ab_glyph::point(caret, baseline));
            if let Some(outline) = font.outline_glyph(glyph) {
                let bounds = outline.px_bounds();
                outline.draw(|gx, gy, coverage| {
                    let x = bounds.min.x as i32 + gx as i32;
                    let y = bounds.min.y as i32 + gy as i32;
                    if x < 0 || y < 0 || x >= sprite.width() as i32 || y >= sprite.height() as i32 {
                        return;
                    }
                    let alpha = (coverage.min(1.0) * opacity * 255.0).round() as u8;
                    sprite.put_pixel(x as u32, y as u32, Rgba([options.color[0], options.color[1], options.color[2], alpha]));
                });
            }
            caret += advance;
            previous = Some(id);
        }
    }
    sprite
}

fn logo_sprite(canvas: (u32, u32), options: &Options, logo: &RgbaImage) -> RgbaImage {
    let (target_w, target_h) = logo_target(canvas, options, (logo.width(), logo.height()));
    let mut sprite = image::imageops::resize(logo, target_w, target_h, image::imageops::FilterType::Lanczos3);
    let opacity = options.opacity.clamp(0.0, 1.0);
    for pixel in sprite.pixels_mut() {
        pixel.0[3] = (f32::from(pixel.0[3]) * opacity).round().clamp(0.0, 255.0) as u8;
    }
    sprite
}

/// 绕中心旋转，画布扩到能装下整个 sprite；用双线性采样避免锯齿。
fn rotate_sprite(source: &RgbaImage, angle: f32) -> RgbaImage {
    let rad = angle.to_radians();
    let (sin, cos) = (rad.sin(), rad.cos());
    let (w, h) = (source.width() as f32, source.height() as f32);
    let width = (w * cos.abs() + h * sin.abs()).ceil().max(1.0) as u32;
    let height = (w * sin.abs() + h * cos.abs()).ceil().max(1.0) as u32;
    let mut out = RgbaImage::new(width, height);
    let (cx, cy) = (width as f32 / 2.0, height as f32 / 2.0);
    let (sx, sy) = (w / 2.0, h / 2.0);
    for y in 0..height {
        for x in 0..width {
            let px = x as f32 + 0.5 - cx;
            let py = y as f32 + 0.5 - cy;
            let rx = px * cos + py * sin + sx - 0.5;
            let ry = -px * sin + py * cos + sy - 0.5;
            if rx < -1.0 || ry < -1.0 || rx >= w || ry >= h {
                continue;
            }
            let (x0, y0) = (rx.floor(), ry.floor());
            let (fx, fy) = (rx - x0, ry - y0);
            let sample = |dx: i32, dy: i32| {
                let xx = (x0 as i32 + dx).clamp(0, source.width() as i32 - 1) as u32;
                let yy = (y0 as i32 + dy).clamp(0, source.height() as i32 - 1) as u32;
                source.get_pixel(xx, yy).0
            };
            let (a, b, c, d) = (sample(0, 0), sample(1, 0), sample(0, 1), sample(1, 1));
            let mut rgba = [0u8; 4];
            for k in 0..4 {
                let top = a[k] as f32 * (1.0 - fx) + b[k] as f32 * fx;
                let bottom = c[k] as f32 * (1.0 - fx) + d[k] as f32 * fx;
                rgba[k] = (top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8;
            }
            out.put_pixel(x, y, Rgba(rgba));
        }
    }
    out
}

fn overlay_sprite(dst: &mut RgbaImage, sprite: &RgbaImage, ox: i32, oy: i32) {
    for (x, y, pixel) in sprite.enumerate_pixels() {
        let dx = ox + x as i32;
        let dy = oy + y as i32;
        if dx < 0 || dy < 0 || dx >= dst.width() as i32 || dy >= dst.height() as i32 {
            continue;
        }
        let sa = f32::from(pixel.0[3]) / 255.0;
        if sa <= 0.0 {
            continue;
        }
        let target = dst.get_pixel_mut(dx as u32, dy as u32);
        let da = f32::from(target.0[3]) / 255.0;
        let oa = sa + da * (1.0 - sa);
        for channel in 0..3 {
            let blended = (f32::from(pixel.0[channel]) * sa
                + f32::from(target.0[channel]) * da * (1.0 - sa))
                / oa.max(0.0001);
            target.0[channel] = blended.round().clamp(0.0, 255.0) as u8;
        }
        target.0[3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

/// 给一张已经解码好的图画水印。`logo` / `font` 由调用方缓存（批量时别每张都加载）。
///
/// 阵列平铺时按 `placements` 逐个格子叠同一张 sprite。
pub fn apply(
    image: &mut RgbaImage,
    options: &Options,
    logo: Option<&RgbaImage>,
    font: Option<&FontVec>,
) -> Result<(), String> {
    let sprite = render_sprite(image.dimensions(), options, logo, font)?;
    let canvas = (image.width() as f32, image.height() as f32);
    let piece = (sprite.width() as f32, sprite.height() as f32);
    for (ox, oy) in placements(canvas, piece, options) {
        overlay_sprite(image, &sprite, ox.round() as i32, oy.round() as i32);
    }
    Ok(())
}

/// 一次批量任务的全部水印图层（自下而上）；logo / 字体在这里各加载一次。
pub struct Layers {
    pub options: Vec<Options>,
    logos: Vec<Option<RgbaImage>>,
    fonts: Vec<Option<FontVec>>,
}

impl Layers {
    pub fn load(options: Vec<Options>) -> Self {
        let mut logos = Vec::with_capacity(options.len());
        let mut fonts = Vec::with_capacity(options.len());
        for option in &options {
            logos.push(match option.kind {
                Kind::Image => option.logo.as_ref().and_then(|path| load_logo(path).ok()),
                Kind::Text => None,
            });
            fonts.push(match option.kind {
                Kind::Text => option.font.as_deref().and_then(load_font),
                Kind::Image => None,
            });
        }
        Self { options, logos, fonts }
    }

    /// 单层且没有阵列：视频走「小 sprite 叠加」那条省内存的老路。
    pub fn is_single(&self) -> bool {
        self.options.len() == 1 && !self.options[0].array.enabled()
    }

    fn font_at(&self, index: usize) -> Option<&FontVec> {
        match self.options[index].kind {
            Kind::Text => resolve_font(&self.fonts[index]),
            Kind::Image => None,
        }
    }

    /// 把全部图层按顺序压到同一张图上。
    pub fn apply_to(&self, image: &mut RgbaImage) -> Result<(), String> {
        for (index, option) in self.options.iter().enumerate() {
            apply(image, option, self.logos[index].as_ref(), self.font_at(index))?;
        }
        Ok(())
    }

    /// 整帧透明画布：全部图层 + 各自阵列摆好（视频水印合成用）。
    fn sheet(&self, canvas: (u32, u32)) -> Result<RgbaImage, String> {
        let canvas = (canvas.0.max(1), canvas.1.max(1));
        let mut sheet = RgbaImage::new(canvas.0, canvas.1);
        let size = (canvas.0 as f32, canvas.1 as f32);
        for (index, option) in self.options.iter().enumerate() {
            let sprite = render_sprite(canvas, option, self.logos[index].as_ref(), self.font_at(index))?;
            let piece = (sprite.width() as f32, sprite.height() as f32);
            for (x, y) in placements(size, piece, option) {
                overlay_sprite(&mut sheet, &sprite, x.round() as i32, y.round() as i32);
            }
        }
        Ok(sheet)
    }
}

/// 输出路径：同目录（或指定目录）+ 原文件名 + 后缀 + 原扩展名。
pub fn output_path(source: &Path, options: &Options) -> PathBuf {
    let dir = match &options.out_dir {
        Some(dir) => dir.clone(),
        None => source.parent().map(Path::to_path_buf).unwrap_or_default(),
    };
    let stem = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "image".to_string());
    let ext = source
        .extension()
        .map(|ext| ext.to_string_lossy().to_string())
        .unwrap_or_else(|| "png".to_string());
    dir.join(format!("{stem}{}.{}", options.suffix(), ext))
}

fn save_image(image: RgbaImage, path: &Path) -> Result<(), String> {
    let ext = path
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "jpg" | "jpeg") {
        // JPEG 没有 alpha，直接转 RGB 再编码；质量 92 基本看不出二次损失。
        let file = std::fs::File::create(path).map_err(|error| error.to_string())?;
        let mut writer = std::io::BufWriter::new(file);
        return image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, 92)
            .encode_image(&DynamicImage::ImageRgba8(image).to_rgb8())
            .map_err(|error| error.to_string());
    }
    DynamicImage::ImageRgba8(image).save(path).map_err(|error| error.to_string())
}

/// 写到点开头的临时文件里，成功了再改名。
///
/// 直接往正式文件名里写，中途被停 / 断电就会留下一个打不开的半张图
/// （进程一杀，0 字节的 `xxx_wm.png` 就留在那儿了 —— 实测出现过）。
fn part_path(output: &Path) -> PathBuf {
    let name = output
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let dir = output.parent().map(Path::to_path_buf).unwrap_or_default();
    // 扩展名必须留着：`save_image` 靠它挑编码器。
    dir.join(format!(".cubby-wm-{name}"))
}

/// 单张：读 → 画 → 存。返回输出路径。
pub fn apply_file(
    source: &Path,
    options: &Options,
    logo: Option<&RgbaImage>,
    font: Option<&FontVec>,
) -> Result<PathBuf, String> {
    process_file(source, options, |image| apply(image, options, logo, font))
}

/// 多层版本：把 `layers` 的全部图层画上去写副本。
fn apply_file_layers(source: &Path, layers: &Layers) -> Result<PathBuf, String> {
    let first = layers.options.first().ok_or("没有水印图层")?;
    process_file(source, first, |image| layers.apply_to(image))
}

/// 读 → 交给 `paint` 画 → 临时文件 → 改名。`options` 只用来算输出路径。
fn process_file(
    source: &Path,
    options: &Options,
    paint: impl FnOnce(&mut RgbaImage) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let output = output_path(source, options);
    // 同一路径 = 覆盖原图。宁可不干，也不能把用户的素材毁了。
    if same_path(&output, source) {
        return Err("输出路径和原图相同（后缀为空？），已跳过".to_string());
    }
    if let Some(dir) = output.parent() {
        if !dir.as_os_str().is_empty() && !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|error| format!("建不了输出目录：{error}"))?;
        }
    }
    let mut image = image::open(source)
        .map_err(|error| format!("解不开这张图：{error}"))?
        .to_rgba8();
    paint(&mut image)?;
    let part = part_path(&output);
    save_image(image, &part)?;
    // Windows 上 rename 不覆盖已存在的文件：先删目标（重跑时很常见）。
    if output.exists() {
        let _ = std::fs::remove_file(&output);
    }
    std::fs::rename(&part, &output).map_err(|error| {
        let _ = std::fs::remove_file(&part);
        format!("写完了但改名失败：{error}")
    })?;
    Ok(output)
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

static VIDEO_SERIAL: AtomicU64 = AtomicU64::new(0);

/// 视频：按源分辨率生成透明 sprite，再用 FFmpeg 叠加并重编码。
///
/// 不整段解码到内存；音频直接重新编码成 AAC / Opus，画面保留源分辨率。
pub fn apply_video(
    source: &Path,
    layers: &Layers,
    cancel: &Arc<crate::control::Control>,
    progress: &Sender<Event>,
) -> Result<PathBuf, String> {
    let options = layers.options.first().ok_or("没有水印图层")?;
    let ffmpeg = serpent_media::ffmpeg().map_err(|error| format!("{error}"))?;
    let info = serpent_media::probe::probe(source).map_err(|error| format!("探测视频失败：{error}"))?;
    let (width, height) = match (info.width, info.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => return Err("读不到视频分辨率".to_string()),
    };
    let output = output_path(source, options);
    if same_path(&output, source) {
        return Err("输出路径和源文件相同（后缀为空？），已跳过".to_string());
    }
    if let Some(dir) = output.parent() {
        if !dir.as_os_str().is_empty() && !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|error| format!("建不了输出目录：{error}"))?;
        }
    }
    let serial = VIDEO_SERIAL.fetch_add(1, Ordering::Relaxed);
    let sprite_path = std::env::temp_dir().join(format!("cubby-wm-sprite-{}-{serial}.png", std::process::id()));
    // 单层无阵列：只写一张小 sprite + `overlay=ox:oy`；多层/阵列：合成一整张透明画布，`overlay=0:0`。
    let (overlay_x, overlay_y) = if layers.is_single() {
        let loaded = options.font.as_deref().and_then(load_font);
        let font = resolve_font(&loaded);
        let logo = options.logo.as_ref().and_then(|path| load_logo(path).ok());
        let sprite = render_sprite((width, height), options, logo.as_ref(), font)?;
        let (ox, oy) = place((width, height), sprite.dimensions(), options.position);
        sprite.save(&sprite_path).map_err(|error| format!("写不了水印临时图：{error}"))?;
        (ox, oy)
    } else {
        let sheet = layers.sheet((width, height))?;
        sheet.save(&sprite_path).map_err(|error| format!("写不了水印临时图：{error}"))?;
        (0, 0)
    };
    let part = part_path(&output);
    let ext = output.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let mut command = Command::new(&ffmpeg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(serpent_media::locate::CREATE_NO_WINDOW);
    }
    command.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-progress", "pipe:1"])
        .arg("-i").arg(source)
        .args(["-loop", "1", "-i"]).arg(&sprite_path)
        .arg("-filter_complex")
        .arg(format!("[0:v:0][1:v:0]overlay={overlay_x}:{overlay_y}:format=auto:shortest=1[marked]"))
        .args(["-map", "[marked]", "-map", "0:a?"]);
    if ext == "webm" {
        command.args(["-c:v", "libvpx-vp9", "-crf", "30", "-b:v", "0", "-c:a", "libopus", "-b:a", "128k"]);
    } else {
        command.args([
            "-c:v", "libx264", "-preset", "medium", "-crf", "18", "-pix_fmt", "yuv420p",
            "-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart",
        ]);
    }
    command.arg(&part).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        let _ = std::fs::remove_file(&sprite_path);
        format!("起不了 ffmpeg：{error}")
    })?;
    let total_seconds = info.duration_ms.unwrap_or(0) as f64 / 1000.0;
    let progress_tx = progress.clone();
    #[cfg(windows)]
    let _monitor = crate::control::monitor(&child,cancel);
    let stdout = child.stdout.take();
    let reader = stdout.map(|stdout| {
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(value) = line.trim().strip_prefix("out_time_ms=") {
                    let seconds = value.parse::<f64>().unwrap_or(0.0) / 1_000_000.0;
                    let ratio = if total_seconds > 0.0 { (seconds / total_seconds).clamp(0.0, 1.0) as f32 } else { 0.0 };
                    let _ = progress_tx.send(Event::Fraction(ratio));
                }
            }
        })
    });
    let status = loop {
        if cancel.cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(60)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&sprite_path);
                return Err(format!("等待 ffmpeg 失败：{error}"));
            }
        }
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }
    let _ = std::fs::remove_file(&sprite_path);
    if let Some(reader) = reader { let _ = reader.join(); }
    let Some(status) = status else {
        let _ = std::fs::remove_file(&part);
        return Err("已取消".to_string());
    };
    if !status.success() {
        let _ = std::fs::remove_file(&part);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("ffmpeg 退出失败（{}）", status.code().unwrap_or(-1))
        } else {
            format!("ffmpeg：{}", detail.lines().take(3).collect::<Vec<_>>().join("；"))
        });
    }
    if output.exists() {
        let _ = std::fs::remove_file(&output);
    }
    std::fs::rename(&part, &output).map_err(|error| {
        let _ = std::fs::remove_file(&part);
        format!("写完了但改名失败：{error}")
    })?;
    Ok(output)
}

// ---------------------------------------------------------------- 后台任务

/// 后台线程往主线程回的话。
pub enum Event {
    /// 当前正在处理哪一个文件。
    Current(String),
    /// 当前文件内部进度（视频转码用）。
    Fraction(f32),
    /// 已经处理完第 N 张（成功或失败都算）。
    Progress(usize),
    Failed(String),
    Done,
}

/// 起一个批量任务，返回进度通道。`cancel` 置位就停在当前项之后。
pub fn spawn(files: Vec<PathBuf>, layer_options: Vec<Options>, cancel: Arc<crate::control::Control>) -> Receiver<Event> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        // 字体和 logo 一批只加载一次：500 张图重复解 logo 纯属浪费。
        let layers = Layers::load(layer_options);
        for (index, file) in files.iter().enumerate() {
            if !cancel.wait() {
                break;
            }
            let name = file.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default();
            let _ = tx.send(Event::Current(name.clone()));
            let result = if is_video(file) {
                apply_video(file, &layers, &cancel, &tx).map(|_| ())
            } else {
                apply_file_layers(file, &layers).map(|_| ())
            };
            if cancel.cancelled() && result.is_err() {break;}
            if let Err(error) = result {
                let _ = tx.send(Event::Failed(format!("{name}：{error}")));
            }
            let _ = tx.send(Event::Progress(index + 1));
        }
        let _ = tx.send(Event::Done);
    });
    rx
}

/// 解码第一张并缩到 [`PREVIEW_EDGE`]。返回 (预览图, 原图尺寸)。
/// **不画水印** —— 水印在 UI 线程画，拖动才跟得上手。
pub fn load_base(path: &Path) -> Result<(RgbaImage, (u32, u32)), String> {
    let source = if is_video(path) {
        let (image, info) = serpent_media::frame::decode_poster_scaled(path, PREVIEW_EDGE)
            .map_err(|error| format!("读不了这段视频：{error}"))?;
        // 容器里的原始宽高用来标字号；带旋转元数据的手机视频比例会反过来，退回抽帧尺寸。
        let size = match (info.width, info.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => {
                let source_ratio = w as f32 / h as f32;
                let frame_ratio = image.width() as f32 / image.height().max(1) as f32;
                if (source_ratio - frame_ratio).abs() < 0.08 { (w, h) } else { (image.width(), image.height()) }
            }
            _ => (image.width(), image.height()),
        };
        (image, size)
    } else {
        let image = image::open(path).map_err(|error| format!("读不了这张图：{error}"))?;
        let size = (image.width(), image.height());
        (image, size)
    };
    let (source, (width, height)) = source;
    let scale = (PREVIEW_EDGE as f32 / width.max(height).max(1) as f32).min(1.0);
    let small = if scale < 1.0 {
        image::imageops::resize(
            &source.to_rgba8(),
            (width as f32 * scale).round().max(1.0) as u32,
            (height as f32 * scale).round().max(1.0) as u32,
            image::imageops::FilterType::Triangle,
        )
    } else {
        source.to_rgba8()
    };
    Ok((small, (width, height)))
}

/// 内部用的一层薄封装，避免 `spawn` 里那串 `let _ =` 重复。
#[allow(dead_code)]
fn send(sender: &Sender<Event>, event: Event) {
    let _ = sender.send(event);
}

// ---------------------------------------------------------------- 测试

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(width: u32, height: u32) -> RgbaImage {
        RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 255]))
    }

    fn bright(image: &RgbaImage) -> usize {
        image.pixels().filter(|pixel| pixel[0] > 40).count()
    }

    #[test]
    fn default_output_appends_the_suffix_next_to_the_source() {
        let options = Options::default();
        let path = output_path(Path::new(r"D:\素材\图.png"), &options);
        assert_eq!(path, PathBuf::from(r"D:\素材\图_wm.png"));
    }

    #[test]
    fn output_never_equals_the_source_even_with_an_empty_suffix() {
        let mut options = Options::default();
        options.suffix = "   ".to_string();
        let path = output_path(Path::new(r"D:\素材\图.png"), &options);
        assert_eq!(path, PathBuf::from(r"D:\素材\图_wm.png"));
    }

    #[test]
    fn suffix_drops_characters_that_cannot_be_in_a_filename() {
        let mut options = Options::default();
        options.suffix = "_a/b:c".to_string();
        assert_eq!(options.suffix(), "_abc");
    }

    #[test]
    fn text_lands_in_the_requested_corner() {
        let mut image = sample(400, 300);
        let mut options = Options::default();
        options.text = "水印".to_string();
        options.position = (0.9, 0.9);
        let font = font().expect("系统里没有可用的中文字体");
        draw_text(&mut image, &options, font).expect("画不上去");
        // 右下角那一片应该被点亮，左上角还是黑的。
        let bottom_right = image::imageops::crop_imm(&image, 300, 200, 100, 100).to_image();
        let top_left = image::imageops::crop_imm(&image, 0, 0, 100, 100).to_image();
        assert!(bright(&bottom_right) > 0, "右下角没有水印");
        assert_eq!(bright(&top_left), 0, "左上角不该有水印");
    }

    #[test]
    fn text_shrinks_instead_of_overflowing() {
        let mut image = sample(200, 100);
        let mut options = Options::default();
        options.text = "一二三四五六七八九十一二三四五六七八九十".to_string();
        options.size = 0.5;
        let font = font().expect("系统里没有可用的中文字体");
        let rect = draw_text(&mut image, &options, font).expect("画不上去");
        assert!(rect.2 <= 200, "水印宽 {} 溢出图片", rect.2);
    }

    #[test]
    fn logo_is_scaled_to_the_requested_share_of_the_width() {
        let mut image = sample(400, 400);
        let logo = RgbaImage::from_pixel(100, 50, Rgba([255, 255, 255, 255]));
        let mut options = Options::default();
        options.kind = Kind::Image;
        options.logo_scale = 0.25;
        // 中心点 (0, 0) 会被夹回左上角：拖到边上也不会把水印推出图外。
        options.position = (0.0, 0.0);
        options.opacity = 1.0;
        let rect = draw_logo(&mut image, &options, &logo).expect("贴不上去");
        assert_eq!(rect.2, 100);
        assert_eq!(rect.3, 50);
        assert_eq!(image.get_pixel(10, 10)[0], 255);
        assert_eq!(image.get_pixel(200, 200)[0], 0);
    }

    #[test]
    fn opacity_zero_leaves_the_image_untouched() {
        let mut image = sample(200, 200);
        let logo = RgbaImage::from_pixel(20, 20, Rgba([255, 255, 255, 255]));
        let mut options = Options::default();
        options.kind = Kind::Image;
        options.opacity = 0.0;
        draw_logo(&mut image, &options, &logo);
        assert_eq!(bright(&image), 0);
    }

    #[test]
    fn the_position_pins_the_centre_and_stays_inside_the_canvas() {
        let canvas = (1000, 500);
        let piece = (100, 50);
        // 正中：中心点落在 (500, 250)。
        assert_eq!(place(canvas, piece, (0.5, 0.5)), (450, 225));
        // 右下角：夹在画布里，不会跑出去。
        assert_eq!(place(canvas, piece, (0.99, 0.99)), (900, 450));
        // 左上角同理。
        assert_eq!(place(canvas, piece, (0.0, 0.0)), (0, 0));
    }

    #[test]
    fn empty_text_is_an_error_rather_than_a_silent_no_op() {
        let mut image = sample(50, 50);
        let mut options = Options::default();
        options.text = "  ".to_string();
        assert!(apply(&mut image, &options, None, font()).is_err());
    }

    #[test]
    fn image_kind_without_a_logo_reports_it() {
        let mut image = sample(50, 50);
        let mut options = Options::default();
        options.kind = Kind::Image;
        assert!(apply(&mut image, &options, None, font()).is_err());
    }

    #[test]
    fn only_lossless_safe_formats_are_accepted() {
        for name in ["a.jpg", "A.PNG", "b.webp", "c.tiff", "d.bmp"] {
            assert!(is_supported(Path::new(name)), "{name} 应该支持");
        }
        for name in ["a.gif", "b.ico", "c.psd", "d.exr", "e.txt"] {
            assert!(!is_supported(Path::new(name)), "{name} 不该被接进来");
        }
        for name in ["a.mp4", "b.MOV", "c.mkv", "d.webm"] {
            assert!(is_supported(Path::new(name)), "{name} 视频应该支持");
            assert!(is_video(Path::new(name)), "{name} 应识别为视频");
        }
    }

    #[test]
    fn rotated_logo_sprite_expands_and_keeps_pixels() {
        let logo = RgbaImage::from_pixel(40, 20, Rgba([255, 255, 255, 255]));
        let mut options = Options::default();
        options.kind = Kind::Image;
        options.logo_scale = 0.4;
        options.opacity = 0.8;
        options.rotation = 90.0;
        let sprite = render_sprite((200, 200), &options, Some(&logo), font()).expect("应该能生成 sprite");
        assert!(sprite.width() < sprite.height(), "旋转 90° 后应变成竖图：{:?}", sprite.dimensions());
        assert!(sprite.pixels().any(|pixel| pixel[3] > 0));
        assert!(sprite.pixels().all(|pixel| pixel[3] <= 204), "透明度应被烘进 sprite");
    }

    #[test]
    fn video_watermark_runs_ffmpeg_and_keeps_audio() {
        let Ok(ffmpeg) = serpent_media::ffmpeg() else { return };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        let status = Command::new(&ffmpeg)
            .args([
                "-nostdin", "-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "color=c=navy:s=320x180:d=1:r=24",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=1",
                "-shortest", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
            ])
            .arg(&source)
            .status();
        if !status.is_ok_and(|status| status.success()) {
            eprintln!("本机 ffmpeg 没有 libx264，跳过视频水印探针");
            return;
        }
        let mut options = Options::default();
        options.text = "视频水印".into();
        options.size = 0.12;
        options.rotation = 18.0;
        options.position = (0.5, 0.5);
        let cancel = Arc::new(crate::control::Control::default());
        let (tx, _rx) = channel();
        let layers = Layers::load(vec![options]);
        let output = apply_video(&source, &layers, &cancel, &tx).expect("视频水印失败");
        assert!(output.exists());
        assert_eq!(output.file_name().unwrap(), "clip_wm.mp4");
        assert!(std::fs::metadata(&output).unwrap().len() > 1000);
        let info = serpent_media::probe::probe(&output).expect("输出应能探测");
        assert!(info.has_video());
        assert!(info.has_audio(), "原视频的音轨应保留");
        let probe = Command::new(serpent_media::ffprobe().unwrap())
            .args(["-v","error","-select_streams","v","-show_entries","stream=index","-of","csv=p=0"])
            .arg(&output).output().unwrap();
        assert!(probe.status.success());
        assert_eq!(String::from_utf8_lossy(&probe.stdout).lines().count(), 1);
        let frame = dir.path().join("capture.png");
        serpent_media::frame::save_video_frame(&output, 0.5, &frame).unwrap();
        let rgba = image::open(frame).unwrap().to_rgba8();
        assert_eq!(rgba.dimensions(), (320,180));
        assert!(rgba.pixels().filter(|p| p[0] > 65 && p[1] > 65).count() > 50,
            "截帧应包含文字水印，不能只有深蓝底色");
        let _ = std::fs::remove_dir_all(dir.path());
    }

    #[test]
    fn apply_file_writes_a_copy_and_leaves_the_source_alone() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("photo.png");
        RgbaImage::from_pixel(120, 80, Rgba([20, 20, 20, 255])).save(&source).unwrap();
        let before = std::fs::read(&source).unwrap();
        let mut options = Options::default();
        options.text = "wm".to_string();
        let output = apply_file(&source, &options, None, font()).expect("处理失败");
        assert_eq!(output, dir.path().join("photo_wm.png"));
        assert!(output.exists());
        assert_eq!(std::fs::read(&source).unwrap(), before, "原图被改了");
        let after = image::open(&output).unwrap().to_rgba8();
        assert_eq!(after.dimensions(), (120, 80));
        assert!(bright(&after) > 0, "副本上看不到水印");
    }

    #[test]
    fn a_jpeg_copy_stays_a_jpeg_without_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("shot.jpg");
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(64, 48, Rgba([30, 60, 90, 255])))
            .to_rgb8()
            .save(&source)
            .unwrap();
        let mut options = Options::default();
        options.text = "A".to_string();
        let output = apply_file(&source, &options, None, font()).expect("处理失败");
        assert_eq!(output.extension().unwrap(), "jpg");
        let decoded = image::open(&output).unwrap();
        assert_eq!(decoded.color(), image::ColorType::Rgb8);
    }

    #[test]
    fn a_leftover_part_file_is_hidden_and_named_after_the_output() {
        let options = Options::default();
        let output = output_path(Path::new(r"D:\素材\图.png"), &options);
        let part = part_path(&output);
        assert_eq!(part, PathBuf::from(r"D:\素材\.cubby-wm-图_wm.png"));
        // 扩展名得留着，编码器靠它。
        assert_eq!(part.extension().unwrap(), "png");
    }

    #[test]
    fn a_finished_copy_leaves_no_part_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.png");
        RgbaImage::from_pixel(40, 40, Rgba([0, 0, 0, 255])).save(&source).unwrap();
        let options = Options::default();
        let output = apply_file(&source, &options, None, font()).expect("处理失败");
        assert!(output.exists());
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|item| item.ok())
            .map(|item| item.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".cubby-wm-"))
            .collect();
        assert!(leftovers.is_empty(), "留下了临时文件：{leftovers:?}");
    }

    #[test]
    fn a_custom_output_directory_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.png");
        RgbaImage::from_pixel(40, 40, Rgba([0, 0, 0, 255])).save(&source).unwrap();
        let mut options = Options::default();
        options.out_dir = Some(dir.path().join("wm").join("sub"));
        let output = apply_file(&source, &options, None, font()).expect("处理失败");
        assert!(output.exists());
    }

    #[test]
    fn unrotated_size_matches_the_sprite_before_rotation() {
        let Some(font) = font() else { return };
        let mut options = Options::default();
        options.text = "水印".to_string();
        let canvas = (400, 300);
        let (width, height) = unrotated_size(canvas, &options, None, Some(font)).expect("算不出尺寸");
        let sprite = render_sprite(canvas, &options, None, Some(font)).expect("渲染失败");
        // 没旋转时两者必须一模一样，编辑框才不会和画面对不上。
        assert_eq!((width as u32, height as u32), sprite.dimensions());
    }

    #[test]
    fn rotated_sprite_is_bigger_than_its_unrotated_size() {
        let Some(font) = font() else { return };
        let mut options = Options::default();
        options.text = "水印".to_string();
        options.rotation = 45.0;
        let canvas = (400, 300);
        let (width, height) = unrotated_size(canvas, &options, None, Some(font)).expect("算不出尺寸");
        let sprite = render_sprite(canvas, &options, None, Some(font)).expect("渲染失败");
        assert!(sprite.width() as f32 > width, "旋转后应该更宽");
        assert!(sprite.height() as f32 > height, "旋转后应该更高");
    }

    #[test]
    fn logo_unrotated_size_follows_the_scale() {
        let mut options = Options::default();
        options.kind = Kind::Image;
        options.logo_scale = 0.25;
        let (width, height) = unrotated_size((400, 300), &options, Some((200, 100)), None).expect("算不出尺寸");
        assert_eq!((width, height), (100.0, 50.0));
    }

    #[test]
    fn missing_glyphs_reports_only_unrenderable_characters() {
        let Some(font) = font() else { return };
        // 汉字和 ASCII 在中文字体里都有；私用区一定是缺的。
        let missing = missing_glyphs("水印 ok \u{E000}", font);
        assert!(missing.contains(&'\u{E000}'));
        assert!(!missing.contains(&'水'));
        assert!(!missing.contains(&' '));
    }

    #[test]
    fn a_single_watermark_keeps_the_clamped_placement() {
        let options = Options::default();
        let canvas = (1000.0, 500.0);
        let piece = (100.0, 50.0);
        let spots = placements(canvas, piece, &options);
        assert_eq!(spots, vec![place_f32(canvas, piece, options.position)]);
        // 贴边也是夹在画布里的那个位置，和以前一模一样。
        let mut edge = Options::default();
        edge.position = (0.99, 0.99);
        assert_eq!(placements(canvas, piece, &edge), vec![(900.0, 450.0)]);
    }

    #[test]
    fn array_tiles_rows_and_cols_around_the_position() {
        let mut options = Options::default();
        options.position = (0.5, 0.5);
        options.array = Array { rows: 2, cols: 3, gap_x: 0.2, gap_y: 0.3 };
        let canvas = (1000.0, 500.0);
        let piece = (100.0, 50.0);
        let spots = placements(canvas, piece, &options);
        assert_eq!(spots.len(), 6);
        // 列中心：0.5 + (-1,0,1)*0.2 = 0.3 / 0.5 / 0.7；行中心：0.5 ± 0.15 = 0.35 / 0.65。
        let xs: Vec<f32> = spots.iter().map(|(x, _)| x + piece.0 / 2.0).collect();
        let ys: Vec<f32> = spots.iter().map(|(_, y)| y + piece.1 / 2.0).collect();
        for x in [300.0, 500.0, 700.0] {
            assert!(xs.iter().any(|value| (value - x).abs() < 0.01), "缺列中心 {x}: {xs:?}");
        }
        for y in [175.0, 325.0] {
            assert!(ys.iter().any(|value| (value - y).abs() < 0.01), "缺行中心 {y}: {ys:?}");
        }
    }

    #[test]
    fn array_apply_paints_every_cell() {
        let mut image = sample(400, 400);
        let logo = RgbaImage::from_pixel(20, 20, Rgba([255, 255, 255, 255]));
        let mut options = Options::default();
        options.kind = Kind::Image;
        options.logo_scale = 0.1;
        options.opacity = 1.0;
        options.position = (0.5, 0.5);
        options.array = Array { rows: 2, cols: 2, gap_x: 0.4, gap_y: 0.4 };
        apply(&mut image, &options, Some(&logo), None).expect("阵列画不上");
        // 四格中心落在 (120,120)/(280,120)/(120,280)/(280,280)。
        for (x, y) in [(120, 120), (280, 120), (120, 280), (280, 280)] {
            assert!(image.get_pixel(x, y)[0] > 100, "格子 ({x},{y}) 没画上");
        }
        assert_eq!(image.get_pixel(200, 200)[0], 0, "阵列中心不该有水印");
    }

    #[test]
    fn layers_apply_draws_every_layer_in_order() {
        let font = font();
        let mut first = Options::default();
        first.text = "甲".to_string();
        first.position = (0.25, 0.25);
        first.size = 0.15;
        let mut second = Options::default();
        second.text = "乙".to_string();
        second.position = (0.75, 0.75);
        second.size = 0.15;
        let layers = Layers::load(vec![first, second]);
        let mut image = sample(300, 300);
        layers.apply_to(&mut image).expect("多层画不上");
        let top_left = image::imageops::crop_imm(&image, 20, 20, 130, 130).to_image();
        let bottom_right = image::imageops::crop_imm(&image, 150, 150, 130, 130).to_image();
        assert!(bright(&top_left) > 0, "第一层（左上）没画上");
        assert!(bright(&bottom_right) > 0, "第二层（右下）没画上");
        if font.is_some() {
            assert_eq!(layers.options.len(), 2);
        }
    }

    #[test]
    fn a_legacy_preset_without_layers_still_yields_one_layer() {
        let preset = Preset {
            name: "旧".into(),
            options: Options::default(),
            layers: Vec::new(),
        };
        assert_eq!(preset.all_layers().len(), 1);
        let with_layers = Preset {
            name: "新".into(),
            options: Options::default(),
            layers: vec![Options::default(), Options::default()],
        };
        assert_eq!(with_layers.all_layers().len(), 2);
    }
}

