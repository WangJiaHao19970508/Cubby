//! Continuous PDF view. Only nearby rasterized pages stay resident.
use super::*;
use std::collections::BTreeMap;

const GAP: f32 = 12.;
type Page = Result<Arc<RenderImage>, String>;
pub(super) struct Reader {
    count: u32,
    top: u32,
    offset: f32,
    ratio: f32,
    ratios: BTreeMap<u32, f32>,
    cache: BTreeMap<u32, Page>,
    pending: Option<(u32, Loader)>,
    area: (f32, f32),
    scale: f32,
    picker: Option<u32>,
    input: String,
    /// 右侧滑轨拖动中：`(按下时的指针 y, 按下时的滚动位置)`，坐标与窗口级鼠标事件一致。
    bar_drag: Option<(f32, f32)>,
}
impl Reader {
    pub(super) fn new(count: u32, first: RgbaImage) -> Self {
        let ratio = first.height() as f32 / first.width().max(1) as f32;
        let mut reader = Self {
            count: count.max(1),
            top: 0,
            offset: 0.,
            ratio,
            ratios: Default::default(),
            cache: Default::default(),
            pending: None,
            area: (0., 0.),
            scale: 1.,
            picker: None,
            input: String::new(),
            bar_drag: None,
        };
        reader.insert(0, first);
        reader
    }
    fn insert(&mut self, page: u32, pixels: RgbaImage) {
        self.ratios
            .insert(page, pixels.height() as f32 / pixels.width().max(1) as f32);
        self.cache.insert(
            page,
            Ok(Arc::new(RenderImage::new(smallvec::smallvec![
                image::Frame::new(pixels)
            ]))),
        );
    }
    fn width(&self) -> f32 {
        ((self.area.0 - 32.).min(1280.) * self.scale).max(1.)
    }
    fn step(&self, i: u32) -> f32 {
        GAP + (self.width() * self.ratios.get(&i).copied().unwrap_or(self.ratio)).max(1.)
    }
    pub(super) fn jump(&mut self, i: u32) {
        self.top = i.min(self.count - 1);
        self.offset = 0.;
        self.picker = None;
        self.input.clear();
    }
    fn scroll(&mut self, dy: f32) {
        self.offset += dy;
        while self.offset < 0. && self.top > 0 {
            self.top -= 1;
            self.offset += self.step(self.top);
        }
        while self.top + 1 < self.count && self.offset >= self.step(self.top) {
            self.offset -= self.step(self.top);
            self.top += 1;
        }
        let max = if self.top + 1 == self.count {
            (self.step(self.top) + GAP - self.area.1).max(0.)
        } else {
            self.step(self.top)
        };
        self.offset = self.offset.clamp(0., max);
    }
    /// 可滚动行程的最大值：取 `scroll` 规范化后停在最后一页时的最大偏移，
    /// 与 `scroll_pos` / `scroll_to` 在全区间严格互逆（末页不足一屏时也能到底）。
    fn max_scroll(&self) -> f32 {
        let before: f32 = (0..self.count.saturating_sub(1)).map(|i| self.step(i)).sum();
        before + (self.step(self.count - 1) + GAP - self.area.1).max(0.)
    }
    fn scroll_pos(&self) -> f32 {
        (0..self.top).map(|i| self.step(i)).sum::<f32>() + self.offset
    }
    fn thumb_h(&self) -> f32 {
        let view = self.area.1;
        let max = self.max_scroll();
        (view * view / (view + max)).clamp(28., view)
    }
    fn drag_bar(&mut self, pointer_y: f32) {
        let Some((start_y, start_pos)) = self.bar_drag else { return };
        let max = self.max_scroll();
        let track = (self.area.1 - self.thumb_h()).max(1.);
        self.scroll_to(start_pos + (pointer_y - start_y) * max / track);
    }
    fn scroll_to(&mut self, pos: f32) {
        let target = pos.clamp(0., self.max_scroll());
        let mut acc = 0.;
        let mut page = 0u32;
        while page + 1 < self.count {
            let s = self.step(page);
            if target < acc + s {
                break;
            }
            acc += s;
            page += 1;
        }
        self.top = page;
        self.offset = (target - acc).max(0.);
        self.scroll(0.);
        self.picker = None;
    }
    fn visible(&self) -> Vec<(u32, f32)> {
        let mut y = GAP - self.offset;
        let mut result = Vec::new();
        for page in self.top..self.count {
            if y >= self.area.1 {
                break;
            }
            result.push((page, y));
            y += self.step(page);
        }
        result
    }
    pub(super) fn current(&self) -> u32 {
        if self.top + 1 < self.count && self.step(self.top) - self.offset < self.area.1 * 0.25 {
            self.top + 1
        } else {
            self.top
        }
    }
    pub(super) fn turn(&mut self, delta: isize) {
        self.jump(self.current().saturating_add_signed(delta as i32));
    }
    pub(super) fn release(&mut self, cx: &mut App) {
        for img in std::mem::take(&mut self.cache).into_values().flatten() {
            cx.defer(move |cx| cx.drop_image(img, None));
        }
    }
    pub(super) fn tick(&mut self, area: (f32, f32), path: &Path, cx: &mut App) -> bool {
        if area.0 < 40. || area.1 < 20. {
            return false;
        }
        let mut changed = self.area != area;
        if changed {
            let fraction = self.offset / self.step(self.top);
            self.area = area;
            self.offset = fraction * self.step(self.top);
            self.scroll(0.);
        }
        if let Some((i, loader)) = &self.pending {
            let i = *i;
            let ready = match loader.rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(_) => Some(Err("PDF 解码中断".into())),
            };
            if let Some(r) = ready {
                self.pending = None;
                match r {
                    Ok(Loaded::Pdf { mut clip, .. }) => {
                        let fraction = self.offset / self.step(self.top);
                        self.insert(i, clip.frames.remove(0));
                        self.offset = fraction * self.step(self.top);
                        self.scroll(0.);
                    }
                    Err(e) => {
                        self.cache.insert(i, Err(e));
                    }
                    _ => unreachable!(),
                }
                changed = true;
            }
        }
        if !changed && self.pending.is_some() {
            return false;
        }
        let last = self.visible().last().map(|v| v.0).unwrap_or(self.top);
        let start = self.top.saturating_sub(1);
        let end = (last + 1).min(self.count - 1);
        self.cache.retain(|i, page| {
            if (start..=end).contains(i) {
                return true;
            }
            if let Ok(img) = page {
                let img = img.clone();
                cx.defer(move |cx| cx.drop_image(img, None));
            }
            false
        });
        if self.pending.is_none() {
            if let Some(i) = (self.top..=end)
                .chain([start])
                .find(|i| !self.cache.contains_key(i))
            {
                let path = path.to_owned();
                let count = self.count;
                self.pending = Some((
                    i,
                    Loader::spawn(move |cancel| {
                        preview::pdf_page(&path, i, cancel).map(|clip| Loaded::Pdf {
                            clip,
                            page: i,
                            count,
                        })
                    }),
                ));
            }
        }
        changed
    }
    pub(super) fn key(&mut self, key: &str, active: bool) -> bool {
        if self.picker.is_some() {
            match key {
                "escape" => self.picker = None,
                "enter" | "return" => {
                    if let Ok(n) = self.input.parse::<u32>() {
                        if n > 0 && n <= self.count {
                            self.jump(n - 1);
                        }
                    }
                }
                "backspace" => {
                    self.input.pop();
                }
                k if k.len() == 1 && k.as_bytes()[0].is_ascii_digit() && self.input.len() < 10 => {
                    self.input.push_str(k)
                }
                _ => {}
            }
            return true;
        }
        if !active {
            return false;
        }
        match key {
            "home" => self.jump(0),
            "end" => self.jump(self.count - 1),
            "up" => self.scroll(-64.),
            "down" => self.scroll(64.),
            _ => return false,
        }
        true
    }
}
impl Root {
    /// 窗口级鼠标移动里跟进 PDF 滑轨拖动：指针压不到滑块上也能连续拖动。
    pub(crate) fn pdf_bar_drag_move(&mut self, pointer_y: f32, held: bool, cx: &mut Context<Self>) {
        let Some(pdf) = &mut self.viewer.media.pdf else { return };
        if pdf.bar_drag.is_none() {
            return;
        }
        if held {
            pdf.drag_bar(pointer_y);
        } else {
            pdf.bar_drag = None;
        }
        cx.notify();
    }

