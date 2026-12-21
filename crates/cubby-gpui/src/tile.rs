//! 拼贴：把多张图片按「版式」拼成一张图。
//!
//! 和参考画布是两件事：画布是自由摆放（每张保持自己的比例、可以重叠），
//! 拼贴是**版式**——一组铺满画布的格子，图片按 `cover` 裁切填满。
//!
//! 版式用归一化矩形描述（`0..1` 正好铺满，不留缝），缝隙 / 边距 / 圆角由
//! [`Style`] 在渲染时统一按像素算。同一份版式既驱动预览也驱动导出，尺寸变化不走样。
//!
//! 参考「拼图图」（OrcaBox）的拼图插件（用户 2026-12-04）：左侧按图片数量给版式预览，
//! 右侧「拼接布局 / 样式设置 / 导出设置」三段，边距 / 间距 / 圆角 / 背景可调，
//! 导出可选 768 / 1080 / 1536 / 2160 与 PNG / JPG / WebP。

use std::path::{Path, PathBuf};

/// 样式数值（边距 / 间距 / 圆角）的基准边长：界面上按这个尺寸标定，
/// 换导出分辨率时整体等比缩放（同一套设计稿放大，不是越来越挤）。
pub const BASE: f32 = 1536.0;
/// 画布长边上限，挡住误操作把内存打爆。
const MAX_EDGE: u32 = 8192;

/// 把外面的比例值夹到能用的范围（坏值一律当 1:1）。
pub fn sane_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() && ratio > 0. { ratio.clamp(0.05, 20.0) } else { 1.0 }
}

/// 拼贴只收静态图片：视频在导出时取不到帧（`decode_oriented` 只解图片格式）。
pub fn is_image(path: &Path) -> bool {
    use serpent_core::media::MediaKind;
    path.file_name().is_some_and(|name| {
        matches!(serpent_core::media::detect_media_type(&name.to_string_lossy()), MediaKind::Image)
    })
}

/// 版式里的一个格子，归一化坐标（相对画布内容区，`0..1`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    fn full() -> Self {
        Self::new(0., 0., 1., 1.)
    }
}

/// 一种版式：名字（左侧预览里显示）+ 铺满画布的格子。
#[derive(Clone, Debug, PartialEq)]
pub struct Template {
    pub name: &'static str,
    pub rects: Vec<Rect>,
}

/// 导出样式。长度单位都是「`BASE` 基准下的像素」，导出时按分辨率等比缩放。
#[derive(Clone, Copy, Debug)]
pub struct Style {
    /// 画布宽高比（宽 / 高）。
    pub ratio: f32,
    /// 长边像素（768 / 1080 / 1536 / 2160）。
    pub res: u32,
    /// 外边距。
    pub margin: f32,
    /// 格子之间的缝。
    pub gap: f32,
    /// 每个格子的圆角。
    pub radius: f32,
    /// 背景色 `0xRRGGBB`。
    pub bg: u32,
}

impl Default for Style {
    fn default() -> Self {
        Self { ratio: 1.0, res: 1536, margin: 32., gap: 12., radius: 12., bg: 0xffffff }
    }
}

/// 导出格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    Webp,
    /// 分层 PSD：每张图一个图层（`psd` 模块自己写文件，不走 `image` 编码器）。
    Psd,
}

/// 单张图片在自己格子里的变换（用户 2026-12-04：每个区域要能位移 / 旋转 / 缩放）。
///
/// `dx/dy` 是相对格子尺寸的位移（`0.5` = 挪半个格子），`zoom` 里 `1.0` 表示刚好盖满
/// （和 `cover` 同义），`angle` 是角度。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Xform {
    pub dx: f32,
    pub dy: f32,
    pub zoom: f32,
    pub angle: f32,
}

impl Default for Xform {
    fn default() -> Self {
        Self { dx: 0., dy: 0., zoom: 1., angle: 0. }
    }
}

impl Xform {
    /// 没动过（预览可以走快的 cover 路径）。
    pub fn is_identity(self) -> bool {
        self.dx.abs() < 0.0005
            && self.dy.abs() < 0.0005
            && (self.zoom - 1.).abs() < 0.0005
            && self.angle.abs() < 0.01
    }

