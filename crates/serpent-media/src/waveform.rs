//! 音频波形缩略图。
//!
//! 做法：让 ffmpeg 把音频降混成 8 kHz 单声道 s16le 从管道吐出来，在内存里算每
//! 列峰值，再画成 PNG。整条链路不落临时文件，也不需要额外的波形库。
//!
//! 8 kHz 是刻意选的：人声与音乐的包络在 4 kHz 以下已经完全够用，而数据量只有
//! 44.1 kHz 的 1/5，一首 5 分钟的歌约 4.8 MB 内存，峰值信息一点没丢。

use std::io::Read;
use std::path::Path;
use std::process::Stdio;

use image::{DynamicImage, Rgba, RgbaImage};

use super::MediaError;

const SAMPLE_RATE: u32 = 8_000;

/// 背景与波形配色。
///
/// 波形画**接近纯白**、底色压深：卡片上还要按播放进度给它重新着色
/// （未播放乘灰、已播放乘蓝），乘法着色只有白底才能出准色。
const BACKGROUND: Rgba<u8> = Rgba([22, 24, 28, 255]);
const BAR: Rgba<u8> = Rgba([236, 239, 243, 255]);
const CENTER_LINE: Rgba<u8> = Rgba([44, 48, 56, 255]);

/// 解码出整条 PCM（单声道 s16，采样率 `rate`）。
///
/// 波形缩略图要的是「整条音频的包络」，可视化要的是「当前播放位置附近的一段
/// 样本」，两者共用这一份解码结果。
///
/// `limit_seconds` > 0 时只解前这么多秒（可视化用：超长音频没必要整条读进内存）。
pub fn pcm(source: &Path, rate: u32, limit_seconds: f64) -> Result<Vec<i16>, MediaError> {
    let rate = rate.max(1_000);
    let ffmpeg = super::locate::ffmpeg()?;
    let mut command = super::probe::command(&ffmpeg);
    command
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(source);
    if limit_seconds > 0.0 {
        command.args(["-t"]).arg(format!("{limit_seconds:.3}"));
    }
    let mut child = command
        .args(["-f", "s16le", "-ac", "1", "-ar"])
        .arg(rate.to_string())
        .arg("-")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| MediaError::Waveform(format!("无法执行 ffmpeg：{error}")))?;

    let mut raw = Vec::new();
    if let Some(stdout) = child.stdout.as_mut() {
        stdout
            .read_to_end(&mut raw)
            .map_err(|error| MediaError::Waveform(format!("读取音频流失败：{error}")))?;
    }
    let status = child
        .wait()
        .map_err(|error| MediaError::Waveform(format!("等待 ffmpeg 失败：{error}")))?;

    if !status.success() {
        let stderr = child
            .stderr
            .as_mut()
            .map(|pipe| {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
            .unwrap_or_default();
        return Err(MediaError::Waveform(format!(
            "ffmpeg 解码音频失败（退出码 {:?}）：{}",
            status.code(),
            stderr.trim()
        )));
    }

    let samples: Vec<i16> = raw
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    if samples.is_empty() {
        return Err(MediaError::Waveform("音频流为空".to_string()));
    }
    Ok(samples)
}

/// 把 PCM 按列聚合成归一化峰值（0.0 ~ 1.0）。
///
/// `columns` 为期望的列数；样本不足时按比例少给几列，由调用方决定是否补齐。
pub fn envelope(samples: &[i16], columns: usize) -> Vec<f32> {
    if columns == 0 {
        return Vec::new();
    }
    // 每列取该区间内的最大绝对值 —— 波形图要的是包络，不是平均（平均会把
    // 鼓点抹平成一条直线）。
    let per_column = (samples.len() / columns).max(1);
    let mut result = Vec::with_capacity(columns);
    for column in 0..columns {
        let start = column * per_column;
        let end = (start + per_column).min(samples.len());
        let peak = samples[start..end]
            .iter()
            .map(|sample| i32::from(*sample).unsigned_abs())
            .max()
            .unwrap_or(0);
        result.push(peak as f32 / f32::from(i16::MAX));
    }
    result
}

/// 解码并按列聚合（缩略图那条路的入口）。
pub fn peaks(source: &Path, columns: usize) -> Result<Vec<f32>, MediaError> {
    if columns == 0 {
        return Ok(Vec::new());
    }
    Ok(envelope(&pcm(source, SAMPLE_RATE, 0.0)?, columns))
}

/// 生成波形图。
///
/// `width`/`height` 为输出尺寸；高度过低（< 16）时波形会退化成实心块，直接拒绝。
///
/// **每一列都填实、不留缝**（2026-12-09 用户要的样子）：以前是「2px 实心 + 1px
/// 空隙」的竖条，缩到卡片上是一排梳齿；连续填充之后才是参考图里那种「一整块
/// 起伏的包络」，已播放 / 未播放按进度切开时也切得干净。
pub fn waveform_image(
    source: &Path,
    width: u32,
    height: u32,
) -> Result<DynamicImage, MediaError> {
    if height < 16 {
        return Err(MediaError::Waveform(
            "波形图高度至少 16 像素".to_string(),
        ));
    }
    let columns = width.max(1) as usize;
    let peaks = peaks(source, columns)?;
    // 先按整条的最大峰值归一化，再只压一点点动态：
    // 以前直接开方，安静的音乐也会被压成一整块实心（2026-12-09 用户要参考图那种起伏）。
    let loudest = peaks.iter().cloned().fold(0.0f32, f32::max).max(1e-4);

    let mut image = RgbaImage::from_pixel(width.max(1), height, BACKGROUND);
    let center = f64::from(height) / 2.0;
    let max_half = (f64::from(height) / 2.0) - 1.0;

    // 中线：没有它，静音段和极小信号看起来一模一样。
    let center_row = (center.floor()) as u32;
    for x in 0..image.width() {
        image.put_pixel(x, center_row, CENTER_LINE);
    }

    for (column, peak) in peaks.iter().enumerate() {
        if *peak <= 0.0 {
            continue;
        }
        let magnitude = (peak / loudest).clamp(0.0, 1.0).powf(0.6);
        let half = (magnitude as f64 * max_half).max(1.0);
        let top = (center - half).max(0.0) as u32;
        let bottom = (center + half).min(f64::from(height) - 1.0) as u32;
        let x = column as u32;
        if x >= image.width() {
            break;
        }
        for y in top..=bottom {
            image.put_pixel(x, y, BAR);
        }
    }

    Ok(DynamicImage::ImageRgba8(image))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_columns_is_not_an_error() {
        assert!(peaks(Path::new("nonexistent.wav"), 0).is_ok());
    }

    #[test]
    fn refuses_degenerate_height() {
        let error = waveform_image(Path::new("nonexistent.wav"), 200, 8).unwrap_err();
        assert!(format!("{error}").contains("16"));
    }

    /// 包络取的是每列的**峰值**而不是平均：平均会把鼓点抹平。
    #[test]
    fn envelope_takes_the_peak_of_each_column() {
        let samples: Vec<i16> = vec![0, 1000, -2000, 0, 500, 0, 0, 0];
        let columns = envelope(&samples, 4);
        assert_eq!(columns.len(), 4);
        // 第 0 列（样本 0,1）峰值 1000；第 1 列（样本 2,3）峰值 2000。
        assert!((columns[0] - 1000.0 / 32767.0).abs() < 1e-6);
        assert!((columns[1] - 2000.0 / 32767.0).abs() < 1e-6);
        assert!((columns[3] - 0.0).abs() < 1e-6);
    }

    #[test]
    fn zero_columns_gives_no_envelope() {
        assert!(envelope(&[1, 2, 3], 0).is_empty());
    }
}
