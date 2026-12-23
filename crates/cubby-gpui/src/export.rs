//! 序列 / 视频 → 视频：右键「导出视频…」的选项与后台转码。
//!
//! egui 版在 `encode.rs`，那一份和 egui 的窗口、状态绑得太死，没法直接 `#[path]`
//! 共享；这里按 GPUI 的任务体系重写：**ffmpeg 的调用约定照抄 egui 版**
//! （输入端 `-r` 定帧率、concat 清单不写 `duration`、先写 `.cubby-encode-` 临时文件
//! 再改名、带 alpha 的帧走 H.264/H.265 时先合成到背景色），所以导出来的东西一致。
//!
//! 与 egui 版的差别只有交互：输出路径自动取「源文件旁边、重名加序号」，
//! 背景色固定黑色，不再让用户逐项规定 —— 要的选项（容器 / 编码 / 分辨率 / 帧率）都在。

use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        mpsc::{channel, Receiver},
        Arc,
    },
};

/// 输出容器。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    Mp4,
    Mov,
}
impl Container {
    pub fn label(self) -> &'static str {
        match self {
            Self::Mp4 => "MP4",
            Self::Mov => "MOV",
        }
    }
    pub fn ext(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
        }
    }
    /// 只有 MOV 装得下带透明通道的编码。
    pub fn supports_alpha(self) -> bool {
        matches!(self, Self::Mov)
    }
}

/// 编码。前两档不带透明通道，后两档只在 MOV 下可选。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
    ProRes4444,
    Qtrle,
}
impl Codec {
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::H265 => "H.265",
            Self::ProRes4444 => "ProRes 4444",
            Self::Qtrle => "QuickTime Animation",
        }
    }
    pub fn alpha(self) -> bool {
        matches!(self, Self::ProRes4444 | Self::Qtrle)
    }
    /// 这个容器下能选的编码。切回 MP4 时，透明那两档要跟着收起来。
    pub fn choices(container: Container) -> Vec<Codec> {
        let mut list = vec![Codec::H264, Codec::H265];
        if container.supports_alpha() {
            list.extend([Codec::ProRes4444, Codec::Qtrle]);
        }
        list
    }
    fn encoder(self) -> &'static str {
        match self {
            Self::H264 => "libx264",
            Self::H265 => "libx265",
            Self::ProRes4444 => "prores_ks",
            Self::Qtrle => "qtrle",
        }
    }
    fn pix_fmt(self) -> &'static str {
        match self {
            Self::H264 | Self::H265 => "yuv420p",
            Self::ProRes4444 => "yuva444p10le",
            Self::Qtrle => "argb",
        }
    }
    /// 默认质量：同画质下 H.265 比 H.264 少 4~6 个点位（egui 版同款默认值）。
    fn crf(self) -> u32 {
        match self {
            Self::H264 => 20,
            Self::H265 => 28,
            _ => 0,
        }
    }
    fn tag(self) -> &'static str {
        match self {
            Self::H264 => "avc1",
            // HEVC 必须是 hvc1，否则 QuickTime / iOS 认不出来。
            _ => "hvc1",
        }
    }
}

/// 分辨率：原始，或者最长边压到 1080p / 720p 那一档（只缩不放）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scale {
    Source,
    Uhd4K,
    Qhd2K,
    P1080,
    P720,
}
impl Scale {
    pub fn label(self) -> &'static str {
        match self {
            Self::Source => "原始",
            Self::Uhd4K => "4K",
            Self::Qhd2K => "2K",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
        }
    }
    fn edge(self) -> Option<u32> {
        match self {
            Self::Source => None,
            // 4K/2K 按「长边」算：3840 / 2560。不是 16:9 的素材也能直接用，
            // 因为下面算的是等比缩放、只缩不放。
            Self::Uhd4K => Some(3840),
            Self::Qhd2K => Some(2560),
            Self::P1080 => Some(1920),
            Self::P720 => Some(1280),
        }
    }
}

/// 再乘一档比例。有些素材不是 16:9，硬套 1080p/720p 会既裁又变形；
/// 直接按源尺寸乘比例（100/75/50/25%）最省事。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Ratio {
    Full,
    P75,
    P50,
    P25,
}
impl Ratio {
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "100%",
            Self::P75 => "75%",
            Self::P50 => "50%",
            Self::P25 => "25%",
        }
    }
    pub fn factor(self) -> f32 {
        match self {
            Self::Full => 1.0,
            Self::P75 => 0.75,
            Self::P50 => 0.5,
            Self::P25 => 0.25,
        }
    }
}

/// 可选帧率（只对序列有意义；视频沿用源帧率）。
pub const FPS_CHOICES: [u32; 11] = [1, 2, 4, 6, 8, 12, 15, 24, 25, 30, 60];

#[derive(Clone)]
pub struct Draft {
    /// 序列的全部帧；视频导出时就是 `vec![源文件]`。
    pub frames: Vec<PathBuf>,
    pub is_sequence: bool,
    /// 默认输出名取自它（序列首帧 / 视频本身）。
    pub source: PathBuf,
    pub container: Container,
    pub codec: Codec,
    pub scale: Scale,
    /// 在分辨率档之上再乘的缩放比例（非 16:9 素材用得上）。
    pub ratio: Ratio,
    pub fps: u32,
}

