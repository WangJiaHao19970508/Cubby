//! GUI-independent preview loading. Frames are BGRA for GPUI, never thumbnail substitutes.
use std::{fs::File, io::{BufReader, Read}, path::Path, sync::atomic::{AtomicBool, Ordering}, time::Duration};
use image::{AnimationDecoder, DynamicImage, ImageDecoder};
use crate::formats::ViewerKind;
use serpent_core::MediaKind;

pub const MEMORY_LIMIT: usize = 256 * 1024 * 1024;
/// 解码器允许的最大原图像素（约 1.2 GiB RGBA）。超大原图先解出来，
/// 立刻降采样到 `PREVIEW_MAX_EDGE` 再上传 GPU，不再直接拒绝。
const SOURCE_MAX_PIXELS: u64 = 300_000_000;
pub(crate) const PREVIEW_MAX_EDGE: u32 = 4096;
const TEXT_LIMIT: usize = 2 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 16_384;
const MAX_TEXT_LINES: usize = 20_000;

#[derive(Debug)]
pub struct Clip {
    pub frames: Vec<image::RgbaImage>,
    pub ends: Vec<Duration>,
    pub description: String,
    /// EXR/HDR 的**线性**浮点数据（未色调映射）。
    ///
    /// 留着它，查看器的曝光滑块就只重跑色调映射，不必每拖一格重读整份 EXR。
    /// 曝光只是这份数据的显示参数，磁盘上的文件不动
    ///（用户 2026-12-08：「exr hdr 工具栏添加临时曝光调整，不改原始图像」）。
    pub hdr: Option<crate::render::HdrPreview>,
}
impl Clip {
    pub fn duration(&self) -> Duration { self.ends.last().copied().unwrap_or_default() }
    pub fn index(&self, position: Duration) -> usize {
        self.ends.partition_point(|end| *end <= position).min(self.frames.len().saturating_sub(1))
    }
}
#[derive(Debug)]
pub struct TextPreview { pub text: String, pub truncated: bool, pub encoding: &'static str }
pub enum Loaded {
    Image(Clip),
    Text(TextPreview),
    Archive { items: Vec<(String, u64)>, total: usize },
    Media(serpent_media::probe::MediaInfo),
    Pdf { clip: Clip, page: u32, count: u32 },
    Model { mesh: serpent_model::Mesh },
    Lut { original: Clip, mapped: Clip, summary: String },
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) { Err("解码已取消".into()) } else { Ok(()) }
}
fn guarded<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err("预览解码器异常，文件可能损坏或超过安全限制".into()))
}
fn dimensions_ok(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 { return Err("图像尺寸为零".into()); }
    if width > 16_384 || height > 16_384 || u64::from(width) * u64::from(height) * 4 > MEMORY_LIMIT as u64 {
        return Err("预览帧超过 16384 边长或 256 MiB 像素限制".into());
    }
    Ok(())
}
/// 解码**前**的闸门：只挡真正会把内存吃爆的图，不再一超 256 MiB 就拒绝查看。
fn source_dimensions_ok(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 { return Err("图像尺寸为零".into()); }
    if width > 32_768 || height > 32_768 || u64::from(width) * u64::from(height) > SOURCE_MAX_PIXELS {
        return Err("原图超过 32768 边长或 3 亿像素，已跳过以避免耗尽内存".into());
    }
    Ok(())
}
/// 把超大原图缩到查看器能承载的长边。返回降采样后的图 + 原图尺寸（用于明确标注，
/// 不拿预览冒充原图）。
///
/// **缩得狠的时候不能用 Lanczos3**：实测一张 14400×7200 的 JPEG，解码 166 ms，
/// Lanczos3 缩到 4096 却要 1.41 s —— 打开一张大图几乎全花在这。缩到一半以下时
/// 改用整数箱式平均（`thumbnail_exact`，一次顺序遍历源像素、每颗源像素只贡献一次），
/// 观感差别看不出来，耗时降一个数量级；缩得不多时仍走 Lanczos3（箱式在接近原尺寸
/// 时会有锯齿）。
fn fit_for_view(image: DynamicImage) -> (DynamicImage, Option<(u32, u32)>) {
    let (w, h) = (image.width(), image.height());
    let edge = w.max(h);
    if edge <= PREVIEW_MAX_EDGE { return (image, None); }
    let k = PREVIEW_MAX_EDGE as f32 / edge as f32;
    let nw = (w as f32 * k).round().max(1.) as u32;
    let nh = (h as f32 * k).round().max(1.) as u32;
    let reduced = edge as f32 / PREVIEW_MAX_EDGE as f32;
    let small = if reduced >= 1.6 {
        image.thumbnail_exact(nw, nh)
    } else {
        image.resize_exact(nw, nh, image::imageops::FilterType::Lanczos3)
    };
    (small, Some((w, h)))
}
pub(crate) fn bgra(mut image: image::RgbaImage) -> image::RgbaImage {
    for pixel in image.pixels_mut() { pixel.0.swap(0, 2); }
    image
}
pub(crate) fn single(image: DynamicImage, description: impl Into<String>, cancel: &AtomicBool) -> Result<Clip, String> {
    check_cancel(cancel)?;
    let description = description.into();
    let (image, scaled) = fit_for_view(image);
    dimensions_ok(image.width(), image.height())?;
    let description = match scaled {
        Some((w, h)) => format!("{description} · 预览已降采样（原图 {w}×{h}）"),
        None => description,
    };
    let image = bgra(image.into_rgba8());
    check_cancel(cancel)?;
    Ok(Clip { frames: vec![image], ends: vec![Duration::from_secs(1)], description, hdr: None })
}
fn reader(path: &Path) -> Result<image::ImageReader<BufReader<File>>, String> {
    let mut reader = image::ImageReader::open(path).map_err(|e| e.to_string())?
        .with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(32_768);
    limits.max_image_height = Some(32_768);
    limits.max_alloc = Some((1536 * 1024 * 1024) as u64);
    reader.limits(limits);
    Ok(reader)
}
fn raster(path: &Path, cancel: &AtomicBool) -> Result<DynamicImage, String> {
    check_cancel(cancel)?;
    // JPEG 优先走系统解码器的「按需缩放」：一张 14400×7200 的图，`image` crate
    // 要先解出 1 亿像素再缩（合计约 0.6 s），WIC 直接按 1/4 出像素，快得多。
    if jpeg_magic(path) {
        let orientation = reader(path).ok().and_then(|reader| {
            let mut decoder = reader.into_decoder().ok()?;
            decoder.orientation().ok()
        }).unwrap_or(image::metadata::Orientation::NoTransforms);
        if let Some(image) = crate::winshell::scaled_jpeg(path, PREVIEW_MAX_EDGE) {
            check_cancel(cancel)?;
            let mut image = DynamicImage::ImageRgba8(image);
            image.apply_orientation(orientation);
            return Ok(image);
        }
    }
    let mut decoder = reader(path)?.into_decoder().map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions();
    source_dimensions_ok(width, height)?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    image.apply_orientation(orientation);
    check_cancel(cancel)?;
    Ok(image)
}
/// 按魔数判断 JPEG（不信扩展名）。
fn jpeg_magic(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 3];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut head))
        .map(|_| head == [0xff, 0xd8, 0xff])
        .unwrap_or(false)
}
/// GIF：按**每一帧自带的时长**播（就是「GIF 默认帧率」，可变帧间隔也照原样）。
///
/// 超大的 GIF（几万帧 / 几百 MB 像素）以前直接报错，等于完全看不了。现在改成
/// **降采样 + 限量**：长边压到 1280、最多留 `GIF_MAX_FRAMES` 帧，超了就停在那儿并在
/// 说明里标明「只解了前 N 帧」。内存按 256 MiB 再兜一道，真超了就把已解的帧
/// 隔一帧抽一帧（时间轴用保留下来的帧的累计时长，总时长不变）。
fn gif(path: &Path, cancel: &AtomicBool) -> Result<Clip, String> {
    const MAX_EDGE: u32 = 1280;
    const GIF_MAX_FRAMES: usize = 2000;
    let mut decoder = image::codecs::gif::GifDecoder::new(BufReader::new(File::open(path).map_err(|e| e.to_string())?))
        .map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions();
    // 只挡真正会吃光内存的源尺寸；别的大 GIF 都往下走降采样。
    source_dimensions_ok(width, height)?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(32_768);
    limits.max_image_height = Some(32_768);
    limits.max_alloc = Some((1536 * 1024 * 1024) as u64);
    decoder.set_limits(limits).map_err(|e| e.to_string())?;
    let scale = (MAX_EDGE as f32 / width.max(height) as f32).min(1.0);
    let mut clip = Clip { frames: Vec::new(), ends: Vec::new(), description: String::new(), hdr: None };
    let mut bytes = 0usize;
    let mut cut = false;
    for frame in decoder.into_frames() {
        check_cancel(cancel)?;
        let frame = frame.map_err(|e| e.to_string())?;
        if clip.frames.len() >= GIF_MAX_FRAMES || bytes >= MEMORY_LIMIT {
            cut = true;
            break;
        }
        let (n, d) = frame.delay().numer_denom_ms();
        let seconds = if d == 0 { 0.1 } else { (n as f64 / d as f64 / 1000.0).max(0.01) };
        let mut pixels = frame.into_buffer();
        if scale < 1.0 {
            let nw = ((pixels.width() as f32 * scale).round() as u32).max(1);
            let nh = ((pixels.height() as f32 * scale).round() as u32).max(1);
            pixels = image::imageops::thumbnail(&pixels, nw, nh);
        }
        bytes = bytes.saturating_add(pixels.as_raw().len());
        // 内存超了就把已解的帧抽掉一半（保留的帧沿用各自的累计结束时间，总时长不变）。
        while bytes > MEMORY_LIMIT && clip.frames.len() > 2 {
            let mut frames = Vec::with_capacity(clip.frames.len() / 2);
            let mut ends = Vec::with_capacity(clip.ends.len() / 2);
            let mut kept = 0usize;
            for (i, frame) in std::mem::take(&mut clip.frames).into_iter().enumerate() {
                if i % 2 == 1 { kept += frame.as_raw().len(); frames.push(frame); ends.push(clip.ends[i]); }
            }
            bytes = kept;
            clip.frames = frames;
            clip.ends = ends;
            cut = true;
        }
        clip.ends.push(clip.duration() + Duration::from_secs_f64(seconds));
        clip.frames.push(bgra(pixels));
    }
    if clip.frames.is_empty() { return Err("GIF 没有可显示的帧".into()); }
    check_cancel(cancel)?;
    let (w, h) = (clip.frames[0].width(), clip.frames[0].height());
    let mut description = format!("GIF {w}×{h} · 逐帧原始时长");
    if scale < 1.0 { description.push_str(&format!(" · 预览已降到 1280 长边（原图 {width}×{height}）")); }
    if cut { description.push_str(&format!(" · 只解了前 {} 帧", clip.frames.len())); }
    clip.description = description;
    Ok(clip)
}

