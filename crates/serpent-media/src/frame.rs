//! 从视频里抽一帧 poster。
//!
//! 产出的是**解码后的像素**（`DynamicImage`），不负责缩放与落盘 —— 那属于
//! `serpent-thumb` 的职责。这样「长边怎么缩、用哪种滤波器、只缩不放」只有一
//! 份实现，视频与静态图走完全相同的策略。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use image::DynamicImage;

use super::probe::{self, MediaInfo};
use super::MediaError;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 临时帧文件路径。带 pid + 自增序号，避免并发导入时互相覆盖。
fn temp_frame_path(extension: &str) -> PathBuf {
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!(
        "serpent-frame-{}-{unique}.{extension}",
        std::process::id()
    );
    std::env::temp_dir().join(name)
}

/// 抽一帧并解码为图像。
///
/// `at_seconds` 为抽取时间点；调用方通常用 [`poster_timestamp_for`] 得到。
pub fn decode_video_frame(source: &Path, at_seconds: f64) -> Result<DynamicImage, MediaError> {
    let target = temp_frame_path("png");
    extract_frame(source, at_seconds, &target, None)?;
    read_frame(&target)
}

/// 缩略图专用的抽帧：让 ffmpeg 直接缩到目标长边、吐 JPEG。
///
/// 为什么不让 ffmpeg 出全尺寸 PNG 再自己缩（那是 2026-12-03 之前的做法）：
/// 一张 4000×1440 的帧存成 PNG 是几 MB，回到进程里还要用 `image` 解一遍
/// （约 200 ms）、再 Lanczos 缩到 320。SSD 只让「读写」这一小段变快，真正吃时间
/// 的是解码和重编码。这里改由 ffmpeg 在解码时就缩放，产出一张几十 KB 的 JPEG，
/// 进程内只剩 5 ms 量级的解码。
///
/// 长度用 `-2` 而不是 `-1`：yuv420 要求偶数高度，奇数高度会让 ffmpeg 直接失败。
pub fn decode_video_frame_scaled(
    source: &Path,
    at_seconds: f64,
    edge: u32,
) -> Result<DynamicImage, MediaError> {
    let target = temp_frame_path("jpg");
    extract_frame(source, at_seconds, &target, Some(edge.max(16)))?;
    read_frame(&target)
}

fn extract_frame(
    source: &Path,
    at_seconds: f64,
    target: &Path,
    scale_edge: Option<u32>,
) -> Result<(), MediaError> {
    let ffmpeg = super::locate::ffmpeg()?;

    // `-ss` 放在 `-i` 之前是输入级快速 seek，比输出级 seek 快一个量级 ——
    // 对一个 4K 长视频抽一帧时，差别是几秒和几十秒。
    let timestamp = format!("{at_seconds:.3}");
    let mut command = super::probe::command(&ffmpeg);
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-ss",
        &timestamp,
    ]);
    command
        .arg("-i")
        .arg(source)
        .args(["-map", "0:v:0", "-frames:v", "1", "-an", "-sn", "-dn"]);
    if let Some(edge) = scale_edge {
        // `iw*sar`：非方像素（DV / 老 MPEG 那种变形素材）按像素宽高比横向拉伸，
        // 出来的才是「看到的样子」；`setsar=1` 标记成方像素，免得下游再按 SAR 拉一次。
        // 方像素素材（绝大多数，含手机视频）`sar=1`，这一项等于没写。
        // 宽度取偶数：yuv420 的编码器要求，`-2` 只能管高度。
        command.args([
            "-vf",
            &format!("scale='trunc(min({edge},iw*sar)/2)*2':-2,setsar=1"),
        ]);
        // 质量 3 在这个尺寸上和 PNG 看不出差别，体积却只有百分之一。
        command.args(["-q:v", "3"]);
    }
    let output = command
        .args(["-f", "image2"])
        .arg(target)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| MediaError::Frame(format!("无法执行 ffmpeg：{error}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = std::fs::remove_file(target);
        return Err(MediaError::Frame(format!(
            "ffmpeg 抽帧失败（退出码 {:?}）：{}",
            output.status.code(),
            stderr.trim()
        )));
    }
    Ok(())
}

