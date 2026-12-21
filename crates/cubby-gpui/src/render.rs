//! 各种格式 → 一张图。**分派交给内置格式表**（见 [`crate::formats`]）。
//!
//! 这里只保留两件事：
//! 1. 唯一入口：`thumbnail`（卡片缩略图）；
//! 2. 各格式组的实现函数（`plugin_*`，名字沿用插件那套，逻辑没动）。
//!
//! | 组 | 实现 |
//! |---|---|
//! | `cubby.image` | `image` 解码（浮点图做线性 → sRGB） |
//! | `cubby.gif` | 首帧（查看器里另走逐帧播放） |
//! | `cubby.svg` | resvg |
//! | `cubby.psd` | `serpent-thumb` 的 PSD/PSB 解码 |
//! | `cubby.raw` | `serpent-thumb` 的 RAW 原生解码（`rawloader`，失败退内嵌预览） |
//! | `cubby.avif` / `video` / `audio` | `serpent-thumb` + FFmpeg 外挂 |
//! | `cubby.model` | `serpent-model` 的 CPU 软光栅 |
//! | `cubby.pdf` | Windows.Data.Pdf（系统自带） |
//! | `cubby.text` | 前若干行排成一页 |
//! | `cubby.font` | ab_glyph 样张 |
//! | `cubby.zip` | 卡片不出图，列目录由查看器做 |
//! | 兜底 | 资源管理器的缩略图接口 |

use std::path::Path;
use std::sync::OnceLock;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use image::{DynamicImage, Rgba, RgbaImage};
use serpent_core::media::normalize_extension;
use serpent_core::MediaKind;

use crate::formats::{self, Request};

/// `image` crate 能解、但不在 serpent-thumb 清单里的格式。
const EXTRA_RASTER: &[&str] = &["hdr", "dds", "qoi", "ppm", "pgm", "pbm", "pam", "pnm", "ff"];
/// 浮点图：要先做色调映射，不能直接截断成 8 位。
const FLOAT_IMAGES: &[&str] = &["exr", "hdr"];

