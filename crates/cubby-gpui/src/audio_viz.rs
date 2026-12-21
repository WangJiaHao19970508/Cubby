//! 查看器里的音频可视化。
//!
//! 整条 PCM 在后台用 ffmpeg 解一次（16 kHz 单声道），之后每帧只按播放位置取
//! 一小段做 FFT / 取样，画到一张浮点画布上再上传成 `RenderImage`。
//!
//! 画布按视口尺寸重建，但长边封顶 —— 4K 屏上不至于每帧搬几十 MB 像素；
//! 反正 `img` 元素会把它拉回视口大小。
//!
//! 四种看法：
//! - **波形**：整条音频的包络，已播放蓝、未播放灰（和卡片悬停那条同一套数据）；
//! - **频谱**：播放位置附近的 FFT，按对数频率分 48 条，镜像对称；
//! - **环形**：同一份频谱绕成一圈放射条；
//! - **沙粒**：克拉尼（Chladni）图形 —— 几万个粒子被「板子振动」推到节线附近，
//!   声音越大抖得越厉害，静下来就落成图样。
//!
//! 示波器那条做过又删了（用户 2026-12-09：「去掉示波，效果不好」）。

use std::{path::PathBuf, sync::{mpsc, Arc}};

use gpui::{App, RenderImage};
use image::RgbaImage;

/// 可视化用的采样率：16 kHz 单声道，5 分钟的歌约 9.6 MB 内存。
pub const VIZ_RATE: u32 = 16_000;
/// 只解前 30 分钟：超长音频整条读进内存不划算。
const MAX_SECONDS: f64 = 1800.0;
/// FFT 窗口：1024 个样本 @16 kHz ≈ 64 ms。
const FFT: usize = 1024;
/// 频谱柱 / 环形用多少条。
const BANDS: usize = 48;
/// 沙粒数量。
const GRAINS: usize = 30000;
/// 沙粒场叠加几组模态。
///
/// 试过 5 组：真实音乐下节线互相切割，图形碎成一截一截的弧（2026-12-09 实测截图）。
/// 3 组是「图形完整」和「随音乐变化」之间最好的折中。
const SAND_MODES: usize = 3;

/// 可视化样式。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Mode {
    /// 整条波形，已播放蓝 / 未播放灰。
    #[default]
    Wave,
    /// 对数频谱柱。
    Bars,
    /// 环形频谱。
    Ring,
    /// 克拉尼沙粒。
    Sand,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Wave, Mode::Bars, Mode::Ring, Mode::Sand];

    pub fn label(self) -> &'static str {
        match self {
            Mode::Wave => "波形",
            Mode::Bars => "频谱",
            Mode::Ring => "环形",
            Mode::Sand => "沙粒",
        }
    }

    pub fn next(self) -> Mode {
        let index = Mode::ALL.iter().position(|m| *m == self).unwrap_or(0);
        Mode::ALL[(index + 1) % Mode::ALL.len()]
    }
}

// ---------------------------------------------------------------- 画布

