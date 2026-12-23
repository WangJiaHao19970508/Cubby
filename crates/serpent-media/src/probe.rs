//! 用 ffprobe 读媒体元数据；ffprobe 缺失时退化到解析 `ffmpeg -i` 的 stderr。
//!
//! 两条路径都做，是因为「只装了 ffmpeg 没装 ffprobe」很常见（比如某些精简发
//! 行包只带一个 exe），此时不该让整个视频导入失败。

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::locate::CREATE_NO_WINDOW;
use super::MediaError;

/// 探测到的媒体信息。所有字段都可缺 —— 容器没写 duration 是常态。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaInfo {
    /// 时长（毫秒）。音频/视频都有；直播流可能没有。
    pub duration_ms: Option<i64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    /// 容器格式名，如 `mov,mp4,m4a`。
    pub container: Option<String>,
    /// 视频流的像素格式，如 `yuv420p`、`yuva444p12le`、`argb`。
    ///
    /// 只有视频流有；带 `a` 的那些（`yuva*` / `rgba` / `argb` …）说明
    /// **画面带透明通道**，预览时要垫棋盘格，不然看不出透明区域。
    pub pix_fmt: Option<String>,
    /// 总码率（bit/s）。
    pub bit_rate: Option<u64>,
    /// 音频采样率（Hz）。
    pub sample_rate: Option<u32>,
    /// 视频流的帧率（帧/秒）。查看器的「帧显示模式」靠它把秒换算成帧号。
    /// VFR / 容器没写时可能是 `None`，调用方要自己兜底。
    pub frame_rate: Option<f64>,
    /// 显示矩阵的旋转角（度，0 / 90 / 180 / 270 这种量级）。
    ///
    /// 手机竖着拍的片子，编码尺寸往往还是「横的」（1920×1080），真正的方向挂在这条
    /// 元数据上。`width` / `height` 已经是换算好的**显示尺寸**，这个字段留给查看器
    /// 之类需要知道「到底转了没」的地方。
    pub rotation: Option<i32>,
    /// 像素宽高比（SAR）：1 是方像素；不等于 1 说明画面存的是变形像素，
    /// 显示时要按这个比例横向拉伸（DV / 老 MPEG 素材会出现）。
    pub sample_aspect: Option<f32>,
}

impl MediaInfo {
    /// 显示尺寸：编码尺寸按 SAR 横向拉伸，再按旋转角决定要不要对调宽高。
    ///
    /// 卡片比例、缩略图比例、查看器窗口都吃这两个数 —— 所以它们必须是「用户看到
    /// 的那个形状」。2026-12-12 用户：「手机拍摄的视频很多比例不对，导致都是压扁的」，
    /// 根因就是这里只报了编码尺寸 1920×1080，而实际画面是竖的 1080×1920。
    pub fn display_size(coded: (u32, u32), rotation: Option<i32>, sar: Option<f32>) -> (u32, u32) {
        let (mut width, mut height) = coded;
        if width == 0 || height == 0 {
            return coded;
        }
        if let Some(sar) = sar {
            // 只认「确实不是方像素」的值：ffprobe 偶尔给 0/0 或荒唐数。
            if sar.is_finite() && sar > 0.05 && (sar - 1.0).abs() > 0.01 {
                width = ((width as f64 * sar as f64).round() as u32).max(1);
            }
        }
        // 只有 ±90 / ±270 需要对调；180 只翻画面不改形状。
        if rotation.is_some_and(|angle| (angle.rem_euclid(180)) == 90) {
            std::mem::swap(&mut width, &mut height);
        }
        (width, height)
    }
}

impl MediaInfo {
    /// 是否有可供抽帧的视频流。
    pub fn has_video(&self) -> bool {
        self.video_codec.is_some() || (self.width.is_some() && self.height.is_some())
    }

    /// 是否有音频流。
    pub fn has_audio(&self) -> bool {
        self.audio_codec.is_some() || self.sample_rate.is_some()
    }

    /// 取抽帧时间点：默认取 10% 处，避开片头黑场；太短的文件退到 0。
    pub fn poster_timestamp_seconds(&self) -> f64 {
        match self.duration_ms {
            Some(ms) if ms > 200 => (ms as f64 / 1000.0) * 0.1,
            _ => 0.0,
        }
    }