pub fn ext_of(path: &Path) -> String {
    normalize_extension(&path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
}

// ---------------------------------------------------------------- 唯一入口

/// 生成长边不超过 `edge` 的缩略图。失败返回 `None`（卡片显示格式徽标）。
pub fn thumbnail(source: &Path, kind: MediaKind, edge: u32, scratch: &Path, id: &str) -> Option<DynamicImage> {
    let request = Request { path: source, kind, edge, scratch, id, full: false };
    formats::render(&request).ok().map(|image| fit(image, edge))
}

// ---------------------------------------------------------------- 内置插件实现

/// 位图 / GIF 首帧。
pub fn plugin_image(request: &Request) -> Option<DynamicImage> {
    let ext = ext_of(request.path);
    let ext = ext.as_str();
    // 浮点图直接在目标尺寸上解（不先整张解成 f32 再缩，大图会直接爆内存）。
    if FLOAT_IMAGES.contains(&ext) {
        // 带 Cryptomatte manifest 的 EXR 显示「每个对象一种颜色」的官方式预览：
        // 它的 RGB 层是 AOV 数据，色调映射出来常常是黑的或一片糊，看不出内容。
        if ext == "exr" {
            if let Some(image) = crate::cry::manifest_preview(request.path, request.edge) {
                return Some(image);
            }
        }
        return decode_hdr(request.path, request.edge).ok();
    }
    if EXTRA_RASTER.contains(&ext) {
        return decode_raster(request.path).ok().map(|image| fit(image, request.edge));
    }
    // 看大图时优先解原图（缩略图管线会先缩到 448 再放大，糊）。
    if request.full {
        if let Ok(image) = decode_raster(request.path) {
            return Some(image);
        }
    }
    serpent_thumb::generate(request.path, request.id, request.scratch, request.edge)
        .ok()
        .and_then(|thumb| image::open(request.scratch.join(thumb.file_name)).ok())
}

pub fn plugin_svg(request: &Request) -> Option<DynamicImage> {
    // 矢量图放大到纹理上限没有意义，还会拖慢渲染，封顶 2048。
    let edge = if request.full { request.edge.min(2048) } else { request.edge };
    render_svg(request.path, edge.max(1)).ok()
}

pub fn plugin_psd(request: &Request) -> Option<DynamicImage> {
    let picture = serpent_thumb::psd::decode_file(request.path).ok()?;
    Some(fit(picture.to_dynamic(), request.edge))
}

pub fn plugin_raw(request: &Request) -> Option<DynamicImage> {
    // 原生解码按目标尺寸直接做整数倍合并，不会先铺满传感器尺寸再缩。
    let raw = serpent_thumb::raw::decode_best(request.path, request.edge.max(16)).ok()?;
    Some(fit(raw.to_dynamic(), request.edge))
}

/// 视频抽帧 / 音频波形 / AVIF：都要 FFmpeg。
pub fn plugin_ffmpeg(request: &Request) -> Option<DynamicImage> {
    let thumb = serpent_thumb::generate(request.path, request.id, request.scratch, request.edge).ok()?;
    image::open(request.scratch.join(thumb.file_name)).ok()
}

/// Blender `.blend`：直接取文件内嵌的 `TEST` 预览块，不渲染模型（没有 Blender 环境）。
pub fn plugin_blend(request: &Request) -> Option<DynamicImage> {
    crate::blend_thumb::extract(request.path)
}

pub fn plugin_model(request: &Request) -> Option<DynamicImage> {
    let mesh = serpent_model::load(request.path).ok()?;
    let edge = request.edge.max(16);
    let options = serpent_model::RenderOptions {
        width: edge,
        height: edge,
        camera: serpent_model::Camera::fit(&mesh.bounds()),
        mode: serpent_model::DisplayMode::Pbr,
        environment: None,
        env_background: false,
        background: [236, 238, 241],
        ground: false,
        exposure: 1.0,
        tuning: Default::default(),
    };
    Some(DynamicImage::ImageRgba8(serpent_model::render_transparent(&mesh, &options)))
}

#[cfg(test)]
mod ts_video_tests {
    use super::*;

    /// 手动验收：`CUBBY_TS_SAMPLE=<clip.ts> cargo test -p cubby-gpui ts_video_probe -- --ignored --nocapture`
    ///
    /// 覆盖「内容嗅探 → 视频缩略图 → 查看器播放」整条链，需要本机有 FFmpeg。
    #[test]
    #[ignore]
    fn ts_video_probe() {
        let Ok(sample) = std::env::var("CUBBY_TS_SAMPLE") else { return };
        let path = std::path::PathBuf::from(sample);
        assert_eq!(serpent_core::media::detect_media_type_for_file(&path), MediaKind::Video);
        // 同名扩展名的源码仍必须是文本。
        let script = path.with_file_name("typescript-sample.ts");
        std::fs::write(&script, b"export const answer = 42;\n").unwrap();
        assert_eq!(serpent_core::media::detect_media_type_for_file(&script), MediaKind::Text);

        let scratch = std::env::temp_dir().join("cubby-ts-probe");
        std::fs::create_dir_all(&scratch).unwrap();
        let image = thumbnail(&path, MediaKind::Video, 320, &scratch, "ts-probe")
            .expect("MPEG-TS 应能抽出封面");
        println!("缩略图 {}x{}", image.width(), image.height());
        assert!(image.width() > 0 && image.height() > 0);

        let loaded = crate::preview::load(
            &path,
            &scratch,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .expect("查看器应能加载 .ts 视频");
        assert!(
            matches!(loaded, crate::preview::Loaded::Media(_)),
            ".ts 视频必须走播放器，而不是文本查看器"
        );

        let output = std::path::PathBuf::from("../../build-logs/ts-check");
        std::fs::create_dir_all(&output).unwrap();
        image.save(output.join("thumb.png")).unwrap();
        std::fs::remove_file(&script).ok();
        println!("探针输出：{}", output.display());
    }
}

#[cfg(test)]
mod model_thumbnail_tests {
    use super::*;

    #[test]
    fn model_card_has_no_opaque_background() {
        let mesh = crate::pbr_panel::sphere(24, 16);
        let options = serpent_model::RenderOptions {
            width: 96, height: 96,
            camera: serpent_model::Camera::fit(&mesh.bounds()),
            mode: serpent_model::DisplayMode::Pbr, environment: None, env_background: false,
            background: [236, 238, 241], ground: false, exposure: 1.0, tuning: Default::default()
        };
        let image = serpent_model::render_transparent(&mesh, &options);
        assert_eq!(image.get_pixel(0, 1).0, [0, 0, 0, 0]);
        assert!(image.pixels().any(|pixel| pixel[3] == 255));
    }

    #[test]
    fn model_card_cache_roundtrip_preserves_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("cube.obj");
        std::fs::copy("../serpent-model/tests/fixtures/cube.obj", &source).unwrap();
        let request = Request {
            path: &source, kind: serpent_core::MediaKind::Model,
            edge: 320, scratch: dir.path(), id: "transparent-model-test", full: false,
        };
        let original = formats::render(&request).unwrap();
        assert!(original.to_rgba8().pixels().any(|pixel| pixel[3] == 0), "入口应输出透明背景");
        assert!(original.to_rgba8().pixels().any(|pixel| pixel[3] == 255), "模型本体不应丢失");
        let file = dir.path().join("cached.320.png");
        original.save(&file).unwrap();
        let mut cached = image::open(&file).unwrap().into_rgba8();
        assert!(cached.pixels().any(|pixel| pixel[3] == 0));
        assert!(cached.pixels().any(|pixel| pixel[3] == 255));
        for pixel in cached.pixels_mut() { pixel.0.swap(0, 2); }
        assert!(cached.pixels().any(|pixel| pixel[3] == 0), "主线程交换 R/B 时必须保留 Alpha");
    }
}

pub fn plugin_pdf(request: &Request) -> Option<DynamicImage> {
    // `.ai` 只有「PDF 兼容」那种才能本地渲染：Illustrator 另存时没勾
    // 「创建 PDF 兼容文件」的话，文件是原生 AI / EPS，本机没有解码器
    //（要靠 Illustrator 或 Ghostscript）。这里先挡掉，省得白等一次 WinRT 报错。
    if ext_of(request.path) == "ai" && !ai_is_pdf(request.path) {
        return None;
    }
    crate::winshell::pdf_page(request.path, 0, request.edge).ok()
}

/// 这个 `.ai` 是否「PDF 兼容」（文件头是 `%PDF-`）。
pub fn ai_is_pdf(source: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 5];
    match std::fs::File::open(source).and_then(|mut file| file.read_exact(&mut head)) {
        Ok(()) => &head == b"%PDF-",
        Err(_) => false,
    }
}

