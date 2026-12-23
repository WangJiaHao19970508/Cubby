//! 查看器的几何编辑：旋转 / 镜像 / 裁切 / 通道。
//!
//! 移植自 egui 版 `crates/cubby/src/image_edit.rs`（D4 复合 8 态那套几何原样搬过来），
//! 只是像素容器从 `egui::ColorImage` 换成 `image::RgbaImage`。
//!
//! 旋转 / 镜像只改画面；**裁切确认才写盘**（顶栏「另存副本 / 修改原图」两态，
//! 每次开查看器回到副本）。通道开关同样只改画面。
//!
//! 注意：GPUI 查看器的像素是 **BGRA**（上传给 GPU 前换过序），所以这里所有通道
//! 索引都按 BGRA 走（0=B 1=G 2=R 3=A），落盘前再换回 RGBA。

use image::{Rgba, RgbaImage};

/// 画面变换：先水平镜像（若 `mirrored`），再顺时针旋转 `quarter` 个 90°。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Transform {
    pub mirrored: bool,
    /// 0..=3，顺时针 90° 的次数。
    pub quarter: u8,
}

impl Transform {
    pub const IDENTITY: Self = Self { mirrored: false, quarter: 0 };

    pub fn is_identity(&self) -> bool {
        !self.mirrored && self.quarter % 4 == 0
    }
    pub fn rotate_cw(self) -> Self {
        Self { quarter: (self.quarter + 1) % 4, ..self }
    }
    pub fn rotate_ccw(self) -> Self {
        Self { quarter: (self.quarter + 3) % 4, ..self }
    }
    /// 「对结果做水平镜像」= `M · R(q) · M^m`，把镜像推到最左边得 `mirrored ^= 1, q = -q`。
    pub fn flip_h(self) -> Self {
        Self { mirrored: !self.mirrored, quarter: (4 - self.quarter % 4) % 4 }
    }
    pub fn output_size(&self, size: (u32, u32)) -> (u32, u32) {
        if self.quarter % 2 == 0 { size } else { (size.1, size.0) }
    }
    /// 把变换刷到像素上（只分配一次目标图）。
    pub fn apply(&self, base: &RgbaImage) -> RgbaImage {
        if self.is_identity() {
            return base.clone();
        }
        let (w, h) = base.dimensions();
        let (ow, oh) = self.output_size((w, h));
        let quarter = self.quarter % 4;
        let mut out = RgbaImage::new(ow, oh);
        for y in 0..h {
            for x in 0..w {
                let sx = if self.mirrored { w - 1 - x } else { x };
                let (dx, dy) = match quarter {
                    0 => (sx, y),
                    // 顺时针 90°：(x, y) → (h-1-y, x)
                    1 => (h - 1 - y, sx),
                    2 => (w - 1 - sx, h - 1 - y),
                    // 顺时针 270°（= 逆时针 90°）：(x, y) → (y, w-1-x)
                    _ => (y, w - 1 - sx),
                };
                out.put_pixel(dx, dy, *base.get_pixel(x, y));
            }
        }
        out
    }
}

/// 归一化裁切框：`[x0, y0, x1, y1]`，都在 0..=1，相对**当前画面**。
pub type CropRect = [f32; 4];
/// 裁切框至少要占这么大，不然确认后只剩一条缝。
pub const CROP_MIN: f32 = 0.04;