impl Draft {
    pub fn sequence(frames: Vec<PathBuf>, source: PathBuf) -> Self {
        Self {
            frames,
            is_sequence: true,
            source,
            container: Container::Mp4,
            codec: Codec::H264,
            scale: Scale::Source,
            ratio: Ratio::Full,
            fps: 24,
        }
    }
    pub fn video(source: PathBuf) -> Self {
        Self {
            frames: vec![source.clone()],
            is_sequence: false,
            source,
            container: Container::Mp4,
            codec: Codec::H264,
            scale: Scale::Source,
            ratio: Ratio::Full,
            fps: 24,
        }
    }
    /// 换容器后编码可能不再合法（MP4 没有透明那两档），拨回 H.264。
    pub fn set_container(&mut self, container: Container) {
        self.container = container;
        if self.codec.alpha() && !container.supports_alpha() {
            self.codec = Codec::H264;
        }
    }
    /// 输出路径：源文件旁边，重名加序号，绝不覆盖已有文件。
    pub fn output(&self) -> PathBuf {
        let dir = self.source.parent().unwrap_or_else(|| Path::new("."));
        let stem = self
            .source
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "cubby-export".to_string());
        let ext = self.container.ext();
        let mut candidate = dir.join(format!("{stem}.{ext}"));
        let mut index = 1u32;
        while candidate.exists() {
            candidate = dir.join(format!("{stem}_{index}.{ext}"));
            index += 1;
        }
        candidate
    }
    /// 弹窗底部那一行「会导出成什么样」。
    pub fn summary(&self) -> String {
        let frames = if self.is_sequence {
            format!("{} 帧 · {}fps", self.frames.len(), self.fps)
        } else {
            "整段视频".to_string()
        };
        let mut text = format!(
            "{frames} → {} / {} / {}",
            self.container.label(),
            self.codec.label(),
            self.scale.label()
        );
        if self.ratio.factor() < 1.0 {
            text.push_str(&format!(" / {}", self.ratio.label()));
        }
        text
    }
}

/// 后台线程往主线程回的话。
pub enum Event {
    /// 百分比（0..1，算不出总长时为 0）+ 一句人话进度。
    Progress(f32, String),
    Finished(Result<PathBuf, String>),
}

/// 导出视频可选中的一个来源：单个视频文件或一个图片序列。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoSource {
    Video(PathBuf),
    Sequence { frames: Vec<PathBuf>, source: PathBuf },
}
impl VideoSource {
    pub fn source_path(&self) -> &Path {
        match self {
            Self::Video(p) => p,
            Self::Sequence { source, .. } => source,
        }
    }
    pub fn is_sequence(&self) -> bool {
        matches!(self, Self::Sequence { .. })
    }
}

/// 「导出视频…」的选项草稿：一个或多个视频 / 序列共用同一组参数，确认后依次串行导出。
pub struct VideoBatch {
    pub sources: Vec<VideoSource>,
    pub container: Container,
    pub codec: Codec,
    pub scale: Scale,
    pub ratio: Ratio,
    pub fps: u32,
}
impl VideoBatch {
    pub fn new(sources: Vec<VideoSource>) -> Self {
        Self {
            sources,
            container: Container::Mp4,
            codec: Codec::H264,
            scale: Scale::Source,
            ratio: Ratio::Full,
            fps: 24,
        }
    }
    pub fn set_container(&mut self, container: Container) {
        self.container = container;
        if self.codec.alpha() && !container.supports_alpha() {
            self.codec = Codec::H264;
        }
    }
    /// 整批全是序列时显示帧率选项（含普通视频时帧率沿用各源）。
    pub fn all_sequences(&self) -> bool {
        !self.sources.is_empty() && self.sources.iter().all(VideoSource::is_sequence)
    }
    pub fn single_draft(&self, src: &VideoSource) -> Draft {
        match src {
            VideoSource::Video(p) => Draft {
                frames: vec![p.clone()],
                is_sequence: false,
                source: p.clone(),
                container: self.container,
                codec: self.codec,
                scale: self.scale,
                ratio: self.ratio,
                fps: self.fps,
            },
            VideoSource::Sequence { frames, source } => Draft {
                frames: frames.clone(),
                is_sequence: true,
                source: source.clone(),
                container: self.container,
                codec: self.codec,
                scale: self.scale,
                ratio: self.ratio,
                fps: self.fps,
            },
        }
    }
    pub fn drafts(&self) -> Vec<Draft> {
        self.sources.iter().map(|s| self.single_draft(s)).collect()
    }
    pub fn output_for(&self, src: &VideoSource) -> PathBuf {
        self.single_draft(src).output()
    }
    pub fn output_preview(&self) -> String {
        let Some(first) = self.sources.first() else { return String::new() };
        let name = self
            .output_for(first)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if self.sources.len() > 1 {
            format!("{name} 等 {} 个", self.sources.len())
        } else {
            name
        }
    }
    pub fn summary(&self) -> String {
        if self.sources.len() == 1 {
            if let Some(first) = self.sources.first() {
                return self.single_draft(first).summary();
            }
        }
        let mut tail = format!("{} / {} / {}", self.container.label(), self.codec.label(), self.scale.label());
        if self.ratio.factor() < 1.0 {
            tail.push_str(&format!(" / {}", self.ratio.label()));
        }
        format!("{} 个视频依次导出 → {tail}", self.sources.len())
    }
}