/// 缩略图失败时给用户看的原因（写进「缩略图失败」列表）。
///
/// 别再只说「此文件无法生成缩略图」——用户看不出是格式不支持、文件坏了，
/// 还是本来可以救（比如 `.ai` 没存成 PDF 兼容）。
pub fn thumbnail_failure_hint(source: &Path) -> String {
    if ext_of(source) == "ai" && !ai_is_pdf(source) {
        return "这个 .ai 不是「PDF 兼容」格式，本地无法预览；\
                在 Illustrator 里另存时勾上「创建 PDF 兼容文件」即可"
            .into();
    }
    "此文件无法生成缩略图".into()
}

/// 调色 LUT：把内置参考图刷上它。
///
/// LUT 本身不是图，用户要看的永远是「套上去之后画面变成什么样」，
/// 所以卡片和查看器拿到的都是同一张参考图的效果图。
pub fn plugin_lut(request: &Request) -> Option<DynamicImage> {
    let lut = serpent_lut::parse_file(request.path).ok()?;
    Some(serpent_lut::preview(&lut, request.edge))
}

pub fn plugin_text(request: &Request) -> Option<DynamicImage> {
    text_page(request.path, request.edge).ok()
}

pub fn plugin_font(request: &Request) -> Option<DynamicImage> {
    font_specimen(request.path, request.edge, request.full).ok()
}

/// IES 光域网：把配光数据画成「一盏灯洗一面墙」的圆角矩形光预览（见 `crate::ies`）。
pub fn plugin_ies(request: &Request) -> Option<DynamicImage> {
    crate::ies::preview(request.path, request.edge).ok()
}

/// ZIP 在卡片上不出图（查看器自己列目录）。
pub fn plugin_none(_: &Request) -> Option<DynamicImage> {
    None
}

/// 兜底：资源管理器自己能出缩略图的格式（AI、没装 FFmpeg 时的视频……）。
pub fn plugin_shell(request: &Request) -> Option<DynamicImage> {
    crate::winshell::shell_thumbnail(request.path, request.edge).ok()
}

// ---------------------------------------------------------------- 工具

/// 等比缩到长边 `edge` 以内，只缩不放。
pub fn fit(image: DynamicImage, edge: u32) -> DynamicImage {
    if image.width().max(image.height()) <= edge {
        image
    } else {
        image.resize(edge, edge, image::imageops::FilterType::Triangle)
    }
}
// ---------------------------------------------------------------- 解码

/// 按魔数嗅探解码；浮点图做线性 → sRGB 转换，免得整张发白或发黑。
///
/// EXIF 方向交给 `serpent_thumb::decode_oriented`：查看器和卡片必须用同一套
/// 「该怎么看」，否则同一张竖拍照片在卡片上是横的、点开又变回竖的。
///
/// **浮点图不走这条路**：`image` 会把整张解成 f32（每像素 16 字节），
/// 一张 8K 的 EXR 光解码缓冲就 500 MB 起步（用户 2026-11-21 撞上
/// 「浮点图超过 512 MiB 解码限制」）。这里直接转 [`decode_hdr`]，边解边缩。
pub fn decode_raster(source: &Path) -> Result<DynamicImage, String> {
    let ext = ext_of(source);
    if FLOAT_IMAGES.contains(&ext.as_str()) {
        // Cryptomatte EXR 走对象彩色预览，而不是把 AOV 数据当照片做色调映射。
        if ext == "exr" {
            if let Some(image) = crate::cry::manifest_preview(source, 2048) {
                return Ok(image);
            }
        }
        return decode_hdr(source, 4096);
    }
    let image = serpent_thumb::decode_oriented(source).map_err(|e| e.to_string())?;
    Ok(match image {
        DynamicImage::ImageRgb32F(_) | DynamicImage::ImageRgba32F(_) => tonemap(&image),
        other => other,
    })
}

/// 浮点图（EXR / Radiance HDR）预览：**边解码边降采样**，内存只跟输出尺寸有关。
///
/// 源图再大，占的也只有「目标长边 ≤ `edge` 的累加缓冲」：每输出像素存 3 个 f32 的
/// 和 + 1 个计数，8K 源缩到 4096 也就 ~170 MB，缩到缩略图尺寸是几百 KB。
/// 采样用盒式平均（不是抽点），缩小后不会有锯齿，也不会出现「只有四分之一画面」。
pub fn decode_hdr(source: &Path, edge: u32) -> Result<DynamicImage, String> {
    Ok(decode_hdr_linear(source, edge)?.finish(0.0))
}

