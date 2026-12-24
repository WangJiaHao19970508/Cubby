//! GPUI 预览：后台类型分流，主线程只上传画面、控制播放器绘制界面。
//!
//! 2026-11-14 晚：按用户要求把 egui 版查看器的预览能力搬回来 ——
//! **预览就地画在中间卡片里**（不盖左栏和详情栏），顶栏是「‹ › 胶囊 + 圆形返回
//! + 序号 + 工具胶囊」，图片支持裁切 / 逆时针 / 顺时针 / 镜像 / 1:1 / 适应窗口 /
//! 通道 R G B A / 用默认程序打开，视频音频走底部控制条。
use std::{cell::Cell, path::{Path, PathBuf}, rc::Rc, sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc}, thread::JoinHandle, time::{Duration, Instant}};
use gpui::{prelude::*, *};
use image::RgbaImage;
use crate::{Root, edit::{self, Transform}, icon, player::Player, preview::{self, Clip, Loaded, TextPreview}, win};
use crate::theme::*;
#[path = "range_export.rs"]
mod range_export;
#[path="pdf_reader.rs"]
mod pdf_reader;
#[path = "mode_ball.rs"]
mod mode_ball;

/// 视频倍速档位（上拉列表里从上到下）。
const SPEEDS: [f32; 9] = [0.25, 0.5, 0.75, 1., 1.25, 1.5, 2., 3., 4.];

/// 倍速文字：整数档不带小数点（`1x`），小数档照原样（`0.75x` / `1.25x`）。
fn speed_label(speed: f32) -> String {
    if (speed.fract()).abs() < 0.001 { format!("{}x", speed as i32) } else { format!("{speed}x") }
}

/// 5×7 点阵字形（每个字符 7 行，每行低 5 位）。覆盖 A-Z / a-z / 0-9 / 常见符号，
/// 够画骨骼节点名；不引入字体依赖，和骨骼线一起烤进渲染像素，缩放天然一致。
fn glyph5x7(ch: u8) -> Option<[u8; 7]> {
    let g = match ch {
        b'A' => [0x0E,0x11,0x11,0x1F,0x11,0x11,0x11],
        b'B' => [0x1E,0x11,0x11,0x1E,0x11,0x11,0x1E],
        b'C' => [0x0E,0x11,0x10,0x10,0x10,0x11,0x0E],
        b'D' => [0x1E,0x11,0x11,0x11,0x11,0x11,0x1E],
        b'E' => [0x1F,0x10,0x10,0x1E,0x10,0x10,0x1F],
        b'F' => [0x1F,0x10,0x10,0x1E,0x10,0x10,0x10],
        b'G' => [0x0E,0x11,0x10,0x17,0x11,0x11,0x0F],
        b'H' => [0x11,0x11,0x11,0x1F,0x11,0x11,0x11],
        b'I' => [0x0E,0x04,0x04,0x04,0x04,0x04,0x0E],
        b'J' => [0x07,0x02,0x02,0x02,0x02,0x12,0x0C],
        b'K' => [0x11,0x12,0x14,0x18,0x14,0x12,0x11],
        b'L' => [0x10,0x10,0x10,0x10,0x10,0x10,0x1F],
        b'M' => [0x11,0x1B,0x15,0x15,0x11,0x11,0x11],
        b'N' => [0x11,0x19,0x15,0x13,0x11,0x11,0x11],
        b'O' => [0x0E,0x11,0x11,0x11,0x11,0x11,0x0E],
        b'P' => [0x1E,0x11,0x11,0x1E,0x10,0x10,0x10],
        b'Q' => [0x0E,0x11,0x11,0x11,0x15,0x12,0x0D],
        b'R' => [0x1E,0x11,0x11,0x1E,0x14,0x12,0x11],
        b'S' => [0x0F,0x10,0x10,0x0E,0x01,0x01,0x1E],
        b'T' => [0x1F,0x04,0x04,0x04,0x04,0x04,0x04],
        b'U' => [0x11,0x11,0x11,0x11,0x11,0x11,0x0E],
        b'V' => [0x11,0x11,0x11,0x11,0x11,0x0A,0x04],
        b'W' => [0x11,0x11,0x11,0x15,0x15,0x1B,0x11],
        b'X' => [0x11,0x11,0x0A,0x04,0x0A,0x11,0x11],
        b'Y' => [0x11,0x11,0x0A,0x04,0x04,0x04,0x04],
        b'Z' => [0x1F,0x01,0x02,0x04,0x08,0x10,0x1F],
        b'0' => [0x0E,0x11,0x13,0x15,0x19,0x11,0x0E],
        b'1' => [0x04,0x0C,0x04,0x04,0x04,0x04,0x0E],
        b'2' => [0x0E,0x11,0x01,0x02,0x04,0x08,0x1F],
        b'3' => [0x1E,0x01,0x01,0x0E,0x01,0x01,0x1E],
        b'4' => [0x02,0x06,0x0A,0x12,0x1F,0x02,0x02],
        b'5' => [0x1F,0x10,0x10,0x1E,0x01,0x01,0x1E],
        b'6' => [0x0E,0x10,0x10,0x1E,0x11,0x11,0x0E],
        b'7' => [0x1F,0x01,0x02,0x04,0x08,0x08,0x08],
        b'8' => [0x0E,0x11,0x11,0x0E,0x11,0x11,0x0E],
        b'9' => [0x0E,0x11,0x11,0x0F,0x01,0x01,0x0E],
        b'a' => [0x00,0x0E,0x01,0x0F,0x11,0x13,0x0D],
        b'b' => [0x10,0x10,0x1E,0x11,0x11,0x11,0x1E],
        b'c' => [0x00,0x0E,0x10,0x10,0x10,0x11,0x0E],
        b'd' => [0x01,0x01,0x0F,0x11,0x11,0x11,0x0F],
        b'e' => [0x00,0x0E,0x11,0x1F,0x10,0x11,0x0E],
        b'f' => [0x07,0x04,0x1F,0x04,0x04,0x04,0x04],
        b'g' => [0x00,0x0F,0x11,0x11,0x0F,0x01,0x0E],
        b'h' => [0x10,0x10,0x1E,0x11,0x11,0x11,0x11],
        b'i' => [0x04,0x00,0x0C,0x04,0x04,0x04,0x0E],
        b'j' => [0x02,0x00,0x06,0x02,0x02,0x12,0x0C],
        b'k' => [0x10,0x10,0x12,0x14,0x18,0x14,0x12],
        b'l' => [0x0C,0x04,0x04,0x04,0x04,0x04,0x0E],
        b'm' => [0x00,0x1A,0x15,0x15,0x15,0x15,0x15],
        b'n' => [0x00,0x1E,0x11,0x11,0x11,0x11,0x11],
        b'o' => [0x00,0x0E,0x11,0x11,0x11,0x11,0x0E],
        b'p' => [0x00,0x1E,0x11,0x11,0x1E,0x10,0x10],
        b'q' => [0x00,0x0F,0x11,0x11,0x0F,0x01,0x01],
        b'r' => [0x00,0x17,0x1C,0x10,0x10,0x10,0x10],
        b's' => [0x00,0x0F,0x10,0x0E,0x01,0x01,0x1E],
        b't' => [0x04,0x04,0x1F,0x04,0x04,0x05,0x02],
        b'u' => [0x00,0x11,0x11,0x11,0x11,0x13,0x0D],
        b'v' => [0x00,0x11,0x11,0x11,0x11,0x0A,0x04],
        b'w' => [0x00,0x11,0x11,0x15,0x15,0x1B,0x11],
        b'x' => [0x00,0x11,0x0A,0x04,0x04,0x0A,0x11],
        b'y' => [0x00,0x11,0x11,0x0F,0x01,0x01,0x0E],
        b'z' => [0x00,0x1F,0x02,0x04,0x08,0x10,0x1F],
        b' ' => [0;7],
        b'_' => [0x00,0x00,0x00,0x00,0x00,0x00,0x1F],
        b'-' => [0x00,0x00,0x00,0x1F,0x00,0x00,0x00],
        b'.' => [0x00,0x00,0x00,0x00,0x00,0x0C,0x0C],
        b'/' => [0x01,0x02,0x02,0x04,0x08,0x08,0x10],
        b':' => [0x00,0x0C,0x0C,0x00,0x0C,0x0C,0x00],
        _ => return None,
    };
    Some(g)
}

/// 在渲染像素上写一行 5×7 点阵字；`scale` 放大字形，`color` 为前景。
fn draw_text5x7(image: &mut RgbaImage, text: &str, x0: i32, y0: i32, scale: u32, color: [u8; 4]) {
    let (w, h) = image.dimensions();
    let scale = scale.max(1);
    let mut cx = x0;
    for ch in text.bytes() {
        let Some(glyph) = glyph5x7(ch) else { cx += 6 * scale as i32; continue };
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if bits & (1 << (4 - col)) == 0 { continue; }
                for sy in 0..scale {
                    for sx in 0..scale {
                        let (x, y) = (cx + col as i32 * scale as i32 + sx as i32, y0 + row as i32 * scale as i32 + sy as i32);
                        if x >= 0 && y >= 0 && x < w as i32 && y < h as i32 {
                            image.put_pixel(x as u32, y as u32, image::Rgba(color));
                        }
                    }
                }
            }
        }
        cx += 6 * scale as i32;
    }
    let _ = (w, h);
}

/// 在模型渲染结果上画骨骼辅助线（RGBA 阶段，BGRA 交换之前）。
fn draw_bone_overlay(image: &mut RgbaImage, segments: &[([f32; 3], [f32; 3])], camera: &serpent_model::Camera) {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 { return; }
    let put = |image: &mut RgbaImage, x: i32, y: i32, color: [u8; 4]| {
        if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 { return; }
        image.put_pixel(x as u32, y as u32, image::Rgba(color));
    };
    for (from, to) in segments {
        let (Some(a), Some(b)) = (camera.project(*from, w, h), camera.project(*to, w, h)) else { continue };
        let (mut x0, mut y0) = (a[0].round() as i32, a[1].round() as i32);
        let (x1, y1) = (b[0].round() as i32, b[1].round() as i32);
        let dx = (x1 - x0).abs();
        let dy = (y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx - dy;
        loop {
            put(image, x0, y0, [0x4f, 0xc3, 0xff, 255]);
            if x0 == x1 && y0 == y1 { break; }
            let e2 = 2 * err;
            if e2 > -dy { err -= dy; x0 += sx; }
            if e2 < dx { err += dx; y0 += sy; }
        }
        for (x, y) in [(x1, y1), (a[0].round() as i32, a[1].round() as i32)] {
            for oy in -2..=2 { for ox in -2..=2 { put(image, x + ox, y + oy, [0xff, 0xd1, 0x66, 255]); } }
        }
    }
}

/// 在模型渲染结果上写骨骼节点名（紧挨关键点右侧）。
/// `nodes` 来自 `Armature::node_positions`，`selected` 是侧栏树里高亮的节点下标。
fn draw_joint_labels(
    image: &mut RgbaImage,
    nodes: &[([f32; 3], String, usize)],
    camera: &serpent_model::Camera,
    selected: Option<usize>,
) {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 { return; }
    // 节点多时只画名称前缀，避免标签重叠。
    let scale = if w >= 700 { 2u32 } else { 1u32 };
    for (index, (pos, name, _depth)) in nodes.iter().enumerate() {
        if name.is_empty() { continue; }
        let Some(p) = camera.project(*pos, w, h) else { continue };
        let x = p[0].round() as i32 + 6;
        let y = p[1].round() as i32 - 4;
        let color = if selected == Some(index) {
            [0xff, 0xe8, 0x5a, 255]
        } else {
            [0x9f, 0xdc, 0xff, 255]
        };
        let label: String = name.chars().take(18).collect();
        draw_text5x7(image, &label, x, y, scale, color);
    }
}

/// 在模型渲染结果上高亮拾取到的三角面（RGBA 阶段，BGRA 交换之前）。
/// 半透明黄填充 + 亮黄描边，和骨骼线的青色区分开。
fn draw_selection_overlay(
    image: &mut RgbaImage,
    mesh: &serpent_model::Mesh,
    triangle: usize,
    camera: &serpent_model::Camera,
) {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 { return; }
    let Some(tri) = mesh.triangles.get(triangle) else { return; };
    let (Some(a), Some(b), Some(c)) = (
        mesh.positions.get(tri[0] as usize),
        mesh.positions.get(tri[1] as usize),
        mesh.positions.get(tri[2] as usize),
    ) else { return; };
    let (Some(pa), Some(pb), Some(pc)) = (
        camera.project(*a, w, h), camera.project(*b, w, h), camera.project(*c, w, h),
    ) else { return; };

    // 扫描线填充三角形的包围盒（重心坐标判定），半透明黄盖在模型上。
    let min_x = pa[0].min(pb[0]).min(pc[0]).floor().max(0.) as i32;
    let max_x = pa[0].max(pb[0]).max(pc[0]).ceil().min(w as f32) as i32;
    let min_y = pa[1].min(pb[1]).min(pc[1]).floor().max(0.) as i32;
    let max_y = pa[1].max(pb[1]).max(pc[1]).ceil().min(h as f32) as i32;
    let edge = |ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32| {
        (px - ax) * (by - ay) - (py - ay) * (bx - ax)
    };
    let area = edge(pa[0], pa[1], pb[0], pb[1], pc[0], pc[1]);
    if area.abs() > 1e-6 {
        for y in min_y..max_y {
            for x in min_x..max_x {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let e0 = edge(pa[0], pa[1], pb[0], pb[1], fx, fy);
                let e1 = edge(pb[0], pb[1], pc[0], pc[1], fx, fy);
                let e2 = edge(pc[0], pc[1], pa[0], pa[1], fx, fy);
                let inside = if area > 0. { e0 >= 0. && e1 >= 0. && e2 >= 0. } else { e0 <= 0. && e1 <= 0. && e2 <= 0. };
                if inside {
                    let old = image.get_pixel(x as u32, y as u32).0;
                    image.put_pixel(x as u32, y as u32, image::Rgba([
                        (old[0] as f32 * 0.45 + 0xff as f32 * 0.55) as u8,
                        (old[1] as f32 * 0.45 + 0xe0 as f32 * 0.55) as u8,
                        (old[2] as f32 * 0.30 + 0x30 as f32 * 0.70) as u8,
                        255,
                    ]));
                }
            }
        }
    }
    // 亮黄描边（Bresenham 加粗 1px）。
    let line = |image: &mut RgbaImage, p: [f32; 2], q: [f32; 2]| {
        let (mut x0, mut y0) = (p[0].round() as i32, p[1].round() as i32);
        let (x1, y1) = (q[0].round() as i32, q[1].round() as i32);
        let dx = (x1 - x0).abs(); let dy = (y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 }; let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx - dy;
        loop {
            for oy in 0..=1 { for ox in 0..=1 {
                let (x, y) = (x0 + ox, y0 + oy);
                if x >= 0 && y >= 0 && x < w as i32 && y < h as i32 {
                    image.put_pixel(x as u32, y as u32, image::Rgba([0xff, 0xe8, 0x5a, 255]));
                }
            }}
            if x0 == x1 && y0 == y1 { break; }
            let e2 = 2 * err;
            if e2 > -dy { err -= dy; x0 += sx; }
            if e2 < dx { err += dx; y0 += sy; }
        }
    };
    line(image, pa, pb); line(image, pb, pc); line(image, pc, pa);
}



struct Loader {
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Result<Loaded, String>>,
    thread: Option<JoinHandle<()>>,
}
impl Loader {
    fn spawn(work: impl FnOnce(&AtomicBool) -> Result<Loaded, String> + Send + 'static) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&stop)))
                .unwrap_or_else(|_| Err("预览解码异常，文件可能损坏".into()));
            if !stop.load(Ordering::Acquire) { let _ = tx.send(result); }
        });
        Self { cancel, rx, thread: Some(thread) }
    }
    fn new(path: PathBuf, scratch: PathBuf) -> Self {
        Self::spawn(move |cancel| preview::load(&path, &scratch, cancel))
    }
}
impl Drop for Loader {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            // 文件切换不等待磁盘、系统 PDF 或模型解码；旧通道随 Viewer 丢弃。
            std::thread::spawn(move || { let _ = thread.join(); });
        }
    }
}

/// 挂在模型时间轴上的同步音频（yw-look 0.5.0：drop audio → 与动画同步播放）。
/// 音频位置由动画时间驱动，不自己走时钟；暂停/播放也跟随动画。
struct SyncAudio {
    player: Player,
    path: std::path::PathBuf,
    /// 音频相对动画起点的偏移（秒）。动画 t 秒 → 音频 (t + offset) 秒。
    offset: f64,
}
impl SyncAudio {
    fn mount(path: std::path::PathBuf) -> Result<Self, String> {
        let info = serpent_media::probe::probe(&path).map_err(|e| e.to_string())?;
        let player = Player::open(&path, info)?;
        let mut audio = Self { player, path, offset: 0.0 };
        audio.player.set_paused(true);
        Ok(audio)
    }
}

/// LUT 预览的三种看法（照 egui：效果 / 原图 / 并排）。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum LutView {
    #[default]
    Mapped,
    Original,
    Split,
}
impl LutView {
    fn label(self) -> &'static str {
        match self { Self::Mapped => "效果", Self::Original => "原图", Self::Split => "并排" }
    }
}

fn model_map_thumbs(mesh:&serpent_model::Mesh) -> [Option<Arc<RenderImage>>;6] {
    std::array::from_fn(|idx| {
        let tex = mesh.materials.iter().find_map(|m|
            [&m.texture,&m.normal,&m.roughness_texture,&m.metallic_texture,&m.occlusion,&m.emissive][idx].as_ref())?;
        if tex.width==0 || tex.height==0 {return None;}
        let pixels=image::RgbaImage::from_fn(72,72,|x,y| {
            let i = ((y*tex.height/72)*tex.width + x*tex.width/72) as usize * 4;
            let p=tex.pixels.get(i..i+3).unwrap_or(&[128,128,128]);
            image::Rgba([p[2],p[1],p[0],255])
        });
        Some(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(pixels)])))
    })
}

/// 粗糙度 / 金属度 / 环境遮蔽是灰度标量贴图：CPU 和 GPU 渲染都只读 `.r`。
/// 这里把选中的通道摊平到 RGB，0=R（原来的行为）、1=G、2=B、3=A、4=RGB 平均。
fn map_channel_name(channel: u8) -> &'static str {
    match channel { 0 => "R", 1 => "G", 2 => "B", 3 => "A", _ => "RGB" }
}
fn apply_map_channel(texture: &mut serpent_model::Texture, channel: u8) {
    if channel == 0 { return; }
    for pixel in texture.pixels.chunks_exact_mut(4) {
        let v = match channel {
            1 => pixel[1],
            2 => pixel[2],
            3 => pixel[3],
            _ => ((u32::from(pixel[0]) + u32::from(pixel[1]) + u32::from(pixel[2])) / 3) as u8,
        };
        pixel[0] = v; pixel[1] = v; pixel[2] = v; pixel[3] = 255;
    }
}
fn is_scalar_map(kind: serpent_model::pbr::TextureKind) -> bool {
    use serpent_model::pbr::TextureKind as K;
    matches!(kind, K::Roughness | K::Metallic | K::Occlusion)
}

/// 参数栏图标按钮的悬浮说明。
struct SideHint(String);
impl Render for SideHint {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().px(px(8.)).py(px(4.)).rounded(px(5.)).bg(rgba(0x1d222bff))
            .text_size(px(11.)).text_color(rgb(0xffffff)).child(self.0.clone())
    }
}

impl ModelView {
    fn from_mesh(mut mesh: serpent_model::Mesh, path: &std::path::Path) -> (Self, Option<String>) {
        let camera = serpent_model::Camera::fit(&mesh.bounds());
        let textures = if crate::render::ext_of(path)=="sbsar" {Default::default()} else {serpent_model::pbr::TextureSet::for_model(path)};
        let apply_error = textures.apply(&mut mesh, false).err();
        let mut map_channel = [0u8; 6];
        if textures.packed_orm.is_some() {
            use serpent_model::pbr::TextureKind as K;
            if textures.get(K::Roughness).is_none() { map_channel[K::Roughness.index()] = 1; }
            if textures.get(K::Metallic).is_none() { map_channel[K::Metallic.index()] = 2; }
        }
        let stats = mesh.stats();
        let map_thumbs = model_map_thumbs(&mesh);
        let has_uv = mesh.has_uvs();
        let environment = Some(serpent_model::Environment::soft_light());
        let mode = if has_uv && map_thumbs.iter().any(Option::is_some) {
            serpent_model::DisplayMode::Pbr
        } else { serpent_model::DisplayMode::Shaded };
        let morph_count = mesh.morphs.len();
        let view = Self {
            mesh: Arc::new(mesh), camera, mode,
            env_path: None, env_load: None, light_preset: 0, environment, env_background: false, ground: true,
            nav_tool: ModelNavTool::Orbit, hide_panel: false, show_info: true, show_skeleton_list: true, edit_color: false, slider: None, middle: None, exposure: 1.0,
            tuning: serpent_model::MaterialTuning::default(), stats,
            textures, has_uv, map_thumbs, map_channel,
            texture_filter: None, texture_open: None, texture_zoom: 1.0, texture_preview: None,
            material_query: String::new(),
            clip_index: 0, clip_time: 0., clip_playing: false, clip_menu_open: false,
            cutting: false, loop_range: None, loop_drag: None, loop_track: Rc::new(Cell::new(Bounds::default())),
            playback_speed: 1.0, posed: None, show_bones: false, selected_joint: None, selected: None,
            morph_override: vec![None; morph_count], sync_audio: None,
            hidden_materials: Vec::new(), uv_checker: false,
            viewport_size: (0, 0),
            dirty: true, rx: None,
        };
        (view, apply_error.map(|error| format!("贴图读取失败：{error}")))
    }

    fn advance_clip(&mut self, elapsed: Duration) -> bool {
        let clips = self.mesh.armature.as_ref().map(|a| a.clips.len()).unwrap_or(0);
        if clips > 0 && self.clip_playing {
            let duration = self.mesh.armature.as_ref()
                .and_then(|a| a.clips.get(self.clip_index)).map(|c| c.duration).unwrap_or(0.);
            if duration > 0. {
                let mut next = self.clip_time + elapsed.as_secs_f32() * self.playback_speed;
                let (from, to) = self.loop_range.filter(|_| !self.cutting).unwrap_or((0., duration));
                if self.clip_time < from || self.clip_time >= to {next=from;}
                if next >= to { next = from + (next - to).rem_euclid((to - from).max(1e-3)); }
                self.clip_time = next;
                self.invalidate_pose();
                return true;
            }
        }
        false
    }

    fn invalidate(&mut self) {
        self.dirty = true;
    }

    // 相机和灯光变化只需重绘，保留已经上传的蒙皮网格。
    fn invalidate_pose(&mut self) {
        self.update_pose();
        self.invalidate();
    }

    // 同时只渲染一帧，绘制期间的输入合并到下一帧，始终使用当前视口尺寸。
    fn begin_frame(&mut self) -> Option<(u32, u32)> {
        if !self.dirty || self.rx.is_some() {
            return None;
        }
        self.dirty = false;
        Some(self.viewport_size)
    }

    /// Gizmo 点轴：把相机摆到沿该世界轴看原点的方向。
    fn set_axis_view(&mut self, yaw: f32, pitch: f32) {
        // 切换轴向时保留当前焦点和缩放。
        self.camera.yaw = yaw;
        self.camera.pitch = pitch;
        self.invalidate();
    }

    /// W：在当前显示模式上叠/去线框（yw-look 的 wireframe 快捷键）。
    fn toggle_wireframe(&mut self) {
        use serpent_model::DisplayMode as M;
        self.mode = match self.mode {
            M::Pbr => M::PbrWireframe,
            M::PbrWireframe => M::Pbr,
            M::Shaded => M::ShadedWireframe,
            M::ShadedWireframe => M::Shaded,
            M::Wireframe => M::Shaded,
            _ => M::ShadedWireframe,
        };
        self.invalidate();
    }

    /// 按素材帧率逐帧步进；没有帧率元数据时回退 24fps。
    fn step_frame(&mut self, delta: i32) {
        let Some((fps, duration)) = self.mesh.armature.as_ref()
            .and_then(|a| a.clips.get(self.clip_index))
            .map(|c| (c.fps.unwrap_or(24.0).max(1.0), c.duration)) else { return };
        let mut next = (self.clip_time + delta as f32 / fps).clamp(0., duration);
        if let Some((from, to)) = self.loop_range.filter(|_| !self.cutting) { next = next.clamp(from, to); }
        self.clip_time = next;
        self.clip_playing = false;
        self.invalidate_pose();
    }

    /// 按当前片段 / 时间算出变形后的网格（骨骼蒙皮 + 形态键）。
    /// 没有骨骼也没有形态键时清掉 posed。
    fn update_pose(&mut self) {
        let has_morph = !self.mesh.morphs.is_empty();
        let armature = self.mesh.armature.clone();
        if armature.is_none() && !has_morph { self.posed = None; return; }
        if let Some(armature) = &armature {
            if !armature.clips.is_empty() && self.clip_index >= armature.clips.len() {
                self.posed = None; return;
            }
        }
        let mut posed = (*self.mesh).clone();

        // 形态键：动画轨道给权重；用户手动改过的形态键保留覆盖（yw-look 的
        // 「keep manual morph overrides during playback」）。无动画轨道时用
        // 网格自带的默认权重（一般是 0）。
        if has_morph {
            let animated = armature.as_ref()
                .filter(|_| self.clip_index < armature.as_ref().map(|a| a.clips.len()).unwrap_or(0))
                .and_then(|a| a.sample_morph_weights(self.clip_index, self.clip_time));
            // 同步网格上的权重，morphed_positions 据此叠加位移。
            for (index, morph) in posed.morphs.iter_mut().enumerate() {
                let manual = self.morph_override.get(index).copied().flatten();
                morph.weight = manual
                    .or_else(|| animated.as_ref().and_then(|w| w.get(index).copied()))
                    .unwrap_or(morph.weight);
            }
            posed.positions = posed.morphed_positions();
        }

        if let Some(armature) = &armature {
            if !armature.clips.is_empty() {
                let local = armature.sample(self.clip_index, self.clip_time);
                if armature.has_skin() {
                    let joints = armature.joint_matrices(&local);
                    // deform 基于 posed.positions（已叠加形态键），让两者可叠加。
                    let (positions, normals) = armature.deform(&posed, &joints);
                    posed.positions = positions;
                    posed.normals = normals;
                } else {
                    // 纯节点变换动画（无蒙皮）：按动画节点相对静止姿态的 TRS 差整体变换。
                    let clip = &armature.clips[self.clip_index];
                    if let Some(track) = clip.tracks.iter().find(|t| !matches!(t, serpent_model::anim::Track::MorphWeights { .. })) {
                        let node = track.node();
                        let rest = armature.nodes.get(node).map(|n| n.transform.clone()).unwrap_or_default();
                        let now = local.get(node).cloned().unwrap_or_default();
                        let rest_m = rest.matrix();
                        let now_m = now.matrix();
                        for p in &mut posed.positions {
                            let d = now_m.transform_point(*p);
                            let r = rest_m.transform_point(*p);
                            p[0] += d[0] - r[0]; p[1] += d[1] - r[1]; p[2] += d[2] - r[2];
                        }
                    }
                }
            }
        }
        posed.touch(); // 新顶点缓冲，不能复用旧 GPU cache
        self.posed = Some(Arc::new(posed));
    }

    /// 形态键权重：手动覆盖（Some）或跟随动画（None）。
    fn morph_weight(&self, index: usize) -> f32 {
        self.morph_override.get(index).copied().flatten()
            .or_else(|| self.mesh.morphs.get(index).map(|m| m.weight))
            .unwrap_or(0.0)
    }
    fn set_morph_weight(&mut self, index: usize, value: f32) {
        if index >= self.mesh.morphs.len() { return; }
        if self.morph_override.len() < self.mesh.morphs.len() {
            self.morph_override.resize(self.mesh.morphs.len(), None);
        }
        self.morph_override[index] = Some(value.clamp(0., 1.));
        self.invalidate_pose();
    }
    fn reset_morph(&mut self, index: usize) {
        if let Some(slot) = self.morph_override.get_mut(index) { *slot = None; }
        self.invalidate_pose();
    }

    /// 挂载音频到时间轴（drop 或按钮选文件）。旧音频先 abort 释放解码进程。
    fn mount_audio(&mut self, path: std::path::PathBuf) -> Result<String, String> {
        if let Some(old) = self.sync_audio.take() {
            let mut old = old;
            old.player.abort();
        }
        let audio = SyncAudio::mount(path.clone())?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.sync_audio = Some(audio);
        self.sync_audio_tick(); // 立刻对到当前动画时间
        Ok(name)
    }
    fn unmount_audio(&mut self) {
        if let Some(mut audio) = self.sync_audio.take() { audio.player.abort(); }
    }