/// 浮点画布：叠加用「加法 + 封顶」，沙粒那种成千上万个点的累积才不会被截断。
struct Canvas {
    w: usize,
    h: usize,
    px: Vec<f32>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        Self { w, h, px: vec![0.0; w * h * 3] }
    }

    fn clear(&mut self, bg: [f32; 3]) {
        for chunk in self.px.chunks_exact_mut(3) {
            chunk[0] = bg[0];
            chunk[1] = bg[1];
            chunk[2] = bg[2];
        }
    }

    #[inline]
    fn add(&mut self, x: i32, y: i32, color: [f32; 3], amount: f32) {
        if x < 0 || y < 0 || x as usize >= self.w || y as usize >= self.h { return; }
        let at = (y as usize * self.w + x as usize) * 3;
        self.px[at] = (self.px[at] + color[0] * amount).min(1.0);
        self.px[at + 1] = (self.px[at + 1] + color[1] * amount).min(1.0);
        self.px[at + 2] = (self.px[at + 2] + color[2] * amount).min(1.0);
    }

    /// 一条竖线（`y0..=y1`），频谱柱和波形都用它。
    fn vline(&mut self, x: usize, y0: usize, y1: usize, color: [f32; 3], amount: f32) {
        if x >= self.w { return; }
        for y in y0.min(self.h)..=y1.min(self.h.saturating_sub(1)) {
            self.add(x as i32, y as i32, color, amount);
        }
    }

    /// 粗细 `thick` 的线段（Bresenham + 方形笔刷）。
    fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: [f32; 3], amount: f32, thick: i32) {
        let dx = x1 - x0;
        let dy = y1 - y0;
        let steps = dx.abs().max(dy.abs()).ceil().max(1.0) as i32;
        for step in 0..=steps {
            let t = step as f32 / steps as f32;
            let x = x0 + dx * t;
            let y = y0 + dy * t;
            for oy in 0..thick.max(1) {
                for ox in 0..thick.max(1) {
                    self.add(x.round() as i32 + ox, y.round() as i32 + oy, color, amount);
                }
            }
        }
    }

    /// 上传成 `RenderImage`（GPUI 按 BGRA 解释，这里顺手换好）。
    fn to_image(&self) -> RgbaImage {
        let mut out = RgbaImage::new(self.w as u32, self.h as u32);
        for (index, chunk) in self.px.chunks_exact(3).enumerate() {
            let x = (index % self.w) as u32;
            let y = (index / self.w) as u32;
            out.put_pixel(x, y, image::Rgba([
                (chunk[2] * 255.0) as u8,
                (chunk[1] * 255.0) as u8,
                (chunk[0] * 255.0) as u8,
                255,
            ]));
        }
        out
    }
}

// ---------------------------------------------------------------- FFT

/// 原地基 2 FFT（Cooley–Tukey）。长度必须是 2 的幂。
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two());
    // 位反转重排。
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let angle = -2.0 * std::f32::consts::PI / len as f32;
        let (wr, wi) = (angle.cos(), angle.sin());
        let half = len / 2;
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in 0..half {
                let (ur, ui) = (re[start + k], im[start + k]);
                let (vr, vi) = (re[start + k + half], im[start + k + half]);
                let (tr, ti) = (vr * cr - vi * ci, vr * ci + vi * cr);
                re[start + k] = ur + tr;
                im[start + k] = ui + ti;
                re[start + k + half] = ur - tr;
                im[start + k + half] = ui - ti;
                let next = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = next;
            }
        }
        len <<= 1;
    }
}

/// 把一段样本压成 `BANDS` 条对数频谱（0..1），返回这一段的响度（0..1）。
///
/// 频带从 40 Hz 铺到奈奎斯特频率：低频每条只占几十赫兹，高频一条几百赫兹，
/// 听感上才是均匀的（线性分频会让所有柱子挤在左边一小块）。
fn analyse(samples: &[i16], start: usize, bands: &mut [f32]) -> f32 {
    bands.iter_mut().for_each(|b| *b = 0.0);
    if samples.is_empty() { return 0.0; }
    let start = start.min(samples.len().saturating_sub(1));
    let mut re = vec![0.0f32; FFT];
    let mut im = vec![0.0f32; FFT];
    let mut square = 0.0f32;
    for i in 0..FFT {
        let sample = samples.get(start + i).copied().unwrap_or(0) as f32 / 32768.0;
        square += sample * sample;
        // 汉宁窗：不做窗的话，频谱会被截断处的跳变染成一片噪声底。
        let window = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (FFT - 1) as f32).cos();
        re[i] = sample * window;
    }
    fft(&mut re, &mut im);
    let level = (square / FFT as f32).sqrt().clamp(0.0, 1.0);

    let nyquist = VIZ_RATE as f32 / 2.0;
    let low = 40.0f32;
    let bin_hz = VIZ_RATE as f32 / FFT as f32;
    let count = bands.len();
    for (index, band) in bands.iter_mut().enumerate() {
        let from = low * (nyquist / low).powf(index as f32 / count as f32);
        let to = low * (nyquist / low).powf((index + 1) as f32 / count as f32);
        let from_bin = ((from / bin_hz) as usize).max(1);
        let to_bin = ((to / bin_hz).ceil() as usize).max(from_bin + 1).min(FFT / 2);
        let mut peak = 0.0f32;
        for bin in from_bin..to_bin {
            let magnitude = (re[bin] * re[bin] + im[bin] * im[bin]).sqrt();
            peak = peak.max(magnitude);
        }
        // 归一化：满幅正弦在汉宁窗下大约是 FFT/4。
        let value = (peak / (FFT as f32 / 8.0)).max(1e-6);
        // 用**分贝**而不是线性幅度：线性映射下只有低频那几根柱子有高度，
        // 高频段全趴着（实测截图里右半边一条线都没有）。-54 dB 起算。
        let db = 20.0 * value.log10();
        *band = ((db + 54.0) / 54.0).clamp(0.0, 1.0);
    }
    level
}