/// 指针落在裁切框的哪个部位。
///
/// 0..7 = 八个把手（左上起顺时针），8 = 框内（整体拖动），9 = 框外（按下另起新框）。
/// 把手优先于边、边优先于框内 —— 否则在角上永远只能平移。
pub fn hit_handle(frame: [f32; 4], pointer: (f32, f32), tolerance: f32) -> u8 {
    let [left, top, right, bottom] = frame;
    let (px, py) = pointer;
    let l = (px - left).abs() <= tolerance;
    let r = (px - right).abs() <= tolerance;
    let t = (py - top).abs() <= tolerance;
    let b = (py - bottom).abs() <= tolerance;
    let within_x = px >= left - tolerance && px <= right + tolerance;
    let within_y = py >= top - tolerance && py <= bottom + tolerance;
    match (l, r, t, b) {
        (true, _, true, _) => 0,
        (_, true, true, _) => 2,
        (_, true, _, true) => 4,
        (true, _, _, true) => 6,
        (_, _, true, _) if within_x => 1,
        (_, true, _, _) if within_y => 3,
        (_, _, _, true) if within_x => 5,
        (true, _, _, _) if within_y => 7,
        _ if within_x && within_y => 8,
        _ => 9,
    }
}

/// 把任意顺序的两个角规整成 `[x0, y0, x1, y1]`，夹进画面并保证不小于 [`CROP_MIN`]。
pub fn normalize_crop(rect: CropRect) -> CropRect {
    let mut x0 = rect[0].min(rect[2]).clamp(0.0, 1.0);
    let mut x1 = rect[0].max(rect[2]).clamp(0.0, 1.0);
    let mut y0 = rect[1].min(rect[3]).clamp(0.0, 1.0);
    let mut y1 = rect[1].max(rect[3]).clamp(0.0, 1.0);
    if x1 - x0 < CROP_MIN {
        if x1 >= 1.0 {
            x1 = 1.0;
            x0 = (x1 - CROP_MIN).max(0.0);
        } else {
            x1 = (x0 + CROP_MIN).min(1.0);
        }
    }
    if y1 - y0 < CROP_MIN {
        if y1 >= 1.0 {
            y1 = 1.0;
            y0 = (y1 - CROP_MIN).max(0.0);
        } else {
            y1 = (y0 + CROP_MIN).min(1.0);
        }
    }
    [x0, y0, x1, y1]
}