    /// 把动画进度映射到音频：动画 t 秒 → 音频 (t + offset) 秒。
    /// 播放/暂停跟随动画；只有漂移超过 1/6 秒（拖动进度 / 循环回绕）才 seek，
    /// 正常播放时两边各走各的时钟，不每帧重开解码进程。
    fn sync_audio_tick(&mut self) {
        let Some(audio) = &mut self.sync_audio else { return; };
        let target = serpent_model::sync::audio_target(self.clip_time, audio.offset);
        let duration = audio.player.duration;
        let current = audio.player.position();
        let at_end = duration > 0.0 && target >= duration;
        audio.player.set_paused(!self.clip_playing || at_end);
        if serpent_model::sync::needs_seek(current, target, self.clip_playing, duration) {
            audio.player.seek(target.min(duration).max(0.0));
        }
        audio.player.set_speed(self.playback_speed);
        let _ = audio.player.tick(); // 泵解码事件，避免错误堆积。
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoopHandle { Start, End }

/// 模型视口右上角 Gizmo 选中的拖拽工具（对齐 Blender 的 Orbit / Pan / Zoom）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelNavTool { Orbit, Pan, Zoom }

struct ModelView {
    mesh: Arc<serpent_model::Mesh>,
    camera: serpent_model::Camera,
    mode: serpent_model::DisplayMode,
    env_path: Option<PathBuf>,
    env_load: Option<mpsc::Receiver<Result<(PathBuf,Arc<serpent_model::Environment>),String>>>,
    /// 0 默认 / 1 影棚 / 2 户外 / 3 关闭 / 4 自选环境。
    light_preset: usize,
    environment: Option<Arc<serpent_model::env::Environment>>,
    /// 是否把环境贴图画成**背景**。默认关：环境只参与光照/反射，背景是纯色
    /// （用户 2026-12-10：「默认没有背景」——那张模糊的摄影棚底片不该出现）。
    env_background: bool,
    ground: bool,
    /// 视口 Gizmo 选中的导航工具。
    nav_tool: ModelNavTool,
    hide_panel: bool,
    show_info: bool,
    /// 视口左侧的「骨架层级」浮卡是否展开（眼睛按钮收起）。
    show_skeleton_list: bool,
    edit_color: bool,
    slider: Option<(ModelSlider, Bounds<Pixels>)>,
    middle: Option<Point<Pixels>>,
    exposure: f32,
    /// 没有配套贴图时手动调的材质标量（粗糙度 / 金属度 / 基础颜色）。
    tuning: serpent_model::MaterialTuning,
    stats: serpent_model::Stats,
    textures: serpent_model::pbr::TextureSet,
    /// 粗糙度 / 金属度 / 环境遮蔽取图的哪个通道（0=R 1=G 2=B 3=A 4=RGB 平均）。
    map_channel: [u8; 6],
    map_thumbs: [Option<Arc<RenderImage>>;6],
    has_uv: bool,
    /// 贴图检查：当前按哪个通道过滤（`None` = 全部）。
    texture_filter: Option<&'static str>,
    /// 贴图检查：点开看大图的槽位下标。
    texture_open: Option<usize>,
    /// 贴图大图的缩放倍率。
    texture_zoom: f32,
    /// 点开放大的那张贴图（上传成 GPU 图，避免每帧从像素重建）。
    texture_preview: Option<Arc<RenderImage>>,
    /// 材质列表：名字里包含这段才显示（大小写不敏感）。
    material_query: String,
    /// 当前动画片段下标、时间（秒）、是否在播、循环范围。
    clip_index: usize,
    clip_time: f32,
    clip_playing: bool,
    /// 时间轴上「动画片段」下拉列表是否展开。
    clip_menu_open: bool,
    cutting: bool,
    loop_range: Option<(f32, f32)>,
    /// 正在拖动的循环区间端点（move/up 交给全窗口遮罩，避免 hitbox 限制）。
    loop_drag: Option<LoopHandle>,
    /// 轨道在窗口坐标里的命中范围，由 `on_children_prepainted` 每帧更新。
    loop_track: Rc<Cell<Bounds<Pixels>>>,
    playback_speed: f32,
    /// 当前渲染使用的是变形后的网格（每帧从 armature 算出来）。
    posed: Option<Arc<serpent_model::Mesh>>,
    /// 骨骼辅助线（B 切换）。
    show_bones: bool,
    /// 侧栏骨架树里选中的节点下标（标签黄色高亮）。
    selected_joint: Option<usize>,
    /// 视口拾取到的三角面（点击画面选中）。变形后的 posed 网格与它面号一致。
    selected: Option<serpent_model::pick::Hit>,
    /// 形态键手动覆盖：每个形态键 `Some(权重)` 表示用户改过（播放时保留），
    /// `None` 表示跟随动画 / 默认权重。
    morph_override: Vec<Option<f32>>,
    /// 时间轴同步音频（drop 音频到时间轴挂载），播放动画时同步 seek。
    sync_audio: Option<SyncAudio>,
    /// 被隐藏的材质下标（眼睛开关），渲染时用 inspection_view 过滤。
    hidden_materials: Vec<u32>,
    /// UV 棋盘格检查模式（覆盖材质贴图，看 UV 拉伸/重叠）。
    uv_checker: bool,
    viewport_size: (u32,u32),
    dirty: bool,
    rx: Option<mpsc::Receiver<Result<RgbaImage, String>>>,
}

#[derive(Clone, Copy)]
enum ModelSlider { Exposure, Rough, Metal, Normal, Ao, Emission, Color(usize) }

impl ModelSlider {
    fn limits(self) -> (f32,f32) {
        match self {
            Self::Exposure => (0.2,4.),
            Self::Normal => (0.,2.),
            Self::Emission => (0.,4.),
            _ => (0.,1.),
        }
    }
}

impl ModelView {
    fn show_material(&mut self) {
        use serpent_model::DisplayMode::*;
        self.mode = match self.mode {
            Shaded | Wireframe => Pbr,
            ShadedWireframe => PbrWireframe,
            mode => mode,
        };
        self.uv_checker = false;
    }

    fn tint(&self) -> [f32;3] {
        self.tuning.base_color.unwrap_or_else(|| self.mesh.materials.first()
            .map(|m| [m.base_color[0],m.base_color[1],m.base_color[2]]).unwrap_or([0.8;3]))
    }

    fn adjust_slider(&mut self, x: Pixels) {
        let Some((slot, b)) = self.slider else { return };
        let ratio = (f32::from(x - b.left()) / f32::from(b.size.width).max(1.)).clamp(0.,1.);
        let (min,max) = slot.limits();
        let value = min + ratio * (max-min);
        if !matches!(slot,ModelSlider::Exposure) { self.show_material(); }
        match slot {
            ModelSlider::Exposure => self.exposure = value,
            ModelSlider::Rough => self.tuning.roughness = Some(value),
            ModelSlider::Metal => self.tuning.metallic = Some(value),
            ModelSlider::Normal => self.tuning.normal_strength = Some(value),
            ModelSlider::Ao => self.tuning.ao_strength = Some(value),
            ModelSlider::Emission => self.tuning.emission_strength = Some(value),
            ModelSlider::Color(i) => {
                let mut tint = self.tint();
                tint[i] = value;
                self.tuning.base_color = Some(tint);
            }
        }
        self.invalidate();
    }
}

/// 正在拖的裁切框。`rect` 是归一化 `[x0, y0, x1, y1]`（相对当前画面）。
#[derive(Clone, Copy)]
pub struct CropDraft {
    rect: [f32; 4],
    /// 按下的部位（0..7 把手 / 8 框内 / 9 框外），`None` = 没在拖。
    grab: Option<u8>,
    /// 按下那一刻的指针位置与框，拖动时按增量算，避免累积误差。
    anchor: (f32, f32),
    origin: [f32; 4],
}
impl CropDraft {
    /// 新进裁切模式：框住整张图往里缩一点，八个把手都露在画面内。
    fn new() -> Self {
        Self { rect: [0.04, 0.04, 0.96, 0.96], grab: None, anchor: (0., 0.), origin: [0.04, 0.04, 0.96, 0.96] }
    }
}

/// 「当前帧保存为图像」的后台任务：完成后经 channel 把落盘路径（或错误文案）交回 UI 线程。
struct FrameSaveJob {
    rx: mpsc::Receiver<Result<PathBuf, String>>,
}
impl FrameSaveJob {
    fn poll(&self) -> Option<Result<PathBuf,String>> {match self.rx.try_recv(){Ok(r)=>Some(r),Err(mpsc::TryRecvError::Disconnected)=>Some(Err("导出中断".into())),Err(_)=>None}}
}

/// 「保存当前帧」的输出路径：和源文件同目录，名字带时间点（`clip_04m27s.png`，
/// 超过 1 小时带小时）。同名已存在就加 `_1`、`_2`…，永远不覆盖已有文件。
fn frame_output_path(source: &Path, at_seconds: f64) -> PathBuf {
    let dir = source
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("frame");
    let total = at_seconds.max(0.0).floor() as u64;
    let (hours, minutes, seconds) = (total / 3600, total / 60 % 60, total % 60);
    let base = if hours > 0 {
        format!("{stem}_{hours}h{minutes:02}m{seconds:02}s")
    } else {
        format!("{stem}_{minutes:02}m{seconds:02}s")
    };
    let mut index = 0;
    loop {
        let name = if index == 0 { format!("{base}.png") } else { format!("{base}_{index}.png") };
        let path = dir.join(name);
        if path == source || path.exists() { index += 1; continue; }
        return path;
    }
}

#[derive(Default)]
pub struct Viewer {
    texture_dialog: Option<TextureDialog>,
    pick_normal_source: bool,
    map_offset: Point<Pixels>,
    map_grab: Option<Point<Pixels>>,
    map_area: Rc<Cell<Size<Pixels>>>,
    pub path: Option<PathBuf>,
    scratch: PathBuf,
    loader: Option<Loader>,
    clip: Option<Clip>,
    /// 单张图片的原始像素（**BGRA** 顺序，未变换、未做通道处理）。
    base: Option<Arc<RgbaImage>>,
    edit: Transform,
    channels: [bool; 4],
    crop: Option<CropDraft>,
    dimensions_edit: Option<crate::SizeFields>,
    crop_angle: f32,
    /// 正在后台写盘（全分辨率裁切 / 保存）。有值时常显「正在保存…」。
    pub(crate) save_job: Option<edit::SaveJob>,
    /// 「当前帧保存为图像」的后台任务（视频走 ffmpeg 抽帧，动图/序列写内存里的那一帧）。
    frame_job: Option<FrameSaveJob>,
    cutting: bool,
    play_range:Option<(f64,f64)>,
    range_handle:Option<LoopHandle>,
    sequence_paths:Vec<PathBuf>,
    /// 旋转 / 翻转后等一小会儿再写盘：连着点两下右转只落一次盘，
    /// 不会把 JPEG 反复重编码。`None` = 没有待写的几何改动。
    pending_geometry: Option<Instant>,
    /// 提交出去的那个裁切框：写盘失败时放回来，用户能改框重试。
    crop_rect_backup: Option<edit::CropRect>,
    /// 裁切确认时写盘的方式：`false` = 另存副本（每次打开查看器复位），`true` = 覆盖原图。
    pub(crate) crop_overwrite: bool,
    pub(crate) toast: Option<(String, Instant)>,
    /// 裁切确认真的写了盘：主窗口要重扫目录。
    pub(crate) files_changed: bool,
    /// 这次写盘实际动到的文件（覆盖的原图 / 新存出来的副本）。
    ///
    /// 主窗口拿它**精确作废这几张图的缩略图**，再重扫目录。只靠 `files_changed`
    /// 重扫是不够的：内存里的 `thumbs` 是按原路径缓存的，重扫完还会把旧图挂回去
    ///（用户：「裁剪后的图像不能实时在文件夹里刷新，需要返回再进来才有」）。
    pub(crate) changed_paths: Vec<std::path::PathBuf>,
    player: Option<Player>,
    text: Option<TextPreview>,
    rows: Arc<Vec<SharedString>>,
    scroll: UniformListScrollHandle,
    archive_count: Option<usize>,
    pdf: Option<pdf_reader::Reader>,
    model: Option<ModelView>,
    lut_other: Option<Clip>,
    /// 原图 / 效果两份已经上传的纹理，并排视图直接用。
    lut_pair: Option<(Arc<RenderImage>, Arc<RenderImage>)>,
    lut_original: bool,
    /// LUT 的三态视图（效果 / 原图 / 并排）。
    lut_view: LutView,
    /// 图片序列：标记是不是序列打开的多帧 Clip，以及当前帧率。
    is_sequence: bool,
    /// 当前播放帧率。**0 = 原速**（GIF 用每帧自带的时长，就是它的默认帧率），
    /// 改帧率只重排时间轴、不重新解码；只影响查看器，卡片悬停预览另有自己的解码。
    fps: f32,
    /// GIF 原始每帧结束时间：改过帧率后能一键「原速」还原。
    original_ends: Option<Vec<Duration>>,
    /// 文本预览的每一行（含行号）。压缩包目录走 `rows`。
    text_rows: Arc<Vec<TextRow>>,
    /// 文本预览字号：Ctrl+滚轮放大缩小（整段文字一起变，行高跟着字号走）。
    text_font: f32,
    /// 文本选区锚点 / 活动端：**字符级**（第几行第几个字），像文本编辑器那样拖选。
    sel_anchor: Option<Caret>,
    sel_end: Option<Caret>,
    /// 文本区内容（行号之外那段）的左边缘，窗口坐标。
    ///
    /// 命中测试要知道鼠标落在第几个字符上，光有行 div 不够 —— 每行自己
    /// `on_children_prepainted` 把内容矩形的 left 记到这里（所有行相同）。
    text_origin: Rc<Cell<Pixels>>,
    /// 时间轴右侧的时间显示：`false` = 时间码（默认），`true` = 帧号。
    /// 视频 / GIF / 图片序列都有这条切换（用户：「这个所有的都时间轴的都需要」）。
    show_frames: bool,
    /// 下排「倍速」的上拉列表是否展开（只有视频有这一颗）。
    speed_menu: bool,
    /// 音频可视化样式列表是否展开（按钮在右下角，列表向上弹）。
    viz_menu: bool,
    summary: String,
    pub error: Option<String>,
    pub image: Option<Arc<RenderImage>>,
    uploaded: Option<usize>,
    position: Duration,
    last: Option<Instant>,
    /// 右栏预览不自动播：视频每来一帧都会让整窗重画一次，左边网格跟着重建，
    /// 4K 密集网格下操作就卡（用户 2026-11-26「很卡」）。要看自己点播放。
    paused_preview: bool,
    pub paused: bool,
    pub zoom: Option<f32>,
    pub pan: (f32, f32),
    /// 当前上传到 GPU 的那张图的尺寸（像素）。
    ///
    /// **缩放必须按它算，不能按原图尺寸**：预览会降采样（大图压到 4096 长边、
    /// JPEG 走 WIC 缩放解码），渲染那边乘的是这张贴图的像素数，两边不一致
    /// 缩放倍率就会跳（用户：「图片预览不能放大，只能缩小」）。
    shown: (u32, u32),
    /// 累计投出去多少帧（只有 `CUBBY_GPUI_PLAY_TRACE` 用得上，顺手统计）。
    shown_frames: u64,
    drag: Option<Point<Pixels>>,
    /// 模型视口按下的起点：抬起时位移很小才算「点击拾取」，否则是转视角。
    model_press: Option<Point<Pixels>>,
    /// 视频「左右拖动改播放位置」的起点：`(按下时的 x, 按下时的秒数)`。
    seek_drag: Option<(f32, f64)>,
    viewport: Rc<Cell<Bounds<Pixels>>>,
    viewport_scale: Rc<Cell<f32>>,
    /// 图片在视口里的实际矩形（裁切命中要它）。
    image_rect: Rc<Cell<Bounds<Pixels>>>,
    timeline: Rc<Cell<Bounds<Pixels>>>,
    scrub: Option<f64>,
    scrub_paused: bool,
    draw_error: Rc<std::cell::RefCell<Option<String>>>,
    channels_open: bool,
    /// 360 全景：开 / 关、源布局、相机、以及投出来的等距柱面源图。
    pano_on: bool,
    pano_layout: crate::pano::Layout,
    pano_view: crate::pano::View,
    pano_src: Option<RgbaImage>,
    pano_dirty: bool,
    pano_at: Option<Instant>,
    /// 上次投影时用的视口尺寸。视口变了要重投，否则投出来的图长宽比和窗口对不上，
    /// 铺满就会**横向/纵向拉伸**（用户：「全景不太对，是扭曲的」）。
    pano_area: Option<(f32, f32)>,
    pano_menu_open: bool,
    /// 视频 360：源图来自播放器每帧，不是静态 base。
    pano_video: bool,
    /// 用户在右键菜单里显式选过源布局（视频每帧都用它，不再猜）。
    pano_layout_forced: bool,
    /// 播放器最近一帧（BGRA），开 360 时用来立刻出第一张。
    last_video_frame: Option<Arc<RgbaImage>>,
    /// EXR/HDR 的线性预览数据。曝光滑块只重跑色调映射，不动磁盘。
    hdr: Option<crate::render::HdrPreview>,
    /// 当前曝光（EV，0 = 原样）。**只影响显示**。
    pub hdr_ev: f32,
    /// 曝光面板是否展开（只有 exr/hdr 才有这颗按钮）。
    exposure_open: bool,
    /// 音频可视化（整条 PCM 在后台解一次，之后每帧按播放位置取样）。
    viz: Option<crate::audio_viz::AudioViz>,
}
impl Viewer {
    pub(super) fn park_model(&mut self)->bool {
        let Some(m)=&mut self.model else{return false};
        m.clip_playing=false;
        if let Some(a)=&mut m.sync_audio {a.player.set_paused(true);}
        self.texture_dialog=None;
        self.drag=None;
        true
    }
    pub(super) fn texture_dialog_key(&mut self,key:&str)->bool {
        if self.texture_dialog.is_none(){return false}
        if key=="escape" {self.texture_dialog=None;}
        true
    }
    pub(super) fn accepts_map_drag(&self,path:&Path)->bool {
        self.model.is_some() && crate::tile::is_image(path)
    }
    /// 模型侧栏自己的贴图入口，不能被同时打开的材质球窗口抢走。
    pub(crate) fn replace_pbr_texture(&mut self, kind: serpent_model::pbr::TextureKind, path: PathBuf) -> Result<bool, String> {
        let Some(model) = &mut self.model else { return Ok(false) };
        let mut texture = if kind == serpent_model::pbr::TextureKind::Normal {
            serpent_model::pbr::decode_normal(&path)?
        } else {
            serpent_model::pbr::decode(&path)?
        };
        if is_scalar_map(kind) { apply_map_channel(&mut texture, model.map_channel[kind.index()]); }
        if !model.has_uv {
            return Err("模型缺少 UV，无法把这张贴图正确映射到表面".into());
        }
        let mut mesh = (*model.mesh).clone();
        serpent_model::pbr::ensure_material(&mut mesh);
        for material in &mut mesh.materials {
            serpent_model::pbr::assign(material, kind, Some(texture.clone()), true);
        }
        mesh.analyze();
        mesh.refresh_warnings();
        mesh.touch();
        model.map_thumbs = model_map_thumbs(&mesh);
        model.mesh = Arc::new(mesh);
        if kind == serpent_model::pbr::TextureKind::Albedo {
            model.tuning.base_color = Some([1.;3]);
            model.mode = serpent_model::DisplayMode::Pbr;
        }
        model.textures.set(kind, path);
        model.stats = model.mesh.stats();
        model.show_material();
        model.invalidate_pose();
        self.error = None;
        Ok(true)
    }

    /// 切换粗糙度 / 金属度 / 环境遮蔽的取值通道，并按新通道重挂当前贴图。
    pub(crate) fn cycle_model_channel(&mut self, kind: serpent_model::pbr::TextureKind) -> Result<bool, String> {
        let Some(model) = &mut self.model else { return Ok(false) };
        let index = kind.index();
        model.map_channel[index] = (model.map_channel[index] + 1) % 5;
        // 这一槽现在没有贴图：只记下通道，等下次选图时生效。
        if model.map_thumbs[index].is_none() { return Ok(true); }
        let source = model.textures.get(kind).map(Path::to_owned).or_else(|| {
            if is_scalar_map(kind) { model.textures.packed_orm.clone() } else { None }
        });
        let Some(path) = source else { return Ok(true) };
        self.replace_pbr_texture(kind, path)
    }

    /// 取消某个材质通道上的贴图（只改预览里的材质，不改模型文件）。
    pub(crate) fn clear_pbr_texture(&mut self, kind: serpent_model::pbr::TextureKind) -> Result<bool, String> {
        let Some(model) = &mut self.model else { return Ok(false) };
        let mut mesh = (*model.mesh).clone();
        for material in &mut mesh.materials {
            serpent_model::pbr::assign(material, kind, None, true);
        }
        mesh.analyze();
        mesh.refresh_warnings();
        mesh.touch();
        model.map_thumbs = model_map_thumbs(&mesh);
        model.mesh = Arc::new(mesh);
        model.textures.clear_one(kind);
        model.stats = model.mesh.stats();
        if kind == serpent_model::pbr::TextureKind::Albedo { model.tuning.base_color = None; }
        model.show_material();
        model.invalidate_pose();
        self.error = None;
        Ok(true)
    }

    fn release_image(&mut self, cx: &mut App) {
        if let Some(image) = self.image.take() { cx.defer(move |cx| cx.drop_image(image, None)); }
        self.uploaded = None;
    }
    pub fn close(&mut self, cx: &mut App) {
        // 还有没落盘的旋转 / 翻转？先交给后台线程，别让用户白转。
        self.flush_geometry();
        self.release_image(cx);
        if let Some(viz) = &mut self.viz { viz.release(cx); }
        self.viz = None;
        for image in self.lut_pair.take().into_iter().flat_map(|(a, b)| [a, b]) {
            cx.defer(move |cx| cx.drop_image(image, None));
        }
        if let Some(pdf)=&mut self.pdf {pdf.release(cx);}
        // 先杀解码进程：`Player::Drop` 的 kill+wait+join 在大视频上可能要等很久，
        // 而 `*self = default()` 是在界面线程上执行的。
        if let Some(player) = &mut self.player {
            player.abort();
        }
        // 时间轴同步音频同理：先杀解码进程再重置，避免界面线程等待。
        if let Some(model) = &mut self.model {
            if let Some(audio) = &mut model.sync_audio { audio.player.abort(); }
        }
        *self = Self::default(); // Player::drop 杀进程、回收声音；Loader::drop 取消旧结果。
    }
    pub fn open(&mut self, path: PathBuf, scratch: PathBuf, cx: &mut App) {
        self.close(cx);
        self.loader = Some(Loader::new(path.clone(), scratch.clone()));
        self.scratch = scratch;
        self.path = Some(path);
        self.is_sequence = false;
        // 通道默认全开：`derive(Default)` 给的是 [false; 4]，那样 R/G/B 全被清掉、
        // 画面整块发黑（2026-11-14 踩过）。
        self.channels = [true; 4];
    }
    /// F5 / Ctrl+R：重新加载当前文件（yw-look 0.5.0）。走同一条 Loader 链，
    /// 保留 path/scratch，先 close 释放旧资源，视图状态由查看器自身复位。
    pub fn reload(&mut self, cx: &mut App) {
        let Some(path) = self.path.clone() else { return; };
        let scratch = self.scratch.clone();
        self.close(cx);
        self.loader = Some(Loader::new(path.clone(), scratch.clone()));
        self.path = Some(path);
        self.channels = [true; 4];
    }

    /// 打开一条折叠出来的图片序列：逐帧解码成多帧 Clip，走现成的播放条。
    pub fn open_sequence(&mut self, files: Vec<PathBuf>, scratch: PathBuf, cx: &mut App) {
        self.close(cx);
        self.path = files.first().cloned();
        self.scratch = scratch;
        self.channels = [true; 4];
        self.is_sequence = true;
        self.sequence_paths=files.clone();
        self.fps = crate::sequence::DEFAULT_FPS;
        self.loader = Some(Loader::spawn(move |cancel| {
            preview::sequence_clip(&files, crate::sequence::DEFAULT_FPS, cancel).map(Loaded::Image)
        }));
    }
    /// 换帧率只重排时间轴，不重新解码磁盘。
    ///
    /// `fps <= 0` = 回到「原速」：GIF 用每帧自带的时长（它自己的默认帧率）。
    /// 这里改的只是查看器里的这一份 Clip，卡片悬停预览是独立解码的，不受影响。
    fn set_fps(&mut self, fps: f32) {
        self.fps = fps.max(0.0);
        if let Some(clip) = &mut self.clip {
            if self.fps <= 0.0 {
                if let Some(ends) = &self.original_ends { clip.ends = ends.clone(); }
                clip.description = format!("GIF {} 帧 · 逐帧原始时长", clip.frames.len());
            } else {
                let step = Duration::from_secs_f32(1.0 / self.fps);
                clip.ends = (1..=clip.frames.len()).map(|i| step * i as u32).collect();
                clip.description = format!(
                    "{} · {} 帧 · {:.0} fps",
                    if self.is_sequence { "图片序列" } else { "GIF" },
                    clip.frames.len(),
                    self.fps,
                );
            }
        }
        self.position = Duration::ZERO;
        self.uploaded = None;
        self.last = Some(Instant::now());
    }
    /// 多帧动画（GIF）：查看器里才有「改帧率 / 原速」这一档，静态图没有。
    fn gif_frames(&self) -> bool {
        !self.is_sequence && self.clip.as_ref().is_some_and(|clip| clip.frames.len() > 1)
    }

    // ---------------------------------------------------------------- 文本预览
    // 文本面板要能「选中一段 + 复制」和「Ctrl+滚轮放大」：GPUI 没有可选中的文本
    // 元素，所以选中自己做 —— 但与最初按整行不同，这里按**字符**记位置，
    // 单击放光标、拖动选一段、点文字右侧空白取消选择（用户：「和文本工具一样」）。

    /// 文本字号（`derive(Default)` 给的是 0，这里兜回默认 13）。
    fn text_size(&self) -> f32 {
        if self.text_font <= 0. { 13. } else { self.text_font }
    }
    /// 行高跟着字号走，1.85 倍是这张等宽字体看着最舒服的行距。
    fn text_row_h(&self) -> f32 {
        (self.text_size() * 1.85).round().max(14.)
    }
    /// Ctrl+滚轮：字号 ±1，范围 9~30。
    fn zoom_text(&mut self, step: f32) {
        self.text_font = (self.text_size() + step).clamp(9., 30.);
    }
    /// 面板上一共有几行（文本用 `text_rows`，压缩包目录用 `rows`）。
    fn row_count(&self) -> usize {
        if self.text_rows.is_empty() { self.rows.len() } else { self.text_rows.len() }
    }
    /// 第 `row` 行的纯内容（不含行号）。文本走 `text_rows`，压缩包目录走 `rows`。
    fn piece_at(&self, row: usize) -> String {
        if let Some(text_row) = self.text_rows.get(row) {
            text_row.piece.clone()
        } else {
            self.rows.get(row).map(|row| row.to_string()).unwrap_or_default()
        }
    }
    /// 选区两端按（行, 列）排好序；没有锚点返回 None。
    fn ordered_selection(&self) -> Option<(Caret, Caret)> {
        let anchor = self.sel_anchor?;
        let end = self.sel_end.unwrap_or(anchor);
        let total = self.row_count();
        if total == 0 { return None; }
        let clamp = |caret: Caret| Caret { row: caret.row.min(total - 1), col: caret.col };
        let (a, b) = (clamp(anchor), clamp(end));
        Some(if (a.row, a.col) <= (b.row, b.col) { (a, b) } else { (b, a) })
    }
    /// 真有一段被选中（单击放光标不算）。
    fn has_selection(&self) -> bool {
        self.ordered_selection().is_some_and(|(a, b)| a != b)
    }
    /// 第 `row` 行要涂高亮的字符区间（闭开 `[起, 止)`）；不在选区返回 None。
    fn row_span(&self, row: usize) -> Option<(usize, usize)> {
        if !self.has_selection() { return None; }
        let (a, b) = self.ordered_selection()?;
        if row < a.row || row > b.row { return None; }
        let len = self.piece_at(row).chars().count();
        let start = if row == a.row { a.col.min(len) } else { 0 };
        let end = if row == b.row { b.col.min(len) } else { len };
        Some((start, end))
    }
    /// 选中的内容：按字符截取，跨行用 `\n`，被折开的续行直接接上（和原来一致）。
    fn selection_text(&self) -> Option<String> {
        if !self.has_selection() { return None; }
        let (a, b) = self.ordered_selection()?;
        let mut out = String::new();
        for row in a.row..=b.row {
            let (start, end) = self.row_span(row)?;
            if !out.is_empty() && self.text_rows.get(row).is_none_or(|r| !r.continuation) {
                out.push('\n');
            }
            let piece = self.piece_at(row);
            out.extend(piece.chars().skip(start).take(end.saturating_sub(start)));
        }
        Some(out)
    }
    /// 单击放光标（不产生选区），`Shift` 时以原锚点扩选。
    fn place_caret(&mut self, caret: Caret, extend: bool) {
        if !extend || self.sel_anchor.is_none() { self.sel_anchor = Some(caret); }
        self.sel_end = Some(caret);
    }
    fn clear_selection(&mut self) {
        self.sel_anchor = None;
        self.sel_end = None;
    }
    fn select_all_text(&mut self) {
        let total = self.row_count();
        if total == 0 { return; }
        let last_len = self.piece_at(total - 1).chars().count();
        self.sel_anchor = Some(Caret { row: 0, col: 0 });
        self.sel_end = Some(Caret { row: total - 1, col: last_len });
    }
    /// LUT 三态：效果 / 原图靠 swap 切当前 Clip，并排只切渲染路径。
    fn set_lut_view(&mut self, view: LutView) {
        self.lut_view = view;
        if view == LutView::Split { return; }
        let want_original = view == LutView::Original;
        if self.lut_original != want_original {
            std::mem::swap(&mut self.clip, &mut self.lut_other);
            self.lut_original = want_original;
        }
        self.uploaded = None;
        self.last = Some(Instant::now());
    }
    fn upload(&mut self, pixels: RgbaImage, cx: &mut App) {
        if self.pano_video {
            // 视频每帧都是一张新的球面源图：转换 + 标脏，重投交给 28ms 限流。
            match Self::video_equirect(&pixels, if self.pano_layout_forced { Some(self.pano_layout) } else { None }) {
                Ok(source) => { self.pano_src = Some(source); self.pano_dirty = true; }
                Err(error) => {
                    self.toast = Some((error, Instant::now()));
                    self.pano_video = false; self.pano_on = false; self.pano_src = None;
                }
            }
            self.last_video_frame = Some(Arc::new(pixels));
            return;
        }
        self.upload_raw(pixels, cx);
    }
    fn upload_raw(&mut self, pixels: RgbaImage, cx: &mut App) {
        self.release_image(cx);
        self.shown = pixels.dimensions();
        self.image = Some(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(pixels)])));
    }
    /// 播放器给的 **BGRA** 帧 → 等距柱面 RGBA 源图。
    ///
    /// **不限分辨率、不拒格式**：2:1 按经纬图，其余（16:9 等）按双鱼眼摊开
    /// （360 相机原始素材就是两只圆盘；按经纬图投会把两个圆盘的接缝留在画面中间）。
    /// 只有用户在下拉里**明确**选了「平板图」才报错 —— 平板图确实没有球面信息。
    fn video_equirect(frame: &RgbaImage, forced: Option<crate::pano::Layout>) -> Result<RgbaImage, String> {
        let mut rgba = frame.clone();
        for pixel in rgba.pixels_mut() { pixel.0.swap(0, 2); }
        let (w, h) = rgba.dimensions();
        // 只挡「源图大到没意义」的情况（超过 4096 长边在 CPU 上采样只剩缓存抖动），
        // 输出分辨率本来就由视口决定，这里不是画质限制。
        if w.max(h) > 4096 {
            let scale = 4096.0 / w.max(h) as f32;
            rgba = image::imageops::resize(&rgba, ((w as f32 * scale) as u32).max(2), ((h as f32 * scale) as u32).max(2), image::imageops::FilterType::Triangle);
        }
        let layout = match forced {
            Some(layout) => layout,
            // 视频帧来自播放器：已按预览上限缩放，宽高比不足以反推源布局。
            // **一律按等距柱面照投**：以前把 16:9 猜成双鱼眼再摊平，会在画面
            // 中间凭空造出两眼拼接的半透明重影带（用户 2026-11-21 第三次反馈
            // 「全景视频接缝还是老样子」）。真双鱼眼素材由用户在 360 菜单里
            // 显式指定源布局，走上面的 forced 分支，不让程序替他赌。
            None => crate::pano::Layout::Equirect,
        };
        if !layout.is_spherical() {
            return Err("源投影选了「平板图」，它不含球面信息，360 用不了".into());
        }
        let source = if layout == crate::pano::Layout::Equirect {
            rgba
        } else {
            crate::pano::convert(&rgba, layout, crate::pano::Layout::Equirect)?
        };
        // 背面 u=0/1 的两镜头曝光断层在这里羽化掉；无缝的源图原样返回。
        Ok(crate::pano::heal_equirect_seam_owned(source))
    }
    /// 从 `base` 重算显示像素：先变换（旋转 / 镜像），再套通道开关。
    /// 切通道、转图都从这里重来，来回点不会把画面越改越花。
    /// 改曝光：只把缓存的线性数据重新色调映射一遍，**不重读文件、不写盘**。
    pub(crate) fn set_exposure(&mut self, ev: f32, cx: &mut App) {
        let ev = ev.clamp(-6.0, 6.0);
        self.hdr_ev = ev;
        let Some(hdr) = &self.hdr else { return };
        let image = hdr.finish(ev).to_rgba8();
        self.base = Some(Arc::new(image));
        self.rebuild(cx);
    }

    pub(crate) fn current_exposure(&self) -> f32 { self.hdr_ev }
    pub(crate) fn has_hdr(&self) -> bool { self.hdr.is_some() }


    fn rebuild(&mut self, cx: &mut App) {
        let Some(base) = self.base.clone() else {
            self.release_image(cx);
            return;
        };
        if self.pano_on && self.pano_src.is_some() {
            self.rebuild_pano(cx);
            return;
        }
        let transformed = self.edit.apply(&base);
        let pixels = edit::with_channels(&transformed, self.channels);
        let pixels = if self.crop.is_some() && self.crop_angle != 0. {
            let (w,h) = pixels.dimensions();
            let scale = (1600. / w.max(h) as f32).min(1.);
            let preview = if scale < 1. {
                image::imageops::thumbnail(&pixels,(w as f32*scale).round().max(1.) as u32,(h as f32*scale).round().max(1.) as u32)
            } else { pixels };
            edit::white_rotate(&preview,self.crop_angle)
        } else {pixels};
        self.upload(pixels, cx);
        self.uploaded = None;
    }
    fn accept(&mut self, loaded: Loaded, cx: &mut App) {
        self.error = None;
        match loaded {
            Loaded::Image(mut clip) => {
                // EXR/HDR：把线性数据留下来，曝光滑块改它就行。
                self.hdr = clip.hdr.take();
                // 不重置 `hdr_ev`：首次加载时它是 0.0（struct 默认值）；
                // 从 EXR 切换到另一个 EXR 时保留用户设置。
                self.exposure_open = false;
                if clip.frames.len() == 1 {
                    self.base = Some(Arc::new(clip.frames[0].clone()));
                    self.channels = [true; 4];
                    self.edit = Transform::IDENTITY;
                    self.rebuild(cx);
                }
                // GIF：记住它自己的每帧时长（「原速」用），默认就按它播。
                if !self.is_sequence && clip.frames.len() > 1 {
                    self.original_ends = Some(clip.ends.clone());
                    self.fps = 0.0;
                }
                self.clip = Some(clip);
            }
            Loaded::Text(text) => {
                let rows = text_rows(&text.text);
                self.rows = Arc::new(rows.iter().map(|row| row.display.clone()).collect());
                self.text_rows = Arc::new(rows);
                self.sel_anchor = None;
                self.sel_end = None;
                self.text = Some(text);
            }
            Loaded::Archive { items, total } => {
                self.archive_count = Some(total);
                self.rows = Arc::new(items.iter().map(|(name, size)| SharedString::from(format!("{}    {}", crate::backend::human_size(*size), name))).collect());
            }
            Loaded::Media(info) => {
                if let Some(path) = &self.path {
                    match Player::open(path, info) {
                        Ok(mut player) => {
                            // 预览窗里先停在第一帧（用户点播放才动）。
                            if self.paused_preview { player.set_paused(true); }
                            // 纯音频：整条 PCM 交给可视化（后台解码，不卡界面）。
                            if !player.has_video {
                                self.viz = Some(crate::audio_viz::AudioViz::spawn(path.clone()));
                            }
                            self.player = Some(player);
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
            }
            Loaded::Pdf {mut clip,count,..} => {
                self.pdf=Some(pdf_reader::Reader::new(count,clip.frames.remove(0)));
            }
            Loaded::Model { mesh } => {
                let path = self.path.clone().unwrap_or_default();
                let (model, error) = ModelView::from_mesh(mesh, &path);
                self.model = Some(model);
                if let Some(error) = error { self.error = Some(error); }
                self.viewport.set(Bounds::default());
                // 有动画的模型先算一帧姿态（clip_time=0），否则首帧画的是绑定姿势。
                if let Some(model) = &mut self.model { model.update_pose(); }
            }
            Loaded::Lut { original, mapped, summary } => {
                let upload = |clip: &Clip| Arc::new(RenderImage::new(
                    smallvec::smallvec![image::Frame::new(clip.frames[0].clone())]
                ));
                self.lut_pair = Some((upload(&original), upload(&mapped)));
                self.clip = Some(mapped); self.lut_other = Some(original); self.summary = summary;
                self.lut_view = LutView::Mapped; self.lut_original = false; self.uploaded = None;
            }
        }
        self.last = Some(Instant::now());
        self.scroll = UniformListScrollHandle::new();
    }
    pub fn set_volume(&mut self, volume:f32) {if let Some(player)=&mut self.player{player.set_volume(volume);}}
    #[cfg(debug_assertions)]
    pub fn probe(&self)->serde_json::Value {serde_json::json!({"has_image":self.image.is_some(),"pdf_page":self.pdf.as_ref().map(|p|p.current()),"path":self.path,"editable":self.editable(),"player":self.player.as_ref().map(|p|p.probe()),"crop":self.crop.is_some(),"quarter":self.edit.quarter,"mirrored":self.edit.mirrored,"channels":self.channels,"zoom":self.zoom,"error":self.error,"show_frames":self.show_frames})}
    pub fn tick(&mut self, now: Instant, cx: &mut App) -> bool {
        let mut changed = false;
        if let Some(error) = self.draw_error.borrow_mut().take() { self.error = Some(error); changed = true; }
        if self.save_job.is_some() || self.frame_job.is_some() {
            // 保存中不按 2.6 秒清提示：全分辨率写盘要几秒，提示得一直在。
            changed = true;
        } else if let Some((_, born)) = &self.toast {
            if now.saturating_duration_since(*born) > Duration::from_millis(2600) { self.toast = None; changed = true; }
            else { changed = true; }
        }
        let ready = self.loader.as_ref().and_then(|loader| match loader.rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Disconnected) => Some(Err("预览解码线程意外退出".into())),
            Err(mpsc::TryRecvError::Empty) => None,
        });
        // 后台写盘回来了：成功就换新图重载，失败把裁切框放回去（能改框重试）。
        // 探针：`CUBBY_GPUI_ROTATE_PROBE=1` 打开第一张图后自动右转一次，
        // 用来核验「旋转会写回原图」（尺寸会从 W×H 变成 H×W）。
        if std::env::var_os("CUBBY_GPUI_ROTATE_PROBE").is_some()
            && !PROBE_ROTATED.load(std::sync::atomic::Ordering::Relaxed)
            && self.base.is_some()
            && self.editable()
            && self.save_job.is_none()
            && self.edit.is_identity()
        {
            PROBE_ROTATED.store(true, std::sync::atomic::Ordering::Relaxed);
            let next = self.edit.rotate_cw();
            self.nudge_geometry(next, cx);
            changed = true;
        }
        // 旋转 / 翻转的待写盘：停手 350ms 才动手，连点只写一次。
        if let Some(at) = self.pending_geometry {
            if self.save_job.is_none() && now.saturating_duration_since(at) > Duration::from_millis(350) {
                self.pending_geometry = None;
                if let (Some(path), true) = (self.path.clone(), self.editable()) {
                    self.save_job = Some(edit::SaveJob::spawn(path, None, self.edit, self.channels, true));
                    self.toast = Some(("正在写入原图…".into(), Instant::now()));
                }
            }
            changed = true;
        }
        let saved = self.save_job.as_ref().and_then(|job| job.poll());
        if let Some(result) = saved {
            self.save_job = None;
            match result {
                Ok((message, written)) => {
                    self.edit = Transform::IDENTITY;
                    self.crop_rect_backup = None;
                    self.crop_angle = 0.;
                    self.files_changed = true;
                    self.changed_paths.push(written);
                    self.toast = Some((message, Instant::now()));
                    // 覆盖原图后查看器里还是旧图；重新解一遍才看得到裁切结果。
                    if let Some(path) = self.path.clone() {
                        self.loader = Some(Loader::new(path, self.scratch.clone()));
                    }
                }
                Err(error) => {
                    if let Some(rect) = self.crop_rect_backup.take() {
                        let mut draft = CropDraft::new();
                        draft.rect = rect;
                        self.crop = Some(draft);
                    }
                    self.toast = Some((error, Instant::now()));
                }
            }
            changed = true;
        }
        // 「当前帧保存为图像」的后台任务回来了：成功就提示路径并让网格把新文件刷出来。
        if let Some(result) = self.frame_job.as_ref().and_then(|job| job.poll()) {
            self.frame_job = None;
            match result {
                Ok(path) => {
                    self.toast = Some((format!("已保存：{}", path.display()), Instant::now()));
                    self.files_changed = true;
                    self.changed_paths.push(path);
                }
                Err(error) => self.toast = Some((format!("保存失败：{error}"), Instant::now())),
            }
            changed = true;
        }
        if let Some(result) = ready {
            self.loader = None;
            match result { Ok(loaded) => self.accept(loaded, cx), Err(error) => self.error = Some(error) }
            self.last = Some(now); changed = true;
        }
        let area=self.area();
        if let (Some(pdf),Some(path))=(&mut self.pdf,&self.path) {
            return pdf.tick(area,path,cx) || changed;
        }
        if self.pano_active() && self.pano_area != Some(self.area()) {
            self.pano_dirty = true;
        }
        let elapsed = self.last.replace(now).map(|last| now.saturating_duration_since(last)).unwrap_or_default();
        // 音频可视化要用的三个值先从播放器里抄出来（借用 `self.player` 的块结束后
        // 才能再借 `self.viz`，所以不能写在那块里面）。
        let mut audio_state: Option<(bool, f64, f64)> = None;
        if let Some(player) = &mut self.player {
            let running = !player.is_paused() && !player.ended;
            let mut pixels = player.tick();
            if running && self.range_handle.is_none() && self.scrub.is_none() && player.error.is_none() {
                if let Some((a,b))=self.play_range.filter(|_| !self.cutting) {
                    let (from,to)=(a*player.duration,b*player.duration);
                    if to>from && (player.ended || player.position()>=to || player.position()+0.0001<from) {
                        player.seek(from);
                        player.set_paused(false);
                        pixels=None;
                    }
                }
            }
            self.paused = player.is_paused();
            if let Some(error) = player.error.clone() {
                if self.error.as_ref() != Some(&error) { self.error = Some(error); changed = true; }
            }
            let position = player.position();
            let duration = player.duration;
            if let Some(pixels) = pixels {
                if self.pano_video { self.last_video_frame = Some(Arc::new(pixels.clone())); }
                self.upload(pixels, cx); changed = true;
                self.shown_frames = self.shown_frames.wrapping_add(1);
            }
            changed |= running;
            audio_state = Some((running, position, duration));
            if *PLAY_TRACE.get_or_init(|| std::env::var_os("CUBBY_GPUI_PLAY_TRACE").is_some()) {
                use std::io::Write;
                let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
                if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true)
                    .open(std::env::temp_dir().join("cubby-play.txt")) {
                    let _ = writeln!(file, "{ms}\t{position:.4}\t{}\t{}", self.shown_frames, running as u8);
                }
            }
        } else if self.base.is_none() {
            self.advance(elapsed);
            let next = self.clip.as_ref().and_then(|clip| {
                let index = clip.index(self.position);
                (self.uploaded != Some(index)).then(|| (index, clip.frames[index].clone()))
            });
            if let Some((index, pixels)) = next { self.upload(pixels, cx); self.uploaded = Some(index); changed = true; }
        }
        // 音频可视化：播放中每帧重画；暂停时只在样式 / 尺寸变了、位置被拖动过、
        // 或沙粒还在落时画。
        if let Some((running, position, duration)) = audio_state {
            let area = self.area();
            if let Some(viz) = &mut self.viz {
                if viz.poll() { changed = true; }
                if viz.ready() && (running || viz.needs(position)) {
                    if viz.render(position, duration, area, cx) { changed = true; }
                }
            }
        }
        // 重投放在取帧之后：视频来了新帧，同一拍就能把它投出来，不多等一帧。
        // 投影已经是按行分多线程（1280×720 约 3 ms），不用再压 28 ms 的限流。
        if self.pano_on && self.pano_dirty {
            self.rebuild_pano(cx);
            changed = true;
        }
        let (area_w,area_h) = self.area();
        let dpi = self.viewport_scale.get().max(1.);
        let model_area = (area_w*dpi,area_h*dpi);
        if let Some(model) = &mut self.model {
            let loaded = model.env_load.as_ref().and_then(|rx| match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("环境图读取中断".into())),
                Err(mpsc::TryRecvError::Empty) => None,
            });
            if let Some(result) = loaded {
                model.env_load = None;
                match result {
                    Ok((path,env)) => {
                        model.env_path = Some(path);
                        model.environment = Some(env);
                        model.light_preset = 4;
                        model.exposure = 1.;
                        model.invalidate();
                    }
                    Err(e) => self.toast = Some((e,Instant::now())),
                }
                changed = true;
            }
            if area_w<4. || area_h<4. { return true; }
            let dims = model_render_size(model_area);
            if dims != model.viewport_size {
                model.viewport_size=dims;
                model.dirty=true;
            }
            // 骨架动画：按墙钟推进时间，算出当前姿态的顶点，再交给渲染线程。
            changed |= model.advance_clip(elapsed);
            // 时间轴同步音频：动画进度变了一拍就对一次音轨（内部按漂移节流）。
            if model.sync_audio.is_some() { model.sync_audio_tick(); }
            let result = model.rx.as_ref().and_then(|rx| match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("模型渲染线程意外退出".into())),
                Err(mpsc::TryRecvError::Empty) => None,
            });
            if let Some(result) = result {
                model.rx = None;
                match result {
                    Ok(pixels) => {
                        // Discard frames from a previous viewport aspect while the panel is resizing.
                        if pixels.dimensions() == dims {
                            self.shown = pixels.dimensions();
                            self.clip=Some(Clip {frames:vec![pixels],ends:vec![Duration::from_secs(1)],description:"3D 模型".into(),hdr:None});
                            self.uploaded = None;
                        } else {model.dirty=true;}
                    }
                    Err(error) => self.error = Some(error),
                }
                changed = true;
            }
            if let Some((width, height)) = model.begin_frame() {
                // 有骨架时用变形后的顶点；无动画时 pose 为 None，直接画原网格。
                let mesh = model.posed.clone().unwrap_or_else(|| model.mesh.clone());
                // 材质显隐 / UV 棋盘格：在渲染副本上做，不改资源数据。
                let mesh = if model.uv_checker || !model.hidden_materials.is_empty() {
                    Arc::new(mesh.inspection_view(&model.hidden_materials, model.uv_checker))
                } else { mesh };
                let camera = model.camera; let mode = model.mode;
                let show_bones = model.show_bones;
                let selected_joint = model.selected_joint;
                let (bone_segments, joint_nodes) = if show_bones {
                    model.mesh.armature.as_ref().map(|armature| {
                        let local = armature.sample(model.clip_index, model.clip_time);
                        (armature.bone_segments(&local), armature.node_positions(&local))
                    }).unwrap_or_default()
                } else { (Vec::new(), Vec::new()) };
                let environment = model.environment.clone();
                let env_background = model.env_background;
                let ground = model.ground; let exposure = model.exposure;
                let mut tuning = model.tuning;
                tuning.unlit = model.light_preset == 3;
                let selected_triangle = model.selected.as_ref().map(|hit| hit.triangle);

                let (tx, rx) = mpsc::channel(); model.rx = Some(rx);
                std::thread::spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let options = serpent_model::RenderOptions {
                            width, height, camera, mode,
                            environment: environment.as_deref(), env_background,
                            background: [28, 30, 34], ground, exposure, tuning,
                        };
                        // 先试 WebGPU（DX12/Metal/Vulkan，不碰 OpenGL）；
                        // 没有可用 GPU 才回退 CPU 软光栅，预览不会因此消失。
                        let mut pixels = match crate::model_gpu::render(&mesh, &options) {
                            Some(pixels) => pixels,
                            None => serpent_model::render(&mesh, &options),
                        };
                        if !bone_segments.is_empty() {
                            draw_bone_overlay(&mut pixels, &bone_segments, &camera);
                            draw_joint_labels(&mut pixels, &joint_nodes, &camera, selected_joint);
                        }
                        if let Some(triangle) = selected_triangle {
                            draw_selection_overlay(&mut pixels, &mesh, triangle, &camera);
                        }
                        for pixel in pixels.pixels_mut() { pixel.0.swap(0, 2); }
                        pixels
                    })).map_err(|_| "模型渲染失败".to_string());
                    let _ = tx.send(result);
                });
            }
        }
        changed
    }
    fn animated(&self) -> bool { self.player.is_some() || self.clip.as_ref().is_some_and(|clip| clip.frames.len() > 1) }
    fn editable(&self) -> bool { self.base.is_some() && !self.path.as_ref().is_some_and(|p|matches!(crate::render::ext_of(p).as_str(),"blend"|"blend1"|"sbsar")) && self.player.is_none() && self.pdf.is_none() && self.model.is_none() && self.lut_other.is_none() }
    fn advance(&mut self, elapsed: Duration) {
        if let Some(clip) = &self.clip {
            if !self.paused && clip.frames.len() > 1 {
                let d=clip.duration().as_secs_f64();
                let (a,b)=self.play_range.filter(|_| !self.cutting).unwrap_or((0.,1.));
                let (from,to)=(d*a,d*b);
                if to<=from {return}
                let t=self.position.as_secs_f64();
                let at=if t<from || t>=to {from} else {from+(t-from+elapsed.as_secs_f64()).rem_euclid(to-from)};
                self.position=Duration::from_secs_f64(at);
            }
        }
    }
    fn toggle(&mut self) {
        if let Some(player) = &mut self.player { player.toggle(); self.paused = player.is_paused(); }
        else if self.animated() { self.paused = !self.paused; }
        self.last = Some(Instant::now());
    }
    pub(crate) fn set_paused(&mut self, paused: bool) {
        if let Some(player) = &mut self.player { player.set_paused(paused); }
        self.paused = paused; self.last = Some(Instant::now());
    }
    fn step(&mut self, delta: isize) {
        if let Some(player) = &mut self.player { player.step(delta); self.paused = player.is_paused(); return; }
        if let Some(clip) = &self.clip {
            if clip.frames.len() <= 1 { return; }
            let index = (clip.index(self.position) as isize + delta).rem_euclid(clip.frames.len() as isize) as usize;
            self.position = if index == 0 { Duration::ZERO } else { clip.ends[index - 1] }; self.paused = true;
        }
    }
    fn duration(&self) -> f64 { self.player.as_ref().map(|p| p.duration).or_else(|| self.clip.as_ref().map(|c| c.duration().as_secs_f64())).unwrap_or(0.) }
    fn seconds(&self) -> f64 { self.player.as_ref().map(|p| p.position()).unwrap_or(self.position.as_secs_f64()) }
    /// 当前显示位置换算成「第几帧 / 共几帧」。
    ///
    /// 视频用播放器的实际解码帧率（`effective_fps`，和看到的一帧一帧对得上），
    /// GIF / 序列直接数 `clip` 的帧。拖时间轴时按 `scrub` 预览目标帧。
    fn frame_positions(&self) -> (usize, usize) {
        if let Some(clip) = &self.clip {
            let total = clip.frames.len();
            if total == 0 { return (0, 0); }
            let position = self.scrub.map(|ratio| clip.duration().mul_f64(ratio)).unwrap_or(self.position);
            return ((clip.index(position) + 1).min(total), total);
        }
        let Some(player) = &self.player else { return (0, 0) };
        let fps = player.effective_fps().max(1.);
        let total = (player.duration * fps).round().max(1.) as usize;
        let position = self.scrub.map(|ratio| player.duration * ratio).unwrap_or_else(|| self.seconds());
        (((position * fps).round().max(0.) as usize + 1).min(total), total)
    }
    fn seek(&mut self, ratio: f64) {
        if !ratio.is_finite() { return; }
        if let Some(player) = &mut self.player { if player.duration > 0. { player.seek(player.duration * ratio.clamp(0., 1.)); } }
        else if let Some(clip) = &self.clip { self.position = clip.duration().mul_f64(ratio.clamp(0., 1.)); }
        self.last = Some(Instant::now());
    }
    fn scrub_at(&self, x: Pixels) -> f64 {
        let bounds = self.timeline.get();
        ((f32::from(x - bounds.origin.x) / f32::from(bounds.size.width).max(1.)) as f64).clamp(0., 1.)
    }
    fn finish_scrub(&mut self) {
        if self.range_handle.take().is_some() {
            if let Some((a,b))=self.play_range.filter(|_| !self.cutting) {
                let time=self.seconds();
                if time<a*self.duration() || time>=b*self.duration() {self.seek(a);}
            }
            self.set_paused(self.scrub_paused);
            return
        }
        if let Some(ratio) = self.scrub.take() { self.seek(ratio); self.set_paused(self.scrub_paused); }
    }
    fn area(&self) -> (f32, f32) { let b = self.viewport.get(); (f32::from(b.size.width).max(1.), f32::from(b.size.height).max(1.)) }
    fn dimensions(&self) -> (u32, u32) {
        if let Some(base) = &self.base { let size=self.edit.output_size(base.dimensions()); return if self.crop.is_some() {edit::rotated_size(size,self.crop_angle)} else {size}; }
        self.player.as_ref().map(|p| p.dimensions()).or_else(|| self.clip.as_ref().map(|c| c.frames[0].dimensions())).unwrap_or((0, 0))
    }
    fn pano_active(&self) -> bool { self.pano_on && (self.pano_src.is_some() || self.pano_video) }
    fn scale(&self, area: (f32, f32)) -> f32 {
        // 缩放倍率是「每个**贴图**像素占多少逻辑像素」，渲染按同一份尺寸乘，
        // 所以这里必须用 `shown`（上传的那张图）而不是 `dimensions()`（原图）。
        self.zoom.unwrap_or_else(|| fit_scale(self.shown_dims(), area))
    }
    /// 上传到 GPU 的贴图尺寸；还没上传时退回原图尺寸。
    fn shown_dims(&self) -> (u32, u32) {
        if self.shown.0 > 0 && self.shown.1 > 0 { self.shown } else { self.dimensions() }
    }
    fn zoom_by(&mut self, factor: f32) {
        if let Some(model) = &mut self.model { model.camera.zoom(1. / factor); model.invalidate(); return; }
        let old = self.scale(self.area()); let new = (old * factor).clamp(0.01, 32.);
        self.pan = (self.pan.0 * new / old, self.pan.1 * new / old); self.zoom = Some(new);
    }
    fn reset_view(&mut self) {
        self.zoom = None; self.pan = (0., 0.);
        if let Some(model) = &mut self.model { model.camera.reset(&model.mesh.bounds()); model.invalidate(); }
    }

    /// 视口点击 → 拾取当前 posed 网格最近的面。
    ///
    /// `point` 是视口内的逻辑坐标；用和 `render_model_media` 里 `img` 完全一致的
    /// `fit_scale` + 居中 + pan 把点击位置反算成渲染图像素，再投射射线。
    /// 模型没有 `zoom`（滚轮改的是相机距离），所以缩放倍率就是 `fit_scale`。
    fn model_pick(&mut self, point: Point<Pixels>) -> bool {
        let Some(model) = &self.model else { return false };
        let (iw, ih) = self.shown_dims();
        let (iw, ih) = (iw.max(1), ih.max(1));
        let area = self.area();
        if self.shown.0 == 0 { return false; }
        let scale = fit_scale((iw, ih), area);
        if scale <= 0. { return false; }
        let pw = iw as f32 * scale;
        let ph = ih as f32 * scale;
        let left = (area.0 - pw) / 2. + self.pan.0;
        let top = (area.1 - ph) / 2. + self.pan.1;
        let origin = self.viewport.get().origin;
        let x = (f32::from(point.x - origin.x) - left) / scale;
        let y = (f32::from(point.y - origin.y) - top) / scale;
        if x < 0. || y < 0. || x >= iw as f32 || y >= ih as f32 { return false; }
        let mesh = model.posed.clone().unwrap_or_else(|| model.mesh.clone());
        let hit = serpent_model::pick::pick(&mesh, &model.camera, x, y, iw, ih);
        let has = hit.is_some();
        if let Some(model) = &mut self.model {
            model.selected = hit;
            model.invalidate();
        }
        has
    }

    /// 聚焦到拾取到的面：把相机目标移到命中点，距离收到包围球半径的一小段。
    fn model_focus_selected(&mut self) {
        let Some(model) = &mut self.model else { return };
        let Some(hit) = &model.selected else { return };
        model.camera.target = hit.point;
        model.camera.distance = (model.mesh.bounds().radius().max(1e-3) * 0.9).max(1e-2);
        model.invalidate();
    }

    fn turn_page(&mut self, delta:isize) {
        if let Some(pdf)=&mut self.pdf {pdf.turn(delta);}
    }

    // ---------------------------------------------------------------- 360 全景

    /// 打开 360：把当前画面换成等距柱面源图（非球面布局先转过来），再投第一张。
    pub fn enable_pano(&mut self, cx: &mut App) {
        if self.player.as_ref().is_some_and(|p| p.has_video) {
            self.pano_on = true;
            self.pano_video = true;
            self.pano_layout_forced = false;
            self.pano_layout = crate::pano::Layout::Equirect;
            self.pano_view = crate::pano::View::default();
            self.dimensions_edit=None; self.crop = None; self.zoom = None; self.pan = (0., 0.);
            if let Some(frame) = self.last_video_frame.clone() {
                match Self::video_equirect(&frame, None) {
                    Ok(source) => { self.pano_src = Some(source); self.rebuild_pano(cx); }
                    Err(error) => {
                        self.toast = Some((error, Instant::now()));
                        self.pano_on = false; self.pano_video = false;
                    }
                }
            }
            return;
        }
        let Some(base) = self.base.clone() else { return };
        let transformed = self.edit.apply(&base);
        let mut rgba = transformed;
        for pixel in rgba.pixels_mut() { pixel.0.swap(0, 2); }
        // 猜不出球面布局就**按球面投影处理**（和 egui 版 `pano_toggle` 一致：
        // 那里也是 `Flat → Equirect` 兜底）。用户要的是「和之前一样」，
        // 不是弹个「用不了」把 360 关掉。
        let guess = crate::pano::guess_layout(&rgba);
        let layout = if guess.is_spherical() { guess } else { crate::pano::Layout::Equirect };
        let equirect = match crate::pano::convert(&rgba, layout, crate::pano::Layout::Equirect) {
            Ok(image) => image,
            Err(error) => {
                self.toast = Some((error, Instant::now()));
                return;
            }
        };
        self.pano_layout = layout;
        // 和视频走同一条收尾：只在左右边缘真有曝光断层时才羽化，无缝原样返回。
        self.pano_src = Some(crate::pano::heal_equirect_seam_owned(equirect));
        self.pano_on = true;
        self.pano_video = false;
        self.pano_layout_forced = false;
        self.dimensions_edit=None; self.crop = None;
        self.zoom = None;
        self.pan = (0., 0.);
        self.pano_view = crate::pano::View::default();
        self.rebuild_pano(cx);
    }
    /// 换源布局：重新从原图转一次等距柱面。
    fn set_pano_layout(&mut self, layout: crate::pano::Layout, cx: &mut App) {
        if self.pano_video {
            self.pano_layout = layout;
            self.pano_layout_forced = true;
            self.pano_on = true;
            if let Some(frame) = self.last_video_frame.clone() {
                match Self::video_equirect(&frame, Some(layout)) {
                    Ok(source) => { self.pano_src = Some(source); self.rebuild_pano(cx); }
                    Err(error) => self.toast = Some((error, Instant::now())),
                }
            }
            return;
        }
        let Some(base) = self.base.clone() else { return };
        let transformed = self.edit.apply(&base);
        let mut rgba = transformed;
        for pixel in rgba.pixels_mut() { pixel.0.swap(0, 2); }
        match crate::pano::convert(&rgba, layout, crate::pano::Layout::Equirect) {
            Ok(image) => {
                self.pano_layout = layout;
                self.pano_layout_forced = true;
                self.pano_src = Some(image);
                self.pano_on = true;
                self.rebuild_pano(cx);
            }
            Err(error) => self.toast = Some((error, Instant::now())),
        }
    }
    /// 按视口尺寸重投一张。
    ///
    /// **按视口原尺寸投，不再压到长边 1280**（用户：「全景视频不应该设置限制」）。
    /// 投影已经按行分多线程：1280×720 ≈ 3 ms、1640×1080 ≈ 6 ms，吃得下。
    fn rebuild_pano(&mut self, cx: &mut App) {
        let Some(src) = self.pano_src.clone() else { return };
        let (area_w, area_h) = self.area();
        // 天花板只防「窗口被拉到 8K」这种极端情况，不是画质限制。
        let width = area_w.clamp(2., 4096.);
        let height = (width * area_h / area_w.max(1.)).clamp(2., 4096.);
        let projected = crate::pano::view_equirect_bgra(&src, self.pano_view, width as u32, height as u32);
        self.upload_raw(projected, cx);
        self.pano_dirty = false;
        self.pano_area = Some((area_w, area_h));
        self.pano_at = Some(Instant::now());
    }
    fn pano_orbit(&mut self, dx: f32, dy: f32) {
        let height = self.area().1;
        self.pano_view.orbit(dx, dy, height);
        self.pano_dirty = true;
    }
    fn pano_zoom(&mut self, scroll: f32) {
        self.pano_view.zoom(scroll);
        self.pano_dirty = true;
    }
    /// 双击回到正前方（和 egui 版一致）。
    fn pano_reset(&mut self) {
        self.pano_view = crate::pano::View::default();
        self.pano_dirty = true;
    }

    // ---------------------------------------------------------------- 视频拖动定位

    /// 在画面上左右拖动改播放位置：记下起点位置，之后按位移换算时间。
    ///
    /// **不暂停**（用户 2026-11-20：「跳进度的时候不要暂停我视频」）：
    /// 拖动时继续播，抬手后从新位置接着放；本来暂停的仍然保持暂停。
    fn seek_begin(&mut self, x: Pixels) {
        let Some(player) = &mut self.player else { return };
        if !player.has_video || player.duration <= 0. { return; }
        self.scrub_paused = player.is_paused();
        let position = player.position();
        self.seek_drag = Some((f32::from(x), position));
        self.scrub = Some((position / player.duration).clamp(0., 1.));
    }
    fn seek_move(&mut self, x: Pixels) {
        let Some((start_x, start)) = self.seek_drag else { return };
        // 拖满一个画面宽 = 走完整条时间轴。
        let span = self.area().0.max(1.);
        let Some(player) = &mut self.player else { return };
        let duration = player.duration;
        if duration <= 0. { return; }
        let target = (start + f64::from((f32::from(x) - start_x) / span) * duration).clamp(0., duration);
        player.seek(target);
        self.scrub = Some((target / duration).clamp(0., 1.));
        self.last = Some(Instant::now());
    }
    fn seek_end(&mut self) {
        if self.seek_drag.take().is_none() { return; }
        self.scrub = None;
        let paused = self.scrub_paused;
        self.set_paused(paused);
    }

    // ---------------------------------------------------------------- 编辑动作

    pub(crate) fn editing_dimensions(&self)->bool { self.crop.is_some() && self.dimensions_edit.is_some() }
    pub(crate) fn close_dimensions(&mut self){ self.dimensions_edit=None; }
    pub(crate) fn apply_dimensions(&mut self,cx:&App)->bool {
        let Some((w,h))=self.dimensions_edit.as_ref().and_then(|f|f.values(cx)) else{return false};
        let (dw,dh)=self.dimensions();
        if w>dw || h>dh {return false;}
        if let Some(c)=&mut self.crop {
            c.rect=pixel_crop(c.rect,(dw,dh),(w,h));
            c.origin=c.rect;
            c.grab=None;
        }
        self.close_dimensions();
        true
    }

    fn begin_crop(&mut self) {
        self.close_dimensions();
        self.zoom = None; self.pan = (0., 0.);
        self.channels_open = false;
        self.crop_angle = 0.;
        self.crop = Some(CropDraft::new());
    }
    /// 指针在视口里的位置 → 画面归一化坐标（可能超出 0..1，交给 `normalize_crop` 收）。
    fn normalize_at(&self, p: Point<Pixels>) -> (f32, f32) {
        let rect = self.image_rect.get();
        let w = f32::from(rect.size.width).max(1.);
        let h = f32::from(rect.size.height).max(1.);
        ((f32::from(p.x - rect.origin.x) / w).clamp(-0.2, 1.2), (f32::from(p.y - rect.origin.y) / h).clamp(-0.2, 1.2))
    }
    fn cancel_crop(&mut self, cx: &mut App) {
        self.dimensions_edit=None; self.crop = None;
        if self.crop_angle != 0. {
            self.crop_angle = 0.;
            self.rebuild(cx);
        }
    }
    fn crop_begin(&mut self, p: Point<Pixels>) {
        self.close_dimensions();
        let point = self.normalize_at(p);
        let Some(draft) = &mut self.crop else { return };
        let grab = edit::hit_handle(draft.rect, point, 0.018);
        draft.origin = draft.rect;
        draft.anchor = point;
        if grab == 9 {
            // 框外按下 = 从这里另起一个新框（拖右下角）。
            draft.rect = [point.0, point.1, point.0, point.1];
            draft.grab = Some(4);
        } else {
            draft.grab = Some(grab);
        }
    }
    fn crop_move(&mut self, p: Point<Pixels>, keep_aspect: bool) {
        let point = self.normalize_at(p);
        let Some(draft) = &mut self.crop else { return };
        let Some(grab) = draft.grab else { return };
        let dx = point.0 - draft.anchor.0;
        let dy = point.1 - draft.anchor.1;
        let [x0, y0, x1, y1] = draft.origin;
        let mut rect = match grab {
            8 => [x0 + dx, y0 + dy, x1 + dx, y1 + dy],
            0 => [x0 + dx, y0 + dy, x1, y1],
            1 => [x0, y0 + dy, x1, y1],
            2 => [x0, y0 + dy, x1 + dx, y1],
            3 => [x0, y0, x1 + dx, y1],
            4 => [x0, y0, x1 + dx, y1 + dy],
            5 => [x0, y0, x1, y1 + dy],
            6 => [x0 + dx, y0, x1, y1 + dy],
            _ => [x0 + dx, y0, x1, y1],
        };
        if keep_aspect && grab != 8 {
            let ratio = ((x1 - x0) / (y1 - y0).max(0.00001)).abs().max(0.01);
            if grab % 2 == 1 {
                let width = (rect[2] - rect[0]).abs().max(0.001);
                let height = width / ratio;
                if grab == 1 || grab == 7 { rect[1] = rect[3] - height; }
                else { rect[3] = rect[1] + height; }
            } else {
                let height = (rect[3] - rect[1]).abs().max(0.001);
                let width = height * ratio;
                if grab == 0 || grab == 6 { rect[0] = rect[2] - width; }
                else { rect[2] = rect[0] + width; }
            }
        }
        draft.rect = edit::normalize_crop(rect);
    }
    fn crop_end(&mut self) { if let Some(draft) = &mut self.crop { draft.grab = None; } }

    /// 确认裁切：交给后台按**原分辨率**重做（解码原文件 → 变换 → 裁切 → 写盘）。
    ///
    /// 这里立刻退出裁切模式并给一句「正在保存」，是因为写盘要几秒；
    /// 早先同步写盘，界面僵住、任何反馈都没有，用户以为操作被取消了。
    fn confirm_crop(&mut self, _cx: &mut App) {
        if self.editing_dimensions() && !self.apply_dimensions(_cx) {return;}
        let (Some(draft), Some(path)) = (self.crop, self.path.clone()) else { return };
        self.dimensions_edit=None; self.crop = None;
        self.crop_rect_backup = Some(draft.rect);
        self.save_job = Some(edit::SaveJob::spawn(path, Some((draft.rect,self.crop_angle)), self.edit, self.channels, self.crop_overwrite));
        self.toast = Some(("正在按原分辨率保存…".into(), Instant::now()));
        self.last = Some(Instant::now());
    }
    /// 旋转 / 翻转：先只改预览，停手 ~350ms 再写回**原图**。
    ///
    /// 之前这三个按钮只动 `edit` 状态，退出查看器什么都不会留（用户 2026-11-20：
    /// 「这三个修改后没有修改原始文件」）。防抖是为了连点右转时只落一次盘 ——
    /// 每写一次都要整图重编码，JPEG 会掉质量。
    fn nudge_geometry(&mut self, next: Transform, cx: &mut App) {
        if self.save_job.is_some() {
            self.toast = Some(("正在写入原图，稍等一下再转".into(), Instant::now()));
            return;
        }
        self.edit = next;
        self.rebuild(cx);
        self.pending_geometry = Some(Instant::now());
    }

    /// 把待写的几何改动立刻落盘（关闭查看器 / 切下一张时兜底用）。
    fn flush_geometry(&mut self) {
        let Some(_) = self.pending_geometry.take() else { return };
        let (Some(path), true) = (self.path.clone(), self.editable()) else { return };
        if self.edit.is_identity() || self.save_job.is_some() { return; }
        self.save_job = Some(edit::SaveJob::spawn(path, None, self.edit, self.channels, true));
        self.toast = Some(("正在写入原图…".into(), Instant::now()));
        self.last = Some(Instant::now());
    }

    /// 通道保存：同样走全分辨率（`base` 只是显示用的降采样副本）。
    fn save_current(&mut self, _cx: &mut App) {
        let Some(path) = self.path.clone() else { return };
        if self.save_job.is_some() { return; }
        self.save_job = Some(edit::SaveJob::spawn(path, None, self.edit, self.channels, false));
        self.toast = Some(("正在导出当前通道画面…".into(), Instant::now()));
        self.last = Some(Instant::now());
    }

    /// 右键 R/G/B/A：单独显示该通道（再右键同一个恢复全部）。
    fn solo_channel(&mut self, index: usize, cx: &mut App) {
        self.channels = edit::toggle_solo(self.channels, index);
        self.rebuild(cx);
    }

    /// 这个预览有没有「当前帧」可以另存：视频（有视频流）、GIF 动图、图片序列。
    /// 静态图 / 文本 / 模型没有时间轴，不显示这颗按钮。
    fn can_save_frame(&self) -> bool {
        self.player.as_ref().is_some_and(|p| p.has_video) || self.is_sequence || self.gif_frames()
    }

    /// 把当前显示的这一帧存成 PNG（和源文件同目录，名字带时间点）。
    ///
    /// 视频走 ffmpeg 在「正在显示的那帧」的时间点按**原分辨率**抽帧（不是存 1280 的预览帧）；
    /// GIF / 图片序列直接写内存里的那一帧（clip 帧是 BGRA，写之前换回 RGBA）。
    /// 都在后台线程做，结果用 toast 报出来（用户 2026-12-18「添加一个按钮，当前帧保存为图像」）。
    fn save_current_frame(&mut self) {
        if self.frame_job.is_some() {
            self.toast = Some(("正在保存当前帧，稍等一下…".into(), Instant::now()));
            return;
        }
        let Some(source) = self.path.clone() else {
            self.toast = Some(("没有可保存的文件".into(), Instant::now()));
            return;
        };
        self.last = Some(Instant::now());
        if let Some(player) = &self.player {
            if !player.has_video {
                self.toast = Some(("当前预览没有可保存的画面".into(), Instant::now()));
                return;
            }
            // 用正在显示的那一帧的时间戳：暂停在帧中间时 position 可能已经靠近下一帧。
            let at = player.frame_time().unwrap_or_else(|| player.position()).max(0.0);
            let out = frame_output_path(&source, at);
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let result = serpent_media::frame::save_video_frame(&source, at, &out)
                    .map(|_| out)
                    .map_err(|error| error.to_string());
                let _ = tx.send(result);
            });
            self.frame_job = Some(FrameSaveJob { rx });
            self.toast = Some(("正在保存当前帧…".into(), Instant::now()));
            return;
        }
        let Some(clip) = &self.clip else {
            self.toast = Some(("当前预览没有可保存的画面".into(), Instant::now()));
            return;
        };
        let Some(frame) = clip.frames.get(clip.index(self.position)) else {
            self.toast = Some(("当前预览没有可保存的画面".into(), Instant::now()));
            return;
        };
        let at = self.position.as_secs_f64();
        let out = frame_output_path(&source, at);
        let mut rgba = frame.clone();
        for pixel in rgba.pixels_mut() { pixel.0.swap(0, 2); }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = rgba
                .save_with_format(&out, image::ImageFormat::Png)
                .map(|_| out)
                .map_err(|error| format!("写入 PNG 失败：{error}"));
            let _ = tx.send(result);
        });
        self.frame_job = Some(FrameSaveJob { rx });
        self.toast = Some(("正在保存当前帧…".into(), Instant::now()));
    }
}