/// EXR/HDR 的**线性**预览数据：降采样后的浮点累加结果。
///
/// 留着它就能让「曝光」滑块只重跑色调映射（几十毫秒），不必每拖一格都重读整份
/// EXR（大文件几百毫秒起步）。用户 2026-12-08：「exr hdr 工具栏添加临时曝光调整，
/// 不改原始图像」——曝光只是这套线性数据的一个显示参数，磁盘上的文件一个字节都不动。
#[derive(Debug, Clone)]
pub struct HdrPreview {
    pub width: u32,
    pub height: u32,
    sum: Vec<[f32; 3]>,
    count: Vec<u32>,
}

impl HdrPreview {
    /// 按曝光值（EV，0 = 原样）生成 8 位预览。
    pub fn finish(&self, exposure_ev: f32) -> DynamicImage {
        let gain = 2f32.powf(exposure_ev.clamp(-12.0, 12.0));
        let mut out = RgbaImage::new(self.width.max(1), self.height.max(1));
        for ((pixel, sum), count) in out.pixels_mut().zip(self.sum.iter()).zip(self.count.iter()) {
            let n = (*count).max(1) as f32;
            *pixel = Rgba([
                tone_channel(sum[0] / n * gain),
                tone_channel(sum[1] / n * gain),
                tone_channel(sum[2] / n * gain),
                255,
            ]);
        }
        DynamicImage::ImageRgba8(out)
    }
}

/// 解 EXR/HDR 到线性预览数据（不做色调映射）。
pub fn decode_hdr_linear(source: &Path, edge: u32) -> Result<HdrPreview, String> {
    let edge = edge.clamp(1, 16_384);
    let ext = ext_of(source);
    let accumulator = if ext == "exr" { read_exr(source, edge)? } else { read_radiance(source, edge)? };
    Ok(HdrPreview {
        width: accumulator.width as u32,
        height: accumulator.height as u32,
        sum: accumulator.sum,
        count: accumulator.count,
    })
}

/// 降采样累加器：源像素按比例落到输出格子里累加，最后取平均再 tonemap。
struct RgbaAcc {
    width: usize,
    height: usize,
    /// 输出格 / 源格（每个源像素乘这个比例得到输出坐标）。
    sx: f64,
    sy: f64,
    sum: Vec<[f32; 3]>,
    count: Vec<u32>,
}

impl RgbaAcc {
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
            count: vec![0; width * height],
        }
    }
    /// 把一个源像素（线性浮点 RGB）累加到它对应的输出格。
    #[inline]
    fn add(&mut self, x: usize, y: usize, rgb: [f32; 3]) {
        // 落在格子中心：`sx == 1` 时 (x+0.5) as usize == x，不缩也不会偏移。
        let ox = (((x as f64 + 0.5) * self.sx) as usize).min(self.width - 1);
        let oy = (((y as f64 + 0.5) * self.sy) as usize).min(self.height - 1);
        let slot = oy * self.width + ox;
        let target = &mut self.sum[slot];
        target[0] += rgb[0];
        target[1] += rgb[1];
        target[2] += rgb[2];
        self.count[slot] += 1;
    }
}

