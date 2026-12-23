//! System clipboard input. Never interpret copied text as a path or a command.
use super::*;
use std::{
    io::{Cursor, Write},
    path::Path,
};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::System::{
    DataExchange::*,
    Memory::{GlobalLock, GlobalSize, GlobalUnlock},
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

enum Content {
    Files(Vec<PathBuf>, bool),
    Pixels(image::DynamicImage),
    Text(String),
}

pub(super) fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

fn formats() -> [u32; 7] {
    unsafe {
        [
            CF_HDROP.0 as u32,
            RegisterClipboardFormatW(windows::core::w!("PNG")),
            RegisterClipboardFormatW(windows::core::w!("image/png")),
            CF_DIBV5.0 as u32,
            CF_DIB.0 as u32,
            RegisterClipboardFormatW(windows::core::w!("JFIF")),
            CF_UNICODETEXT.0 as u32,
        ]
    }
}
pub(super) fn available() -> bool {
    formats()
        .into_iter()
        .any(|id| id != 0 && unsafe { IsClipboardFormatAvailable(id) }.is_ok())
}

struct Clipboard;
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn bitmap(data: &[u8], dib: bool) -> anyhow::Result<image::DynamicImage> {
    use image::{DynamicImage, ImageDecoder};
    fn decode(d: impl ImageDecoder) -> anyhow::Result<DynamicImage> {
        let (w, h) = d.dimensions();
        anyhow::ensure!(
            w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 40_000_000,
            "图片超过 4000 万像素"
        );
        Ok(DynamicImage::from_decoder(d)?)
    }
    if dib {
        decode(image::codecs::bmp::BmpDecoder::new_without_file_header(
            Cursor::new(data),
        )?)
    } else {
        decode(
            image::ImageReader::new(Cursor::new(data))
                .with_guessed_format()?
                .into_decoder()?,
        )
    }
}

fn read() -> anyhow::Result<Content> {
    // Copy the bytes while the system owns the handle. Release the clipboard before decoding.
    unsafe {
        OpenClipboard(None)?;
    }
    let guard = Clipboard;

    for (index, id) in formats().into_iter().enumerate() {
        if id == 0 || unsafe { IsClipboardFormatAvailable(id) }.is_err() {
            continue;
        }
        let Ok(handle) = (unsafe { GetClipboardData(id) }) else {
            continue;
        };
        if index == 0 {
            use std::os::windows::ffi::OsStringExt;
            let h = HDROP(handle.0);
            let count = unsafe { DragQueryFileW(h, u32::MAX, None) };
            let mut paths = Vec::new();
            for i in 0..count {
                let len = unsafe { DragQueryFileW(h, i, None) };
                if len == 0 || len > 32768 {
                    continue;
                }
                let mut buf = vec![0; len as usize + 1];
                if unsafe { DragQueryFileW(h, i, Some(&mut buf)) } == len {
                    paths.push(PathBuf::from(std::ffi::OsString::from_wide(
                        &buf[..len as usize],
                    )));
                }
            }
            if !paths.is_empty() {
                return Ok(Content::Files(paths, false));
            }
            continue;
        }
        let data;
        let mem = HGLOBAL(handle.0);
        unsafe {
            let size = GlobalSize(mem);
            if size == 0 || size > 192 * 1024 * 1024 {
                continue;
            }
            let ptr = GlobalLock(mem);
            if ptr.is_null() {
                continue;
            }
            data = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
            let _ = GlobalUnlock(mem);
        }
        if index == 6 {
            let words: Vec<u16> = data
                .chunks_exact(2)
                .map(|s| u16::from_le_bytes([s[0], s[1]]))
                .take_while(|&c| c != 0)
                .collect();
            let text = String::from_utf16_lossy(&words);
            if !text.trim().is_empty() {
                return Ok(Content::Text(text));
            }
        } else {
            drop(guard);
            return Ok(Content::Pixels(bitmap(&data, matches!(index, 3 | 4))?));
        }
    }
    anyhow::bail!("剪贴板中没有可粘贴的图片、文件或文字")
}

fn png(img: &image::DynamicImage) -> anyhow::Result<Vec<u8>> {
    let mut encoded = Cursor::new(Vec::new());
    img.write_to(&mut encoded, image::ImageFormat::Png)?;
    Ok(encoded.into_inner())
}

fn create_asset(dir: &Path, ext: &str, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    let stem = chrono::Local::now()
        .format("剪贴板_%Y%m%d_%H%M%S")
        .to_string();
    let dest = unique_export_path_ext(dir, &stem, ext);
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.persist_noclobber(&dest)?;
    Ok(dest)
}

impl Root {
    fn clipboard_content(&mut self) -> anyhow::Result<Content> {
        if let Some((paths, cut)) = &self.clipboard {
            if self.clipboard_sequence == sequence() {
                return Ok(Content::Files(paths.clone(), *cut));
            }
            self.clipboard = None;
        }
        read()
    }

    pub(super) fn paste_into(&mut self, dir: Option<PathBuf>, cx: &mut Context<Self>) {
        let result = self.clipboard_content().and_then(|content| {
            let target = dir.or_else(|| {
                (self.nav.page == Page::Files)
                    .then(|| self.nav.tabs[self.nav.active].path().to_owned())
            });
            if let Content::Files(paths, cut) = content {
                if target.is_none() {
                    if let Page::Smart(index) = self.nav.page {
                        let smart = self
                            .store
                            .settings
                            .smart
                            .get(index)
                            .filter(|s| !is_canvas_favorite(s))
                            .ok_or_else(|| anyhow::anyhow!("请进入智能文件夹或真实目录"))?;
                        self.add_to_smart(&smart.name.clone(), DragItem::Files(paths), cx);
                        if !self.status_bad
                            && let Some((_, cut)) = &mut self.clipboard
                        {
                            *cut = false;
                        }
                        return Ok(());
                    }
                }
                let target = target.ok_or_else(|| anyhow::anyhow!("请进入真实目录后粘贴"))?;
                if !file_ops::name_conflicts(&paths, &target).is_empty() {
                    self.status = "有同名文件：选覆盖还是附加".into();
                    self.status_bad = false;
                    self.menu.drop_conflict = Some((paths, target, cut));
                } else {
                    self.start_job(
                        file_ops::Job::Transfer {
                            paths,
                            target,
                            cut,
                            conflict: file_ops::Conflict::Fail,
                        },
                        cx,
                    );
                }
                return Ok(());
            }
            let target = target.ok_or_else(|| anyhow::anyhow!("请进入真实目录后粘贴图片或文字"))?;
            let path = match content {
                Content::Pixels(img) => create_asset(&target, "png", &png(&img)?)?,
                Content::Text(text) => create_asset(&target, "txt", text.as_bytes())?,
                _ => unreachable!(),
            };
            self.status = format!("已粘贴：{}", path.display());
            self.status_bad = false;
            self.refresh_after_fs_change(&target, cx);
            Ok(())
        });
        if let Err(e) = result {
            self.status = format!("粘贴失败：{e}");
            self.status_bad = true;
        }
        cx.notify();
    }

    pub(super) fn persist_board(&mut self, cx: &mut Context<Self>) {
        if self.canvas.board_file.is_some() {
            self.save_canvas(CanvasTarget::Board);
        } else if self.canvas.board.count() > 0 {
            let dir = self.canvas_dir().join("boards");
            let path = unique_export_path_ext(&dir, "画布", canvas::CANVAS_EXT);
            match canvas::save_file(&path, &self.canvas.board) {
                Ok(()) => {
                    self.canvas.board_file = Some(path.clone());
                    self.remember_canvas(&path, cx);
                    self.status_bad = false;
                }
                Err(e) => {
                    self.status = format!("保存画布失败：{e}");
                    self.status_bad = true;
                }
            }
        }
    }

    pub(super) fn paste_board(&mut self, cx: &mut Context<Self>) {
        let result = self.clipboard_content().and_then(|content| {
            let (vw, vh) = self.canvas.canvas_view_size;
            let doc = &self.canvas.board;
            let zoom = doc.zoom.clamp(0.08, 4.);
            let center = (doc.pan_x + vw * 0.5 / zoom, doc.pan_y + vh * 0.5 / zoom);
            let mut images = Vec::new();
            let mut refs = Vec::new();
            match content {
                Content::Pixels(img) => images.push((png(&img)?, img.width(), img.height())),
                Content::Files(paths, _) => {
                    let mut total = 0;
                    for path in paths {
                        if !canvas::is_media_path(&path) {
                            continue;
                        }
                        if matches!(
                            path.extension()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_ascii_lowercase()
                                .as_str(),
                            "png" | "jpg" | "jpeg" | "bmp" | "webp" | "tif" | "tiff" | "tga"
                        ) {
                            let reader = image::ImageReader::open(&path)?.with_guessed_format()?;
                            let (w, h) = reader.into_dimensions()?;
                            anyhow::ensure!(
                                u64::from(w) * u64::from(h) <= 40_000_000,
                                "图片超过 4000 万像素"
                            );
                            let bytes = png(&image::open(&path)?)?;
                            total += bytes.len();
                            anyhow::ensure!(total <= 192 * 1024 * 1024, "图片总量过大，请分批粘贴");
                            images.push((bytes, w, h));
                        } else {
                            refs.push(path);
                        }
                    }
                    anyhow::ensure!(
                        !images.is_empty() || !refs.is_empty(),
                        "画布仅支持图片、视频和文字"
                    );
                }
                Content::Text(text) => {
                    anyhow::ensure!(
                        text.len() <= 64 * 1024 && text.lines().count() <= 500,
                        "文字过长，请分段粘贴"
                    );
                    self.board_tool(markup::Tool::Select, cx);
                    self.canvas.editor.marks = self
                        .canvas
                        .board
                        .paste_text(&text, (center.0 - 40., center.1 - 18.));
                    self.persist_board(cx);
                    return Ok(());
                }
            }
            let mut pending = Vec::new();
            let mut x = center.0;
            for (bytes, w, h) in images {
                let scale = (vw * 0.56 / zoom / w as f32)
                    .min(vh * 0.62 / zoom / h as f32)
                    .min(1.);
                let width = (w as f32 * scale).max(24.);
                let height = width * h as f32 / w as f32;
                if pending.is_empty() {
                    x -= width / 2.;
                }
                let mut y = center.1 - height / 2.;
                let mut ox = x;
                for _ in 0..10 {
                    if !doc
                        .items
                        .iter()
                        .any(|i| (i.x - ox).abs() < 1. && (i.y - y).abs() < 1.)
                    {
                        break;
                    }
                    ox += 16. / zoom;
                    y += 16. / zoom;
                }
                let item = canvas::CanvasItem::from_png(&bytes, ox, y, width)?;
                pending.push((item, w, h));
                x += width + 12. / zoom;
            }
            self.board_tool(markup::Tool::Select, cx);
            let mut top = self.canvas.board.z_top();
            for (mut item, w, h) in pending {
                top = top.saturating_add(1);
                item.z = top;
                self.thumb.dims.insert(item.path.clone(), (w, h));
                self.canvas.editor.cards.insert(item.path.clone());
                self.canvas.board.items.push(item);
            }
            if !refs.is_empty() {
                self.canvas.editor.cards.extend(refs.iter().cloned());
                self.add_paths_to_board(refs, Some((x, center.1)), cx);
            }
            self.persist_board(cx);
            Ok(())
        });
        if let Err(e) = result {
            self.status = format!("粘贴失败：{e}");
            self.status_bad = true;
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn clipboard_pixels_and_dib_decode_at_native_size() {
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            23,
            11,
            image::Rgba([230, 20, 70, 127]),
        ));
        let data = png(&img).unwrap();
        assert_eq!(bitmap(&data, false).unwrap().to_rgba8(), img.to_rgba8());
        let mut bmp = Cursor::new(Vec::new());
        img.to_rgb8()
            .write_to(&mut bmp, image::ImageFormat::Bmp)
            .unwrap();
        assert_eq!(
            bitmap(&bmp.get_ref()[14..], true).unwrap().to_rgb8(),
            img.to_rgb8()
        );
        assert!(bitmap(b"bad DIB", true).is_err());
        let dir = tempfile::tempdir().unwrap();
        let a = create_asset(dir.path(), "png", &data).unwrap();
        let b = create_asset(dir.path(), "png", &data).unwrap();
        assert_ne!(a, b);
        assert_eq!(std::fs::read(a).unwrap(), data);
    }

    #[::core::prelude::v1::test]
    fn embedded_board_survives_preview_cleanup_and_exports_original_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.cubby-canvas");
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            19,
            31,
            image::Rgba([160, 120, 90, 111]),
        ));
        let mut doc = canvas::CanvasDoc::default();
        let item = canvas::CanvasItem::from_png(&png(&img).unwrap(), 20., 5., 180.).unwrap();
        let old = item.path.clone();
        doc.items.push(item);
        canvas::save_file(&file, &doc).unwrap();
        doc.items[0].rot = 90.;
        canvas::save_file(&file, &doc).unwrap();
        drop(doc);
        assert!(!old.exists());
        let doc = canvas::load_file(&file).unwrap();
        let item = &doc.items[0];
        assert_ne!(item.path, old);
        let pieces = [canvas::ExportPiece {
            path: item.path.clone(),
            x: 20.,
            y: 5.,
            w: 180.,
            h: 120.,
            rot: item.rot,
            flip_h: false,
            flip_v: false,
        }];
        let out = dir.path().join("out.png");
        assert_eq!(
            canvas::compose_png(&pieces, &[], &out, true).unwrap(),
            (31, 19)
        );
        assert_eq!(
            image::open(out).unwrap().into_rgba8(),
            img.rotate90().into_rgba8()
        );
    }
}
