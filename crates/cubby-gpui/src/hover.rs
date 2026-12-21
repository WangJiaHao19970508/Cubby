//! 卡片悬停预览：视频就地播放、序列按位置条换帧、音频画波形。
//!
//! 和 egui 的 `ensure_hover_preview` / `ensure_seq_hover` 是一套观感，差别在
//! GPUI 没有每帧回调：这里由 `Root::pump` 每帧 `tick()` 主动收结果。
//! 播放器、波形、序列帧都在后台线程解码，主线程只上传 `RenderImage`。

use std::{cell::Cell, path::PathBuf, rc::Rc, sync::{atomic::AtomicBool, mpsc, Arc}, time::{Duration, Instant}};
use gpui::*;
use image::{AnimationDecoder, ImageDecoder, RgbaImage};
use crate::{player::Player, preview};

type FrameResult = (usize, Result<RgbaImage, String>);

/// 悬停预览里所有动图都压到 360 长边（和视频悬停一致）。内存要小，否则几张卡片
/// 一起悬停就能吃掉几百兆。
const HOVER_EDGE: u32 = 360;
/// 图片序列悬停时的播放帧率。
const HOVER_SEQ_FPS: f32 = 12.0;
/// 音频悬停波形的尺寸：和缩略图那条路同为 **2:1**（`serpent-thumb` 用
/// `max_edge / 2` 算高度）。两边比例一致，悬停换图时波形才不会先大后小。
const HOVER_WAVE: (u32, u32) = (320, 160);

/// 一帧流：后台线程一帧一帧解出来推进管道，主线程按每帧时长取。
///
/// 用**有界**通道（只留几帧）是为了让解码自然跟上播放节奏：几万帧的 GIF 也不会
/// 一次把整条动画读进内存，这就是「外面预览按 GIF 默认帧率播」的实现方式。
struct Stream {
    rx: mpsc::Receiver<(usize, RgbaImage, Duration)>,
    next_at: Instant,
    done: bool,
}

fn downscale(pixels: RgbaImage, edge: u32) -> RgbaImage {
    let (w, h) = pixels.dimensions();
    if w.max(h) <= edge { return pixels; }
    let k = edge as f32 / w.max(h) as f32;
    image::imageops::thumbnail(&pixels, ((w as f32 * k) as u32).max(1), ((h as f32 * k) as u32).max(1))
}

/// GIF：解出来的帧已是合成好的整帧（RGBA），这里翻成 BGRA、缩小、连时长一起送出。
fn gif_stream(path: PathBuf) -> mpsc::Receiver<(usize, RgbaImage, Duration)> {
    let (tx, rx) = mpsc::sync_channel(4);
    std::thread::spawn(move || {
        let Ok(file) = std::fs::File::open(&path) else { return };
        let Ok(mut decoder) = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file)) else { return };
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        limits.max_alloc = Some(512 * 1024 * 1024);
        if decoder.set_limits(limits).is_err() { return; }
        for frame in decoder.into_frames() {
            let Ok(frame) = frame else { return };
            let (n, d) = frame.delay().numer_denom_ms();
            // 单帧最长压到 2 秒：有些 GIF 写了个夸张的间隔，会显得像卡死。
            let delay = Duration::from_secs_f64(if d == 0 { 0.1 } else { (n as f64 / d as f64 / 1000.0).clamp(0.02, 2.0) });
            let mut pixels = frame.into_buffer();
            for pixel in pixels.pixels_mut() { pixel.0.swap(0, 2); }
            if tx.send((usize::MAX, downscale(pixels, HOVER_EDGE), delay)).is_err() { return; }
        }
    });
    rx
}