/// 线性浮点 → sRGB 8 位：轻度 Reinhard 压高光，再按 sRGB 曲线编码。
fn tone_channel(v: f32) -> u8 {
    let v = if v.is_finite() { v.max(0.0) } else { 0.0 };
    let v = v / (1.0 + v * 0.15);
    let s = if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
    (s.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// EXR：`exr` 的通道访客按块流式解码，我们只把需要的像素往累加器里塞。
fn read_exr(source: &Path, edge: u32) -> Result<RgbaAcc, String> {
    use exr::prelude as exr;
    let image = exr::read_first_rgba_layer_from_file(
        source,
        move |resolution: exr::Vec2<usize>, _channels| RgbaAcc::new(resolution.0, resolution.1, edge),
        |accumulator: &mut RgbaAcc, position: exr::Vec2<usize>, (r, g, b, _a): (f32, f32, f32, f32)| {
            accumulator.add(position.0, position.1, [r, g, b]);
        },
    )
    .map_err(|e| format!("EXR 解码失败：{e}"))?;
    Ok(image.layer_data.channel_data.pixels)
}

/// Radiance HDR：整份格式只有「表头 + 逐行 RGBE」，自己解比先整张解成 f32 省得多。
fn read_radiance(source: &Path, edge: u32) -> Result<RgbaAcc, String> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(source).map_err(|e| format!("打不开 HDR：{e}"))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut read_line = |reader: &mut BufReader<std::fs::File>, line: &mut Vec<u8>| -> Result<(), String> {
        line.clear();
        reader.read_until(b'\n', line).map_err(|e| format!("HDR 表头读取失败：{e}"))?;
        while line.last().is_some_and(|c| *c == b'\n' || *c == b'\r') {
            line.pop();
        }
        Ok(())
    };
    read_line(&mut reader, &mut line)?;
    if !(line.starts_with(b"#?RADIANCE") || line.starts_with(b"#?RGBE")) {
        return Err("不是 Radiance HDR（缺少 #?RADIANCE 签名）".into());
    }
    // 表头：一行一个 `KEY=VALUE`，空行结束。
    loop {
        read_line(&mut reader, &mut line)?;
        if line.is_empty() {
            break;
        }
        if line.len() > 8192 {
            return Err("HDR 表头异常（单行过长）".into());
        }
    }
    // 分辨率行：`-Y 1024 +X 2048`（Y 在前的老写法也认）。
    read_line(&mut reader, &mut line)?;
    let text = String::from_utf8_lossy(&line).to_string();
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.len() != 4 {
        return Err(format!("HDR 分辨率行无法解析：{text}"));
    }
    let (first_axis, first_len) = (tokens[0], tokens[1]);
    let (second_axis, second_len) = (tokens[2], tokens[3]);
    let parse = |value: &str| value.parse::<usize>().map_err(|_| format!("HDR 分辨率无效：{text}"));
    let axis_of = |token: &str| token.trim_start_matches(['+', '-']).to_ascii_uppercase();
    let (width, height, flip_y, flip_x) = match (axis_of(first_axis).as_str(), axis_of(second_axis).as_str()) {
        // 标准写法：`-Y 高 +X 宽`（-Y = 从上往下，+X = 从左往右）。
        ("Y", "X") => (parse(second_len)?, parse(first_len)?, first_axis.starts_with('+'), second_axis.starts_with('-')),
        ("X", "Y") => (parse(first_len)?, parse(second_len)?, second_axis.starts_with('+'), first_axis.starts_with('-')),
        _ => return Err(format!("HDR 分辨率行无法解析：{text}")),
    };
    if width == 0 || height == 0 {
        return Err("HDR 分辨率为零".into());
    }

    let mut accumulator = RgbaAcc::new(width, height, edge);
    let mut row = vec![0u8; width * 4];
    for file_row in 0..height {
        read_scanline(&mut reader, &mut row, width)?;
        let y = if flip_y { height - 1 - file_row } else { file_row };
        for x in 0..width {
            let px = &row[x * 4..x * 4 + 4];
            let column = if flip_x { width - 1 - x } else { x };
            accumulator.add(column, y, rgbe_to_linear(px));
        }
    }
    Ok(accumulator)
}

/// 读一行 RGBE：新式（1,1,hi,lo + 4 段 RLE）与老式（裸 4 字节/像素）。
fn read_scanline(reader: &mut impl std::io::BufRead, row: &mut [u8], width: usize) -> Result<(), String> {
    if width < 8 || width > 0x7fff {
        reader.read_exact(row).map_err(|e| format!("HDR 像素数据不完整：{e}"))?;
        return Ok(());
    }
    let mut head = [0u8; 4];
    reader.read_exact(&mut head).map_err(|e| format!("HDR 扫描行读取失败：{e}"))?;
    if head[0] == 2 && head[1] == 2 && ((usize::from(head[2]) << 8) | usize::from(head[3])) == width {
        for channel in 0..4 {
            let mut x = 0usize;
            while x < width {
                let mut count = [0u8; 1];
                reader.read_exact(&mut count).map_err(|e| format!("HDR RLE 长度读取失败：{e}"))?;
                let count = usize::from(count[0]);
                if count > 128 {
                    let mut value = [0u8; 1];
                    reader.read_exact(&mut value).map_err(|e| format!("HDR RLE 数据读取失败：{e}"))?;
                    for _ in 0..(count - 128) {
                        if x >= width { break; }
                        row[x * 4 + channel] = value[0];
                        x += 1;
                    }
                } else {
                    if count == 0 { return Err("HDR RLE 段长度为 0".into()); }
                    for _ in 0..count {
                        if x >= width { break; }
                        let mut value = [0u8; 1];
                        reader.read_exact(&mut value).map_err(|e| format!("HDR RLE 数据读取失败：{e}"))?;
                        row[x * 4 + channel] = value[0];
                        x += 1;
                    }
                }
            }
        }
        return Ok(());
    }
    // 老式：那 4 个字节就是第一个像素，后面照抄。
    row[0..4].copy_from_slice(&head);
    if width > 1 {
        reader.read_exact(&mut row[4..]).map_err(|e| format!("HDR 像素数据不完整：{e}"))?;
    }
    Ok(())
}

/// RGBE → 线性浮点 RGB（Radiance 约定：`c/256 · 2^(e-128)`）。
///
/// 指数只有 256 种取值，查表比每像素 `powi` 快一个量级（8K 图 3300 万像素，
/// 每像素一次 `powi` 就是 1 秒多的纯浪费）。
fn rgbe_to_linear(px: &[u8]) -> [f32; 3] {
    if px[3] == 0 {
        return [0.0, 0.0, 0.0];
    }
    let scale = EXPONENTS[usize::from(px[3])];
    [f32::from(px[0]) * scale, f32::from(px[1]) * scale, f32::from(px[2]) * scale]
}

/// `EXPONENTS[e] = 2^(e-136)`，e 是 RGBE 的指数字节。
static EXPONENTS: [f32; 256] = {
    let mut table = [0.0f32; 256];
    let mut e = 0;
    while e < 256 {
        table[e] = f32::from_bits((((e as i32 - 136) + 127) as u32) << 23);
        e += 1;
    }
    table
};

fn tonemap(image: &DynamicImage) -> DynamicImage {
    let float = image.to_rgba32f();
    let mut out = RgbaImage::new(float.width(), float.height());
    for (source, target) in float.pixels().zip(out.pixels_mut()) {
        let alpha = (source[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        *target = Rgba([tone_channel(source[0]), tone_channel(source[1]), tone_channel(source[2]), alpha]);
    }
    DynamicImage::ImageRgba8(out)
}

// ---------------------------------------------------------------- SVG

pub fn render_svg(source: &Path, edge: u32) -> Result<DynamicImage, String> {
    let data = std::fs::read(source).map_err(|e| e.to_string())?;
    let mut options = resvg::usvg::Options {
        resources_dir: source.parent().map(Path::to_path_buf),
        ..Default::default()
    };
    options.fontdb_mut().load_system_fonts();
    let tree = resvg::usvg::Tree::from_data(&data, &options).map_err(|e| e.to_string())?;
    let size = tree.size();
    let scale = edge as f32 / size.width().max(size.height()).max(1.0);
    let width = ((size.width() * scale).round() as u32).max(1);
    let height = ((size.height() * scale).round() as u32).max(1);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height).ok_or("SVG 尺寸无效")?;
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    // tiny-skia 是预乘 alpha，转回直通 alpha。
    let mut image = RgbaImage::new(width, height);
    for (pixel, target) in pixmap.pixels().iter().zip(image.pixels_mut()) {
        let c = pixel.demultiply();
        *target = Rgba([c.red(), c.green(), c.blue(), c.alpha()]);
    }
    Ok(DynamicImage::ImageRgba8(image))
}
// ---------------------------------------------------------------- 文字排版

/// 系统中文字体，给文本页与字体样张里的说明文字用。
fn ui_font() -> Option<&'static FontVec> {
    static FONT: OnceLock<Option<FontVec>> = OnceLock::new();
    FONT.get_or_init(|| {
        [r"C:\Windows\Fonts\Deng.ttf", r"C:\Windows\Fonts\msyh.ttc", r"C:\Windows\Fonts\simhei.ttf"]
            .iter()
            .find_map(|path| std::fs::read(path).ok().and_then(|d| FontVec::try_from_vec(d).ok()))
    })
    .as_ref()
}

fn load_font(source: &Path) -> Result<FontVec, String> {
    let data = std::fs::read(source).map_err(|e| e.to_string())?;
    FontVec::try_from_vec_and_index(data, 0).map_err(|e| e.to_string())
}

/// 在 `image` 上从 (x, y) 画一行字，超过 `max_x` 截断。返回行高。
fn draw_line(image: &mut RgbaImage, font: &FontVec, px: f32, x: f32, y: f32, max_x: f32, text: &str, color: [u8; 3]) -> f32 {
    let scaled = font.as_scaled(PxScale::from(px));
    let baseline = y + scaled.ascent();
    let mut caret = x;
    let mut previous = None;
    for ch in text.chars() {
        if ch == '\t' {
            caret += scaled.h_advance(font.glyph_id(' ')) * 4.0;
            continue;
        }
        let id = font.glyph_id(ch);
        if let Some(prev) = previous {
            caret += scaled.kern(prev, id);
        }
        let advance = scaled.h_advance(id);
        if caret + advance > max_x {
            break;
        }
        let glyph = id.with_scale_and_position(PxScale::from(px), ab_glyph::point(caret, baseline));
        if let Some(outline) = font.outline_glyph(glyph) {
            let bounds = outline.px_bounds();
            outline.draw(|gx, gy, coverage| {
                let px = bounds.min.x as i32 + gx as i32;
                let py = bounds.min.y as i32 + gy as i32;
                if px < 0 || py < 0 || px >= image.width() as i32 || py >= image.height() as i32 {
                    return;
                }
                let target = image.get_pixel_mut(px as u32, py as u32);
                for c in 0..3 {
                    let base = f32::from(target[c]);
                    target[c] = (base + (f32::from(color[c]) - base) * coverage.min(1.0)) as u8;
                }
            });
        }
        caret += advance;
        previous = Some(id);
    }
    scaled.height() + scaled.line_gap()
}

/// 字体样张。`full` 时额外加多种字号和完整字母表（查看器用）。
pub fn font_specimen(source: &Path, edge: u32, full: bool) -> Result<DynamicImage, String> {
    let font = load_font(source)?;
    let width = edge;
    let height = if full { edge * 3 / 4 } else { edge * 9 / 16 };
    let mut image = RgbaImage::from_pixel(width, height, Rgba([250, 250, 250, 255]));
    let w = width as f32;
    let pad = w * 0.06;
    let max_x = w - pad;
    let has_cjk = font.glyph_id('永').0 != 0;
    let mut y = pad * 0.6;
    y += draw_line(&mut image, &font, w * 0.2, pad, y, max_x, if has_cjk { "Aa 永" } else { "Aa" }, [30, 32, 36]);
    let sample = if has_cjk { "敏捷的狐狸 The quick brown fox" } else { "The quick brown fox jumps" };
    y += draw_line(&mut image, &font, w * 0.065, pad, y, max_x, sample, [60, 64, 70]);
    if full {
        for (size, text) in [
            (0.045, "ABCDEFGHIJKLMNOPQRSTUVWXYZ"),
            (0.045, "abcdefghijklmnopqrstuvwxyz"),
            (0.045, "0123456789 !@#$%&*()[]{}?"),
            (0.03, sample),
            (0.022, sample),
        ] {
            y += draw_line(&mut image, &font, w * size as f32, pad, y, max_x, text, [50, 54, 60]) + 4.0;
        }
    }
    let name = source.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if let Some(label) = ui_font() {
        draw_line(&mut image, label, w * 0.045, pad, height as f32 - w * 0.08, max_x, &name, [140, 144, 150]);
    }
    Ok(DynamicImage::ImageRgba8(image))
}

/// 文本 / 代码的前若干行，排成一页「纸」。
pub fn text_page(source: &Path, edge: u32) -> Result<DynamicImage, String> {
    let font = ui_font().ok_or("系统里没有可用的中文字体")?;
    let text = read_text_head(source, 6000)?;
    let width = edge;
    let height = edge * 4 / 3;
    let mut image = RgbaImage::from_pixel(width, height, Rgba([252, 252, 250, 255]));
    let pad = 10.0;
    let px = (edge as f32 / 20.0).max(9.0);
    let mut y = pad;
    for line in text.lines() {
        if y > height as f32 - px {
            break;
        }
        y += draw_line(&mut image, font, px, pad, y, width as f32 - pad, line, [55, 60, 68]);
    }
    Ok(DynamicImage::ImageRgba8(image))
}

/// 读文件开头 `limit` 字节并按 UTF-8 / UTF-16 / GBK 宽容解码。
pub fn read_text_head(source: &Path, limit: usize) -> Result<String, String> {
    use std::io::Read;
    let mut buffer = Vec::new();
    std::fs::File::open(source)
        .map_err(|e| e.to_string())?
        .take(limit as u64)
        .read_to_end(&mut buffer)
        .map_err(|e| e.to_string())?;
    if buffer.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = buffer[2..].chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect();
        return Ok(String::from_utf16_lossy(&units));
    }
    let body = buffer.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&buffer);
    Ok(String::from_utf8_lossy(body).replace('\r', ""))
}