pub enum BatchEvent {
    /// 整批总进度（0..1）+ 当前第几个 / 人话进度。
    Progress(f32, String),
    Finished(BatchReport),
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct BatchReport {
    pub exported: Vec<PathBuf>,
    pub failed: Vec<String>,
    pub cancelled: bool,
}
impl BatchReport {
    pub fn ok(&self) -> bool {
        !self.cancelled && self.failed.is_empty()
    }
    pub fn status_text(&self) -> String {
        if self.cancelled {
            return if self.exported.is_empty() {
                "已取消导出".to_string()
            } else {
                format!("已取消导出（已完成 {} 个）", self.exported.len())
            };
        }
        if self.failed.is_empty() {
            return if self.exported.len() == 1 {
                format!("已导出 {}", self.exported[0].display())
            } else {
                format!("批量导出完成：已依次输出 {} 个视频", self.exported.len())
            };
        }
        let first = self.failed.first().map(|s| s.chars().take(90).collect::<String>()).unwrap_or_default();
        format!(
            "批量导出结束：成功 {} 个，失败 {} 个（{first}）",
            self.exported.len(),
            self.failed.len()
        )
    }
}

/// 串行依次跑一批转码草稿：`run_one` 注入方便纯逻辑测试；生产里就是跑 ffmpeg。
/// 单个失败记进 `failed` 继续下一个；用户取消立刻停，不再跑后面的。
pub fn run_batch_with<F>(
    drafts: &[Draft],
    cancel: &Arc<crate::control::Control>,
    mut run_one: F,
    send: &dyn Fn(BatchEvent),
) -> BatchReport
where
    F: FnMut(&Draft, &Arc<crate::control::Control>, &dyn Fn(f32, String)) -> Result<PathBuf, String>,
{
    let total = drafts.len().max(1);
    let mut report = BatchReport::default();
    for (index, draft) in drafts.iter().enumerate() {
        // `wait` 兼顾暂停（暂停时停在这儿）与取消（取消时返回 false）。
        if !cancel.wait() {
            report.cancelled = true;
            return report;
        }
        let item_label = draft
            .source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| draft.source.display().to_string());
        send(BatchEvent::Progress(
            index as f32 / total as f32,
            format!("{}/{} · {item_label} · 准备中", index + 1, total),
        ));
        let base = index as f32;
        let on_progress = |ratio: f32, text: String| {
            let overall = (base + ratio.clamp(0.0, 1.0)) / total as f32;
            send(BatchEvent::Progress(overall, format!("{}/{} · {item_label} · {text}", index + 1, total)));
        };
        match run_one(draft, cancel, &on_progress) {
            Ok(path) => {
                report.exported.push(path);
                send(BatchEvent::Progress(
                    (index + 1) as f32 / total as f32,
                    format!("{}/{} · {item_label} 完成", index + 1, total),
                ));
            }
            Err(msg) if cancel.cancelled() || msg == "已取消导出" => {
                report.cancelled = true;
                return report;
            }
            Err(msg) => {
                report.failed.push(format!("{item_label}：{msg}"));
                send(BatchEvent::Progress(
                    (index + 1) as f32 / total as f32,
                    format!("{}/{} · {item_label} 失败，继续下一个", index + 1, total),
                ));
            }
        }
    }
    report
}

/// 起一个批量转码任务：多个源按列表顺序一个接一个跑，全部结束后回一次 `Finished`。
pub fn spawn_batch(drafts: Vec<Draft>, cancel: Arc<crate::control::Control>) -> Receiver<BatchEvent> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let progress_tx = tx.clone();
        let send = move |event: BatchEvent| {
            let _ = progress_tx.send(event);
        };
        let report = run_batch_with(
            &drafts,
            &cancel,
            // 在轮到这一项时才构造 Job（惰性求值 output），前一个刚写出的同名文件也会被避开。
            |draft, cancel, progress| Job::new(draft).run(cancel, progress),
            &send,
        );
        let _ = tx.send(BatchEvent::Finished(report));
    });
    rx
}

struct Job {
    frames: Vec<PathBuf>,
    is_sequence: bool,
    codec: Codec,
    scale: Scale,
    ratio: Ratio,
    fps: u32,
    output: PathBuf,
}

impl Job {
    fn new(draft: &Draft) -> Self {
        Self {
            frames: draft.frames.clone(),
            is_sequence: draft.is_sequence,
            codec: draft.codec,
            scale: draft.scale,
            ratio: draft.ratio,
            fps: draft.fps,
            output: draft.output(),
        }
    }

