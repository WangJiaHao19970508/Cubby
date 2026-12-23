//! 画布（参考画布）：把文件当卡片自由摆在无限平面上。
//!
//! 两种用法共用这一套数据：
//! - **目录画布**（`layout_mode == 4`）：内容限定在当前文件夹 / 智能文件夹里，
//!   一份目录一份排布，切回来还在原位。
//! - **悬浮参考画布**：内容不受目录限制，可以存成 `.cubby-canvas` 文件带走。
//!
//! 坐标系：`world` 是画布自己的坐标（逻辑像素），`zoom/pan` 只是视图变换。
//! 屏幕位置 = (world - pan) * zoom。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 画布文件的后缀（JSON，拖到别的机器上也能读）。
pub const CANVAS_EXT: &str = "cubby-canvas";

/// 屏幕点（画布层客户区）→ 世界坐标。拖进来的东西要按落点摆，全靠这一个换算。
pub fn world_at(sx: f32, sy: f32, origin: (f32, f32), zoom: f32, pan: (f32, f32)) -> (f32, f32) {
    let z = zoom.clamp(0.08, 4.0);
    ((sx - origin.0) / z + pan.0, (sy - origin.1) / z + pan.1)
}

/// 画布只收图片 / 视频（用户 2026-11-22：「子文件夹、文本不要的，只要图片和视频」）。
///
/// 有路径时一律用 [`is_media_path`]：`.ts` 视频与 TypeScript 源码只能靠内容区分。
pub fn is_media_path(path: &std::path::Path) -> bool {
    use serpent_core::media::MediaKind;
    matches!(
        serpent_core::media::detect_media_type_for_file(path),
        MediaKind::Image | MediaKind::Video
    )
}

fn default_zoom() -> f32 { 1.0 }
fn default_width() -> f32 { 180. }
/// 画布上的一张卡片。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CanvasItem {
    /// Clipboard pixels travel inside the board. Only a short-lived preview uses a file.
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub embedded_png: Option<std::sync::Arc<str>>,
    #[serde(skip)]
    preview: Option<std::sync::Arc<tempfile::TempPath>>,
    pub path: PathBuf,
    pub x: f32,
    pub y: f32,
    #[serde(default = "default_width")]
    pub w: f32,
    /// 0 / 90 / 180 / 270，只支持直角（跟参考画布的旋转一致）。
    #[serde(default)]
    pub rot: f32,
    #[serde(default)]
    pub flip_h: bool,
    #[serde(default)]
    pub flip_v: bool,
    #[serde(default)]
    pub z: u32,
}

impl CanvasItem {
    pub fn new(path: PathBuf, x: f32, y: f32, w: f32) -> Self {
        Self { embedded_png:None, preview:None, path, x, y, w, rot: 0., flip_h: false, flip_v: false, z: 0 }
    }
    pub fn from_png(bytes:&[u8], x:f32, y:f32, w:f32) -> anyhow::Result<Self> {
        use base64::Engine;
        let mut item=Self::new(PathBuf::new(),x,y,w);
        item.embedded_png=Some(base64::engine::general_purpose::STANDARD.encode(bytes).into());
        item.materialize(bytes)?;
        Ok(item)
    }

    fn materialize(&mut self, png:&[u8]) -> anyhow::Result<()> {
        use std::io::Write;
        anyhow::ensure!(png.starts_with(b"\x89PNG\r\n\x1a\n"),"嵌入图片格式无效");
        let (w,h) = image::ImageReader::with_format(std::io::Cursor::new(png),image::ImageFormat::Png).into_dimensions()?;
        anyhow::ensure!(u64::from(w)*u64::from(h)<=40_000_000,"图片超过 4000 万像素");
        // Never use the path from an untrusted document as a write destination.
        let mut f=tempfile::Builder::new().prefix("Cubby-").suffix(".png").tempfile()?;
        f.write_all(png)?;
        self.path=f.path().to_owned();
        self.preview=Some(std::sync::Arc::new(f.into_temp_path()));
        Ok(())
    }