// ---------------------------------------------------------------- 主色

/// 从缩略图提取最多 `count` 个主色（粗量化 + 计数），按占比排序。
pub fn palette(image: &DynamicImage, count: usize) -> Vec<[u8; 3]> {
    // 只缩不放：小图放大会在色块交界插出混合色，被误计成主色。
    let small = if image.width() > 64 || image.height() > 64 {
        image.thumbnail(64, 64).to_rgba8()
    } else {
        image.to_rgba8()
    };
    let mut buckets: std::collections::HashMap<u16, (u32, [u32; 3])> = std::collections::HashMap::new();
    for pixel in small.pixels() {
        if pixel[3] < 128 {
            continue;
        }
        let key = (u16::from(pixel[0] >> 4) << 8) | (u16::from(pixel[1] >> 4) << 4) | u16::from(pixel[2] >> 4);
        let slot = buckets.entry(key).or_insert((0, [0; 3]));
        slot.0 += 1;
        for c in 0..3 {
            slot.1[c] += u32::from(pixel[c]);
        }
    }
    let mut sorted: Vec<_> = buckets.into_values().collect();
    sorted.sort_by(|a, b| b.0.cmp(&a.0));
    let mut colors: Vec<[u8; 3]> = Vec::new();
    for (n, sum) in sorted {
        let color = [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8];
        // 和已选颜色太接近的跳过，否则五个色块全是同一种灰。
        let distinct = colors.iter().all(|c| {
            (0..3).map(|i| (i32::from(c[i]) - i32::from(color[i])).abs()).sum::<i32>() > 60
        });
        if distinct {
            colors.push(color);
        }
        if colors.len() == count {
            break;
        }
    }
    colors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_rasterizes_to_the_requested_edge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("icon.svg");
        std::fs::write(&path, br#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"><rect width="20" height="10" fill="red"/></svg>"#).unwrap();
        let image = render_svg(&path, 200).unwrap();
        assert_eq!((image.width(), image.height()), (200, 100));
        assert_eq!(image.to_rgba8().get_pixel(100, 50).0, [255, 0, 0, 255]);
    }

    #[test]
    fn float_images_are_tonemapped_not_clipped() {
        let mut float = image::Rgb32FImage::new(2, 1);
        float.put_pixel(0, 0, image::Rgb([0.18, 0.18, 0.18]));
        float.put_pixel(1, 0, image::Rgb([40.0, 40.0, 40.0]));
        let out = tonemap(&DynamicImage::ImageRgb32F(float)).to_rgba8();
        let mid = out.get_pixel(0, 0)[0];
        assert!((100..140).contains(&mid), "18% 灰应落在中间调，实际 {mid}");
        assert_eq!(out.get_pixel(1, 0)[0], 255);
    }

    /// 无头探针：`CUBBY_HDR_PROBE=a.hdr;b.exr` + `cargo test ... decode_hdr_probe -- --ignored --nocapture`。
    /// 只为量「大文件能不能解、解出来多大、多久」，顺便看内存峰值（任务管理器/`Get-Process`）。
    #[test]
    #[ignore]
    fn decode_hdr_probe() {
        let Ok(list) = std::env::var("CUBBY_HDR_PROBE") else { return };
        for path in list.split(';').filter(|p| !p.trim().is_empty()) {
            let path = std::path::Path::new(path.trim());
            let started = std::time::Instant::now();
            match decode_hdr(path, 4096) {
                Ok(image) => println!("OK {} -> {}x{} in {:?}", path.display(), image.width(), image.height(), started.elapsed()),
                Err(error) => println!("ERR {} -> {error}", path.display()),
            }
        }
    }

    /// 浮点图预览要「边解边缩」：源图比目标大，输出就得是目标尺寸，
    /// 而且缩小是盒式平均（四块颜色混一半），不是只取左上角那一块。
    #[test]
    fn hdr_preview_downscales_while_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quad.hdr");
        // 4×4 一共 16 个像素，0.25 一组、1.0 一组：缩到 2×2 时每个输出格应得平均。
        let mut pixels = Vec::with_capacity(16);
        for y in 0..4 {
            for x in 0..4 {
                let value = if (x / 2 + y / 2) % 2 == 0 { 0.25 } else { 1.0 };
                pixels.push(image::Rgb([value, value, value]));
            }
        }
        let file = std::fs::File::create(&path).unwrap();
        image::codecs::hdr::HdrEncoder::new(std::io::BufWriter::new(file))
            .encode(&pixels, 4, 4)
            .unwrap();
        let preview = decode_hdr(&path, 2).unwrap().to_rgba8();
        assert_eq!(preview.dimensions(), (2, 2), "应按目标长边缩小");
        // 每个输出格是四种颜色之一（0.25 或 1.0）的平均前两格是 0.25 组。
        let sample = preview.get_pixel(0, 0)[0];
        // 0.25 线性 → Reinhard + sRGB ≈ 135；1.0 → ≈ 240。RGBE 量化有 1% 误差。
        assert!((120..150).contains(&sample), "0.25 线性应落在中灰，实际 {sample}");
        assert!(preview.get_pixel(1, 0)[0] > 220, "1.0 那一格必须接近白");
    }

    /// EXR 走 `exr` 的流式访客：尺寸、亮度方向都要对（以前整张解成 f32 会顶到内存闸门）。
    #[test]
    fn exr_preview_downscales_while_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quad.exr");
        let mut float = image::Rgba32FImage::new(4, 4);
        for y in 0..4 {
            for x in 0..4 {
                let value = if x < 2 { 0.05 } else { 2.0 };
                float.put_pixel(x as u32, y as u32, image::Rgba([value, value, value, 1.0]));
            }
        }
        DynamicImage::ImageRgba32F(float)
            .save_with_format(&path, image::ImageFormat::OpenExr)
            .unwrap();
        let preview = decode_hdr(&path, 2).unwrap().to_rgba8();
        assert_eq!(preview.dimensions(), (2, 2));
        let left = preview.get_pixel(0, 0)[0];
        let right = preview.get_pixel(1, 0)[0];
        // 0.05 线性 ≈ 63；2.0 已经压到纯白。
        assert!(left < 90, "暗的一半要暗，实际 {left}");
        assert!(right > 220, "高光的一侧要接近白，实际 {right}");
    }

    #[test]
    fn palette_returns_distinct_dominant_colors() {
        let mut image = RgbaImage::from_pixel(10, 10, Rgba([200, 30, 30, 255]));
        for x in 0..3 {
            for y in 0..10 {
                image.put_pixel(x, y, Rgba([20, 20, 220, 255]));
            }
        }
        let colors = palette(&DynamicImage::ImageRgba8(image), 5);
        assert_eq!(colors.len(), 2);
        assert!(colors[0][0] > 150, "红色占多数，应排第一");
    }

    #[test]
    fn text_head_strips_bom_and_cr() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"\xEF\xBB\xBFline1\r\nline2").unwrap();
        assert_eq!(read_text_head(&path, 100).unwrap(), "line1\nline2");
    }
}