    fn run(self, cancel: &Arc<crate::control::Control>, progress: &dyn Fn(f32, String)) -> Result<PathBuf, String> {
        let ffmpeg = serpent_media::ffmpeg().map_err(|_| {
            "找不到 ffmpeg：转码需要它。把 ffmpeg.exe 放到本程序旁的 media-binaries\\ 目录，或加入 PATH。"
                .to_string()
        })?;
        // 输出目录不一定在（序列可能来自刚被移走的位置），先补上。
        if let Some(parent) = self.output.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("建不了输出目录 {}：{e}", parent.display()))?;
            }
        }
        // 先写点开头的临时文件：导出中途它不出现在列表里，写完再改名。
        let part = part_path(&self.output);
        // 序列：concat 清单（不写 duration，帧率交给输入端 -r，见 ffmpeg_args）。
        // 视频：直接喂源文件。
        let list = if self.is_sequence {
            let path = std::env::temp_dir().join(format!(
                "cubby-gpui-encode-{}-{}.txt",
                std::process::id(),
                self.frames.len()
            ));
            std::fs::write(&path, concat_list(&self.frames))
                .map_err(|e| format!("写不了转码清单：{e}"))?;
            Some(path)
        } else {
            None
        };
        // 带 alpha 的序列选 H.264/H.265：先合成到黑底，否则 swscale 直接丢 alpha，
        // 光晕会变成又肥又硬的色块（egui 版踩过这个坑）。视频沿用源画面，不做合成。
        let probe = if self.is_sequence { probe_frames(&self.frames) } else { None };
        let flatten = probe.filter(|p| p.has_alpha && !self.codec.alpha()).map(|p| p.size);
        let filter = video_filter(probe.map(|p| p.size), self.scale, self.ratio, flatten, self.fps as f32);
        let args = self.ffmpeg_args(list.as_deref(), &part, filter);
        let mut command = Command::new(&ffmpeg);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(serpent_media::locate::CREATE_NO_WINDOW);
        }
        let spawned = command
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-progress", "pipe:1"])
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                if let Some(list) = &list { let _ = std::fs::remove_file(list); }
                return Err(format!("起不了 ffmpeg：{error}"));
            }
        };
        // 序列按帧数算百分比，视频按 out_time 对总长算；都拿不到就只报帧数。
        let total_frames = if self.is_sequence { self.frames.len() as u64 } else { 0 };
        let total_ms = if self.is_sequence {
            Some(self.frames.len() as f64 / f64::from(self.fps.max(1)) * 1000.0)
        } else {
            serpent_media::probe::probe(&self.frames[0])
                .ok()
                .and_then(|info| info.duration_ms)
                .map(|ms| ms as f64)
        };
        #[cfg(windows)]
        let _monitor = crate::control::monitor(&child,cancel);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // 报错那一路单独收：ffmpeg 失败时用户要看到它说了什么，而不是「转码失败」。
        let err = std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(stderr) = stderr {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if text.len() < 4000 {
                        text.push_str(&line);
                        text.push('\n');
                    }
                }
            }
            text
        });
        let mut last = (0u64, 0f64);
        if let Some(stdout) = stdout {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if cancel.cancelled() {
                    let _ = child.kill();
                    break;
                }
                let line = line.trim();
                if let Some(value) = line.strip_prefix("frame=") {
                    last.0 = value.trim().parse().unwrap_or(0);
                } else if let Some(value) = line.strip_prefix("out_time_ms=") {
                    last.1 = value.trim().parse::<f64>().unwrap_or(0.0) / 1000.0;
                }
                let (ratio, text) = progress_text(last.0, last.1, total_frames, total_ms);
                progress(ratio, text);
            }
        }
        let status = child.wait().map_err(|e| format!("等 ffmpeg 结束失败：{e}"))?;
        let errors = err.join().unwrap_or_default();
        if let Some(list) = &list { let _ = std::fs::remove_file(list); }
        if cancel.cancelled() {
            let _ = std::fs::remove_file(&part);
            return Err("已取消导出".into());
        }
        if !status.success() {
            let _ = std::fs::remove_file(&part);
            let detail = errors.trim();
            return Err(if detail.is_empty() {
                format!("ffmpeg 转码失败（退出码 {}）", status.code().unwrap_or(-1))
            } else {
                format!("ffmpeg 转码失败：{}", detail.lines().take(4).collect::<Vec<_>>().join("；"))
            });
        }
        std::fs::rename(&part, &self.output)
            .map_err(|e| format!("转码好了但改名失败 {}：{e}", part.display()))?;
        Ok(self.output)
    }

    /// 编码参数。序列走「输入端 -r + concat」，视频就是普通 `-i`。
    fn ffmpeg_args(&self, list: Option<&Path>, output: &Path, filter: Option<VideoFilter>) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        if self.is_sequence {
            // `-r` 是**输入**选项：按帧计数把时间戳重排成 1/fps，帧一张不多一张不少。
            // 换成 duration 或输出端 -r 都会吸附到 image2 的 1/25 时间基（24fps 变 25fps）。
            args.extend(["-r".into(), format!("{:.6}", (self.fps as f32).max(0.001))]);
            args.extend([
                "-f".into(),
                "concat".into(),
                "-safe".into(),
                "0".into(),
                "-i".into(),
                list.map(|p| p.display().to_string()).unwrap_or_default(),
            ]);
        } else {
            args.extend(["-i".into(), self.frames[0].display().to_string()]);
            // 只处理画面：源里的字幕 / 附件不该带进导出件，音频保留。
            args.extend(["-map".into(), "0:v:0".into(), "-map".into(), "0:a?".into()]);
        }
        match filter {
            Some(VideoFilter::Simple(chain)) => args.extend(["-vf".into(), chain]),
            Some(VideoFilter::Complex(chain)) => {
                args.extend(["-filter_complex".into(), chain, "-map".into(), "[out]".into()]);
                if !self.is_sequence {
                    args.extend(["-map".into(), "0:a?".into()]);
                }
            }
            None => {}
        }
        if self.codec.alpha() {
            args.extend(["-c:v".into(), self.codec.encoder().into(), "-pix_fmt".into(), self.codec.pix_fmt().into()]);
        } else {
            args.extend([
                "-c:v".into(),
                self.codec.encoder().into(),
                "-pix_fmt".into(),
                self.codec.pix_fmt().into(),
                "-crf".into(),
                self.codec.crf().to_string(),
                "-tag:v".into(),
                self.codec.tag().into(),
                // 元数据挪到文件头：边下边播，不用等整份转完。
                "-movflags".into(),
                "+faststart".into(),
            ]);
        }
        if !self.is_sequence && !self.codec.alpha() {
            args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
        }
        args.push(output.display().to_string());
        args
    }
}

fn progress_text(frames: u64, millis: f64, total_frames: u64, total_ms: Option<f64>) -> (f32, String) {
    let seconds = millis / 1000.0;
    if total_frames > 0 {
        let ratio = (frames as f32 / total_frames as f32).clamp(0.0, 1.0);
        return (ratio, format!("{frames} / {total_frames} 帧"));
    }
    if let Some(total) = total_ms.filter(|total| *total > 0.0) {
        let ratio = (millis as f32 / total as f32).clamp(0.0, 1.0);
        return (ratio, format!("{seconds:.1} / {:.1} 秒", total / 1000.0));
    }
    (0.0, format!("已编码 {frames} 帧 · {seconds:.1} 秒"))
}