fn read_frame(target: &Path) -> Result<DynamicImage, MediaError> {
    let image = image::ImageReader::open(target)
        .map_err(|error| MediaError::Frame(format!("读取抽帧结果失败：{error}")))?
        .with_guessed_format()
        .map_err(|error| MediaError::Frame(format!("读取抽帧结果失败：{error}")))?
        .decode()
        .map_err(|error| MediaError::Frame(format!("解码抽帧结果失败：{error}")))?;
    let _ = std::fs::remove_file(target);
    Ok(composite_over_gray(image))
}

/// 带透明通道的帧压到中性灰上再交给缩略图。
///
/// 透明 MOV（ProRes 4444 / QuickTime Animation）的缩略图如果留着 alpha，
/// 卡片底色会从透明区域「透」上来，看起来像画面缺了一块；查看器和悬停预览
/// 那边垫的是棋盘格，缩略图这层用它们底色里的灰（60~80）最接近。
/// 不透明的帧原样返回 —— 视频缩略图绝大多数走这条路。
fn composite_over_gray(image: DynamicImage) -> DynamicImage {
    let rgba = image.to_rgba8();
    if rgba.pixels().all(|pixel| pixel[3] == 255) {
        return image;
    }
    let mut out = rgba;
    for pixel in out.pixels_mut() {
        let alpha = pixel[3] as u32;
        if alpha == 255 {
            continue;
        }
        let blend = |channel: u8| -> u8 {
            ((channel as u32 * alpha + 70 * (255 - alpha)) / 255) as u8
        };
        *pixel = image::Rgba([blend(pixel[0]), blend(pixel[1]), blend(pixel[2]), 255]);
    }
    DynamicImage::ImageRgba8(out)
}

/// 先探测再决定抽帧时间点，然后抽帧。
///
/// 抽帧时间取 10% 处：片头常有黑场或转场，片尾常有演职员表，中间段信息量最高。
pub fn decode_poster(source: &Path) -> Result<(DynamicImage, MediaInfo), MediaError> {
    let info = probe::probe(source)?;
    if !info.has_video() {
        return Err(MediaError::Frame(format!(
            "该文件没有可解码的视频流（{}）",
            source.display()
        )));
    }
    let at = info.poster_timestamp_seconds();
    let image = decode_video_frame(source, at)?;
    Ok((image, info))
}

/// 供缩略图层查询「这个文件能不能出图」。
pub fn poster_timestamp_for(info: &MediaInfo) -> f64 {
    info.poster_timestamp_seconds()
}

/// 缩略图专用的 poster：一遍 ffprobe 定时间点，一次 ffmpeg 直接出小图。
///
/// 和 [`decode_poster`] 的区别只在「帧要不要按原尺寸拿回来」：缩略图最终也只显示
/// 320 px，先解全尺寸再缩纯属白烧 CPU。`MediaInfo` 一起带回来，源尺寸（卡片上
/// 那个 `1920×1080`）就不用再单独 probe 一次。
pub fn decode_poster_scaled(
    source: &Path,
    edge: u32,
) -> Result<(DynamicImage, MediaInfo), MediaError> {
    let info = probe::probe(source)?;
    if !info.has_video() {
        return Err(MediaError::Frame(format!(
            "该文件没有可解码的视频流（{}）",
            source.display()
        )));
    }
    let image = decode_video_frame_scaled(source, info.poster_timestamp_seconds(), edge)?;
    Ok((image, info))
}

/// 抽取多帧（供「视频帧序列」类需求复用）。任一幕失败即整体失败。
pub fn decode_frames(
    source: &Path,
    count: u32,
) -> Result<Vec<DynamicImage>, MediaError> {
    let info = probe::probe(source)?;
    let duration = info.duration_ms.unwrap_or(0) as f64 / 1000.0;
    if duration <= 0.0 {
        return Ok(vec![decode_video_frame(source, 0.0)?]);
    }
    let mut frames = Vec::with_capacity(count as usize);
    for index in 0..count {
        let ratio = (f64::from(index) + 0.5) / f64::from(count);
        let at = duration * ratio.clamp(0.0, 1.0);
        frames.push(decode_video_frame(source, at)?);
    }
    Ok(frames)
}