/// 播放追踪开关（只在开 `CUBBY_GPUI_PLAY_TRACE` 时写临时文件，用于量帧率）。
static PLAY_TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
/// 旋转探针只触发一次。
static PROBE_ROTATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// 交互与静止共用同一像素预算，避免拖动时反复切换渲染目标。
fn model_render_size((w, h): (f32, f32)) -> (u32, u32) {
    if w < 4. || h < 4. { return (800, 600); }
    let scale = (1280. / w.max(h)).min(1.);
    ((w * scale).round().max(1.) as u32, (h * scale).round().max(1.) as u32)
}

fn fit_scale(dimensions: (u32, u32), area: (f32, f32)) -> f32 {
    (area.0.max(1.) / dimensions.0.max(1) as f32).min(area.1.max(1.) / dimensions.1.max(1) as f32)
}

/// 文本预览的一行（长行会切成多段，段与段之间是「续行」）。
///
/// 显示和复制分成两份：`display` 带行号（渲染用），`piece` 是纯内容（复制用，
/// 连着复制几行时按 `continuation` 决定要不要换行）。
pub struct TextRow {
    pub display: SharedString,
    pub piece: String,
    pub line: usize,
    pub continuation: bool,
}

/// 文本选区的一个端点：第 `row` 行的第 `col` 个字符（以 `piece` 计，不含行号）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Caret {
    pub row: usize,
    pub col: usize,
}

/// 单个字符在预览里的宽度：ASCII 按 Consolas 的 0.55em，中日韩 / 全角按 1em。
///
/// 只是给「点在第几个字上」和「高亮块多宽」用，误差 < 1px/字，
/// 和文本编辑器那种精确排版没差别（这一栏本来就是等宽字体）。
fn char_w(ch: char, font: f32) -> f32 {
    let wide = matches!(ch as u32,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6);
    (if wide { 1.0 } else { 0.55 }) * font
}

/// 行号与正文之间的间距（逻辑像素）。
const TEXT_GAP: f32 = 10.0;

/// 行号槽的宽度：`{:>6}` 是 6 个等宽字符。
fn gutter_w(font: f32) -> f32 {
    font * 0.55 * 6.0
}

/// 正文左缘（窗口坐标）：行号槽左缘 + 行号槽宽 + 行号与正文的间距。
fn text_left(root: &Root, font: f32) -> f32 {
    f32::from(root.viewer.media.text_origin.get()) + gutter_w(font) + TEXT_GAP
}

fn text_width(piece: &str, font: f32) -> f32 {
    piece.chars().map(|ch| char_w(ch, font)).sum()
}

/// 鼠标 x（相对内容左缘）落在第几个字符上：取字符中点，点左半格算前一个。
fn col_at(piece: &str, x: f32, font: f32) -> usize {
    if x <= 0. { return 0; }
    let mut acc = 0.;
    for (index, ch) in piece.chars().enumerate() {
        let w = char_w(ch, font);
        if acc + w * 0.5 > x { return index; }
        acc += w;
    }
    piece.chars().count()
}

fn x_of_col(piece: &str, col: usize, font: f32) -> f32 {
    piece.chars().take(col).map(|ch| char_w(ch, font)).sum()
}

fn make_row(line: usize, piece: &str, continuation: bool) -> TextRow {
    let number = if continuation { "↳".to_string() } else { line.to_string() };
    TextRow {
        display: format!("{number:>6}  {piece}").into(),
        piece: piece.to_string(),
        line,
        continuation,
    }
}

// 虚拟列表只排可见行；超长单行按 Unicode 字符分段，不会一次提交数 MB 给 DirectWrite。
fn text_rows(text: &str) -> Vec<TextRow> {
    let mut rows = Vec::new();
    for (number, line) in text.split('\n').enumerate() {
        let line = line.replace('\t', "    ");
        let mut part = String::new();
        let mut chars = 0; let mut continuation = false;
        for ch in line.chars() {
            part.push(ch); chars += 1;
            if chars == 240 {
                rows.push(make_row(number + 1, &part, continuation));
                part.clear(); chars = 0; continuation = true;
            }
        }
        if !part.is_empty() || !continuation {
            rows.push(make_row(number + 1, &part, continuation));
        }
    }
    rows
}