    /// 视频流是否带透明通道（alpha）。
    ///
    /// 透明 MOV（ProRes 4444 / QuickTime Animation 存的 `tex_*.png` 序列）
    /// 就靠这个认出来：认出来了预览才会垫棋盘格，否则透明区域看起来是黑的。
    pub fn has_alpha(&self) -> bool {
        let Some(format) = self.pix_fmt.as_deref() else {
            return false;
        };
        let format = format.trim();
        // 平面格式：`yuva444p` / `yuva420p10le` 这类，以及 `ya8` / `ya16le`。
        // 打包格式：`rgba` / `argb` / `bgra` / `abgr` / `gbrap`。
        // 注意不能简单地「包含 a」：`gray`、`pal8`、`monow` 都带 a 却没有 alpha。
        format.starts_with("yuva")
            || format.starts_with("ya")
            || matches!(
                format,
                "rgba" | "argb" | "bgra" | "abgr" | "rgba64le" | "argb64le" | "bgra64le" | "abgr64le"
            )
            || format.starts_with("gbrap")
    }
}

// ---- ffprobe JSON ----

#[derive(Debug, Deserialize)]
struct ProbeOutput {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    format: Option<ProbeFormat>,
}

#[derive(Debug, Deserialize)]
struct ProbeStream {
    #[serde(default)]
    codec_type: Option<String>,
    #[serde(default)]
    codec_name: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    duration: Option<String>,
    #[serde(default)]
    sample_rate: Option<String>,
    #[serde(default)]
    bit_rate: Option<String>,
    #[serde(default)]
    pix_fmt: Option<String>,
    /// 形如 `"30000/1001"`、`"25/1"`，也可能是 `"0/0"`（无帧率信息）。
    #[serde(default)]
    avg_frame_rate: Option<String>,
    #[serde(default)]
    r_frame_rate: Option<String>,
    /// 形如 `"1:1"`、`"16:11"`。非方像素要横向拉伸才是真实形状。
    #[serde(default)]
    sample_aspect_ratio: Option<String>,
    /// 老容器把方向写在 tag 里：`"rotate": "90"`。
    #[serde(default)]
    tags: Option<HashMap<String, String>>,
    /// 新一点的封装把方向写在显示矩阵 side data 里（iPhone 竖拍就是这条）。
    #[serde(default)]
    side_data_list: Vec<ProbeSideData>,
}

#[derive(Debug, Deserialize)]
struct ProbeSideData {
    #[serde(default)]
    side_data_type: Option<String>,
    /// 度，可能是负数（方向约定不同）；我们只关心是不是 90 的倍数。
    #[serde(default)]
    rotation: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ProbeFormat {
    #[serde(default)]
    duration: Option<String>,
    #[serde(default)]
    format_name: Option<String>,
    #[serde(default)]
    bit_rate: Option<String>,
}

fn parse_number(value: Option<&String>) -> Option<f64> {
    value
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|number| number.is_finite() && *number >= 0.0)
}

fn to_millis(seconds: f64) -> i64 {
    (seconds * 1000.0).round() as i64
}

/// 解析 ffprobe 的帧率。它给的是分数字符串（`30000/1001`、`25/1`），
/// 也可能直接是小数（`29.97`）；`0/0`、空串、无穷值一律当「没有」。
fn parse_frame_rate(raw: Option<&String>) -> Option<f64> {
    let text = raw?.trim();
    let value = if let Some((num, den)) = text.split_once('/') {
        let num: f64 = num.trim().parse().ok()?;
        let den: f64 = den.trim().parse().ok()?;
        if den == 0.0 { return None; }
        num / den
    } else {
        text.parse().ok()?
    };
    // 逐帧步进要拿它当除数，荒唐的值（0.001 / 1e6）宁可不要。
    (value.is_finite() && (1.0..=240.0).contains(&value)).then_some(value)
}

/// 解析 `"16:11"` 这种像素宽高比；`"0:1"` / `"N/A"` / 缺省一律当方像素。
fn parse_sample_aspect(raw: Option<&String>) -> Option<f32> {
    let text = raw?.trim();
    let (num, den) = text.split_once(':')?;
    let num: f32 = num.trim().parse().ok()?;
    let den: f32 = den.trim().parse().ok()?;
    if !(num.is_finite() && den.is_finite()) || num <= 0.0 || den <= 0.0 {
        return None;
    }
    let sar = num / den;
    (sar.is_finite() && (0.05..=20.0).contains(&sar) && (sar - 1.0).abs() > 0.01).then_some(sar)
}