/// 图片序列：从 `from` 开始按顺序逐帧解、固定 12fps 送出。
fn sequence_stream(files: Vec<PathBuf>, from: usize) -> mpsc::Receiver<(usize, RgbaImage, Duration)> {
    let (tx, rx) = mpsc::sync_channel(3);
    std::thread::spawn(move || {
        let cancel = AtomicBool::new(false);
        for (offset, path) in files.iter().skip(from).enumerate() {
            let Ok(clip) = preview::decode(path, &cancel) else { return };
            let Some(first) = clip.frames.into_iter().next() else { return };
            let delay = Duration::from_secs_f32(1.0 / HOVER_SEQ_FPS);
            if tx.send((from + offset, downscale(first, HOVER_EDGE), delay)).is_err() { return; }
        }
    });
    rx
}

/// 悬停中的那一格卡片。换卡片时整个丢掉（Player 的 Drop 会 kill ffmpeg）。
pub struct HoverPreview {
    pub path: PathBuf,
    player: Option<Player>,
    frame: Option<Arc<RenderImage>>,
    /// 序列的全部帧与当前帧号；普通视频 / 音频为空。
    files: Vec<PathBuf>,
    index: usize,
    rx: Option<mpsc::Receiver<FrameResult>>,
    /// GIF / 图片序列的播放流（动图才会用到）。
    stream: Option<Stream>,
    /// 指针在序列卡片上扫过时，等指针停一下再跳帧，别每移动一像素就重开解码。
    pending_index: Option<(usize, Instant)>,
    /// 图坑的窗口坐标（prepaint 量到），位置条拖动按它换算比例。
    pub bounds: Rc<Cell<Bounds<Pixels>>>,
    pub error: Option<String>,
    pending_seek: Option<(f64, std::time::Instant)>,
    resume_after_seek: bool,
    committed_seek: Option<f64>,
    /// 调色 LUT：不解码、不播放，只是「指针左边原图、右边效果」。
    /// 分界线位置（0..1），跟着指针 x 走。
    lut: Option<f32>,
    /// 音频波形里**已播放**的那一段（同一条波形的蓝色版本）。
    /// 卡片上按进度宽度裁一段盖在白波形上，就是「左边蓝、右边白」。
    blue: Option<Arc<RenderImage>>,
    /// 波形解码：白 / 蓝两张一起回来，和 GIF / 序列的逐帧流分开走。
    wave_rx: Option<mpsc::Receiver<Result<(RgbaImage, RgbaImage), String>>>,
}

/// 把波形图拆成两张：未播放（白条）与已播放（同一条换成蓝色）。
///
/// 两张图的尺寸与摆放完全一致，卡片上只需按进度宽度裁第二张盖在第一张上，
/// 不用每帧重新生成图片。底色和中线保持原样 —— 只按亮度挑出波形条，
/// 否则整块背景会跟着染蓝。
pub fn wave_frames(pixels: RgbaImage) -> (RgbaImage, RgbaImage) {
    let mut white = pixels.clone();
    let mut blue = pixels;
    for pixel in white.pixels_mut() {
        // GPUI 的 `RenderImage` 按 BGRA 解释，这里顺手换好，省得再走一遍拷贝。
        pixel.0.swap(0, 2);
    }
    for pixel in blue.pixels_mut() {
        // 波形条接近纯白（236），中线 44、底色 22：96 这条线分得很干净。
        if pixel.0[0] > 96 {
            pixel.0 = [0x4a, 0x9e, 0xff, pixel.0[3]];
        }
        pixel.0.swap(0, 2);
    }
    (white, blue)
}