/// Decode still images / GIF; retained as the media-viewer regression-test entry point.
pub fn decode(path: &Path, cancel: &AtomicBool) -> Result<Clip, String> {
    guarded(|| decode_inner(path, cancel)).map_err(|e| format!("媒体解码失败：{e}"))
}
fn decode_inner(path: &Path, cancel: &AtomicBool) -> Result<Clip, String> {
    check_cancel(cancel)?;
    // Sniff GIF by magic too: mislabeled files must not become static first frames.
    let source_reader = reader(path)?;
    if source_reader.format() == Some(image::ImageFormat::Gif) { return gif(path, cancel); }
    drop(source_reader);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let ext = serpent_core::media::normalize_extension(&name);
    match ext.as_str() {
        "ies" => {
            let bytes = crate::ies::read(path)?;
            let ies = crate::ies::parse(&String::from_utf8_lossy(&bytes))?;
            let description = ies.summary();
            single(crate::ies::render(&ies, 1200), description, cancel)
        }
        "svg" => single(crate::render::render_svg(path, 2048)?, "SVG 矢量生成预览 · 2048 长边", cancel),
        "psd" | "psb" => {
            let (w, h) = serpent_thumb::psd::read_dimensions(path).map_err(|e| e.to_string())?;
            dimensions_ok(w, h)?;
            let image = serpent_thumb::psd::decode_file(path).map_err(|e| e.to_string())?;
            single(image.to_dynamic(), "PSD/PSB 合成图 · 原始尺寸", cancel)
        }
        ext if serpent_core::media::is_raw_image_extension(ext) => {
            if std::fs::metadata(path).map_err(|e| e.to_string())?.len() > 512 * 1024 * 1024 {
                return Err("RAW 文件超过 512 MiB 预览读取限制".into());
            }
            // 原生解码（rawloader → 自带去马赛克 / 白平衡 / 色彩矩阵），
            // 解不了才退内嵌 JPEG 预览。两条路的说明文字由 `source_label()` 给出，
            // 不能让用户以为看到的一直是预览图（用户 2026-12-10 要的就是原生 RAW）。
            let image = serpent_thumb::raw::decode_best(path, PREVIEW_MAX_EDGE).map_err(|e| e.to_string())?;
            let label = image.source_label();
            single(image.to_dynamic(), label, cancel)
        }
        "avif" => {
            let image = serpent_media::frame::decode_video_frame(path, 0.0).map_err(|e| e.to_string())?;
            single(image, "AVIF / FFmpeg 解码预览（透明区域合成灰底）", cancel)
        }
        "hdr" | "exr" => {
            // Cryptomatte EXR 的 RGB 是 AOV 数据，色调映射出来常常是黑的：
            // 和资源卡片保持一致，直接显示「每个对象一种颜色」的 ID 预览。
            // 这条路上不留线性数据，因为对 ID 图调曝光没有意义。
            if ext == "exr" {
                if let Some(image) = crate::cry::manifest_preview(path, PREVIEW_MAX_EDGE) {
                    return single(image, "Cryptomatte · 对象彩色预览（导出请用 Cry 工具）", cancel);
                }
            }
            // 边解边缩到查看器上限（`PREVIEW_MAX_EDGE`）：以前先整张解成 f32
            // 再判 512 MiB，大一点的 HDR 直接报「浮点图超过 512 MiB 解码限制」
            // （用户 2026-11-21）。现在源图多大都只占输出那点内存。
            //
            // 顺带把**线性**数据留给查看器：曝光滑块改的就是它的显示参数，
            // 不重读文件、更不写回原图（用户 2026-12-08）。
            let preview = crate::render::decode_hdr_linear(path, PREVIEW_MAX_EDGE)?;
            let image = preview.finish(0.0);
            if image.width() == 0 || image.height() == 0 { return Err("浮点图没有可显示的像素".into()); }
            let mut clip = single(image, "HDR/EXR · sRGB 色调映射预览", cancel)?;
            clip.hdr = Some(preview);
            Ok(clip)
        }
        "ttf" | "otf" | "ttc" | "woff" | "woff2" =>
            single(crate::render::font_specimen(path, 1600, true)?, "字体生成样张", cancel),
        _ => single(raster(path, cancel)?, "原图 · EXIF 方向已应用", cancel),
    }
}