/// 导出过程中的临时文件：同目录、点开头（列表里隐藏）、保留原扩展名
/// （ffmpeg 靠它推断容器，不用额外传 `-f`）。
fn part_path(output: &Path) -> PathBuf {
    let name = output
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "output.mp4".to_string());
    let dir = output.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!(".cubby-encode-{name}"))
}

/// concat 清单里的路径：反斜杠在那儿是转义字符，统一换成 `/`；单引号按 shell 规则拆开。
fn concat_path(path: &Path) -> String {
    path.display().to_string().replace('\\', "/").replace('\'', "'\\''")
}

/// 每帧一行 `file '...'`，**不写 `duration`**（原因见 `ffmpeg_args`）。
fn concat_list(files: &[PathBuf]) -> String {
    let mut text = String::new();
    for file in files {
        text.push_str("file '");
        text.push_str(&concat_path(file));
        text.push_str("'\n");
    }
    text
}

/// 解出来的帧长了什么样：有没有透明通道 + 多大。只解首帧和中间那一帧。
#[derive(Clone, Copy)]
struct FrameProbe {
    has_alpha: bool,
    size: (u32, u32),
}
fn probe_frames(files: &[PathBuf]) -> Option<FrameProbe> {
    let samples = [files.first(), files.get(files.len() / 2)];
    let mut size = None;
    let mut has_alpha = false;
    for sample in samples.into_iter().flatten() {
        let Ok(image) = image::open(sample) else { continue };
        if size.is_none() {
            size = Some((image.width(), image.height()));
        }
        if !has_alpha {
            has_alpha = image.to_rgba8().into_raw().chunks_exact(4).any(|pixel| pixel[3] < 250);
        }
    }
    size.map(|size| FrameProbe { has_alpha, size })
}

enum VideoFilter {
    /// 只缩放：走 `-vf`，单路输入。
    Simple(String),
    /// 要合成背景：走 `-filter_complex` + `-map [out]`。
    Complex(String),
}

/// 源尺寸 → 目标尺寸：装进 `edge × edge` 的盒子，只缩不放，两边取偶。
fn fit_size(source: (u32, u32), scale: Scale, ratio: Ratio) -> (u32, u32) {
    // 「原始 + 100%」= 完全不碰：连偶数对齐都不做，免得奇数尺寸的序列被悄悄改大小。
    if scale.edge().is_none() && ratio.factor() >= 1.0 {
        return source;
    }
    // 先按分辨率档等比缩（只缩不放），再乘缩放比例；两步都保证偶数边长。
    let (base_w, base_h) = match scale.edge() {
        Some(edge) => {
            let k = (edge as f32 / source.0.max(1) as f32)
                .min(edge as f32 / source.1.max(1) as f32)
                .min(1.0);
            (source.0 as f32 * k, source.1 as f32 * k)
        }
        None => (source.0 as f32, source.1 as f32),
    };
    let factor = ratio.factor();
    (
        ((base_w * factor) as u32).max(2) & !1,
        ((base_h * factor) as u32).max(2) & !1,
    )
}

fn video_filter(source: Option<(u32, u32)>, scale: Scale, ratio: Ratio, flatten: Option<(u32, u32)>, fps: f32) -> Option<VideoFilter> {
    if let Some(size) = flatten {
        let target = fit_size(size, scale, ratio);
        // 和 egui 版同一条滤镜：先把帧合成到背景色上，再转 yuv420p。
        let (width, height) = target;
        return Some(VideoFilter::Complex(format!(
            "[0:v]format=rgba,scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2[fg];color=c=0x000000:s={width}x{height}:r={fps:.6}[bg];[bg][fg]overlay=shortest=1:format=auto,format=yuv420p[out]"
        )));
    }
    if let Some((w, h)) = source {
        // 序列：尺寸已知，直接算出目标大小。
        let target = fit_size((w, h), scale, ratio);
        if target == (w, h) {
            return None;
        }
        return Some(VideoFilter::Simple(format!("scale={}:{}", target.0, target.1)));
    }
    // 视频：不预知尺寸，让 ffmpeg 自己按比例缩，只缩不放、两边取偶。
    match scale.edge() {
        Some(edge) => {
            let edge = (edge as f32 * ratio.factor()).round().max(2.0) as u32;
            Some(VideoFilter::Simple(format!(
                "scale=w='min({edge},iw)':h='min({edge},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2"
            )))
        }
        // 只选了比例、分辨率是「原始」：按源尺寸乘比例，非 16:9 也不会变形。
        None if ratio.factor() < 1.0 => {
            let f = ratio.factor();
            Some(VideoFilter::Simple(format!(
                "scale=w='trunc(iw*{f}/2)*2':h='trunc(ih*{f}/2)*2'"
            )))
        }
        None => None,
    }
}

/// 右键「转换音频…」：把视频里的音频流提出来 enc 成常见音频格式。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    Mp3,
    Wav,
    Flac,
    M4a,
    Ogg,
}

impl AudioFormat {
    pub const ALL: [AudioFormat; 5] = [
        AudioFormat::Mp3,
        AudioFormat::Wav,
        AudioFormat::Flac,
        AudioFormat::M4a,
        AudioFormat::Ogg,
    ];
    pub fn label(self) -> &'static str {
        match self {
            AudioFormat::Mp3 => "MP3",
            AudioFormat::Wav => "WAV",
            AudioFormat::Flac => "FLAC",
            AudioFormat::M4a => "M4A",
            AudioFormat::Ogg => "OGG",
        }
    }
    pub fn ext(self) -> &'static str {
        match self {
            AudioFormat::Mp3 => "mp3",
            AudioFormat::Wav => "wav",
            AudioFormat::Flac => "flac",
            AudioFormat::M4a => "m4a",
            AudioFormat::Ogg => "ogg",
        }
    }
    /// 无损两档不吃码率选项。
    pub fn lossy(self) -> bool {
        !matches!(self, AudioFormat::Wav | AudioFormat::Flac)
    }
}