// ---------------------------------------------------------------- 沙粒

/// 克拉尼沙粒：粒子被板子的驻波推到节线（`f = 0` 的地方）附近。
struct Sand {
    /// 粒子位置，归一化到 `[0, 1]²`。
    points: Vec<[f32; 2]>,
    /// 伪随机数状态（xorshift，够用且不引入依赖）。
    seed: u64,
}

/// xorshift64*：状态放在外面，推进时不用借 `self`（粒子数组正被可变借用）。
fn next_random(seed: &mut u64) -> f32 {
    let mut x = *seed;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *seed = x;
    ((x >> 11) as f32) / ((1u64 << 53) as f32)
}

impl Sand {
    fn new(count: usize) -> Self {
        let mut sand = Self { points: Vec::with_capacity(count), seed: 0x9E37_79B9_7F4A_7C15 };
        for _ in 0..count {
            let x = next_random(&mut sand.seed);
            let y = next_random(&mut sand.seed);
            sand.points.push([x, y]);
        }
        sand
    }

    /// 由当前频谱挑 `SAND_MODES` 组 `(n, m, 权重)`：把频带均分成几段，每段取最强的一条。
    ///
    /// 段数越多图形越细碎（参考图里那种「同心环 + 放射线」就是多组模态叠出来的）；
    /// 但每组都必须有能量，权重太小的组会被归一化吃掉。
    fn modes(bands: &[f32]) -> [(f32, f32, f32); SAND_MODES] {
        let span = (bands.len() / SAND_MODES).max(1);
        let mut out = [(1.0f32, 2.0f32, 0.0f32); SAND_MODES];
        for (group, slot) in out.iter_mut().enumerate() {
            let slice = &bands[(group * span).min(bands.len())..((group + 1) * span).min(bands.len())];
            let (peak_index, peak) = slice
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                .map(|(index, value)| (index, *value))
                .unwrap_or((0, 0.0));
            // 条号 → 模态数：n 决定横向波数，m 决定纵向。
            // 取值不能太小：n/m 只有 1~2 时整块板子上就一两条节线，粒子全挤在那
            // 两条线上，其余大片空白（2026-12-09 实测）。落在 3..=10 图形才够密。
            // 两个还不能相等（相等的话图形退化成方格）。
            let seed = group * 7 + peak_index;
            let n = 3.0 + (seed % 8) as f32;
            let mut m = 3.0 + ((seed / 8) % 8) as f32;
            if (m - n).abs() < 0.5 { m = if n >= 10.0 { 3.0 } else { n + 1.0 }; }
            *slot = (n, m, peak.max(0.05));
        }
        // 全静音时给一组固定的模态，至少有一幅图样可看。
        if out.iter().all(|m| m.2 <= 0.06) {
            return [(1.0, 2.0, 1.0), (2.0, 3.0, 0.8), (3.0, 5.0, 0.6)];
        }
        out
    }

