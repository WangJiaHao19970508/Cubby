//! FFmpeg/rodio 播放器，不依赖 egui，也不持有 GPUI 对象。
//!
//! `MediaInfo` 应在后台提前探测；`Player::open`、控制和 Drop 必须留在 UI
//! 线程。只有管道读取进入工作线程，声卡/OutputStream/Sink 不跨线程。
//! 输出为 **BGRA 字节顺序** 的 `RgbaImage` 容器，供 GPUI RenderImage 使用，
//! 不是可直接按 RGBA 保存的图片。预览长边上限 1280（**2:1 的 4K/8K 全景片段给 2560**，
//! 见 `frame_edge`）、帧率上限 30；UI 应标明非原画。

use std::io::{self, BufReader, Read};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::RgbaImage;
use serpent_media::probe::MediaInfo;

const MAX_EDGE: u32 = 1280;
const MAX_FPS: f64 = 30.0;
const SAMPLE_RATE: u32 = 44_100;
const CHANNELS: u16 = 2;
const FRAME_QUEUE: usize = 4;
const STDERR_LIMIT: usize = 16 * 1024;
/// 停机时等子进程退出的上限。`kill()` 之后正常几毫秒就退出，但驱动卡死、
/// 进程处于不可中断状态时 `wait()` 会永远挂着 —— 而 `Player::drop` 跑在 UI 线程，
/// 一次挂死就是整个界面冻结。宁可放弃等待并把问题报出来，也不能卡住界面。
const SHUTDOWN_WAIT: Duration = Duration::from_millis(2000);
/// 等工作线程（stderr 读取 / 管道读取）收尾的上限。管道被别的进程继承时 EOF 不会来，
/// `join()` 就会一直等；同样不能让它挂住 UI 线程。
const JOIN_WAIT: Duration = Duration::from_millis(1000);

/// 有上限的 `join`：超时返回 `None`，线程留在后台自己跑完（结果丢弃）。
fn join_bounded<T>(handle: JoinHandle<T>, timeout: Duration) -> Option<thread::Result<T>> {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline { return None; }
        thread::sleep(Duration::from_millis(5));
    }
    Some(handle.join())
}

type Frame = (f64, RgbaImage);

fn command(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(serpent_media::locate::CREATE_NO_WINDOW);
    }
    command
}

fn bounded_position(seconds: f64, duration: f64) -> f64 {
    let seconds = if seconds.is_finite() { seconds.max(0.0) } else { 0.0 };
    if duration.is_finite() && duration > 0.0 { seconds.min(duration) } else { seconds }
}

fn preview_dimensions(width: u32, height: u32, max_edge: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let scale = (max_edge as f64 / width.max(height) as f64).min(1.0);
    let even = |edge: u32| ((edge as f64 * scale) as u32 / 2 * 2).max(2);
    Some((even(width), even(height)))
}

fn preview_fps(frame_rate: Option<f64>) -> f64 {
    frame_rate.filter(|fps| fps.is_finite() && *fps >= 1.0)
        .unwrap_or(MAX_FPS).min(MAX_FPS)
}

/// 解码长边怎么取：普通视频 1280 足够（窗口里就是缩略播放）；
/// **2:1 的 4K/8K 素材给 2560** —— 那是全景片段，一开 360 就要放大五六倍，
/// 1280 的帧糊到把并排坐着的两个人揉成一团半透明重影，用户会当成「接缝」
/// （2026-11-21 截图标注的就是这团糊）。实测 8K 源解 2560 与 1280 同速，
/// 瓶颈在解码不在缩放，所以这里不设 1280 的死上限。
fn frame_edge(info: &MediaInfo) -> u32 {
    let (Some(width), Some(height)) = (info.width, info.height) else { return MAX_EDGE };
    let (long, short) = (width.max(height), width.min(height));
    if short == 0 {
        return MAX_EDGE;
    }
    let equirect = (f64::from(long) / f64::from(short) - 2.0).abs() < 0.12;
    if equirect && long >= 3840 { 2560 } else { MAX_EDGE }
}