    /// 卡片在画布上的外框（按显示宽高比；旋转 90°/270° 时宽高互换）。
    pub fn rect(&self, aspect: f32, names: bool) -> (f32, f32, f32, f32) {
        let caption = if names { 20. } else { 0. };
        let w = self.w.max(24.);
        let image_h = (w / aspect.max(0.05)).max(16.);
        if (self.rot as i32).rem_euclid(180) == 90 {
            // 转 90°：图片区变成「高 = 原宽」，名字条还是压在下面。
            (self.x, self.y, image_h, w + caption)
        } else {
            (self.x, self.y, w, image_h + caption)
        }
    }
}

/// 一份画布。目录画布和悬浮画布都是它。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CanvasDoc {
    #[serde(default = "default_zoom")]
    pub zoom: f32,
    #[serde(default)]
    pub pan_x: f32,
    #[serde(default)]
    pub pan_y: f32,
    /// 卡片下面是否画文件名：默认不画（用户 2026-12-19：「拖入画布的默认没有名称显示」），
    /// 右键菜单「显示文件名」可以随时打开。
    #[serde(default)]
    pub names: bool,
    #[serde(default)]
    pub items: Vec<CanvasItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<crate::markup::Mark>,
}

impl Default for CanvasDoc {
    fn default() -> Self {
        Self { zoom: 1.0, pan_x: 0., pan_y: 0., names: false, items: Vec::new(), marks: Vec::new() }
    }
}

impl CanvasDoc {
    pub fn z_top(&self) -> u32 { self.items.iter().map(|i| i.z).max().unwrap_or(0) }
    pub fn find(&self, path: &Path) -> Option<usize> { self.items.iter().position(|i| i.path == path) }
    pub fn add(&mut self, path: PathBuf, x: f32, y: f32, w: f32) {
        if self.find(&path).is_some() { return; }
        let z = self.z_top() + 1;
        let mut item = CanvasItem::new(path, x, y, w);
        item.z = z;
        self.items.push(item);
    }
    /// 内容包围盒（world 坐标），空画布返回 None。
    pub fn bounds(&self, aspects: &HashMap<PathBuf, f32>) -> Option<(f32, f32, f32, f32)> {
        let mut out: Option<(f32, f32, f32, f32)> = None;
        let cards = self.items.iter().map(|i| i.rect(aspect_of(aspects, &i.path), self.names));
        for (x,y,w,h) in cards.chain(self.marks.iter().map(|m| m.rect())) {
            out = Some(match out {
                None => (x, y, w, h),
                Some((ox, oy, ow, oh)) => {
                    let x0 = ox.min(x);
                    let y0 = oy.min(y);
                    let x1 = (ox + ow).max(x + w);
                    let y1 = (oy + oh).max(y + h);
                    (x0, y0, x1 - x0, y1 - y0)
                }
            });
        }
        out
    }
    /// 把整块画布装入视口（`fit`）。
    pub fn fit(&mut self, viewport: (f32, f32), aspects: &HashMap<PathBuf, f32>, pad: f32) {
        let Some((bx, by, bw, bh)) = self.bounds(aspects) else {
            self.zoom = 1.0;
            self.pan_x = 0.;
            self.pan_y = 0.;
            return;
        };
        let vw = (viewport.0 - pad * 2.).max(60.);
        let vh = (viewport.1 - pad * 2.).max(60.);
        let zoom = (vw / bw.max(1.)).min(vh / bh.max(1.)).clamp(0.08, 4.);
        self.zoom = zoom;
        // 让包围盒中心落在视口中心。
        self.pan_x = bx + bw / 2. - viewport.0 / 2. / zoom;
        self.pan_y = by + bh / 2. - viewport.1 / 2. / zoom;
    }
    pub fn reset_view(&mut self) {
        self.zoom = 1.0;
        self.pan_x = 0.;
        self.pan_y = 0.;
    }
}

/// 显示宽高比：优先用探测到的像素尺寸，缺省 1.0。
pub fn aspect_of(dims: &HashMap<PathBuf, f32>, path: &Path) -> f32 {
    dims.get(path).copied().unwrap_or(1.0).clamp(0.08, 12.)
}

// ---------------------------------------------------------------------------
// 持久化
// ---------------------------------------------------------------------------