struct TextureDialog {
    kind:Option<serpent_model::pbr::TextureKind>,
    dir:PathBuf,
    items:Vec<(PathBuf,bool)>,
    rx:Option<mpsc::Receiver<Result<Vec<(PathBuf,bool)>,String>>>,
    error:Option<String>,
    page:usize,
}
impl TextureDialog {
    fn open(kind:Option<serpent_model::pbr::TextureKind>,dir:PathBuf)->Self {
        let (tx,rx)=mpsc::channel();
        let path=dir.clone();
        std::thread::spawn(move||{
            let result=crate::backend::read_dir(&path).map(|entries|entries.into_iter()
                .filter(|e| e.dir || if kind.is_some() {crate::tile::is_image(&e.path)}
                    else {matches!(serpent_model::ext_of(&e.path).as_str(),"hdr" | "exr")})
                .map(|e|(e.path,e.dir)).collect())
                .map_err(|e|e.to_string());
            let _=tx.send(result);
        });
        Self{kind,dir,items:Vec::new(),rx:Some(rx),error:None,page:0}
    }
}
impl Root {
    fn texture_browser(&mut self,cx:&mut Context<Self>)->Option<Div>{
        let d=self.viewer.media.texture_dialog.as_ref()?;
        let converting=self.viewer.media.pick_normal_source && d.kind==Some(serpent_model::pbr::TextureKind::Normal);
        let pal=self.pal();
        let (kind,page,dir)=(d.kind,d.page,d.dir.clone());
        let total=d.items.len().div_ceil(24).max(1);
        let items:Vec<_>=d.items.iter().skip(page*24).take(24).cloned().collect();
        let message=d.error.clone().unwrap_or_else(||if d.rx.is_some(){"正在读取…".into()}else{"没有可用图片".into()});
        let mut locations=div().id("map-locations").w(px(132.)).h_full().overflow_y_scroll().flex_shrink_0()
            .flex().flex_col().gap(px(4.)).pr(px(6.)).border_r_1().border_color(rgb(pal.line));
        let mut seen=std::collections::HashSet::new();
        for (i,p) in self.nav.tabs.iter().map(|t|t.path().to_owned()).chain(self.store.settings.roots.iter().cloned())
            .chain(self.store.settings.favorites.iter().cloned()).enumerate(){
            if !seen.insert(p.clone()){continue}
            let name=crate::backend::tab_label(&p);
            locations=locations.child(div().id(("map-place",i)).cursor_pointer().px(px(6.)).py(px(5.)).rounded(px(5.))
                .flex_shrink_0().overflow_hidden().whitespace_nowrap().text_ellipsis()
                .when(dir==p,|d|d.bg(rgb(pal.active))).hover(move|d|d.bg(rgb(pal.hover)))
                .child(name).on_click(cx.listener(move|s,_,_,cx|{
                    s.viewer.media.texture_dialog=Some(TextureDialog::open(kind,p.clone()));cx.notify();
                })));
        }
        let mut grid=div().flex().flex_wrap().gap(px(7.)).w_full();
        if items.is_empty(){grid=grid.child(message);}
        for (i,(path,folder)) in items.into_iter().enumerate(){
            let name=path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let mut tile=div().id(("map-tile",page*24+i)).w(px(98.)).h(px(102.)).rounded(px(6.))
                .cursor_pointer().p(px(5.)).flex().flex_col().gap(px(4.)).bg(rgb(pal.well)).hover(move|d|d.bg(rgb(pal.hover)));
            if !folder {self.request_thumb(path.clone());}
            let mut pic=div().w_full().h(px(70.)).flex().items_center().justify_center();
            if !folder && let Some(image)=self.take_thumb(&path) {
                pic=pic.child(img(image).size_full().object_fit(ObjectFit::Contain));
            } else {pic=pic.child(icon(if folder{"folder"}else{"image"},24.,pal.weak));}
            tile=tile.child(pic).child(div().overflow_hidden().text_ellipsis().whitespace_nowrap().child(name))
                .on_click(cx.listener(move|s,_,_,cx|{
                    if folder {s.viewer.media.texture_dialog=Some(TextureDialog::open(kind,path.clone()));}
                    else {
                        s.viewer.media.texture_dialog=None;
                        if converting {
                            s.open_normal_convert(vec![path.clone()],cx);
                        } else if let Some(kind)=kind {
                            s.apply_model_map(kind,path.clone(),cx);
                        } else if let Some(model)=&mut s.viewer.media.model {
                            let (tx,rx)=mpsc::channel();
                            model.env_load=Some(rx);
                            let file=path.clone();
                            std::thread::spawn(move || {
                                let result=serpent_model::Environment::from_file(&file).map(|env|(file,env));
                                let _=tx.send(result);
                            });
                        }
                    }
                    cx.notify();
                }));
            grid=grid.child(tile);
        }
        let parent=dir.parent().map(Path::to_owned);
        let area = self.viewer.media.map_area.clone();
        let limit = |offset:Point<Pixels>, size:Size<Pixels>| {
            let w = f32::from(size.width);
            let h = f32::from(size.height);
            let dx = ((w+(w*0.94).min(820.))/2.-120.).max(0.);
            let margin = ((h-(h*0.88).min(610.))/2.).max(0.);
            point(offset.x.clamp(px(-dx),px(dx)),offset.y.clamp(px(-margin),px((h-margin-54.).max(0.))))
        };
        let offset = limit(self.viewer.media.map_offset, area.get());
        let title=div().flex().items_center().gap(px(8.))
            .child(div().flex_1().h(px(24.)).cursor(CursorStyle::OpenHand)
                .child(match kind {
                    Some(_) if converting=>crate::i18n::tr("选择法线源图").to_owned(),
                    Some(k)=>format!("选择贴图 · {}",crate::i18n::tr(k.label())),
                    None=>crate::i18n::tr("选择环境图 · HDR / EXR").to_owned(),
                })
                .on_mouse_down(MouseButton::Left, cx.listener(|s,e:&MouseDownEvent,_,cx| {
                    let v=&mut s.viewer.media;
                    v.map_grab=Some(e.position-v.map_offset);
                    cx.stop_propagation();
                })))
            .child(self.icon_btn("map-close","x",22.,22.,pal.weak).on_click(cx.listener(|s,_,_,cx|{s.viewer.media.texture_dialog=None;cx.notify();})));
        let bar=div().flex().items_center().gap(px(6.))
            .child(self.icon_btn("map-up","arrow-up",22.,22.,pal.text).on_click(cx.listener(move|s,_,_,cx|{
                if let Some(p)=&parent{s.viewer.media.texture_dialog=Some(TextureDialog::open(kind,p.clone()));cx.notify();}
            })))
            .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(crate::backend::win32_path(&dir).display().to_string()))
            .child(self.icon_btn("map-prev","chevron-left",20.,20.,pal.text).on_click(cx.listener(|s,_,_,cx|{
                if let Some(d)=&mut s.viewer.media.texture_dialog {d.page=d.page.saturating_sub(1);cx.notify();}
            })))
            .child(format!("{} / {}",page+1,total))
            .child(self.icon_btn("map-next","chevron-right",20.,20.,pal.text).on_click(cx.listener(move|s,_,_,cx|{
                if let Some(d)=&mut s.viewer.media.texture_dialog {d.page=(d.page+1).min(total-1);cx.notify();}
            })));
        Some(div().absolute().inset_0().occlude().bg(rgba(0x00000066)).flex().items_center().justify_center()
            .on_mouse_down(MouseButton::Left,|_,_,cx|cx.stop_propagation())
            .on_children_prepainted(move |bounds,_,_| {
                if let Some(b)=bounds.first() { area.set(b.size); }
            })
            .child(div().absolute().inset_0())
            .on_mouse_move(cx.listener(move |s,e:&MouseMoveEvent,_,cx|{
                let v=&mut s.viewer.media;
                if let Some(start)=v.map_grab {
                    if !e.dragging() {v.map_grab=None;return;}
                    let delta=e.position-start;
                    v.map_offset=limit(delta,v.map_area.get());
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_up(MouseButton::Left,cx.listener(|s,_,_,_|s.viewer.media.map_grab=None))
            .on_mouse_up_out(MouseButton::Left,cx.listener(|s,_,_,_|s.viewer.media.map_grab=None))
            .child(div().relative().left(offset.x).top(offset.y).w(relative(0.94)).max_w(px(820.)).h(relative(0.88)).max_h(px(610.)).rounded(px(12.)).bg(rgb(pal.card))
                .text_color(rgb(pal.text)).text_size(px(12.)).p(px(14.)).flex().flex_col().gap(px(10.)).shadow_lg()
                .child(title).child(bar).child(div().flex_1().min_h_0().flex().gap(px(10.)).child(locations)
                    .child(div().id(("map-grid",page)).flex_1().min_w_0().h_full().overflow_y_scroll().child(grid)))))
    }
    pub(crate) fn pump_media(&mut self, cx: &mut Context<Self>) -> bool {
        self.viewer.model_owner=self.nav.tabs.get(self.nav.active).map(|t|t.id);
        if let Some(d)=&mut self.viewer.media.texture_dialog {
            if let Some(result)=d.rx.as_ref().and_then(|r|r.try_recv().ok()){
                d.rx=None;
                match result {Ok(items)=>d.items=items,Err(e)=>d.error=Some(e)}
                cx.notify();
            }
        }
        // 分栏预览也算「在看」：右栏要跟着左边选中项走。
        if !self.viewer.preview && !self.split_state.split_on {
            if self.viewer.media.path.is_some() { self.viewer.media.close(cx); }
            // 查看器收起来了：水珠复位，下次打开重新长一遍。
            self.viewer.viewer_back_anim = 0.;
            return false;
        }
        if let Some(mut hover)=self.viewer.hover.take(){hover.release(cx);}
        // 换了查看目标就要重画一帧：`open()` 只是把解码丢进后台线程，`tick()`
        // 这时还没有新画面，返回 false → 不 notify 的话窗口会一直停在上一帧。
        // 大图（HDR/EXR 要 2 秒多）就会看到「请选择一个文件预览」挂在那儿
        // （用户 2026-11-21 的 HDR 预览就是在等这段空白）。这里显式记成「有变化」。
        let mut opened = false;
        // 右栏预览时，选中文件夹就当成没选（不能把目录丢给解码器）。
        let want = if self.split_state.split_on && !self.viewer.preview {
            self.nav.selected.clone().filter(|path| !path.is_dir())
        } else {
            self.nav.selected.clone()
        };
        // 分栏预览**也自动播放**（用户 2026-11-29：「右边开启预览的时候视频不自动播放」）。
        // 以前这里刻意暂停，是为了压住「每来一帧就 notify 整窗、左边网格跟着重建」的
        // 卡顿（2026-11-26）；现在拖动时卡片降级成纯块、滚动中不排缩略图，
        // 再加上下面 15fps 的限帧，播放本身的开销已经压下来了。
        self.viewer.media.paused_preview = false;
        if self.viewer.media.path != want {
            if let Some(path) = want {
                let cache = self.store.root.join("preview-cache");
                let files = self.nav.entries.iter().find(|e| e.path == path)
                    .and_then(|e| e.sequence.as_ref()).map(|s| s.files.clone());
                if let Some(files) = files { self.viewer.media.open_sequence(files, cache, cx); }
                else { self.viewer.media.open(path, cache, cx); }
            } else { self.viewer.media.close(cx); }
            opened = true;
        }
        // **分栏时给预览限帧**：视频每来一帧都会 `notify()` 整窗重画一次，
        // 而左边那张网格（几十张卡片 + 文字排版）也得跟着重建 —— 4K 窗口下就明显卡。
        // 预览只是「看一眼」，15fps 够用，把重建次数压掉一半以上。
        let side = self.split_state.split_on && !self.viewer.preview;
        let due = match self.viewer.side_tick_at {
            Some(at) => !side || at.elapsed().as_millis() >= 66,
            None => true,
        };
        let mut changed = opened;
        if due {
            self.viewer.side_tick_at = Some(Instant::now());
            changed = self.viewer.media.tick(Instant::now(), cx) || changed;
        }
        // 探针：`CUBBY_GPUI_PANO=1` 在启动那一帧就调过 `enable_pano`，可那时播放器还
        // 没拿到视频（`player == None`）→ 它静默什么都没做。等真要到的视频到齐了再补
        // 一次；只在隔离探针配置（目录在 `.workbuddy` 下）生效，不碰真实用户。
        let mut changed = changed;
        // 「返回」水珠的出场：只在查看器本体里长（分栏预览那颗本来不画）。
        let back_target = if self.viewer.preview && !self.viewer.media_side { 1. } else { 0. };
        if (self.viewer.viewer_back_anim - back_target).abs() > 0.002 {
            // 0.14/帧 ≈ 0.3s 收完。0.09（0.45s）太拖，0.18（0.2s）又太急
            //（用户 2026-11-30：「返回动画出来太慢了」），取中间。
            self.viewer.viewer_back_anim += (back_target - self.viewer.viewer_back_anim) * 0.14;
            if (self.viewer.viewer_back_anim - back_target).abs() < 0.01 { self.viewer.viewer_back_anim = back_target; }
            changed = true;
        }
        if !self.viewer.media.pano_active()
            && std::env::var_os("CUBBY_GPUI_PANO").is_some()
            && self.store.root.components().any(|p| p.as_os_str() == ".workbuddy")
            && self.viewer.media.player.as_ref().is_some_and(|p| p.has_video)
        {
            self.viewer.media.enable_pano(cx);
            // 探针：`CUBBY_GPUI_PANO_YAW=<角度>` 直接把视角摆到指定经度（截图验收用）。
            if let Some(yaw) = std::env::var("CUBBY_GPUI_PANO_YAW").ok().and_then(|v| v.parse::<f32>().ok()) {
                self.viewer.media.pano_view.yaw = yaw.to_radians();
                self.viewer.media.rebuild_pano(cx);
            }
            changed = true;
        }
        self.sync_volume();
        changed
    }
    fn preview_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let paths: Vec<_> = self.grid_state.visible.iter().map(|&index| &self.nav.entries[index]).filter(|entry| !entry.dir).map(|entry| entry.path.clone()).collect();
        let current = paths.iter().position(|path| Some(path) == self.nav.selected.as_ref());
        if let Some(pos) = crate::backend::selection_step(current, paths.len(), delta) {
            self.choose(paths[pos].clone(), false, false, cx);
            self.pump_media(cx); cx.notify();
        }
    }
    fn preview_index(&self) -> (usize, usize) {
        let files: Vec<&PathBuf> = self.grid_state.visible.iter().map(|&index| &self.nav.entries[index]).filter(|entry| !entry.dir).map(|entry| &entry.path).collect();
        let total = files.len();
        let position = files.iter().position(|path| Some(*path) == self.nav.selected.as_ref()).map(|index| index + 1).unwrap_or(0);
        (position, total)
    }
    /// 顶栏胶囊里的一格图标按钮。
    fn tool_seg(&self, id: &'static str, name: &str, active: bool, size: f32) -> Stateful<Div> {
        let pal = self.pal();
        let color = if active { pal.accent } else { pal.text };
        div()
            .id(id)
            .w(px(if self.grid_state.center_w < 600. {22.}else{28.}))
            .h(px(26.))
            .rounded(px(13.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            // 默认**不给底色**（透明），只有激活态才铺 `active`，hover 才亮一下。
            // 之前写 `pal.widget` 等于给每颗图标垫了一只灰圆
            //（用户：「灰色圆形底部你也没去掉」）。
            .when(active, move |s| s.bg(rgb(pal.active)))
            .hover(move |s| s.bg(rgb(pal.hover)))
            .child(if name == "channels" {
                canvas(|_,_,_|(),move|b,_,w,_|{
                    for(x,y,c)in[(0.34_f32,0.64_f32,0x00d000_u32),(0.5,0.34,0xff0000),(0.66,0.64,0x0000ff)] {
                        let r=size*0.24;let mut path=PathBuilder::fill();
                        for n in 0..=32 {let a=n as f32/32.*std::f32::consts::TAU;let p=point(b.left()+px(size*x+r*a.cos()),b.top()+px(size*y+r*a.sin()));if n==0{path.move_to(p)}else{path.line_to(p)}}path.close();if let Ok(path)=path.build(){w.paint_path(path,rgb(c));}
                    }
                }).w(px(size)).h(px(size)).into_any_element()
            }else{icon(name,size,color).into_any_element()})
    }
    /// 查看器顶栏：几何照抄导航行（‹ › 胶囊 + 圆形返回 + 序号 + 右侧工具胶囊）。
    fn viewer_bar(&mut self, cx: &mut Context<Self>) -> Div {
        let pal = self.pal();
        let (position, total) = self.preview_index();
        // 和主导航行**完全同一只胶囊**：用户在查看器二级页里要求「风格要和外边一样」，
        // 所以直接复用 `nav_capsule()`（渐变底 + 描边 + 15 圆角），不再自己调色。
        // 箭头尺寸/圆角/图标大小也照抄主导航：26×26 圆角 13、chevron 19
        //（用户：「里面的箭头不对」，之前是 26×30 的方块 + 13 的小箭头）。
        let mut arrows = self.nav_capsule().gap(px(1.)).child(
                div().id("viewer-prev").w(px(26.)).h(px(26.)).flex_shrink_0().rounded(px(13.))
                    .flex().items_center().justify_center().cursor_pointer()
                    .hover(move |s| s.bg(rgb(pal.hover)))
                    .on_click(cx.listener(|s, _, _, cx| s.preview_step(-1, cx)))
                    .child(icon("chevron-left", 19.0, pal.weak)),
            )
            .child(
                div().id("viewer-next").w(px(26.)).h(px(26.)).flex_shrink_0().rounded(px(13.))
                    .flex().items_center().justify_center().cursor_pointer()
                    .hover(move |s| s.bg(rgb(pal.hover)))
                    .on_click(cx.listener(|s, _, _, cx| s.preview_step(1, cx)))
                    .child(icon("chevron-right", 19.0, pal.weak)),
            );
        // 返回 = 退回列表，图标是 ← 而不是 ✕（和 egui 一致）。
        // **单独一颗圆钮**（半透明竖向渐变 + 1px 亮边 = 玻璃气泡，hover 整颗提亮）。
        // 只调直径：**30 = 导航胶囊高度**，原来 26 比胶囊矮一截
        //（用户：「返回的圆形大小和胶囊大小看起来不一样大」）。
        // 外框/底色是用户要的，别去掉。
        let dark = self.store.settings.dark;
        let (top, bottom, edge) = if dark {
            (0xffffff2b_u32, 0xffffff09, 0xffffff38_u32)
        } else {
            if self.store.settings.paper { (0xfffae8ff,0xefe3bdff,0xdcd0aaff) }
            else { (0xfafafaff, 0xe9eaecff, 0xd1d2d4ff) }
        };
        let (hot_top, hot_bottom, hot_edge) = if dark {
            (0xffffff3d_u32, 0xffffff14, 0xffffff5c_u32)
        } else {
            (0xffffffff, 0xffffffd0, 0x0000002e)
        };
        // 「返回」水珠：p = 出场进度。宽/高/圆角一起从 0 长到 30/30/15，
        // 左侧再挂一条只在过程中出现的「颈」（中间最粗、两端为 0），
        // 看起来就是从旁边胶囊上拉出来的一颗水珠，而不是凭空出现把后面硬顶一下。
        let p = if self.viewer.media_side { 0. } else { self.viewer.viewer_back_anim.clamp(0., 1.) };
        let neck_h = (p * std::f32::consts::PI).sin() * 13.;
        let (neck_top, neck_bottom) = if dark {
            (0xffffff26_u32, 0xffffff0c)
        } else {
            (0xffffffcc, 0xffffff9a)
        };
        let bubble = div().id("viewer-close")
            .w(px(30. * p)).h(px(30. * p)).flex_shrink_0().rounded(px(15. * p))
            .flex().items_center().justify_center().cursor_pointer()
            .border_1().border_color(rgba(edge))
            .bg(linear_gradient(180.,
                linear_color_stop(rgba(top), 0.),
                linear_color_stop(rgba(bottom), 1.)))
            .overflow_hidden()
            .hover(move |s| {
                s.border_color(rgba(hot_edge)).bg(linear_gradient(180.,
                    linear_color_stop(rgba(hot_top), 0.),
                    linear_color_stop(rgba(hot_bottom), 1.)))
            })
            .on_click(cx.listener(|s, _, _, cx| { s.viewer.preview = false; s.viewer.media.close(cx); cx.notify(); }))
            // 图标固定 16px，容器小的时候被裁成一小块、随水珠长大逐渐完整。
            .child(div().w(px(16.)).h(px(16.)).flex_shrink_0().flex().items_center().justify_center()
                .child(icon("viewer-back", 16.0, if dark { pal.text } else { pal.weak })));
        // 颈的宽度 = 当前缝宽（8 × p）。p 小的时候是一根细丝，越大越粗，
        // 收到 1 时高度回到 0（断开）—— 这就是「水珠被拉出来再脱离」的观感。
        let gap_w = 8. * p;
        let mut bar = div()
            .w_full()
            .h(px(NAV_H))
            .flex_shrink_0()
            .flex()
            .items_center()
            // 统一 gap 去掉：圆钮的左右两条间距要跟它的出场进度一起从 0 撑到 8，
            // 否则序号会在第一帧被顶 8px（用户 2026-11-29：不要硬跳）。
            .pl(px(8.))
            .pr(px(12.))
            .bg(rgb(pal.card))
            .child(arrows)
            // 预览栏（右栏）不画「返回」：它不是能退回去的次级页，
            // 关掉这一栏就是点它标签上的 ✕（用户 2026-11-26）。
            .when(p > 0.01, move |bar| bar
                // 缝本身就是「颈」：宽度从 0 撑到 8，高度 sin(πp) 先长后缩。
                .child(div().w(px(gap_w)).h_full().flex_shrink_0()
                    .flex().items_center().justify_center()
                    .child(div().w(px(gap_w)).h(px(neck_h.max(0.))).rounded(px(neck_h.max(0.) * 0.5))
                        .bg(linear_gradient(180.,
                            linear_color_stop(rgba(neck_top), 0.),
                            linear_color_stop(rgba(neck_bottom), 1.)))))
                .child(bubble))
            .child(div().flex_shrink_0()
                .ml(px(if p > 0.01 { gap_w } else { 8. }))
                .text_size(px(11.5)).text_color(rgb(pal.weak)).child(format!("{position} / {total}")))
            .child(div().flex_1());
        if let Some((width,height))=self.nav.selected.as_ref().and_then(|p|self.thumb.dims.get(p)).copied().filter(|_|self.viewer.media.pdf.is_none() && (self.grid_state.center_w>=600. || self.viewer.media.player.is_some())) {
            bar=bar.child(div().flex_shrink_0().ml(px(8.)).text_size(px(11.)).text_color(rgb(pal.weak)).child(format!("{width}×{height}")));
        }
        // 工具胶囊：**长度直接按内容变，不做宽度插值/裁剪**。
        // 用户 2026-11-29：「为啥不缩回去再弹出来，长度直接变短或者返回来时候
        // 边长就行」——那两种插值方案都会把内容切断，不如干脆按自然宽度铺开：
        // 进裁剪模式长度直接变短，返回时直接变长，图标一颗不少。
        bar.child(div().flex_shrink_0().ml(px(8.)).child(self.viewer_tools(cx)))
    }
    /// 进入 / 退出「全屏播放」。
    ///
    /// 窗口交给 `win::set_fullscreen`（GPUI 的 `toggle_fullscreen` 在 Windows 后端
    /// 根本没实现），界面这边只改一个标记：`root.render` 据此收起标题带 / 左栏 /
    /// 标签栏，`viewer_transport` 据此改成半透明浮层。
    pub(crate) fn set_media_fullscreen(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.viewer.media_fullscreen == on { return; }
        // 界面先切（收 / 放标题带、把控制条改成浮层），窗口动作放到下一拍：
        // `SetWindowPos` 会同步派发窗口消息，直接在事件回调里调等于在 GPUI 的
        // 可变借用里重入（和 `win::set_topmost` 同一条规矩）。
        self.viewer.media_fullscreen = on;
        cx.notify();
        let hwnd = self.main_hwnd;
        let me = cx.entity();
        cx.defer(move |app: &mut App| {
            if !crate::win::set_fullscreen(hwnd, on) && on {
                // 系统没摆成（句柄无效之类）：把界面放回去，别留一个假的「全屏」。
                me.update(app, |root, cx| {
                    root.viewer.media_fullscreen = false;
                    cx.notify();
                });
            }
        });
    }
    /// 顶栏右侧那排工具：裁切 / 逆 / 顺 / 镜像 / 1:1 / 适应 / 通道 / 打开。
    fn viewer_tools(&mut self, cx: &mut Context<Self>) -> Div {
        let pal = self.pal();
        // 裁切模式只留「落盘方式 + 两个动作」：别的按钮这时候点都是跑题。
        if self.viewer.media.crop.is_some() {
            // 「另存副本 / 修改原图」是**互斥选项**，不是两个并列按钮：
            // 做成凹槽 + 亮块的分段控件（和设置面板里「隐藏 / 紧凑 / 卡片」同一种画法），
            // 一眼能看出「二选一、当前选的是哪个」。
            let mut seg = div()
                .id("crop-save-seg")
                .h(px(26.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(2.))
                .p(px(2.))
                .rounded(px(7.))
                .bg(rgb(pal.inset));
            for (id, label, overwrite) in [("crop-save-copy", "另存副本", false), ("crop-save-over", "修改原图", true)] {
                let active = self.viewer.media.crop_overwrite == overwrite;
                seg = seg.child(
                    div()
                        .id(id)
                        .h(px(22.))
                        .px(px(10.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(5.))
                        .when(active, |d| d.bg(rgb(pal.widget)).border_1().border_color(rgb(pal.line)))
                        .text_size(px(12.))
                        .text_color(rgb(if active { pal.text } else { pal.weak }))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(pal.hover)))
                        .on_click(cx.listener(move |s, _, _, cx| { s.viewer.media.crop_overwrite = overwrite; cx.notify(); }))
                        .child(label),
                );
            }
            return div()
                .h(px(30.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.))
                .children([("ccw90",-90.),("ccw1",-1.),("reset-angle",0.),("cw1",1.),("cw90",90.)].into_iter().map(|(id,delta):(&'static str,f32)| {
                    let label=if delta==0. {format!("{}° ↺", self.viewer.media.crop_angle)} else {format!("{delta:+}°")};
                    self.button(id,label).px(px(5.)).on_click(cx.listener(move |s,_,_,cx| {
                        let media=&mut s.viewer.media;
                        media.close_dimensions();
                        media.crop_angle=if delta==0. {0.} else {(media.crop_angle+delta+540.)%360.-180.};
                        media.zoom=None;
                        media.pan=(0.,0.);
                        media.rebuild(cx);
                        cx.notify();
                    }))
                }))
                .child(seg)
                .child(self.button("crop-confirm", "裁切").bg(rgb(pal.active)).on_click(cx.listener(|s, _, _, cx| { s.viewer.media.confirm_crop(cx); cx.notify(); })))
                .child(self.button("crop-cancel", "取消").on_click(cx.listener(|s, _, _, cx| { s.viewer.media.cancel_crop(cx); cx.notify(); })));
        }
        // 同样是主导航那只胶囊；分隔线用来分组（用户：「分割线没加」）。
        let mut pill = self.nav_capsule().gap(px(1.));
        let divider = || div().w(px(1.)).h(px(14.)).flex_shrink_0().bg(rgb(pal.line));
        let mut grouped = false;
        let editable = self.viewer.media.editable();
        let animated = self.viewer.media.animated();
        if editable {
            let mirrored = self.viewer.media.edit.mirrored;
            let zoom = self.viewer.media.zoom;
            grouped = true;
            pill = pill
                .child(self.tool_seg("tool-crop", "crop", false, 14.0).on_click(cx.listener(|s, _, _, cx| { s.viewer.media.begin_crop(); cx.notify(); })))
                .child(self.tool_seg("tool-ccw", "rotate-ccw", false, 14.0).on_click(cx.listener(|s, _, _, cx| {
                    let next = s.viewer.media.edit.rotate_ccw();
                    s.viewer.media.nudge_geometry(next, cx);
                    cx.notify();
                })))
                .child(self.tool_seg("tool-cw", "rotate-cw", false, 14.0).on_click(cx.listener(|s, _, _, cx| {
                    let next = s.viewer.media.edit.rotate_cw();
                    s.viewer.media.nudge_geometry(next, cx);
                    cx.notify();
                })))
                .child(self.tool_seg("tool-flip", "flip-h", mirrored, 14.0).on_click(cx.listener(|s, _, _, cx| {
                    let next = s.viewer.media.edit.flip_h();
                    s.viewer.media.nudge_geometry(next, cx);
                    cx.notify();
                })))
                .child(self.tool_seg("tool-actual", "square", zoom.map_or(false, |z| (z - 1.0).abs() < 0.001), 13.0).on_click(cx.listener(|s, _, w, cx| {
                    s.viewer.media.zoom = Some(1. / w.scale_factor()); s.viewer.media.pan = (0., 0.); cx.notify();
                })))
                .child(self.tool_seg("tool-fit", "fit", zoom.is_none(), 14.0).on_click(cx.listener(|s, _, _, cx| {
                    s.viewer.media.reset_view(); cx.notify();
                })));
        } else if animated && self.viewer.media.player.is_none() {
            grouped = true;
            pill = pill.child(self.tool_seg("tool-fit", "fit", self.viewer.media.zoom.is_none(), 14.0).on_click(cx.listener(|s, _, _, cx| {
                s.viewer.media.reset_view(); cx.notify();
            })));
        }
        let video_360 = self.viewer.media.player.as_ref().is_some_and(|p| p.has_video);
        if editable || video_360 {            if grouped { pill = pill.child(divider()); }
            grouped = true;
            let pano_on = self.viewer.media.pano_active();
            pill = pill.child(
                self.tool_seg("tool-pano", "pano", pano_on, 14.0)
                    .on_click(cx.listener(|s, _, _, cx| {
                        if s.viewer.media.pano_active() {
                            s.viewer.media.pano_on = false;
                            s.viewer.media.pano_video = false;
                            s.viewer.media.pano_src = None;
                            if !s.viewer.media.player.as_ref().is_some_and(|p| p.has_video) { s.viewer.media.rebuild(cx); }
                        } else {
                            s.viewer.media.enable_pano(cx);
                        }
                        cx.notify();
                    }))
                    .on_mouse_down(MouseButton::Right, cx.listener(|s, _, _, cx| {
                        s.viewer.media.pano_menu_open = !s.viewer.media.pano_menu_open;
                        s.viewer.media.channels_open = false;
                        cx.stop_propagation();
                        cx.notify();
                    })),
            );
            if editable {
                let channels_off = self.viewer.media.channels.iter().any(|on| !on);
                pill = pill.child(self.tool_seg("tool-channels", "channels", channels_off, 14.0).on_click(cx.listener(|s, _, _, cx| {
                    s.viewer.media.channels_open = !s.viewer.media.channels_open; cx.notify();
                })));
            }
        }
        // EXR/HDR：临时曝光（只影响这次显示，原始文件不动）。
        if self.viewer.media.has_hdr() {
            if grouped { pill = pill.child(divider()); }
            grouped = true;
            let ev = self.viewer.media.current_exposure();
            let active = self.viewer.media.exposure_open || ev.abs() >= 0.001;
            pill = pill.child(self.tool_seg("tool-exposure", "sun", active, 14.0).on_click(
                cx.listener(|s, _, _, cx| {
                    s.viewer.media.exposure_open = !s.viewer.media.exposure_open;
                    cx.notify();
                }),
            ));
        }
        if self.viewer.media.text.is_some() || self.viewer.media.archive_count.is_some() {
            pill = pill.child(self.tool_seg("tool-copy", "copy", false, 14.0).on_click(cx.listener(|s, _, _, cx| s.copy_preview(cx))));
        }
        if self.viewer.media.pdf.is_some() {
            grouped=true;
            pill=pill.child(self.tool_seg("tool-page-up","chevron-left",false,13.).on_click(cx.listener(|s,_,_,cx|{s.viewer.media.turn_page(-1);cx.notify();})))
                .child(self.pdf_page_button(cx))
                .child(self.tool_seg("tool-page-down","chevron-right",false,13.).on_click(cx.listener(|s,_,_,cx|{s.viewer.media.turn_page(1);cx.notify();})));
        }
        // 模型的显示模式**不再放在顶栏**：右侧参数栏的「显示模式」列表才是唯一入口，
        // 顶栏再挂一颗写着「线框 / PBR + 线框」的文字按钮只是重复，而且按钮文字宽度
        // 随模式变会让整排工具左右跳（用户 2026-12-10：「右上角工具栏不要显示线框
        // 之类的文字信息，重复了」）。
        // 「缩放到适合大小」+「全屏播放」：用户 2026-11-25 标的红框就在顶栏最右端。
        // 视频不是 `editable`，之前顶栏只有 360 / 打开两颗 —— 适应大小这颗专门给视频补上。
        if let Some(model) = &self.viewer.media.model {
            pill = pill.child(self.tool_seg("model-panel-toggle", "panel-right", !model.hide_panel, 15.)
                .on_click(cx.listener(|s,_,_,cx| {
                    if let Some(m) = &mut s.viewer.media.model { m.hide_panel = !m.hide_panel; }
                    cx.notify();
                })));
            grouped = true;
        }
        let can_fullscreen = self.viewer.media.pdf.is_some() || video_360 || self.viewer.media.animated() || self.viewer.media.image.is_some();
        if video_360 || can_fullscreen {
            if grouped { pill = pill.child(divider()); }
            grouped = true;
            if video_360 {
                pill = pill.child(
                    self.tool_seg("tool-fit", "fit", self.viewer.media.zoom.is_none() && !self.viewer.media.pano_active(), 14.0)
                        .on_click(cx.listener(|s, _, _, cx| {
                            // 360 视图的「大小」在 `pano_view` 里，光复位 zoom 是复位不掉的。
                            if s.viewer.media.pano_active() { s.viewer.media.pano_reset(); }
                            s.viewer.media.reset_view();
                            cx.notify();
                        })),
                );
            }
            if can_fullscreen {
                let full = self.viewer.media_fullscreen;
                pill = pill.child(
                    self.tool_seg("tool-fullscreen", if full { "fullscreen-exit" } else { "fullscreen" }, full, 15.0)
                        .on_click(cx.listener(|s, _, _, cx| s.set_media_fullscreen(!s.viewer.media_fullscreen, cx))),
                );
            }
        }
        if grouped { pill = pill.child(divider()); }
        pill = pill.child(self.tool_seg("tool-smart-link", "star", false, 15.).on_click(cx.listener(|s,e:&ClickEvent,_,cx| {
            if let Some(path) = s.viewer.media.path.clone().or_else(||s.nav.selected.clone()) {
                let at=e.position();
                s.close_menus();
                s.menu.preview_link=true;
                s.menu.link_menu=Some((vec![path],point((at.x-px(202.)).max(px(4.)),at.y+px(16.))));
                cx.notify();
            }
        })));
        pill = pill.child(self.tool_seg("tool-open", "viewer-open", false, 16.0).on_click(cx.listener(|s, _, _, cx| {
            if let Some(path) = s.nav.selected.clone() {
                let view = cx.entity().downgrade();
                // `ShellExecuteW` 会自己跑消息循环。只要它跑在 UI 线程上——不管是
                // 点击回调里同步调，还是 `cx.defer` 之后再调——GPUI 的 App 都会被
                // 重入借用（RefCell already borrowed），而窗口过程不能 unwind，
                // 直接 abort 整个进程（用户：「打开默认应用就会崩」）。
                // 放到后台执行器上跑，UI 线程完全不参与，结果再回主线程显示。
                cx.spawn(async move |_, cx| {
                    let opened = cx.background_executor().spawn(async move { open_external(&path) }).await;
                    if let Err(error) = opened {
                        view.update(cx, |s, cx| { s.viewer.media.error = Some(error); cx.notify(); }).ok();
                    }
                })
                .detach();
            }
            cx.notify();
        })));
        pill
    }
    /// 通道下拉：R / G / B / A 四个开关，落在画面右上角下面。
    fn channels_popup(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let pal = self.pal();
        let mut panel = div()
            .id("channels-popup")
            .absolute()
            .right(px(10.))
            .top(px(40.))
            .p(px(5.))
            .bg(rgb(pal.card))
            .rounded(px(10.))
            .border_1()
            .border_color(rgb(pal.line))
            .shadow_lg()
            .flex()
            .items_center()
            .gap(px(5.))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());
        // 用户给的是 egui 那排**横向 R/G/B/A 彩色方块**，不是竖排「R · 红」列表。
        // 左键开关单个通道；右键单独显示该通道（再右键一次恢复全部）。
        for (index, (label, color)) in [("R", 0xc0504d_u32), ("G", 0x4fa96a), ("B", 0x4f7fd0), ("A", 0x8a8f96)].iter().enumerate() {
            let on = self.viewer.media.channels[index];
            // 关掉的那一档压暗，一眼能看出状态；不是整块消失。
            let scale = if on { 1.0 } else { 0.34 };
            let dim = |shift: u32| (((color >> shift) & 0xff) as f32 * scale).round() as u32;
            let shown = (dim(16) << 16) | (dim(8) << 8) | dim(0);
            panel = panel.child(
                div()
                    .id(("channel", index))
                    .w(px(30.))
                    .h(px(26.))
                    .rounded(px(7.))
                    .bg(rgb(shown))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_size(px(12.5))
                    .text_color(rgb(if on { 0xffffff } else { pal.weak }))
                    .tooltip(|_, cx| cx.new(|_| SideHint("左键：开关该通道 · 右键：单独显示该通道（再右键一次恢复全部）".to_string())).into())
                    .on_mouse_down(MouseButton::Right, cx.listener(move |s, _, _, cx| {
                        s.viewer.media.solo_channel(index, cx);
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        s.viewer.media.channels[index] = !on;
                        s.viewer.media.rebuild(cx);
                        cx.notify();
                    }))
                    .child(*label),
            );
        }
        // 导出当前：把当前通道显示的结果按原图全分辨率另存为 PNG（不碰原图）。
        panel = panel
            .child(div().w(px(1.)).h(px(16.)).bg(rgb(pal.line)))
            .child(
                div()
                    .id("channel-export-current")
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(7.))
                    .bg(rgb(pal.widget))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .text_color(rgb(pal.text))
                    .hover(move |d| d.bg(rgb(pal.hover)).text_color(rgb(pal.accent)))
                    .tooltip(|_, cx| cx.new(|_| SideHint("按当前显示的通道画面以全分辨率导出 PNG（另存到原图同目录，不覆盖原图）".to_string())).into())
                    .on_click(cx.listener(|s, _, _, cx| {
                        s.viewer.media.save_current(cx);
                        cx.notify();
                    }))
                    .child(icon("download", 13., pal.accent))
                    .child("导出当前"),
            );
        panel
    }
    /// 360 的源布局菜单（右键 pano 那一格打开）。
    fn pano_popup(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let pal = self.pal();
        let mut panel = div().id("pano-popup").absolute().right(px(10.)).top(px(40.)).w(px(150.))
            .bg(rgb(pal.card)).rounded(px(8.)).border_1().border_color(rgb(pal.line)).p(px(6.))
            .flex().flex_col().gap(px(2.))
            .child(div().px(px(8.)).py(px(2.)).text_size(px(11.)).text_color(rgb(pal.weak)).child("源布局（右键 360 打开）"));
        for layout in crate::pano::Layout::ALL {
            let current = self.viewer.media.pano_layout == layout;
            let color = if current { pal.accent } else { pal.text };
            panel = panel.child(
                div().id(("pano-layout", layout as usize)).h(px(26.)).px(px(8.)).flex().items_center().justify_between()
                    .rounded(px(5.)).cursor_pointer().hover(move |s| s.bg(rgb(pal.hover)))
                    .on_click(cx.listener(move |s, _, _, cx| { s.viewer.media.set_pano_layout(layout, cx); cx.notify(); }))
                    .child(div().text_size(px(12.5)).text_color(rgb(color)).child(layout.label()))
                    .child(if current { icon("check", 12.0, pal.accent).into_any_element() } else { div().w(px(12.)).h(px(12.)).into_any_element() }),
            );
        }
        panel
    }
    /// EXR/HDR 的曝光面板：一条 -6…+6 EV 的滑轨 + 数值 + 重置。
    ///
    /// 改动只重跑色调映射，**不碰磁盘上的原图**（用户 2026-12-08）。
    fn exposure_popup(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let pal = self.pal();
        let ev = self.viewer.media.current_exposure();
        div()
            .id("exposure-popup")
            .absolute()
            .right(px(10.))
            .top(px(40.))
            .w(px(196.))
            .bg(rgb(pal.card))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(pal.line))
            .p(px(10.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div().flex().items_center().justify_between()
                    .child(div().text_size(px(11.)).text_color(rgb(pal.weak)).child("曝光（仅预览）"))
                    .child(div().text_size(px(12.)).text_color(rgb(if ev.abs() > 0.001 { pal.accent } else { pal.text }))
                        .child(format!("{ev:+.2} EV"))),
            )
            .child(
                div().flex().items_center().gap(px(5.))
                    .child(self.small_button("exposure-minus", "-1").on_click(cx.listener(|s, _, _, cx| {
                        let next = s.viewer.media.current_exposure() - 1.0;
                        s.viewer.media.set_exposure(next, cx); cx.notify();
                    })))
                    .child(self.small_button("exposure-minus-half", "-0.5").on_click(cx.listener(|s, _, _, cx| {
                        let next = s.viewer.media.current_exposure() - 0.5;
                        s.viewer.media.set_exposure(next, cx); cx.notify();
                    })))
                    .child(self.small_button("exposure-reset", "重置").on_click(cx.listener(|s, _, _, cx| {
                        s.viewer.media.set_exposure(0.0, cx); cx.notify();
                    })))
                    .child(self.small_button("exposure-plus-half", "+0.5").on_click(cx.listener(|s, _, _, cx| {
                        let next = s.viewer.media.current_exposure() + 0.5;
                        s.viewer.media.set_exposure(next, cx); cx.notify();
                    })))
                    .child(self.small_button("exposure-plus", "+1").on_click(cx.listener(|s, _, _, cx| {
                        let next = s.viewer.media.current_exposure() + 1.0;
                        s.viewer.media.set_exposure(next, cx); cx.notify();
                    }))),
            )
            .child(div().text_size(px(10.)).text_color(rgb(pal.weak)).child("原图不会被修改"))
    }

    /// 小号文字按钮（面板内部用）。点击回调在调用处链 `.on_click`。
    fn small_button(&self, id: &'static str, label: &str) -> Stateful<Div> {
        let pal = self.pal();
        div()
            .id(id)
            .h(px(22.))
            .px(px(7.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.))
            .bg(rgb(pal.widget))
            .cursor_pointer()
            .text_size(px(11.))
            .text_color(rgb(pal.text))
            .hover(move |s| s.bg(rgb(pal.hover)))
            .child(label.to_string())
    }

    pub(crate) fn render_media(&mut self, cx: &mut Context<Self>) -> AnyElement {
        // 文本 / 压缩包目录 / 3D 模型没有「全屏播放」这回事：翻到这些内容就退出全屏，
        // 否则顶栏已经收起、全屏退出按钮也不在这儿，只剩 Esc 一条路能出来。
        if self.viewer.media_fullscreen
            && (self.viewer.media.text.is_some() || self.viewer.media.archive_count.is_some() || self.viewer.media.model.is_some())
        {
            self.set_media_fullscreen(false, cx);
        }
        if self.viewer.media.model.is_some() { return self.render_model_media(cx); }
        let pal = self.pal();
        // 全屏播放：顶栏也收起来，整块窗口只留画面 + 浮在底部的控制条。
        let fullscreen = self.viewer.media_fullscreen;
        let mut panel = div()
            .id("media-panel")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(if fullscreen { 0x000000 } else { pal.card }));
        // 顶栏照画（预览栏和中间用的是同一套查看器，左上/右上那些图标都得在）。
        if !fullscreen {
            panel = panel.child(self.viewer_bar(cx));
        }
        // **预览失败不显示错误串**：用户 2026-11-29「加这些提示干啥，没有意义，
        // 没东西就不显示完了」。格式不支持（.exe / .md 之类）本来就没有画面可看，
        // 顶栏和一整块空面板已经说明问题，再压两行红字只是噪音。
        if let Some(player) = &self.viewer.media.player {
            if let Some(warning) = &player.warning {
                panel = panel.child(div().px(px(12.)).py(px(2.)).text_size(px(11.5)).text_color(rgb(0xeacb89)).child(warning.clone()));
            }
        }
        if self.viewer.media.pdf.is_some() {
            let panel=panel.child(self.pdf_view(cx));
            return self.finish_panel(panel,cx);
        }
        // 文本 / 压缩包目录：编辑类工具不出现，只给一排说明 + 虚拟列表。
        if self.viewer.media.text.is_some() || self.viewer.media.archive_count.is_some() {
            let is_text = self.viewer.media.text.is_some();
            let font = self.viewer.media.text_size();
            let label = if let Some(text) = &self.viewer.media.text {
                format!("文本 · {} · {}{} · {:.0} px", text.encoding, if text.text.is_empty() { "空文件" } else { "只读预览，长行分段显示" }, if text.truncated { " · 内容过大，仅显示前 2 MiB" } else { "" }, font)
            } else {
                format!("压缩包目录：共 {} 项，显示 {} 项（最多 5000 项，不解压） · {:.0} px", self.viewer.media.archive_count.unwrap_or(0), self.viewer.media.rows.len(), font)
            };
            // 说明行只留说明：复制是顶栏胶囊里的图标（和其它工具同款），
            // 字号靠 Ctrl+滚轮（用户：不要这些文字按钮）。
            panel = panel.child(
                div().px(px(12.)).py(px(4.)).flex().items_center().gap(px(8.))
                    .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().text_size(px(11.5)).text_color(rgb(pal.weak)).child(label)),
            );
            let rows = self.viewer.media.rows.clone();
            let text_rows = self.viewer.media.text_rows.clone();
            let total = if is_text { text_rows.len() } else { rows.len() };
            let row_h = self.viewer.media.text_row_h();
            let selection = rgba(pal.accent * 256 + 0x3c);
            let ink = rgb(pal.text);
            let gutter_ink = rgb(pal.weak);
            let origin_cell = self.viewer.media.text_origin.clone();
            if total == 0 {
                panel = panel.child(div().p(px(12.)).child(crate::i18n::tr("没有条目")));
            } else {
                panel = panel.child(
                    div().flex_1().min_h_0().px(px(12.))
                        // Ctrl+滚轮 = 整段文字放大 / 缩小（普通滚轮交给列表自己滚动）。
                        .on_scroll_wheel(cx.listener(|s, e: &ScrollWheelEvent, _, cx| {
                            if !e.modifiers.control { return; }
                            let dy = f32::from(e.delta.pixel_delta(px(20.)).y);
                            if dy != 0. {
                                s.viewer.media.zoom_text(if dy > 0. { 1. } else { -1. });
                                cx.notify();
                            }
                            cx.stop_propagation();
                        }))
                        .child(
                        uniform_list("preview-text-lines", total, cx.processor(move |root: &mut Root, range: std::ops::Range<usize>, _, cx| {
                            range.map(|index| {
                                let font = root.viewer.media.text_size();
                                let gutter = gutter_w(font);
                                // 行号与内容分开渲染：高亮 / 光标只覆盖内容，行号永远中性色。
                                let (number, piece) = match root.viewer.media.text_rows.get(index) {
                                    Some(row) if row.continuation => ("↳".to_string(), row.piece.clone()),
                                    Some(row) => (format!("{:>6}", row.line), row.piece.clone()),
                                    None => (format!("{:>6}", index + 1), root.viewer.media.rows.get(index).map(|r| r.to_string()).unwrap_or_default()),
                                };
                                // 选区在这一行要涂的那一段（起列, 止列）。
                                let span = root.viewer.media.row_span(index);
                                // 单击（没有选区）时画一条插入光标，不然点了毫无反馈。
                                let caret_x = if root.viewer.media.has_selection() {
                                    None
                                } else {
                                    root.viewer.media.ordered_selection().filter(|(a, _)| a.row == index).map(|(a, _)| x_of_col(&piece, a.col, font))
                                };
                                let origin = origin_cell.clone();
                                let mut body = div().relative().h_full().flex().items_center();
                                if let Some((start, end)) = span {
                                    let slice: String = piece.chars().skip(start).take(end.saturating_sub(start)).collect();
                                    body = body.child(
                                        div().absolute().left(px(x_of_col(&piece, start, font))).top(px(2.))
                                            .h(px(row_h - 4.)).w(px(text_width(&slice, font)))
                                            .bg(selection),
                                    );
                                }
                                if let Some(x) = caret_x {
                                    body = body.child(
                                        div().absolute().left(px(x)).top(px(2.)).h(px(row_h - 4.)).w(px(1.5)).bg(ink),
                                    );
                                }
                                div()
                                    .id(("text-row", index))
                                    .h(px(row_h))
                                    .w_full()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .pl(px(4.))
                                    .text_size(px(font))
                                    .font_family("Consolas")
                                    .whitespace_nowrap()
                                    .text_color(ink)
                                    .cursor(CursorStyle::IBeam)
                                    // 按下 = 放光标 / 起选；Shift = 从锚点扩选；
                                    // 点在文字右侧的空白上 = 取消选择（用户：必须能「不选」）。
                                    .on_mouse_down(MouseButton::Left, cx.listener(move |root: &mut Root, e: &MouseDownEvent, _, cx| {
                                        let font = root.viewer.media.text_size();
                                        let left = text_left(root, font);
                                        let piece = root.viewer.media.piece_at(index);
                                        let x = f32::from(e.position.x) - left;
                                        if x > text_width(&piece, font) + 10. {
                                            root.viewer.media.clear_selection();
                                        } else {
                                            let caret = Caret { row: index, col: col_at(&piece, x, font) };
                                            root.viewer.media.place_caret(caret, e.modifiers.shift);
                                        }
                                        // 不往卡片冒泡：拖选文字不该顺带拖动文件。
                                        cx.stop_propagation();
                                        cx.notify();
                                    }))
                                    // 按住拖 = 像文本工具那样连续扩选（端点跟着字符走）。
                                    .on_mouse_move(cx.listener(move |root: &mut Root, e: &MouseMoveEvent, _, cx| {
                                        if !e.dragging() || root.viewer.media.sel_anchor.is_none() { return; }
                                        let font = root.viewer.media.text_size();
                                        let left = text_left(root, font);
                                        let piece = root.viewer.media.piece_at(index);
                                        let caret = Caret { row: index, col: col_at(&piece, f32::from(e.position.x) - left, font) };
                                        if root.viewer.media.sel_end != Some(caret) {
                                            root.viewer.media.sel_end = Some(caret);
                                            cx.notify();
                                        }
                                    }))
                                    // 右键 = 复制菜单（复制 / 全选 / 清除选择）。
                                    .on_mouse_down(MouseButton::Right, cx.listener(move |root: &mut Root, e: &MouseDownEvent, _, cx| {
                                        root.menu.text_menu_at = Some(e.position);
                                        cx.stop_propagation();
                                        cx.notify();
                                    }))
                                    .child(
                                        div().relative().h_full().flex().items_center().gap(px(TEXT_GAP))
                                            // **行号槽的左缘**记到 `text_origin`：命中测试靠它把
                                            // 鼠标 x 换算成「第几个字符」（所有行同值，覆盖无妨）。
                                            .on_children_prepainted(move |bounds, _, _| {
                                                if let Some(first) = bounds.first() { origin.set(first.origin.x); }
                                            })
                                            .child(div().w(px(gutter)).flex_shrink_0().text_right().text_color(gutter_ink).child(number))
                                            .child(body.child(piece)),
                                    )
                            }).collect::<Vec<_>>()
                        }))
                        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                        .track_scroll(self.viewer.media.scroll.clone())
                        .size_full(),
                    ),
                );
            }
            return self.finish_panel(panel, cx);
        }
        if self.viewer.media.lut_view == LutView::Split && self.viewer.media.lut_pair.is_some() {
            panel = panel.child(self.viewer_lut_split(cx));
        } else {
            panel = panel.child(self.viewer_viewport(cx));
        }
        if self.viewer.media.player.is_some() || self.viewer.media.animated() {
            panel = panel.child(self.viewer_transport(cx));
        } else if self.viewer.media.lut_other.is_some() {
            panel = panel.child(self.viewer_lut_row(cx));
        }
        // 全屏时顶栏不画了，留一颗浮在右上角的「退出全屏」；Esc 也是同一条路。
        if fullscreen {
            panel = panel.child(
                div().id("fullscreen-exit").absolute().right(px(14.)).top(px(14.)).occlude()
                    .w(px(30.)).h(px(30.)).rounded(px(15.))
                    .bg(rgba(0x000000a6)).border_1().border_color(rgba(0xffffff24))
                    .flex().items_center().justify_center().cursor_pointer()
                    .hover(|s| s.bg(rgba(0x000000d9)))
                    .on_click(cx.listener(|s, _, _, cx| s.set_media_fullscreen(false, cx)))
                    .child(icon("fullscreen-exit", 15.0, 0xf2f4f6)),
            );
        }
        self.finish_panel(panel, cx)
    }
    /// 模型预览：画面占左，右侧一条 220 宽的参数栏（egui 的 `Panel::right`）。
    fn render_model_media(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let pal = self.pal();
        let mut panel = div().id("media-panel").relative().size_full().flex().flex_col()
            .overflow_hidden().bg(rgb(pal.card)).child(self.viewer_bar(cx));
        // **预览失败不显示错误串**：用户 2026-11-29「加这些提示干啥，没有意义，
        // 没东西就不显示完了」。格式不支持（.exe / .md 之类）本来就没有画面可看，
        // 顶栏和一整块空面板已经说明问题，再压两行红字只是噪音。
        panel = panel.child(
            div().flex_1().min_h_0().flex().flex_row()
                .child(div().flex_1().min_w_0().flex().flex_col()
                    .child(self.viewer_viewport(cx))
                    .when(self.viewer.media.model.as_ref()
                        .is_some_and(|m| m.mesh.armature.as_ref().is_some_and(|a| !a.clips.is_empty())),
                        |col| col.child(self.model_timeline(cx))))
                .when(self.viewer.media.model.as_ref().is_some_and(|m| !m.hide_panel), |row| row.child(self.model_side(cx))),
        );
        if let Some(dialog)=self.texture_browser(cx){panel=panel.child(dialog);}
        self.finish_panel(panel, cx)
    }
    /// 模型动画时间轴：和视频控制条同款的两排圆角控制条。
    /// 上排：片段选择（下拉列表）→ 轨道 → 时间/帧读数；
    /// 下排：逐帧 / 倍速 · 播放暂停 · 循环 / 截取 / 同步音频。
    fn model_timeline(&mut self, cx: &mut Context<Self>) -> Div {
        let pal = self.pal();
        let narrow = self.viewer.media.area().0 < 900.;
        let (clip_index, clip_time, playing, speed, duration, clip_names, loop_range, fps, cutting, clip_menu, audio_label) = {
            let Some(model) = &self.viewer.media.model else { return div() };
            let armature = model.mesh.armature.as_ref();
            let clip = armature.and_then(|a| a.clips.get(model.clip_index));
            (
                model.clip_index, model.clip_time, model.clip_playing, model.playback_speed,
                clip.map(|c| c.duration).unwrap_or(0.),
                armature.map(|a| a.clips.iter().map(|c| c.name.clone()).collect::<Vec<_>>()).unwrap_or_default(),
                model.loop_range,
                // 按文件自身帧率显示；没有元数据时回退 24fps。
                clip.and_then(|c| c.fps).unwrap_or(24.0).max(1.0),
                model.cutting,
                model.clip_menu_open,
                model.sync_audio.as_ref().map(|a| {
                    a.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "音频".into())
                }),
            )
        };
        let clip_count = clip_names.len();
        let clip_name = clip_names.get(clip_index).cloned().unwrap_or_default();
        let clip_label = if clip_name.is_empty() {
            format!("{} {}/{}", crate::i18n::tr("动画片段"), clip_index + 1, clip_count)
        } else {
            format!("{} {}/{} · {}", crate::i18n::tr("动画片段"), clip_index + 1, clip_count, clip_name)
        };
        // 配色与 `viewer_transport` 完全一致：深色主题黑底圆角块，浅色跟卡片色。
        let on_dark = self.store.settings.dark;
        let paper = !on_dark && self.store.settings.paper;
        let (ink, weak, track_bg, seg_bg, seg_on): (u32, u32, u32, u32, u32) = if on_dark {
            (0xd7dbdf, 0x8c939a, 0x2c3035, 0x2a2e33, 0x0f1114)
        } else if paper {
            (pal.text, pal.weak, pal.inset, pal.bg, pal.active)
        } else {
            (0x2b3036, 0x7a828b, 0xe4e8ed, 0xf1f4f7, 0xffffff)
        };
        let hover_bg: u32 = if on_dark { 0x23272c } else if paper { pal.hover } else { 0xeaeef3 };
        let menu_bg: u32 = if on_dark { 0x17191c } else if paper { pal.card } else { 0xffffff };
        let menu_line: u32 = if on_dark { 0x34383d } else if paper { pal.line } else { 0xe2e4e7 };
        let card_bg: u32 = if on_dark { 0x000000 } else if paper { pal.card } else { 0xffffff };
        let card_line: u32 = if paper { pal.line } else { 0xe6e9ed };