/// 从视频流里找出「显示方向」：优先显示矩阵 side data，其次 `rotate` tag，
/// 最后才是 ffmpeg stderr 里那句 `rotation of -90.00 degrees`。
fn parse_rotation(stream: &ProbeStream, stderr: Option<&str>) -> Option<i32> {
    if let Some(angle) = stream
        .side_data_list
        .iter()
        .filter(|side| side.side_data_type.as_deref().is_some_and(|kind| kind.contains("Display Matrix")))
        .find_map(|side| side.rotation)
    {
        return Some(angle.round() as i32);
    }
    if let Some(text) = stream.tags.as_ref().and_then(|tags| tags.get("rotate")) {
        if let Ok(angle) = text.trim().parse::<f64>() {
            return Some(angle.round() as i32);
        }
    }
    stderr.and_then(parse_rotation_from_line)
}

/// `Side data:` 行里的 `rotation of -90.00 degrees`。
fn parse_rotation_from_line(line: &str) -> Option<i32> {
    let index = line.find("rotation of ")?;
    let rest = &line[index + "rotation of ".len()..];
    let number: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-' || *c == '+' || *c == '.')
        .collect();
    number.parse::<f64>().ok().map(|angle| angle.round() as i32)
}

fn probe_via_json(source: &Path) -> Result<MediaInfo, MediaError> {
    let ffprobe = super::locate::ffprobe()?;
    let output = command(&ffprobe)
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(source)
        .output()
        .map_err(|error| MediaError::Probe(format!("无法执行 ffprobe：{error}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(MediaError::Probe(format!(
            "ffprobe 退出码 {:?}：{}",
            output.status.code(),
            stderr.trim()
        )));
    }

    let parsed: ProbeOutput = serde_json::from_slice(&output.stdout)
        .map_err(|error| MediaError::Probe(format!("ffprobe 输出不是合法 JSON：{error}")))?;

    let mut info = MediaInfo::default();
    for stream in &parsed.streams {
        match stream.codec_type.as_deref() {
            Some("video") if info.video_codec.is_none() => {
                info.video_codec = stream.codec_name.clone();
                // 存进去的是**显示尺寸**，不是编码尺寸：手机竖拍 1920×1080 + 旋转 90°
                // 的真实形状是 1080×1920，卡片/缩略图/查看器都按这个走。
                info.rotation = parse_rotation(stream, None);
                info.sample_aspect = parse_sample_aspect(stream.sample_aspect_ratio.as_ref());
                if let (Some(width), Some(height)) = (stream.width, stream.height) {
                    let (width, height) =
                        MediaInfo::display_size((width, height), info.rotation, info.sample_aspect);
                    info.width = Some(width);
                    info.height = Some(height);
                }
                info.pix_fmt = stream.pix_fmt.clone();
                info.frame_rate = parse_frame_rate(stream.avg_frame_rate.as_ref())
                    .or_else(|| parse_frame_rate(stream.r_frame_rate.as_ref()));
                if info.duration_ms.is_none() {
                    info.duration_ms =
                        parse_number(stream.duration.as_ref()).map(to_millis);
                }
                if info.bit_rate.is_none() {
                    info.bit_rate = parse_number(stream.bit_rate.as_ref()).map(|value| value as u64);
                }
            }
            Some("audio") if info.audio_codec.is_none() => {
                info.audio_codec = stream.codec_name.clone();
                info.sample_rate = parse_number(stream.sample_rate.as_ref()).map(|value| value as u32);
                if info.duration_ms.is_none() {
                    info.duration_ms =
                        parse_number(stream.duration.as_ref()).map(to_millis);
                }
                if info.bit_rate.is_none() {
                    info.bit_rate = parse_number(stream.bit_rate.as_ref()).map(|value| value as u64);
                }
            }
            _ => {}
        }
    }
    if let Some(format) = parsed.format {
        if info.duration_ms.is_none() {
            info.duration_ms = parse_number(format.duration.as_ref()).map(to_millis);
        }
        info.container = format.format_name;
        if info.bit_rate.is_none() {
            info.bit_rate = parse_number(format.bit_rate.as_ref()).map(|value| value as u64);
        }
    }
    Ok(info)
}

// ---- ffmpeg -i stderr 兜底 ----

/// 解析 `Duration: 00:00:10.03`。
fn parse_duration_line(line: &str) -> Option<i64> {
    let index = line.find("Duration:")?;
    let rest = &line[index + "Duration:".len()..];
    let timestamp = rest.trim().split(',').next()?.trim();
    let mut parts = timestamp.split(':');
    let hours: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    Some(to_millis(hours * 3600.0 + minutes * 60.0 + seconds))
}

