//! 子文件夹图标：改走位图（`folder_icon` 里用 tiny-skia 真光栅化，带真模糊），
//! 按尺寸 + 主题缓存，画的时候直接贴图。
//!
//! 悬停动画（背板撑开 / 前片压扁 / 三张纸散开）是**画出来的**，不是整体缩放，
//! 所以每一档进度都是一张独立的位图。一档要 ~15ms（release，131px @2x），
//! 放在界面线程里一帧一档会让动画卡成幻灯片 —— 于是：
//! 指针一进卡片就把缺的档位全部丢给后台线程，界面线程只贴**当前已就绪**
//! 的最接近那一档，档位随算随到（`poll()` 每拍取回）。
use gpui::{prelude::*, *};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex, mpsc},
};

/// 缓存键：宽、高、光栅像素宽高、主题、色调、档位、**图标名**。
/// 图标名进 key 是必须的：左栏换了图标，玻璃上那颗也得换（用户：两边一一对应）。
type Key = (u32, u32, u32, u32, bool, crate::folder_icon::Tint, u32, String);
type Job = ((f32, f32, f32, bool, crate::folder_icon::Tint, String), u32); // (宽, 高, scale, dark, tint, icon), 档位
type Done = (Key, u32, u32, Vec<u8>);

thread_local! {
    static CACHE: RefCell<HashMap<Key, Arc<RenderImage>>> = RefCell::new(HashMap::new());
    /// 已经派给后台、还没回来的档位（防重复排队）。
    static INFLIGHT: RefCell<HashSet<Key>> = RefCell::new(HashSet::new());
}

/// 悬停进度分档：0/8 … 8/8。8 档在 140ms 里刚好一档 ~17ms，
/// 和后台单张光栅化的 15ms 基本对齐 —— 档位是「算得过来」的。
const LEVELS: f32 = 8.0;

fn key_of(w: f32, h: f32, scale: f32, dark: bool, tint: crate::folder_icon::Tint, icon: &str, level: u32) -> Key {
    (
        w.round() as u32,
        h.round() as u32,
        (w * scale).round() as u32,
        (h * scale).round() as u32,
        dark,
        tint,
        level,
        icon.to_owned(),
    )
}

/// 预乘 RGBA → 预乘 BGRA（GPUI 的 RenderImage 要 BGRA）。
fn to_render_image(pw: u32, ph: u32, rgba: Vec<u8>) -> Arc<RenderImage> {
    let mut buf = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        buf.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
    }
    let img = image::RgbaImage::from_raw(pw, ph, buf).expect("尺寸和缓冲一致");
    let frame = image::Frame::new(img);
    Arc::new(RenderImage::new(smallvec::smallvec![frame]))
}

// ---------------------------------------------------------------------------
// 后台光栅化：两个 worker，共享一条队列。
// ---------------------------------------------------------------------------

struct Workers {
    tx: mpsc::Sender<Job>,
    rx: Mutex<mpsc::Receiver<Done>>,
}

thread_local! {
    static WORKERS: RefCell<Option<Arc<Workers>>> = RefCell::new(None);
}

fn workers() -> Arc<Workers> {
    WORKERS.with(|slot| {
        let mut slot = slot.borrow_mut();
        slot.get_or_insert_with(|| {
            let (job_tx, job_rx) = mpsc::channel::<Job>();
            let (done_tx, done_rx) = mpsc::channel::<Done>();
            let job_rx = Arc::new(Mutex::new(job_rx));
            for _ in 0..2 {
                let job_rx = job_rx.clone();
                let done_tx = done_tx.clone();
                std::thread::Builder::new()
                    .name("cubby-folder-icon".into())
                    .spawn(move || {
                        loop {
                            let job = { job_rx.lock().unwrap().recv() };
                            let Ok(((w, h, scale, dark, tint, icon), level)) = job else { break };
                            let (pw, ph, rgba) =
                                crate::folder_icon::image(w, h, scale, dark, tint, level as f32 / LEVELS, &icon);
                            let key = key_of(w, h, scale, dark, tint, &icon, level);
                            if done_tx.send((key, pw, ph, rgba)).is_err() {
                                break;
                            }
                        }
                    })
                    .ok();
            }
            Arc::new(Workers { tx: job_tx, rx: Mutex::new(done_rx) })
        })
        .clone()
    })
}