    pub fn sane(self) -> Self {
        let f = |v: f32, lo: f32, hi: f32, fallback: f32| if v.is_finite() { v.clamp(lo, hi) } else { fallback };
        Self {
            dx: f(self.dx, -0.5, 0.5, 0.),
            dy: f(self.dy, -0.5, 0.5, 0.),
            zoom: f(self.zoom, 0.1, 4.0, 1.),
            angle: f(self.angle, -180., 180., 0.),
        }
    }
}


impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Format::Png => "png",
            Format::Jpeg => "jpg",
            Format::Webp => "webp",
            Format::Psd => "psd",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Format::Png => "PNG",
            Format::Jpeg => "JPG",
            Format::Webp => "WebP",
            Format::Psd => "PSD",
        }
    }
}

// ------------------------------------------------------------------
// 版式生成
// ------------------------------------------------------------------

/// 把一块区域按权重横向切开。
fn split_cols(area: Rect, weights: &[f32]) -> Vec<Rect> {
    let total: f32 = weights.iter().sum::<f32>().max(0.0001);
    let mut x = area.x;
    let mut out = Vec::with_capacity(weights.len());
    for w in weights {
        let ww = area.w * w / total;
        out.push(Rect::new(x, area.y, ww, area.h));
        x += ww;
    }
    out
}

/// 把一块区域按权重纵向切开。
fn split_rows(area: Rect, weights: &[f32]) -> Vec<Rect> {
    let total: f32 = weights.iter().sum::<f32>().max(0.0001);
    let mut y = area.y;
    let mut out = Vec::with_capacity(weights.len());
    for h in weights {
        let hh = area.h * h / total;
        out.push(Rect::new(area.x, y, area.w, hh));
        y += hh;
    }
    out
}

/// `n` 张图铺成 `cols` 列：整行等宽，最后一行按剩下的张数均分（不硬留空格）。
fn gallery(n: usize, cols: usize) -> Vec<Rect> {
    let n = n.max(1);
    let cols = cols.clamp(1, n);
    let rows = n.div_ceil(cols);
    let bands = split_rows(Rect::full(), &vec![1.; rows]);
    let mut out = Vec::with_capacity(n);
    let mut left = n;
    for band in bands {
        let take = left.min(cols);
        out.extend(split_cols(band, &vec![1.; take]));
        left -= take;
    }
    out
}

/// 左右各占一半：左边 `left` 张、右边 `right` 张（各自均分）。
fn side(left: usize, right: usize) -> Vec<Rect> {
    let halves = split_cols(Rect::full(), &[1., 1.]);
    let mut out = split_cols(halves[0], &vec![1.; left.max(1)]);
    out.extend(split_cols(halves[1], &vec![1.; right.max(1)]));
    out
}

/// 上下各占一半：上边 `top` 张、下边 `bottom` 张（各自均分）。
fn stack(top: usize, bottom: usize) -> Vec<Rect> {
    let halves = split_rows(Rect::full(), &[1., 1.]);
    let mut out = split_cols(halves[0], &vec![1.; top.max(1)]);
    out.extend(split_cols(halves[1], &vec![1.; bottom.max(1)]));
    out
}

/// 错位四格：仍然四块铺满，只是横竖分界线不在正中，看着比九宫格活。
fn uneven4(x: f32, y: f32) -> Vec<Rect> {
    vec![
        Rect::new(0., 0., x, y),
        Rect::new(x, 0., 1. - x, y),
        Rect::new(0., y, x, 1. - y),
        Rect::new(x, y, 1. - x, 1. - y),
    ]
}

fn t(name: &'static str, rects: Vec<Rect>) -> Template {
    Template { name, rects }
}

