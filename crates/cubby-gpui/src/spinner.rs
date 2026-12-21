//! 全局加载动画：所有「正在…」占位共用同一套预烤 SVG 帧。
//!
//! GPUI 的 resvg 不执行 SVG 里的 CSS 动画，所以这里把 `cubby-push.svg` 预光栅化成
//! 30 帧（只有仓鼠身后三条速度横线在动，仓鼠本体和盒子静止），**帧号按墙钟取**，
//! 不需要任何逐站点的计数器 —— 任何一处画了它，动画就自动走起来。
//!
//! 驱动方式（见 [`mark`] / [`active`]）：渲染时画一次就刷新时间戳，`Root::pump`
//! 看到时间戳还新鲜就 `cx.notify()`。没有任何站点在画时自动停，不占平时渲染。
//!
//! 用户 2026-12-09：「不止这个需要加 svg 动画，所有加载过程都加」——
//! 以前只有网格空态一处有动画，其余九处加载全是纯文字，看着像卡死。

use gpui::prelude::*;
use gpui::{div, img, px, Div, ObjectFit, RenderImage, SharedString};
use std::cell::{Cell, OnceCell};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 预烤帧数。30 帧 × 60ms = 1.8 秒一轮。
const FRAMES: usize = 30;
/// 每帧停留多久。
const FRAME_MS: u128 = 60;
/// 距离上一次「画过动画」超过这么久，就认为没人需要它了。
const ACTIVE_WINDOW_MS: u64 = 250;

thread_local! {
    /// 预烤好的帧。第一次有人画 spinner 时才光栅化（启动不花钱）。
    static FRAMES_CACHE: OnceCell<Vec<Arc<RenderImage>>> = OnceCell::new();
    /// 动画相位起点。帧号 = 经过时间 / FRAME_MS，全程只读。
    static START: Instant = Instant::now();
    /// 最近一次有站点画了 spinner 的时刻。
    static LAST_DRAWN: Cell<Option<Instant>> = Cell::new(None);
}

/// 第 `i` 帧的 SVG 源码：三条速度横线按相位改写位移/透明度。
///
/// 抽成纯函数是为了能直接单测（不碰光栅化）。
fn frame_source(template: &str, i: usize) -> String {
    const MARKER: &str = "transform=\"translate(0 0)\" opacity=\"1\"";
    let mut source = template.to_owned();
    for line in 0..3u32 {
        // 1.8 秒一轮，三条线错开 1/3 周期。
        let phase = ((i as f32 / FRAMES as f32) - line as f32 / 3.0).rem_euclid(1.0);
        let (x, alpha) = if phase < 0.10 {
            (30.0, 0.0)
        } else if phase < 0.24 {
            let t = (phase - 0.10) / 0.14;
            (30.0 * (1.0 - t), t)
        } else if phase < 0.56 {
            let t = (phase - 0.24) / 0.32;
            (-28.0 * t, 1.0)
        } else if phase < 0.70 {
            let t = (phase - 0.56) / 0.14;
            (-28.0 - 27.0 * t, 1.0 - t)
        } else {
            (-55.0, 0.0)
        };
        source = source.replacen(
            MARKER,
            &format!("transform=\"translate({x:.2} 0)\" opacity=\"{alpha:.2}\""),
            1,
        );
    }
    source
}