#[cfg(test)]
mod ai_pdf_compat_tests {
    use super::*;
    use std::io::Write;

    fn temp_ai(bytes: &[u8], tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("cubby-ai-{}-{tag}.ai", std::process::id()));
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(bytes).unwrap();
        path
    }

    #[test]
    fn pdf_compatible_ai_is_recognised() {
        let path = temp_ai(b"%PDF-1.6\n%...", "pdf");
        assert!(ai_is_pdf(&path), "以 %PDF- 开头的 .ai 应被认作 PDF 兼容");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn native_or_eps_ai_is_not_pdf() {
        let path = temp_ai(b"%!PS-Adobe-3.0 EPSF-3.0\n", "eps");
        assert!(!ai_is_pdf(&path));
        // 失败原因要可操作：告诉用户去勾「创建 PDF 兼容文件」，而不是只说"无法生成缩略图"。
        let hint = thumbnail_failure_hint(&path);
        assert!(hint.contains("PDF 兼容"), "提示应说明原因，实际：{hint}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn other_formats_keep_the_generic_hint() {
        let path = std::env::temp_dir().join(format!("cubby-ai-{}-x.png", std::process::id()));
        std::fs::write(&path, b"not an image").unwrap();
        assert!(!thumbnail_failure_hint(&path).contains("PDF 兼容"));
        std::fs::remove_file(&path).ok();
    }
}