/// 把指定时间点的一帧**按原分辨率**直接写成图像文件（查看器「保存当前帧」用）。
///
/// 和 [`decode_video_frame`] 的区别：这里不把像素搬回进程，也不缩放 / 合成底色 ——
/// ffmpeg 把解码结果直接落盘（`out` 的扩展名决定格式，如 `.png`），保留源分辨率与
/// 透明通道；ffmpeg 默认按显示矩阵自动旋转，竖拍手机视频出来不会是横的。
///
/// `at_seconds` 取「正在显示的那一帧」的时间戳，暂停在帧中间时也不会差到下一帧。
pub fn save_video_frame(source: &Path, at_seconds: f64, out: &Path) -> Result<(), MediaError> {
    let ffmpeg = super::locate::ffmpeg()?;
    let timestamp = format!("{:.3}", at_seconds.max(0.0));
    let mut command = super::probe::command(&ffmpeg);
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-ss",
        &timestamp,
    ]);
    command
        .arg("-i")
        .arg(source)
        // 与播放器一致。旧水印文件有两条视频流，自动选流可能选中未合成的原片。
        .args(["-map", "0:v:0", "-frames:v", "1", "-an", "-sn", "-dn", "-f", "image2"])
        .arg(out)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let output = command
        .output()
        .map_err(|error| MediaError::Frame(format!("无法执行 ffmpeg：{error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = std::fs::remove_file(out);
        return Err(MediaError::Frame(format!(
            "ffmpeg 保存当前帧失败（退出码 {:?}）：{}",
            output.status.code(),
            stderr.trim()
        )));
    }
    // 时间点超出片长时 ffmpeg 可能「成功」退出却没写出文件。
    if !out.is_file() {
        return Err(MediaError::Frame(
            "没有取到这一帧（时间点可能超出了视频长度）".into(),
        ));
    }
    Ok(())
}

/// 把抽帧结果落到磁盘（供调试与测试直接查看）。
#[doc(hidden)]
pub fn debug_dump_frame(source: &Path, at_seconds: f64, out: &Path) -> Result<PathBuf, MediaError> {
    let image = decode_video_frame(source, at_seconds)?;
    image
        .save(out)
        .map_err(|error| MediaError::Frame(format!("保存调试帧失败：{error}")))?;
    Ok(out.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_frame_paths_are_unique() {
        let first = temp_frame_path("png");
        let second = temp_frame_path("png");
        assert_ne!(first, second);
        assert_eq!(first.extension().and_then(|value| value.to_str()), Some("png"));
    }

    #[test]
    fn missing_file_reports_clearly() {
        let error = decode_video_frame(Path::new("C:/definitely-not-here.mp4"), 0.0).unwrap_err();
        // 没有 ffmpeg 时报 ToolMissing，有 ffmpeg 时报 Frame —— 两者都不该 panic。
        assert!(!format!("{error}").is_empty());
    }

    #[test]
    fn saved_frame_keeps_source_resolution_and_color() {
        let Ok(ffmpeg) = crate::locate::ffmpeg() else { return };
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("片段 ; [1].mkv");
        let output = crate::probe::command(&ffmpeg)
            .args([
                "-nostdin", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "color=c=red:s=96x48:r=30:d=0.4",
                "-an", "-c:v", "ffv1",
            ])
            .arg(&source)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let out = dir.path().join("frame.png");
        save_video_frame(&source, 0.2, &out).unwrap();
        let image = image::open(&out).unwrap().to_rgba8();
        assert_eq!(image.dimensions(), (96, 48), "应保留源分辨率，不缩放");
        let pixel = image.get_pixel(0, 0).0;
        assert!(pixel[0] > 240 && pixel[1] < 10 && pixel[2] < 10 && pixel[3] == 255, "颜色不对：{pixel:?}");
        // 时间点超出片长：明确报错，不留下空文件。
        let late = dir.path().join("late.png");
        assert!(save_video_frame(&source, 9.0, &late).is_err());
        assert!(!late.exists());
    }
}