/// 解析 `Video: h264 (High) (avc1 / 0x31637661), yuv420p, 1920x1080 [SAR 1:1 DAR 16:9]`。
///
/// 一并返回像素格式（第二个字段）：透明 MOV（`yuva444p12le` / `argb`）靠它认出来。
fn parse_video_line(line: &str) -> (Option<String>, Option<u32>, Option<u32>, Option<String>) {
    let after = line.splitn(2, "Video:").nth(1).unwrap_or("");
    let fields: Vec<&str> = after.split(',').map(str::trim).collect();
    let codec = fields.first().map(|value| {
        // 取第一个词：`h264 (High)` → `h264`
        value
            .split_whitespace()
            .next()
            .unwrap_or(value)
            .to_string()
    });
    // 像素格式紧跟编码名之后，可能挂着 `(tv, progressive)` 这类参数。
    let pix_fmt = fields.get(1).and_then(|value| {
        let token = value.split('(').next().unwrap_or(value).trim();
        // 像素格式是一整个词；尺寸字段（`1920x1080 [SAR 1:1]`）带空格，排掉。
        (!token.is_empty() && !token.contains(char::is_whitespace)).then(|| token.to_string())
    });
    let mut dimensions = None;
    for field in &fields {
        if let Some((width, rest)) = field.split_once('x') {
            // 宽度必须整体是数字，否则会误命中 `avc1 / 0x31637661` 这类字段。
            let width_text = width.trim();
            if width_text.is_empty() || !width_text.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            // 高度只取开头的数字：`1920x1080 [SAR 1:1 DAR 16:9]` 里高度后面还挂着
            // 一堆方括号参数，直接 parse 整个剩余部分必然失败。
            let height_text: String = rest
                .trim()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let (Ok(width), Ok(height)) = (
                width_text.parse::<u32>(),
                height_text.parse::<u32>(),
            ) {
                if width > 0 && height > 0 {
                    dimensions = Some((width, height));
                    break;
                }
            }
        }
    }
    let (width, height) = dimensions.unwrap_or((0, 0));
    (
        codec,
        (width > 0).then_some(width),
        (height > 0).then_some(height),
        pix_fmt,
    )
}