pub const AUDIO_BITRATES: [u32; 4] = [128, 192, 256, 320];

pub struct AudioDraft {
    pub sources: Vec<PathBuf>,
    pub format: AudioFormat,
    pub bitrate: u32,
}

impl AudioDraft {
    pub fn new(sources: Vec<PathBuf>) -> Self {
        Self { sources, format: AudioFormat::Mp3, bitrate: 192 }
    }
    /// 和视频导出同一条规矩：源文件旁边、重名加序号、绝不覆盖。
    pub fn output_for(&self, source: &Path) -> PathBuf {
        let dir = source.parent().unwrap_or_else(|| Path::new("."));
        let stem = source
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "cubby-audio".to_string());
        let ext = self.format.ext();
        let mut candidate = dir.join(format!("{stem}.{ext}"));
        let mut index = 1u32;
        while candidate.exists() {
            candidate = dir.join(format!("{stem}_{index}.{ext}"));
            index += 1;
        }
        candidate
    }
    pub fn summary(&self) -> String {
        let quality = if self.format.lossy() {
            format!("{} kbps", self.bitrate)
        } else {
            "无损".to_string()
        };
        format!("{} 个视频 → {} / {}", self.sources.len(), self.format.label(), quality)
    }
}

/// 起一个音频转换任务；多个源串行跑，进度按「第几个 / 共几个 + 本个百分比」报。
pub fn spawn_audio(draft: &AudioDraft, cancel: Arc<crate::control::Control>) -> Receiver<Event> {
    let (tx, rx) = channel();
    let draft = AudioDraft {
        sources: draft.sources.clone(),
        format: draft.format,
        bitrate: draft.bitrate,
    };
    std::thread::spawn(move || {
        let result = run_audio(&draft, &tx, &cancel);
        let _ = tx.send(Event::Finished(result));
    });
    rx
}