/// 区分正常 EOF 与半帧/半个 PCM sample，不能用 read_exact(...).ok() 吞错。
fn read_record(reader: &mut impl Read, bytes: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < bytes.len() {
        match reader.read(&mut bytes[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof,
                format!("管道数据不完整：需要 {} 字节，实际 {filled} 字节", bytes.len()))),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

#[derive(Debug)]
enum DecodeEvent {
    VideoEnd(f64),
    AudioEnd(f64),
    Error(String),
}

fn pump_video(
    mut reader: impl Read,
    dimensions: (u32, u32),
    base: f64,
    fps: f64,
    stop: &AtomicBool,
    frames: SyncSender<Frame>,
    events: &Sender<DecodeEvent>,
) {
    let (width, height) = dimensions;
    let bytes = width as usize * height as usize * 4;
    let mut index = 0u64;
    while !stop.load(Ordering::Acquire) {
        let mut pixels = vec![0; bytes];
        match read_record(&mut reader, &mut pixels) {
            Ok(true) => {
                // FFmpeg 已输出 bgra；这里绝不能再 RGBA/BGRA 交换一次。
                let Some(image) = RgbaImage::from_raw(width, height, pixels) else {
                    let _ = events.send(DecodeEvent::Error("无法创建 BGRA 视频帧".into()));
                    return;
                };
                if stop.load(Ordering::Acquire) || frames.send((base + index as f64 / fps, image)).is_err() {
                    return;
                }
                index += 1;
            }
            Ok(false) => {
                if !stop.load(Ordering::Acquire) {
                    let _ = events.send(DecodeEvent::VideoEnd(base + index as f64 / fps));
                }
                return;
            }
            Err(error) => {
                if !stop.load(Ordering::Acquire) {
                    let _ = events.send(DecodeEvent::Error(format!("读取视频管道失败：{error}")));
                }
                return;
            }
        }
    }
}

/// 仅把 PCM 管道移入 rodio 的内部播放线程，不把声卡句柄移进去。
struct PipeSource {
    reader: BufReader<ChildStdout>,
    stop: Arc<AtomicBool>,
    events: Sender<DecodeEvent>,
    base: f64,
    samples: u64,
    finished: bool,
}

impl Iterator for PipeSource {
    type Item = i16;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished || self.stop.load(Ordering::Acquire) {
            return None;
        }
        let mut pair = [0; 2];
        match read_record(&mut self.reader, &mut pair) {
            Ok(true) => {
                self.samples += 1;
                Some(i16::from_le_bytes(pair))
            }
            result => {
                self.finished = true;
                if !self.stop.load(Ordering::Acquire) {
                    let event = match result {
                        Ok(false) if self.samples % CHANNELS as u64 == 0 => DecodeEvent::AudioEnd(
                            self.base + self.samples as f64 / CHANNELS as f64 / SAMPLE_RATE as f64),
                        Ok(false) => DecodeEvent::Error("音频管道的最后一个立体声帧不完整".into()),
                        Err(error) => DecodeEvent::Error(format!("读取音频管道失败：{error}")),
                        Ok(true) => unreachable!(),
                    };
                    let _ = self.events.send(event);
                }
                None
            }
        }
    }
}

impl rodio::Source for PipeSource {
    fn current_frame_len(&self) -> Option<usize> { None }
    fn channels(&self) -> u16 { CHANNELS }
    fn sample_rate(&self) -> u32 { SAMPLE_RATE }
    fn total_duration(&self) -> Option<Duration> { None }
}

/// 无声卡也读取音频，验证解码并获得未知时长的 EOF；只计数，不缓存整段 PCM。
fn drain_silent_audio(mut source: PipeSource) {
    // 按块读，避免长音频静音预览逐 sample 调用的额外开销。
    let mut buffer = [0; 16 * 1024];
    let mut bytes = 0u64;
    while !source.stop.load(Ordering::Acquire) {
        match source.reader.read(&mut buffer) {
            Ok(0) => {
                if !source.stop.load(Ordering::Acquire) {
                    let event = if bytes % (CHANNELS as u64 * 2) == 0 {
                        DecodeEvent::AudioEnd(source.base + bytes as f64 / 2.0 / CHANNELS as f64 / SAMPLE_RATE as f64)
                    } else {
                        DecodeEvent::Error("音频管道的最后一个 PCM 帧不完整".into())
                    };
                    let _ = source.events.send(event);
                }
                return;
            }
            Ok(count) => bytes += count as u64,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                if !source.stop.load(Ordering::Acquire) {
                    let _ = source.events.send(DecodeEvent::Error(format!("读取静音音频管道失败：{error}")));
                }
                return;
            }
        }
    }
}