/// 主泵每拍调一次：把后台算好的档位收进缓存。返回 true = 有新增（要重绘）。
pub fn poll() -> bool {
    let Some(workers) = WORKERS.with(|w| w.borrow().clone()) else { return false };
    let mut changed = false;
    loop {
        let msg = { workers.rx.lock().unwrap().try_recv() };
        let Ok((key, pw, ph, rgba)) = msg else { break };
        INFLIGHT.with(|s| s.borrow_mut().remove(&key));
        let img = to_render_image(pw, ph, rgba);
        CACHE.with(|c| c.borrow_mut().insert(key, img));
        changed = true;
    }
    changed
}

/// 取某一档：命中就用；没命中就把这只文件夹**所有缺的档**排给后台，
/// 先退回缓存里最接近的低档（动画就随着档位陆续到达一格一格推进）。
fn image_for(w: f32, h: f32, scale: f32, dark: bool, tint: crate::folder_icon::Tint, icon: &str, level: u32) -> Arc<RenderImage> {
    let exact = key_of(w, h, scale, dark, tint, icon, level);
    if let Some(img) = CACHE.with(|c| c.borrow().get(&exact).cloned()) {
        return img;
    }
    // 排后台：1…8 全排上（0 档永远同步算，出卡片时就用它）。
    let missing: Vec<u32> = (1..=LEVELS as u32)
        .filter(|lv| CACHE.with(|c| !c.borrow().contains_key(&key_of(w, h, scale, dark, tint, icon, *lv))))
        .filter(|lv| INFLIGHT.with(|s| s.borrow_mut().insert(key_of(w, h, scale, dark, tint, icon, *lv))))
        .collect();
    if !missing.is_empty() {
        let tx = workers().tx.clone();
        for lv in missing {
            let _ = tx.send(((w, h, scale, dark, tint, icon.to_owned()), lv));
        }
    }
    // 退回：从目标档往下找已就绪的（都没有就同步算 0 档）。
    for lv in (0..level).rev() {
        if let Some(img) = CACHE.with(|c| c.borrow().get(&key_of(w, h, scale, dark, tint, icon, lv)).cloned()) {
            return img;
        }
    }
    let rest = key_of(w, h, scale, dark, tint, icon, 0);
    if let Some(img) = CACHE.with(|c| c.borrow().get(&rest).cloned()) {
        return img;
    }
    let (pw, ph, rgba) = crate::folder_icon::image(w, h, scale, dark, tint, 0.0, icon);
    let img = to_render_image(pw, ph, rgba);
    CACHE.with(|c| c.borrow_mut().insert(rest, img.clone()));
    img
}

/// `lift`：0 = 静止、1 = 指针停住。
///
/// 动画全在**光栅化**里（背板撑开 + 前片压扁 + 三张纸散开，见 `folder_icon::image`），
/// 贴图矩形本身不缩放 —— 用户明确否掉了「整个文件夹放大」那种做法。
pub fn element(_path: &Path, dark: bool, tint: crate::folder_icon::Tint, lift: f32, icon: String) -> AnyElement {
    canvas(|_, _, _| (), move |bounds, _, window, _| {
        // GPUI 在 Windows 上可能报 1.0，位图按实际 DPI 拉伸会糊，至少按 2x 光栅化。
        let scale = window.scale_factor().max(2.0);
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if w < 2.0 || h < 2.0 {
            return;
        }
        let level = (lift.clamp(0.0, 1.0) * LEVELS).round() as u32;
        let img = image_for(w, h, scale, dark, tint, &icon, level);
        window.paint_image(bounds, Corners::default(), img, 0, false).ok();
    })
    .size_full()
    .into_any_element()
}