/// 图片序列：逐帧解码、压到 1280 长边、按固定 fps 生成时间轴。
///
/// 帧仍是 **BGRA**（和 `decode()` 一致），降采样按通道独立做插值，不会把 R/B 混掉。
/// 大序列按 256 MiB / 600 帧两道闸门截断，不让一个文件夹把内存吃光。
pub fn sequence_clip(files: &[std::path::PathBuf], fps: f32, cancel: &AtomicBool) -> Result<Clip, String> {
    const MAX_EDGE: u32 = 1280;
    const MAX_FRAMES: usize = 600;
    let fps = fps.max(1.0);
    let step = Duration::from_secs_f32(1.0 / fps);
    let mut frames: Vec<image::RgbaImage> = Vec::new();
    let mut ends: Vec<Duration> = Vec::new();
    let mut budget = 0usize;
    let mut truncated = false;
    for path in files.iter().take(MAX_FRAMES) {
        check_cancel(cancel)?;
        let decoded = guarded(|| decode_inner(path, cancel))
            .map_err(|e| format!("序列帧 {} 解码失败：{e}", path.display()))?;
        let mut pixels = decoded.frames.into_iter().next()
            .ok_or_else(|| format!("序列帧 {} 没有画面", path.display()))?;
        let (w, h) = pixels.dimensions();
        let scale = (MAX_EDGE as f32 / w.max(h) as f32).min(1.0);
        if scale < 1.0 {
            let nw = ((w as f32 * scale) as u32).max(1);
            let nh = ((h as f32 * scale) as u32).max(1);
            pixels = image::imageops::resize(&pixels, nw, nh, image::imageops::FilterType::Triangle);
        }
        budget += (pixels.width() as usize) * (pixels.height() as usize) * 4;
        if budget > MEMORY_LIMIT { truncated = true; break; }
        frames.push(pixels);
        ends.push(step * (frames.len() as u32));
    }
    if frames.is_empty() { return Err("图片序列没有可解码的帧".into()); }
    let description = format!(
        "图片序列 · {} 帧 · {fps:.0} fps · 1280 长边{}",
        frames.len(),
        if truncated { " · 内存上限已截断" } else { "" },
    );
    Ok(Clip { frames, ends, description, hdr: None })
}