    /// 推进一帧：`level` 越大抖得越凶，静下来就顺着梯度落到节线上。
    fn step(&mut self, modes: &[(f32, f32, f32); SAND_MODES], level: f32) {
        let total: f32 = modes.iter().map(|m| m.2).sum::<f32>().max(1e-4);
        // 抖动不能太小：粒子会挤成一条 1px 的细线，看着像矢量图而不是沙。
        let jitter = 0.006 + level * 0.03;
        let pull = 0.03;
        let pi = std::f32::consts::PI;
        let mut seed = self.seed;
        for point in self.points.iter_mut() {
            let (x, y) = (point[0], point[1]);
            let (mut f, mut gx, mut gy) = (0.0f32, 0.0f32, 0.0f32);
            for (n, m, weight) in modes.iter() {
                let w = weight / total;
                let (nx, mx, my, ny) = (
                    (n * pi * x).cos(), (m * pi * x).cos(),
                    (m * pi * y).cos(), (n * pi * y).cos(),
                );
                let (snx, smx, smy, sny) = (
                    (n * pi * x).sin(), (m * pi * x).sin(),
                    (m * pi * y).sin(), (n * pi * y).sin(),
                );
                f += w * (nx * my + mx * ny);
                gx += w * (-n * pi * snx * my - m * pi * smx * ny);
                gy += w * (-m * pi * nx * smy - n * pi * mx * sny);
            }
            // 沿 f² 的负梯度走：f = 0 就是节线，粒子往那里堆。
            let k = pull / (1.0 + gx * gx + gy * gy).sqrt();
            let nx = x - f * gx * k + (next_random(&mut seed) - 0.5) * jitter;
            let ny = y - f * gy * k + (next_random(&mut seed) - 0.5) * jitter;
            point[0] = nx.clamp(0.0, 1.0);
            point[1] = ny.clamp(0.0, 1.0);
        }
        self.seed = seed;
    }

    fn draw(&self, canvas: &mut Canvas, color: [f32; 3]) {
        let (w, h) = (canvas.w as f32, canvas.h as f32);
        for point in &self.points {
            let x = (point[0] * (w - 1.0)).round() as i32;
            let y = (point[1] * (h - 1.0)).round() as i32;
            // 每粒占 2×2，稀疏处才看得出「沙」而不是噪点；叠多了自然饱和成白。
            canvas.add(x, y, color, 0.9);
            canvas.add(x + 1, y, color, 0.55);
            canvas.add(x, y + 1, color, 0.55);
            canvas.add(x + 1, y + 1, color, 0.3);
        }
    }
}

// ---------------------------------------------------------------- 主体

pub struct AudioViz {
    rx: Option<mpsc::Receiver<Result<Vec<i16>, String>>>,
    samples: Option<Arc<Vec<i16>>>,
    pub mode: Mode,
    frame: Option<Arc<RenderImage>>,
    canvas: Option<Canvas>,
    /// 整条包络（波形样式用），按列缓存；列数变了才重算。
    envelope: Vec<f32>,
    envelope_columns: usize,
    /// 平滑后的频谱：显示值 = max(新值, 旧值 × 衰减)，柱子回落有拖尾。
    bands: Vec<f32>,
    sand: Sand,
    /// 沙粒还要继续动几帧（暂停时把图样落完）。
    settling: u32,
    /// 样式 / 尺寸变了，下一帧必须重画（暂停时也要）。
    dirty: bool,
    /// 上一次画面对应的播放位置（秒）。
    last_position: f64,
    /// 解码失败的原因。
    pub error: Option<String>,
}