/// 某个图片数量下可选的版式。第一个是默认。
///
/// 参照「拼图图」的版式库（用户 2026-12-04）：同一种张数给足选择——
/// 等分（三列 / 四行）、一大一小（上大下二 / 左大右三）、对半（上二下三）都要有。
pub fn variants(n: usize) -> Vec<Template> {
    let n = n.clamp(1, 24);
    match n {
        1 => vec![t("单张", vec![Rect::full()])],
        2 => vec![t("左右", side(1, 1)), t("上下", stack(1, 1))],
        3 => vec![
            t("三列", gallery(3, 3)),
            t("三行", gallery(3, 1)),
            t("上大下二", stack(1, 2)),
            t("下大上二", stack(2, 1)),
            t("左大右二", side(1, 2)),
            t("右大左二", side(2, 1)),
        ],
        4 => vec![
            t("四宫格", gallery(4, 2)),
            t("四列", gallery(4, 4)),
            t("四行", gallery(4, 1)),
            t("上大下三", stack(1, 3)),
            t("下大上三", stack(3, 1)),
            t("左大右三", side(1, 3)),
            t("右大左三", side(3, 1)),
            t("错位四格", uneven4(0.62, 0.38)),
        ],
        5 => vec![
            t("五列", gallery(5, 5)),
            t("五行", gallery(5, 1)),
            t("上二下三", stack(2, 3)),
            t("上三下二", stack(3, 2)),
            t("左二右三", side(2, 3)),
            t("左三右二", side(3, 2)),
            t("一大四小", side(1, 4)),
        ],
        6 => vec![
            t("三列二行", gallery(6, 3)),
            t("二列三行", gallery(6, 2)),
            t("六列", gallery(6, 6)),
            t("六行", gallery(6, 1)),
            t("上一下五", stack(1, 5)),
            t("左一右五", side(1, 5)),
            t("上二下四", stack(2, 4)),
            t("左二右四", side(2, 4)),
        ],
        7 => vec![t("网格", gallery(7, 3)), t("一大六小", side(1, 6)), t("上一下六", stack(1, 6)), t("七列", gallery(7, 7))],
        8 => vec![t("四列二行", gallery(8, 4)), t("二列四行", gallery(8, 2)), t("网格", gallery(8, 3)), t("一大七小", side(1, 7))],
        9 => vec![t("九宫格", gallery(9, 3)), t("一大八小", side(1, 8)), t("上一下八", stack(1, 8)), t("九列", gallery(9, 9))],
        _ => {
            let cols = (n as f64).sqrt().round().max(1.) as usize;
            vec![t("网格", gallery(n, cols)), t("三列", gallery(n, 3)), t("一大", side(1, n - 1)), t("上一下多", stack(1, n - 1))]
        }
    }
}

/// 画布像素尺寸（长边 = `style.res`，另一边按比例算）。
pub fn canvas_size(style: &Style) -> (u32, u32) {
    let ratio = sane_ratio(style.ratio);
    let res = style.res.clamp(1, MAX_EDGE);
    if ratio >= 1.0 {
        (res, ((res as f32) / ratio).round().max(1.) as u32)
    } else {
        (((res as f32) * ratio).round().max(1.) as u32, res)
    }
}

/// 把归一化版式落成画布上的像素框（含边距 / 缝隙）。导出和预览共用。
pub fn boxes(rects: &[Rect], style: &Style) -> Vec<(f32, f32, f32, f32)> {
    let (w, h) = canvas_size(style);
    let scale = style.res as f32 / BASE;
    let margin = (style.margin * scale).max(0.);
    let gap = (style.gap * scale).max(0.);
    let inner_w = (w as f32 - margin * 2.).max(1.);
    let inner_h = (h as f32 - margin * 2.).max(1.);
    rects
        .iter()
        .map(|r| {
            // 只在内侧边缘让出半条缝，外沿保持 `margin`，否则最外圈会多出半条缝宽。
            let l = margin + r.x * inner_w + if r.x > 0.001 { gap * 0.5 } else { 0. };
            let top = margin + r.y * inner_h + if r.y > 0.001 { gap * 0.5 } else { 0. };
            let right = margin + (r.x + r.w) * inner_w - if r.x + r.w < 0.999 { gap * 0.5 } else { 0. };
            let bottom = margin + (r.y + r.h) * inner_h - if r.y + r.h < 0.999 { gap * 0.5 } else { 0. };
            (l, top, (right - l).max(1.), (bottom - top).max(1.))
        })
        .collect()
}

/// 圆角遮罩：只削四个角，边线不动。1px 过渡做抗锯齿。
fn round_corners(image: &mut image::RgbaImage, radius: f32) {
    let (w, h) = (image.width() as f32, image.height() as f32);
    let r = radius.min(w.min(h) / 2.);
    if r < 0.5 {
        return;
    }
    for y in 0..image.height() {
        let cy = y as f32 + 0.5;
        let dy = if cy < r { r - cy } else if cy > h - r { cy - (h - r) } else { 0. };
        if dy <= 0. {
            continue;
        }
        for x in 0..image.width() {
            let cx = x as f32 + 0.5;
            let dx = if cx < r { r - cx } else if cx > w - r { cx - (w - r) } else { 0. };
            if dx <= 0. {
                continue;
            }
            let d = (dx * dx + dy * dy).sqrt();
            let cover = (r - d + 0.5).clamp(0., 1.);
            if cover < 1. {
                let p = image.get_pixel_mut(x, y);
                p[3] = (p[3] as f32 * cover).round().min(255.) as u8;
            }
        }
    }
}

