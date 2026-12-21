//! 借系统能力出图：PDF 用 Windows.Data.Pdf，其他格式问资源管理器要缩略图。
//!
//! 两者都是 Windows 自带组件，不需要额外安装。

use std::path::Path;

use image::DynamicImage;

#[cfg(windows)]
fn init_com() {
    use std::cell::Cell;
    thread_local!(static READY: Cell<bool> = const { Cell::new(false) });
    READY.with(|ready| {
        if !ready.get() {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_MULTITHREADED,
                );
            }
            ready.set(true);
        }
    });
}

/// 等一个 WinRT 异步操作出结果。
///
/// windows 0.62 起 `IAsyncOperation` 的阻塞 `get()` 被删掉了（0.61 还有），
/// 但两个版本的 `IntoFuture` / `Future` 实现都在。这里自带一个最小 `block_on`，
/// 让同一份共享代码在两个 windows 版本下都能编，也不用给模块加新依赖。
#[cfg(windows)]
fn block_on<F: std::future::IntoFuture>(future: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    struct Signal(std::thread::Thread);
    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    let signal = Arc::new(Signal(std::thread::current()));
    let waker = Waker::from(signal);
    let mut context = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future.into_future());
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}

/// PDF 页数。
#[cfg(windows)]
pub fn pdf_page_count(source: &Path) -> Result<u32, String> {
    init_com();
    open_pdf(source)?.PageCount().map_err(|e| e.message())
}