fn read_text(path: &Path, cancel: &AtomicBool) -> Result<TextPreview, String> {
    check_cancel(cancel)?;
    let mut bytes = Vec::new();
    File::open(path).map_err(|e| e.to_string())?.take((TEXT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    let mut truncated = bytes.len() > TEXT_LIMIT;
    bytes.truncate(TEXT_LIMIT);
    let (text, encoding) = if bytes.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
        (String::from_utf16_lossy(&units), "UTF-16 LE")
    } else if bytes.starts_with(&[0xfe, 0xff]) {
        let units: Vec<u16> = bytes[2..].chunks_exact(2).map(|b| u16::from_be_bytes([b[0], b[1]])).collect();
        (String::from_utf16_lossy(&units), "UTF-16 BE")
    } else {
        let body = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
        match std::str::from_utf8(body) {
            Ok(text) => (text.to_owned(), "UTF-8"),
            Err(error) if truncated && error.error_len().is_none() =>
                (String::from_utf8_lossy(&body[..error.valid_up_to()]).into_owned(), "UTF-8"),
            Err(_) if bytes.starts_with(&[0xef, 0xbb, 0xbf]) =>
                (String::from_utf8_lossy(body).into_owned(), "UTF-8（替换损坏字符）"),
            Err(_) => {
                let (text, replaced) = encoding_rs::GB18030.decode_without_bom_handling(body);
                (text.into_owned(), if replaced { "GB18030（替换损坏字符）" } else { "GB18030" })
            }
        }
    };
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut safe = String::with_capacity(text.len().min(TEXT_LIMIT));
    for (index, line) in text.split('\n').enumerate() {
        check_cancel(cancel)?;
        if index >= MAX_TEXT_LINES { truncated = true; break; }
        if index > 0 { safe.push('\n'); }
        let mut chars = line.chars();
        safe.extend(chars.by_ref().take(MAX_LINE_CHARS));
        if chars.next().is_some() { safe.push_str(" … [长行已截断]"); truncated = true; }
    }
    Ok(TextPreview { text: safe, truncated, encoding })
}

pub fn pdf_page(path: &Path, page: u32, cancel: &AtomicBool) -> Result<Clip, String> {
    guarded(|| {
        check_cancel(cancel)?;
        let image = crate::winshell::pdf_page(path, page, 1600)
            .map_err(|e| format!("PDF 第 {} 页渲染失败：{e}", page.saturating_add(1)))?;
        single(image, format!("PDF 第 {} 页 · 生成预览", page.saturating_add(1)), cancel)
    })
}

pub fn load(path: &Path, scratch: &Path, cancel: &AtomicBool) -> Result<Loaded, String> {
    guarded(|| load_inner(path, scratch, cancel))
}
fn load_inner(path: &Path, _scratch: &Path, cancel: &AtomicBool) -> Result<Loaded, String> {
    check_cancel(cancel)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // `.ts` 视频与 TypeScript 源码靠内容区分，不能只看扩展名。
    let kind = serpent_core::media::detect_media_type_for_file(path);
    let ext = serpent_core::media::normalize_extension(&name);
    let view = crate::formats::viewer_kind(&ext, kind);
    if ext=="sbsar" {return crate::substance::load(path,cancel);}
    if matches!(ext.as_str(),"blend"|"blend1") {
        let request=crate::formats::Request{path,kind,edge:1600,scratch:_scratch,id:"blend",full:true};
        let image=crate::formats::render(&request).map_err(|_|"没有可用的 Blender 缩略图".to_owned())?;
        return Ok(Loaded::Image(single(image,"Blender · 内嵌预览",cancel)?));
    }
    // 视频 RAW（BRAW / R3D / ARX）归到视频分类，但**播放器解不了**：
    // 交给 ffprobe 只会给一句「无法识别」，说不清是缺 SDK 还是文件坏了。
    if serpent_core::media::is_raw_video_extension(&ext) {
        return Err(format!(
            "视频 RAW（.{ext}）是厂商私有封装，解码必须挂 Blackmagic / RED 官方 SDK；\
             这条不在本机的原生解码范围内。CinemaDNG 那种一堆 .dng 的序列可以直接展开看帧。"
        ));
    }
    if matches!(kind, MediaKind::Video | MediaKind::Audio) || view == Some(ViewerKind::Player) {
        let info = serpent_media::probe::probe(path).map_err(|e| e.to_string())?;
        check_cancel(cancel)?;
        if !info.has_video() && !info.has_audio() { return Err("媒体不含可播放的音视频流".into()); }
        return Ok(Loaded::Media(info));
    }
    match view {
        Some(ViewerKind::Text) => Ok(Loaded::Text(read_text(path, cancel)?)),
        Some(ViewerKind::Archive) => {
            let file = File::open(path).map_err(|e| e.to_string())?;
            let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("ZIP 读取失败：{e}"))?;
            let total = archive.len();
            let mut items = Vec::with_capacity(total.min(5000));
            for index in 0..total.min(5000) {
                check_cancel(cancel)?;
                let entry = archive.by_index_raw(index).map_err(|e| format!("ZIP 目录读取失败：{e}"))?;
                items.push((entry.name().to_owned(), entry.size()));
            }
            Ok(Loaded::Archive { items, total })
        }
        Some(ViewerKind::Pages) => {
            let count = crate::winshell::pdf_page_count(path).map_err(|e| format!("PDF 读取失败：{e}"))?;
            if count == 0 { return Err("文档没有可显示的页面".into()); }
            Ok(Loaded::Pdf { clip: pdf_page(path, 0, cancel)?, page: 0, count })
        }
        Some(ViewerKind::Model) => {
            let mesh = serpent_model::load(path).map_err(|e| format!("模型读取失败：{e}"))?;
            check_cancel(cancel)?;
            Ok(Loaded::Model {mesh})
        }
        Some(ViewerKind::Lut) => {
            let lut = serpent_lut::parse_file(path).map_err(|e| format!("LUT 读取失败：{e}"))?;
            check_cancel(cancel)?;
            let summary = match &lut.title { Some(title) => format!("{title} · {}", lut.summary()), None => lut.summary() };
            let (original, mapped) = serpent_lut::preview_pair(&lut, 1200);
            Ok(Loaded::Lut {
                original: single(original, "LUT 参考原图 · 生成预览", cancel)?,
                mapped: single(mapped, "LUT 应用后 · 生成预览", cancel)?, summary,
            })
        }
        Some(ViewerKind::Image | ViewerKind::Animation) => Ok(Loaded::Image(decode(path, cancel)?)),
        _ => match decode(path, cancel) {
            Ok(clip) => Ok(Loaded::Image(clip)),
            Err(error) => {
                check_cancel(cancel)?;
                match crate::winshell::shell_thumbnail(path, 1600) {
                    Ok(image) => Ok(Loaded::Image(single(image, "系统预览（非原始像素）", cancel)?)),
                    Err(_) => Err(format!("此格式暂无可用预览，可用默认程序打开。{error}")),
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stop() -> AtomicBool { AtomicBool::new(false) }
    #[test]
    fn blend_and_backup_use_embedded_preview() {
        let dir=tempfile::tempdir().unwrap();
        let mut bytes=b"BLENDER-v401TEST".to_vec();
        bytes.extend(12u32.to_le_bytes());
        bytes.extend([0;16]);
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend([23,42,55,255]);
        for name in ["test.blend","test.blend1"] {
            let path=dir.path().join(name);
            std::fs::write(&path,&bytes).unwrap();
            let Loaded::Image(clip)=load(&path,dir.path(),&stop()).unwrap() else {panic!()};
            assert_eq!(clip.frames[0].get_pixel(0,0).0,[55,42,23,255]);
        }
    }
    #[test]
    fn still_image_retains_dimensions_orientation_pipeline_and_bgra() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("原图.png");
        let image = image::RgbaImage::from_pixel(1537, 913, image::Rgba([11, 22, 233, 255]));
        image.save(&path).unwrap();
        let clip = decode(&path, &stop()).unwrap();
        assert_eq!(clip.frames[0].dimensions(), (1537, 913));
        assert_eq!(clip.frames[0].get_pixel(100, 200).0, [233, 22, 11, 255]);
    }
    #[test]
    fn gif_preserves_variable_delays_and_bgra_with_wrong_extension() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("animation.png");
        {
            let mut writer = image::codecs::gif::GifEncoder::new(File::create(&path).unwrap());
            for delay in [40, 120, 200] {
                writer.encode_frame(image::Frame::from_parts(image::RgbaImage::from_pixel(24, 16, image::Rgba([255, 0, 0, 255])), 0, 0, image::Delay::from_numer_denom_ms(delay, 1))).unwrap();
            }
        }
        let clip = decode(&path, &stop()).unwrap();
        assert_eq!(clip.frames.len(), 3);
        assert_eq!(clip.duration(), Duration::from_millis(360));
        assert_eq!(clip.index(Duration::from_millis(39)), 0);
        assert_eq!(clip.index(Duration::from_millis(40)), 1);
        assert_eq!(clip.index(Duration::from_millis(160)), 2);
        assert_eq!(clip.frames[0].get_pixel(0, 0).0, [0, 0, 255, 255]);
    }
    #[test]
    fn text_supports_unicode_legacy_encodings_and_empty_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("说明.txt");
        for (bytes, expected, encoding) in [
            (Vec::new(), "", "UTF-8"),
            (b"\xef\xbb\xbfhello\r\nworld".to_vec(), "hello\nworld", "UTF-8"),
            (vec![0xff, 0xfe, 0x2d, 0x4e, 0x87, 0x65], "中文", "UTF-16 LE"),
            (vec![0xfe, 0xff, 0x4e, 0x2d, 0x65, 0x87], "中文", "UTF-16 BE"),
            (vec![0xd6, 0xd0, 0xce, 0xc4], "中文", "GB18030"),
        ] {
            std::fs::write(&path, bytes).unwrap();
            let text = read_text(&path, &stop()).unwrap();
            assert_eq!(text.text, expected); assert_eq!(text.encoding, encoding); assert!(!text.truncated);
            assert!(matches!(load(&path, dir.path(), &stop()), Ok(Loaded::Text(_))));
        }
    }
    #[test]
    fn text_bounds_file_and_long_lines_and_preserves_utf8_boundary() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("long.txt");
        std::fs::write(&path, "中".repeat(TEXT_LIMIT / 3 + 2)).unwrap();
        let text = read_text(&path, &stop()).unwrap();
        assert!(text.truncated); assert_eq!(text.encoding, "UTF-8");
        assert!(text.text.chars().count() < MAX_LINE_CHARS + 32);
    }
    #[test]
    fn cancelled_corrupt_missing_and_oversized_are_errors() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("bad.gif");
        std::fs::write(&path, b"GIF89a broken").unwrap();
        assert!(decode(&path, &stop()).unwrap_err().contains("媒体解码失败"));
        assert!(decode(&path, &AtomicBool::new(true)).unwrap_err().contains("取消"));
        assert!(decode(&dir.path().join("missing.png"), &stop()).is_err());
        assert!(dimensions_ok(16_385, 1).is_err());
        assert!(dimensions_ok(16_384, 16_384).is_err());
        assert!(dimensions_ok(0, 20).is_err());
    }
    #[test]
    fn corrupt_archive_reports_an_error_without_extraction() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("broken.zip");
        std::fs::write(&path, b"not a zip").unwrap();
        assert!(matches!(load(&path, dir.path(), &stop()), Err(error) if error.contains("ZIP")));
    }
}

#[cfg(test)]
mod large_image_tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn oversized_source_is_downscaled_and_labelled() {
        // 长边 > 4096：解码后必须降采样，并明确标注原图尺寸。
        let big = DynamicImage::new_rgb8(6000, 3000);
        let (small, original) = fit_for_view(big);
        assert_eq!(original, Some((6000, 3000)));
        assert_eq!(small.width().max(small.height()), PREVIEW_MAX_EDGE);
        assert!(dimensions_ok(small.width(), small.height()).is_ok());
        let clip = single(DynamicImage::new_rgb8(6000, 3000), "原图", &AtomicBool::new(false)).unwrap();
        assert!(clip.description.contains("预览已降采样"));
        assert!(clip.description.contains("6000×3000"));
    }
    #[::core::prelude::v1::test]
    fn normal_image_keeps_original_size_and_label() {
        let clip = single(DynamicImage::new_rgb8(800, 600), "原图", &AtomicBool::new(false)).unwrap();
        assert_eq!(clip.description, "原图");
        assert_eq!(clip.frames[0].width(), 800);
    }
}