/// 把 SVG 模板逐帧改写三条速度横线的位移/透明度后光栅化。
///
/// SVG 里三条线都写成 `transform="translate(0 0)" opacity="1"`，这里按相位
/// 逐条 `replacen` 掉 —— 顺序必须和 SVG 里出现的顺序一致。
fn bake() -> Vec<Arc<RenderImage>> {
    let template = include_str!("../assets/cubby-push.svg");
    let mut frames = Vec::with_capacity(FRAMES);
    for i in 0..FRAMES {
        let source = frame_source(template, i);
        let Ok(tree) = resvg::usvg::Tree::from_str(&source, &resvg::usvg::Options::default())
        else {
            continue;
        };
        let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(400, 300) else { continue };
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::identity(),
            &mut pixmap.as_mut(),
        );
        let Some(mut rgba) = image::RgbaImage::from_raw(400, 300, pixmap.take()) else {
            continue;
        };
        // resvg 出的是预乘 alpha，GPUI 要直通 alpha：先把颜色还原，再换到 BGRA。
        for pixel in rgba.pixels_mut() {
            let alpha = pixel.0[3] as u32;
            if alpha > 0 && alpha < 255 {
                for channel in &mut pixel.0[..3] {
                    *channel = ((*channel as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
                }
            }
            pixel.0.swap(0, 2);
        }
        frames.push(Arc::new(RenderImage::new(smallvec::smallvec![
            image::Frame::new(rgba)
        ])));
    }
    frames
}

/// 当前该画第几帧（按墙钟，不依赖任何 pump 记账）。
fn current() -> Option<Arc<RenderImage>> {
    FRAMES_CACHE.with(|cell| {
        let frames = cell.get_or_init(bake);
        let index = (START.with(|start| start.elapsed().as_millis() / FRAME_MS) as usize) % FRAMES;
        frames.get(index).cloned()
    })
}

/// 记一笔「这一帧有人画了 spinner」。`Root::pump` 据此决定要不要继续 notify。
pub fn mark() {
    LAST_DRAWN.with(|cell| cell.set(Some(Instant::now())));
}

/// 现在还有没有站点在画 spinner。`pump_wants_fast` 和 `pump` 都问它。
pub fn active() -> bool {
    LAST_DRAWN.with(|cell| {
        cell.get().is_some_and(|at| at.elapsed() < Duration::from_millis(ACTIVE_WINDOW_MS))
    })
}

/// 只画图案（不带文字），给已经有容器的站点用。
///
/// `width : height` 保持 SVG 的 4:3，否则仓鼠会被压扁。
pub fn picture(width: f32, height: f32) -> Div {
    mark();
    let mut out = div()
        .w(px(width))
        .h(px(height))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center();
    if let Some(frame) = current() {
        out = out.child(
            img(frame)
                .w(px(width))
                .h(px(height))
                .object_fit(ObjectFit::Contain),
        );
    }
    out
}

/// 大号：居中一列（图案 + 文案），给内容区空态用。
pub fn large(label: impl Into<SharedString>) -> Div {
    // 用户反馈 0.1.219：图案太大且偏上，缩到一半并整体下移一点。
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(2.))
        .child(picture(112., 84.).mt(px(24.)).mb(px(-8.)))
        .child(div().text_size(px(12.)).child(label.into()))
}

/// 中号：给窗格里的占位（材质球、Cryptomatte 遮罩、水印预览、查看器）。
pub fn medium(label: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .child(picture(72., 54.))
        .child(div().text_size(px(12.)).child(label.into()))
}

/// 行内：图案 + 文案横排，给导航行 / 状态条 / 角标用。
pub fn inline(label: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .min_w_0()
        .child(picture(24., 18.))
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(label.into()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKER: &str = "transform=\"translate(0 0)\" opacity=\"1\"";

    #[test]
    fn template_has_exactly_three_speed_lines() {
        // 模板里必须有且只有三条待替换的速度线：少了 replacen 会漏改，
        // 多了会把仓鼠本体/盒子也一起挪走。
        let template = include_str!("../assets/cubby-push.svg");
        assert_eq!(template.matches(MARKER).count(), 3);
    }

    #[test]
    fn every_marker_gets_replaced() {
        let template = include_str!("../assets/cubby-push.svg");
        for i in 0..FRAMES {
            let source = frame_source(template, i);
            assert!(!source.contains(MARKER), "第 {i} 帧还有没替换掉的标记");
        }
    }

    #[test]
    fn frames_actually_differ() {
        // 相邻帧必须真的不一样，否则动画是死的（用户看到的就是一张静图）。
        let template = include_str!("../assets/cubby-push.svg");
        let a = frame_source(template, 0);
        let b = frame_source(template, 8);
        assert_ne!(a, b);
    }

    #[test]
    fn loop_closes_cleanly() {
        // 相位是 1.8 秒一轮，第 0 帧和第 FRAMES 帧应当回到同一个相位。
        let template = include_str!("../assets/cubby-push.svg");
        assert_eq!(frame_source(template, 0), frame_source(template, FRAMES));
    }

    #[test]
    fn bakes_every_frame() {
        assert_eq!(bake().len(), FRAMES);
    }

    #[test]
    fn active_tracks_marking() {
        LAST_DRAWN.with(|cell| cell.set(None));
        assert!(!active());
        mark();
        assert!(active());
    }

    #[test]
    fn current_frame_is_available() {
        assert!(current().is_some());
    }
}