#[cfg(windows)]
fn open_pdf(source: &Path) -> Result<windows::Data::Pdf::PdfDocument, String> {
    use windows::core::HSTRING;
    let path = std::fs::canonicalize(source).map_err(|e| e.to_string())?;
    // canonicalize 会加 `\\?\` 前缀，StorageFile 不认。
    let text = path.to_string_lossy().trim_start_matches(r"\\?\").to_string();
    let file = windows::Storage::StorageFile::GetFileFromPathAsync(&HSTRING::from(text))
        .and_then(block_on)
        .map_err(|e| e.message())?;
    windows::Data::Pdf::PdfDocument::LoadFromFileAsync(&file)
        .and_then(block_on)
        .map_err(|e| format!("打不开 PDF：{}", e.message()))
}

/// 把 PDF 第 `index` 页渲染成宽 `width` 像素的图。
#[cfg(windows)]
pub fn pdf_page(source: &Path, index: u32, width: u32) -> Result<DynamicImage, String> {
    use windows::Data::Pdf::PdfPageRenderOptions;
    use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
    init_com();
    let run = || -> windows::core::Result<Vec<u8>> {
        let document = open_pdf(source).map_err(|m| windows::core::Error::new(windows::core::HRESULT(-1), m))?;
        let page = document.GetPage(index)?;
        let options = PdfPageRenderOptions::new()?;
        options.SetDestinationWidth(width)?;
        let stream = InMemoryRandomAccessStream::new()?;
        block_on(page.RenderWithOptionsToStreamAsync(&stream, &options)?)?;
        let size = stream.Size()? as u32;
        let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
        block_on(reader.LoadAsync(size)?)?;
        let mut bytes = vec![0u8; size as usize];
        reader.ReadBytes(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = run().map_err(|e| e.message())?;
    image::load_from_memory(&bytes).map_err(|e| e.to_string())
}

/// 资源管理器缩略图（只要真缩略图，不要通用图标 —— 否则所有文件都会变成同一个图标）。
#[cfg(windows)]
pub fn shell_thumbnail(source: &Path, edge: u32) -> Result<DynamicImage, String> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::Shell::*;
    init_com();
    unsafe {
        let path = HSTRING::from(source.as_os_str());
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None).map_err(|e| e.message())?;
        let flags = SIIGBF(SIIGBF_BIGGERSIZEOK.0 | SIIGBF_THUMBNAILONLY.0);
        let bitmap = factory
            .GetImage(SIZE { cx: edge as i32, cy: edge as i32 }, flags)
            .map_err(|e| e.message())?;
        let object = HGDIOBJ(bitmap.0);
        let mut info = BITMAP::default();
        GetObjectW(object, std::mem::size_of::<BITMAP>() as i32, Some(&mut info as *mut _ as *mut _));
        let (width, height) = (info.bmWidth.max(0) as u32, info.bmHeight.unsigned_abs());
        let mut header = BITMAPINFO::default();
        header.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        header.bmiHeader.biWidth = width as i32;
        header.bmiHeader.biHeight = -(height as i32); // 负数 = 自上而下
        header.bmiHeader.biPlanes = 1;
        header.bmiHeader.biBitCount = 32;
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        let dc = CreateCompatibleDC(None);
        let lines = GetDIBits(dc, bitmap, 0, height, Some(pixels.as_mut_ptr() as *mut _), &mut header, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(object);
        if lines == 0 || width == 0 {
            return Err("资源管理器没有给出缩略图".into());
        }
        // BGRA → RGBA；整张 alpha 为 0 说明位图不带透明通道。
        let opaque = pixels.chunks_exact(4).all(|p| p[3] == 0);
        for p in pixels.chunks_exact_mut(4) {
            p.swap(0, 2);
            if opaque {
                p[3] = 255;
            }
        }
        image::RgbaImage::from_raw(width, height, pixels)
            .map(trim_padded_canvas)
            .map(DynamicImage::ImageRgba8)
            .ok_or_else(|| "缩略图尺寸不对".into())
    }
}

/// 裁掉「贴在左上角的小预览 + 右下单色填充」这块画布。
///
/// 有的缩略图扩展（3ds Max 就是）不按请求尺寸出图，而是先给一块整画布，
/// 再把真正的小预览贴在左上角，右边和下面填成单色。结果就是
/// 2026-11-07 用户看到的那张：卡片右下大片白色、图没铺满。
///
/// 判据是**内容包围盒贴着左上角**（左边、上边都在 2px 以内）—— 扫描页那种
/// 四周留白、内容居中的图，包围盒离两边都很远，直接放过，免得把页边距裁掉。
/// 单看 `(0,0)` 一个像素不行：贴图边缘有抗锯齿，最外圈常是 253 那种近白色。
fn trim_padded_canvas(image: image::RgbaImage) -> image::RgbaImage {
    let (width, height) = image.dimensions();
    if width < 16 || height < 16 {
        return image;
    }
    // 右下角那片填充是什么颜色，以它为准。
    let pad = *image.get_pixel(width - 1, height - 1);
    let is_pad = |p: &image::Rgba<u8>| -> bool {
        // 留 2 的容差：扩展有时写在 254 和 255 之间抖。
        p.0.iter().zip(pad.0.iter()).all(|(a, b)| a.abs_diff(*b) <= 2)
    };
    // 非填充像素的包围盒。
    let (mut left, mut top) = (width, height);
    let (mut right, mut bottom) = (0u32, 0u32);
    for y in 0..height {
        for x in 0..width {
            if !is_pad(image.get_pixel(x, y)) {
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
        }
    }
    // 内容不贴左上角（或者整张都是填充色）：白边是图自己的一部分，不裁。
    if left > 2 || top > 2 || right == 0 {
        return image;
    }
    // 光看包围盒还不够：预览图边缘常有一两个零星的浅色像素（细边框、水印），
    // 会把右/下边界撑到老远 —— 实测 3ds Max 那两张就多出十几像素。这里改按
    // **整列/整行与填充色的平均差**判断：一整列几乎都是填充色才算填充。
    let column_is_pad = |x: u32| {
        let mut sum = 0u32;
        for y in 0..height {
            let p = image.get_pixel(x, y);
            sum += (0..3).map(|i| p.0[i].abs_diff(pad.0[i]) as u32).sum::<u32>();
        }
        sum / (height * 3).max(1) <= 6
    };
    let row_is_pad = |y: u32| {
        let mut sum = 0u32;
        for x in 0..width {
            let p = image.get_pixel(x, y);
            sum += (0..3).map(|i| p.0[i].abs_diff(pad.0[i]) as u32).sum::<u32>();
        }
        sum / (width * 3).max(1) <= 6
    };
    while right > 16 && column_is_pad(right - 1) {
        right -= 1;
    }
    while bottom > 16 && row_is_pad(bottom - 1) {
        bottom -= 1;
    }
    if right == width && bottom == height {
        return image;
    }
    // 裁完还得是张像样的图（至少 32px 见方），否则宁可原样留着。
    if right < 32 || bottom < 32 {
        return image;
    }
    image::imageops::crop_imm(&image, 0, 0, right, bottom).to_image()
}

#[cfg(not(windows))]
pub fn pdf_page_count(_: &Path) -> Result<u32, String> {
    Err("仅 Windows 支持".into())
}

/// 让系统解码器**按缩小后的尺寸出像素**（只对 JPEG 有实际收益）。
///
/// JPEG 的 DCT 天然支持 1/2、1/4、1/8 的缩放解码：直接把「要多大」告诉解码器，
/// 它做小尺寸 IDCT，就不会先解出上亿像素再让我们缩一遍 —— 自带看图软件快就是
/// 快在这一步。返回 `None` 表示这条路走不通（不是 JPEG / 解不了 / 格式不认识），
/// 调用方按原路走。
#[cfg(windows)]
pub fn scaled_jpeg(source: &Path, max_edge: u32) -> Option<image::RgbaImage> {
    use windows::core::{HSTRING, Interface};
    use windows::Win32::Foundation::GENERIC_READ;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    init_com();
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory
            .CreateDecoderFromFilename(
                &HSTRING::from(source.as_os_str()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut width, mut height) = (0u32, 0u32);
        frame.GetSize(&mut width, &mut height).ok()?;
        if width == 0 || height == 0 { return None; }
        // 和 `preview::source_dimensions_ok` 同一道闸：太大就不解，交回旧路径去报错。
        if width > 32_768 || height > 32_768 || u64::from(width) * u64::from(height) > 300_000_000 {
            return None;
        }
        let long = width.max(height);
        let transform: IWICBitmapSourceTransform = frame.cast().ok()?;
        // 解码器只认几档尺寸（JPEG 是 1/1、1/2、1/4、1/8），而且更愿意给「比你要的
        // 大」的那一档：要 4096 它会回 7200。比目标大一半以上的话就再降一档问一次，
        // 让返回的尺寸刚好落在目标附近，省掉我们自己那次大图缩放。
        let mut want_w = width;
        let mut want_h = height;
        let mut chosen = false;
        if long > max_edge {
            let mut k = f64::from(max_edge) / f64::from(long);
            for _ in 0..4 {
                let mut candidate_w = ((f64::from(width) * k).round() as u32).max(1);
                let mut candidate_h = ((f64::from(height) * k).round() as u32).max(1);
                if transform.GetClosestSize(&mut candidate_w, &mut candidate_h).is_ok()
                    && candidate_w > 0
                    && candidate_h > 0
                {
                    want_w = candidate_w;
                    want_h = candidate_h;
                    if candidate_w.max(candidate_h) <= (max_edge * 3 / 2) {
                        chosen = true;
                        break;
                    }
                }
                k *= 0.5;
            }
        } else {
            chosen = true;
        }
        if !chosen || (want_w >= width && want_h >= height && long > max_edge) {
            // 没有缩放能力（或缩不动）：这条路没意义，交给 `image` crate。
            return None;
        }
        let mut format = GUID_WICPixelFormat32bppBGR;
        transform.GetClosestPixelFormat(&mut format).ok()?;
        let bpp = if format == GUID_WICPixelFormat24bppBGR {
            3
        } else if format == GUID_WICPixelFormat32bppBGR || format == GUID_WICPixelFormat32bppBGRA {
            4
        } else {
            return None;
        };
        let stride = want_w as usize * bpp;
        let mut buffer = vec![0u8; stride * want_h as usize];
        transform
            .CopyPixels(
                std::ptr::null(),
                want_w,
                want_h,
                &format,
                WICBitmapTransformRotate0,
                stride as u32,
                &mut buffer,
            )
            .ok()?;
        // WIC 给的是 BGR(A)，查看器管线要 RGBA（`preview::bgra` 之后再换成 BGRA）。
        let mut pixels = Vec::with_capacity(want_w as usize * want_h as usize * 4);
        for y in 0..want_h as usize {
            let row = &buffer[y * stride..];
            for x in 0..want_w as usize {
                let p = &row[x * bpp..];
                pixels.extend_from_slice(&[p[2], p[1], p[0], if bpp == 4 { p[3] } else { 255 }]);
            }
        }
        let image = image::RgbaImage::from_raw(want_w, want_h, pixels)?;
        Some(image)
    }
}

#[cfg(not(windows))]
pub fn scaled_jpeg(_: &Path, _: u32) -> Option<image::RgbaImage> {
    None
}


#[cfg(not(windows))]
pub fn pdf_page(_: &Path, _: u32, _: u32) -> Result<DynamicImage, String> {
    Err("仅 Windows 支持".into())
}
#[cfg(not(windows))]
pub fn shell_thumbnail(_: &Path, _: u32) -> Result<DynamicImage, String> {
    Err("仅 Windows 支持".into())
}


#[cfg(test)]
mod tests {
    use super::*;

    /// 白填充的画布，左上角画一块深色「预览」。
    fn canvas(width: u32, height: u32, content: (u32, u32), origin: (u32, u32)) -> image::RgbaImage {
        let mut image = image::RgbaImage::from_pixel(width, height, image::Rgba([255, 255, 255, 255]));
        for y in origin.1..(origin.1 + content.1).min(height) {
            for x in origin.0..(origin.0 + content.0).min(width) {
                // 用深浅交错，免得整块同色被当成填充。
                let shade = 60 + ((x + y) % 7) as u8 * 3;
                image.put_pixel(x, y, image::Rgba([shade, shade, shade, 255]));
            }
        }
        image
    }

    #[test]
    fn trims_canvas_with_preview_pinned_to_top_left() {
        // 3ds Max 那种：768×498 画布，预览贴在左上，右边和下边填白。
        let out = trim_padded_canvas(canvas(768, 498, (513, 333), (0, 0)));
        assert_eq!(out.dimensions(), (513, 333));
    }

    #[test]
    fn keeps_full_bleed_image() {
        let out = trim_padded_canvas(canvas(448, 291, (448, 291), (0, 0)));
        assert_eq!(out.dimensions(), (448, 291));
    }

    #[test]
    fn keeps_centred_page_margins() {
        // 扫描页那种四周留白、内容居中的图，白边是图的一部分。
        let out = trim_padded_canvas(canvas(400, 400, (200, 200), (100, 100)));
        assert_eq!(out.dimensions(), (400, 400));
    }
}