    pub(crate) fn pdf_bar_drag_end(&mut self, cx: &mut Context<Self>) {
        if let Some(pdf) = &mut self.viewer.media.pdf {
            if pdf.bar_drag.take().is_some() {
                cx.notify();
            }
        }
    }

    pub(super) fn pdf_page_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let pdf = self.viewer.media.pdf.as_ref().unwrap();
        let pal = self.pal();
        let number = if pdf.picker.is_some() && !pdf.input.is_empty() {
            pdf.input.clone()
        } else {
            (pdf.current() + 1).to_string()
        };
        div()
            .id("pdf-choose")
            .px(px(7.))
            .h(px(23.))
            .rounded(px(6.))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap(px(4.))
            .text_size(px(11.5))
            .text_color(rgb(pal.text))
            .bg(rgb(if pdf.picker.is_some() {
                pal.active
            } else {
                pal.widget
            }))
            .hover(move |s| s.bg(rgb(pal.hover)))
            .child(format!("{number} / {}", pdf.count))
            .child(icon("chevron-down", 12., pal.weak))
            .on_click(cx.listener(|s, _, _, cx| {
                if let Some(p) = &mut s.viewer.media.pdf {
                    p.input.clear();
                    p.picker = if p.picker.is_none() {
                        Some(p.current() / 20 * 20)
                    } else {
                        None
                    };
                    cx.notify();
                }
            }))
    }

    pub(super) fn pdf_view(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let pal = self.pal();
        let reader = self.viewer.media.pdf.as_ref().unwrap();
        let rect = self.viewer.media.viewport.clone();
        let mut body = div()
            .id("pdf-scroll")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(rgb(pal.bg))
            .child(
                canvas(move |bounds, _, _| rect.set(bounds), |_, _, _, _| {})
                    .absolute()
                    .inset_0(),
            )
            .on_scroll_wheel(cx.listener(|s, e: &ScrollWheelEvent, _, cx| {
                let Some(p) = &mut s.viewer.media.pdf else {
                    return;
                };
                let dy = match e.delta {
                    ScrollDelta::Pixels(d) => f32::from(d.y),
                    ScrollDelta::Lines(d) => d.y * 42.,
                };
                if e.modifiers.control {
                    let fraction = p.offset / p.step(p.top);
                    p.scale = (p.scale * (dy * 0.0016).exp()).clamp(0.35, 2.5);
                    p.offset = fraction * p.step(p.top);
                    p.scroll(0.);
                } else {
                    p.scroll(-dy);
                }
                p.picker = None;
                cx.stop_propagation();
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|s, _, _, cx| {
                    if let Some(p) = &mut s.viewer.media.pdf {
                        if p.picker.take().is_some() {
                            cx.notify();
                        }
                    }
                }),
            );
        for (page, y) in reader.visible() {
            let w = reader.width();
            let frame = div()
                .absolute()
                .left(px((reader.area.0 - w) * 0.5))
                .top(px(y))
                .w(px(w))
                .h(px(reader.step(page) - GAP))
                .bg(rgb(0xffffff))
                .shadow_sm()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(rgb(0x60656c));
            body = body.child(match reader.cache.get(&page) {
                Some(Ok(image)) => frame.child(
                    img(image.clone())
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                ),
                Some(Err(error)) => frame.child(error.clone()),
                None => frame.child(format!("{} / {}", page + 1, reader.count)),
            });
        }
        // 右侧滑轨：外观和行程换算与外层网格的 `grid_scrollbar` 一致。
        let view = reader.area.1;
        let max = reader.max_scroll();
        if max > 0.5 && view > 40. {
            let thumb_h = reader.thumb_h();
            let track = (view - thumb_h).max(1.);
            let top = (reader.scroll_pos() / max).clamp(0., 1.) * track;
            let tint = if reader.bar_drag.is_some() { 0xd8 } else { 0x86 };
            body = body.child(
                div()
                    .id("pdf-scrollbar")
                    .absolute()
                    .occlude()
                    .right(px(2.))
                    .top(px(top))
                    .w(px(6.))
                    .h(px(thumb_h))
                    .rounded(px(3.))
                    .bg(rgba(pal.weak * 256 + tint))
                    .hover(move |s| s.bg(rgba(pal.weak * 256 + 0xd8)))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, cx.listener(|s, e: &MouseDownEvent, _, cx| {
                        if let Some(p) = &mut s.viewer.media.pdf {
                            p.bar_drag = Some((f32::from(e.position.y), p.scroll_pos()));
                            p.picker = None;
                        }
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(|s, _, _, cx| {
                        if let Some(p) = &mut s.viewer.media.pdf {
                            p.bar_drag = None;
                        }
                        cx.notify();
                    })),
            );
        }
        if let Some(start) = reader.picker {
            let mut panel = div()
                .absolute()
                .right(px(10.))
                .top(px(4.))
                .w(px(222.))
                .occlude()
                .p(px(8.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .rounded(px(9.))
                .shadow_lg()
                .bg(rgb(pal.card))
                .border_1()
                .border_color(rgb(pal.line))
                .text_size(px(11.))
                .text_color(rgb(pal.text))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
            let mut header = div().flex().justify_between().items_center();
            for delta in [-20i32, 20] {
                let target = start.saturating_add_signed(delta);
                let enabled = target < reader.count && target != start;
                header = header.child(
                    self.icon_btn(
                        if delta < 0 { "pdf-less" } else { "pdf-more" },
                        if delta < 0 {
                            "chevron-left"
                        } else {
                            "chevron-right"
                        },
                        24.,
                        22.,
                        pal.weak,
                    )
                    .when(!enabled, |d| d.opacity(0.32))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if enabled && let Some(p) = &mut s.viewer.media.pdf {
                            p.picker = Some(target);
                            cx.notify();
                        }
                    })),
                );
                if delta < 0 {
                    header = header.child(if reader.input.is_empty() {
                        crate::i18n::tr("输入页码后回车").to_owned()
                    } else {
                        format!("{} / {}", reader.input, reader.count)
                    });
                }
            }
            panel = panel.child(header);
            for row in 0..4 {
                let mut line = div().flex().gap(px(4.));
                let a = start + row * 5;
                if a >= reader.count {
                    break;
                }
                for i in a..(a + 5).min(reader.count) {
                    line = line.child(
                        div()
                            .id(("pdf-page", i as usize))
                            .w(px(37.))
                            .h(px(26.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(5.))
                            .cursor_pointer()
                            .bg(rgb(if i == reader.current() {
                                pal.active
                            } else {
                                pal.widget
                            }))
                            .hover(move |d| d.bg(rgb(pal.hover)))
                            .child((i + 1).to_string())
                            .on_click(cx.listener(move |s, _, _, cx| {
                                if let Some(p) = &mut s.viewer.media.pdf {
                                    p.jump(i);
                                    cx.notify();
                                }
                            })),
                    );
                }
                panel = panel.child(line);
            }
            body = body.child(panel);
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::Reader;
    #[test]
    fn continuous_mixed_page_scroll_and_jump() {
        let mut p = Reader::new(35, image::RgbaImage::new(100, 100));
        p.area = (332., 550.);
        p.ratios.insert(1, 2.);
        assert_eq!(p.visible(), vec![(0, 12.), (1, 324.)]);
        p.scroll(340.);
        assert_eq!((p.top, p.offset), (1, 28.));
        p.scroll(-100.);
        assert_eq!((p.top, p.offset), (0, 240.));
        p.picker = Some(0);
        for key in ["2", "8", "enter"] {
            assert!(p.key(key, true));
        }
        assert_eq!((p.top, p.offset), (27, 0.));
        p.key("end", true);
        p.scroll(12345.);
        assert_eq!(p.top, 34);
        p.key("home", true);
        p.scroll(-12345.);
        assert_eq!((p.top, p.offset), (0, 0.));
    }

    #[test]
    fn scrollbar_maps_position_and_drag_roundtrip() {
        let mut p = Reader::new(35, image::RgbaImage::new(100, 100));
        p.area = (332., 550.);
        p.ratios.insert(1, 2.);
        let max = p.max_scroll();
        assert!(max > 550.);
        p.scroll_to(max * 0.5);
        assert!((p.scroll_pos() - max * 0.5).abs() < 1.5);
        p.scroll_to(max);
        assert_eq!(p.top, p.count - 1);
        assert!((p.scroll_pos() - max).abs() < 1e-3);
        let bottom_offset = p.offset;
        // 拖滑轨从顶端往下走满行程 → 到文档底部；再拖回顶端 → 回到第 0 页。
        let track = p.area.1 - p.thumb_h();
        p.scroll_to(0.);
        p.bar_drag = Some((200., p.scroll_pos()));
        p.drag_bar(200. + track);
        assert_eq!(p.top, p.count - 1);
        assert!((p.offset - bottom_offset).abs() < 1e-3);
        p.drag_bar(200.);
        assert_eq!((p.top, p.offset), (0, 0.));
        p.bar_drag = None;
    }
}