        // ---------------- 上排：片段选择器 + 轨道 + 读数 ----------------
        let mut clip_cell = div().relative().flex_shrink_0().child(
            div().id("model-clip").h(px(24.)).max_w(px(if narrow { 150. } else { 230. })).px(px(9.))
                .flex().items_center().gap(px(4.)).rounded(px(6.)).bg(rgb(seg_bg))
                .hover(move |s| s.bg(rgb(hover_bg))).cursor_pointer()
                .text_size(px(11.5)).text_color(rgb(if clip_menu { ink } else { weak }))
                .on_click(cx.listener(|s, _, _, cx| {
                    if let Some(m) = &mut s.viewer.media.model { m.clip_menu_open = !m.clip_menu_open; }
                    cx.notify();
                }))
                .child(div().max_w(px(if narrow { 110. } else { 190. })).overflow_hidden().text_ellipsis().whitespace_nowrap().child(clip_label))
                .child(icon(if clip_menu { "chevron-down" } else { "chevron-right" }, 11.0, if clip_menu { ink } else { weak })),
        );
        if clip_menu {
            // 往上弹（控制条贴在预览区底部，往下会被窗口下沿吃掉）。
            // 和倍速菜单同款：显式高度 + occlude + on_mouse_down，保证整条都能点中。
            let menu_h = ((clip_count.max(1) as f32) * 25. + 8.).min(240.);
            let mut list = div().id("model-clip-menu").absolute().left(px(0.)).bottom(px(28.))
                .w(px(230.)).h(px(menu_h)).p(px(4.)).rounded(px(8.)).bg(rgb(menu_bg))
                .border_1().border_color(rgb(menu_line)).occlude()
                .flex().flex_col().gap(px(1.)).overflow_y_scroll();
            for index in 0..clip_count {
                let active = index == clip_index;
                let label = clip_names.get(index).cloned().unwrap_or_default();
                let label = if label.is_empty() { format!("片段 {}", index + 1) } else { format!("{} · {}", index + 1, label) };
                list = list.child(
                    div().id(("model-clip-item", index)).h(px(24.)).px(px(8.)).flex_shrink_0()
                        .flex().items_center().justify_between().gap(px(6.)).rounded(px(5.))
                        .cursor_pointer().hover(move |s| s.bg(rgb(hover_bg)))
                        .text_size(px(11.5)).text_color(rgb(if active { ink } else { weak }))
                        .on_mouse_down(MouseButton::Left, cx.listener(move |s, _: &MouseDownEvent, _, cx| {
                            if let Some(m) = &mut s.viewer.media.model {
                                m.clip_index = index;
                                m.clip_time = 0.;
                                m.loop_range = None;
                                m.loop_drag = None;
                                m.cutting = false;
                                m.clip_menu_open = false;
                                m.invalidate_pose();
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .child(div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(label))
                        .child(if active {
                            icon("check", 11.0, 0x4a9eff).into_any_element()
                        } else {
                            div().w(px(11.)).into_any_element()
                        }),
                );
            }
            clip_cell = clip_cell.child(list);
        }
        let frame = (clip_time * fps).round() as u32;
        let total_frames = (duration * fps).round() as u32;
        let readout = if narrow {
            format!("{clip_time:.2}/{duration:.2}s")
        } else {
            format!("{frame}/{total_frames} 帧 · {clip_time:.2}/{duration:.2}s · {fps} fps")
        };
        let mut top = div().flex().items_center().gap(px(10.)).min_w_0()
            .child(clip_cell);
        // 进度轨：和视频同一套 canvas 画法（4px 细轨 + 蓝色进度 + 绿色循环范围 + 光标线）。
        let ratio = if duration > 0. { (clip_time / duration).clamp(0., 1.) as f32 } else { 0. };
        let track_cell = self.viewer.media.model.as_ref()
            .map(|m| m.loop_track.clone())
            .unwrap_or_else(|| Rc::new(Cell::new(Bounds::default())));
        let measured = track_cell.clone();
        let seek_cell = track_cell.clone();
        let duration_cell = duration;
        top = top.child(
            div().id("model-track").flex_1().min_w_0().h(px(18.)).flex().items_center().cursor_pointer()
                .on_mouse_down(MouseButton::Left, cx.listener(move |s, e: &MouseDownEvent, _, cx| {
                    let bounds = seek_cell.get();
                    if bounds.size.width <= px(0.) { return; }
                    let ratio = (f32::from(e.position.x - bounds.left()) / f32::from(bounds.size.width).max(1.)).clamp(0., 1.);
                    let mut grabbed = None;
                    if let Some((from, to)) = loop_range {
                        let len = duration_cell.max(1e-3);
                        let (a, b) = ((from / len).clamp(0., 1.), (to / len).clamp(0., 1.));
                        let (da, db) = ((ratio - a).abs(), (ratio - b).abs());
                        if da.min(db) * f32::from(bounds.size.width) <= 9. {
                            grabbed = Some(if da <= db { LoopHandle::Start } else { LoopHandle::End });
                        }
                    }
                    if let Some(m) = &mut s.viewer.media.model {
                        m.clip_menu_open = false;
                        if let Some(handle) = grabbed {
                            m.loop_drag = Some(handle);
                        } else {
                            m.clip_time = ratio * duration_cell;
                            m.invalidate_pose();
                        }
                    }
                    cx.stop_propagation();
                    cx.notify();
                }))
                .child(canvas(
                    move |bounds, _, _| { measured.set(bounds); },
                    move |bounds, _, window, _| {
                        let track = Bounds::new(
                            point(bounds.origin.x, bounds.origin.y + bounds.size.height / 2. - px(2.)),
                            size(bounds.size.width, px(4.)),
                        );
                        window.paint_quad(fill(track, rgb(track_bg)));
                        window.paint_quad(fill(
                            Bounds::new(track.origin, size(track.size.width * ratio, track.size.height)),
                            rgb(0x4a9eff),
                        ));
                        if let Some((from, to)) = loop_range {
                            let len = duration_cell.max(1e-3);
                            let a = (from / len).clamp(0., 1.);
                            let b = (to / len).clamp(0., 1.);
                            let x = track.left() + track.size.width * a;
                            let y = track.left() + track.size.width * b;
                            window.paint_quad(fill(Bounds::new(point(x, track.top() - px(2.)), size(y - x, px(8.))), rgba(0x22c55e80)));
                            for at in [x, y] {
                                window.paint_quad(fill(Bounds::new(point(at - px(2.), bounds.top() + px(1.)), size(px(4.), px(16.))), rgb(0x22c55e)));
                            }
                            let cursor = track.left() + track.size.width * ratio;
                            window.paint_quad(fill(Bounds::new(point(cursor - px(1.), bounds.top() + px(3.)), size(px(2.), px(12.))), rgb(ink)));
                        }
                    },
                ).size_full()),
        );
        top = top.child(div().flex_shrink_0().whitespace_nowrap().text_size(px(11.5)).text_color(rgb(ink)).child(readout));

        // ---------------- 下排：逐帧 / 倍速 · 播放 · 循环 / 截取 / 音频 ----------------
        let mut left = div().flex_1().min_w_0().flex().items_center().gap(px(6.));
        for (step_index, (step, text)) in [(-1.0f32, "−1"), (1.0f32, "+1")].into_iter().enumerate() {
            let label = if narrow { text.to_string() } else { format!("{text} 帧") };
            left = left.child(
                div().id(("model-step", step_index)).flex_shrink_0().h(px(24.)).px(px(8.))
                    .flex().items_center().justify_center().rounded(px(6.)).bg(rgb(seg_bg))
                    .hover(move |s| s.bg(rgb(hover_bg))).cursor_pointer()
                    .text_size(px(11.5)).text_color(rgb(weak))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if let Some(m) = &mut s.viewer.media.model {
                            m.clip_menu_open = false;
                            let d = m.mesh.armature.as_ref()
                                .and_then(|a| a.clips.get(m.clip_index)).map(|c| c.duration).unwrap_or(0.);
                            m.clip_time = (m.clip_time + step / fps).clamp(0., d);
                            m.clip_playing = false;
                            m.invalidate_pose();
                        }
                        cx.notify();
                    })).child(label),
            );
        }
        // 变速：0.25 / 0.5 / 1 / 2 / 4 循环（样式照视频倍速钮）。
        left = left.child(
            div().id("model-speed").flex_shrink_0().h(px(24.)).px(px(9.)).flex().items_center().justify_center()
                .rounded(px(6.)).bg(rgb(seg_bg)).hover(move |s| s.bg(rgb(hover_bg)))
                .text_size(px(11.5)).text_color(rgb(weak)).cursor_pointer()
                .on_click(cx.listener(|s, _, _, cx| {
                    if let Some(m) = &mut s.viewer.media.model {
                        m.clip_menu_open = false;
                        m.playback_speed = match m.playback_speed {
                            x if x < 0.3 => 0.5,
                            x if x < 0.8 => 1.0,
                            x if x < 1.5 => 2.0,
                            x if x < 3.0 => 4.0,
                            _ => 0.25,
                        };
                    }
                    cx.notify();
                })).child(format!("{speed:.2}x")),
        );
        let mut bottom = div().flex().items_center().mt(px(6.)).min_w_0()
            .child(left)
            .child(
                div().id("model-play").w(px(30.)).h(px(26.)).flex_shrink_0().flex().items_center().justify_center()
                    .rounded(px(6.)).cursor_pointer().hover(move |s| s.bg(rgb(hover_bg)))
                    .on_click(cx.listener(|s, _, _, cx| {
                        if let Some(m) = &mut s.viewer.media.model {
                            m.clip_menu_open = false;
                            m.clip_playing = !m.clip_playing;
                        }
                        cx.notify();
                    }))
                    .child(icon(if playing { "pause" } else { "play" }, 13.0, ink)),
            );
        let mut right = div().flex_1().min_w_0().flex().items_center().justify_end().gap(px(5.));
        for (id, cut, symbol, label) in [("model-loop", false, "refresh", "范围循环"), ("model-cut", true, "scissors", "截取片段")] {
            let active = loop_range.is_some() && cutting == cut;
            let color = if active { pal.accent } else { weak };
            right = right.child(
                div().id(id).flex_shrink_0().h(px(24.)).px(px(6.)).flex().items_center().gap(px(3.))
                    .rounded(px(6.)).cursor_pointer()
                    .bg(rgb(if active { seg_on } else { seg_bg })).hover(move |s| s.bg(rgb(hover_bg)))
                    .text_size(px(11.)).text_color(rgb(color))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if let Some(m) = &mut s.viewer.media.model {
                            m.clip_menu_open = false;
                            m.loop_drag = None;
                            m.cutting = cut && !active;
                            m.loop_range = if active { None } else { Some(m.loop_range.unwrap_or((0., duration))) };
                        }
                        cx.notify();
                    }))
                    .child(icon(symbol, 13.0, color))
                    .when(!narrow, |d| d.child(crate::i18n::tr(label))),
            );
        }
        if cutting {
            right = right.child(
                div().id("model-confirm-cut").flex_shrink_0().h(px(24.)).px(px(6.)).flex().items_center().gap(px(3.))
                    .rounded(px(6.)).cursor_pointer().bg(rgb(seg_bg)).hover(move |s| s.bg(rgb(hover_bg)))
                    .text_size(px(11.)).text_color(rgb(ink))
                    .on_click(cx.listener(|s, _, _, cx| { s.viewer.media.export_range(); cx.notify(); }))
                    .child(icon("check", 14.0, ink))
                    .when(!narrow, |d| d.child(crate::i18n::tr("确认截取"))),
            );
        }
        // yw-look 0.5.0：把音频文件拖到时间轴挂载，播放动画时同步播放。
        let audio_color = if audio_label.is_some() { pal.accent } else { weak };
        let audio_text = match &audio_label {
            Some(label) => {
                let short: String = label.chars().take(10).collect();
                format!("♪ {short}")
            }
            None => crate::i18n::tr("拖入音频").to_owned(),
        };
        right = right.child(
            div().id("model-audio").flex_shrink_0().h(px(24.)).px(px(6.)).flex().items_center().gap(px(3.))
                .rounded(px(6.)).cursor_pointer()
                .bg(rgb(if audio_label.is_some() { seg_on } else { seg_bg })).hover(move |s| s.bg(rgb(hover_bg)))
                .text_size(px(11.)).text_color(rgb(audio_color))
                .on_click(cx.listener(|s, _, _, cx| {
                    if let Some(m) = &mut s.viewer.media.model {
                        m.clip_menu_open = false;
                        if m.sync_audio.is_some() {
                            m.unmount_audio();
                        } else {
                            s.status = crate::i18n::tr("把音频文件拖到时间轴即可同步播放").into();
                            s.status_bad = false;
                        }
                    }
                    cx.notify();
                }))
                .child(icon("tool-volume-on", 13.0, audio_color))
                .when(!narrow, |d| d.child(div().whitespace_nowrap().child(audio_text))),
        );
        bottom = bottom.child(right);

        // 外层留一圈边距，和内层圆角卡片一起对齐视频控制条；min_w_0 保证不会顶进右侧参数栏。
        div().flex_shrink_0().min_w_0().relative().px(px(12.)).pb(px(10.)).pt(px(4.))
            .child(
                div().w_full().min_w_0().px(px(12.)).py(px(8.)).rounded(px(12.))
                    .bg(rgb(card_bg))
                    .when(!on_dark, |d| d.border_1().border_color(rgb(card_line)))
                    .flex().flex_col().min_w_0()
                    .child(top).child(bottom),
            )
            .on_drop(cx.listener(|s, paths: &ExternalPaths, _, cx| {
                let Some(path) = paths.paths().iter().find(|p| {
                    p.extension().map(|e| serpent_core::media::is_audio_extension(&e.to_string_lossy())).unwrap_or(false)
                }).cloned() else { return; };
                if let Some(m) = &mut s.viewer.media.model {
                    match m.mount_audio(path) {
                        Ok(name) => { s.status = format!("已挂载同步音频：{name}"); s.status_bad = false; }
                        Err(error) => { s.status = format!("音频挂载失败：{error}"); s.status_bad = true; }
                    }
                }
                cx.stop_propagation(); cx.notify();
            }))
    }

    /// 模型参数栏里的一行可选按钮。
    fn side_select(&self, id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool, pal: crate::theme::Palette) -> Stateful<Div> {
        div().id(id).flex_shrink_0().h(px(24.)).px(px(8.)).flex().items_center().rounded(px(5.))
            .cursor_pointer().text_size(px(11.5))
            .bg(rgb(if active { pal.active } else { pal.widget }))
            .text_color(rgb(if active { pal.text } else { pal.weak }))
            .hover(move |s| s.bg(rgb(pal.hover)))
            .child(label.into())
    }
    fn model_side(&mut self, cx: &mut Context<Self>) -> Stateful<Div> {
        let pal = self.pal();
        let Some(model) = &self.viewer.media.model else { return div().id("model-side-empty") };
        let mode = model.mode;
        let light_preset = model.light_preset;
        let env_label = if model.env_load.is_some() { crate::i18n::tr("正在读取…").to_owned() }
            else if light_preset==4 {
                model.env_path.as_deref().and_then(Path::file_name).unwrap_or_default().to_string_lossy().into_owned()
            } else {crate::i18n::tr("自选 HDR / EXR…").to_owned()};
        let show_bones = model.show_bones;
        let uv_checker = model.uv_checker;
        let hidden_materials = model.hidden_materials.clone();
        let env_background = model.env_background;
        let exposure = model.exposure;
        let tuning = model.tuning;
        let clip_index = model.clip_index;
        let tint = model.tint();
        let edit_color = model.edit_color;
        let material = model.mesh.materials.first();
        let rough = material.map_or(0.6, |m| if m.roughness_texture.is_some() { 1. } else { m.roughness });
        let metal = material.map_or(0., |m| if m.metallic_texture.is_some() { 1. } else { m.metallic });
        let embedded = material.map(|m| [m.texture.is_some(), m.normal.is_some(), m.roughness_texture.is_some(),
            m.metallic_texture.is_some(), m.occlusion.is_some(), m.emissive.is_some()]).unwrap_or_default();
        let warnings = model.mesh.warnings.clone();
        let slots = model.mesh.texture_slots.clone();
        let texture_filter = model.texture_filter;
        let material_query = model.material_query.clone();
        let has_uv = model.has_uv;
        let morph_names: Vec<String> = model.mesh.morphs.iter().map(|m| m.name.clone()).collect();
        let morph_weights: Vec<f32> = (0..morph_names.len()).map(|i| model.morph_weight(i)).collect();
        let morph_animated = model.mesh.armature.as_ref()
            .and_then(|a| a.clips.get(clip_index))
            .is_some_and(|c| c.tracks.iter().any(|t| matches!(t, serpent_model::anim::Track::MorphWeights { .. })));
        let materials: Vec<(String, u32, f32, f32, bool)> = model.mesh.materials.iter().map(|m| {
            let c = |v: f32| (v.clamp(0., 1.) * 255.) as u32;
            (if m.name.is_empty() { crate::i18n::tr("（未命名）").into() } else { m.name.clone() },
             (c(m.base_color[0]) << 16) | (c(m.base_color[1]) << 8) | c(m.base_color[2]),
             tuning.metallic.unwrap_or(m.metallic), tuning.roughness.unwrap_or(m.roughness), m.texture.is_some())
        }).collect();
        let head = |text: String| div().flex_shrink_0().pt(px(9.)).pb(px(5.)).text_size(px(11.5)).text_color(rgb(pal.text)).child(text);
        // 参数栏做成**一张圆角卡片**框住内容（用户 2026-12-10：「做成圆角矩形框住
        // 界面」）：整块离窗口边缘留 8px，圆角 + 描边 + 内滚，读起来是一个独立面板，
        // 而不是一条贴到窗口右边缘的裸列表。
        let mut side = div().id("model-side-card").flex_1().min_w_0().flex().flex_col()
            .overflow_y_scroll().rounded(px(10.)).border_1().border_color(rgb(pal.line))
            .mx(px(8.)).my(px(8.)).px(px(10.)).pb(px(10.)).bg(rgb(pal.bg))
            .child(head(crate::i18n::tr("着色模式").to_string()));
        use serpent_model::DisplayMode as M;
        let row = || div().flex().flex_shrink_0().gap(px(3.)).pb(px(3.));
        let modes: [&[M]; 6] = [
            &[M::Shaded, M::Pbr, M::Wireframe],
            &[M::ShadedWireframe, M::PbrWireframe],
            &[M::Normals, M::TangentNormals],
            &[M::BaseColor, M::Uv],
            &[M::Roughness, M::Metallic],
            &[M::Occlusion, M::Emissive],
        ];
        for group in modes {
            let is_uv_row = group.contains(&M::Uv);
            let mut line = row();
            for &candidate in group {
                let index = candidate as usize;
                let label = match candidate {
                    M::BaseColor => "底色",
                    M::Wireframe if self.store.settings.language == crate::i18n::Language::English => "Wire",
                    M::ShadedWireframe => "灰模+线框",
                    M::PbrWireframe => "PBR+线框",
                    _ => candidate.label(),
                };
                let active = mode == candidate;
                let button = div().id(("model-mode", index))
                    .flex().items_center().min_w_0().h(px(30.)).gap(px(4.)).px(px(4.))
                    .cursor_pointer().rounded(px(6.)).text_size(px(10.5)).whitespace_nowrap()
                    .bg(rgb(if active {pal.active} else {pal.widget}))
                    .border_1().border_color(rgb(if active {pal.accent} else {pal.widget}))
                    .text_color(rgb(if active {pal.accent} else {pal.text}))
                    .hover(move |d| d.bg(rgb(pal.hover)))
                    .child(img(mode_ball::swatch(candidate)).size(px(20.)).flex_shrink_0())
                    .child(crate::i18n::tr(label))
                    .on_click(cx.listener(move |s,_,_,cx| {
                        if let Some(m) = &mut s.viewer.media.model {
                            m.mode = candidate; m.uv_checker = false; m.invalidate();
                        }
                        cx.notify();
                    }));
                line = line.child(if is_uv_row { button.w(px(50.)) } else { button.flex_1() });
            }
            // UV 棋盘格从「辅助」挪到 UV 着色模式旁边。
            if is_uv_row {
                line = line.child(div().id("model-uv-checker")
                    .flex().items_center().flex_1().min_w_0().h(px(30.)).gap(px(3.)).px(px(4.))
                    .cursor_pointer().rounded(px(6.)).text_size(px(10.5)).whitespace_nowrap().overflow_hidden()
                    .bg(rgb(if uv_checker {pal.active} else {pal.widget}))
                    .border_1().border_color(rgb(if uv_checker {pal.accent} else {pal.widget}))
                    .text_color(rgb(if uv_checker {pal.accent} else {pal.text}))
                    .hover(move |d| d.bg(rgb(pal.hover)))
                    .tooltip(|_, cx| cx.new(|_| SideHint(crate::i18n::tr("UV 棋盘格").to_string())).into())
                    .child(img(mode_ball::uv_checker_swatch()).size(px(20.)).flex_shrink_0())
                    .child(crate::i18n::tr("UV 棋盘格"))
                    .on_click(cx.listener(|s,_,_,cx| {
                        if let Some(m) = &mut s.viewer.media.model {
                            m.uv_checker = !m.uv_checker;
                            if m.uv_checker { m.mode = serpent_model::DisplayMode::Pbr; }
                            m.invalidate();
                        }
                        cx.notify();
                    })));
            }
            side = side.child(line);
        }
        if mode == M::TangentNormals {
            let note = if !has_uv { Some("缺少 UV，显示中性切线法线") }
                else if !model.mesh.materials.iter().any(|m| m.normal.is_some()) { Some("未加载法线贴图，显示中性切线法线") }
                else { None };
            if let Some(note) = note {
                side = side.child(div().flex_shrink_0().text_size(px(10.)).text_color(rgb(pal.weak)).child(crate::i18n::tr(note)));
            }
        }
        side = side.child(head(crate::i18n::tr("光照").to_string()));
        const LIGHTS: [(&str, Option<&str>, f32); 4] = [
            ("默认", None, 1.0),
            ("影棚", Some("ferndale-studio-03"), 1.0),
            ("户外", Some("pergola-walkway"), 1.0),
            ("关闭", None, 1.0),
        ];
        let mut lights = row();
        for (index, (label, preset_id, exposure)) in LIGHTS.iter().enumerate() {
            let preset_id = *preset_id;
            let exposure = *exposure;
            lights = lights.child(self.side_select(
                ("model-light", index), crate::i18n::tr(label), light_preset == index, pal,
            ).flex_1().px(px(0.)).justify_center().text_size(px(10.)).on_click(cx.listener(move |s, _, _, cx| {
                if let Some(m) = &mut s.viewer.media.model {
                    m.light_preset = index;
                    m.env_load = None;
                    m.environment = if index==0 { Some(serpent_model::Environment::soft_light()) }
                        else { preset_id.and_then(serpent_model::env::preset_environment) };
                    m.exposure = exposure;
                    m.invalidate();
                }
                cx.notify();
            })));
        }
        side = side.child(lights)
            .child(self.side_select("model-hdr", "", light_preset==4, pal).gap(px(5.))
                .child(icon("folder",13.,pal.weak))
                .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(env_label))
                .on_click(cx.listener(|s,_,_,cx| {
                    let v=&mut s.viewer.media;
                    let dir=v.model.as_ref().and_then(|m|m.env_path.as_deref()).or(v.path.as_deref())
                        .and_then(Path::parent).map(Path::to_owned);
                    if let Some(dir)=dir {
                        v.map_offset=Default::default();
                        v.map_grab=None;
                        v.texture_dialog=Some(TextureDialog::open(None,dir));
                        cx.notify();
                    }
                })))
            // 环境背景独占一行（带眼睛开关图标），曝光滑轨再单独一行拉满，不再挤在一起。
            .child(row().items_center().pt(px(3.))
                .child(self.side_select("model-env-bg", "", env_background, pal)
                    .flex_1().justify_center().gap(px(5.))
                    .child(icon(if env_background { "eye" } else { "eye-off" }, 13., if env_background { pal.text } else { pal.weak }))
                    .child(crate::i18n::tr("环境背景"))
                    .on_click(cx.listener(|s,_,_,cx| {
                        if let Some(m) = &mut s.viewer.media.model { m.env_background = !m.env_background; m.invalidate(); }
                        cx.notify();
                    }))))
            .child(row().items_center().gap(px(6.))
                .child(div().flex_shrink_0().text_size(px(10.5)).text_color(rgb(pal.weak)).child(crate::i18n::tr("曝光")))
                .child(self.model_slider("model-exposure",ModelSlider::Exposure,exposure,pal.accent,cx)));
        side = side.child(head(crate::i18n::tr("辅助").to_string()));
        side = side.child(row().child(self.side_select("model-bones", "", show_bones, pal)
            .flex_1().justify_center().gap(px(5.))
            .child(icon("bones", 14., 0x22c55e))
            .child(div().child(crate::i18n::tr("骨骼 (B)")))
            .on_click(cx.listener(|s, _, _, cx| {
                if let Some(m) = &mut s.viewer.media.model {
                    m.show_bones = !m.show_bones;
                    m.invalidate();
                }
                cx.notify();
            }))));
        // 形态键：每个键一条滑轨，点击设值 + 重置按钮。拖动用全窗口遮罩，
        // 避免指针离开细轨后丢失 move/up（见项目记忆的滑轨约束）。
        if !morph_names.is_empty() {
            side = side.child(head(format!("{} ({})",crate::i18n::tr("形态键"),morph_names.len())));
            if morph_animated {
                side = side.child(div().pb(px(4.)).text_size(px(10.)).text_color(rgb(pal.weak))
                    .child(crate::i18n::tr("动画驱动的形态键：改过的值在播放/跳转时保留")));
            }
            for (morph_index, name) in morph_names.iter().enumerate() {
                let w = morph_weights.get(morph_index).copied().unwrap_or(0.);
                let pal_slider = pal;
                let rail_w = px(96.);
                let measured: Rc<Cell<Bounds<Pixels>>> = Rc::new(Cell::new(Bounds::default()));
                let seek = measured.clone();
                side = side.child(
                    div().h(px(26.)).flex().items_center().gap(px(6.))
                    .child(div().w(px(78.)).text_size(px(10.5)).text_color(rgb(pal.text))
                        .child(name.clone()))
                    .child(
                        div().w(rail_w).h(px(8.)).rounded(px(4.))
                            .on_children_prepainted(move |children, window, _| {
                                if let Some(bounds) = children.first() {
                                    measured.set(Bounds::new(bounds.origin + window.element_offset(), bounds.size));
                                }
                            })
                            .child(
                                div().id(("morph-rail", morph_index)).h_full().w_full().rounded(px(4.))
                                    .bg(rgb(pal.well)).cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, cx.listener(move |s, e: &MouseDownEvent, _, cx| {
                                        let bounds = seek.get();
                                        if bounds.size.width > px(0.) {
                                            let ratio = (f32::from(e.position.x - bounds.left()) / f32::from(bounds.size.width)).clamp(0., 1.);
                                            if let Some(m) = &mut s.viewer.media.model { m.set_morph_weight(morph_index, ratio); }
                                        }
                                        cx.stop_propagation(); cx.notify();
                                    }))
                                    .child(div().h_full().w(gpui::relative(w.clamp(0., 1.))).bg(rgb(pal_slider.accent)).rounded(px(4.))),
                            ),
                    )
                    .child(div().w(px(30.)).text_size(px(10.)).text_color(rgb(pal.weak))
                        .child(format!("{:.0}%", w * 100.)))
                    .child(
                        div().id(("morph-reset", morph_index)).w(px(18.)).h(px(18.)).flex()
                            .items_center().justify_center().rounded(px(4.)).cursor_pointer()
                            .bg(rgb(pal.widget)).hover(move |s| s.bg(rgb(pal.hover)))
                            .on_click(cx.listener(move |s, _, _, cx| {
                                if let Some(m) = &mut s.viewer.media.model { m.reset_morph(morph_index); }
                                cx.notify();
                            })).child("↺"),
                    ),
                );
            }
        }
        // 拾取：点击画面选中面（黄高亮），F 聚焦，Esc 清除。
        let selection = model.selected.clone();
        side = side.child(head(crate::i18n::tr("拾取").to_string()));
        if let Some(hit) = &selection {
            let material_name = hit.material.and_then(|i| model.mesh.materials.get(i))
                .map(|m| if m.name.is_empty() { crate::i18n::tr("（未命名材质）").to_string() } else { m.name.clone() })
                .unwrap_or_else(|| crate::i18n::tr("无材质").to_string());
            let point = hit.point;
            side = side.child(div().pb(px(4.)).text_size(px(10.5)).text_color(rgb(pal.weak))
                .child(format!("{} #{} · {material_name}\n({:.2}, {:.2}, {:.2})", crate::i18n::tr("面"), hit.triangle, point[0], point[1], point[2])));
            side = side.child(self.side_select("model-focus", crate::i18n::tr("聚焦选中 (F)"), false, pal)
                .on_click(cx.listener(|s, _, _, cx| {
                    s.viewer.media.model_focus_selected(); cx.notify();
                })));
            side = side.child(self.side_select("model-clear-sel", crate::i18n::tr("清除选中 (Esc)"), false, pal)
                .on_click(cx.listener(|s, _, _, cx| {
                    if let Some(m) = &mut s.viewer.media.model { m.selected = None; m.invalidate(); }
                    cx.notify();
                })));
        } else {
            side = side.child(div().pb(px(6.)).text_size(px(10.5)).text_color(rgb(pal.weak))
                .child(crate::i18n::tr("点击画面选中面，可聚焦或查看材质")));
        }
        side = side.child(row().items_center().justify_between()
            .child(head(crate::i18n::tr("材质参数").to_string()))
            .child(self.side_select("reset-material",crate::i18n::tr("重置"),false,pal)
                .on_click(cx.listener(|s,_,_,cx| {
                    if let Some(m) = &mut s.viewer.media.model {
                        m.tuning = Default::default(); m.edit_color = false; m.invalidate();
                    }
                    cx.notify();
                }))));

        if !has_uv {
            side = side.child(div().pb(px(6.)).text_size(px(10.5)).text_color(rgb(pal.weak)).child(crate::i18n::tr("模型缺少 UV，外部贴图不会显示")));
        }
        for kind in serpent_model::pbr::TextureKind::ALL {
            use serpent_model::pbr::TextureKind as K;
            let mapped = embedded[kind.index()] || model.map_thumbs[kind.index()].is_some();
            let mut well = div().size(px(32.)).flex_shrink_0().rounded(px(5.)).overflow_hidden()
                .flex().items_center().justify_center().bg(rgb(pal.widget));
            if let Some(preview) = &model.map_thumbs[kind.index()] {
                well = well.child(img(preview.clone()).size_full().object_fit(ObjectFit::Cover));
            } else {
                well = well.child(icon(if mapped { "check" } else { "plus" }, 14., if mapped { pal.accent } else { pal.weak }));
            }
            let mut title = div().flex().items_center().gap(px(4.))
                .child(div().text_size(px(10.5)).text_color(rgb(pal.text)).child(crate::i18n::tr(kind.label())));
            if is_scalar_map(kind) {
                title = title.child(div().id(("model-channel", kind.index())).h(px(16.)).px(px(4.))
                    .flex().items_center().rounded(px(3.)).cursor_pointer().bg(rgb(pal.widget))
                    .text_size(px(9.)).text_color(rgb(pal.weak)).hover(move |d| d.bg(rgb(pal.hover)))
                    .tooltip(|_, cx| cx.new(|_| SideHint(crate::i18n::tr("贴图取值通道 · 点击切换 R / G / B / A / RGB 平均").to_string())).into())
                    .child(format!("通道 {}", map_channel_name(model.map_channel[kind.index()])))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        let result = s.viewer.media.cycle_model_channel(kind);
                        s.status_bad = result.is_err();
                        s.status = match result {
                            Ok(true) => s.viewer.media.model.as_ref()
                                .map(|m| format!("{}贴图取值通道：{}", kind.label(), map_channel_name(m.map_channel[kind.index()])))
                                .unwrap_or_default(),
                            Ok(false) => "当前没有可切换通道的模型贴图".into(),
                            Err(error) => format!("切换通道失败：{error}"),
                        };
                        cx.notify();
                    })));
            }
            let mut controls = div().flex_1().min_w_0().flex().flex_col().child(title);
            if kind == K::Albedo {
                let [red,green,blue] = tint.map(|n| (n.clamp(0.,1.)*255.).round() as u32);
                let color = (red<<16) | (green<<8) | blue;
                controls = controls.child(div().id("model-base-color").h(px(15.)).rounded(px(4.))
                    .border_1().border_color(rgb(if edit_color { pal.accent } else { pal.line }))
                    .bg(rgb(color)).cursor_pointer().on_click(cx.listener(|s,_,_,cx| {
                        if let Some(m) = &mut s.viewer.media.model { m.edit_color = !m.edit_color; }
                        cx.notify();
                    })));
                if edit_color {
                    for (i, c) in [0xef6767,0x59c792,0x599cf6].into_iter().enumerate() {
                        controls = controls.child(row().items_center().pt(px(3.))
                            .child(div().text_size(px(10.)).text_color(rgb(c)).child(["R","G","B"][i]))
                            .child(self.model_slider(("model-color",i),ModelSlider::Color(i),tint[i],c,cx)));
                    }
                }
            } else {
                let (slot,value) = match kind {
                    K::Roughness => (ModelSlider::Rough,tuning.roughness.unwrap_or(rough)),
                    K::Metallic => (ModelSlider::Metal,tuning.metallic.unwrap_or(metal)),
                    K::Normal => (ModelSlider::Normal,tuning.normal_strength.unwrap_or(1.)),
                    K::Occlusion => (ModelSlider::Ao,tuning.ao_strength.unwrap_or(1.)),
                    K::Emissive => (ModelSlider::Emission,tuning.emission_strength.unwrap_or(1.)),
                    _ => unreachable!(),
                };
                if mapped || matches!(kind,K::Roughness | K::Metallic) {
                    controls = controls.child(row().child(self.model_slider(("model-map",kind.index()),slot,value,pal.accent,cx)));
                } else {
                    controls = controls.child(div().text_size(px(9.5)).text_color(rgb(pal.weak)).child(crate::i18n::tr("拖入图片替换")));
                }
            }
            if kind == K::Normal {
                let mut actions = row().pt(px(4.)).gap(px(3.));
                for (id,icon_name,label,active,green) in [
                    ("model-flip-g","flip-h","反转 G",tuning.flip_normal_green,true),
                    ("model-build-z","channels","重建蓝通道",tuning.reconstruct_normal_z,false),
                ] {
                    let hint = crate::i18n::tr(label).to_owned();
                    actions = actions.child(self.side_select(id,"",active,pal)
                        .px(px(0.)).w(px(24.)).h(px(24.)).justify_center()
                        .tooltip(move |_, cx| cx.new(|_| SideHint(hint.clone())).into())
                        .child(icon(icon_name,13.,if active {pal.accent} else {pal.weak}))
                        .on_click(cx.listener(move|s,_,_,cx|{
                            if let Some(m)=&mut s.viewer.media.model {
                                if green {m.tuning.flip_normal_green = !active;}
                                else {m.tuning.reconstruct_normal_z = !active;}
                                m.show_material();
                                m.invalidate();
                            }
                            cx.notify();
                        })));
                }
                let source = model.textures.get(kind).map(Path::to_owned);
                actions = actions.child(self.side_select("model-save-normal","",false,pal)
                    .px(px(0.)).w(px(24.)).h(px(24.)).justify_center()
                    .tooltip(|_, cx| cx.new(|_| SideHint(crate::i18n::tr("转换…").to_string())).into())
                    .child(icon("refresh",13.,pal.weak))
                    .on_click(cx.listener(move|s,_,_,cx|{
                        if let Some(file)=source.as_ref().filter(|p|p.is_file()) {
                            s.open_normal_convert(vec![file.clone()],cx);
                        } else if let Some(dir)=s.viewer.media.path.as_ref().and_then(|p|p.parent()).map(Path::to_owned) {
                            let v=&mut s.viewer.media;
                            v.map_offset=Default::default();
                            v.map_grab=None;
                            v.pick_normal_source=true;
                            v.texture_dialog=Some(TextureDialog::open(Some(kind),dir));
                            cx.notify();
                        }
                    })));
                controls = controls.child(actions);
            }
            let hovered = self.drag.drag_target == crate::DropTarget::ModelMap(kind.index());
            side = side.child(div().w_full().flex_shrink_0().mb(px(4.)).py(px(5.)).px(px(6.)).rounded(px(6.)).border_1().border_color(rgb(if hovered { pal.accent } else { pal.line })).bg(rgb(pal.card)).flex().flex_col().gap(px(2.))
                .id(("model-pbr", kind.index()))
                .on_mouse_move(cx.listener(move |s,e:&MouseMoveEvent,_,cx|{
                    if s.drag.drag_item.is_some() || s.drag.dragging.is_some() || cx.has_active_drag() {
                        s.move_item_drag(e,crate::DropTarget::ModelMap(kind.index()),cx);cx.stop_propagation();
                    }
                }))
                .on_mouse_up(MouseButton::Left,cx.listener(move|s,_,_,cx|{
                    if s.drag.dragging.is_some() {
                        s.finish_item_drag(crate::DropTarget::ModelMap(kind.index()),cx);
                        cx.stop_propagation();
                    }
                }))
                .on_drop(cx.listener(move |s, paths: &ExternalPaths, _, cx| {
                    let Some(path) = paths.paths().iter().find(|path| crate::tile::is_image(path)).cloned() else { return };
                    s.apply_model_map(kind,path,cx);
                    cx.stop_propagation();
                    cx.notify();
                }))
                .child(div().flex().items_center().w_full().gap(px(8.)).child(well.id(("choose-map",kind.index())).cursor_pointer()
                    .on_click(cx.listener(move|s,_,_,cx|{
                        if let Some(dir)=s.viewer.media.path.as_ref().and_then(|p|p.parent()){
                            s.viewer.media.map_offset=Default::default();
                            s.viewer.media.map_grab=None;
                            s.viewer.media.pick_normal_source=false;
                            s.viewer.media.texture_dialog=Some(TextureDialog::open(Some(kind),dir.to_owned()));
                            cx.notify();
                        }
                    }))).child(controls).when(mapped, |d| d.child(
                        div().id(("model-map-clear", kind.index())).w(px(20.)).h(px(20.)).flex_shrink_0()
                            .flex().items_center().justify_center().rounded(px(4.)).cursor_pointer()
                            .text_size(px(14.)).text_color(rgb(pal.weak))
                            .hover(move |s| s.bg(rgb(pal.hover)).text_color(rgb(pal.danger)))
                            .tooltip(|_, cx| cx.new(|_| SideHint(crate::i18n::tr("取消贴图").to_string())).into())
                            .on_click(cx.listener(move |s, _, _, cx| s.clear_model_map(kind, cx)))
                            .child("×")
                    ))));
        }
        // ---- 警告：进 DCC 之前先知道哪里不对 ----
        if !warnings.is_empty() {
            side = side.child(head(format!("{} ({})",crate::i18n::tr("警告"),warnings.len())));
            for warning in &warnings {
                side = side.child(
                    div().py(px(3.)).px(px(5.)).mb(px(3.)).rounded(px(5.))
                        .bg(rgb(pal.well))
                        .border_1().border_color(rgb(pal.danger))
                        .text_size(px(10.5)).text_color(rgb(pal.text))
                        .child(format!("• {}",crate::i18n::model_warning(warning))),
                );
            }
        }
        // ---- 贴图清单：按通道过滤 + 点开放大（对标 yw-look 的 Textures 页）----
        if !slots.is_empty() {
            side = side.child(head(format!("{} ({})",crate::i18n::tr("贴图"),slots.len())));
            let mut filters = div().flex().flex_wrap().gap(px(3.)).pb(px(4.));
            for (filter_index, (channel, active)) in [
                (None, texture_filter.is_none()),
                (Some("Base Color"), texture_filter == Some("Base Color")),
                (Some("Normal"), texture_filter == Some("Normal")),
                (Some("Roughness"), texture_filter == Some("Roughness")),
                (Some("Metallic"), texture_filter == Some("Metallic")),
                (Some("Occlusion"), texture_filter == Some("Occlusion")),
                (Some("Emissive"), texture_filter == Some("Emissive")),
            ].into_iter().enumerate() {
                let label: &'static str = channel.unwrap_or(crate::i18n::tr("全部"));
                filters = filters.child(self.side_select(("tex-filter", filter_index), label, active, pal)
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if let Some(m) = &mut s.viewer.media.model { m.texture_filter = channel; m.texture_open = None; }
                        cx.notify();
                    })));
            }
            side = side.child(filters);
            for (index, slot) in slots.iter().enumerate() {
                if texture_filter.is_some_and(|f| f != slot.channel) { continue; }
                let hit = div().id(("model-texture", index)).w_full().py(px(3.)).px(px(5.)).mb(px(3.))
                    .rounded(px(5.)).bg(rgb(pal.card)).border_1().border_color(rgb(pal.line))
                    .cursor_pointer()
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if let Some(m) = &mut s.viewer.media.model {
                            // 按 analyze() 的展开顺序反查槽位：材质循环里按通道顺序推。
                            let channels: [&'static str; 6] = ["Base Color", "Normal", "Roughness", "Metallic", "Occlusion", "Emissive"];
                            let mut slot_index = 0usize;
                            let mut found = None;
                            'outer: for material in m.mesh.materials.iter() {
                                for channel in channels {
                                    let has = match channel {
                                        "Base Color" => material.texture.is_some(),
                                        "Normal" => material.normal.is_some(),
                                        "Roughness" => material.roughness_texture.is_some(),
                                        "Metallic" => material.metallic_texture.is_some(),
                                        "Occlusion" => material.occlusion.is_some(),
                                        "Emissive" => material.emissive.is_some(),
                                        _ => false,
                                    };
                                    if has {
                                        if slot_index == index {
                                            let tex = match channel {
                                                "Base Color" => material.texture.as_ref(),
                                                "Normal" => material.normal.as_ref(),
                                                "Roughness" => material.roughness_texture.as_ref(),
                                                "Metallic" => material.metallic_texture.as_ref(),
                                                "Occlusion" => material.occlusion.as_ref(),
                                                "Emissive" => material.emissive.as_ref(),
                                                _ => None,
                                            };
                                            found = tex.and_then(|t| image::RgbaImage::from_raw(t.width, t.height, t.pixels.clone()));
                                            break 'outer;
                                        }
                                        slot_index += 1;
                                    }
                                }
                            }
                            m.texture_preview = found.map(|bitmap| Arc::new(RenderImage::new(
                                smallvec::smallvec![image::Frame::new(bitmap)]
                            )));
                            m.texture_open = Some(index); m.texture_zoom = 1.0;
                        }
                        cx.notify();
                    }))
                    .child(div().flex().items_center().justify_between()
                        .child(div().text_size(px(10.5)).text_color(rgb(pal.text)).child(slot.channel))
                        .child(div().text_size(px(9.)).text_color(rgb(pal.weak)).child(format!("{}×{}", slot.width, slot.height))))
                    .child(div().text_size(px(9.5)).text_color(rgb(pal.weak)).child(slot.name.clone()));
                side = side.child(hit);
            }
        }
        // ---- 材质列表：带名字搜索（对标 yw-look 的 Materials 页）----
        if !materials.is_empty() {
            side = side.child(head(format!("{} ({})",crate::i18n::tr("材质"),materials.len())));
            let query = material_query;
            let needle = query.to_lowercase();
            let mut shown = 0usize;
            for (index, (name, color, metallic, roughness, textured)) in materials.into_iter().enumerate() {
                if !needle.is_empty() && !name.to_lowercase().contains(&needle) { continue; }
                shown += 1;
                let hidden = hidden_materials.contains(&(index as u32));
                let eye_color = if hidden { pal.weak } else { pal.text };
                side = side.child(
                    div().id(("model-material", index)).flex().items_center().gap(px(6.)).py(px(2.))
                        .child(div().w(px(12.)).h(px(12.)).flex_shrink_0().rounded(px(3.)).bg(rgb(color)))
                        .child(div().flex_1().min_w_0().text_size(px(11.)).text_color(rgb(pal.text)).child(name))
                        // yw-look Outliner 显隐：点眼睛切换该材质三角面显隐。
                        .child(
                            div().id(("model-mat-eye", index)).w(px(20.)).h(px(20.)).flex()
                                .items_center().justify_center().rounded(px(4.)).cursor_pointer()
                                .hover(move |s| s.bg(rgb(pal.hover)))
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    if let Some(m) = &mut s.viewer.media.model {
                                        let mat = index as u32;
                                        if let Some(at) = m.hidden_materials.iter().position(|&x| x == mat) {
                                            m.hidden_materials.remove(at);
                                        } else {
                                            m.hidden_materials.push(mat);
                                        }
                                        m.invalidate();
                                    }
                                    cx.notify();
                                }))
                                .text_size(px(12.)).text_color(rgb(eye_color))
                                .child(icon(if hidden {"eye-off"} else {"eye"},13.,eye_color)),
                        ),
                ).child(
                    div().pl(px(18.)).text_size(px(10.5)).text_color(rgb(pal.weak))
                        .child(format!("{} {metallic:.2} · {} {roughness:.2}{}",crate::i18n::tr("金属度"),crate::i18n::tr("粗糙度"), if textured { " ◉" } else { "" })),
                );
            }
            if shown == 0 {
                side = side.child(div().py(px(4.)).text_size(px(10.5)).text_color(rgb(pal.weak)).child(crate::i18n::tr("没有匹配的材质")));
            }
            // 搜索框用轻量字符串输入：点击循环切换几个常用过滤词，避免为侧栏
            // 引入额外的 Entity/焦点管理（键盘输入交给主搜索框，这里只做筛选）。
            side = side.child(div().pt(px(4.)).text_size(px(9.5)).text_color(rgb(pal.weak))
                .child(crate::i18n::tr("按材质名称筛选")));
            let mut quick = div().flex().flex_wrap().gap(px(3.)).pt(px(3.));
            for (query_index, word) in ["", "hair", "skin", "body", "cloth"].into_iter().enumerate() {
                let active = query == word;
                let label: &'static str = if word.is_empty() { crate::i18n::tr("全部") } else { word };
                quick = quick.child(self.side_select(("mat-query", query_index), label, active, pal)
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if let Some(m) = &mut s.viewer.media.model { m.material_query = word.to_string(); }
                        cx.notify();
                    })));
            }
            side = side.child(quick);
        }
        // 外层固定宽度，内层是那张圆角卡片：卡片随内容滚，宽度不参与内容分配。
        div().id("model-side").w(px(236.)).h_full().flex_shrink_0().flex().child(side)
    }
    pub(super) fn apply_model_map(&mut self,kind:serpent_model::pbr::TextureKind,path:PathBuf,cx:&mut Context<Self>) {
        let result=self.viewer.media.replace_pbr_texture(kind,path);
        self.status_bad=!matches!(result, Ok(true));
        self.status=match result {
            Ok(true)=>format!("已替换{}",kind.label()),
            Ok(false)=>"当前没有可替换贴图的模型".into(),
            Err(error)=>format!("贴图读取失败：{error}"),
        };
        cx.notify();
    }
    fn clear_model_map(&mut self, kind: serpent_model::pbr::TextureKind, cx: &mut Context<Self>) {
        let result = self.viewer.media.clear_pbr_texture(kind);
        self.status_bad = !matches!(result, Ok(true));
        self.status = match result {
            Ok(true) => format!("已取消{}贴图", kind.label()),
            Ok(false) => "当前没有可取消贴图的模型".into(),
            Err(error) => format!("取消贴图失败：{error}"),
        };
        cx.notify();
    }

    fn model_slider(&self, id: impl Into<ElementId>, slot: ModelSlider, value: f32,
        color: u32, cx: &mut Context<Self>) -> Div {
        let pal = self.pal();
        let (min,max) = slot.limits();
        let ratio = ((value-min)/(max-min)).clamp(0.,1.);
        let track = Rc::new(Cell::new(Bounds::<Pixels>::default()));
        let measured = track.clone();
        div().flex_1().min_w_0().flex().items_center().gap(px(5.))
            .child(div().flex_1().h(px(17.)).flex().items_center()
                .on_children_prepainted(move |children,window,_| {
                    if let Some(b) = children.first() {
                        measured.set(Bounds::new(b.origin + window.element_offset(), b.size));
                    }
                })
                .id(id).cursor_pointer()
                .on_mouse_down(MouseButton::Left,cx.listener(move |s,e:&MouseDownEvent,_,cx| {
                    if let Some(m) = &mut s.viewer.media.model {
                        m.slider = Some((slot,track.get()));
                        m.adjust_slider(e.position.x);
                    }
                    cx.stop_propagation(); cx.notify();
                }))
                .child(div().relative().w_full().h(px(4.)).rounded(px(2.)).bg(rgb(pal.widget))
                    .child(div().h_full().w(relative(ratio)).rounded(px(2.)).bg(rgb(color)))
                    .child(div().absolute().left(relative(ratio)).ml(px(-4.)).top(px(-2.)).size(px(8.)).rounded(px(4.)).bg(rgb(color)))))
            .child(div().w(px(28.)).text_size(px(10.)).text_color(rgb(pal.text)).child(format!("{value:.2}")))
    }

    fn finish_panel(&mut self, panel: Stateful<Div>, cx: &mut Context<Self>) -> AnyElement {
        let pal = self.pal();
        // **必须最后叠**：这两个弹层是 `absolute` 定位的兄弟节点，如果先于画面
        // 挂上去，会被 `img` 整个盖住 —— 表现就是「点了通道没反应」。
        let mut panel = panel;
        if self.viewer.media.channels_open && self.viewer.media.editable() {
            panel = panel.child(self.channels_popup(cx));
        }
        if self.viewer.media.pano_menu_open && (self.viewer.media.editable() || self.viewer.media.pano_video) {
            panel = panel.child(self.pano_popup(cx));
        }
        // EXR/HDR 曝光：**临时**显示，不写回原文件。
        if self.viewer.media.exposure_open && self.viewer.media.has_hdr() {
            panel = panel.child(self.exposure_popup(cx));
        }
        // 贴图放大：全屏半透明遮罩 + 居中的图，点任意处关闭，滚轮缩放。
        if self.viewer.media.model.as_ref().and_then(|m| m.texture_open).is_some() {
            let preview = self.viewer.media.model.as_ref().and_then(|m| m.texture_preview.clone());
            let zoom = self.viewer.media.model.as_ref().map(|m| m.texture_zoom).unwrap_or(1.);
            let label = self.viewer.media.model.as_ref().and_then(|m| {
                let index = m.texture_open?;
                let slot = m.mesh.texture_slots.get(index)?;
                Some(format!("{} · {} · {}×{}", slot.channel, slot.name, slot.width, slot.height))
            }).unwrap_or_default();
            let mut overlay = div().id("texture-zoom-layer").absolute().inset_0()
                .flex().flex_col().items_center().justify_center()
                .bg(rgba(0x000000cc)).occlude()
                .on_click(cx.listener(|s, _, _, cx| {
                    if let Some(m) = &mut s.viewer.media.model { m.texture_open = None; m.texture_preview = None; }
                    cx.notify();
                }))
                .on_scroll_wheel(cx.listener(|s, e: &ScrollWheelEvent, _, cx| {
                    let dy = f32::from(e.delta.pixel_delta(px(20.)).y);
                    if let Some(m) = &mut s.viewer.media.model {
                        m.texture_zoom = (m.texture_zoom * if dy > 0. { 1.25 } else { 0.8 }).clamp(0.25, 16.);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }));
            if let Some(image) = preview {
                overlay = overlay.child(
                    img(image).max_w(px(720.)).max_h(px(520.)).w(px(720. * zoom)).h_auto()
                        .object_fit(ObjectFit::Contain),
                );
            }
            overlay = overlay.child(div().pt(px(10.)).text_size(px(11.)).text_color(rgb(0xd9dde2)).child(label))
                .child(div().pt(px(2.)).text_size(px(10.)).text_color(rgb(0x8c939a)).child(crate::i18n::tr("滚轮缩放 · 点击关闭")));
            panel = panel.child(overlay);
        }
        if self.viewer.media.model.as_ref().is_some_and(|m| m.slider.is_some()) {
            panel = panel.child(div().id("slider-drag").absolute().inset_0().occlude()
                .on_mouse_move(cx.listener(|s,e:&MouseMoveEvent,_,cx| {
                    if let Some(m) = &mut s.viewer.media.model {
                        if e.dragging() { m.adjust_slider(e.position.x); }
                        else { m.slider = None; m.invalidate(); }
                    }
                    cx.stop_propagation(); cx.notify();
                }))
                .on_mouse_up(MouseButton::Left,cx.listener(|s,_,_,cx| {
                    if let Some(m) = &mut s.viewer.media.model { m.slider = None; m.invalidate(); }
                    cx.stop_propagation(); cx.notify();
                })));
        }
        // 循环区间拖动：全窗口透明层收 move/up（手柄自身 hitbox 挡不住指针跑出去）。
        if self.viewer.media.model.as_ref().is_some_and(|m| m.loop_drag.is_some()) {
            panel = panel.child(
                div().id("model-loop-drag-layer").absolute().inset_0().occlude()
                    .on_mouse_move(cx.listener(|s, e: &MouseMoveEvent, _, cx| {
                        let Some(m) = &mut s.viewer.media.model else { return };
                        let Some(handle) = m.loop_drag else { return };
                        let track = m.loop_track.get();
                        if track.size.width <= px(0.) { return; }
                        let ratio = (f32::from(e.position.x - track.left()) / f32::from(track.size.width).max(1.)).clamp(0., 1.);
                        let (duration, fps) = m.mesh.armature.as_ref()
                            .and_then(|a| a.clips.get(m.clip_index))
                            .map(|c| (c.duration, c.fps.unwrap_or(24.).max(1.)))
                            .unwrap_or((0., 24.));
                        let step = 1.0 / fps;
                        let (from, to) = m.loop_range.unwrap_or((0., duration));
                        let next = (ratio * duration).clamp(0., duration);
                        m.loop_range = Some(match handle {
                            LoopHandle::Start => (next.min(to - step).max(0.), to),
                            LoopHandle::End => (from, next.max(from + step).min(duration)),
                        });
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(|s, _, _, cx| {
                        if let Some(m) = &mut s.viewer.media.model { m.loop_drag = None; }
                        cx.stop_propagation();
                        cx.notify();
                    })),
            );
        }
        // 画面下沿浮一条一句话提示：裁切写盘、保存这类操作只产出一句结果。
        if let Some((text, _)) = &self.viewer.media.toast {
            // 全屏时控制条浮在底部，提示要再往上让一截，不然两条叠在一起。
            let lift = if self.viewer.media_fullscreen { 100. } else { 14. };
            panel = panel.child(
                div().absolute().left(px(0.)).right(px(0.)).bottom(px(lift)).flex().justify_center()
                    .child(
                        div().px(px(12.)).py(px(6.)).rounded(px(6.)).bg(rgb(pal.widget)).border_1().border_color(rgb(pal.line))
                            .text_size(px(12.)).child(text.clone()),
                    ),
            );
        }
        let _ = cx;
        panel.into_any_element()
    }
    fn viewer_lut_row(&mut self, cx: &mut Context<Self>) -> Div {
        let pal = self.pal();
        let current = self.viewer.media.lut_view;
        let mut row = div().px(px(12.)).py(px(6.)).flex().items_center().gap(px(6.))
            .child(div().text_size(px(11.5)).text_color(rgb(pal.weak)).child(crate::i18n::tr("查看")));
        for (id, view) in [("lut-mapped", LutView::Mapped), ("lut-original", LutView::Original), ("lut-split", LutView::Split)] {
            let active = current == view;
            row = row.child(
                div().id(id).h(px(24.)).px(px(10.)).flex().items_center().justify_center().cursor_pointer()
                    .rounded(px(5.))
                    .bg(rgb(if active { pal.active } else { pal.widget }))
                    .text_size(px(11.5))
                    .text_color(rgb(if active { pal.text } else { pal.weak }))
                    .hover(move |s| s.bg(rgb(pal.hover)))
                    .on_click(cx.listener(move |s, _, _, cx| { s.viewer.media.set_lut_view(view); cx.notify(); }))
                    .child(view.label()),
            );
        }
        // 换参考图：和网格里右键「更换 LUT 参考图…」打开的是同一个悬浮窗（用户 2026-12-03）。
        row = row.child(
            div().id("lut-ref-open").h(px(24.)).px(px(10.)).flex().items_center().justify_center()
                .cursor_pointer()
                .rounded(px(5.))
                .bg(rgb(pal.widget))
                .text_size(px(11.5))
                .text_color(rgb(pal.text))
                .hover(move |s| s.bg(rgb(pal.hover)))
                .on_click(cx.listener(|s, _, _, cx| s.open_lut_ref_window(cx)))
                .child(crate::i18n::tr("参考图…")),
        );
        row.child(div().text_size(px(11.5)).text_color(rgb(pal.weak)).child(self.viewer.media.summary.clone()))
    }
    /// 并排对比：左原图右效果，两块各自 contain 居中，中间留一条缝。
    fn viewer_lut_split(&mut self, _cx: &mut Context<Self>) -> Stateful<Div> {
        let pal = self.pal();
        let Some((original, mapped)) = self.viewer.media.lut_pair.clone() else { return div().id("lut-split").flex_1() };
        let half = |image: Arc<RenderImage>, label: &'static str| {
            let cell = div().flex_1().min_w_0().relative().flex().items_center().justify_center()
                .overflow_hidden().bg(rgb(pal.well));
            cell.child(img(image).size_full().object_fit(ObjectFit::Contain))
            .child(
                div().absolute().left(px(8.)).top(px(8.)).px(px(8.)).py(px(3.))
                    .rounded(px(4.)).bg(rgba(0x00000099)).text_size(px(11.5))
                    .text_color(rgb(pal.text)).child(label),
            )
        };
        div().id("lut-split").flex_1().min_h_0().flex().flex_row().gap(px(6.)).p(px(8.))
            .child(half(original, "原图"))
            .child(half(mapped, "套用后"))
    }
    /// 渲染器使用 Y 朝上，导航球按 Blender 的 X 右、Y 向后、Z 上显示。
    fn model_gizmo(&mut self, cx: &mut Context<Self>) -> AnyElement {
        use std::f32::consts::{FRAC_PI_2 as q, PI};
        let Some(m) = &self.viewer.media.model else { return div().into_any_element() };
        let pal = self.pal();
        let basis = m.camera.basis();
        let mut axes = [
            ("X", 0, 1., 0xe95a69, q, 0.), ("", 0, -1., 0xe95a69, -q, 0.),
            ("Y", 2, -1., 0x78bb53, PI, 0.), ("", 2, 1., 0x78bb53, 0., 0.),
            ("Z", 1, 1., 0x538ff2, 0., q), ("", 1, -1., 0x538ff2, 0., -q),
        ].map(|(label, i, sign, color, yaw, pitch)| {
            (label, 44. + 32. * sign * basis.right[i], 44. - 32. * sign * basis.up[i],
                color, yaw, pitch, -sign * basis.forward[i])
        });
        axes.sort_by(|a,b| a.6.total_cmp(&b.6));
        let mut dial = div().relative().size(px(88.)).rounded(px(44.)).bg(rgba((pal.bg << 8) | 0xa0))
            .child(canvas(|_,_,_| (), move |b,_,w,_| {
                for (label,x,y,color,_,_,_) in axes {
                    if label.is_empty() { continue; }
                    let mut line = PathBuilder::stroke(px(2.));
                    line.move_to(point(b.origin.x + px(44.), b.origin.y + px(44.)));
                    line.line_to(point(b.origin.x + px(x), b.origin.y + px(y)));
                    if let Ok(path) = line.build() { w.paint_path(path, rgb(color)); }
                }
            }).absolute().inset_0());
        for (i,(label,x,y,color,yaw,pitch,depth)) in axes.into_iter().enumerate() {
            let radius = if label.is_empty() { 6. } else { 9. };
            dial = dial.child(div().id(("gizmo-axis",i)).absolute().left(px(x-radius)).top(px(y-radius))
                .size(px(2.*radius)).rounded(px(radius)).border_2().border_color(rgb(color))
                .bg(rgb(if label.is_empty() { pal.card } else { color }))
                .flex().items_center().justify_center().text_size(px(10.)).text_color(rgb(0xffffff))
                .cursor_pointer().occlude().hover(move |d| d.border_color(rgb(pal.text)))
                .on_mouse_down(MouseButton::Left, cx.listener(move |s,_,_,cx| {
                    if let Some(m) = &mut s.viewer.media.model {
                        if depth > 0.999 { m.set_axis_view(if pitch == 0. { yaw + PI } else { 0. }, -pitch); }
                        else { m.set_axis_view(yaw, pitch); }
                    }
                    cx.stop_propagation();
                    cx.notify();
                })).child(label));
        }
        let mut tools = div().flex().flex_col().items_center().gap(px(2.)).p(px(3.))
            .rounded(px(16.)).border_1().border_color(rgb(pal.line)).bg(rgb(pal.card));
        for (i,(name,active)) in [
            ("rotate-cw", m.nav_tool == ModelNavTool::Orbit),
            ("hand", m.nav_tool == ModelNavTool::Pan),
            ("plus", m.nav_tool == ModelNavTool::Zoom),
            ("layout-grid", m.ground), ("fit",false),
        ].into_iter().enumerate() {
            tools = tools.child(div().id(("gizmo-tool",i)).size(px(26.)).rounded(px(13.))
                .flex().items_center().justify_center().cursor_pointer().occlude()
                .when(active, |d| d.bg(rgba((pal.accent << 8) | 0x28)))
                .hover(move |d| d.bg(rgb(pal.hover)))
                .on_mouse_down(MouseButton::Left, cx.listener(move |s,_,_,cx| {
                    if let Some(m) = &mut s.viewer.media.model {
                        match i {
                            0 => m.nav_tool = ModelNavTool::Orbit,
                            1 => m.nav_tool = ModelNavTool::Pan,
                            2 => m.nav_tool = ModelNavTool::Zoom,
                            3 => { m.ground = !m.ground; m.invalidate(); }
                            _ => s.viewer.media.reset_view(),
                        }
                    }
                    cx.stop_propagation();
                    cx.notify();
                })).child(icon(name,14.,if active { pal.accent } else { pal.text })));
        }
        div().absolute().right(px(10.)).top(px(10.)).flex().flex_col().items_end().gap(px(6.))
            .child(dial).child(tools).into_any_element()
    }

    /// 画面区：棋盘底 + 图片（或播放器帧）+ 裁切遮罩。
    fn viewer_viewport(&mut self, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut viewport = div()
            .id("viewer-viewport")
            .on_mouse_down(MouseButton::Middle, cx.listener(|s,e: &MouseDownEvent,_,cx| {
                if let Some(m) = &mut s.viewer.media.model {
                    m.middle = Some(e.position);
                    s.viewer.media.model_press = None;
                    s.viewer.media.drag = None;
                    cx.stop_propagation();
                }
            }))
            .on_mouse_up(MouseButton::Middle, cx.listener(|s,_,_,cx| {
                if let Some(m) = &mut s.viewer.media.model { m.middle = None; cx.stop_propagation(); }
            }))
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, cx.listener(|s, e: &MouseDownEvent, _, cx| {
                // 点画面就算「不要那个上拉列表了」（倍速 / 可视化样式都没有遮罩层）。
                s.viewer.media.speed_menu = false;
                s.viewer.media.viz_menu = false;
                if let Some(m) = &mut s.viewer.media.model { m.clip_menu_open = false; }
                if s.viewer.media.crop.is_some() {
                    s.viewer.media.crop_begin(e.position);
                } else if s.viewer.media.pano_active() {
                    // 双击复位视角（egui 版同一个动作）。
                    if e.click_count >= 2 { s.viewer.media.pano_reset(); }
                    s.viewer.media.drag = Some(e.position);
                } else if s.viewer.media.player.as_ref().is_some_and(|p| p.has_video) {
                    // 视频：在画面上左右拖动 = 改播放位置（不是平移画面）。
                    s.viewer.media.seek_begin(e.position.x);
                } else {
                    s.viewer.media.drag = Some(e.position);
                    // 拾取只在 Orbit 工具有意义；手形/缩放工具拖动不应选中三角面。
                    if s.viewer.media.model.as_ref().is_some_and(|m| m.nav_tool == ModelNavTool::Orbit) {
                        s.viewer.media.model_press = Some(e.position);
                    }
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .on_mouse_move(cx.listener(|s, e: &MouseMoveEvent, _, cx| {
                if s.viewer.media.crop.is_some() {
                    if e.dragging() { s.viewer.media.crop_move(e.position, e.modifiers.shift); cx.notify(); }
                    return;
                }
                if s.viewer.media.seek_drag.is_some() {
                    if e.dragging() { s.viewer.media.seek_move(e.position.x); cx.notify(); }
                    else if !e.dragging() { s.viewer.media.seek_end(); cx.notify(); }
                    return;
                }
                let height = s.viewer.media.area().1;
                if let Some(m) = &mut s.viewer.media.model {
                    if e.pressed_button == Some(MouseButton::Middle) {
                        if let Some(last) = m.middle {
                            m.middle = Some(e.position);
                            let (dx, dy) = (f32::from(e.position.x-last.x), f32::from(e.position.y-last.y));
                            if e.modifiers.shift { m.camera.pan_pixels(dx, dy, height); }
                            else if e.modifiers.control { m.camera.zoom((dy * 0.01).exp()); }
                            else { m.camera.orbit(dx * 0.007, dy * 0.007); }
                            m.invalidate();
                            cx.stop_propagation();
                            cx.notify();
                        }
                        return;
                    }
                    m.middle = None;
                    if s.viewer.media.drag.is_none() { return; }
                }
                if !e.dragging() { s.viewer.media.drag = None; return; }
                if let Some(last) = s.viewer.media.drag.replace(e.position) {
                    let dx = f32::from(e.position.x - last.x);
                    let dy = f32::from(e.position.y - last.y);
                    if s.viewer.media.pano_active() {
                        s.viewer.media.pano_orbit(dx, dy);
                    } else if let Some(model) = &mut s.viewer.media.model {
                        // Gizmo 工具：手形平移、放大镜上下拖动缩放、旋转球转视角；
                        // Shift 临时切回平移（沿用旧习惯）。
                        if e.modifiers.shift || model.nav_tool == ModelNavTool::Pan {
                            model.camera.pan_pixels(dx, dy, height);
                        } else if model.nav_tool == ModelNavTool::Zoom {
                            model.camera.zoom((dy * 0.01).exp());
                        } else {
                            model.camera.orbit(dx * 0.007, dy * 0.007);
                        }
                        model.invalidate();
                    } else {
                        s.viewer.media.pan.0 += dx;
                        s.viewer.media.pan.1 += dy;
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|s, e: &MouseUpEvent, _, cx| {
                s.viewer.media.crop_end();
                s.viewer.media.seek_end();
                // 模型：位移 < 4px 视为点击拾取；拖动过就是转视角，不选。
                if let Some(start) = s.viewer.media.model_press.take() {
                    let moved = (f32::from(e.position.x - start.x)).hypot(f32::from(e.position.y - start.y));
                    if moved < 4. { s.viewer.media.model_pick(e.position); }
                }
                s.viewer.media.drag = None;
                s.viewer.media.finish_scrub();
                cx.notify();
            }))
            .on_scroll_wheel(cx.listener(|s, e: &ScrollWheelEvent, _, cx| {
                let dy = f32::from(e.delta.pixel_delta(px(20.)).y);
                if dy != 0. {
                    if s.viewer.media.pano_active() { s.viewer.media.pano_zoom(dy); }
                    else { s.viewer.media.zoom_by(if dy > 0. { 1.1 } else { 1. / 1.1 }); }
                }
                cx.stop_propagation();
                cx.notify();
            }));
        if self.viewer.media.model.is_some() && self.viewer.media.image.is_none() {
            let cell=self.viewer.media.viewport.clone();
            let scale=self.viewer.media.viewport_scale.clone();
            viewport=viewport.child(canvas(move |bounds,window,_|{
                cell.set(bounds);scale.set(window.scale_factor());
            },move |bounds,_,window,_|window.paint_quad(fill(bounds,rgb(0x1c1e22)))).absolute().inset_0());
        } else if let Some(image) = &self.viewer.media.image {
            let cell = self.viewer.media.viewport.clone();
            let rect_cell = self.viewer.media.image_rect.clone();
            let viewport_scale = self.viewer.media.viewport_scale.clone();
            let crop = self.viewer.media.crop.map(|draft| draft.rect);
            let accent = self.pal().accent;
            // 透明区域直接铺卡片底色，不再画棋盘格（用户：「透明应该和卡片背景色相同」）。
            let transparent_bg = self.pal().card;
            let pano = self.viewer.media.pano_active();
            let (dw, dh) = self.viewer.media.dimensions();
            let pan = self.viewer.media.pan;
            // 纯色底 + 裁切遮罩：两层 canvas 夹着图片（canvas 里 `paint_image` 这版
            // 拉不出像素，实测整块发黑，画面必须走 `img` 元素）。
            viewport = viewport.child(canvas(
                move |bounds, window, _| {
                    cell.set(bounds);
                    viewport_scale.set(window.scale_factor());
                },
                move |bounds, _, window, _| {
                    // `img` 元素后面的一层纯色底：透明像素露出来的就是卡片背景色。
                    window.paint_quad(fill(bounds, rgb(transparent_bg)));
                },
            ).absolute().inset_0());
            // 画面尺寸**自己算死**，不用 `size_full()` + `object_fit(Contain)`：
            // 百分比尺寸在 flex 子项里不一定压得住（图片的自然尺寸会顶出来），
            // 一旦顶出来就会被 `overflow_hidden` 裁掉上下和左右 ——
            // 用户看到的就是「上下都被裁切」。这里按「上传的这张图的实际尺寸」
            // 乘以缩放倍率（适应窗口 / 1:1 / 滚轮）算成具体像素。
            let uploaded = image.size(0);
            let (iw, ih) = (u32::from(uploaded.width) as f32, u32::from(uploaded.height) as f32);
            let (iw, ih) = (iw.max(1.), ih.max(1.));
            let area = self.viewer.media.area();
            let measured = area.0 > 4. && area.1 > 4.;
            let scale = if !measured {
                0.0
            } else if pano {
                // 投出来的图本来就是按视口比例生成的，按适应算即可对齐到视口。
                fit_scale((iw as u32, ih as u32), area)
            } else {
                self.viewer.media.zoom.unwrap_or_else(|| fit_scale((iw as u32, ih as u32), area))
            };
            let picture = if measured {
                let (pw, ph) = ((iw * scale).max(1.), (ih * scale).max(1.));
                // 圆角画在 img 自己身上（`Img::paint` 取 style.corner_radii），
                // 靠父级 `rounded + overflow_hidden` 是裁不动图片子元素的。
                //
                // 定位**自己算死**，不靠 flex：flex 子项默认会被压回容器大小，
                // 放大后 w 超过视口就被压回原宽 —— 缩放看上去毫无反应；居中也会
                // 随内容漂（用户：「图片预览不能放大，只能缩小」）。
                img(image.clone())
                    .absolute()
                    .left(px((area.0 - pw) / 2. + pan.0))
                    .top(px((area.1 - ph) / 2. + pan.1))
                    .w(px(pw)).h(px(ph))
                    .rounded(px(4.)).into_any_element()
            } else {
                // 视口还没量到（打开后的第一帧）：先铺满，下一帧就换成算好的尺寸。
                img(image.clone()).size_full().object_fit(ObjectFit::Contain).rounded(px(4.)).into_any_element()
            };
            // 探针：`CUBBY_GPUI_VIEWPORT_PROBE=1` 时把「画面裁剪层 → img」的实际
            // bounds 落到配置根，排查「画面盖住底部控制条」。
            let pic_probe = std::env::var_os("CUBBY_GPUI_VIEWPORT_PROBE")
                .and_then(|_| std::env::var_os("CUBBY_GPUI_CONFIG"))
                .map(|cfg| std::path::PathBuf::from(cfg).join("picture-bounds.txt"));
            viewport = viewport.child(
                div().absolute().inset_0().flex().items_center().justify_center().overflow_hidden()
                    .on_children_prepainted(move |b, w, _| {
                        if let Some(path) = &pic_probe {
                            if let Some(pic) = b.first() {
                                let text = format!("picture={:?}\nviewport={:?}\nwindow={:?} scale={}", pic, area, w.bounds(), w.scale_factor());
                                let _ = std::fs::write(path, text);
                            }
                        }
                    })
                    .child(picture),
            );
            let _ = &image;
            // 裁切态：缩放已复位（zoom=None / pan=0），所以这一层自己按 bounds 就能
            // 算出图片矩形，遮罩、框线、把手和命中判定都用同一份几何。
            if let Some(rect) = crop {
                viewport = viewport.child(canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let area = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                        let z = fit_scale((dw, dh), area);
                        let width = (dw as f32 * z).max(1.);
                        let height = (dh as f32 * z).max(1.);
                        let image_bounds = Bounds::new(
                            point(bounds.origin.x + px((area.0 - width) / 2.), bounds.origin.y + px((area.1 - height) / 2.)),
                            size(px(width), px(height)),
                        );
                        rect_cell.set(image_bounds);
                        let x0 = image_bounds.origin.x + px(rect[0] * width);
                        let y0 = image_bounds.origin.y + px(rect[1] * height);
                        let x1 = image_bounds.origin.x + px(rect[2] * width);
                        let y1 = image_bounds.origin.y + px(rect[3] * height);
                        let mask = rgba(0x00000099);
                        window.paint_quad(fill(Bounds::new(bounds.origin, size(bounds.size.width, y0 - bounds.origin.y)), mask));
                        window.paint_quad(fill(
                            Bounds::new(point(bounds.origin.x, y1), size(bounds.size.width, bounds.origin.y + bounds.size.height - y1)),
                            mask,
                        ));
                        window.paint_quad(fill(Bounds::new(point(bounds.origin.x, y0), size(x0 - bounds.origin.x, y1 - y0)), mask));
                        window.paint_quad(fill(
                            Bounds::new(point(x1, y0), size(bounds.origin.x + bounds.size.width - x1, y1 - y0)),
                            mask,
                        ));
                        let line = rgba(0xffffffcc);
                        window.paint_quad(fill(Bounds::new(point(x0, y0), size(x1 - x0, px(1.))), line));
                        window.paint_quad(fill(Bounds::new(point(x0, y1 - px(1.)), size(x1 - x0, px(1.))), line));
                        window.paint_quad(fill(Bounds::new(point(x0, y0), size(px(1.), y1 - y0)), line));
                        window.paint_quad(fill(Bounds::new(point(x1 - px(1.), y0), size(px(1.), y1 - y0)), line));
                        let centers = [
                            (x0, y0), ((x0 + x1) / 2., y0), (x1, y0), (x1, (y0 + y1) / 2.),
                            (x1, y1), ((x0 + x1) / 2., y1), (x0, y1), (x0, (y0 + y1) / 2.),
                        ];
                        // 三分线：裁切构图时对齐主体，不参与命中。
                        for index in 1..3 {
                            let t = index as f32 / 3.;
                            let x = x0 + (x1 - x0) * t;
                            let y = y0 + (y1 - y0) * t;
                            window.paint_quad(fill(Bounds::new(point(x, y0), size(px(0.5), y1 - y0)), rgba(0xffffff55)));
                            window.paint_quad(fill(Bounds::new(point(x0, y), size(x1 - x0, px(0.5))), rgba(0xffffff55)));
                        }
                        for (hx, hy) in centers {
                            let handle = Bounds::new(point(hx - px(3.5), hy - px(3.5)), size(px(7.), px(7.)));
                            window.paint_quad(fill(handle, rgb(accent)));
                        }
                    },
                ).absolute().inset_0());
                let w=((rect[2]*dw as f32).round()-(rect[0]*dw as f32).round()).abs() as u32;
                let h=((rect[3]*dh as f32).round()-(rect[1]*dh as f32).round()).abs() as u32;
                let mut size_bar=div().px(px(8.)).py(px(4.)).rounded(px(8.)).bg(rgba(0x101216ed))
                    .flex().items_center().gap(px(6.)).occlude().text_size(px(11.)).text_color(rgb(0xf2f4f6))
                    .on_mouse_down(MouseButton::Left,|_,_,cx|cx.stop_propagation());
                if let Some(fields)=&self.viewer.media.dimensions_edit {
                    let valid=fields.values(cx).is_some_and(|(x,y)|x<=dw && y<=dh);
                    size_bar=size_bar.child(fields.row())
                        .child(self.button("apply-crop-size",if valid {"应用".into()} else {format!("上限 {dw}×{dh}")})
                        .on_click(cx.listener(|s,_,win,cx|{
                            if s.viewer.media.apply_dimensions(cx){win.focus(&s.focus);}
                            cx.notify();
                        })))
                        .child(self.button("close-crop-size","取消").on_click(cx.listener(|s,_,win,cx|{
                            s.viewer.media.close_dimensions();win.focus(&s.focus);cx.notify();
                        })));
                }else{
                    size_bar=size_bar.child(self.button("edit-crop-size",format!("{w} × {h} px  ·  设置尺寸"))
                        .on_click(cx.listener(move|s,_,win,cx|{
                            let fields=crate::SizeFields::new(w,h,s.store.settings.dark,cx);
                            fields.inputs[0].update(cx,|i,cx|{win.focus(&i.focus);i.select_all(cx);});
                            s.viewer.media.dimensions_edit=Some(fields);
                            cx.notify();
                        }))).child("Shift 锁定比例");
                }
                viewport=viewport.child(div().absolute().top(px(10.)).left_0().right_0().flex().justify_center().child(size_bar));
            }
        } else if self.viewer.media.player.as_ref().is_some_and(|p| !p.has_video) {
            // 音频：可视化画面铺满视口，右上角一排样式切换钮。
            let cell = self.viewer.media.viewport.clone();
            viewport = viewport.child(
                canvas(
                    move |bounds, _, _| { cell.set(bounds); },
                    |_, _, _, _| {},
                ).absolute().inset_0(),
            );
            match self.viewer.media.viz.as_ref().and_then(|viz| viz.frame()) {
                Some(frame) => {
                    viewport = viewport.child(
                        img(frame).absolute().left_0().top_0().w_full().h_full()
                            .object_fit(ObjectFit::Fill),
                    );
                }
                None => {
                    viewport = viewport.child(
                        div().absolute().inset_0().flex().items_center().justify_center()
                            .child(crate::spinner::medium("正在解析音频…")),
                    );
                }
            }
            let mode = self.viewer.media.viz.as_ref().map(|viz| viz.mode).unwrap_or_default();
            let open = self.viewer.media.viz_menu;
            // 按钮在右下角、列表往上弹（用户 2026-12-09：选项放到底部变成上拉列表）。
            let mut picker = div().absolute().right(px(12.)).bottom(px(10.)).flex().flex_col().items_end();
            if open {
                // 弹层必须 occlude：不挡住的话下面那层 canvas 会先吃掉 mouse down。
                let mut list = div().id("viz-mode-menu").mb(px(6.)).w(px(96.)).p(px(4.))
                    .rounded(px(8.)).bg(rgb(0x17191c)).border_1().border_color(rgb(0x34383d))
                    .occlude().flex().flex_col().gap(px(1.));
                for (index, item) in crate::audio_viz::Mode::ALL.into_iter().enumerate() {
                    let active = item == mode;
                    list = list.child(
                        div().id(("viz-pick", index)).h(px(24.)).px(px(8.))
                            .flex().items_center().justify_between().rounded(px(5.))
                            .cursor_pointer().hover(move |s| s.bg(rgb(0x24282d)))
                            .text_size(px(11.5)).text_color(rgb(if active { 0xf2f4f6 } else { 0x8c939a }))
                            .on_mouse_down(MouseButton::Left, cx.listener(move |s, _: &MouseDownEvent, _, cx| {
                                if let Some(viz) = &mut s.viewer.media.viz { viz.set_mode(item); }
                                s.viewer.media.viz_menu = false;
                                cx.stop_propagation();
                                cx.notify();
                            }))
                            .child(item.label())
                            .child(if active {
                                icon("check", 11.0, 0x4a9eff).into_any_element()
                            } else {
                                div().w(px(11.)).into_any_element()
                            }),
                    );
                }
                picker = picker.child(list);
            }
            picker = picker.child(
                div().id("viz-mode").h(px(24.)).px(px(9.)).flex().items_center().gap(px(4.))
                    .rounded(px(6.)).cursor_pointer()
                    .bg(rgb(0x22262b)).hover(move |s| s.bg(rgb(0x2e333a)))
                    .text_size(px(11.5)).text_color(rgb(if open { 0xf2f4f6 } else { 0x9aa1a9 }))
                    .on_click(cx.listener(|s, _, _, cx| {
                        s.viewer.media.viz_menu = !s.viewer.media.viz_menu;
                        cx.notify();
                    }))
                    .child(mode.label())
                    .child(icon("arrow-up", 10.0, 0x8c939a)),
            );
            viewport = viewport.child(picker);
        } else if self.viewer.media.loader.is_some() {
            // 铺满视口再居中：只给 flex 的话它是普通流子项，会贴在视口顶部
            //（用户 2026-12-09：「图片等打开的时候位置太靠上了」）。
            viewport = viewport.child(div().absolute().inset_0().flex().items_center().justify_center()
                .text_color(rgb(self.pal().weak)).child(crate::spinner::medium(crate::i18n::tr("正在后台读取预览…"))));
        } else if self.viewer.media.error.is_none() {
            if self.viewer.media.player.is_some() {
                // 视频首帧还在解码：同样给动画，别让人以为卡死了。
                viewport = viewport.child(div().absolute().inset_0().flex().items_center().justify_center()
                    .text_color(rgb(self.pal().weak)).child(crate::spinner::medium(crate::i18n::tr("正在等待视频画面…"))));
            } else {
                let label = if self.viewer.media_side { "在左边选中一个文件，这里就会预览" }
                    else { "请选择一个文件预览" };
                viewport = viewport.child(div().p(px(16.)).text_size(px(12.)).text_color(rgb(self.pal().weak)).child(crate::i18n::tr(label)));
            }
        }
        // 模型：视口右上角画 Blender 风格 Gizmo，替代侧栏那排视角文字按钮。
        if self.viewer.media.model.is_some() {
            use crate::i18n::tr;
            let pal = self.pal();
            viewport = viewport.child(self.model_gizmo(cx));
            let m = self.viewer.media.model.as_ref().unwrap();
            let open = m.show_info;
            let eye = div().id("model-info-eye").size(px(22.)).rounded(px(8.)).cursor_pointer()
                .flex().items_center().justify_center().hover(|d| d.bg(rgba(0xffffff20)))
                .on_mouse_down(MouseButton::Left,cx.listener(|s,_,_,cx| {
                    if let Some(m) = &mut s.viewer.media.model { m.show_info = !m.show_info; }
                    cx.stop_propagation(); cx.notify();
                })).child(icon(if open { "eye" } else { "eye-off" },14.,0xe6ebf1));
            let mut info = div().rounded(px(10.)).occlude()
                .bg(rgba(0x000000a6)).text_color(rgb(0xd3d7dc)).text_size(px(10.5)).flex().flex_col();
            if open {
                let b = m.mesh.bounds();
                let [x,y,z] = b.size();
                let stats = m.stats;
                info = info.px(px(10.)).pt(px(4.)).pb(px(8.))
                    .child(div().flex().justify_between().items_center().text_color(rgb(0xffffff))
                        .child(tr("基本信息")).child(eye));
                for line in [
                    format!("{} {} · {} {}",tr("三角面"),stats.triangles,tr("顶点"),stats.vertices),
                    format!("{} {} · {} {} · Draw {}",tr("材质"),stats.materials,tr("贴图"),stats.textures,m.mesh.draw_calls),
                    format!("{} {x:.3} × {y:.3} × {z:.3}",tr("包围盒")),
                    format!("{} {:.3} · UV {}",tr("包围球半径"),b.radius(),tr(if m.has_uv {"有"} else {"无"})),
                ] { info = info.child(line); }
                if let Some(fps) = m.mesh.armature.as_ref().and_then(|a|a.clips.get(m.clip_index)).and_then(|c|c.fps) {
                    info = info.child(format!("{} · {fps} fps",tr("动画")));
                }
            } else { info = info.p(px(2.)).child(eye); }
            // 视口左上角浮卡栈：基本信息在上，骨架层级在下；两张都可点眼睛收起/展开。
            let mut cards = div().absolute().top(px(12.)).left(px(12.)).flex().flex_col().gap(px(8.)).items_start()
                .child(info);
            // 骨架层级：从右侧参数栏挪到视口左侧浮卡（和「基本信息」同款样式）。
            let joint_names: Vec<String> = m.mesh.armature.as_ref()
                .map(|a| a.nodes.iter().map(|n| if n.name.is_empty() { tr("（未命名）").to_string() } else { n.name.clone() }).collect())
                .unwrap_or_default();
            if !joint_names.is_empty() {
                let joint_depths: Vec<usize> = {
                    let a = m.mesh.armature.as_ref().unwrap();
                    let mut d = vec![0usize; a.nodes.len()];
                    for (i, n) in a.nodes.iter().enumerate() {
                        d[i] = n.parent.map(|p| d.get(p).copied().unwrap_or(0) + 1).unwrap_or(0);
                    }
                    d
                };
                let selected_joint = m.selected_joint;
                let skeleton_open = m.show_skeleton_list;
                let skeleton_eye = div().id("model-skeleton-eye").size(px(22.)).rounded(px(8.)).cursor_pointer()
                    .flex().items_center().justify_center().hover(|d| d.bg(rgba(0xffffff20)))
                    .on_mouse_down(MouseButton::Left, cx.listener(|s, _, _, cx| {
                        if let Some(m) = &mut s.viewer.media.model { m.show_skeleton_list = !m.show_skeleton_list; }
                        cx.stop_propagation(); cx.notify();
                    })).child(icon(if skeleton_open { "eye" } else { "eye-off" }, 14., 0xe6ebf1));
                let mut card = div().rounded(px(10.)).occlude()
                    .bg(rgba(0x000000a6)).text_color(rgb(0xd3d7dc)).text_size(px(10.5)).flex().flex_col();
                if skeleton_open {
                    card = card.w(px(204.)).px(px(10.)).pt(px(4.)).pb(px(6.))
                        .child(div().flex().justify_between().items_center().text_color(rgb(0xffffff))
                            .child(format!("{} ({})", tr("骨架层级"), joint_names.len()))
                            .child(skeleton_eye));
                    let list_h = ((joint_names.len() as f32) * 21. + 2.).min(300.);
                    let mut list = div().id("model-skeleton-list").w_full().h(px(list_h))
                        .overflow_y_scroll().flex().flex_col().gap(px(1.));
                    for (index, name) in joint_names.iter().enumerate() {
                        let indent = joint_depths.get(index).copied().unwrap_or(0).min(6);
                        let active = selected_joint == Some(index);
                        let color = if active { 0xf5c542 } else { 0xd3d7dc };
                        let name = name.clone();
                        list = list.child(
                            div().id(("model-joint-row", index)).h(px(20.)).w_full().flex_shrink_0()
                                .pl(px(4. + indent as f32 * 10.)).pr(px(4.))
                                .flex().items_center().gap(px(4.)).rounded(px(4.)).cursor_pointer()
                                .bg(if active { rgba(0xffffff1a) } else { rgba(0x00000000) })
                                .hover(|s| s.bg(rgba(0xffffff16)))
                                .text_size(px(10.5)).text_color(rgb(color))
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    if let Some(m) = &mut s.viewer.media.model {
                                        m.selected_joint = Some(index);
                                        // 用当前姿态算该节点世界坐标并聚焦。
                                        if let Some(a) = &m.mesh.armature {
                                            let local = a.sample(m.clip_index, m.clip_time);
                                            if let Some((pos, _, _)) = a.node_positions(&local).get(index) {
                                                m.camera.target = *pos;
                                                m.camera.distance = (m.mesh.bounds().radius().max(1e-3) * 0.9).max(1e-2);
                                            }
                                        }
                                        m.invalidate();
                                    }
                                    cx.notify();
                                }))
                                .child(div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(name)),
                        );
                    }
                    card = card.child(list);
                } else {
                    card = card.p(px(2.)).child(skeleton_eye);
                }
                cards = cards.child(card);
            }
            viewport = viewport.child(cards);
            if self.viewer.media.area().0 > 465. {
                viewport = viewport.child(div().absolute().bottom(px(10.)).left(px(12.))
                    .rounded(px(11.)).px(px(9.)).py(px(4.)).bg(rgba((pal.card << 8) | 0xdc))
                    .text_size(px(11.)).text_color(rgb(pal.text))
                    .child(crate::i18n::tr("中键旋转   Shift + 中键平移   Ctrl + 中键缩放   1 / 3 / 7 切视图")));
            }
        }
        let _ = cx;
        viewport
    }
    /// 视频倍速：一颗「1x」按钮 + 向上弹出的档位列表。
    ///
    /// 列表里 9 档（0.25x ~ 4x）。选中的那档打勾；点按钮本身收起 / 展开。
    fn speed_control(&self, on_dark: bool, cx: &mut Context<Self>) -> Div {
        // 亮色控制条上这套深色按钮会变成一块黑，跟着 `on_dark` 走。
        let (weak, seg_bg, hover_bg, menu_bg, menu_line, ink, ink_weak) = if on_dark {
            (0x8c939a, 0x2a2e33, 0x24282d, 0x17191c, 0x34383d, 0xf2f4f6, 0x8c939a)
        } else if self.store.settings.paper {
            let p=self.pal();
            (p.weak,p.bg,p.hover,p.card,p.line,p.text,p.weak)
        } else {
            (0x7a828b, 0xf1f4f7, 0xeaeef3, 0xffffff, 0xe2e4e7, 0x222529, 0x7a828b)
        };
        let speed = self.viewer.media.player.as_ref().map(|p| p.speed()).unwrap_or(1.);
        let open = self.viewer.media.speed_menu;
        let mut cell = div().relative().child(
            div().id("transport-speed").flex_shrink_0().h(px(24.)).px(px(9.)).flex().items_center()
                .rounded(px(6.)).bg(rgb(seg_bg)).hover(move |s| s.bg(rgb(hover_bg)))
                .text_size(px(11.5)).text_color(rgb(if open { ink } else { weak })).cursor_pointer()
                .on_click(cx.listener(|s, _, _, cx| {
                    s.viewer.media.speed_menu = !s.viewer.media.speed_menu;
                    cx.notify();
                }))
                .child(speed_label(speed)),
        );
        if open {
            // 往上弹：控制条压在画面底部，往下弹会被窗口下沿吃掉。
            //
            // 三条都是踩过的坑（用户 2026-11-25「切到 4x 之后回不到 1x」）：
            // 1. **显式高度**：`absolute` + 高度 auto 时这一层的 bounds 可能算成 0，
            //    内容照样画出来（overflow visible），但 hitbox 高度 0 → 哪一项都点不到。
            // 2. **occlude**：不挡住下层的话，弹层盖住的进度条（`transport-timeline`）
            //    会先收到 mouse down 并 `stop_propagation`。
            // 3. **on_mouse_down**：按下就生效，不依赖 down/up 配对成 click。
            let mut list = div().id("transport-speed-menu").absolute().left(px(0.)).bottom(px(28.))
                .w(px(88.)).h(px(214.)).p(px(4.)).rounded(px(8.)).bg(rgb(menu_bg))
                .border_1().border_color(rgb(menu_line))
                .occlude().flex().flex_col().gap(px(1.));
            for value in SPEEDS {
                let active = (speed - value).abs() < 0.01;
                list = list.child(
                    div().id(("speed", (value * 100.).round() as usize)).h(px(22.)).px(px(8.))
                        .flex().items_center().justify_between().rounded(px(5.))
                        .cursor_pointer().hover(move |s| s.bg(rgb(hover_bg)))
                        .text_size(px(11.5)).text_color(rgb(if active { ink } else { ink_weak }))
                        .on_mouse_down(MouseButton::Left, cx.listener(move |s, _: &MouseDownEvent, _, cx| {
                            if let Some(player) = &mut s.viewer.media.player { player.set_speed(value); }
                            s.viewer.media.speed_menu = false;
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .child(speed_label(value))
                        .child(if active {
                            icon("check", 11.0, 0x4a9eff).into_any_element()
                        } else {
                            div().w(px(11.)).into_any_element()
                        }),
                );
            }
            cell = cell.child(list);
        }
        cell
    }
    /// 底部控制条（黑色圆角块，上下两排）：
    /// 上排「时间 → 轨道 → 音量」，下排「时间/帧 分段（左）· 播放暂停（居中）· 帧率（右）」。
    fn viewer_transport(&mut self, cx: &mut Context<Self>) -> Div {
        let paused = self.viewer.media.player.as_ref().map(|p| p.is_paused()).unwrap_or(self.viewer.media.paused);
        let range=self.viewer.media.play_range;
        let narrow=self.viewer.media.area().0<760.;
        let ended = self.viewer.media.player.as_ref().is_some_and(|p| p.ended);
        let duration = self.viewer.media.duration();
        let position = self.viewer.media.scrub.map(|r| r * duration).unwrap_or_else(|| self.viewer.media.seconds());
        let animated_frames = self.viewer.media.player.is_none();
        let show_frames = self.viewer.media.show_frames;
        // 全屏时控制条压在视频画面上，永远用浅色一套；非全屏时跟着主题走 ——
        // 亮色主题下原来是一条纯黑长条，摆在白色预览区里太重（用户 2026-12-02）。
        let on_dark = self.store.settings.dark || self.viewer.media_fullscreen;
        let paper = !on_dark && self.store.settings.paper;
        let pal = self.pal();
        let (INK, WEAK, TRACK_BG, SEG_BG, SEG_ON): (u32, u32, u32, u32, u32) = if on_dark {
            (0xd7dbdf, 0x8c939a, 0x2c3035, 0x2a2e33, 0x0f1114)
        } else if paper {
            (pal.text, pal.weak, pal.inset, pal.bg, pal.active)
        } else {
            (0x2b3036, 0x7a828b, 0xe4e8ed, 0xf1f4f7, 0xffffff)
        };
        // 悬停底色、音量轨、圆点这些也在亮色下改浅。
        let hover_bg: u32 = if on_dark { 0x23272c } else if paper {pal.hover} else { 0xeaeef3 };
        let track_rail: u32 = if on_dark { 0x3a3f45 } else if paper {pal.inset} else { 0xd9dee5 };
        let knob: u32 = if on_dark { 0xe8eaec } else if paper {pal.text} else { 0xffffff };
        let time_text = if show_frames {
            let (frame, total) = self.viewer.media.frame_positions();
            format!("帧 {} / {}", frame, total)
        } else {
            format!(
                "{} / {}{}",
                crate::player::format_time(position),
                if duration > 0. { crate::player::format_time(duration) } else { "未知时长".into() },
                if animated_frames && !self.viewer.media.is_sequence { " · 动画循环播放" } else { "" }
            )
        };
        // ------------------------------------------------------------ 上排
        // 起止时间一直在轨道前面（用户要的就是这个顺序），音量在最右。
        let top_probe = std::env::var_os("CUBBY_GPUI_TRANSPORT_PROBE")
            .and_then(|_| std::env::var_os("CUBBY_GPUI_CONFIG"))
            .map(|cfg| std::path::PathBuf::from(cfg).join("top-bounds.txt"));
        let mut top = div().flex().items_center().gap(px(10.))
            .on_children_prepainted(move |b, _, _| {
                if let Some(p) = &top_probe {
                    let _ = std::fs::write(p, b.iter().map(|x| format!("{:?}", x)).collect::<Vec<_>>().join("\n"));
                }
            })
            .child(
                div().flex_shrink_0().whitespace_nowrap().text_size(px(11.5)).text_color(rgb(INK)).child(time_text),
            );
        // ------------------------------------------------------------ 下排
        let bottom_probe = std::env::var_os("CUBBY_GPUI_TRANSPORT_PROBE")
            .and_then(|_| std::env::var_os("CUBBY_GPUI_CONFIG"))
            .map(|cfg| std::path::PathBuf::from(cfg).join("bottom-bounds.txt"));
        let mut bottom = div().flex().items_center().mt(px(6.))
            .on_children_prepainted(move |b, _, _| {
                if let Some(p) = &bottom_probe {
                    let _ = std::fs::write(p, b.iter().map(|x| format!("{:?}", x)).collect::<Vec<_>>().join("\n"));
                }
            });
        // 时间 / 帧 切换：视频、GIF、图片序列都有时间轴，所以一律给这只分段。
        // 样式照布局面板那条（外框浅槽 + 选中格顶上来），只换成深色一套。
        if duration > 0. || self.viewer.media.is_sequence || self.viewer.media.animated() {
            let mut seg = div().flex().items_center().gap(px(2.)).p(px(2.)).rounded(px(7.)).bg(rgb(SEG_BG));
            for (id, label, active, frames) in [
                ("transport-mode-time", "时间", !show_frames, false),
                ("transport-mode-frame", "帧", show_frames, true),
            ] {
                seg = seg.child(
                    div().id(id).w(px(46.)).h(px(20.)).flex().items_center().justify_center().rounded(px(5.))
                        .when(active, |d| d.bg(rgb(SEG_ON)))
                        .text_size(px(11.5))
                        .text_color(rgb(if active { INK } else { WEAK }))
                        .cursor_pointer()
                        .on_click(cx.listener(move |s, _, _, cx| { s.viewer.media.show_frames = frames; cx.notify(); }))
                        .child(label),
                );
            }
            // 视频倍速：紧挨「时间 / 帧」右边（用户 2026-11-25 标注的位置），
            // 点开向上弹档位列表。GIF / 序列没有这一颗 —— 它们的倍速就是改帧率。
            let mut left = div().flex().items_center().gap(px(8.)).child(seg);
            if self.viewer.media.player.as_ref().is_some_and(|p| p.has_video) {
                left = left.child(self.speed_control(on_dark, cx));
            }
            bottom = bottom.child(div().flex_1().min_w_0().flex().items_center().justify_start().child(left));
        } else {
            bottom = bottom.child(div().flex_1());
        }
        // 播放 / 暂停：只剩这一颗，居中压在轨道下面（逐帧的 ⏮ / ⏭ 已去掉，逐帧仍走 `,` / `.`）。
        bottom = bottom.child(
            div().id("transport-play").w(px(30.)).h(px(26.)).flex_shrink_0().flex().items_center().justify_center()
                .rounded(px(6.)).cursor_pointer().hover(move |s| s.bg(rgb(hover_bg)))
                .on_click(cx.listener(|s, _, _, cx| { s.viewer.media.toggle(); cx.notify(); }))
                .child(icon(if paused && !ended { "play" } else { "pause" }, 13.0, INK)),
        );
        // 帧率只对「一帧一帧放」的 GIF / 图片序列有意义：视频不能改帧率
        //（用户 2026-11-20：「调整帧速率是 gif 等动图或者序列，视频不是的」）。

        // 摆在下排右端，和左边的分段同占一个 flex_1，播放按钮才真的居中。
        let mut right = div().flex_1().min_w_0().flex().items_center().justify_end();
        if self.viewer.media.is_sequence || self.viewer.media.gif_frames() {
            let animated = self.viewer.media.gif_frames();
            let next = if animated {
                match self.viewer.media.fps {
                    f if f <= 0. => 12.0,
                    f if f < 18. => 24.0,
                    f if f < 27. => 30.0,
                    _ => 0.0,
                }
            } else {
                match self.viewer.media.fps as i32 { 30 => 8., 8 => 6., 6 => 4., 4 => 2., 2 => 1., 12 => 24., 24 => 30., _ => 12. }
            };
            let label = if animated && self.viewer.media.fps <= 0. { "原速".to_string() } else { format!("{:.0} fps", self.viewer.media.fps) };
            right = right.child(
                div().id("transport-fps").flex_shrink_0().h(px(24.)).px(px(9.)).flex().items_center()
                    .rounded(px(6.)).bg(rgb(SEG_BG)).hover(move |s| s.bg(rgb(hover_bg)))
                    .text_size(px(11.5)).text_color(rgb(WEAK)).cursor_pointer()
                    .on_click(cx.listener(move |s, _, _, cx| { s.viewer.media.set_fps(next); cx.notify(); }))
                    .child(label),
            );
        }
        if duration > 0. && self.viewer.media.animated() {
            let cutting = self.viewer.media.cutting;
            for (id,cut,symbol,label) in [("range-loop",false,"refresh","范围循环"),("range-cut",true,"scissors","截取片段")] {
                let active = range.is_some() && cutting==cut;
                let color = if active {pal.accent} else {WEAK};
                right=right.child(div().id(id).ml(px(5.)).h(px(24.)).px(px(6.)).flex_shrink_0()
                    .flex().items_center().gap(px(3.)).rounded(px(6.)).cursor_pointer()
                    .bg(rgb(if active {SEG_ON}else{SEG_BG})).hover(move|d|d.bg(rgb(hover_bg)))
                    .text_size(px(11.)).text_color(rgb(color))
                    .child(icon(symbol,13.,color)).when(!narrow,|d|d.child(crate::i18n::tr(label)))
                    .on_click(cx.listener(move|s,_,_,cx|{s.viewer.media.toggle_range(cut);cx.notify();})));
            }
            if cutting {
                right=right.child(div().id("range-confirm").ml(px(4.)).h(px(24.)).px(px(5.)).flex_shrink_0()
                    .flex().items_center().gap(px(3.)).rounded(px(6.)).cursor_pointer()
                    .bg(rgb(SEG_BG)).text_size(px(11.)).text_color(rgb(INK))
                    .child(icon("check",14.,INK)).when(!narrow,|d|d.child(crate::i18n::tr("确认截取")))
                    .on_click(cx.listener(|s,_,_,cx|{s.viewer.media.export_range();cx.notify();})));
            }
        }
        // 「当前帧保存为图像」：视频 / GIF / 图片序列才有「当前帧」，摆在下排右端
        //（用户 2026-12-18 截图标注的位置）。
        if self.viewer.media.can_save_frame() {
            right = right.child(
                div().id("transport-save-frame").flex_shrink_0().ml(px(6.)).h(px(24.)).px(px(9.))
                    .flex().items_center().gap(px(4.))
                    .rounded(px(6.)).bg(rgb(SEG_BG)).hover(move |s| s.bg(rgb(hover_bg)))
                    .text_size(px(11.5)).text_color(rgb(WEAK)).cursor_pointer()
                    .on_click(cx.listener(|s, _, _, cx| { s.viewer.media.save_current_frame(); cx.notify(); }))
                    .child(icon("image", 12.0, WEAK))
                    .when(!narrow,|d|d.child(crate::i18n::tr("保存当前帧为图像"))),
            );
        }
        bottom = bottom.child(right);
        if duration > 0. {
            let ratio = (position / duration).clamp(0., 1.) as f32;
            let bounds_cell = self.viewer.media.timeline.clone();
            top = top.child(
                div().id("transport-timeline").flex_1().min_w_0().h(px(18.)).flex().items_center().cursor_pointer()
                    .child(canvas(
                        move |bounds, _, _| { bounds_cell.set(bounds); },
                        move |bounds, _, window, _| {
                            let track = Bounds::new(
                                point(bounds.origin.x, bounds.origin.y + bounds.size.height / 2. - px(2.)),
                                size(bounds.size.width, px(4.)),
                            );
                            window.paint_quad(fill(track, rgb(TRACK_BG)));
                            window.paint_quad(fill(
                                Bounds::new(track.origin, size(track.size.width * ratio, track.size.height)),
                                rgb(0x4a9eff),
                            ));
                            if let Some((a,b))=range {
                                let x=track.left()+track.size.width*a as f32;
                                let y=track.left()+track.size.width*b as f32;
                                // 范围与端点用绿色，和蓝色播放进度条（0x4a9eff）区分开。
                                window.paint_quad(fill(Bounds::new(point(x,track.top()-px(2.)),size(y-x,px(8.))),rgba(0x22c55e80)));
                                for at in [x,y] {
                                    window.paint_quad(fill(Bounds::new(point(at-px(2.),bounds.top()+px(1.)),size(px(4.),px(16.))),rgb(0x22c55e)));
                                }
                                let cursor=track.left()+track.size.width*ratio;
                                window.paint_quad(fill(Bounds::new(point(cursor-px(1.),bounds.top()+px(3.)),size(px(2.),px(12.))),rgb(INK)));
                            }
                        },
                    ).size_full())
                    // 按下只「预览」目标位置，**不暂停播放**（用户：跳进度的时候不要暂停我视频）；
                    // 抬手才真 seek，本来就播着的抬手继续播。
                    .on_mouse_down(MouseButton::Left, cx.listener(|s, e: &MouseDownEvent, _, cx| {
                        s.viewer.media.scrub_paused = s.viewer.media.player.as_ref().map(|p| p.is_paused()).unwrap_or(s.viewer.media.paused);
                        let v=&mut s.viewer.media;
                        let r=v.scrub_at(e.position.x);
                        if let Some((a,b))=v.play_range {
                            let (da,db)=((r-a).abs(),(r-b).abs());
                            if da.min(db)*f64::from(f32::from(v.timeline.get().size.width))<=9. {
                                v.range_handle=Some(if da<=db {LoopHandle::Start}else{LoopHandle::End});
                                v.set_paused(true);
                            }
                        }
                        if v.range_handle.is_none(){v.scrub=Some(r);}
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .on_mouse_move(cx.listener(|s, e: &MouseMoveEvent, _, cx| {
                        if s.viewer.media.range_handle.is_some() && e.dragging() {
                            let r=s.viewer.media.scrub_at(e.position.x);
                            s.viewer.media.move_range(r);
                            cx.notify();
                        } else if s.viewer.media.scrub.is_some() && e.dragging() {
                            s.viewer.media.scrub = Some(s.viewer.media.scrub_at(e.position.x));
                            cx.notify();
                        }
                    })),
            );
        } else {
            top = top.child(div().flex_1());
        }
        // 音量：图标 = 一键静音，滑轨 = 调大小（和工具栏那条同款：灰轨 + 圆点）。
        if self.viewer.media.player.as_ref().is_some_and(|p| p.has_audio) {
            let volume = self.store.settings.volume.clamp(0., 1.);
            let muted = self.store.settings.muted;
            let measured = self.rail_state.volume_bounds.clone();
            top = top
                .child(
                    div().id("transport-mute").w(px(24.)).h(px(26.)).flex_shrink_0().flex().items_center().justify_center()
                        .rounded(px(6.)).cursor_pointer().hover(move |s| s.bg(rgb(hover_bg)))
                        .on_click(cx.listener(|s, _, _, cx| {
                            s.store.settings.muted = !s.store.settings.muted;
                            s.sync_volume();
                            s.persist(cx);
                        }))
                        .child(icon(if muted { "tool-volume-off" } else { "tool-volume-on" }, 14.0, if muted { 0xd07a7a } else { WEAK })),
                )
                .child(
                    div().id("transport-volume").w(px(84.)).flex_shrink_0().h(px(22.))
                        .flex().items_center().cursor_pointer()
                        .on_mouse_down(MouseButton::Left, cx.listener(|s, e: &MouseDownEvent, _, cx| {
                            s.drag.volume_drag = true;
                            s.set_volume_at(e.position.x, cx);
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .on_mouse_move(cx.listener(|s, e: &MouseMoveEvent, _, cx| {
                            if s.drag.volume_drag { s.set_volume_at(e.position.x, cx); cx.notify(); }
                        }))
                        .on_mouse_up(MouseButton::Left, cx.listener(|s, _, _, cx| {
                            if s.drag.volume_drag {
                                s.drag.volume_drag = false;
                                s.persist(cx);
                            }
                        }))
                        .child(
                            // 记下**轨道**的 bounds（这一层的唯一 child 就是轨道）：
                            // 之前挂在轨道自己身上，`bounds.first()` 拿到的是那颗 12px 圆点，
                            // `set_volume_at` 拿它当整条轨道算比例 → 音量只剩 0 / 100 两级。
                            div()
                                .on_children_prepainted(move |bounds, _, _| {
                                    if let Some(track) = bounds.first() { measured.set(*track); }
                                })
                                .child(
                                    div()
                                        .relative().w(px(84.)).h(px(6.)).rounded(px(3.)).bg(rgb(track_rail))
                                        .child(
                                            div().absolute()
                                                .left(px((84. - 12.) * if muted { 0. } else { volume }))
                                                .top(px(-3.)).w(px(12.)).h(px(12.)).rounded(px(6.))
                                                .bg(rgb(if muted { WEAK } else { knob })),
                                        ),
                                ),
                        ),
                );
        }
        // 探针：`CUBBY_GPUI_TRANSPORT_PROBE=1` 时把控制条自己的 bounds 落到配置根，
        // 无头验收里量位置用（顺带回显几个交互状态，验证点击命中的是哪一颗）。
        let probe = std::env::var_os("CUBBY_GPUI_TRANSPORT_PROBE")
            .and_then(|_| std::env::var_os("CUBBY_GPUI_CONFIG"))
            .map(|cfg| std::path::PathBuf::from(cfg).join("transport-bounds.txt"));
        let state = format!(
            "show_frames={} paused={} fps={} speed={} menu={} duration={}",
            show_frames,
            paused,
            self.viewer.media.fps,
            self.viewer.media.player.as_ref().map(|p| p.speed()).unwrap_or(1.),
            self.viewer.media.speed_menu,
            duration
        );
        // 全屏时控制条不再占一行：`absolute` 贴在窗口底部，底色压成半透明，
        // 视频从下面透出来（用户 2026-11-25：「全屏后底部黑色的部分变成透明的
        // 叠加在视频上」）。`occlude` 防止下层的进度条 / 视口抢走按下事件。
        let fullscreen = self.viewer.media_fullscreen;
        let mut outer = if fullscreen {
            div().absolute().left(px(0.)).right(px(0.)).bottom(px(0.)).occlude()
        } else {
            div().flex_shrink_0().relative()
        };
        outer = outer
            .on_children_prepainted(move |bounds, window, _| {
                if let Some(path) = &probe {
                    let mut text = format!(
                        "{}\nwindow={:?} viewport={:?} scale={}\n",
                        state,
                        window.bounds(),
                        window.viewport_size(),
                        window.scale_factor()
                    );
                    text.push('\n');
                    text.push_str(&bounds.iter().map(|b| format!("{:?}", b)).collect::<Vec<_>>().join("\n"));
                    let _ = std::fs::write(path, text);
                }
            })
            .px(px(if fullscreen { 16. } else { 12. }))
            .pb(px(if fullscreen { 16. } else { 10. }))
            .pt(px(4.));
        outer.child(
            div().w_full().px(px(12.)).py(px(8.)).rounded(px(12.))
                // 全屏压在画面上用半透明黑；窗口内则跟主题 —— 亮色给白条，
                // 原来那块纯黑在白色预览区里太重（用户 2026-12-02）。
                .bg(if fullscreen {
                    rgba(0x000000b3)
                } else if self.store.settings.dark {
                    rgb(0x000000)
                } else {
                    rgb(if paper {pal.card} else {0xffffff})
                })
                .when(fullscreen, |s| s.border_1().border_color(rgba(0xffffff1f)))
                .when(!fullscreen && !self.store.settings.dark, |s| s.border_1().border_color(rgb(if paper {pal.line} else {0xe6e9ed})))
                .flex().flex_col().child(top).child(bottom),
        )
    }
    fn copy_preview(&mut self, cx: &mut Context<Self>) {
        // 有选区就只复制这一段；没有就复制整份内容（文本 / 压缩包目录都适用）。
        let text = self.viewer.media.selection_text()
            .or_else(|| self.viewer.media.text.as_ref().map(|text| text.text.clone()))
            .unwrap_or_else(|| self.viewer.media.rows.iter().map(|row| row.as_ref()).collect::<Vec<_>>().join("\n"));
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.viewer.media.toast = Some(("已复制到剪贴板".into(), Instant::now()));
    }
    /// 文本预览的右键菜单：复制（有选区就复制选区）/ 全选 / 清除选择。
    ///
    /// 和文件卡片的右键菜单同一套画法（`menu_frame` + `menu_item`），
    /// 顶栏胶囊里只留一个复制图标，这里才是「文本工具」那套入口。
    pub(crate) fn text_context_menu(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) -> Div {
        let has_selection = self.viewer.media.has_selection();
        let mut menu = self.menu_frame(at, 176.);
        menu = menu.child(
            self.menu_item("text-copy", "copy", if has_selection { "复制选中内容" } else { "复制全部" }, false)
                .on_click(cx.listener(|s, _, _, cx| {
                    s.menu.text_menu_at = None;
                    s.copy_preview(cx);
                    cx.notify();
                })),
        );
        menu = menu.child(
            self.menu_item("text-select-all", "files", "全选", false)
                .on_click(cx.listener(|s, _, _, cx| {
                    s.menu.text_menu_at = None;
                    s.viewer.media.select_all_text();
                    cx.notify();
                })),
        );
        if has_selection {
            menu = menu.child(
                self.menu_item("text-clear", "x", "清除选择", false)
                    .on_click(cx.listener(|s, _, _, cx| {
                        s.menu.text_menu_at = None;
                        s.viewer.media.clear_selection();
                        cx.notify();
                    })),
            );
        }
        menu
    }
    /// 抬手时提交时间轴的拖动（`finish_scrub` 是 Viewer 私有的，根节点只经这个口子）。
    pub(crate) fn commit_scrub(&mut self, cx: &mut Context<Self>) {
        if self.viewer.media.scrub.is_some() || self.viewer.media.range_handle.is_some() {
            self.viewer.media.finish_scrub();
            cx.notify();
        }
    }
    pub(crate) fn media_key(&mut self, key: &str, modifiers: Modifiers, cx: &mut Context<Self>) -> bool {
        if self.viewer.media.pdf.as_mut().is_some_and(|p|p.key(key,self.viewer.preview)) {cx.notify();return true;}
        if !self.viewer.preview { return false; }
        // 裁切模式收窄键盘：Esc 只退裁切，回车确认。
        if self.viewer.media.crop.is_some() {
            match key {
                "escape" => self.viewer.media.cancel_crop(cx),
                "enter" => self.viewer.media.confirm_crop(cx),
                _ => {}
            }
            cx.notify();
            return true;
        }
        // F5 / Ctrl+R：重新加载当前文件（yw-look 0.5.0）。放在预览层最前面，
        // 让任意媒体（图片 / 视频 / 模型 / 文本）都能重载。
        if key == "f5" || (modifiers.control && key == "r") {
            self.viewer.media.reload(cx);
            cx.notify();
            return true;
        }
        if !modifiers.alt && !modifiers.shift {
            if let Some(model) = &mut self.viewer.media.model {
                use std::f32::consts::{FRAC_PI_2 as q, PI};
                let side = if modifiers.control { -1. } else { 1. };
                let view = match key {
                    "1" | "numpad1" => Some((if modifiers.control { PI } else { 0. }, 0.)),
                    "3" | "numpad3" => Some((q * side, 0.)),
                    "7" | "numpad7" => Some((0., q * side)),
                    _ => None,
                };
                if let Some((yaw, pitch)) = view {
                    model.set_axis_view(yaw, pitch);
                    cx.notify();
                    return true;
                }
            }
        }
        // 模型视口快捷键：W 切线框、B 切骨骼（yw-look 约定）。
        if !modifiers.control && !modifiers.alt {
            if let Some(model) = &mut self.viewer.media.model {
                match key {
                    "n" => { model.hide_panel = !model.hide_panel; cx.notify(); return true; }
                    "home" => { self.viewer.media.reset_view(); cx.notify(); return true; }
                    "w" => { model.toggle_wireframe(); cx.notify(); return true; }
                    "b" => { model.show_bones = !model.show_bones; model.invalidate(); cx.notify(); return true; }
                    "f" | "." | "decimal" if model.selected.is_some() => {
                        let point = model.selected.as_ref().unwrap().point;
                        model.camera.target = point;
                        model.camera.distance = (model.mesh.bounds().radius().max(1e-3) * 0.9).max(1e-2);
                        model.invalidate(); cx.notify(); return true;
                    }
                    "escape" if model.selected.is_some() => {
                        model.selected = None; model.invalidate(); cx.notify(); return true;
                    }
                    _ => {}
                }
            }
        }
        // 模型有动画片段时，Space/左右交给时间轴（yw-look 的快捷键约定）；
        // 其他预览仍保持 Space=返回、左右=切文件的现有行为。
        if self.viewer.media.model.as_ref()
            .is_some_and(|m| m.mesh.armature.as_ref().is_some_and(|a| !a.clips.is_empty()))
        {
            match key {
                "space" => {
                    if let Some(m) = &mut self.viewer.media.model {
                        m.clip_playing = !m.clip_playing;
                    }
                    cx.notify();
                    return true;
                }
                "left" | "right" => {
                    let delta = if key == "left" { -1 } else { 1 };
                    if let Some(m) = &mut self.viewer.media.model { m.step_frame(delta); }
                    cx.notify();
                    return true;
                }
                _ => {}
            }
        }
        match key {
            "c" if modifiers.control && (self.viewer.media.text.is_some() || self.viewer.media.archive_count.is_some()) => self.copy_preview(cx),
            "a" if modifiers.control && self.viewer.media.text.is_some() => self.viewer.media.select_all_text(),
            "s" if modifiers.control && self.viewer.media.editable() => self.viewer.media.save_current(cx),
            "left" if !modifiers.alt => self.preview_step(-1, cx),
            "right" if !modifiers.alt => self.preview_step(1, cx),
            // 视频 / 动图：空格 = 播放/暂停（和画布播放层、常见播放器的习惯一致，用户 2026-12-18）；
            // 静态预览（图片 / 文本 / PDF 等）空格仍是「返回」（和顶栏圆形返回按钮同一动作）。
            // 退出预览统一走 Esc 或返回按钮；`,` / `.` 逐帧不变。
            "space" if self.viewer.media.animated() => self.viewer.media.toggle(),
            "space" => { self.viewer.preview = false; self.viewer.media.close(cx); }
            "," if self.viewer.media.animated() => self.viewer.media.step(-1),
            "." if self.viewer.media.animated() => self.viewer.media.step(1),
            "pageup" if self.viewer.media.pdf.is_some() => self.viewer.media.turn_page(-1),
            "pagedown" if self.viewer.media.pdf.is_some() => self.viewer.media.turn_page(1),
            // 有选区时 Esc 只清选择，再按一次才退出预览（文本工具的习惯）。
            "escape" if self.viewer.media.has_selection() => self.viewer.media.clear_selection(),
            "escape" => { self.viewer.preview = false; self.viewer.media.close(cx); }
            // 预览层是模态：不能把删除、重命名、方向键泄漏给后面的文件列表。
            _ => {}
        }
        cx.notify(); true
    }
}

/// 交给 Windows 外壳打开（文件 = 默认程序，目录 = 资源管理器**进入该目录**）。
///
/// 目录也走这里，而不是 GPUI 的 `reveal_path` —— 那个只会在父目录里选中它，
/// 用户点「在资源管理器中打开」期望是进去（2026-11-20）。
pub(crate) fn open_external(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{core::PCWSTR, Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL}};
    // 外壳不认 `\\?\` 前缀（和 SHFileOperationW 一样），先剥掉。
    let path = crate::backend::win32_path(path);
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let verb: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
    let result = unsafe { ShellExecuteW(None, PCWSTR(verb.as_ptr()), PCWSTR(path.as_ptr()), None, None, SW_SHOWNORMAL) };
    if result.0 as isize <= 32 { Err(format!("无法用默认程序打开文件（系统错误 {}）", result.0 as isize)) } else { Ok(()) }
}

pub fn check_file(path: &Path, report: &Path) -> anyhow::Result<()> {
    let scratch = std::env::temp_dir().join(format!("cubby-preview-check-{}", std::process::id()));
    let mut loader = Loader::new(path.to_owned(), scratch);
    let result = loader.rx.recv_timeout(Duration::from_secs(60))?;
    if let Some(thread) = loader.thread.take() { thread.join().map_err(|_| anyhow::anyhow!("解码线程异常"))?; }
    let data = match result {
        Ok(Loaded::Image(clip)) => {
            let count = clip.frames.len(); let dimensions = clip.frames[0].dimensions(); let first = clip.frames[0].get_pixel(0, 0).0;
            let mut viewer = Viewer { clip: Some(clip), ..Default::default() };
            viewer.advance(Duration::from_millis(50)); viewer.set_paused(true); let position = viewer.position;
            viewer.advance(Duration::from_secs(3)); let frozen = viewer.position == position; viewer.step(1); let stepped = viewer.seconds();
            viewer.seek(0.5); let seek = viewer.seconds();
            serde_json::json!({"ok":true,"kind":"image","frames":count,"dimensions":dimensions,"first_pixel_bgra":first,"pause_frozen":frozen,"step_seconds":stepped,"seek_seconds":seek,"worker_joined":true,"decoded_frames_released":true})
        }
        Ok(Loaded::Text(text)) => serde_json::json!({"ok":true,"kind":"text","encoding":text.encoding,"truncated":text.truncated,"characters":text.text.chars().count(),"rows":text_rows(&text.text).len()}),
        Ok(Loaded::Archive { items, total }) => serde_json::json!({"ok":true,"kind":"archive","total":total,"displayed":items.len()}),
        Ok(Loaded::Media(info)) => {
            let mut player = Player::open(path, info).map_err(anyhow::Error::msg)?;
            let start = Instant::now(); let mut frames = 0;
            // 探针用：`CUBBY_FRAME_DUMP=<png>` 把最后解出来的一帧原样存下来，
            // 用来分辨「接缝在源素材 / 在解码器 / 在投影」。
            let mut last: Option<RgbaImage> = None;
            while start.elapsed() < Duration::from_secs(2) {
                if let Some(frame) = player.tick() { frames += 1; last = Some(frame); }
                if player.error.is_some() { break; }
                std::thread::sleep(Duration::from_millis(10));
            }
            if let Ok(out) = std::env::var("CUBBY_FRAME_DUMP") {
                if let Some(mut frame) = last.clone() {
                    for pixel in frame.pixels_mut() { pixel.0.swap(0, 2); }
                    let _ = frame.save(&out);
                }
            }
            player.set_paused(true); let at = player.position(); std::thread::sleep(Duration::from_millis(40));
            let frozen = (player.position() - at).abs() < 0.001;
            let data = serde_json::json!({"ok":player.error.is_none() && (!player.has_video || frames > 0),"kind":"media","video":player.has_video,"audio":player.has_audio,"duration":player.duration,"decoded_frames":frames,"pause_frozen":frozen,"warning":player.warning,"error":player.error});
            drop(player); data
        }
        Ok(Loaded::Pdf { clip, page, count }) => serde_json::json!({"ok":true,"kind":"pdf","page":page,"pages":count,"dimensions":clip.frames[0].dimensions()}),
        Ok(Loaded::Model { mesh }) => serde_json::json!({"ok":true,"kind":"model","vertices":mesh.positions.len()}),
        Ok(Loaded::Lut { summary, .. }) => serde_json::json!({"ok":true,"kind":"lut","summary":summary}),
        Err(error) => serde_json::json!({"ok":false,"error":error,"worker_joined":true}),
    };
    std::fs::write(report, serde_json::to_vec_pretty(&data)?)?;
    if data["ok"] != true { anyhow::bail!("预览检查失败：{}", data); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn gif(path: &Path) {
        let mut encoder = image::codecs::gif::GifEncoder::new(std::fs::File::create(path).unwrap());
        encoder.set_repeat(image::codecs::gif::Repeat::Infinite).unwrap();
        for (color, delay) in [([255, 0, 0, 255], 40), ([0, 255, 0, 255], 120), ([0, 0, 255, 255], 200)] {
            encoder.encode_frame(image::Frame::from_parts(image::RgbaImage::from_pixel(48, 32, image::Rgba(color)), 0, 0, image::Delay::from_numer_denom_ms(delay, 1))).unwrap();
        }
    }
    #[core::prelude::v1::test]
    fn real_gif_full_resolution_bgra_and_variable_delays() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("动画.gif"); gif(&path);
        let clip = preview::decode(&path, &AtomicBool::new(false)).unwrap();
        assert_eq!(clip.frames.len(), 3); assert_eq!(clip.frames[0].dimensions(), (48, 32));
        assert_eq!(clip.frames[0].get_pixel(20, 10).0, [0, 0, 255, 255]);
        assert_eq!(clip.duration(), Duration::from_millis(360));
    }
    #[core::prelude::v1::test]
    fn frame_output_name_carries_timestamp_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        std::fs::write(&source, b"x").unwrap();
        let first = frame_output_path(&source, 267.9);
        assert_eq!(first.file_name().unwrap().to_str().unwrap(), "clip_04m27s.png");
        std::fs::write(&first, b"x").unwrap();
        let second = frame_output_path(&source, 267.9);
        assert_eq!(second.file_name().unwrap().to_str().unwrap(), "clip_04m27s_1.png");
        let long = frame_output_path(&source, 3723.0);
        assert_eq!(long.file_name().unwrap().to_str().unwrap(), "clip_1h02m03s.png");
    }
    #[core::prelude::v1::test]
    fn saving_gif_frame_writes_rgba_png_of_the_shown_frame() {
        // 用户 2026-12-18：「添加一个按钮，当前帧保存为图像」。
        // GIF 帧在内存里是 BGRA，写 PNG 前要换回 RGBA，否则红蓝颠倒。
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("动画.gif"); gif(&path);
        let clip = preview::decode(&path, &AtomicBool::new(false)).unwrap();
        let mut viewer = Viewer { path: Some(path.clone()), clip: Some(clip), ..Default::default() };
        viewer.position = Duration::from_millis(10); // 第 0 帧（红）
        assert!(viewer.can_save_frame());
        viewer.save_current_frame();
        let mut out = None;
        for _ in 0..500 {
            if let Some(result) = viewer.frame_job.as_ref().and_then(|job| job.poll()) {
                viewer.frame_job = None;
                out = Some(result.expect("GIF 当前帧应能保存"));
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = out.expect("等待保存当前帧超时");
        assert_eq!(out.file_name().unwrap().to_str().unwrap(), "动画_00m00s.png");
        let saved = image::open(&out).unwrap().to_rgba8();
        assert_eq!(saved.dimensions(), (48, 32));
        assert_eq!(saved.get_pixel(20, 10).0, [255, 0, 0, 255], "BGRA 换回 RGBA 后应是红色");
    }
    #[core::prelude::v1::test]
    fn space_toggles_playback_for_animated_media_only() {
        // 用户 2026-12-18：预览视频时按空格应该是播放/暂停，而不是直接退出预览。
        // `media_key` 里空格的分支靠 `animated()` 分流：视频/动图走 toggle，静态预览仍返回。
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("动图.gif"); gif(&path);
        let clip = preview::decode(&path, &AtomicBool::new(false)).unwrap();
        let mut viewer = Viewer::default();
        assert!(!viewer.animated(), "静态预览（图片/文本/PDF）空格仍应是返回");
        viewer.clip = Some(clip);
        assert!(viewer.animated(), "视频/动图应把空格让给播放/暂停");
        let before = viewer.paused;
        viewer.toggle();
        assert_eq!(viewer.paused, !before, "第一次按空格应切换暂停状态，而不是退出预览");
        viewer.toggle();
        assert_eq!(viewer.paused, before, "再按一次恢复原状态");
    }
    #[core::prelude::v1::test]
    fn rotate_flip_and_channels_keep_the_base_reusable() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("edit.png");
        image::RgbaImage::from_pixel(4, 2, image::Rgba([9, 8, 7, 255])).save(&path).unwrap();
        let clip = preview::decode(&path, &AtomicBool::new(false)).unwrap();
        let base = clip.frames[0].clone();
        let turned = Transform::IDENTITY.rotate_cw().apply(&base);
        assert_eq!(turned.dimensions(), (2, 4));
        // 两次 90° 之后再转回来，像素回到原样（说明每次都从 base 重算）。
        let back = Transform::IDENTITY.rotate_cw().rotate_cw().rotate_cw().apply(&base);
        assert_eq!(back.get_pixel(0, 0).0, base.get_pixel(0, 0).0);
    }
    #[core::prelude::v1::test]
    fn long_unicode_lines_are_split_without_losing_content() {
        let rows = text_rows(&"汉".repeat(1000)); assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|row| row.display.chars().count() <= 248)); assert_eq!(text_rows("").len(), 1);
    }
    #[core::prelude::v1::test]
    fn model_render_follows_viewport_aspect() {
        for (area, expected) in [
            ((625., 785.), (625, 785)),
            ((230., 420.), (230, 420)),
            ((1920., 1080.), (1280, 720)),
            ((1080., 1920.), (720, 1280)),
            ((2560., 1440.), (1280, 720)),
        ] {
            assert_eq!(model_render_size(area), expected);
        }
    }

    #[core::prelude::v1::test]
    fn model_navigation_keeps_resolution_and_reuses_pose() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../serpent-model/tests/fixtures/Wave.glb");
        let (mut model, _) = ModelView::from_mesh(serpent_model::load(&path).unwrap(), &path);
        model.viewport_size = model_render_size((1920., 1080.));
        model.invalidate_pose();
        let pose = model.posed.clone().unwrap();
        assert_eq!(model.begin_frame(), Some((1280, 720)));
        let (_tx, rx) = mpsc::channel();
        model.rx = Some(rx);
        model.camera.orbit(0.1, 0.2);
        model.invalidate();
        assert_eq!(model.begin_frame(), None);
        model.camera.pan_pixels(15., 20., 1080.);
        model.invalidate();
        model.rx = None;
        assert_eq!(model.begin_frame(), Some((1280, 720)));
        model.camera.zoom(1.2);
        model.invalidate();
        assert_eq!(model.begin_frame(), Some((1280, 720)));
        model.set_axis_view(0., 0.);
        assert_eq!(model.begin_frame(), Some((1280, 720)));
        assert_eq!(model.begin_frame(), None);
        assert!(Arc::ptr_eq(&pose, model.posed.as_ref().unwrap()));
        model.step_frame(1);
        assert!(!Arc::ptr_eq(&pose, model.posed.as_ref().unwrap()));
        assert_eq!(model.begin_frame(), Some((1280, 720)));
    }

    #[core::prelude::v1::test]
    fn viewport_fit_uses_actual_available_bounds() {
        assert_eq!(fit_scale((1000, 500), (400., 180.)), 0.36);
        assert_eq!(fit_scale((48, 32), (480., 320.)), 10.);
        let viewer = Viewer::default();
        viewer.timeline.set(Bounds::new(point(px(112.), px(90.)), size(px(400.), px(16.))));
        assert_eq!(viewer.scrub_at(px(312.)), 0.5); assert_eq!(viewer.scrub_at(px(0.)), 0.);
    }
    #[core::prelude::v1::test]
    fn zoom_counts_in_uploaded_texture_pixels() {
        // 预览会把大图降采样再上传（14400 宽压到 3600）。缩放倍率如果按**原图**算，
        // 渲染那边乘的却是**贴图**像素数，滚一格画面就会缩成原来三分之一
        // （用户：「图片预览不能放大，只能缩小」）。
        let mut media = Viewer::default();
        media.shown = (3600, 1800);
        media.viewport.set(Bounds::new(point(px(0.), px(0.)), size(px(600.), px(600.))));
        let fit = media.scale(media.area());
        assert!((fit - 600. / 3600.).abs() < 1e-6, "适应窗口应按贴图尺寸算：{fit}");
        media.zoom_by(1.1);
        let zoom = media.zoom.expect("滚一格必须有倍率");
        assert!((zoom - fit * 1.1).abs() < 1e-5, "放大后应是适应倍率的 1.1 倍：{zoom} vs {fit}");
        assert!(zoom * 3600. > 600., "放大后画面必须比视口宽，才叫放大");
        media.zoom_by(1. / 1.1);
        assert!((media.zoom.unwrap() - fit).abs() < 1e-5, "缩回来应回到适应倍率");
    }
    #[core::prelude::v1::test]
    fn crop_draft_keeps_a_usable_frame() {
        let mut viewer = Viewer::default();
        viewer.viewport.set(Bounds::new(point(px(0.), px(0.)), size(px(200.), px(100.))));
        viewer.image_rect.set(Bounds::new(point(px(0.), px(0.)), size(px(200.), px(100.))));
        viewer.crop = Some(CropDraft::new());
        viewer.crop_begin(point(px(2.), px(2.)));
        viewer.crop_move(point(px(120.), px(60.)), false);
        let rect = viewer.crop.unwrap().rect;
        assert!(rect[0] < rect[2] && rect[1] < rect[3]);
        assert!(rect[2] - rect[0] >= edit::CROP_MIN);
    }

    fn simple_textured_model() -> serpent_model::Mesh {
        let mut mesh = serpent_model::Mesh::default();
        mesh.positions = vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]];
        mesh.normals = vec![[0., 0., 1.]; 3];
        mesh.uvs = vec![[0., 0.], [1., 0.], [0., 1.]];
        mesh.triangles = vec![[0, 1, 2]];
        mesh.tri_material = vec![0];
        let texture = serpent_model::Texture { width: 1, height: 1, pixels: vec![10, 20, 30, 255] };
        mesh.materials.push(serpent_model::Material {
            texture: Some(texture.clone()), roughness_texture: Some(texture), ..Default::default()
        });
        mesh.analyze();
        mesh
    }

    #[core::prelude::v1::test]
    fn scalar_map_channel_mix_covers_all_choices() {
        let mut texture = serpent_model::Texture { width: 1, height: 1, pixels: vec![10, 20, 30, 40] };
        super::apply_map_channel(&mut texture, 0);
        assert_eq!(texture.pixels, vec![10, 20, 30, 40]);
        for (channel, expected) in [(1u8, 20u8), (2, 30), (3, 40), (4, 20)] {
            let mut texture = serpent_model::Texture { width: 1, height: 1, pixels: vec![10, 20, 30, 40] };
            super::apply_map_channel(&mut texture, channel);
            assert_eq!(&texture.pixels[..3], &[expected, expected, expected]);
            assert_eq!(texture.pixels[3], 255);
        }
    }

    #[core::prelude::v1::test]
    fn clearing_one_model_map_keeps_the_other_textures() {
        let dir = tempfile::tempdir().unwrap();
        let (model, _) = ModelView::from_mesh(simple_textured_model(), &dir.path().join("unit-test.glb"));
        let mut viewer = Viewer::default();
        viewer.model = Some(model);
        assert!(viewer.clear_pbr_texture(serpent_model::pbr::TextureKind::Albedo).unwrap());
        let model = viewer.model.as_ref().unwrap();
        assert!(model.mesh.materials.iter().all(|m| m.texture.is_none()));
        assert!(model.mesh.materials.iter().all(|m| m.roughness_texture.is_some()));
        assert!(model.map_thumbs[0].is_none());
        assert!(model.map_thumbs[2].is_some());
        assert!(model.mesh.texture_slots.iter().all(|slot| slot.channel != "Base Color"));
    }

    #[core::prelude::v1::test]
    fn cycling_model_channel_reloads_from_the_same_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("channel.png");
        image::RgbaImage::from_pixel(1, 1, image::Rgba([10, 20, 30, 255])).save(&path).unwrap();
        let (mut model, _) = ModelView::from_mesh(simple_textured_model(), &dir.path().join("unit-test.glb"));
        model.textures.set(serpent_model::pbr::TextureKind::Roughness, path.clone());
        let mut viewer = Viewer::default();
        viewer.model = Some(model);
        let kind = serpent_model::pbr::TextureKind::Roughness;
        for (channel, expected) in [(1u8, 20u8), (2, 30), (3, 255), (4, 20)] {
            assert!(viewer.cycle_model_channel(kind).unwrap());
            let model = viewer.model.as_ref().unwrap();
            assert_eq!(model.map_channel[kind.index()], channel);
            let tex = model.mesh.materials[0].roughness_texture.as_ref().unwrap();
            assert_eq!(&tex.pixels[..3], &[expected, expected, expected], "channel {channel}");
        }
    }
}

#[cfg(test)]
mod pano_video_tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn video_frame_becomes_an_equirect_source() {
        // 模拟播放器给的一帧 2:1 BGRA 球面图：正前方涂红（BGRA 里红是 [0,0,255]）。
        let mut frame = RgbaImage::from_pixel(720, 360, image::Rgba([10, 20, 30, 255]));
        frame.put_pixel(360, 180, image::Rgba([0, 0, 255, 255]));
        let source = Viewer::video_equirect(&frame, None).expect("2:1 应识别为等距柱面");
        assert_eq!(source.dimensions(), (720, 360));
        // 输出是 RGBA：正前方那点应该是红色。
        assert_eq!(source.get_pixel(360, 180).0[0], 255);
        assert_eq!(source.get_pixel(0, 0).0[0], 30);
    }
    #[::core::prelude::v1::test]
    fn sixteen_by_nine_frames_stay_equirect() {
        // 视频帧不再靠比例猜双鱼眼：16:9 照投，绝不摊成两只圆盘。
        // 摊错会在两眼交界处凭空造出一条半透明重影带。
        let frame = RgbaImage::from_pixel(400, 225, image::Rgba([40, 50, 60, 255]));
        let source = Viewer::video_equirect(&frame, None).expect("16:9 也要照投");
        assert_eq!(source.dimensions(), (400, 225));
        assert_eq!(source.get_pixel(200, 100).0, [60, 50, 40, 255]); // BGRA→RGBA
    }
    #[::core::prelude::v1::test]
    fn forced_dual_fisheye_still_unwraps() {
        // 用户在 360 菜单里显式选「双鱼眼」时仍然摊平，这是手动通道，不受默认影响。
        let frame = RgbaImage::from_pixel(400, 225, image::Rgba([0, 0, 0, 255]));
        let source = Viewer::video_equirect(&frame, Some(crate::pano::Layout::DualFisheye))
            .expect("显式选了就该能转");
        assert_eq!(source.dimensions(), (400, 200));
    }
    #[::core::prelude::v1::test]
    fn flat_is_still_rejected_when_forced() {
        let frame = RgbaImage::from_pixel(400, 225, image::Rgba([0, 0, 0, 255]));
        assert!(Viewer::video_equirect(&frame, Some(crate::pano::Layout::Flat)).is_err());
    }
}

#[cfg(test)]
#[core::prelude::v1::test]
#[ignore = "Requires optional Wave.glb"]
fn skeletal_preview() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../serpent-model/tests/fixtures/Wave.glb");
    let (mut model, _) = ModelView::from_mesh(serpent_model::load(&path).unwrap(), &path);
    let rig = model.mesh.armature.clone().unwrap();
    assert!(rig.has_skin() && rig.weights.iter().any(|w| w.weights[1] > 0.));
    assert_eq!(rig.skins[0].joints.len(), 5);
    let dt = Duration::from_secs_f32(1. / 24.);
    assert!(!model.advance_clip(dt));
    model.clip_playing = true;
    model.update_pose();
    let rest = model.posed.clone().unwrap();
    let output = std::env::var_os("CUBBY_RIG_FRAMES").map(PathBuf::from);
    let mut gpu_frames = 0;
    let mut first = None;
    for frame in 0..72 {
        let mesh = model.posed.as_ref().unwrap();
        let local = rig.sample(0, model.clip_time);
        let segments = rig.bone_segments(&local);
        assert_eq!(segments.len(), 4);
        if frame == 18 {
            assert_ne!(mesh.id, rest.id);
            assert!((mesh.positions.last().unwrap()[0] - rest.positions.last().unwrap()[0]).abs() > 0.5);
            assert_eq!(mesh.positions[0], rest.positions[0]);
        }
        if let Some(dir) = &output {
            let opts = serpent_model::RenderOptions {
                width: 480, height: 540, camera: model.camera, mode: model.mode,
                environment: None, env_background: false, background: [28,30,34],
                ground: model.ground, exposure: model.exposure, tuning: model.tuning,
            };
            let mut pixels = match crate::model_gpu::render(mesh, &opts) {
                Some(p) => { gpu_frames += 1; p }
                None => serpent_model::render(mesh, &opts),
            };
            if frame == 0 { first = Some(pixels.clone()); }
            if frame == 18 { assert_ne!(first.as_ref().unwrap().as_raw() == pixels.as_raw(), true); }
            let mut both = RgbaImage::new(960, 540);
            image::imageops::replace(&mut both, &pixels, 0, 0);
            draw_bone_overlay(&mut pixels, &segments, &model.camera);
            draw_joint_labels(&mut pixels, &rig.node_positions(&local), &model.camera, None);
            image::imageops::replace(&mut both, &pixels, 480, 0);
            both.save(dir.join(format!("{frame:03}.png"))).unwrap();
        }
        assert!(model.advance_clip(dt));
    }
    println!("GPU frames: {gpu_frames}");
    assert!(model.clip_time.min((3. - model.clip_time).abs()) < 0.0001);
    model.advance_clip(dt);
    assert!((model.clip_time - dt.as_secs_f32()).abs() < 0.0001);
}

#[cfg(test)]
#[core::prelude::v1::test]
fn initial_shading_uses_bound_maps_with_uvs() {
    use serpent_model::{DisplayMode, Mesh, Material, Texture};
    let mut mesh=Mesh::default();
    mesh.positions=vec![[0.,0.,0.],[1.,0.,0.],[0.,1.,0.]];
    mesh.triangles=vec![[0,1,2]];
    mesh.uvs=vec![[0.,0.],[1.,0.],[0.,1.]];
    let path=Path::new("nonexistent-test-folder/mesh.obj");
    assert_eq!(ModelView::from_mesh(mesh.clone(),path).0.mode, DisplayMode::Shaded);
    mesh.materials.push(Material {texture:Some(Texture {width:1,height:1,pixels:vec![255;4]}),..Default::default()});
    mesh.tri_material=vec![0];
    assert_eq!(ModelView::from_mesh(mesh.clone(),path).0.mode, DisplayMode::Pbr);
    mesh.uvs.clear();
    assert_eq!(ModelView::from_mesh(mesh,path).0.mode, DisplayMode::Shaded);
}

// 按原图像素对齐两条边，靠近边缘时整体移回图内。
fn pixel_crop(rect:[f32;4],(dw,dh):(u32,u32),(w,h):(u32,u32))->[f32;4] {
    let axis=|a:f32,b:f32,n:u32,len:u32|{
        let start=(((a+b)*n as f32-len as f32)*0.5).round().clamp(0.,(n-len) as f32);
        (start/n as f32,(start+len as f32)/n as f32)
    };
    let (x,r)=axis(rect[0],rect[2],dw,w);
    let (y,b)=axis(rect[1],rect[3],dh,h);
    [x,y,r,b]
}

#[cfg(test)]
#[core::prelude::v1::test]
fn crop_exact_pixels_on_edges(){
    let image=RgbaImage::new(701,509);
    for size in [(1,1),(701,509),(317,295)] {
        let rect=pixel_crop([0.91,0.01,1.,0.05],image.dimensions(),size);
        assert_eq!(edit::crop(&image,rect).unwrap().dimensions(),size);
    }
}