/// 把归一化裁切框落到像素上。框小到没有像素时返回 `None`。
pub fn crop(base: &RgbaImage, rect: CropRect) -> Option<RgbaImage> {
    let (w, h) = base.dimensions();
    let x0 = ((rect[0].clamp(0.0, 1.0) * w as f32).round() as u32).min(w.saturating_sub(1));
    let y0 = ((rect[1].clamp(0.0, 1.0) * h as f32).round() as u32).min(h.saturating_sub(1));
    let x1 = ((rect[2].clamp(0.0, 1.0) * w as f32).round() as u32).min(w);
    let y1 = ((rect[3].clamp(0.0, 1.0) * h as f32).round() as u32).min(h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(image::imageops::crop_imm(base, x0, y0, x1 - x0, y1 - y0).to_image())
}

/// 通道开关落在 BGRA 像素上：被关掉的通道清零、alpha 至少留 1（否则整张隐身）。
/// 右键单独显示一个通道：index 0=R 1=G 2=B 3=A；再点同一个已单独显示的通道则恢复全部。
pub fn toggle_solo(current: [bool; 4], index: usize) -> [bool; 4] {
    if index >= 4 {
        return current;
    }
    let already_solo = (0..4).all(|i| current[i] == (i == index));
    if already_solo {
        return [true; 4];
    }
    let mut next = [false; 4];
    next[index] = true;
    next
}

pub fn with_channels(base: &RgbaImage, channels: [bool; 4]) -> RgbaImage {
    if channels == [true; 4] {
        return base.clone();
    }
    // 单独看 A（alpha）时摊平成灰度蒙版（白=不透明、黑=透明），不然全黑底根本看不出形状。
    if channels == [false, false, false, true] {
        let mut out = base.clone();
        for pixel in out.pixels_mut() {
            let a = pixel.0[3];
            *pixel = Rgba([a, a, a, 255]);
        }
        return out;
    }
    let mut out = base.clone();
    for pixel in out.pixels_mut() {
        let Rgba(v) = *pixel;
        // v = [B, G, R, A]
        let mut next = v;
        if !channels[2] {
            next[0] = 0;
        }
        if !channels[1] {
            next[1] = 0;
        }
        if !channels[0] {
            next[2] = 0;
        }
        if !channels[3] {
            next[3] = 255;
        }
        *pixel = Rgba(next);
    }
    out
}

/// 后台的写盘任务：**拿原文件重新解码**，套同一份几何变换 / 通道 / 裁切框，再落盘。
///
/// 为什么不直接写查看器里的 `base`：`base` 是为了显示降到 4096 长边的副本
/// （14400×7200 的图在这里只有 3600×1800），直接裁它会掉分辨率 ——
/// 实测裁完只剩 3312×1656。也不能在 UI 线程做：全图解码 + JPEG 编码要几秒，
/// 冻住的这几秒里界面一动不动，用户会以为操作被取消了。
pub fn rotated_size((w,h):(u32,u32),degrees:f32)->(u32,u32) {
    let (s,c)=degrees.to_radians().sin_cos();
    let round=|n:f32|(n-0.001).ceil().max(1.) as u32;
    (round(w as f32*c.abs()+h as f32*s.abs()),round(h as f32*c.abs()+w as f32*s.abs()))
}

pub fn white_rotate(src:&RgbaImage,degrees:f32)->RgbaImage {
    let (w,h)=src.dimensions();
    let (ow,oh)=rotated_size((w,h),degrees);
    let (s,c)=degrees.to_radians().sin_cos();
    RgbaImage::from_fn(ow,oh,|x,y|{
        let dx=x as f32-(ow-1) as f32*0.5;
        let dy=y as f32-(oh-1) as f32*0.5;
        let u=c*dx+s*dy+(w-1) as f32*0.5;
        let v=c*dy-s*dx+(h-1) as f32*0.5;
        let mut out=[255f32;4];
        let (i,j)=(u.floor() as i32,v.floor() as i32);
        let (a,b)=(u-i as f32,v-j as f32);
        for (xx,yy,t) in [(i,j,(1.-a)*(1.-b)),(i+1,j,a*(1.-b)),(i,j+1,(1.-a)*b),(i+1,j+1,a*b)] {
            if let Some(p)=src.get_pixel_checked(xx as u32,yy as u32) {
                for k in 0..4 {out[k]+=(p[k] as f32-255.)*t;}
            }
        }
        image::Rgba(out.map(|x|x.round() as u8))
    })
}

#[cfg(test)]
#[test]
fn rotate_before_crop_with_white_corners(){
    let src=RgbaImage::from_pixel(12,6,image::Rgba([10,20,30,255]));
    assert_eq!(white_rotate(&src,90.).dimensions(),(6,12));
    let result=white_rotate(&src,45.);
    assert_eq!(result.get_pixel(0,0).0,[255;4]);
    assert_eq!(crop(&result,[0.4,0.4,0.6,0.6]).unwrap().get_pixel(0,0).0,[10,20,30,255]);
}

pub struct SaveJob {
    rx: std::sync::mpsc::Receiver<Result<(String, std::path::PathBuf), String>>,
}
impl SaveJob {
    pub fn spawn(
        path: std::path::PathBuf,
        rect: Option<(CropRect,f32)>,
        transform: Transform,
        channels: [bool; 4],
        overwrite: bool,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = (|| {
                let full = serpent_thumb::decode_oriented(&path)
                    .map_err(|error| format!("解码原图失败：{error}"))?
                    .to_rgba8();
                // 几何变换（`base` 与全图同一套坐标系，裁切框是相对画面归一化的，
                // 所以「先变换、后裁切」这个顺序必须和显示时一致）。
                let transformed = transform.apply(&full);
                drop(full);
                // 通道逻辑按 BGRA 写（见本文件顶部注释），这里换过去再换回来。
                let mut pixels = transformed;
                for pixel in pixels.pixels_mut() { pixel.0.swap(0, 2); }
                let pixels = if channels == [true; 4] { pixels } else { with_channels(&pixels, channels) };
                let cut = match rect {
                    Some((rect,angle)) => {
                        let (w,h)=rotated_size(pixels.dimensions(),angle);
                        if angle!=0. && w as u64*h as u64>120_000_000 {return Err("旋转后画面过大，请缩小图片或调整角度".into())}
                        let pixels=if angle==0. {pixels}else{white_rotate(&pixels,angle)};
                        crop(&pixels, rect).ok_or_else(|| "裁切框太小，没有像素可留".to_string())? },
                    None => pixels,
                };
                let mut out = cut;
                for pixel in out.pixels_mut() { pixel.0.swap(0, 2); }
                write_pixels(&out, &path, overwrite)
            })();
            let _ = tx.send(result);
        });
        Self { rx }
    }
    pub fn poll(&self) -> Option<Result<(String, std::path::PathBuf), String>> {
        self.rx.try_recv().ok()
    }
}