/// ffmpeg `-i` 的 stderr 兜底：视频行里形如 `30 fps, 30 tbr` 的那一段。
/// 帧率缺失时还有 `tbr`（容器标称帧率）可用，两个都认。
fn parse_video_fps(line: &str) -> Option<f64> {
    let words: Vec<&str> = line
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .collect();
    for pair in words.windows(2) {
        if matches!(pair[1], "fps" | "tbr") {
            if let Ok(value) = pair[0].parse::<f64>() {
                if value.is_finite() && (1.0..=240.0).contains(&value) {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn parse_audio_line(line: &str) -> Option<(String, Option<u32>)> {
    let after = line.splitn(2, "Audio:").nth(1)?;
    let fields: Vec<&str> = after.split(',').map(str::trim).collect();
    let codec = fields
        .first()
        .map(|value| {
            value
                .split_whitespace()
                .next()
                .unwrap_or(value)
                .to_string()
        })
        .unwrap_or_default();
    let sample_rate = fields.iter().find_map(|field| {
        let value = field.trim_end_matches(" Hz");
        value.parse::<u32>().ok()
    });
    Some((codec, sample_rate))
}

/// `[SAR 16:11 DAR 16:9]` 里的 SAR 段。
fn parse_sample_aspect_from_line(line: &str) -> Option<f32> {
    // 注意写法是 `[SAR 16:11 ...]`：SAR 前面紧贴方括号，不要按「 SAR 」找。
    let index = line.find("SAR ")?;
    let rest = &line[index + "SAR ".len()..];
    let token = rest.split_whitespace().next()?;
    parse_sample_aspect(Some(&token.to_string()))
}

fn probe_via_stderr(source: &Path) -> Result<MediaInfo, MediaError> {
    let ffmpeg = super::locate::ffmpeg()?;
    let output = command(&ffmpeg)
        .args(["-hide_banner", "-i"])
        .arg(source)
        .args(["-f", "null", "-"])
        .output()
        .map_err(|error| MediaError::Probe(format!("无法执行 ffmpeg：{error}")))?;

    // ffmpeg 对 `-f null -` 几乎总是以非 0 退出（没有输出目标），所以只看 stderr。
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.contains("Stream #") {
        return Err(MediaError::Probe(format!(
            "ffmpeg 无法读取该文件：{}",
            stderr.lines().last().unwrap_or("未知错误").trim()
        )));
    }

    let mut info = MediaInfo::default();
    let mut coded: Option<(u32, u32)> = None;
    for line in stderr.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("Duration:") && info.duration_ms.is_none() {
            info.duration_ms = parse_duration_line(trimmed);
        } else if trimmed.contains("Video:") && info.video_codec.is_none() {
            let (codec, width, height, pix_fmt) = parse_video_line(trimmed);
            info.video_codec = codec;
            coded = width.zip(height);
            info.sample_aspect = parse_sample_aspect_from_line(trimmed);
            info.pix_fmt = pix_fmt;
            info.frame_rate = parse_video_fps(trimmed);
        } else if trimmed.contains("Audio:") && info.audio_codec.is_none() {
            if let Some((codec, sample_rate)) = parse_audio_line(trimmed) {
                info.audio_codec = Some(codec);
                info.sample_rate = sample_rate;
            }
        } else if trimmed.contains("rotation of ") && info.rotation.is_none() {
            info.rotation = parse_rotation_from_line(trimmed);
        }
    }
    // 方向和像素比都拿齐了再换算显示尺寸（stderr 里那条 `Side data` 在视频行后面）。
    if let Some((width, height)) = coded {
        let (width, height) = MediaInfo::display_size((width, height), info.rotation, info.sample_aspect);
        info.width = Some(width);
        info.height = Some(height);
    }
    Ok(info)
}

/// 探测媒体信息。优先 ffprobe，缺失时退化到 ffmpeg。
pub fn probe(source: &Path) -> Result<MediaInfo, MediaError> {
    if !source.is_file() {
        return Err(MediaError::Probe(format!(
            "文件不存在：{}",
            source.display()
        )));
    }
    // 同一个文件在一次缩略图任务里会被问两三遍（定抽帧时间点、要源尺寸、查看器
    // 读帧率），每次都起一个 ffprobe 就是白扔 40 ms × 3。按「路径 + 大小 + 修改
    // 时间」记一份，文件一改键就变了，不会给出过期元数据。
    let key = probe_key(source);
    if let Some(key) = &key {
        if let Some(cached) = memo().lock().ok().and_then(|cache| cache.get(key).cloned()) {
            return Ok(cached);
        }
    }
    let mut info = match probe_via_json(source) {
        Ok(info) => info,
        Err(error) if matches!(error, MediaError::ToolMissing(_, _)) => probe_via_stderr(source)?,
        Err(error) => return Err(error),
    };
    if info.duration_ms.filter(|ms| *ms > 0).is_none() && is_av_container(&info) {
        if let Some(ms) = probe_duration_from_packets(source) {
            info.duration_ms = Some(ms);
        }
    }
    if let Some(key) = key {
        if let Ok(mut cache) = memo().lock() {
            // 只是省重复探测，不需要多大；满了整批丢掉，比 LRU 简单也够用。
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(key, info.clone());
        }
    }
    Ok(info)
}

/// 是否值得为缺时长的文件做扫包回退：必须是真音视频容器，排除静态图片流（`image2` 等），
/// 免得把单张图片算成几十毫秒的「视频」。
fn is_av_container(info: &MediaInfo) -> bool {
    if !info.has_video() && !info.has_audio() {
        return false;
    }
    let format = info.container.as_deref().unwrap_or("");
    format.split(',').any(|name| {
        matches!(
            name.trim(),
            "matroska" | "webm" | "mov" | "mp4" | "m4a" | "mpegts" | "mpeg" | "ogg" | "flv" | "avi" | "asf" | "rm" | "3gp" | "3g2"
        )
    })
}

/// 容器没写 `Duration`（流式 WebM / 录制 MKV 常见：浏览器 MediaRecorder、OBS、
/// `ffmpeg ... -live 1 -f webm pipe:1`）时，`format.duration` 与 `stream.duration` 都是空，
/// 播放器会把时长当 0，时间显示「未知时长」且整条进度条不画。
///
/// 只解封装不解码地扫一遍包的 `pts_time + duration_time`，取最大结束时间当真实时长。
/// 逐行读 stdout（内存 O(1)），stderr 丢弃避免管道缓冲写满导致死锁。
fn probe_duration_from_packets(source: &Path) -> Option<i64> {
    let ffprobe = super::locate::ffprobe().ok()?;
    // 超大文件全量扫包会拖慢探测（卡片悬停在 UI 线程也会调 probe），超过 4 GiB 放弃回退。
    if std::fs::metadata(source).ok().is_some_and(|m| m.len() > 4 * 1024 * 1024 * 1024) {
        return None;
    }
    let mut child = command(&ffprobe)
        .args(["-v", "error", "-show_entries", "packet=pts_time,duration_time", "-of", "csv=p=0"])
        .arg(source)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let start = Instant::now();
    let mut max_end = 0.0f64;
    if let Some(stdout) = child.stdout.take() {
        for (index, line) in BufReader::new(stdout).lines().enumerate() {
            // 每 2048 行检查一次耗时，最多扫 8 秒止损；超时直接放弃，不返回半截的错误时长。
            if index % 2048 == 0 && start.elapsed() > Duration::from_secs(8) {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            let Ok(line) = line else { break };
            if let Some(end) = packet_end_seconds(&line).filter(|end| end.is_finite()) {
                if end > max_end {
                    max_end = end;
                }
            }
        }
    }
    let status = child.wait().ok()?;
    (status.success() && max_end > 0.05).then(|| to_millis(max_end))
}

/// 一行 `pts_time,duration_time`（如 `"4.967000,0.033000"`）对应的包结束秒数。
/// `pts` 缺失 / `N/A` 跳过该行；`duration_time` 缺失或为 `N/A` 时按 0 算。
fn packet_end_seconds(line: &str) -> Option<f64> {
    let mut fields = line.trim().split(',');
    let pts: f64 = fields.next()?.trim().parse().ok()?;
    if !pts.is_finite() {
        return None;
    }
    let duration = fields
        .next()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(0.0);
    Some(pts + duration)
}

/// 探测结果的记忆表。容量很小，够了：同一屏几十个文件在第一次打开时就填满了。
fn memo() -> &'static Mutex<HashMap<(PathBuf, u64, u64), MediaInfo>> {
    static MEMO: OnceLock<Mutex<HashMap<(PathBuf, u64, u64), MediaInfo>>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(HashMap::new()))
}

fn probe_key(source: &Path) -> Option<(PathBuf, u64, u64)> {
    let metadata = std::fs::metadata(source).ok()?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_nanos() as u64)
        .unwrap_or(0);
    Some((source.to_path_buf(), metadata.len(), modified))
}

/// 统一的子进程构造：Windows 下不弹控制台窗口。
pub(crate) fn command(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_duration_timestamp() {
        assert_eq!(parse_duration_line("  Duration: 00:00:10.03, start: 0.0"), Some(10030));
        assert_eq!(parse_duration_line("  Duration: 01:02:03.50, bitrate: 500 kb/s"), Some(3723500));
        assert_eq!(parse_duration_line("  Duration: N/A"), None);
    }

    #[test]
    fn parses_video_line() {
        let line = "    Stream #0:0(und): Video: h264 (High) (avc1 / 0x31637661), yuv420p, 1920x1080 [SAR 1:1 DAR 16:9], 500 kb/s";
        let (codec, width, height, pix_fmt) = parse_video_line(line);
        assert_eq!(codec.as_deref(), Some("h264"));
        assert_eq!(width, Some(1920));
        assert_eq!(height, Some(1080));
        assert_eq!(pix_fmt.as_deref(), Some("yuv420p"));
    }

    /// 透明 MOV：ProRes 4444 存的是 12 位带 alpha 的平面格式。
    #[test]
    fn parses_alpha_pixel_format() {
        let line = "  Stream #0:0[0x1]: Video: prores (4444) (ap4h / 0x68347061), yuva444p12le(tv, progressive), 320x180, 3950 kb/s";
        let (codec, _, _, pix_fmt) = parse_video_line(line);
        assert_eq!(codec.as_deref(), Some("prores"));
        assert_eq!(pix_fmt.as_deref(), Some("yuva444p12le"));
    }

    #[test]
    fn knows_which_pixel_formats_carry_alpha() {
        let alpha = |format: &str| MediaInfo {
            pix_fmt: Some(format.to_string()),
            ..MediaInfo::default()
        }
        .has_alpha();
        assert!(alpha("yuva444p10le"));
        assert!(alpha("yuva420p"));
        assert!(alpha("rgba"));
        assert!(alpha("argb"));
        assert!(alpha("bgra"));
        assert!(alpha("gbrap"));
        // 这些带 a 却没有透明通道 —— 误判会让每个视频都去画棋盘格。
        assert!(!alpha("yuv420p"));
        assert!(!alpha("yuvj420p"));
        assert!(!alpha("gray"));
        assert!(!alpha("pal8"));
        assert!(!alpha("monow"));
        assert!(!alpha("rgb24"));
        assert!(!MediaInfo::default().has_alpha());
    }

    #[test]
    fn parses_audio_line() {
        let line = "    Stream #0:1(und): Audio: aac (LC) (mp4a / 0x6134706D), 44100 Hz, stereo, fltp, 128 kb/s";
        let (codec, sample_rate) = parse_audio_line(line).unwrap();
        assert_eq!(codec, "aac");
        assert_eq!(sample_rate, Some(44100));
    }

    #[test]
    fn parses_frame_rate_from_ffprobe_fractions() {
        let rate = |text: &str| parse_frame_rate(Some(&text.to_string()));
        assert!((rate("30000/1001").unwrap() - 29.97).abs() < 0.01);
        assert_eq!(rate("25/1"), Some(25.0));
        assert_eq!(rate("24"), Some(24.0));
        // 0/0 是 ffprobe 的「无帧率」，除数为 0 不能变成 inf。
        assert_eq!(rate("0/0"), None);
        assert_eq!(rate(""), None);
        assert_eq!(rate("0.5"), None);
    }

    #[test]
    fn parses_frame_rate_from_ffmpeg_stderr() {
        let line = "  Stream #0:0: Video: h264, yuv420p, 1920x1080, 29.97 fps, 29.97 tbr, 1k tbn";
        assert!((parse_video_fps(line).unwrap() - 29.97).abs() < 0.001);
        let no_fps = "  Stream #0:0: Video: h264, yuv420p, 1920x1080, 500 kb/s";
        assert_eq!(parse_video_fps(no_fps), None);
    }

    /// 手机竖拍：编码尺寸是横的，显示矩阵才是真实方向。
    #[test]
    fn rotation_and_sar_turn_coded_size_into_display_size() {
        assert_eq!(MediaInfo::display_size((1920, 1080), Some(-90), None), (1080, 1920));
        assert_eq!(MediaInfo::display_size((1920, 1080), Some(90), None), (1080, 1920));
        assert_eq!(MediaInfo::display_size((1920, 1080), Some(270), None), (1080, 1920));
        // 180° 只翻画面，不改形状。
        assert_eq!(MediaInfo::display_size((1920, 1080), Some(180), None), (1920, 1080));
        assert_eq!(MediaInfo::display_size((1920, 1080), None, None), (1920, 1080));
        // 变形像素：720×576 + SAR 16:11 → 1047×576。
        assert_eq!(MediaInfo::display_size((720, 576), None, Some(16.0 / 11.0)), (1047, 576));
        // 两件事同时发生：先横向拉，再对调。
        assert_eq!(MediaInfo::display_size((720, 576), Some(-90), Some(16.0 / 11.0)), (576, 1047));
        // 垃圾输入不能算出 0 或负数。
        assert_eq!(MediaInfo::display_size((0, 0), Some(90), None), (0, 0));
        assert_eq!(MediaInfo::display_size((100, 50), Some(90), Some(f32::NAN)), (50, 100));
    }

    /// 方向信息有三个来源：显示矩阵 side data、`rotate` tag、ffmpeg stderr 的一行。
    #[test]
    fn parses_rotation_from_every_source() {
        let matrix = r#"{"codec_type":"video","codec_name":"h264","width":1920,"height":1080,
            "sample_aspect_ratio":"1:1",
            "side_data_list":[{"side_data_type":"Display Matrix","rotation":-90.0}]}"#;
        let stream: ProbeStream = serde_json::from_str(matrix).unwrap();
        assert_eq!(parse_rotation(&stream, None), Some(-90));
        // 1:1 是方像素，不该被当成变形像素去拉伸。
        assert_eq!(parse_sample_aspect(stream.sample_aspect_ratio.as_ref()), None);

        let tagged = r#"{"codec_type":"video","width":1080,"height":1920,"tags":{"rotate":"90"}}"#;
        let stream: ProbeStream = serde_json::from_str(tagged).unwrap();
        assert_eq!(parse_rotation(&stream, None), Some(90));

        let line = "    displaymatrix: rotation of -90.00 degrees";
        assert_eq!(parse_rotation_from_line(line), Some(-90));
        assert_eq!(parse_rotation_from_line("  Duration: 00:00:10.03"), None);

        let anamorphic = "  Stream #0:0: Video: mpeg2video, yuv420p, 720x576 [SAR 16:11 DAR 16:9], 8000 kb/s";
        let sar = parse_sample_aspect_from_line(anamorphic).unwrap();
        assert!((sar - 16.0 / 11.0).abs() < 0.001);
        assert_eq!(parse_sample_aspect_from_line("720x576 [SAR 1:1 DAR 5:4]"), None);
    }

    #[test]
    fn packet_end_seconds_parses_pts_and_duration_safely() {
        let near = |got: Option<f64>, want: f64| (got.unwrap() - want).abs() < 1e-6;
        assert!(near(packet_end_seconds("4.967000,0.033000"), 5.0));
        // 音频首包常有轻微负 pts，不能因此把时长算负。
        assert!(near(packet_end_seconds("-0.007000,0.020000"), 0.013));
        assert_eq!(packet_end_seconds("1.500000,N/A"), Some(1.5));
        assert_eq!(packet_end_seconds("1.500000"), Some(1.5));
        assert_eq!(packet_end_seconds("N/A,0.033000"), None);
        assert_eq!(packet_end_seconds("nan,0.033000"), None);
        assert_eq!(packet_end_seconds("inf,0.033000"), None);
        assert_eq!(packet_end_seconds(""), None);
    }

    #[test]
    fn packet_duration_fallback_only_for_av_containers() {
        let webm = MediaInfo { container: Some("matroska,webm".into()), video_codec: Some("vp9".into()), ..MediaInfo::default() };
        assert!(is_av_container(&webm));
        let mp4 = MediaInfo { container: Some("mov,mp4,m4a,3gp,3g2,mj2".into()), audio_codec: Some("aac".into()), ..MediaInfo::default() };
        assert!(is_av_container(&mp4));
        // PNG/JPEG 在 ffprobe 里也是一条 codec_type=video 的流，但没有时长是正常且应该的。
        let png = MediaInfo { container: Some("png_pipe".into()), video_codec: Some("png".into()), width: Some(64), height: Some(64), ..MediaInfo::default() };
        assert!(!is_av_container(&png));
        let image2 = MediaInfo { container: Some("image2".into()), video_codec: Some("mjpeg".into()), ..MediaInfo::default() };
        assert!(!is_av_container(&image2));
        assert!(!is_av_container(&MediaInfo::default()));
    }

    /// 流式 WebM（`-live 1` 写出、容器无 Duration / Cues）在 `probe()` 后必须拿到真实时长，
    /// 而原本就写了 Duration 的普通 WebM 不能被回退改动。
    #[test]
    fn streaming_webm_without_container_duration_recovers_duration() {
        let (Ok(ffmpeg), Ok(ffprobe)) = (crate::locate::ffmpeg(), crate::locate::ffprobe()) else {
            eprintln!("跳过流式 WebM 集成测试（未安装 ffmpeg/ffprobe）");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, live: bool| {
            let path = dir.path().join(name);
            let file = std::fs::File::create(&path).unwrap();
            let mut cmd = command(&ffmpeg);
            cmd.args([
                "-nostdin", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc2=size=160x120:rate=30:duration=4",
                "-an", "-c:v", "libvpx-vp9", "-deadline", "realtime", "-cpu-used", "8", "-b:v", "300k", "-y",
            ]);
            if live {
                cmd.args(["-live", "1"]);
            }
            cmd.args(["-f", "webm"]).arg(&path).stdout(Stdio::from(file));
            let output = cmd.output().unwrap();
            assert!(output.status.success(), "ffmpeg 生成失败：{}", String::from_utf8_lossy(&output.stderr));
            path
        };

        let stream_path = make("stream_no_duration.webm", true);
        // 先确认夹具本身确实复现了「容器不带 Duration」的前提（直连 JSON 探测不过回退）。
        let raw_json = probe_via_json(&stream_path).unwrap();
        assert_eq!(raw_json.duration_ms, None, "测试前提失效：-live 1 生成的 webm 居然自带了 duration");

        // ffprobe 直接读包末尾也应接近 4 秒。
        let packets = command(&ffprobe)
            .args(["-v", "error", "-show_entries", "packet=pts_time,duration_time", "-of", "csv=p=0"])
            .arg(&stream_path)
            .output()
            .unwrap();
        let csv = String::from_utf8_lossy(&packets.stdout);
        let max_end = csv.lines().filter_map(packet_end_seconds).fold(0.0f64, f64::max);
        assert!((max_end - 4.0).abs() < 0.15, "包末尾时间 {max_end} 应接近 4s");

        let info = probe(&stream_path).unwrap();
        let ms = info.duration_ms.expect("流式 WebM 回退后应有 duration_ms");
        assert!((3800..=4300).contains(&ms), "回退时长 {ms}ms 应接近 4000ms");
        assert!(info.has_video());

        let normal_path = make("normal_duration.webm", false);
        let normal_info = probe(&normal_path).unwrap();
        let normal_ms = normal_info.duration_ms.expect("普通 WebM 本来就有 duration_ms");
        assert!((3800..=4300).contains(&normal_ms), "普通 WebM 时长 {normal_ms}ms 不应偏离 4000ms");
    }

    #[test]
    fn poster_timestamp_avoids_head_of_file() {
        let info = MediaInfo {
            duration_ms: Some(10_000),
            ..MediaInfo::default()
        };
        assert!((info.poster_timestamp_seconds() - 1.0).abs() < f64::EPSILON);

        let short = MediaInfo {
            duration_ms: Some(100),
            ..MediaInfo::default()
        };
        assert_eq!(short.poster_timestamp_seconds(), 0.0);
    }
}