fn run_audio(draft: &AudioDraft, tx: &std::sync::mpsc::Sender<Event>, cancel: &Arc<crate::control::Control>) -> Result<PathBuf, String> {
    let ffmpeg = serpent_media::ffmpeg().map_err(|_| {
        "找不到 ffmpeg：转换音频需要它。把 ffmpeg.exe 放到本程序旁的 media-binaries\\ 目录，或加入 PATH。".to_string()
    })?;
    let total = draft.sources.len().max(1);
    let mut last = PathBuf::new();
    for (index, source) in draft.sources.iter().enumerate() {
        if !cancel.wait() {
            return Err("已取消转换".into());
        }
        let name = source.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let info = serpent_media::probe::probe(source).ok();
        if info.as_ref().and_then(|i| i.audio_codec.as_ref()).is_none() {
            return Err(format!("{name} 没有音频流，转不了音频"));
        }
        let total_ms = info.and_then(|i| i.duration_ms).map(|ms| ms as f64);
        let output = draft.output_for(source);
        if let Some(parent) = output.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("建不了输出目录 {}：{e}", parent.display()))?;
            }
        }
        let part = part_path(&output);
        let mut args: Vec<String> = vec![
            "-i".into(),
            source.display().to_string(),
            "-vn".into(),
            "-map".into(),
            "0:a:0".into(),
        ];
        let bitrate = format!("{}k", draft.bitrate);
        match draft.format {
            AudioFormat::Mp3 => args.extend(["-c:a".into(), "libmp3lame".into(), "-b:a".into(), bitrate]),
            AudioFormat::Wav => args.extend(["-c:a".into(), "pcm_s16le".into()]),
            AudioFormat::Flac => args.extend(["-c:a".into(), "flac".into()]),
            AudioFormat::M4a => args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), bitrate]),
            AudioFormat::Ogg => args.extend(["-c:a".into(), "libvorbis".into(), "-b:a".into(), bitrate]),
        }
        args.push(part.display().to_string());
        let mut command = Command::new(&ffmpeg);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(serpent_media::locate::CREATE_NO_WINDOW);
        }
        let spawned = command
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-progress", "pipe:1"])
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => return Err(format!("起不了 ffmpeg：{error}")),
        };
        let stderr = child.stderr.take();
        let err = std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(stderr) = stderr {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if text.len() < 4000 {
                        text.push_str(&line);
                        text.push('\n');
                    }
                }
            }
            text
        });
        #[cfg(windows)]
        let _monitor = crate::control::monitor(&child,cancel);
        let stdout = child.stdout.take();
        if let Some(stdout) = stdout {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if cancel.cancelled() {
                    let _ = child.kill();
                    break;
                }
                let line = line.trim();
                if let Some(value) = line.strip_prefix("out_time_ms=") {
                    let ms = value.trim().parse::<f64>().unwrap_or(0.0) / 1000.0;
                    let fraction = total_ms.filter(|t| *t > 0.0).map(|t| (ms / t).clamp(0.0, 1.0) as f32).unwrap_or(0.0);
                    let ratio = (index as f32 + fraction) / total as f32;
                    let _ = tx.send(Event::Progress(ratio, format!("{}/{} · {}", index + 1, total, name)));
                }
            }
        }
        let status = child.wait().map_err(|e| format!("等 ffmpeg 结束失败：{e}"))?;
        let errors = err.join().unwrap_or_default();
        if cancel.cancelled() {
            let _ = std::fs::remove_file(&part);
            return Err("已取消转换".into());
        }
        if !status.success() {
            let _ = std::fs::remove_file(&part);
            let detail = errors.trim();
            return Err(if detail.is_empty() {
                format!("{name} 转音频失败（退出码 {}）", status.code().unwrap_or(-1))
            } else {
                format!("{name} 转音频失败：{}", detail.lines().take(4).collect::<Vec<_>>().join("；"))
            });
        }
        std::fs::rename(&part, &output)
            .map_err(|e| format!("转好了但改名失败 {}：{e}", part.display()))?;
        last = output;
        let _ = tx.send(Event::Progress((index + 1) as f32 / total as f32, format!("{}/{} 完成", index + 1, total)));
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mp4_drops_alpha_codecs() {
        let mut draft = Draft::video(PathBuf::from("a.mov"));
        draft.set_container(Container::Mov);
        draft.codec = Codec::ProRes4444;
        draft.set_container(Container::Mp4);
        assert_eq!(draft.codec, Codec::H264);
        assert_eq!(Codec::choices(Container::Mp4).len(), 2);
        assert_eq!(Codec::choices(Container::Mov).len(), 4);
    }

    #[test]
    fn audio_output_sits_next_to_source_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("cubby-audio-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("clip.mp4");
        std::fs::write(&source, b"x").unwrap();
        let draft = AudioDraft::new(vec![source.clone()]);
        let first = draft.output_for(&source);
        assert_eq!(first, dir.join("clip.mp3"));
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(draft.output_for(&source), dir.join("clip_1.mp3"));
        let mut wav = AudioDraft::new(vec![source.clone()]);
        wav.format = AudioFormat::Wav;
        assert!(!wav.format.lossy());
        assert_eq!(wav.output_for(&source), dir.join("clip.wav"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scale_only_shrinks_and_keeps_even() {
        assert_eq!(fit_size((3840, 2160), Scale::P1080, Ratio::Full), (1920, 1080));
        assert_eq!(fit_size((3840, 2160), Scale::P720, Ratio::Full), (1280, 720));
        // 小图不放大。
        assert_eq!(fit_size((640, 360), Scale::P1080, Ratio::Full), (640, 360));
        // 原始档 + 100% 原样返回（不强行偶数化）。
        assert_eq!(fit_size((999, 777), Scale::Source, Ratio::Full), (999, 777));
    }

    #[test]
    fn four_k_and_two_k_use_the_long_edge_and_never_upscale() {
        // 6K 源缩到 4K / 2K 的长边，等比、取偶。
        assert_eq!(fit_size((6144, 3072), Scale::Uhd4K, Ratio::Full), (3840, 1920));
        assert_eq!(fit_size((6144, 3072), Scale::Qhd2K, Ratio::Full), (2560, 1280));
        // 比 4K 小的源不会被放大。
        assert_eq!(fit_size((1920, 1080), Scale::Uhd4K, Ratio::Full), (1920, 1080));
    }

    #[test]
    fn ratio_multiplies_even_for_non_16_by_9_sources() {
        // 2:1 的全景素材：套 1080p 后是 1920×960，再乘 50% → 960×480。
        assert_eq!(fit_size((7680, 3840), Scale::P1080, Ratio::P50), (960, 480));
        // 原始 + 50%：直接按源尺寸折半，比例不变形。
        assert_eq!(fit_size((1920, 1024), Scale::Source, Ratio::P50), (960, 512));
        // 奇数尺寸也要落成偶数（编码器要求）。
        assert_eq!(fit_size((1001, 999), Scale::Source, Ratio::P75), (750, 748));
    }

    #[test]
    fn ratio_only_on_a_video_asks_ffmpeg_to_scale_the_source() {
        let filter = video_filter(None, Scale::Source, Ratio::P50, None, 30.0).expect("该给滤镜");
        let text = match filter { VideoFilter::Simple(text) => text, _ => panic!("应为简单滤镜") };
        assert!(text.contains("iw*0.5") && text.contains("ih*0.5"), "实际 {text}");
        // 100% 且原始档：什么都不加。
        assert!(video_filter(None, Scale::Source, Ratio::Full, None, 30.0).is_none());
    }

    #[test]
    fn concat_escapes_quotes_and_backslashes() {
        let list = concat_list(&[PathBuf::from(r"C:\a b\it's_0001.png")]);
        assert_eq!(list, "file 'C:/a b/it'\\''s_0001.png'\n");
        assert!(!list.contains("duration"));
    }

    #[test]
    fn video_batch_shares_options_and_preserves_order() {
        let mut batch = VideoBatch::new(vec![
            VideoSource::Video(PathBuf::from("b.mp4")),
            VideoSource::Video(PathBuf::from("a.mkv")),
            VideoSource::Sequence { frames: vec![PathBuf::from("s1.png"), PathBuf::from("s2.png")], source: PathBuf::from("s1.png") },
        ]);
        assert!(batch.summary().contains("3 个视频依次导出"));
        assert!(!batch.all_sequences());
        batch.set_container(Container::Mov);
        batch.codec = Codec::ProRes4444;
        batch.scale = Scale::P1080;
        batch.ratio = Ratio::P50;
        let drafts = batch.drafts();
        assert_eq!(drafts.len(), 3);
        assert_eq!(drafts[0].source, PathBuf::from("b.mp4"));
        assert_eq!(drafts[1].source, PathBuf::from("a.mkv"));
        assert!(drafts[2].is_sequence && drafts[2].frames.len() == 2);
        for d in &drafts {
            assert_eq!(d.container, Container::Mov);
            assert_eq!(d.codec, Codec::ProRes4444);
            assert!(d.scale == Scale::P1080);
            assert!(d.ratio == Ratio::P50);
        }
        // MP4 收掉透明编码的逻辑同样作用于整批。
        batch.set_container(Container::Mp4);
        assert_eq!(batch.codec, Codec::H264);

        // 单条预览与旧 Draft 一致。
        let single = VideoBatch::new(vec![VideoSource::Video(PathBuf::from("only.mov"))]);
        assert_eq!(single.summary(), "整段视频 → MP4 / H.264 / 原始");
        assert_eq!(single.output_preview(), single.output_for(&single.sources[0]).file_name().unwrap().to_string_lossy());
        let seq_single = VideoBatch::new(vec![VideoSource::Sequence {
            frames: vec![PathBuf::from("f1.png")],
            source: PathBuf::from("f1.png"),
        }]);
        assert!(seq_single.all_sequences());
        assert!(seq_single.summary().contains("1 帧 · 24fps"));
    }

    #[test]
    fn batch_runs_sequentially_and_continues_after_one_failure() {
        let drafts = vec![
            Draft::video(PathBuf::from("第一.mp4")),
            Draft::video(PathBuf::from("坏掉.mp4")),
            Draft::video(PathBuf::from("第三.mp4")),
        ];
        let cancel = Arc::new(crate::control::Control::default());
        let order = std::sync::Mutex::new(Vec::new());
        let progresses = std::sync::Mutex::new(Vec::new());
        let report = run_batch_with(
            &drafts,
            &cancel,
            |d, _, prog| {
                order.lock().unwrap().push(d.source.clone());
                prog(0.5, "半程".into());
                if d.source.to_string_lossy().contains("坏掉") {
                    Err("模拟损坏视频".into())
                } else {
                    Ok(d.source.with_extension("mov"))
                }
            },
            &|ev| {
                if let BatchEvent::Progress(r, _) = ev {
                    progresses.lock().unwrap().push(r);
                }
            },
        );
        assert_eq!(order.lock().unwrap().as_slice(), &[
            PathBuf::from("第一.mp4"),
            PathBuf::from("坏掉.mp4"),
            PathBuf::from("第三.mp4"),
        ]);
        assert_eq!(report.exported.len(), 2);
        assert_eq!(report.failed.len(), 1);
        assert!(report.failed[0].contains("坏掉.mp4") && report.failed[0].contains("模拟损坏视频"));
        assert!(report.ok() == false);
        assert!(!report.cancelled);
        assert_eq!(progresses.lock().unwrap().last().copied(), Some(1.0));
        assert!(report.status_text().contains("成功 2 个，失败 1 个"));
    }

    #[test]
    fn batch_stops_remaining_items_when_cancelled() {
        let drafts = vec![
            Draft::video(PathBuf::from("1.mp4")),
            Draft::video(PathBuf::from("2.mp4")),
            Draft::video(PathBuf::from("3.mp4")),
        ];
        let cancel = Arc::new(crate::control::Control::default());
        let count = std::cell::Cell::new(0);
        let report = run_batch_with(
            &drafts,
            &cancel,
            |_, c, _| {
                count.set(count.get() + 1);
                c.cancel();
                Err("已取消导出".into())
            },
            &|_| {},
        );
        assert_eq!(count.get(), 1, "取消后后面的条目不能再跑");
        assert!(report.cancelled);
        assert!(report.exported.is_empty() && report.failed.is_empty());
        assert_eq!(report.status_text(), "已取消导出");
    }

    #[test]
    fn batch_output_collision_resolved_lazily_per_item() {
        // a.mp4 和 a.mov 同目录同名干，默认都转 .mp4 时会想要同一个 a.mp4；
        // 因为轮到每个条目时才求值 draft.output()，第二个会自动落成 a_1.mp4，不覆盖第一个。
        let dir = std::env::temp_dir().join(format!("cubby-batch-out-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s1 = dir.join("a.mp4");
        let s2 = dir.join("a.mov");
        std::fs::write(&s1, b"1").unwrap();
        std::fs::write(&s2, b"2").unwrap();
        let drafts = vec![Draft::video(s1.clone()), Draft::video(s2.clone())];
        let cancel = Arc::new(crate::control::Control::default());
        let report = run_batch_with(
            &drafts,
            &cancel,
            |d, _, _| {
                let out = d.output();
                std::fs::write(&out, b"done").unwrap();
                Ok(out)
            },
            &|_| {},
        );
        assert_eq!(report.exported.len(), 2);
        assert_eq!(report.exported[0], dir.join("a_1.mp4"));
        assert_eq!(report.exported[1], dir.join("a_2.mp4"));
        // 源文件本身绝不能被覆盖。
        assert_eq!(std::fs::read(&s1).unwrap(), b"1");
        assert_eq!(std::fs::read(&s2).unwrap(), b"2");
        assert!(report.ok());
        assert_eq!(report.status_text(), "批量导出完成：已依次输出 2 个视频");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sequence_args_use_input_framerate() {
        let draft = Draft::sequence(vec![PathBuf::from("a_0001.png")], PathBuf::from("a_0001.png"));
        let job = Job::new(&draft);
        let args = job.ffmpeg_args(Some(Path::new("list.txt")), Path::new("out.mp4"), None);
        let r = args.iter().position(|a| a == "-r").unwrap();
        let i = args.iter().position(|a| a == "-i").unwrap();
        assert!(r < i, "帧率必须是输入选项，否则会被吸附到 1/25 时间基");
        assert_eq!(args[r + 1], "24.000000");
    }
}