/// 另存 / 覆盖：`base` 是**要写出的像素**（RGBA 顺序，调用方先换回来）。
/// 返回写出的路径文案。编码失败时源文件不动。
/// 写盘结果：`(给用户看的那句话, 实际写到的文件)`。
///
/// 第二个值不能省：主窗口要拿它把**这张图的缩略图缓存**作废，
/// 否则网格里还挂着裁切前的那张图，得退出重进才换（用户报的「裁剪后的图像
/// 不能实时在文件夹里刷新，需要返回再进来才有」）。
pub fn write_pixels(
    pixels: &RgbaImage,
    source: &std::path::Path,
    overwrite: bool,
) -> Result<(String, std::path::PathBuf), String> {
    let dir = source
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    if overwrite {
        let format = image::ImageFormat::from_path(source)
            .map_err(|_| "修改原图失败：这个扩展名不支持写回，请改用「另存副本」".to_string())?;
        // **JPEG 编码器不收 Rgba8**，必须先丢掉 alpha 通道。
        // egui 版一直有这一步，GPUI 版漏了 → 覆盖原图必然失败；错误提示只闪 2.6 秒，
        // 用户看到的就是「点完裁切、裁切框还在、什么都没发生」，等于以为被取消了。
        let dynamic = if matches!(format, image::ImageFormat::Jpeg) {
            image::DynamicImage::ImageRgb8(image::DynamicImage::ImageRgba8(pixels.clone()).to_rgb8())
        } else {
            image::DynamicImage::ImageRgba8(pixels.clone())
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|span| span.as_nanos())
            .unwrap_or(0);
        // 同目录临时文件（同盘 rename 才原子）；以 `.` 开头且带 `.tmp` 后缀，
        // 扫描会跳过 —— 上一版 `wide.cubby-tmp.jpg` 那种 0 字节坏条目就是这么
        // 挂进网格里、还顶替了原图当封面的。
        let temp = dir.join(format!(".cubby-tmp-{}-{nanos}.tmp", std::process::id()));
        dynamic.save_with_format(&temp, format).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("修改原图失败：{error}（原文件未改动，可改用「另存副本」）")
        })?;
        // 目标被别的程序占着时 rename 会失败，等一会儿再试（同盘不会真的卡很久）。
        let mut last = None;
        let mut renamed = false;
        for _ in 0..12 {
            match std::fs::rename(&temp, source) {
                Ok(()) => { renamed = true; break; }
                Err(error) => {
                    last = Some(error);
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
            }
        }
        if !renamed {
            let _ = std::fs::remove_file(&temp);
            let error = last.map(|e| e.to_string()).unwrap_or_default();
            return Err(format!("修改原图失败：{error}（原文件未改动）"));
        }
        return Ok((format!("已覆盖原图：{}", source.display()), source.to_path_buf()));
    }
    let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
    let mut index = 0;
    loop {
        let name = if index == 0 { format!("{stem}.png") } else { format!("{stem}_{index}.png") };
        let path = dir.join(name);
        if path == source {
            index += 1;
            continue;
        }
        if path.exists() {
            index += 1;
            continue;
        }
        pixels.save_with_format(&path, image::ImageFormat::Png).map_err(|e| format!("保存失败：{e}"))?;
        return Ok((format!("已另存：{}", path.display()), path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> RgbaImage {
        let mut image = RgbaImage::new(2, 3);
        for (index, pixel) in image.pixels_mut().enumerate() {
            *pixel = Rgba([index as u8, 0, 0, 255]);
        }
        image
    }
    fn order(image: &RgbaImage) -> Vec<u8> {
        image.pixels().map(|p| p.0[0]).collect()
    }

    #[test]
    fn four_quarter_turns_are_identity() {
        let base = sample();
        let mut t = Transform::IDENTITY;
        for _ in 0..4 {
            t = t.rotate_cw();
        }
        assert!(t.is_identity());
        assert_eq!(order(&t.apply(&base)), order(&base));
    }
    #[test]
    fn double_flips_are_identity() {
        let base = sample();
        assert!(Transform::IDENTITY.flip_h().flip_h().is_identity());
        assert_eq!(order(&Transform::IDENTITY.flip_h().flip_h().apply(&base)), order(&base));
    }
    #[test]
    fn clockwise_turn_swaps_axes() {
        let turned = Transform::IDENTITY.rotate_cw().apply(&sample());
        assert_eq!(turned.dimensions(), (3, 2));
        assert_eq!(order(&turned), vec![4, 2, 0, 5, 3, 1]);
    }
    #[test]
    fn crop_keeps_the_requested_window() {
        let cut = crop(&sample(), [0.0, 0.0, 0.5, 0.6667]).unwrap();
        assert_eq!(cut.dimensions(), (1, 2));
        assert_eq!(order(&cut), vec![0, 2]);
        assert!(crop(&sample(), [0.5, 0.5, 0.5, 0.9]).is_none());
        assert!(crop(&sample(), [0.9, 0.9, 0.1, 0.1]).is_none());
    }
    #[test]
    fn handles_beat_edges_and_edges_beat_the_inside() {
        let frame = [100.0, 100.0, 300.0, 200.0];
        assert_eq!(hit_handle(frame, (102.0, 98.0), 6.0), 0);
        assert_eq!(hit_handle(frame, (298.0, 99.0), 6.0), 2);
        assert_eq!(hit_handle(frame, (299.0, 201.0), 6.0), 4);
        assert_eq!(hit_handle(frame, (101.0, 199.0), 6.0), 6);
        assert_eq!(hit_handle(frame, (200.0, 101.0), 6.0), 1);
        assert_eq!(hit_handle(frame, (297.0, 150.0), 6.0), 3);
        assert_eq!(hit_handle(frame, (200.0, 198.0), 6.0), 5);
        assert_eq!(hit_handle(frame, (103.0, 150.0), 6.0), 7);
        assert_eq!(hit_handle(frame, (200.0, 150.0), 6.0), 8);
        assert_eq!(hit_handle(frame, (20.0, 20.0), 6.0), 9);
    }
    #[test]
    fn normalize_fixes_order_and_keeps_a_usable_size() {
        assert_eq!(normalize_crop([0.8, 0.9, 0.2, 0.1]), [0.2, 0.1, 0.8, 0.9]);
        let thin = normalize_crop([0.5, 0.5, 0.5, 0.9]);
        assert!((thin[2] - thin[0] - CROP_MIN).abs() < 1e-6);
        let edge = normalize_crop([1.0, 0.2, 1.0, 0.6]);
        assert!(edge[2] <= 1.0 && edge[0] >= 0.0 && edge[2] - edge[0] >= CROP_MIN - 1e-6);
    }
    #[test]
    fn channels_zero_out_their_own_only() {
        let base = RgbaImage::from_pixel(1, 1, Rgba([10, 20, 30, 40])); // BGRA
        // channels 按 [R, G, B, A] 说事，像素是 BGRA：只留 R 时 B/G 清零。
        let only_red = with_channels(&base, [true, false, false, true]);
        assert_eq!(only_red.get_pixel(0, 0).0, [0, 0, 30, 40]);
        let no_alpha = with_channels(&base, [true, true, true, false]);
        assert_eq!(no_alpha.get_pixel(0, 0).0[3], 255);
        assert_eq!(with_channels(&base, [true; 4]).get_pixel(0, 0).0, [10, 20, 30, 40]);
    }

    #[test]
    fn right_click_solo_isolates_channels_and_exports_grayscale_alpha() {
        assert_eq!(toggle_solo([true; 4], 0), [true, false, false, false]);
        assert_eq!(toggle_solo([true, false, false, false], 0), [true; 4]);
        assert_eq!(toggle_solo([true, false, false, false], 2), [false, false, true, false]);
        let base = RgbaImage::from_pixel(1, 1, Rgba([10, 20, 30, 77])); // BGRA
        assert_eq!(with_channels(&base, toggle_solo([true; 4], 0)).get_pixel(0, 0).0, [0, 0, 30, 255]);
        assert_eq!(with_channels(&base, toggle_solo([true; 4], 1)).get_pixel(0, 0).0, [0, 20, 0, 255]);
        assert_eq!(with_channels(&base, toggle_solo([true; 4], 2)).get_pixel(0, 0).0, [10, 0, 0, 255]);
        assert_eq!(with_channels(&base, toggle_solo([true; 4], 3)).get_pixel(0, 0).0, [77, 77, 77, 255]);
    }
    #[test]
    fn write_pixels_copies_or_overwrites_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("原图.png");
        RgbaImage::from_pixel(2, 2, Rgba([1, 2, 3, 255])).save(&source).unwrap();
        let pixels = RgbaImage::from_pixel(2, 2, Rgba([9, 9, 9, 255]));
        let (copied, first) = write_pixels(&pixels, &source, false).unwrap();
        assert!(copied.contains("已另存"));
        assert!(first.exists() && first != source, "副本路径要能定位到新文件");
        assert_eq!(image::open(&source).unwrap().to_rgba8().get_pixel(0, 0).0, [1, 2, 3, 255]);
        // 原图不动，第二份副本继续往后编号（原图已被跳过，_1 也被占了）。
        let (extra, _) = write_pixels(&pixels, &source, false).unwrap();
        assert!(extra.contains("_2.png"), "{extra}");
        let (over, written) = write_pixels(&pixels, &source, true).unwrap();
        assert!(over.contains("已覆盖"));
        assert_eq!(written, source, "覆盖时返回的就是原路径");
        assert_eq!(image::open(&source).unwrap().to_rgba8().get_pixel(0, 0).0, [9, 9, 9, 255]);
    }
    #[test]
    fn overwriting_a_jpeg_drops_alpha_and_leaves_no_temp() {
        // 回归：JPEG 编码器不收 Rgba8，漏了这步覆盖原图必然失败（用户「为啥取消了」）。
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("shot.jpg");
        image::RgbImage::from_pixel(8, 6, image::Rgb([10, 20, 30])).save(&source).unwrap();        let pixels = RgbaImage::from_pixel(4, 3, Rgba([200, 100, 50, 128]));
        let (message, written) = write_pixels(&pixels, &source, true).unwrap();
        assert!(message.contains("已覆盖"), "{message}");
        assert_eq!(written, source);
        assert_eq!(image::open(&source).unwrap().to_rgba8().dimensions(), (4, 3));
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|item| item.ok())
            .map(|item| item.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".cubby-tmp") || name.contains("cubby-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "临时文件要清理干净：{leftovers:?}");
    }
}