/// 解码一张源图；SVG 走矢量光栅化（缩略图管线刻意不收 SVG）。
pub fn decode_source(path: &Path) -> anyhow::Result<image::RgbaImage> {
    if path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("svg")).unwrap_or(false) {
        if let Some(image) = rasterize_svg(path, 2048, 2048) {
            return Ok(image);
        }
        anyhow::bail!("SVG 解析失败");
    }
    Ok(serpent_thumb::decode_oriented(path)?.to_rgba8())
}

/// 把 SVG 光栅化到 `max_w × max_h` 以内（按原始比例，不放大到超过目标框）。
pub fn rasterize_svg(path: &Path, max_w: u32, max_h: u32) -> Option<image::RgbaImage> {
    let data = std::fs::read(path).ok()?;
    let tree = resvg::usvg::Tree::from_data(&data, &resvg::usvg::Options::default()).ok()?;
    let size = tree.size();
    let (sw, sh) = (size.width(), size.height());
    if sw <= 0. || sh <= 0. || !sw.is_finite() || !sh.is_finite() {
        return None;
    }
    let scale = (max_w as f32 / sw).min(max_h as f32 / sh).max(0.001);
    let w = (sw * scale).round().max(1.) as u32;
    let h = (sh * scale).round().max(1.) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)?;
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    let mut image = image::RgbaImage::from_raw(w, h, pixmap.take())?;
    // tiny-skia 是预乘 alpha，转回直通 alpha 再进渲染。
    for pixel in image.pixels_mut() {
        let alpha = pixel.0[3] as u32;
        if alpha > 0 && alpha < 255 {
            for i in 0..3 {
                pixel.0[i] = ((pixel.0[i] as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
    Some(image)
}

/// 把一张图按「cover + 变换 + 圆角」渲染成 `cw × ch` 的格子图。
///
/// 预览和导出**共用这一个函数**：预览把它烤成 `RenderImage` 直接贴，所以圆角、
/// 位移、旋转、缩放两边逐像素一致。圆角必须烤进像素——GPUI 的 `overflow_hidden`
/// 不会按圆角裁剪子元素（实测 `rounded` + `overflow_hidden` 对 `img` 仍是直角，
/// 用户 2026-12-04「圆角不起作用」就是这个）。
pub fn render_cell(src: &image::RgbaImage, cw: u32, ch: u32, xf: &Xform, radius: f32) -> image::RgbaImage {
    let (cw, ch) = (cw.max(1), ch.max(1));
    let xf = xf.sane();
    let (sw0, sh0) = (src.width().max(1), src.height().max(1));
    let mut scale = (cw as f32 / sw0 as f32).max(ch as f32 / sh0 as f32) * xf.zoom;
    // 源图远大于目标时先 Lanczos 降采样，免得逆映射双线性采样出锯齿。
    let prepared = if scale < 0.5 {
        let k = (scale * 2.0).clamp(0.02, 1.0);
        let nw = ((sw0 as f32 * k).round() as u32).max(1);
        let nh = ((sh0 as f32 * k).round() as u32).max(1);
        let small = image::imageops::resize(src, nw, nh, image::imageops::FilterType::Lanczos3);
        scale /= k;
        Some(small)
    } else {
        None
    };
    let (src, sw, sh) = match &prepared {
        Some(p) => (p, p.width(), p.height()),
        None => (src, sw0, sh0),
    };
    let rad = xf.angle.to_radians();
    let (sin, cos) = (rad.sin(), rad.cos());
    let (hx, hy) = (cw as f32 / 2., ch as f32 / 2.);
    let (swf, shf) = (sw as f32, sh as f32);
    let mut out = image::RgbaImage::new(cw, ch);
    for y in 0..ch {
        for x in 0..cw {
            // 屏幕坐标 → 以格心为原点、去掉位移
            let px = x as f32 + 0.5 - hx - xf.dx * cw as f32;
            let py = y as f32 + 0.5 - hy - xf.dy * ch as f32;
            // 逆旋转
            let rx = px * cos + py * sin;
            let ry = -px * sin + py * cos;
            let sx = rx / scale + swf / 2. - 0.5;
            let sy = ry / scale + shf / 2. - 0.5;
            if sx <= -1. || sy <= -1. || sx >= swf || sy >= shf {
                continue;
            }
            let (x0, y0) = (sx.floor(), sy.floor());
            let (fx, fy) = (sx - x0, sy - y0);
            let (xi, yi) = (x0 as i32, y0 as i32);
            let sample = |dx: i32, dy: i32| -> [f32; 4] {
                let xx = (xi + dx).clamp(0, sw as i32 - 1) as u32;
                let yy = (yi + dy).clamp(0, sh as i32 - 1) as u32;
                let p = src.get_pixel(xx, yy).0;
                [p[0] as f32, p[1] as f32, p[2] as f32, p[3] as f32]
            };
            let (a, b, c, d) = (sample(0, 0), sample(1, 0), sample(0, 1), sample(1, 1));
            let mut rgba = [0u8; 4];
            for k in 0..4 {
                let top = a[k] * (1. - fx) + b[k] * fx;
                let bottom = c[k] * (1. - fx) + d[k] * fx;
                rgba[k] = (top * (1. - fy) + bottom * fy).round().clamp(0., 255.) as u8;
            }
            out.put_pixel(x, y, image::Rgba(rgba));
        }
    }
    round_corners(&mut out, radius);
    out
}

/// 把 `paths` 按 `rects` 拼成一张图，写到 `dest`。
///
/// 图片按 `cover` 铺满各自格子（短边贴齐、长边居中裁掉）；解不出来的文件留空格子
/// 并跳过，不整批失败。
pub fn export(
    paths: &[PathBuf],
    rects: &[Rect],
    xforms: &[Xform],
    style: &Style,
    dest: &Path,
) -> anyhow::Result<(u32, u32)> {
    if paths.is_empty() {
        anyhow::bail!("还没有图片");
    }
    let (width, height) = canvas_size(style);
    let bg = style.bg;
    let mut canvas = image::RgbaImage::from_pixel(
        width,
        height,
        image::Rgba([(bg >> 16) as u8, (bg >> 8) as u8, bg as u8, 255]),
    );
    let radius = style.radius * (style.res as f32 / BASE);
    let format = format_of(dest);
    // PSD 要保留每张图独立的一层，边拼边攒（其它格式只留合成图）。
    let mut layers: Vec<crate::psd::Layer> = Vec::new();
    if format == Format::Psd {
        let base = image::RgbaImage::from_pixel(width, height, image::Rgba([(bg >> 16) as u8, (bg >> 8) as u8, bg as u8, 255]));
        layers.push(crate::psd::Layer { name: "背景".into(), x: 0, y: 0, image: base });
    }
    for (i, (x, y, cw, ch)) in boxes(rects, style).into_iter().enumerate() {
        let Some(path) = paths.get(i) else { break };
        let Ok(source) = decode_source(path) else { continue };
        let (cw, ch) = (cw.round().max(1.) as u32, ch.round().max(1.) as u32);
        let xf = xforms.get(i).copied().unwrap_or_default();
        let cell = render_cell(&source, cw, ch, &xf, radius);
        if format == Format::Psd {
            let name = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| format!("图层 {}", i + 1));
            layers.push(crate::psd::Layer { name, x: x.round() as i32, y: y.round() as i32, image: cell.clone() });
        }
        image::imageops::overlay(&mut canvas, &cell, x.round() as i64, y.round() as i64);
    }
    if format == Format::Psd {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::psd::write(dest, width, height, &canvas, &layers)?;
        return Ok((width, height));
    }
    write_image(canvas, dest, format)
}

/// 从扩展名反推格式（导出路径是由格式定的，这里只是收口）。
fn format_of(dest: &Path) -> Format {
    match dest.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("jpg") | Some("jpeg") => Format::Jpeg,
        Some("webp") => Format::Webp,
        Some("psd") => Format::Psd,
        _ => Format::Png,
    }
}

/// 按目标格式编码落盘。`image::save` 碰到 JPG 会因为 RGBA 直接报错，得手动转 RGB。
pub fn write_image(canvas: image::RgbaImage, dest: &Path, format: Format) -> anyhow::Result<(u32, u32)> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let (w, h) = (canvas.width(), canvas.height());
    match format {
        Format::Png => canvas.save(dest)?,
        Format::Jpeg => {
            let rgb = image::DynamicImage::ImageRgba8(canvas).to_rgb8();
            let mut file = std::fs::File::create(dest)?;
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut file, 92);
            encoder.encode(&rgb, w, h, image::ExtendedColorType::Rgb8)?;
        }
        Format::Webp => {
            let mut file = std::fs::File::create(dest)?;
            image::codecs::webp::WebPEncoder::new_lossless(&mut file)
                .encode(&canvas, w, h, image::ExtendedColorType::Rgba8)?;
        }
        // PSD 由 `psd` 模块单独写（要保留图层），不会走到这里。
        Format::Psd => anyhow::bail!("PSD 需要分层写入"),
    }
    Ok((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个版式都必须**正好铺满**：张数对、面积和 = 1、互不重叠。
    #[test]
    fn variants_tile_the_canvas() {
        for n in 1..=12usize {
            for variant in variants(n) {
                assert_eq!(variant.rects.len(), n, "{} {:?}", variant.name, n);
                let area: f32 = variant.rects.iter().map(|r| r.w * r.h).sum();
                assert!((area - 1.0).abs() < 0.002, "{} 面积 {} (n={n})", variant.name, area);
                // 逐对检查重叠（归一化坐标，留一点点容差给浮点）。
                for i in 0..variant.rects.len() {
                    for j in (i + 1)..variant.rects.len() {
                        let a = variant.rects[i];
                        let b = variant.rects[j];
                        let ox = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
                        let oy = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
                        assert!(ox <= 0.001 || oy <= 0.001, "{} 格子 {i}/{j} 重叠", variant.name);
                    }
                }
            }
        }
    }

    #[test]
    fn canvas_size_follows_ratio() {
        let mut style = Style { ratio: 1.0, res: 1536, ..Default::default() };
        assert_eq!(canvas_size(&style), (1536, 1536));
        style.ratio = 16.0 / 9.0;
        assert_eq!(canvas_size(&style), (1536, 864));
        style.ratio = 9.0 / 16.0;
        assert_eq!(canvas_size(&style), (864, 1536));
        style.ratio = 5. / 2.;
        style.res = 3840;
        assert_eq!(canvas_size(&style), (3840,1536));
        style.res = 100;
        assert_eq!(canvas_size(&style), (100,40));
    }

    /// 边距 / 缝隙不越界：内容框一定落在画布内，且格子互不相交。
    #[test]
    fn boxes_stay_inside_with_gaps() {
        let style = Style { ratio: 4.0 / 3.0, res: 1080, margin: 40., gap: 16., radius: 8., bg: 0 };
        let rects = variants(4)[0].rects.clone();
        let boxes = boxes(&rects, &style);
        assert_eq!(boxes.len(), 4);
        for (x, y, w, h) in &boxes {
            assert!(*x >= 0. && *y >= 0. && x + w <= 1080.01 && y + h <= 810.01);
        }
        for i in 0..boxes.len() {
            for j in (i + 1)..boxes.len() {
                let a = boxes[i];
                let b = boxes[j];
                let ox = (a.0 + a.2).min(b.0 + b.2) - a.0.max(b.0);
                let oy = (a.1 + a.3).min(b.1 + b.3) - a.1.max(b.1);
                assert!(ox <= 0.01 || oy <= 0.01, "格子 {i}/{j} 重叠");
            }
        }
    }

    /// SVG 能光栅化出带透明的位图（缩略图管线不收 SVG，拼贴这里自己解）。
    #[test]
    fn svg_rasterizes() {
        let dir = std::env::temp_dir().join("cubby-svg-probe");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dot.svg");
        std::fs::write(
            &path,
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="#ff0000"/></svg>"##,
        )
        .unwrap();
        let image = rasterize_svg(&path, 80, 80).unwrap();
        assert_eq!(image.dimensions(), (80, 40));
        assert_eq!(image.get_pixel(40, 20).0, [255, 0, 0, 255]);
        // 坏文件不能 panic。
        let bad = dir.join("bad.svg");
        std::fs::write(&bad, b"not svg").unwrap();
        assert!(rasterize_svg(&bad, 32, 32).is_none());
    }

    /// 格子渲染：身份变换 = cover 居中裁切；圆角把四角削成透明；缩放/旋转不 panic。
    #[test]
    fn render_cell_covers_and_rounds() {
        let src = image::RgbaImage::from_pixel(400, 200, image::Rgba([200, 30, 30, 255]));
        let cell = render_cell(&src, 100, 100, &Xform::default(), 0.);
        assert_eq!(cell.dimensions(), (100, 100));
        // 整格都被 cover 填满（源图 2:1，裁两侧，不留透明）。
        assert!(cell.pixels().all(|p| p.0[3] == 255), "身份变换不该有透明像素");
        assert_eq!(cell.get_pixel(50, 50).0, [200, 30, 30, 255]);

        // 圆角：四个角变透明，中心不受影响。
        let rounded = render_cell(&src, 100, 100, &Xform::default(), 24.);
        assert_eq!(rounded.get_pixel(0, 0).0[3], 0);
        assert_eq!(rounded.get_pixel(99, 0).0[3], 0);
        assert_eq!(rounded.get_pixel(50, 50).0[3], 255);

        // 缩小到一半：四周留透明（露出背景），中心仍是原色。
        let small = render_cell(&src, 100, 100, &Xform { zoom: 0.5, ..Default::default() }, 0.);
        assert_eq!(small.get_pixel(2, 2).0[3], 0);
        assert_eq!(small.get_pixel(50, 50).0, [200, 30, 30, 255]);

        // 旋转 90°：不 panic，中心仍有像素。
        let turned = render_cell(&src, 100, 100, &Xform { angle: 90., ..Default::default() }, 0.);
        assert_eq!(turned.get_pixel(50, 50).0[3], 255);
    }

    /// 无头探针：真拼一张出来看尺寸 / 背景 / 圆角对不对。
    ///
    /// `cargo test --release -p cubby-gpui --target x86_64-pc-windows-gnu \
    ///  --target-dir target tile_export_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn tile_export_probe() {
        let dir = std::env::temp_dir().join("cubby-tile-probe");
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for (i, (w, h)) in [(400u32, 200u32), (200, 400), (300, 300), (500, 500)].iter().enumerate() {
            let image = image::RgbaImage::from_pixel(*w, *h, image::Rgba([(i as u8 + 1) * 50, 40, 200, 255]));
            let path = dir.join(format!("t{i}.png"));
            image.save(&path).unwrap();
            paths.push(path);
        }
        let style = Style { ratio: 1.0, res: 1080, margin: 24., gap: 12., radius: 16., bg: 0x204060 };
        let rects = variants(4)[0].rects.clone();
        let dest = dir.join("out.png");
        let (w, h) = export(&paths, &rects, &[], &style, &dest).unwrap();
        let out = image::open(&dest).unwrap();
        println!("exported {w}x{h} -> {} (file {}x{})", dest.display(), out.width(), out.height());
        assert_eq!((out.width(), out.height()), (w, h));
        assert_eq!((w, h), (1080, 1080));
        // 左上角是背景色（外边距 + 圆角都在那儿）。
        let corner = out.to_rgba8().get_pixel(1, 1).0;
        assert_eq!(corner, [0x20, 0x40, 0x60, 255]);

        // PSD：走分层写出，文件头要正确、图层数 = 背景 + 每张图。
        let psd = dir.join("out.psd");
        export(&paths, &rects, &[], &style, &psd).unwrap();
        let bytes = std::fs::read(&psd).unwrap();
        assert_eq!(&bytes[0..4], b"8BPS", "PSD 签名");
        let mut offset = 26usize;
        let mode = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4 + mode;
        let res = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4 + res;
        offset += 4; // 图层与蒙版节长度
        offset += 4; // 图层信息长度
        let count = i16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
        assert_eq!(count, paths.len() as i16 + 1, "背景 + 每张图各一层");
        println!("psd {} bytes, {count} layers", bytes.len());

        // JPG / WebP 编码路径也要能落盘。
        for (format, name) in [(Format::Jpeg, "out.jpg"), (Format::Webp, "out.webp")] {
            let dest = dir.join(name);
            write_image(image::RgbaImage::from_pixel(64, 64, image::Rgba([1, 2, 3, 255])), &dest, format).unwrap();
            assert!(dest.exists() && std::fs::metadata(&dest).unwrap().len() > 0, "{name}");
        }
    }
}