impl AudioViz {
    /// 后台解码整条 PCM；解码回来之前 `frame()` 一直是 None。
    pub fn spawn(path: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("audio-viz".into()).spawn(move || {
            let result = serpent_media::waveform::pcm(&path, VIZ_RATE, MAX_SECONDS)
                .map_err(|error| error.to_string());
            let _ = tx.send(result);
        })
        .ok();
        Self {
            rx: Some(rx),
            samples: None,
            mode: Mode::default(),
            frame: None,
            canvas: None,
            envelope: Vec::new(),
            envelope_columns: 0,
            bands: vec![0.0; BANDS],
            sand: Sand::new(GRAINS),
            settling: 0,
            dirty: true,
            last_position: -1.0,
            error: None,
        }
    }

    /// 解码回来了吗（`tick` 里调）。
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.rx else { return false };
        match rx.try_recv() {
            Ok(Ok(samples)) => { self.samples = Some(Arc::new(samples)); self.rx = None; self.dirty = true; true }
            Ok(Err(error)) => { self.error = Some(error); self.rx = None; true }
            Err(mpsc::TryRecvError::Disconnected) => { self.rx = None; false }
            Err(mpsc::TryRecvError::Empty) => false,
        }
    }

    pub fn ready(&self) -> bool { self.samples.is_some() }

    pub fn frame(&self) -> Option<Arc<RenderImage>> { self.frame.clone() }

    pub fn set_mode(&mut self, mode: Mode) {
        if self.mode != mode {
            self.mode = mode;
            self.dirty = true;
            // 换样式时让沙粒重新抖一下，否则从别的样式切过来是一幅静止的旧图。
            if mode == Mode::Sand { self.settling = 90; }
        }
    }

    pub fn cycle(&mut self) { self.set_mode(self.mode.next()); }

    /// 这一帧要不要重画：解码还在跑、样式 / 尺寸变了、沙粒还在落、
    /// 或者播放位置被拖动过（暂停时拖进度条也要跟着换画面）。
    pub fn needs(&self, position: f64) -> bool {
        self.rx.is_some()
            || self.settling > 0
            || self.dirty
            || (position - self.last_position).abs() > 0.02
    }

    /// 画一帧像素（不碰 GPU）。`position` / `duration` 是播放器的秒数，
    /// `area` 是视口尺寸（像素）；样本还没解回来时返回 None。
    pub fn draw(&mut self, position: f64, duration: f64, area: (f32, f32)) -> Option<RgbaImage> {
        let samples = self.samples.clone()?;
        // 长边封顶 960：4K 屏上每帧搬 30 MB 像素太浪费，缩略着画反而更柔和。
        let scale = (960.0 / area.0.max(1.0)).min(540.0 / area.1.max(1.0)).min(1.0);
        let (w, h) = (
            ((area.0 * scale) as usize).clamp(64, 960),
            ((area.1 * scale) as usize).clamp(64, 540),
        );
        let resized = self.canvas.as_ref().map(|c| c.w != w || c.h != h).unwrap_or(true);
        if resized {
            self.canvas = Some(Canvas::new(w, h));
            self.dirty = true;
        }
        // 画布先拿出来用：一边画一边还要改 `self.bands` / `self.sand`，
        // 借着 `self.canvas` 的可变引用会撞借用检查。
        let mut canvas = self.canvas.take().expect("画布刚刚建好");
        let start = ((position.max(0.0) * VIZ_RATE as f64) as usize).min(samples.len().saturating_sub(1));
        let ratio = if duration > 0.0 { (position / duration).clamp(0.0, 1.0) } else { 0.0 };
        canvas.clear([0.075, 0.082, 0.098]);

        match self.mode {
            Mode::Wave => {
                if self.envelope_columns != w {
                    self.envelope = serpent_media::waveform::envelope(&samples, w);
                    self.envelope_columns = w;
                }
                let played = (ratio * w as f64) as usize;
                let center = h as f32 / 2.0;
                let max_half = (h as f32 / 2.0) - 2.0;
                // 先按**整条的最大峰值**归一化，再只压一点点动态：
                // 直接开方会把鼓点压成方块（实测整屏顶满，看不出起伏）。
                let loudest = self.envelope.iter().cloned().fold(0.0f32, f32::max).max(1e-4);
                for (x, peak) in self.envelope.iter().enumerate() {
                    let level = (peak / loudest).clamp(0.0, 1.0).powf(0.6);
                    let half = (level * max_half).max(1.0);
                    let top = (center - half).max(0.0) as usize;
                    let bottom = (center + half).min(h as f32 - 1.0) as usize;
                    let color = if x < played { [0.16, 0.55, 1.0] } else { [0.36, 0.39, 0.44] };
                    canvas.vline(x, top, bottom, color, 1.0);
                }
                // 播放头：一根细白线，已播放 / 未播放的分界就在这里。
                if played < w {
                    canvas.vline(played, 0, h - 1, [0.95, 0.96, 0.98], 1.0);
                }
            }
            Mode::Bars => {
                analyse(&samples, start, &mut self.bands);
                let bar = (w / BANDS).max(2);
                let center = h as f32 / 2.0;
                let max_half = (h as f32 / 2.0) - 6.0;
                for index in 0..BANDS {
                    let value = self.bands[index];
                    let half = (value * max_half).max(1.0);
                    let x0 = index * bar;
                    let tint = index as f32 / BANDS as f32;
                    let color = [0.16 + 0.25 * tint, 0.55 + 0.3 * tint, 1.0];
                    for x in x0..(x0 + bar - 1).min(w) {
                        let top = (center - half).max(0.0) as usize;
                        let bottom = (center + half).min(h as f32 - 1.0) as usize;
                        canvas.vline(x, top, bottom, color, 1.0);
                    }
                }
            }
            Mode::Ring => {
                analyse(&samples, start, &mut self.bands);
                let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
                let base = (w.min(h) as f32 * 0.2).max(8.0);
                let reach = (w.min(h) as f32 * 0.28).max(8.0);
                let count = BANDS * 2;
                for index in 0..count {
                    // 镜像：左半圈和右半圈用同一份频谱，图形才对称。
                    let band = if index < BANDS { index } else { count - 1 - index };
                    let value = self.bands[band];
                    let angle = index as f32 / count as f32 * std::f32::consts::TAU;
                    let (sin, cos) = (angle.sin(), angle.cos());
                    let inner = base;
                    let outer = base + 2.0 + value * reach;
                    let tint = band as f32 / BANDS as f32;
                    let color = [0.16 + 0.3 * tint, 0.55 + 0.3 * tint, 1.0];
                    canvas.line(
                        cx + cos * inner, cy + sin * inner,
                        cx + cos * outer, cy + sin * outer,
                        color, 0.9, 2,
                    );
                }
                // 中心一圈淡淡的底环，没有它安静时中间是空的。
                for step in 0..180 {
                    let angle = step as f32 / 180.0 * std::f32::consts::TAU;
                    canvas.add(
                        (cx + angle.cos() * base) as i32,
                        (cy + angle.sin() * base) as i32,
                        [0.3, 0.34, 0.4], 0.9,
                    );
                }
            }
            Mode::Sand => {
                let level = analyse(&samples, start, &mut self.bands);
                let modes = Sand::modes(&self.bands);
                self.sand.step(&modes, level);
                self.sand.draw(&mut canvas, [0.95, 0.9, 0.78]);
                if self.settling > 0 { self.settling -= 1; }
            }
        }

        // 频谱拖尾：新值直接盖，旧值按帧衰减（暂停时也会自然落下去）。
        for band in self.bands.iter_mut() { *band *= 0.86; }

        let image = canvas.to_image();
        self.canvas = Some(canvas);
        self.dirty = false;
        self.last_position = position;
        Some(image)
    }

    /// 画一帧并上传。返回 true 表示换了画面。
    pub fn render(&mut self, position: f64, duration: f64, area: (f32, f32), cx: &mut App) -> bool {
        let Some(image) = self.draw(position, duration, area) else { return false };
        if let Some(old) = self.frame.take() {
            cx.defer(move |cx| cx.drop_image(old, None));
        }
        self.frame = Some(Arc::new(RenderImage::new(
            smallvec::smallvec![image::Frame::new(image)]
        )));
        true
    }

    /// 把上传过的纹理还给 GPUI。
    pub fn release(&mut self, cx: &mut App) {
        if let Some(image) = self.frame.take() {
            cx.defer(move |cx| cx.drop_image(image, None));
        }
        self.rx = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_puts_a_pure_tone_in_one_bin() {
        let mut re = vec![0.0f32; 64];
        let mut im = vec![0.0f32; 64];
        for (i, value) in re.iter_mut().enumerate() {
            *value = (2.0 * std::f32::consts::PI * 8.0 * i as f32 / 64.0).cos();
        }
        fft(&mut re, &mut im);
        let magnitude = |bin: usize| (re[bin] * re[bin] + im[bin] * im[bin]).sqrt();
        // 8 个周期的正弦 → 能量集中在第 8 根谱线（及其镜像）。
        assert!(magnitude(8) > magnitude(4) * 20.0);
        assert!(magnitude(8) > magnitude(12) * 20.0);
        assert!((magnitude(8) - 32.0).abs() < 1.0);
    }

    #[test]
    fn analyse_reacts_to_a_tone_and_stays_quiet_on_silence() {
        let mut samples = vec![0i16; FFT * 2];
        for (i, sample) in samples.iter_mut().enumerate() {
            *sample = ((2.0 * std::f32::consts::PI * 440.0 * i as f32 / VIZ_RATE as f32).sin() * 20000.0) as i16;
        }
        let mut bands = vec![0.0; BANDS];
        let level = analyse(&samples, 0, &mut bands);
        assert!(level > 0.2, "440Hz 正弦的响度应该明显大于 0，实际 {level}");
        assert!(bands.iter().any(|b| *b > 0.3), "至少有一条频带明显鼓起");

        let silence = vec![0i16; FFT * 2];
        let level = analyse(&silence, 0, &mut bands);
        assert!(level < 1e-6);
        assert!(bands.iter().all(|b| *b < 1e-6));
    }

    #[test]
    fn modes_cycle_through_every_style() {
        let mut mode = Mode::Wave;
        for _ in 0..Mode::ALL.len() {
            mode = mode.next();
        }
        assert_eq!(mode, Mode::Wave);
        assert_eq!(Mode::Sand.label(), "沙粒");
    }

    /// 沙粒必须真的往节线上聚：推进若干帧后，|f| 的平均值要明显下降。
    #[test]
    fn sand_gathers_on_the_nodal_lines() {
        let mut sand = Sand::new(2000);
        let modes = [(1.0, 2.0, 1.0), (2.0, 3.0, 0.6), (3.0, 5.0, 0.3)];
        let field = |x: f32, y: f32| {
            let pi = std::f32::consts::PI;
            modes.iter().map(|(n, m, w)| {
                w * ((n * pi * x).cos() * (m * pi * y).cos() + (m * pi * x).cos() * (n * pi * y).cos())
            }).sum::<f32>()
        };
        let average = |sand: &Sand| sand.points.iter().map(|p| field(p[0], p[1]).abs()).sum::<f32>() / sand.points.len() as f32;
        let before = average(&sand);
        for _ in 0..80 { sand.step(&modes, 0.0); }
        let after = average(&sand);
        assert!(after < before * 0.6, "推进 80 帧后 |f| 应明显下降：{before} → {after}");
    }

    #[test]
    fn sand_modes_never_pick_equal_n_and_m() {
        let mut bands = vec![0.0f32; BANDS];
        for index in 0..BANDS { bands[index] = index as f32 / BANDS as f32; }
        for modes in [Sand::modes(&bands), Sand::modes(&vec![0.0; BANDS])] {
            for (n, m, _) in modes {
                assert!((n - m).abs() > 0.5, "n 和 m 不能相等：{n} / {m}");
                assert!(n >= 1.0 && m >= 1.0);
            }
        }
    }
}