/// 目录画布在配置目录里的文件名：路径 / 智能文件夹名 → 稳定的哈希。
pub fn doc_key(kind: &str, name: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in kind.bytes().chain([0u8]).chain(name.bytes()) {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    format!("{kind}-{hash:016x}")
}

pub fn load_doc(dir: &Path, key: &str) -> CanvasDoc {
    let file = dir.join(format!("{key}.json"));
    std::fs::read_to_string(&file)
        .ok()
        .and_then(|text| serde_json::from_str::<CanvasDoc>(&text).ok())
        .unwrap_or_default()
}

pub fn save_doc(dir: &Path, key: &str, doc: &CanvasDoc) {
    if std::fs::create_dir_all(dir).is_err() { return; }
    if let Ok(text) = serde_json::to_string_pretty(doc) {
        let file = dir.join(format!("{key}.json"));
        // 先写临时文件再替换：中途崩掉不会留下半截 JSON。
        let tmp = file.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
    }
}

/// 画布文件（`*.cubby-canvas`）：直接读写 `CanvasDoc`。
pub fn load_file(path: &Path) -> anyhow::Result<CanvasDoc> {
    let text = std::fs::read_to_string(path)?;
    use base64::Engine;
    let mut doc:CanvasDoc=serde_json::from_str(&text)?;
    for item in &mut doc.items {
        if let Some(data)=item.embedded_png.as_deref() {
            let bytes=base64::engine::general_purpose::STANDARD.decode(data)?;
            item.materialize(&bytes)?;
        }
    }
    Ok(doc)
}

pub fn save_file(path: &Path, doc: &CanvasDoc) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut portable=doc.clone();
    for (i,item) in portable.items.iter_mut().enumerate() {
        if item.embedded_png.is_some() {
            item.path=PathBuf::from(format!("clipboard-{}.png",i+1));
        }
    }
    let dir=path.parent().filter(|p|!p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut f=tempfile::NamedTempFile::new_in(dir)?;
    {
        use std::io::Write;
        let mut writer=std::io::BufWriter::new(f.as_file_mut());
        serde_json::to_writer(&mut writer,&portable)?;
        writer.flush()?;
    }
    f.persist(path)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 排布
// ---------------------------------------------------------------------------

/// 菜单里能选的自动排布方式。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArrangeKind { SeamlessH, SeamlessV, Grid, Vertical, Random }

/// 排布用的最小信息：路径 + 宽高比。
pub struct Piece<'a> {
    pub path: &'a Path,
    pub aspect: f32,
}

/// 无缝横向：每行等高、行内不留缝，整行宽度铺到 `target_w`。
///
/// `max_h` 控制「一行大概多高」：往里塞图时行高会被摊薄，薄过这个值就断行。
pub fn arrange_seamless_h(doc: &mut CanvasDoc, pieces: &[Piece], target_w: f32, max_h: f32, gap: f32, origin: (f32, f32)) -> f32 {
    let caption = if doc.names { 20. } else { 0. };
    let mut y = origin.1;
    let mut start = 0usize;
    let mut sum = 0.0f32;
    for i in 0..pieces.len() {
        sum += pieces[i].aspect;
        // 行高被摊薄到 max_h 以下（或这是最后一张）就断行。
        if target_w / sum > max_h && i + 1 < pieces.len() { continue; }
        let h = (target_w / sum).min(max_h);
        let mut x = origin.0;
        for piece in &pieces[start..=i] {
            let w = (h * piece.aspect).max(24.);
            if let Some(pos) = doc.find(piece.path) {
                doc.items[pos].x = x;
                doc.items[pos].y = y;
                doc.items[pos].w = w;
            }
            x += w + gap;
        }
        y += h + caption + gap;
        start = i + 1;
        sum = 0.0;
    }
    y
}

/// 无缝纵向：每列等宽、列内不留缝。
pub fn arrange_seamless_v(doc: &mut CanvasDoc, pieces: &[Piece], target_h: f32, max_w: f32, gap: f32, origin: (f32, f32)) -> f32 {
    let caption = if doc.names { 20. } else { 0. };
    let mut x = origin.0;
    let mut start = 0usize;
    let mut sum = 0.0f32;
    for i in 0..pieces.len() {
        sum += 1.0 / pieces[i].aspect.max(0.05);
        if target_h / sum > max_w && i + 1 < pieces.len() { continue; }
        let w = (target_h / sum).min(max_w);
        let mut y = origin.1;
        for piece in &pieces[start..=i] {
            let h = (w / piece.aspect.max(0.05)).max(16.);
            if let Some(pos) = doc.find(piece.path) {
                doc.items[pos].x = x;
                doc.items[pos].y = y;
                doc.items[pos].w = w;
            }
            y += h + caption + gap;
        }
        x += w + gap;
        start = i + 1;
        sum = 0.0;
    }
    x
}

/// 等宽网格：`cols` 列，`cell_w` 宽，行高按每行最高的一张。
pub fn arrange_grid(doc: &mut CanvasDoc, pieces: &[Piece], cols: usize, cell_w: f32, gap: f32, origin: (f32, f32)) {
    let names = doc.names;
    let cols = cols.max(1);
    let mut x = origin.0;
    let mut y = origin.1;
    let mut row_h = 0.0f32;
    for (i, piece) in pieces.iter().enumerate() {
        if i > 0 && i % cols == 0 {
            x = origin.0;
            y += row_h + gap;
            row_h = 0.0;
        }
        if let Some(pos) = doc.find(piece.path) {
            doc.items[pos].x = x;
            doc.items[pos].y = y;
            doc.items[pos].w = cell_w;
        }
        row_h = row_h.max(cell_w / piece.aspect.max(0.05) + if names { 20. } else { 0. });
        x += cell_w + gap;
    }
}

/// 单列纵向堆叠（左对齐，宽度统一到最大宽度）。
pub fn arrange_vertical(doc: &mut CanvasDoc, pieces: &[Piece], width: f32, gap: f32, origin: (f32, f32)) {
    let names = doc.names;
    let mut y = origin.1;
    for piece in pieces {
        let h = width / piece.aspect.max(0.05);
        if let Some(pos) = doc.find(piece.path) {
            doc.items[pos].x = origin.0;
            doc.items[pos].y = y;
            doc.items[pos].w = width;
        }
        y += h + if names { 20. } else { 0. } + gap;
    }
}

// ---------------------------------------------------------------------------
// 导出 PNG
// ---------------------------------------------------------------------------

/// 导出用的一片：已经是画布上的最终矩形（含旋转后的宽高）。
pub struct ExportPiece {
    pub path: PathBuf,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub rot: f32,
    pub flip_h: bool,
    pub flip_v: bool,
}

pub fn orient(mut pixels:image::RgbaImage, rot:f32, flip_h:bool, flip_v:bool) -> image::RgbaImage {
    if flip_h { image::imageops::flip_horizontal_in_place(&mut pixels); }
    if flip_v { image::imageops::flip_vertical_in_place(&mut pixels); }
    match (rot as i32).rem_euclid(360) {
        90 => image::imageops::rotate90(&pixels),
        180 => image::imageops::rotate180(&pixels),
        270 => image::imageops::rotate270(&pixels),
        _ => pixels,
    }
}

/// 把整块画布拼成一张 PNG（纯图，不带文件名）。
pub fn export_png(pieces: &[ExportPiece], marks: &[crate::markup::Mark], dest: &Path) -> anyhow::Result<(u32, u32)> {
    compose_png(pieces,marks,dest,false)
}

pub fn compose_png(pieces:&[ExportPiece], marks:&[crate::markup::Mark], dest:&Path, selection:bool) -> anyhow::Result<(u32,u32)> {
    if pieces.is_empty() && marks.is_empty() { anyhow::bail!("画布是空的"); }
    if selection && pieces.len()==1 && marks.is_empty() {
        let p=&pieces[0];
        let image=if serpent_core::media::detect_media_type_for_file(&p.path)==serpent_core::MediaKind::Video {
            serpent_media::frame::decode_video_frame_scaled(&p.path,0.,8192)?
        } else { image::open(&p.path)? };
        let image=orient(image.into_rgba8(),p.rot,p.flip_h,p.flip_v);
        image.save_with_format(dest,image::ImageFormat::Png)?;
        return Ok(image.dimensions());
    }
    let margin = if selection {0.} else {24.0f32};
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for p in pieces {
        x0 = x0.min(p.x);
        y0 = y0.min(p.y);
        x1 = x1.max(p.x + p.w);
        y1 = y1.max(p.y + p.h);
    }
    for mark in marks {
        let (x,y,w,h) = mark.rect();
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x+w);
        y1 = y1.max(y+h);
    }
    let width = (x1 - x0 + margin * 2.).max(1.);
    let height = (y1 - y0 + margin * 2.).max(1.);
    // 长边最多 8192，避免几万像素的巨图把内存打爆。
    let scale = (8192.0 / width.max(height)).min(2.0);
    let cw = (width * scale).round().max(1.) as u32;
    let ch = (height * scale).round().max(1.) as u32;
    let mut canvas = image::RgbaImage::from_pixel(cw, ch, image::Rgba(if selection {[0;4]} else {[22,22,22,255]}));
    for piece in pieces {
        let rot90 = (piece.rot as i32).rem_euclid(180) == 90;
        // 旋转 90° 的卡片：rect 的宽高已经是转完的，解出来的原图要按「转前」尺寸缩放。
        let (bw, bh) = if rot90 { (piece.h, piece.w) } else { (piece.w, piece.h) };
        let (tw, th) = ((bw * scale).round().max(1.) as u32, (bh * scale).round().max(1.) as u32);
        let src = if serpent_core::media::detect_media_type_for_file(&piece.path) == serpent_core::MediaKind::Video {
            serpent_media::frame::decode_video_frame_scaled(&piece.path, 0., tw.max(th))?
        } else {
            image::open(&piece.path).map_err(|e| anyhow::anyhow!("无法读取 {}：{e}", piece.path.display()))?
        };
        let fitted = image::imageops::resize(&src.to_rgba8(), tw, th, image::imageops::FilterType::Lanczos3);
        let turned = orient(fitted, piece.rot, piece.flip_h, piece.flip_v);
        let ox = ((piece.x - x0 + margin) * scale).round() as i64;
        let oy = ((piece.y - y0 + margin) * scale).round() as i64;
        image::imageops::overlay(&mut canvas, &turned, ox, oy);
    }
    if let Some(parent) = dest.parent() { std::fs::create_dir_all(parent)?; }
    crate::markup::paint_export(&mut canvas, marks, (margin-x0,margin-y0), scale)?;
    canvas.save_with_format(dest,image::ImageFormat::Png)?;
    Ok((cw, ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc_with(paths: &[&str]) -> CanvasDoc {
        let mut doc = CanvasDoc::default();
        for (i, p) in paths.iter().enumerate() {
            doc.add(PathBuf::from(p), i as f32, 0., 100.);
        }
        doc
    }

    #[test]
    fn seamless_rows_fill_the_target_width() {
        let paths = ["a", "b", "c", "d"];
        let mut doc = doc_with(&paths);
        let pieces: Vec<Piece> = paths.iter().map(|p| Piece { path: Path::new(p), aspect: 1.0 }).collect();
        let bottom = arrange_seamless_h(&mut doc, &pieces, 600., 200., 0., (0., 0.));
        assert!(bottom > 0.);
        // 第一行从左边缘起，且至少两张在同一行（否则等于纵向堆叠）。
        let first_row: Vec<_> = doc.items.iter().filter(|i| i.y == 0.).collect();
        assert!(first_row.len() >= 2, "第一行只有 {} 张", first_row.len());
        assert!((first_row[0].x - 0.).abs() < 0.01);
    }

    #[test]
    fn seamless_rows_touch_when_gap_is_zero() {
        // 拖入画布用的排布：行内等高、紧挨着，行与行之间也不留缝（不显示文件名时）。
        let paths = ["a", "b", "c", "d"];
        let mut doc = doc_with(&paths);
        assert!(!doc.names, "画布默认不显示文件名");
        let pieces: Vec<Piece> = paths.iter().map(|p| Piece { path: Path::new(p), aspect: 1.0 }).collect();
        arrange_seamless_h(&mut doc, &pieces, 600., 150., 0., (0., 0.));
        let xs: Vec<f32> = doc.items.iter().map(|i| i.x).collect();
        assert_eq!(xs, vec![0., 150., 300., 450.]);
        assert!(doc.items.iter().all(|i| i.y == 0.), "四张方图应排在同一行");
        assert!(doc.items.iter().all(|i| i.w == 150.), "行高 150 → 每张 150 宽");
        let (_, _, _, h) = doc.items[0].rect(1.0, doc.names);
        assert!((h - 150.).abs() < 0.01, "不显示名字时卡片高度就是图高");
    }

    #[test]
    fn grid_wraps_and_stacks_rows() {
        let paths = ["a", "b", "c"];
        let mut doc = doc_with(&paths);
        let pieces: Vec<Piece> = paths.iter().map(|p| Piece { path: Path::new(p), aspect: 1.0 }).collect();
        arrange_grid(&mut doc, &pieces, 2, 100., 10., (0., 0.));
        assert_eq!(doc.items[0].y, doc.items[1].y);
        assert!(doc.items[2].y > doc.items[0].y);
        assert!(doc.items[1].x > doc.items[0].x);
    }

    #[test]
    fn doc_round_trips_through_a_canvas_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("board.cubby-canvas");
        let mut doc = CanvasDoc::default();
        doc.add(PathBuf::from("C:/a.png"), 12., 34., 180.);
        doc.items[0].rot = 90.;
        doc.items[0].flip_h = true;
        save_file(&file, &doc).unwrap();
        let back = load_file(&file).unwrap();
        assert_eq!(back.items.len(), 1);
        assert_eq!(back.items[0].x, 12.);
        assert_eq!(back.items[0].rot, 90.);
        assert!(back.items[0].flip_h);
    }

    #[test]
    fn fit_puts_the_content_in_the_middle_of_the_viewport() {
        let mut doc = CanvasDoc::default();
        doc.add(PathBuf::from("a"), 0., 0., 200.);
        doc.add(PathBuf::from("b"), 600., 400., 200.);
        let mut dims = HashMap::new();
        dims.insert(PathBuf::from("a"), 1.0f32);
        dims.insert(PathBuf::from("b"), 1.0f32);
        doc.fit((800., 600.), &dims, 40.);
        let (bx, by, bw, bh) = doc.bounds(&dims).unwrap();
        let cx = (bx + bw / 2. - doc.pan_x) * doc.zoom;
        let cy = (by + bh / 2. - doc.pan_y) * doc.zoom;
        assert!((cx - 400.).abs() < 1.0, "中心 x = {cx}");
        assert!((cy - 300.).abs() < 1.0, "中心 y = {cy}");
        assert!(doc.zoom > 0.05 && doc.zoom <= 4.0);
    }

    #[test]
    fn export_png_composes_pieces_in_world_space() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        image::RgbaImage::from_pixel(40, 20, image::Rgba([200, 40, 40, 255])).save(&a).unwrap();
        image::RgbaImage::from_pixel(20, 40, image::Rgba([40, 80, 200, 255])).save(&b).unwrap();
        let pieces = vec![
            ExportPiece { path: a.clone(), x: 0., y: 0., w: 40., h: 20., rot: 0., flip_h: false, flip_v: false },
            ExportPiece { path: b.clone(), x: 100., y: 50., w: 20., h: 40., rot: 0., flip_h: false, flip_v: false },
        ];
        let dest = dir.path().join("out.png");
        let (w, h) = export_png(&pieces, &[], &dest).unwrap();
        // 包围盒 = 120 x 90，四周各留 24 的边；导出固定 2 倍超采样（长边 ≤ 8192）。
        assert_eq!((w, h), (336, 276));
        let file = image::open(&dest).unwrap();
        assert_eq!((file.width(), file.height()), (336, 276));
    }

    #[test]
    fn export_png_rejects_an_empty_canvas() {
        let dir = tempfile::tempdir().unwrap();
        assert!(export_png(&[], &[], &dir.path().join("empty.png")).is_err());
    }

    #[test]
    fn world_at_inverts_the_screen_transform() {
        // screen = (world - pan) * zoom + origin 的反函数。
        let (origin, zoom, pan) = ((100.0f32, 60.0f32), 2.0f32, (10.0f32, -20.0f32));
        assert_eq!(world_at(origin.0, origin.1, origin, zoom, pan), pan);
        assert_eq!(world_at(origin.0 + 40., origin.1 + 20., origin, zoom, pan), (pan.0 + 20., pan.1 + 10.));
    }
}