impl HoverPreview {
    fn blank(path: PathBuf) -> Self {
        Self {
            path, player: None, frame: None, files: Vec::new(), index: 0,
            rx: None, stream: None, pending_index: None,
            bounds: Rc::new(Cell::new(Bounds::new(point(px(0.), px(0.)), size(px(0.), px(0.))))),
            error: None, pending_seek: None, resume_after_seek: false, committed_seek: None,
            lut: None, blue: None, wave_rx: None,
        }
    }
    /// 调色 LUT：没有解码任务，分界线先放在正中，等指针移动再跟手。
    pub fn lut(path: PathBuf) -> Self {
        let mut hover = Self::blank(path);
        hover.lut = Some(0.5);
        hover
    }
    pub fn is_lut(&self) -> bool { self.lut.is_some() }
    /// 分界线的位置（0..1），只在 LUT 悬停时有意义。
    pub fn split(&self) -> f32 { self.lut.unwrap_or(0.5) }
    /// 视频：360 长边 / 15fps / 静音。
    pub fn video(path: PathBuf) -> Self {
        let mut hover = Self::blank(path.clone());
        match Player::open_with(&path, 360, 15.0) {
            Ok(player) => hover.player = Some(player),
            Err(error) => hover.error = Some(error),
        }
        hover
    }
    /// 序列：从第一帧开始**按 12fps 播**（以前只显示中间那一帧，看着像卡住）。
    pub fn sequence(path: PathBuf, files: Vec<PathBuf>) -> Self {
        let mut hover = Self::blank(path);
        hover.files = files.clone();
        hover.stream = Some(Stream { rx: sequence_stream(files, 0), next_at: Instant::now(), done: false });
        hover
    }
    /// GIF：按它自己每帧的时长播（GIF 的默认帧率），与查看器里的帧率设置互不影响。
    pub fn gif(path: PathBuf) -> Self {
        let mut hover = Self::blank(path.clone());
        hover.stream = Some(Stream { rx: gif_stream(path), next_at: Instant::now(), done: false });
        hover
    }
    /// 音频：生成波形图铺在图坑里，同时留一张蓝色的给「已播放」那一段用。
    ///
    /// 尺寸必须和缩略图那条路一致（`serpent-thumb` 用 `max_edge / 2`，也就是 2:1）。
    /// 以前这里写的是 320×64（5:1），`Contain` 进同一个图坑时只占中间一条，
    /// 一悬停波形就比静态缩略图矮一截，看着像「先大后小」（用户 2026-12-09）。
    pub fn audio(path: PathBuf) -> Self {
        let mut hover = Self::blank(path.clone());
        match Player::open_with(&path, 360, 15.) { Ok(player)=>hover.player=Some(player), Err(error)=>hover.error=Some(error) }
        let (tx, rx) = mpsc::channel();
        hover.wave_rx = Some(rx);
        std::thread::spawn(move || {
            let result = serpent_media::waveform::waveform_image(&path, HOVER_WAVE.0, HOVER_WAVE.1)
                .map(|image| wave_frames(image.into_rgba8()))
                .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
        hover
    }
    /// 从第 `index` 帧重新起一条播放流（拖位置条 / 指针扫过时用）。
    /// 旧流直接丢掉：它的接收端一析构，后台线程下一次 `send` 就失败退出。
    fn restart(&mut self, index: usize) {
        if self.files.is_empty() { return; }
        let index = index.min(self.files.len() - 1);
        self.index = index;
        self.stream = Some(Stream { rx: sequence_stream(self.files.clone(), index), next_at: Instant::now(), done: false });
    }
    /// 位置条按下 / 拖动：按 x 换算帧号，马上改数字，解码完再换画面。
    pub fn scrub(&mut self, x: Pixels) {
        let bounds = self.bounds.get();
        // 刚建好的预览还没画过一帧，图坑 bounds 还是 0×0：拿它当分母会把比例
        // 顶到 1.0（一碰就跳到片尾）。等量到了再算。
        let width = f32::from(bounds.size.width);
        if width < 1.0 { return; }
        let ratio = (f32::from(x - bounds.origin.x) / width).clamp(0., 1.);
        // LUT 没有帧号可换：同一个比例直接当「原图占多宽」。
        if let Some(split) = &mut self.lut { *split = ratio; return; }
        if let Some(player)=&mut self.player {
            if player.duration>0. {self.resume_after_seek |= !player.is_paused();player.set_paused(true);self.pending_seek=Some((ratio as f64*player.duration,std::time::Instant::now()));}
            return;
        }
        if self.files.len()<2 {return;}
        let index = (ratio * (self.files.len() - 1) as f32).round() as usize;
        if index != self.index { self.restart(index); }
    }
    pub fn frame(&self) -> Option<Arc<RenderImage>> { self.frame.clone() }
    /// 已播放那一段的蓝色波形；没有音频预览时为 None。
    pub fn blue_frame(&self) -> Option<Arc<RenderImage>> { self.blue.clone() }
    pub fn set_volume(&mut self, volume:f32) {if let Some(player)=&mut self.player{player.set_volume(volume);}}

    // ------------------------------------------------------------ 悬停移动调播放位置
    //
    // 位置条只有 14px 高，想拖准很费劲。用户要的分工是：**指针在画面上移一下就调进度**，
    // 左键留给整张卡片（按住是把文件拖出去）。所以这里不碰按键状态，只按 x 换算比例。

    /// 预览里是否有「播放位置」可调：视频 / 音频有播放位置，图片序列有帧号。
    ///
    /// 音频以前被 `has_video` 挡在外面，波形只能看不能拖；用户 2026-12-09 要
    /// 「左右滑动进度」，这里放开成「有播放器且有已知时长」即可。
    pub fn has_seek(&self) -> bool {
        self.player.as_ref().is_some_and(|p| p.duration > 0.) || self.files.len() >= 2
    }
    /// 指针在画面上横move：直接按 x 换算播放位置（视频）/ 帧号（序列）。
    ///
    /// 不暂停、不重启解码：只把目标位置塞进 `pending_seek`、目标帧塞进
    /// `pending_index`，`tick` 里等指针停住 80ms 再真跳 —— 每移动一像素就拉一次
    /// 解码会把这个文件拖到卡死。数字走 `progress()`，所以比画面先跟手。
    /// 按「卡片内比例」定播放位置 / 帧号。
    ///
    /// 拖动经过卡片时用**卡片矩形**算比例（调用方给），不依赖图坑有没有画过：
    /// 刚建好的预览 `bounds` 还是 0×0，拿它当分母会把进度一路顶到片尾
    /// （用户 2026-11-24：拖拽划过视频时进度直接满格）。
    pub fn scrub_ratio(&mut self, ratio: f32) {
        if !self.has_seek() { return; }
        let ratio = ratio.clamp(0., 1.);
        if let Some(player) = &self.player {
            let duration = player.duration;
            if duration <= 0. { return; }
            self.pending_seek = Some((ratio as f64 * duration, std::time::Instant::now()));
            return;
        }
        if self.files.len() < 2 { return; }
        let index = (ratio * (self.files.len() - 1) as f32).round() as usize;
        if index != self.index {
            self.index = index;
            self.pending_index = Some((index, Instant::now()));
        }
    }
    #[cfg(debug_assertions)]
    pub fn probe(&self)->serde_json::Value {let b=self.bounds.get();serde_json::json!({"path":self.path,"bar":[f32::from(b.left()),f32::from(b.top()),f32::from(b.size.width),f32::from(b.size.height)],"progress":self.progress(),"committed_seek":self.committed_seek,"player":self.player.as_ref().map(|p|p.probe()),"frame":self.frame.as_ref().and_then(|f|f.as_bytes(0)).map(|bytes|blake3::hash(bytes).to_hex().to_string())})}
    /// 序列位置条：`(比例, 帧号文案)`；视频 / 音频返回 None。
    pub fn progress(&self) -> Option<(f32, String)> {
        if let Some(p)=&self.player { if p.duration>0. {let position=self.pending_seek.map(|v|v.0).unwrap_or_else(||p.position());return Some(((position/p.duration)as f32,format!("{} / {}",crate::player::format_time(position),crate::player::format_time(p.duration))));} }
        if self.files.len() < 2 { return None; }
        let total = self.files.len();
        Some((
            self.index as f32 / (total - 1) as f32,
            format!("{} / {}", self.index + 1, total),
        ))
    }
    fn set_frame(&mut self, pixels: RgbaImage, cx: &mut App) {
        if let Some(old) = self.frame.take() {
            cx.defer(move |cx| cx.drop_image(old, None));
        }
        self.frame = Some(Arc::new(RenderImage::new(
            smallvec::smallvec![image::Frame::new(pixels)]
        )));
    }
    /// 每帧调一次；返回 true 表示还得继续重绘。
    pub fn tick(&mut self, cx: &mut App) -> bool {
        let mut changed = self.pending_seek.is_some();
        if let Some(player) = &mut self.player {
            if let Some((position,at))=self.pending_seek {if at.elapsed().as_millis()>=80 {player.seek(position);self.committed_seek=Some(position);self.pending_seek=None;}}
            // 悬停调进度不再暂停播放，这里只在用户自己点过暂停时才需要恢复。
            if self.pending_seek.is_none() && self.resume_after_seek {player.set_paused(false);self.resume_after_seek=false;}
            let running = !player.is_paused() && !player.ended;
            if let Some(pixels) = player.tick() {
                self.set_frame(pixels, cx);
                changed = true;
            }
            changed |= running;
        }
        if self.rx.is_some() || self.wave_rx.is_some() {
            // 有在途解码：让窗口持续重绘，结果回来这一帧就能画上去。
            changed = true;
        }
        // 波形（白 + 蓝）比逐帧流简单：一次回来两张，之后不再更新。
        if let Some(rx) = &self.wave_rx {
            match rx.try_recv() {
                Ok(Ok((white, blue))) => {
                    self.set_frame(white, cx);
                    self.blue = Some(Arc::new(RenderImage::new(
                        smallvec::smallvec![image::Frame::new(blue)]
                    )));
                    self.wave_rx = None;
                }
                Ok(Err(error)) => { self.error = Some(error); self.wave_rx = None; }
                Err(mpsc::TryRecvError::Disconnected) => { self.wave_rx = None; }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok((_index, Ok(pixels))) => {
                    self.set_frame(pixels, cx);
                    self.rx = None;
                    changed = true;
                }
                Ok((_, Err(error))) => {
                    self.error = Some(error);
                    self.rx = None;
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => { self.rx = None; }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        // 指针扫过序列卡片：停住 120ms 才真跳帧，免得每移动一像素就重开一条解码流。
        if let Some((_, at)) = self.pending_index {
            if at.elapsed().as_millis() >= 120 {
                let index = self.pending_index.map(|(index, _)| index).unwrap_or(self.index);
                self.pending_index = None;
                self.restart(index);
                changed = true;
            } else {
                changed = true;
            }
        }
        // GIF / 序列：一帧一帧往外取，按每帧时长显示。
        let mut animating = false;
        if let Some(mut stream) = self.stream.take() {
            if !stream.done {
                animating = true;
                if Instant::now() >= stream.next_at {
                    match stream.rx.try_recv() {
                        Ok((index, pixels, delay)) => {
                            if index != usize::MAX && index != self.index { self.index = index; }
                            self.set_frame(pixels, cx);
                            stream.next_at = Instant::now() + delay;
                        }
                        // 解码还没跟上：过几毫秒再看，别把这一帧的空转算成卡顿。
                        Err(mpsc::TryRecvError::Empty) => {
                            stream.next_at = Instant::now() + Duration::from_millis(6);
                        }
                        Err(mpsc::TryRecvError::Disconnected) => { stream.done = true; animating = false; }
                    }
                }
            }
            self.stream = Some(stream);
        }
        changed || animating
    }
    /// 关掉悬停时把上传过的纹理还给 GPUI。
    pub fn release(&mut self, cx: &mut App) {
        if let Some(image) = self.frame.take() {
            cx.defer(move |cx| cx.drop_image(image, None));
        }
        // 蓝色波形是第二张独立纹理，同样要归还，否则换一圈卡片就漏一圈。
        if let Some(image) = self.blue.take() {
            cx.defer(move |cx| cx.drop_image(image, None));
        }
        self.wave_rx = None;
        // 丢掉播放流的接收端：后台线程下一次 send 就失败退出，不会继续解码。
        self.stream = None;
        self.pending_index = None;
        // **先把 FFmpeg 杀掉再让它析构**：`Player::Drop` 要 kill + wait + join，
        // 进程还活着、管道还开着的时候可能等很久（悬停的是大视频时尤其明显），
        // 而这一段跑在界面线程上 —— 用户拖着大视频一动，界面就「卡到只能结束进程」
        // （2026-11-24）。kill 之后 `wait` 立即返回、读取线程随即读到 EOF。
        if let Some(player) = &mut self.player {
            player.abort();
        }
    }
}

/// 判断一张卡片该用哪种悬停预览（序列优先于扩展名判断）。
pub fn kind_of(entry: &crate::backend::Entry) -> Option<u8> {
    if entry.sequence.is_some() { return Some(2); }
    if entry.dir { return None; }
    // GIF：动图，悬停里按它自己的每帧时长播（外面看到的节奏就是它原本的帧率）。
    if entry.name.rsplit('.').next().is_some_and(|ext| ext.eq_ignore_ascii_case("gif")) { return Some(4); }
    match entry.kind {
        serpent_core::MediaKind::Video => Some(0),
        serpent_core::MediaKind::Audio => Some(1),
        // 调色 LUT：指针拉一条竖线，左边原图、右边套完 LUT 的效果（egui 同款）。
        serpent_core::MediaKind::Lut => Some(3),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[core::prelude::v1::test]
    fn kind_prefers_sequence() {
        let entries: Vec<crate::backend::Entry> = ["a_0001.png", "a_0002.png", "a_0003.png"]
            .iter().map(|name| crate::backend::Entry {
                path: PathBuf::from(name), name: (*name).into(),
                dir: false, size: 1, modified: 0,
                kind: serpent_core::media::detect_media_type(name), sequence: None,
            }).collect();
        let folded = crate::sequence::collapse(entries, 3);
        let sequence = folded.iter().find(|e| e.is_sequence()).expect("应折成序列");
        assert_eq!(kind_of(sequence), Some(2));
        let video = crate::backend::Entry {
            path: PathBuf::from("clip.mp4"), name: "clip.mp4".into(),
            dir: false, size: 1, modified: 0,
            kind: serpent_core::media::MediaKind::Video, sequence: None,
        };
        assert_eq!(kind_of(&video), Some(0));
    }
    /// 蓝色只换波形条：底色与中线保持原样，否则整块背景会被染亮。
    #[core::prelude::v1::test]
    fn wave_frames_recolor_only_the_bars() {
        let mut pixels = RgbaImage::from_pixel(4, 3, image::Rgba([22, 24, 28, 255]));
        pixels.put_pixel(0, 0, image::Rgba([236, 239, 243, 255]));
        pixels.put_pixel(1, 0, image::Rgba([44, 48, 56, 255])); // 中线
        let (white, blue) = wave_frames(pixels);
        // 两张都按 BGRA 存：白条反成 [243,239,236]。
        assert_eq!(white.get_pixel(0, 0).0[..3], [243, 239, 236]);
        // 已播放：波形条换成 0x4a9eff（BGRA 排列）。
        assert_eq!(blue.get_pixel(0, 0).0[..3], [0xff, 0x9e, 0x4a]);
        assert_eq!(blue.get_pixel(1, 0).0[..3], [56, 48, 44]);
        assert_eq!(blue.get_pixel(2, 0).0[..3], [28, 24, 22]);
    }
}