/// stderr 持续排空，保留有限尾部，避免 FFmpeg 因 stderr 管道写满而卡死。
fn read_stderr(mut reader: impl Read) -> io::Result<String> {
    let mut tail = Vec::with_capacity(STDERR_LIMIT);
    let mut buffer = [0; 4096];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(String::from_utf8_lossy(&tail).trim().to_owned()),
            Ok(count) => {
                let excess = (tail.len() + count).saturating_sub(STDERR_LIMIT);
                if excess != 0 { tail.drain(..excess); }
                tail.extend_from_slice(&buffer[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

struct DecoderProcess {
    name: &'static str,
    child: Child,
    stderr: Option<JoinHandle<io::Result<String>>>,
    status: Option<ExitStatus>,
    reaped: bool,
    reported: bool,
}

impl DecoderProcess {
    fn spawn(mut command: Command, name: &'static str) -> Result<(Self, ChildStdout), String> {
        let child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|error| format!("无法启动{name} FFmpeg：{error}"))?;
        // 从 spawn 成功开始即有 RAII 保护，后续取管道或创建线程失败也 kill+wait。
        let mut process = Self { name, child, stderr: None, status: None, reaped: false, reported: false };
        let stdout = process.child.stdout.take().ok_or_else(|| format!("{name} FFmpeg 没有 stdout"))?;
        let stderr = process.child.stderr.take().ok_or_else(|| format!("{name} FFmpeg 没有 stderr"))?;
        process.stderr = Some(thread::Builder::new().name(format!("player-{name}-stderr"))
            .spawn(move || read_stderr(stderr)).map_err(|error| format!("无法创建{name}错误读取线程：{error}"))?);
        Ok((process, stdout))
    }

    fn finish_stderr(&mut self, cancelled: bool) -> Vec<String> {
        if self.reported { return Vec::new(); }
        self.reported = true;
        let mut errors = Vec::new();
        let text = match self.stderr.take().map(|handle| join_bounded(handle, JOIN_WAIT)) {
            Some(Some(Ok(Ok(text)))) => text,
            Some(Some(Ok(Err(error)))) => {
                errors.push(format!("读取{} FFmpeg stderr 失败：{error}", self.name));
                String::new()
            }
            Some(Some(Err(_))) => {
                errors.push(format!("{} FFmpeg stderr 线程异常退出", self.name));
                String::new()
            }
            Some(None) => {
                errors.push(format!(
                    "{} FFmpeg stderr 线程 {}ms 内没有结束，已放弃等待",
                    self.name,
                    JOIN_WAIT.as_millis()
                ));
                String::new()
            }
            None => String::new(),
        };
        // 主动 kill 的退出状态与 broken pipe 不算播放失败。正常退出也不吞 stderr 错误。
        if !cancelled {
            if let Some(status) = self.status {
                if !status.success() {
                    errors.push(format!("{} FFmpeg 退出失败（{status}）：{}", self.name,
                        if text.is_empty() { "未提供错误详情" } else { &text }));
                } else if !text.is_empty() {
                    errors.push(format!("{} FFmpeg 报错：{text}", self.name));
                }
            }
        }
        errors
    }

    fn poll(&mut self) -> Vec<String> {
        if self.reported { return Vec::new(); }
        if self.status.is_none() {
            match self.child.try_wait() {
                Ok(Some(status)) => { self.status = Some(status); self.reaped = true; }
                Ok(None) => return Vec::new(),
                Err(error) => return vec![format!("查询{} FFmpeg 状态失败：{error}", self.name)],
            }
        }
        // tick 不等待工作线程；最终 stderr 在下一个 tick 或 stop 中收集。
        if self.stderr.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return Vec::new();
        }
        self.finish_stderr(false)
    }

    fn shutdown(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        let cancelled = self.status.is_none();
        if !self.reaped {
            if let Err(error) = self.child.kill() {
                // 进程恰好已经退出时 kill 可失败，这不是清理失败。
                match self.child.try_wait() {
                    Ok(Some(status)) => { self.status = Some(status); self.reaped = true; }
                    Ok(None) => errors.push(format!("终止{} FFmpeg 失败：{error}", self.name)),
                    Err(wait_error) => errors.push(format!("终止{} FFmpeg 失败：{error}；查询失败：{wait_error}", self.name)),
                }
            }
            // 即使 kill 返回错误，也必须回收进程，不能只 kill 不 wait；
            // 但等待要有上限（见 `SHUTDOWN_WAIT`）：`wait()` 本身没有超时。
            let deadline = Instant::now() + SHUTDOWN_WAIT;
            loop {
                match self.child.try_wait() {
                    Ok(Some(status)) => { self.status = Some(status); self.reaped = true; break; }
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            errors.push(format!(
                                "{} FFmpeg {}ms 内没有退出，已放弃等待",
                                self.name,
                                SHUTDOWN_WAIT.as_millis()
                            ));
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => {
                        errors.push(format!("回收{} FFmpeg 失败：{error}", self.name));
                        break;
                    }
                }
            }
        }
        errors.extend(self.finish_stderr(cancelled));
        errors
    }
}

impl Drop for DecoderProcess {
    fn drop(&mut self) {
        // 正常由 Player 收集诊断；这是构造失败等路径的最后防线。
        for error in self.shutdown() { eprintln!("{error}"); }
    }
}

pub struct Player {
    source: PathBuf,
    ffmpeg: PathBuf,
    pub duration: f64,
    pub has_video: bool,
    pub has_audio: bool,
    pub ended: bool,
    pub volume: f32,
    pub warning: Option<String>,
    pub error: Option<String>,
    dimensions: (u32, u32),
    fps: f64,
    processes: Vec<DecoderProcess>,
    readers: Vec<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    frames: Option<Receiver<Frame>>,
    events: Option<Receiver<DecodeEvent>>,
    pending: Option<Frame>,
    video_drained: bool,
    video_end: Option<f64>,
    audio_end: Option<f64>,
    // Sink 先释放；OutputStream 必须活到所有管道已经停止后。
    sink: Option<rodio::Sink>,
    output: Option<(rodio::OutputStream, rodio::OutputStreamHandle)>,
    base: f64,
    started: Instant,
    /// 播放倍速（1.0 = 原速）。时钟按它推进，音频用 `Sink::set_speed` 跟着变，
    /// 画面靠 `tick` 里「下一帧时间戳超过时钟就等」自动跳帧 / 等帧。
    speed: f32,
    paused: bool,
    /// 最近一次交给 UI 的那一帧在源视频里的时间戳（秒）。
    /// 「保存当前帧」按它去源文件精确抽帧：暂停时时钟可能已走到下一帧之前，
    /// 拿 `position()` 去抽会偶尔差一帧。
    frame_at: Option<f64>,
    need_frame: bool,
    failed: bool,
    // 即使底层库以后放宽 Send，也明确禁止把声卡/播放器搬去后台。
    _main_thread: PhantomData<Rc<()>>,
}

impl Player {
    /// 在 UI 线程调用；info 由调用方事先在后台 probe，本函数不再探测。
    pub fn open(source: &Path, info: MediaInfo) -> Result<Self, String> {
        let edge = frame_edge(&info);
        Self::open_scaled(source, info, edge, MAX_FPS, true)
    }
    /// 卡片悬停预览：小画面、低帧率、**不发声**（鼠标划过一排文件不该吵）。
    /// 纯音频文件没有视频流，这里直接失败，改由波形图负责。
    pub fn open_with(source: &Path, max_edge: u32, fps: f64) -> Result<Self, String> {
        let info = serpent_media::probe::probe(source).map_err(|e| e.to_string())?;
        Self::open_scaled(source, info, max_edge, fps, true)
    }
    fn open_scaled(source: &Path, info: MediaInfo, max_edge: u32, fps_cap: f64, sound: bool) -> Result<Self, String> {
        let has_video = info.has_video();
        let has_audio = sound && info.has_audio();
        if !has_video && !has_audio { return Err("文件没有可播放的视频流".into()); }
        let dimensions = if has_video {
            preview_dimensions(info.width.unwrap_or(0), info.height.unwrap_or(0), max_edge)
                .ok_or("视频缺少有效尺寸，无法建立 rawvideo 帧边界")?
        } else { (0, 0) };
        let ffmpeg = serpent_media::ffmpeg().map_err(|error| format!(
            "播放需要 FFmpeg：请将 ffmpeg 放到 media-binaries 目录或加入 PATH（{error}）"))?;
        let (output, warning) = if has_audio {
            match rodio::OutputStream::try_default() {
                Ok(output) => (Some(output), None),
                Err(error) => (None, Some(format!("无法打开音频输出设备，将静音播放：{error}"))),
            }
        } else { (None, None) };
        let mut player = Self {
            source: source.to_owned(), ffmpeg,
            duration: info.duration_ms.filter(|ms| *ms > 0).unwrap_or(0) as f64 / 1000.0,
            has_video, has_audio, ended: false, volume: 0.8, warning, error: None,
            dimensions, fps: fps_cap.min(preview_fps(info.frame_rate)),
            processes: Vec::new(), readers: Vec::new(), stop: Arc::new(AtomicBool::new(false)),
            frames: None, events: None, pending: None, video_drained: !has_video,
            video_end: None, audio_end: None, sink: None, output,
            base: 0.0, started: Instant::now(), speed: 1.0, paused: false, frame_at: None, need_frame: true, failed: false,
            _main_thread: PhantomData,
        };
        if let Err(error) = player.start(0.0) {
            player.fail(error);
            return Err(player.error.take().unwrap_or_else(|| "无法启动播放器".into()));
        }
        Ok(player)
    }

    fn decoder_command(&self, at: f64) -> Command {
        let mut cmd = command(&self.ffmpeg);
        cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-xerror", "-ss"])
            .arg(format!("{at:.6}")).arg("-i").arg(&self.source);
        cmd
    }

    fn start(&mut self, seconds: f64) -> Result<(), String> {
        let errors = self.stop_decoders();
        if !errors.is_empty() { return Err(errors.join("\n")); }
        self.error = None;
        self.failed = false;
        self.base = bounded_position(seconds, self.duration);
        self.ended = false;
        self.frame_at = None;
        self.need_frame = true;
        self.video_drained = !self.has_video;
        self.video_end = None;
        self.audio_end = None;
        self.stop = Arc::new(AtomicBool::new(false));
        let (events, receiver) = mpsc::channel();
        self.events = Some(receiver);

        if self.has_video {
            let (width, height) = self.dimensions;
            let mut cmd = self.decoder_command(self.base);
            // `scale=w:h` 是**精确**缩放（rawvideo 读取端按死尺寸读，不能变），
            // 所以比例一旦对不上就是硬拉扯。两件事一起做：
            // - `force_original_aspect_ratio=decrease` + `pad`：宁可有黑边，也不压扁。
            //   正常情况下（探测出的显示尺寸 = 旋转后的帧尺寸）这两步是空操作。
            // - `setsar=1`：标记成方像素，免得变形素材被下游再按 SAR 拉一次。
            cmd.args(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf"])
                .arg(format!(
                    "scale={width}:{height}:force_original_aspect_ratio=decrease,\
                     pad={width}:{height}:-1:-1,setsar=1,fps={}",
                    self.fps
                ))
                .args(["-pix_fmt", "bgra", "-f", "rawvideo", "pipe:1"]);
            let (process, stdout) = DecoderProcess::spawn(cmd, "视频")?;
            self.processes.push(process);
            let (sender, receiver) = mpsc::sync_channel(FRAME_QUEUE);
            self.frames = Some(receiver);
            let stop = Arc::clone(&self.stop);
            let (base, fps, dimensions) = (self.base, self.fps, self.dimensions);
            let events = events.clone();
            self.readers.push(thread::Builder::new().name("player-video".into())
                .spawn(move || pump_video(stdout, dimensions, base, fps, &stop, sender, &events))
                .map_err(|error| format!("无法创建视频读取线程：{error}"))?);
        }
        if self.has_audio {
            let mut cmd = self.decoder_command(self.base);
            cmd.args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-f", "s16le", "-acodec", "pcm_s16le", "-ac"])
                .arg(CHANNELS.to_string()).arg("-ar").arg(SAMPLE_RATE.to_string()).arg("pipe:1");
            let (process, stdout) = DecoderProcess::spawn(cmd, "音频")?;
            self.processes.push(process);
            let source = PipeSource {
                reader: BufReader::with_capacity(64 * 1024, stdout), stop: Arc::clone(&self.stop),
                events: events.clone(), base: self.base, samples: 0, finished: false,
            };
            if let Some((_, handle)) = &self.output {
                match rodio::Sink::try_new(handle) {
                    Ok(sink) => {
                        sink.set_volume(self.volume);
                        // seek 会换一只新 sink，倍速得跟着搬过去。
                        sink.set_speed(self.speed);
                        if self.paused { sink.pause(); }
                        sink.append(source);
                        self.sink = Some(sink);
                    }
                    Err(error) => {
                        self.add_warning(format!("无法创建音频播放通道，将静音播放：{error}"));
                        self.start_silent_reader(source)?;
                    }
                }
            } else {
                self.start_silent_reader(source)?;
            }
        }
        self.started = Instant::now();
        Ok(())
    }

    fn start_silent_reader(&mut self, source: PipeSource) -> Result<(), String> {
        self.readers.push(thread::Builder::new().name("player-silent-audio".into())
            .spawn(move || drain_silent_audio(source))
            .map_err(|error| format!("无法创建静音音频读取线程：{error}"))?);
        Ok(())
    }

    fn add_warning(&mut self, warning: String) {
        match &mut self.warning {
            Some(existing) if !existing.contains(&warning) => { existing.push('\n'); existing.push_str(&warning); }
            None => self.warning = Some(warning),
            _ => {}
        }
    }

    fn collect_events(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        if let Some(events) = &self.events {
            for event in events.try_iter() {
                match event {
                    DecodeEvent::VideoEnd(at) => self.video_end = Some(at),
                    DecodeEvent::AudioEnd(at) => self.audio_end = Some(at),
                    DecodeEvent::Error(error) => errors.push(error),
                }
            }
        }
        errors
    }

    fn stop_decoders(&mut self) -> Vec<String> {
        let mut errors = self.collect_events();
        for process in &mut self.processes { errors.extend(process.poll()); }
        self.stop.store(true, Ordering::Release);
        // 必须在 kill/wait/join 前丢弃接收器，解除可能阻塞的 bounded send。
        self.frames.take();
        self.pending.take();
        for process in &mut self.processes { errors.extend(process.shutdown()); }
        // 先关 FFmpeg，解除 rodio 回调可能阻塞的管道 read，然后才能释放 Sink/声卡。
        if let Some(sink) = self.sink.take() { sink.stop(); }
        for reader in self.readers.drain(..) {
            match join_bounded(reader, JOIN_WAIT) {
                Some(Ok(())) => {}
                Some(Err(_)) => errors.push("播放器管道读取线程异常退出".into()),
                None => errors.push(format!(
                    "播放器管道读取线程 {}ms 内没有退出，已放弃等待",
                    JOIN_WAIT.as_millis()
                )),
            }
        }
        self.processes.clear();
        errors.extend(self.collect_events());
        self.events.take();
        errors
    }

    fn fail(&mut self, error: String) {
        let position = self.position();
        let mut errors = vec![error];
        errors.extend(self.stop_decoders());
        errors.dedup();
        self.error = Some(errors.join("\n"));
        self.base = position;
        self.paused = true;
        self.ended = false;
        self.failed = true;
    }

    fn clock_position(&self) -> f64 {
        if self.paused { self.base } else { self.base + self.started.elapsed().as_secs_f64() * self.speed as f64 }
    }

    pub fn position(&self) -> f64 { bounded_position(self.clock_position(), self.duration) }
    /// 当前显示的这帧在源视频里的时间戳（秒）；还没解出帧时是 `None`。
    pub fn frame_time(&self) -> Option<f64> { self.frame_at }
    pub fn dimensions(&self) -> (u32, u32) { self.dimensions }
    pub fn is_paused(&self) -> bool { self.paused }

    /// 当前播放倍速。
    pub fn speed(&self) -> f32 { self.speed }

    /// 改播放倍速。**必须把时钟重新锚到当前位置**：`base + elapsed * speed` 里
    /// 换了 speed 而不重锚，已经走过的那段时间会被按新倍速重算，位置会突然跳。
    pub fn set_speed(&mut self, speed: f32) {
        let speed = if speed.is_finite() { speed.clamp(0.25, 4.0) } else { 1.0 };
        if (speed - self.speed).abs() < 1e-4 { return; }
        let position = self.clock_position();
        self.base = position;
        self.started = Instant::now();
        self.speed = speed;
        // rodio 的变速是重采样：音调会跟着变（没有做变调补偿），但和画面能对上。
        if let Some(sink) = &self.sink { sink.set_speed(speed); }
    }

    /// 返回实际预览解码帧率，逐帧步进不会按高于预览帧率的源帧率反复取同一帧。
    pub fn effective_fps(&self) -> f64 { self.fps }

    pub fn toggle(&mut self) {
        if self.ended || self.failed {
            let at = if self.ended { 0.0 } else { self.base };
            self.paused = false;
            if let Err(error) = self.start(at) { self.fail(error); }
        } else {
            self.set_paused(!self.paused);
        }
    }

    /// 显式继续不重播结束的媒体；重播由 toggle 执行。
    pub fn set_paused(&mut self, paused: bool) {
        if paused == self.paused || (!paused && (self.ended || self.failed)) { return; }
        if paused { self.base = self.position(); } else { self.started = Instant::now(); }
        self.paused = paused;
        if let Some(sink) = &self.sink {
            if paused { sink.pause(); } else { sink.play(); }
        }
    }

    pub fn seek(&mut self, seconds: f64) {
        // start 保留 paused；暂停定位后 tick 只返回第一张预览帧。
        if let Err(error) = self.start(seconds) { self.fail(error); }
    }

    /// 先把解码进程杀掉、把队列接收端丢掉，再让它析构。
    ///
    /// `Drop` 走的是「kill → wait → join 读取线程」：进程还活着、管道还开着的时候
    /// `wait`/`join` 都可能等很久（悬停/预览的是大视频时最明显），而这条路径跑在
    /// 界面线程上 —— 用户拖着大视频一动就「卡到只能结束进程」（2026-11-24）。
    /// 先 kill 之后：`wait` 立即返回，读取线程马上读到 EOF。
    pub fn abort(&mut self) {
        for process in &mut self.processes {
            let _ = process.child.kill();
        }
        self.stop.store(true, Ordering::Release);
        self.frames.take();
        self.pending.take();
        if let Some(sink) = self.sink.take() {
            sink.stop();
        }
    }

    pub fn step(&mut self, delta: isize) {
        self.set_paused(true);
        self.seek(self.position() + delta as f64 / self.effective_fps());
    }

    #[cfg(debug_assertions)]
    pub fn probe(&self)->serde_json::Value {serde_json::json!({"position":self.position(),"duration":self.duration,"volume":self.volume,"sink_volume":self.sink.as_ref().map(|s|s.volume()),"has_audio":self.has_audio,"paused":self.paused,"error":self.error})}
    pub fn set_volume(&mut self, volume: f32) {
        let volume = if volume.is_finite() { volume.clamp(0.0, 1.0) } else { 0.0 };
        // 泵每几毫秒就把音量同步一次，值没变就**别去锁声卡**：`Sink::set_volume`
        // 要拿 rodio 的控件锁，播放时音频线程也在抢它，白锁就是白等。
        if (volume - self.volume).abs() < 1e-4 { return; }
        self.volume = volume;
        if let Some(sink) = &self.sink { sink.set_volume(self.volume); }
    }

    /// 由 UI 定时调用（播放/首次预览/错误收集时）。返回 BGRA，不依赖 UI 的纹理缓存。
    pub fn tick(&mut self) -> Option<RgbaImage> {
        let mut errors = self.collect_events();
        for process in &mut self.processes { errors.extend(process.poll()); }
        if !errors.is_empty() { self.fail(errors.join("\n")); return None; }
        if self.failed { return None; }
        let now = self.clock_position();
        let mut result = None;
        if !self.paused || self.need_frame {
            if let Some(frames) = &self.frames {
                loop {
                    if self.pending.is_none() {
                        match frames.try_recv() {
                            Ok(frame) => self.pending = Some(frame),
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => { self.video_drained = true; break; }
                        }
                    }
                    let Some(&(at, _)) = self.pending.as_ref() else { break };
                    if !self.need_frame && at > now + 0.5 / self.fps { break; }
                    if let Some((at, image)) = self.pending.take() {
                        self.frame_at = Some(at);
                        result = Some(image);
                    }
                    self.need_frame = false;
                    if self.paused { break; }
                }
            } else {
                self.need_frame = false;
            }
        }
        // public position 可以受容器时长限制，EOF 判断用未截断时钟，避免四舍五入
        // 或错误容器时长让最后一个视频帧/音频 sample 永远到不了。
        let video_done = !self.has_video || (self.video_drained && self.video_end.is_some_and(|end| now >= end));
        let audio_done = !self.has_audio || (self.audio_end.is_some_and(|end| now >= end)
            && self.sink.as_ref().is_none_or(|sink| sink.empty()));
        // 必须收齐子进程退出状态与 stderr，不能把解码失败误标成正常播放结束。
        let checked = self.processes.iter().all(|process| process.reported);
        if !self.paused && !self.ended && video_done && audio_done && checked {
            let decoded_end = self.video_end.into_iter().chain(self.audio_end).fold(self.base, f64::max);
            self.base = if self.duration > 0.0 { self.duration } else { decoded_end };
            self.paused = true;
            self.ended = true;
        }
        result
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        for error in self.stop_decoders() { eprintln!("播放器清理失败：{error}"); }
    }
}

pub fn format_time(seconds: f64) -> String {
    let total = if seconds.is_finite() { seconds.max(0.0) as u64 } else { 0 };
    let (hours, minutes, seconds) = (total / 3600, total / 60 % 60, total % 60);
    if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    // 全限定 built-in test，避免 crate 根部 gpui::* 的同名 attribute 宏污染。
    #[::core::prelude::v1::test]
    fn unknown_duration_does_not_clamp_position_or_seek_to_zero() {
        assert_eq!(bounded_position(25.5, 0.0), 25.5);
        assert_eq!(bounded_position(25.5, -1.0), 25.5);
        assert_eq!(bounded_position(25.5, f64::NAN), 25.5);
        assert_eq!(bounded_position(25.5, 10.0), 10.0);
        assert_eq!(bounded_position(-1.0, 10.0), 0.0);
        assert_eq!(bounded_position(f64::INFINITY, 10.0), 0.0);
        assert_eq!(bounded_position(f64::NAN, 0.0), 0.0);
    }

    #[::core::prelude::v1::test]
    fn dimensions_and_actual_fps_are_bounded() {
        assert_eq!(preview_dimensions(3840, 2160, MAX_EDGE), Some((1280, 720)));
        assert_eq!(preview_dimensions(1080, 1920, MAX_EDGE), Some((720, 1280)));
        assert_eq!(preview_dimensions(640, 360, MAX_EDGE), Some((640, 360)));
        assert_eq!(preview_dimensions(31, 15, MAX_EDGE), Some((30, 14)));
        assert_eq!(preview_dimensions(1, 1, MAX_EDGE), Some((2, 2)));
        assert_eq!(preview_dimensions(0, 10, MAX_EDGE), None);
        assert_eq!(preview_fps(Some(24.0)), 24.0);
        assert_eq!(preview_fps(Some(120.0)), 30.0);
        assert_eq!(preview_fps(Some(f64::NAN)), 30.0);
        assert_eq!(preview_fps(Some(0.0)), 30.0);
    }

    #[::core::prelude::v1::test]
    fn equirect_sources_decode_at_a_higher_edge() {
        // 8K / 4K 的 2:1 素材是全景片段：按 2560 解，360 里放大才不糊。
        let mut info = video_info(None);
        info.width = Some(7680); info.height = Some(3840);
        assert_eq!(frame_edge(&info), 2560);
        assert_eq!(preview_dimensions(7680, 3840, frame_edge(&info)), Some((2560, 1280)));
        info.width = Some(3840); info.height = Some(1920);
        assert_eq!(frame_edge(&info), 2560);
        // 普通 16:9 视频、以及小尺寸全景片段仍然只解 1280。
        info.width = Some(3840); info.height = Some(2160);
        assert_eq!(frame_edge(&info), MAX_EDGE);
        info.width = Some(1920); info.height = Some(960);
        assert_eq!(frame_edge(&info), MAX_EDGE);
        info.width = None; info.height = None;
        assert_eq!(frame_edge(&info), MAX_EDGE);
    }

    #[::core::prelude::v1::test]
    fn time_formatting_handles_invalid_values() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(65.9), "1:05");
        assert_eq!(format_time(3661.0), "1:01:01");
        assert_eq!(format_time(-10.0), "0:00");
        assert_eq!(format_time(f64::NAN), "0:00");
        assert_eq!(format_time(f64::INFINITY), "0:00");
    }

    #[::core::prelude::v1::test]
    fn rawvideo_preserves_bgra_bytes_and_reports_partial_frame() {
        let stop = AtomicBool::new(false);
        let (tx, rx) = mpsc::sync_channel(FRAME_QUEUE);
        let (events, reports) = mpsc::channel();
        let bytes = vec![7, 11, 233, 255, 1, 2];
        pump_video(Cursor::new(bytes), (1, 1), 4.0, 25.0, &stop, tx, &events);
        let (at, frame) = rx.try_recv().unwrap();
        assert_eq!(at, 4.0);
        assert_eq!(frame.as_raw(), &[7, 11, 233, 255]);
        assert!(matches!(reports.try_recv().unwrap(), DecodeEvent::Error(message) if message.contains("不完整")));
    }

    #[::core::prelude::v1::test]
    fn dropping_receiver_unblocks_full_video_queue() {
        let (tx, rx) = mpsc::sync_channel(1);
        let (events, _) = mpsc::channel();
        let (done, completion) = mpsc::channel();
        let worker = thread::spawn(move || {
            pump_video(Cursor::new(vec![0; 400]), (1, 1), 0.0, 30.0, &AtomicBool::new(false), tx, &events);
            done.send(()).unwrap();
        });
        // 消费一帧后，生产端有机会再次填满；drop 无论是否正卡在 send 都安全。
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(rx);
        completion.recv_timeout(Duration::from_secs(2)).expect("bounded send 未被 receiver drop 解除");
        worker.join().unwrap();
    }

    #[::core::prelude::v1::test]
    fn stderr_tail_is_bounded_and_preserves_final_diagnostic() {
        let mut bytes = vec![b'x'; STDERR_LIMIT * 3];
        bytes.extend_from_slice(b"final diagnostic");
        let tail = read_stderr(Cursor::new(bytes)).unwrap();
        assert_eq!(tail.len(), STDERR_LIMIT);
        assert!(tail.ends_with("final diagnostic"));
    }

    fn installed_ffmpeg() -> Option<PathBuf> {
        match serpent_media::ffmpeg() {
            Ok(path) => Some(path),
            Err(error) => { eprintln!("跳过真实 FFmpeg 测试（未安装）：{error}"); None }
        }
    }

    fn video_info(duration_ms: Option<i64>) -> MediaInfo {
        MediaInfo { duration_ms, width: Some(64), height: Some(32),
            video_codec: Some("ffv1".into()), frame_rate: Some(30.0), ..MediaInfo::default() }
    }

    fn wait_for_frame(player: &mut Player) -> RgbaImage {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(frame) = player.tick() { return frame; }
            assert!(player.error.is_none(), "{:?}", player.error);
            assert!(Instant::now() < deadline, "等待 FFmpeg 视频帧超时");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[::core::prelude::v1::test]
    fn real_ffmpeg_bgra_pause_seek_step_unknown_duration_and_replay() {
        let Some(ffmpeg) = installed_ffmpeg() else { return };
        let directory = tempfile::tempdir().unwrap();
        // 包含空格、Unicode 与 shell 元字符，验证参数传递而非 shell 拼接。
        let source = directory.path().join("预览 ; & [red].mkv");
        let output = command(&ffmpeg).args(["-nostdin", "-hide_banner", "-loglevel", "error",
            "-f", "lavfi", "-i", "color=c=red:s=64x32:r=30:d=0.8",
            "-an", "-c:v", "ffv1"]).arg(&source).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let mut player = Player::open(&source, video_info(None)).unwrap();
        player.set_paused(true);
        let image = wait_for_frame(&mut player);
        assert_eq!(image.dimensions(), (64, 32));
        let pixel = image.get_pixel(0, 0).0;
        assert!(pixel[0] < 10 && pixel[1] < 10 && pixel[2] > 240 && pixel[3] == 255, "非 BGRA 红色：{pixel:?}");
        let paused_at = player.position();
        thread::sleep(Duration::from_millis(50));
        assert_eq!(player.position(), paused_at);
        assert!(player.tick().is_none(), "暂停时不应继续消耗视频帧");
        player.seek(0.2);
        assert!(player.is_paused());
        assert_eq!(player.position(), 0.2);
        wait_for_frame(&mut player);
        player.step(1);
        assert!((player.position() - (0.2 + 1.0 / 30.0)).abs() < 1e-9);
        wait_for_frame(&mut player);
        player.set_volume(f32::NAN);
        assert_eq!(player.volume, 0.0);
        player.set_paused(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !player.ended {
            player.tick();
            assert!(player.error.is_none(), "{:?}", player.error);
            assert!(Instant::now() < deadline, "未知时长视频未正常结束");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(player.position() > 0.7, "未知时长不应退回零");
        player.toggle();
        assert!(!player.ended && !player.is_paused());
        wait_for_frame(&mut player);
        // 此时暂停可填满 bounded queue；seek/drop 必须解除它，并回收所有进程。
        player.set_paused(true);
        thread::sleep(Duration::from_millis(100));
        let before = Instant::now();
        player.seek(0.1);
        assert!(player.error.is_none(), "{:?}", player.error);
        drop(player);
        assert!(before.elapsed() < Duration::from_secs(5), "seek/drop 没有及时退出");
    }

    #[::core::prelude::v1::test]
    #[ignore = "需要真实 FFmpeg：cargo test ... speed_probe -- --ignored"]
    fn real_ffmpeg_speed_probe() {
        let Some(ffmpeg) = installed_ffmpeg() else { return };
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("speed.mkv");
        let output = command(&ffmpeg).args(["-nostdin", "-hide_banner", "-loglevel", "error",
            "-f", "lavfi", "-i", "color=c=red:s=64x32:r=30:d=3",
            "-an", "-c:v", "ffv1"]).arg(&source).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

        let mut player = Player::open(&source, video_info(Some(3000))).unwrap();
        thread::sleep(Duration::from_millis(300));
        let start = player.position();
        thread::sleep(Duration::from_millis(400));
        let normal = player.position() - start;
        assert!((normal - 0.4).abs() < 0.15, "1x 只推进了 {normal}s");

        // 切倍速的那一下不能跳：老是按新倍速重算已经走过的时间就会往前蹦。
        let before = player.position();
        player.set_speed(2.0);
        assert!((player.speed() - 2.0).abs() < 1e-6);
        assert!((player.position() - before).abs() < 0.05, "切倍速瞬间位置跳了");
        thread::sleep(Duration::from_millis(400));
        let fast = player.position() - before;
        assert!((fast - 0.8).abs() < 0.2, "2x 只推进了 {fast}s");

        player.set_speed(0.5);
        let slow_from = player.position();
        thread::sleep(Duration::from_millis(400));
        let slow = player.position() - slow_from;
        assert!((slow - 0.2).abs() < 0.12, "0.5x 推进了 {slow}s");

        // 越界值要夹住，别让时钟倒流 / 疯转。
        player.set_speed(99.0);
        assert!((player.speed() - 4.0).abs() < 1e-6);
        player.set_speed(f32::NAN);
        assert!((player.speed() - 1.0).abs() < 1e-6);

        // seek 会换一只 sink，倍速不能丢。
        player.set_speed(1.5);
        player.seek(0.5);
        assert!((player.speed() - 1.5).abs() < 1e-6, "seek 后倍速被重置了");
        assert!(player.error.is_none(), "{:?}", player.error);
        eprintln!("speed probe ok: 1x={normal:.3}s 2x={fast:.3}s 0.5x={slow:.3}s");
    }

    #[::core::prelude::v1::test]
    fn real_ffmpeg_errors_are_visible_instead_of_ending_silently() {
        let Some(_) = installed_ffmpeg() else { return };
        let directory = tempfile::tempdir().unwrap();
        let mut player = Player::open(&directory.path().join("missing-video.mkv"), video_info(Some(1000))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while player.error.is_none() {
            player.tick();
            assert!(Instant::now() < deadline, "FFmpeg 失败没有传递给 UI");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(player.error.as_deref().unwrap().contains("FFmpeg"));
        assert!(player.is_paused());
        assert!(!player.ended);
    }
}
