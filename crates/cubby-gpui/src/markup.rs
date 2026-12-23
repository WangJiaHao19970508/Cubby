//! 参考画布上的标注。与媒体分开存储，整理文件时不打散导图。
use super::*;
use serde::{Deserialize, Serialize};

type XY = (f32, f32);
pub(super) const INKS: [u32; 7] = [
    0xff635a, 0xffa527, 0x27c783, 0x438bff, 0x995aec, 0x111111, 0xffffff,
];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Brush {
    #[default]
    Pen,
    Marker,
    Eraser,
}

impl Brush {
    pub fn icon(self) -> &'static str {
        match self {
            Self::Pen => "pencil",
            Self::Marker => "board-marker",
            Self::Eraser => "board-eraser",
        }
    }
    fn width(self, bold: bool) -> f32 {
        match (self, bold) {
            (Self::Marker, true) => 23.,
            (Self::Marker, false) => 13.,
            (_, true) => 6.,
            _ => 2.5,
        }
    }
    fn hint(self) -> &'static str {
        match self {
            Self::Pen => "拖动画笔标注 · Esc 返回选择",
            Self::Marker => "荧光笔 · Esc 返回选择",
            Self::Eraser => "橡皮擦 · 拖动擦除整条笔迹",
        }
    }
}
fn legacy_width() -> f32 {
    3.5
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Tool {
    #[default]
    Select,
    Text,
    Pen,
    Topic,
}

#[derive(Default)]
pub(super) struct Editor {
    pub tool: Tool,
    pub ink: usize,
    pub palette_open: bool,
    pub brush: Brush,
    bold: bool,
    pub cards: HashSet<PathBuf>,
    pub marks: HashSet<u64>,
    pending: Option<Mark>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mark {
    pub(super) id: u64,
    pos: XY,
    kind: Kind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Kind {
    Text(String),
    Topic {
        label: String,
        parent: Option<u64>,
    },
    Stroke {
        color: u32,
        points: Vec<XY>,
        #[serde(default = "legacy_width")]
        width: f32,
        #[serde(default)]
        marker: bool,
    },
}

impl Editor {
    pub(super) fn clear_selection(&mut self) {
        self.cards.clear();
        self.marks.clear();
    }

    fn single(&self) -> Option<u64> {
        if self.cards.is_empty() && self.marks.len() == 1 {
            self.marks.iter().next().copied()
        } else {
            None
        }
    }
}

impl Mark {
    fn fill(&self, marks: &[Mark]) -> u32 {
        if !self.topic() {
            return 0x30343b;
        }
        if let Some(p) = self.parent().and_then(|p| marks.iter().find(|n| n.id == p)) {
            if p.pos.0 > self.pos.0 {
                0x245951
            } else {
                0x365d93
            }
        } else {
            0x266bc3
        }
    }

    fn parent(&self) -> Option<u64> {
        match self.kind {
            Kind::Topic { parent, .. } => parent,
            _ => None,
        }
    }

    fn label(&self) -> Option<&str> {
        match &self.kind {
            Kind::Text(label) | Kind::Topic { label, .. } => Some(label),
            _ => None,
        }
    }

    fn topic(&self) -> bool {
        matches!(self.kind, Kind::Topic { .. })
    }

    pub fn rect(&self) -> (f32, f32, f32, f32) {
        let (x, y) = self.pos;
        if let Kind::Stroke { points, width, .. } = &self.kind {
            let (mut l, mut t, mut r, mut b) = (0f32, 0f32, 0f32, 0f32);
            for &(a, c) in points {
                l = l.min(a);
                t = t.min(c);
                r = r.max(a);
                b = b.max(c);
            }
            let pad = width.clamp(1., 32.) * 0.5 + 2.;
            return (x + l - pad, y + t - pad, r - l + pad * 2., b - t + pad * 2.);
        }
        let width: f32 = self
            .label()
            .unwrap_or_default()
            .chars()
            .map(|c| if c.is_ascii() { 10. } else { 17. })
            .sum();
        (
            x,
            y,
            (width + 26.).max(if self.topic() { 84. } else { 42. }),
            36.,
        )
    }

    pub(super) fn hit(&self, (x, y): XY, zoom: f32) -> bool {
        let (l, t, w, h) = self.rect();
        let pad = 5. / zoom;
        if x < l - pad || x > l + w + pad || y < t - pad || y > t + h + pad {
            return false;
        }
        let Kind::Stroke { points, width, .. } = &self.kind else {
            return true;
        };
        // 命中笔迹本身，圈选区域内部仍可以拖动底下的卡片。
        let (x, y) = (x - self.pos.0, y - self.pos.1);
        let mut a = (0., 0.);
        for &b in points {
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let f =
                (((x - a.0) * dx + (y - a.1) * dy) / (dx * dx + dy * dy).max(0.0001)).clamp(0., 1.);
            if (x - a.0 - dx * f).hypot(y - a.1 - dy * f) <= pad + width.clamp(1., 32.) * 0.5 {
                return true;
            }
            a = b;
        }
        false
    }
}

impl canvas::CanvasDoc {
    pub fn count(&self) -> usize {
        self.items.len() + self.marks.len()
    }
    fn mark(&self, id: u64) -> Option<&Mark> {
        self.marks.iter().find(|m| m.id == id)
    }
    fn next_id(&self) -> u64 {
        let mut id = self
            .marks
            .iter()
            .map(|m| m.id)
            .max()
            .unwrap_or(0)
            .wrapping_add(1);
        while self.mark(id).is_some() {
            id = id.wrapping_add(1)
        }
        id
    }
    pub(super) fn paste_text(&mut self,text:&str, pos:XY) -> HashSet<u64> {
        let mut selected=HashSet::new();
        for (i,line) in text.lines().enumerate() {
            if line.trim().is_empty() {continue;}
            let id=self.next_id();
            self.marks.push(Mark{id,pos:(pos.0,pos.1+i as f32*42.),kind:Kind::Text(line.into())});
            selected.insert(id);
        }
        selected
    }

    pub(super) fn retain_selection(&mut self,cards:&HashSet<PathBuf>,marks:&HashSet<u64>,branch:bool) {
        let ids=if branch {self.branch_ids(marks)} else {marks.clone()};
        self.items.retain(|i|cards.contains(&i.path));
        self.marks.retain(|m|ids.contains(&m.id));
    }

    pub(super) fn all_marks(&self) -> HashSet<u64> {
        self.marks.iter().map(|m| m.id).collect()
    }

    pub(super) fn marks_in(
        &self,
        (l, t, r, b): (f32, f32, f32, f32),
    ) -> impl Iterator<Item = u64> + '_ {
        self.marks
            .iter()
            .filter(move |m| {
                let (x, y, w, h) = m.rect();
                x < r && x + w > l && y < b && y + h > t
            })
            .map(|m| m.id)
    }

    pub(super) fn branch_ids(&self, selected: &HashSet<u64>) -> HashSet<u64> {
        let mut children: HashMap<u64, Vec<u64>> = HashMap::new();
        for m in &self.marks {
            if let Some(p) = m.parent() {
                children.entry(p).or_default().push(m.id);
            }
        }
        let mut ids = selected.clone();
        let mut queue: Vec<_> = ids.iter().copied().collect();
        while let Some(p) = queue.pop() {
            for &id in children.get(&p).into_iter().flatten() {
                if ids.insert(id) {
                    queue.push(id);
                }
            }
        }
        ids
    }

    pub(super) fn attach_topic(&mut self, id: u64, to: u64) -> bool {
        if !self.mark(to).is_some_and(Mark::topic)
            || self.branch_ids(&HashSet::from([id])).contains(&to)
        {
            return false;
        }
        let Some(node) = self.marks.iter_mut().find(|n| n.id == id) else {
            return false;
        };
        let Kind::Topic { parent, .. } = &mut node.kind else {
            return false;
        };
        *parent = Some(to);
        self.layout_topics(to);
        true
    }

    pub(super) fn move_selection(&mut self, cards: &HashSet<PathBuf>, marks: &HashSet<u64>, d: XY) {
        for item in &mut self.items {
            if cards.contains(&item.path) {
                item.x += d.0;
                item.y += d.1;
            }
        }
        for m in &mut self.marks {
            if marks.contains(&m.id) {
                m.pos.0 += d.0;
                m.pos.1 += d.1;
            }
        }
    }

    pub(super) fn remove_selected_marks(&mut self, ids: &HashSet<u64>) {
        for &id in ids {
            self.remove_mark(id);
        }
    }

    // Lay out only the edited tree. Keep stable sibling order and reserve space for each subtree.
    fn layout_topics(&mut self, id: u64) {
        let index: HashMap<_, _> = self
            .marks
            .iter()
            .enumerate()
            .filter(|(_, m)| m.topic())
            .map(|(i, m)| (m.id, i))
            .collect();
        let Some(&mut_root) = index.get(&id) else {
            return;
        };
        let mut root = mut_root;
        let mut seen = HashSet::new();
        while let Some(p) = self.marks[root].parent().and_then(|p| index.get(&p)) {
            if !seen.insert(root) {
                return;
            }
            root = *p;
        }
        let mut children = vec![Vec::new(); self.marks.len()];
        for (i, m) in self.marks.iter().enumerate() {
            if let Some(&p) = m.parent().and_then(|p| index.get(&p)) {
                children[p].push(i);
            }
        }
        let mut order = vec![root];
        let mut at = 0;
        while at < order.len() {
            let i = order[at];
            order.extend(children[i].iter().copied());
            if order.len() > self.marks.len() {
                return;
            }
            at += 1;
        }
        let mut heights = vec![0.; self.marks.len()];
        for &i in order.iter().rev() {
            heights[i] = children[i]
                .iter()
                .map(|&j| heights[j])
                .sum::<f32>()
                .max(56.);
        }
        let mut left = vec![false; self.marks.len()];
        for i in order {
            let (x, y, w, h) = self.marks[i].rect();
            let mut groups = [Vec::new(), Vec::new()];
            let mut span = [0., 0.];
            for &j in &children[i] {
                left[j] = if i == root {
                    span[0] > span[1]
                } else {
                    left[i]
                };
                let side = left[j] as usize;
                groups[side].push(j);
                span[side] += heights[j];
            }
            for (side, group) in groups.iter().enumerate() {
                let mut top = y + h * 0.5 - span[side] * 0.5;
                for &j in group {
                    let (_, _, cw, ch) = self.marks[j].rect();
                    let gap = if i == root { 72. } else { 52. };
                    self.marks[j].pos = (
                        if side == 1 { x - gap - cw } else { x + w + gap },
                        top + (heights[j] - ch) * 0.5,
                    );
                    top += heights[j];
                }
            }
        }
    }

    pub(super) fn erase_at(&mut self, pos: XY) {
        let z = self.zoom.clamp(0.08, 4.);
        self.marks
            .retain(|m| !matches!(m.kind, Kind::Stroke { .. }) || !m.hit(pos, z));
    }
    fn remove_mark(&mut self, id: u64) {
        // 删中间节点时把下级接回上一级。
        let parent = match self.mark(id).map(|m| &m.kind) {
            Some(Kind::Topic { parent, .. }) => *parent,
            _ => None,
        };
        self.marks.retain(|m| m.id != id);
        for m in &mut self.marks {
            if let Kind::Topic { parent: p, .. } = &mut m.kind {
                if *p == Some(id) {
                    *p = parent
                }
            }
        }
    }
}

// 视图与导出共用相同的连线和笔迹坐标。
fn paths(marks: &[Mark], mut draw: impl FnMut(XY, &[XY], u32, f32, u8)) {
    let nodes: HashMap<_, _> = marks
        .iter()
        .filter(|m| m.topic())
        .map(|m| (m.id, m))
        .collect();
    for m in marks {
        if let Kind::Topic {
            parent: Some(id), ..
        } = &m.kind
        {
            if let Some(p) = nodes.get(id) {
                let (x, y, w, h) = p.rect();
                let (u, v, a, b) = m.rect();
                let right = u + a * 0.5 >= x + w * 0.5;
                let (x, y, u, v) = (
                    if right { x + w } else { x },
                    y + h * 0.5,
                    if right { u } else { u + a },
                    v + b * 0.5,
                );
                let mid = (x + u) * 0.5;
                let curve = std::array::from_fn::<_, 25, _>(|i| {
                    let t = i as f32 / 24.;
                    let s = 1. - t;
                    (
                        s * s * s * x + 3. * s * t * mid + t * t * t * u,
                        y + (v - y) * t * t * (3. - 2. * t),
                    )
                });
                draw(
                    (0., 0.),
                    &curve,
                    if right { 0x7299ce } else { 0x53b2a9 },
                    if p.parent().is_none() { 3. } else { 2. },
                    255,
                );
            }
        }
    }
    for m in marks {
        if let Kind::Stroke {
            points,
            color,
            width,
            marker,
        } = &m.kind
        {
            draw(
                m.pos,
                points,
                *color,
                width.clamp(1., 32.),
                if *marker { 100 } else { 255 },
            )
        }
    }
}

impl Root {
    pub(super) fn board_tool(&mut self, tool: Tool, cx: &mut Context<Self>) {
        self.finish_inline(cx);
        self.canvas.canvas_drag = None;
        self.canvas.canvas_press = None;
        self.canvas.canvas_menu = None;
        self.canvas.editor.clear_selection();
        self.canvas.editor.palette_open = tool == Tool::Pen && !self.canvas.editor.palette_open;
        self.canvas.editor.tool = tool;
        self.status_bad = false;
        self.status.clear();
        match tool {
            Tool::Text | Tool::Topic => {
                let doc = &self.canvas.board;
                let z = doc.zoom.clamp(0.08, 4.);
                let (w, h) = self.canvas.canvas_view_size;
                let mut pos = (doc.pan_x + w * 0.5 / z - 42., doc.pan_y + h * 0.5 / z - 18.);
                // 连续添加时沿纵向错开，避免完全重叠。
                for _ in 0..doc.marks.len() {
                    if !doc.marks.iter().any(|m| {
                        m.label().is_some()
                            && (m.pos.0 - pos.0).abs() < 80.
                            && (m.pos.1 - pos.1).abs() < 40.
                    }) {
                        break;
                    }
                    pos.1 += 48.;
                }
                let kind = if tool == Tool::Text {
                    Kind::Text(tr("文字").into())
                } else {
                    Kind::Topic {
                        label: tr("中心主题").into(),
                        parent: None,
                    }
                };
                self.start_label(
                    Mark {
                        id: doc.next_id(),
                        pos,
                        kind,
                    },
                    cx,
                );
            }
            Tool::Pen => self.status = self.canvas.editor.brush.hint().into(),
            Tool::Select => {}
        }
        cx.notify();
    }

    /// 独立定位到画笔右侧，不参与竖向工具栏的布局。
    pub(super) fn pen_palette(&self, edge: f32, cx: &mut Context<Self>) -> Stateful<Div> {
        let pal = self.pal();
        let mut menu = div()
            .id("pen-colors")
            .absolute()
            .left(px(46.))
            .top(px(15. + 2. * (edge + 1.) + edge / 2. - 20.))
            .flex()
            .items_center()
            .gap(px(1.))
            .p(px(5.))
            .rounded(px(9.))
            .border_1()
            .border_color(rgb(pal.line))
            .bg(rgb(pal.card))
            .shadow_md()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(move |s, e: &MouseDownEvent, _, cx| {
                let (x, y) = (f32::from(e.position.x), f32::from(e.position.y));
                let top = 36. + 15. + 2. * (edge + 1.);
                if (10. ..=40.).contains(&x) && (top..=top + edge).contains(&y) {
                    return;
                }
                s.canvas.editor.palette_open = false;
                cx.notify();
            }));
        let editor = &self.canvas.editor;
        let divider = || div().mx(px(4.)).w(px(1.)).h(px(16.)).bg(rgb(pal.line));
        let slot = |i: usize, selected: bool| {
            div()
                .id(("pen-style", i))
                .size(px(28.))
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(selected, |d| d.bg(rgb(pal.active)))
                .hover(move |d| d.bg(rgb(pal.hover)))
        };
        for (i, brush) in [Brush::Pen, Brush::Marker, Brush::Eraser]
            .into_iter()
            .enumerate()
        {
            let active = editor.brush == brush;
            menu = menu.child(
                slot(i, active)
                    .child(icon(
                        brush.icon(),
                        17.,
                        if active { pal.accent } else { pal.text },
                    ))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        s.canvas.editor.brush = brush;
                        s.status = brush.hint().into();
                        if brush == Brush::Eraser {
                            s.canvas.editor.palette_open = false;
                        }
                        cx.notify();
                    })),
            );
        }
        menu = menu.child(divider());
        for (i, bold) in [false, true].into_iter().enumerate() {
            let active = editor.bold == bold && editor.brush != Brush::Eraser;
            menu = menu.child(
                slot(i + 3, active)
                    .child(icon(
                        if bold { "board-bold" } else { "board-fine" },
                        17.,
                        if active { pal.accent } else { pal.text },
                    ))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        s.canvas.editor.bold = bold;
                        if s.canvas.editor.brush == Brush::Eraser {
                            s.canvas.editor.brush = Brush::Pen;
                        }
                        s.status = s.canvas.editor.brush.hint().into();
                        cx.notify();
                    })),
            );
        }
        menu = menu.child(divider());
        for (i, color) in INKS.into_iter().enumerate() {
            let selected = i == self.canvas.editor.ink;
            let swatch = div()
                .size(px(21.))
                .rounded(px(11.))
                .flex()
                .items_center()
                .justify_center()
                .when(selected, |d| d.border_1().border_color(rgb(pal.text)))
                .child(div().size(px(15.)).rounded(px(8.)).bg(rgb(color)));
            menu = menu.child(
                div()
                    .id(("ink", i))
                    .size(px(25.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |d| d.bg(rgb(pal.hover)))
                    .child(swatch)
                    .on_click(cx.listener(move |s, _, _, cx| {
                        s.canvas.editor.ink = i;
                        if s.canvas.editor.brush == Brush::Eraser {
                            s.canvas.editor.brush = Brush::Pen;
                        }
                        s.status = s.canvas.editor.brush.hint().into();
                        s.canvas.editor.palette_open = false;
                        cx.notify();
                    })),
            );
        }
        menu
    }

    pub(super) fn finish_inline(&mut self, cx: &mut Context<Self>) {
        if matches!(self.canvas.board_prompt, Some((BoardPrompt::Label, _))) {
            self.board_prompt_confirm(cx);
        }
    }

    pub(super) fn cancel_inline(&mut self) {
        self.canvas.editor.pending = None;
        self.canvas.editor.tool = Tool::Select;
    }

    fn start_label(&mut self, m: Mark, cx: &mut Context<Self>) {
        let (w, h) = self.canvas.canvas_view_size;
        let doc = &mut self.canvas.board;
        let z = doc.zoom.clamp(0.08, 4.);
        let (x, y) = ((m.pos.0 - doc.pan_x) * z, (m.pos.1 - doc.pan_y) * z);
        doc.pan_x += (x - x.clamp(52., (w - 192.).max(52.))) / z;
        doc.pan_y += (y - y.clamp(8., (h - 62.).max(8.))) / z;
        self.canvas.editor.tool = if m.topic() { Tool::Topic } else { Tool::Text };
        self.canvas.editor.pending = Some(m);
        self.board_prompt_open(BoardPrompt::Label, cx);
    }
    pub(super) fn label_preset(&self) -> String {
        self.canvas
            .editor
            .pending
            .as_ref()
            .and_then(Mark::label)
            .unwrap_or_default()
            .to_owned()
    }
    pub(super) fn apply_label(&mut self, text: String, cx: &mut Context<Self>) {
        self.canvas.editor.tool = Tool::Select;
        if let Some(mut m) = self.canvas.editor.pending.take() {
            match &mut m.kind {
                Kind::Text(label) | Kind::Topic { label, .. } => *label = text,
                _ => return,
            }
            let id = m.id;
            let topic = m.topic();
            let is_new = self.canvas.board.mark(id).is_none();
            self.canvas.editor.clear_selection();
            self.canvas.editor.marks.insert(id);
            if let Some(old) = self.canvas.board.marks.iter_mut().find(|old| old.id == id) {
                *old = m;
            } else {
                self.canvas.board.marks.push(m);
            }
            if topic {
                if is_new {
                    self.canvas.board.layout_topics(id);
                }
                if let Some(node) = self.canvas.board.mark(id) {
                    let (x, y, w, h) = node.rect();
                    let (vw, vh) = self.canvas.canvas_view_size;
                    let doc = &mut self.canvas.board;
                    let z = doc.zoom.clamp(0.08, 4.);
                    doc.pan_x = doc
                        .pan_x
                        .clamp((x + w - (vw - 20.) / z).min(x - 52. / z), x - 52. / z);
                    doc.pan_y = doc
                        .pan_y
                        .clamp((y + h - (vh - 20.) / z).min(y - 16. / z), y - 16. / z);
                }
            }
            self.persist_board(cx);
        }
        cx.notify();
    }

    pub(super) fn mark_down(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.finish_inline(cx);
        let mouse = (f32::from(e.position.x), f32::from(e.position.y));
        let doc = &self.canvas.board;
        let pos = canvas::world_at(
            mouse.0,
            mouse.1,
            self.canvas.board_origin.get(),
            doc.zoom,
            (doc.pan_x, doc.pan_y),
        );
        let tool = self.canvas.editor.tool;
        self.canvas.canvas_menu = None;
        if tool != Tool::Pen {
            let Some(m) = doc
                .marks
                .iter()
                .rev()
                .find(|m| m.hit(pos, doc.zoom.clamp(0.08, 4.)))
            else {
                return false;
            };
            let editor = &mut self.canvas.editor;
            if e.modifiers.control || e.modifiers.shift {
                if !editor.marks.insert(m.id) {
                    editor.marks.remove(&m.id);
                }
            } else if !editor.marks.contains(&m.id) || e.click_count >= 2 {
                editor.clear_selection();
                editor.marks.insert(m.id);
            }
            if e.click_count >= 2 && m.label().is_some() {
                self.start_label(m.clone(), cx);
            } else if editor.marks.contains(&m.id) {
                self.canvas.canvas_drag = Some(CanvasDrag::Group {
                    last: mouse,
                    marks: doc.branch_ids(&editor.marks),
                });
                self.canvas.canvas_press = Some((mouse.0, mouse.1, false));
            }
        } else {
            self.canvas.editor.clear_selection();
            let brush = self.canvas.editor.brush;
            if brush == Brush::Eraser {
                self.canvas.board.erase_at(pos);
                self.canvas.canvas_drag = Some(CanvasDrag::Erase { last: pos });
                self.canvas.canvas_press = Some((mouse.0, mouse.1, true));
                cx.stop_propagation();
                window.refresh();
                return true;
            }
            let id = doc.next_id();
            let color = INKS[self.canvas.editor.ink];
            self.canvas.board.marks.push(Mark {
                id,
                pos,
                kind: Kind::Stroke {
                    color,
                    width: brush.width(self.canvas.editor.bold),
                    marker: brush == Brush::Marker,
                    points: vec![(0., 0.), (0.1, 0.)],
                },
            });
            self.canvas.canvas_drag = Some(CanvasDrag::Mark {
                id,
                start: pos,
                mouse,
                draw: true,
            });
            self.canvas.canvas_press = Some((mouse.0, mouse.1, true));
        }
        cx.stop_propagation();
        window.refresh();
        true
    }

    pub(super) fn mark_drag(&mut self, id: u64, start: XY, delta: XY, draw: bool) {
        let Some(m) = self.canvas.board.marks.iter_mut().find(|m| m.id == id) else {
            return;
        };
        if !draw {
            m.pos = (start.0 + delta.0, start.1 + delta.1);
            return;
        }
        if let Kind::Stroke { points, .. } = &mut m.kind {
            if points.last().is_none_or(|p| {
                (p.0 - delta.0).hypot(p.1 - delta.1) * self.canvas.board.zoom >= 1.5
            }) {
                points.push(delta);
            }
        }
    }

    pub(super) fn mark_action(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        if key == "escape"
            && (!self.canvas.editor.marks.is_empty() || self.canvas.editor.tool != Tool::Select)
        {
            self.canvas.editor.clear_selection();
            self.canvas.editor.palette_open = false;
            self.canvas.editor.tool = Tool::Select;
            self.canvas.canvas_drag = None;
            self.canvas.canvas_press = None;
        } else {
            let doc = &self.canvas.board;
            let Some(m) = self.canvas.editor.single().and_then(|id| doc.mark(id)) else {
                return false;
            };
            match key {
                "tab" | "enter" if m.topic() => {
                    let parent = if key == "enter" {
                        m.parent().unwrap_or(m.id)
                    } else {
                        m.id
                    };
                    let mut branch = Mark {
                        id: doc.next_id(),
                        pos: m.pos,
                        kind: Kind::Topic {
                            label: tr("分支主题").into(),
                            parent: Some(parent),
                        },
                    };
                    let mut layout = canvas::CanvasDoc {
                        marks: doc.marks.iter().filter(|n| n.topic()).cloned().collect(),
                        ..Default::default()
                    };
                    layout.marks.push(branch.clone());
                    layout.layout_topics(branch.id);
                    branch.pos = layout.marks.last().unwrap().pos;
                    self.start_label(branch, cx);
                }
                "enter" | "f2" if m.label().is_some() => self.start_label(m.clone(), cx),
                _ => return false,
            }
        }
        cx.notify();
        true
    }

    pub(super) fn topic_drop(&self, mouse: XY, branch: &HashSet<u64>) -> Option<(u64, u64)> {
        let doc = &self.canvas.board;
        let id = self.canvas.editor.single()?;
        if !doc.mark(id)?.topic() {
            return None;
        }
        let pos = canvas::world_at(
            mouse.0,
            mouse.1,
            self.canvas.board_origin.get(),
            doc.zoom,
            (doc.pan_x, doc.pan_y),
        );
        doc.marks
            .iter()
            .rev()
            .find(|n| n.topic() && !branch.contains(&n.id) && n.hit(pos, doc.zoom))
            .map(|n| (id, n.id))
    }

    pub(super) fn mark_layer(
        &self,
        doc: &canvas::CanvasDoc,
        z: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let pal = self.pal();
        let (px0, py0) = (doc.pan_x, doc.pan_y);
        let editing = match &self.canvas.board_prompt {
            Some((BoardPrompt::Label, input)) => self
                .canvas
                .editor
                .pending
                .as_ref()
                .map(|m| (m, input.clone())),
            _ => None,
        };
        let drop_parent = match &self.canvas.canvas_drag {
            Some(CanvasDrag::Group { last, marks }) => {
                self.topic_drop(*last, marks).map(|(_, to)| to)
            }
            _ => None,
        };
        // Use the same layout during inline editing and after commit, without changing the saved tree on Esc.
        let mut preview = canvas::CanvasDoc {
            marks: doc.marks.clone(),
            ..Default::default()
        };
        if let Some((m, _)) = &editing {
            if preview.mark(m.id).is_none() {
                preview.marks.push((*m).clone());
                if m.topic() {
                    preview.layout_topics(m.id);
                }
            }
        }
        let doc = &preview;
        let marks = doc.marks.clone();
        let mut layer = div().absolute().inset_0().child(
            canvas(
                |_, _, _| (),
                move |b, _, win, _| {
                    paths(&marks, |offset, pts, color, width, alpha| {
                        let mut line = PathBuilder::stroke(px((width * z).max(1.)));
                        for (i, &(x, y)) in pts.iter().enumerate() {
                            let p = point(
                                b.origin.x + px((offset.0 + x - px0) * z),
                                b.origin.y + px((offset.1 + y - py0) * z),
                            );
                            if i == 0 {
                                line.move_to(p)
                            } else {
                                line.line_to(p)
                            }
                        }
                        if let Ok(path) = line.build() {
                            win.paint_path(path, rgba((color << 8) | alpha as u32))
                        }
                    });
                },
            )
            .absolute()
            .inset_0(),
        );
        for m in &doc.marks {
            let (x, y, w, h) = m.rect();
            if editing
                .as_ref()
                .is_some_and(|(active, _)| active.id == m.id)
            {
                continue;
            }
            let selected =
                self.canvas.editor.marks.contains(&m.id) && self.canvas.editor.tool == Tool::Select;
            if !selected && m.label().is_none() {
                continue;
            }
            let mut node = div()
                .absolute()
                .left(px((x - px0) * z))
                .top(px((y - py0) * z))
                .w(px(w * z))
                .h(px(h * z))
                .rounded(px(9. * z))
                .flex()
                .items_center()
                .justify_center();
            if let Some(label) = m.label() {
                node = node
                    .whitespace_nowrap()
                    .text_size(px(16. * z))
                    .text_color(rgb(0xffffff))
                    .bg(rgb(m.fill(&doc.marks)))
                    .when(m.topic() && m.parent().is_none(), |d| {
                        d.font_weight(FontWeight::BOLD)
                    })
                    .child(label.to_owned());
            }
            if selected || drop_parent == Some(m.id) {
                node =
                    node.border_2()
                        .border_color(rgb(if selected { pal.accent } else { 0x49ddac }))
            }
            layer = layer.child(node);
            if selected && m.topic() && self.canvas.editor.single() == Some(m.id) {
                layer = layer.child(
                    div()
                        .id("topic-child")
                        .absolute()
                        .left(px(
                            if m.parent()
                                .and_then(|id| doc.mark(id))
                                .is_some_and(|p| p.pos.0 > x)
                            {
                                (x - px0) * z - 24.
                            } else {
                                (x + w - px0) * z + 4.
                            },
                        ))
                        .top(px((y + h / 2. - py0) * z - 10.))
                        .size(px(20.))
                        .rounded(px(10.))
                        .bg(rgb(pal.accent))
                        .cursor_pointer()
                        .occlude()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon("plus", 13., 0xffffff))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|s, _, _, cx| {
                                s.mark_action("tab", cx);
                                cx.stop_propagation();
                            }),
                        ),
                );
            }
        }
        if let Some((m, input)) = editing {
            let left = (m.pos.0 - px0) * z;
            let top = (m.pos.1 - py0) * z;
            let width = (m.rect().2 * z + 22.)
                .max(176.)
                .min((self.canvas.canvas_view_size.0 - left - 8.).max(40.));
            layer = layer.child(
                div()
                    .id("mark-inline")
                    .absolute()
                    .left(px(left))
                    .top(px(top))
                    .w(px(width))
                    .h(px(34.))
                    .occlude()
                    .on_mouse_down_out(cx.listener(|s, _, _, cx| s.finish_inline(cx)))
                    .child(input),
            );
        }
        layer
    }

    pub(super) fn board_minimap(&self, vw: f32, vh: f32, cx: &mut Context<Self>) -> Stateful<Div> {
        let doc = &self.canvas.board;
        let aspects = self.canvas_aspects(doc);
        let (bx, by, bw, bh) = doc.bounds(&aspects).unwrap_or_default();
        let z = doc.zoom.clamp(0.08, 4.);
        let view = (vw / z, (vh - 36.) / z);
        let (x, y) = (doc.pan_x.min(bx), doc.pan_y.min(by));
        let (w, h) = (
            (doc.pan_x + view.0).max(bx + bw) - x,
            (doc.pan_y + view.1).max(by + bh) - y,
        );
        let width = if vw < 510. { 112. } else { 152. };
        let height = if vh < 465. { 60. } else { 92. };
        let scale = ((width - 12.) / w.max(1.)).min((height - 12.) / h.max(1.));
        let (ox, oy) = (
            width * 0.5 - (x + w * 0.5) * scale,
            height * 0.5 - (y + h * 0.5) * scale,
        );
        let area = |x: f32, y: f32, w: f32, h: f32| {
            div()
                .absolute()
                .left(px(ox + x * scale))
                .top(px(oy + y * scale))
                .w(px((w * scale).max(1.)))
                .h(px((h * scale).max(1.)))
        };
        let mut map = div()
            .id("board-overview")
            .absolute()
            .bottom(px(10.))
            .left(px(if vh < 410. { 50. } else { 10. }))
            .w(px(width))
            .h(px(height))
            .rounded(px(8.))
            .bg(rgba(0x090b0ed9))
            .border_1()
            .border_color(rgba(0xffffff25))
            .overflow_hidden()
            .cursor_pointer()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |s, e: &MouseDownEvent, window, cx| {
                    let doc = &mut s.canvas.board;
                    let left = if vh < 410. { 50. } else { 10. };
                    doc.pan_x = (f32::from(e.position.x) - left - ox) / scale - view.0 * 0.5;
                    doc.pan_y =
                        (f32::from(e.position.y) - vh + 10. + height - oy) / scale - view.1 * 0.5;
                    cx.stop_propagation();
                    window.refresh();
                }),
            );
        for item in &doc.items {
            let (a, b, w, h) = item.rect(aspects.get(&item.path).copied().unwrap_or(1.), doc.names);
            let mut card = area(a, b, w, h).bg(rgb(0x495361));
            if let Some(img_data) = self
                .canvas
                .board_player
                .as_ref()
                .filter(|p| p.path == item.path)
                .and_then(|p| p.frame.clone())
                .or_else(|| self.thumb.thumbs.get(&item.path).cloned())
            {
                card = card.child(img(img_data).size_full().object_fit(ObjectFit::Contain));
            }
            map = map.child(card);
        }
        let marks = doc.marks.clone();
        map = map.child(
            canvas(
                |_, _, _| (),
                move |b, _, win, _| {
                    paths(&marks, |offset, pts, c, width, a| {
                        let mut line = PathBuilder::stroke(px((width * scale).max(1.)));
                        for (i, &(x, y)) in pts.iter().enumerate() {
                            let p = point(
                                b.left() + px(ox + (offset.0 + x) * scale),
                                b.top() + px(oy + (offset.1 + y) * scale),
                            );
                            if i == 0 {
                                line.move_to(p)
                            } else {
                                line.line_to(p)
                            }
                        }
                        if let Ok(path) = line.build() {
                            win.paint_path(path, rgba((c << 8) | a as u32));
                        }
                    });
                },
            )
            .absolute()
            .inset_0(),
        );
        for m in &doc.marks {
            if m.label().is_none() {
                continue;
            }
            let (a, b, w, h) = m.rect();
            map = map.child(area(a, b, w, h).rounded(px(1.5)).bg(rgb(if m.topic() {
                0x548bd1
            } else {
                0xb1baca
            })));
        }
        map.child(
            area(doc.pan_x, doc.pan_y, view.0, view.1)
                .bg(rgba(0x499afa12))
                .border_1()
                .border_color(rgb(0x6bacff))
                .rounded(px(2.)),
        )
    }

    pub(super) fn board_toggle_video(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if let Some(active) = self.canvas.board_player.as_mut().filter(|p| p.path == path) {
            active.player.toggle();
            cx.notify();
        } else {
            self.board_player_open(path, cx);
        }
    }
    pub(super) fn board_video_controls(
        &self,
        item: &canvas::CanvasItem,
        w: f32,
        h: f32,
        zoom: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let path = item.path.clone();
        let current = self.canvas.board_player.as_ref().filter(|p| p.path == path);
        let paused = current.is_none_or(|p| p.player.is_paused() || p.player.ended);
        let size = (h * 0.32).clamp(16., 24.).min(w - 4.);
        let bar = div()
            .absolute()
            .bottom(px(2.))
            .left(px(2.))
            .h(px(size))
            .flex()
            .items_center()
            .gap(px(4.))
            .rounded(px(size / 2.))
            .bg(rgba(0x10131bcd))
            .child(
                div()
                    .id("video-play")
                    .size(px(size))
                    .rounded(px(size / 2.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|d| d.bg(rgba(0xffffff32)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |s, e: &MouseDownEvent, window, cx| {
                            if s.mark_down(e, window, cx) {
                                return;
                            }
                            s.board_toggle_video(path.clone(), cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(icon(
                        if paused { "play" } else { "pause" },
                        size * 0.64,
                        0xffffff,
                    )),
            );
        let Some(active) = current else { return bar };
        if w < 90. || active.player.duration <= 0. {
            return bar;
        }
        let duration = active.player.duration;
        let position = active.player.position();
        let show_time = w > 182.;
        let track = w - size * 2. - 20. - if show_time { 52. } else { 0. };
        let start = (item.x - self.canvas.board.pan_x) * zoom + size + 6.;
        let progress = (position / duration).clamp(0., 1.) as f32;
        let accent = self.pal().accent;
        bar.child(
            div()
                .id("video-seek")
                .w(px(track))
                .h_full()
                .flex()
                .items_center()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |s, e: &MouseDownEvent, window, cx| {
                        if s.mark_down(e, window, cx) {
                            return;
                        }
                        let part =
                            ((f32::from(e.position.x) - s.canvas.board_origin.get().0 - start)
                                / track)
                                .clamp(0., 1.);
                        if let Some(p) = &mut s.canvas.board_player {
                            p.player.seek(duration * part as f64)
                        }
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(3.))
                        .rounded(px(2.))
                        .bg(rgba(0xffffff55))
                        .child(
                            div()
                                .w(px(progress * track))
                                .h_full()
                                .rounded(px(2.))
                                .bg(rgb(accent)),
                        ),
                ),
        )
        .when(show_time, |d| {
            d.child(
                div()
                    .w(px(48.))
                    .text_size(px(10.))
                    .text_color(rgb(0xffffff))
                    .child(player::format_time(position)),
            )
        })
        .child(
            div()
                .id("video-stop")
                .size(px(size))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|s, e: &MouseDownEvent, window, cx| {
                        if s.mark_down(e, window, cx) {
                            return;
                        }
                        s.board_player_close(cx);
                        cx.stop_propagation();
                    }),
                )
                .child(icon("x", 12., 0xffffff)),
        )
    }
}

pub(super) fn paint_export(
    dst: &mut image::RgbaImage,
    marks: &[Mark],
    offset: XY,
    z: f32,
) -> anyhow::Result<()> {
    use ab_glyph::{Font, FontRef, ScaleFont};
    use tiny_skia::{Paint, PixmapMut, Rect, Stroke, Transform};
    if marks.is_empty() {
        return Ok(());
    }
    let (w, h) = dst.dimensions();
    // tiny-skia blends premultiplied colours. PNG uses straight alpha.
    for p in dst.pixels_mut().filter(|p|p[3]!=255) {
        for c in 0..3 {p[c]=((p[c] as u16*p[3] as u16+127)/255) as u8;}
    }
    let mut pm =
        PixmapMut::from_bytes(dst.as_mut(), w, h).ok_or_else(|| anyhow::anyhow!("画布尺寸无效"))?;
    paths(marks, |pos, pts, color, width, alpha| {
        let mut p = tiny_skia::PathBuilder::new();
        for (i, &(x, y)) in pts.iter().enumerate() {
            let (x, y) = ((x + pos.0 + offset.0) * z, (y + pos.1 + offset.1) * z);
            if i == 0 {
                p.move_to(x, y)
            } else {
                p.line_to(x, y)
            }
        }
        if let Some(path) = p.finish() {
            let mut paint = Paint::default();
            paint.set_color_rgba8((color >> 16) as u8, (color >> 8) as u8, color as u8, alpha);
            let stroke = Stroke {
                width: (width * z).max(1.),
                line_cap: tiny_skia::LineCap::Round,
                ..Default::default()
            };
            pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    });
    let fonts = std::path::PathBuf::from(std::env::var("WINDIR")?).join("Fonts");
    let bytes = std::fs::read(fonts.join("msyh.ttc")).or_else(|_| std::fs::read(fonts.join("segoeui.ttf")))?;
    let font = FontRef::try_from_slice(&bytes)?;
    let scaled = font.as_scaled(19. * z);
    for m in marks {
        let Some(label) = m.label() else { continue };
        let (x, y, a, b) = m.rect();
        let (x, y, a, b) = ((x + offset.0) * z, (y + offset.1) * z, a * z, b * z);
        let mut paint = Paint::default();
        let color = m.fill(marks);
        paint.set_color_rgba8((color >> 16) as u8, (color >> 8) as u8, color as u8, 255);
        if let Some(rect) = Rect::from_xywh(x, y, a, b) {
            pm.fill_rect(rect, &paint, Transform::identity(), None)
        }
        let advance = |c| scaled.h_advance(scaled.glyph_id(c));
        let mut caret = x + (a - label.chars().map(advance).sum::<f32>()) / 2.;
        let baseline = y + (b + scaled.ascent() + scaled.descent()) / 2.;
        for c in label.chars() {
            let mut glyph = scaled.scaled_glyph(c);
            glyph.position = ab_glyph::point(caret, baseline);
            caret += advance(c);
            if let Some(outline) = scaled.outline_glyph(glyph) {
                let min = outline.px_bounds().min;
                outline.draw(|i, j, coverage| {
                    let (u, v) = (min.x as i64 + i as i64, min.y as i64 + j as i64);
                    if u >= 0 && v >= 0 && u < w as i64 && v < h as i64 {
                        let index = (v as usize * w as usize + u as usize) * 4;
                        for channel in &mut pm.data_mut()[index..index + 3] {
                            *channel = (*channel as f32 * (1. - coverage) + 255. * coverage) as u8;
                        }
                    }
                });
            }
        }
    }
    for p in dst.pixels_mut().filter(|p|p[3]!=0 && p[3]!=255) {
        for c in 0..3 {p[c]=((p[c] as u32*255+p[3] as u32/2)/p[3] as u32).min(255) as u8;}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn topic(id: u64, parent: Option<u64>, pos: XY) -> Mark {
        Mark {
            id,
            pos,
            kind: Kind::Topic {
                label: "主题".into(),
                parent,
            },
        }
    }
    #[::core::prelude::v1::test]
    fn branch_layout_and_mixed_selection() {
        let mut doc = canvas::CanvasDoc::default();
        doc.marks = vec![
            topic(1, None, (0., 0.)),
            topic(2, Some(1), (0., 0.)),
            topic(3, Some(1), (0., 0.)),
            topic(4, Some(2), (0., 0.)),
            topic(5, Some(2), (0., 0.)),
        ];
        doc.layout_topics(5);
        assert!(doc.marks[1].pos.0 > 0. && doc.marks[2].pos.0 < 0.);
        assert!(doc.marks[3].pos.1 + 36. < doc.marks[4].pos.1);
        let selected = doc.marks_in((1., 1., 10., 10.)).collect::<HashSet<_>>();
        assert_eq!(selected, HashSet::from([1]));
        let branch = doc.branch_ids(&HashSet::from([2]));
        assert_eq!(branch, HashSet::from([2, 4, 5]));
        let path = PathBuf::from("clip.mp4");
        doc.add(path.clone(), 0., 0., 200.);
        doc.move_selection(&HashSet::from([path]), &branch, (10., 12.));
        assert_eq!(doc.items[0].x, 10.);
        assert_eq!(doc.marks[1].pos.1, 12.);
        assert_eq!(doc.marks[2].pos.1, 0.);
        doc.remove_selected_marks(&HashSet::from([2]));
        assert_eq!(doc.mark(4).unwrap().parent(), Some(1));
        assert!(doc.attach_topic(4, 3));
        assert_eq!(doc.mark(4).unwrap().parent(), Some(3));
        assert!(!doc.attach_topic(3, 4));
        assert!(!doc.attach_topic(1, 1));
    }
    #[::core::prelude::v1::test]
    fn old_canvas_and_annotations_round_trip() {
        let mut d: canvas::CanvasDoc = serde_json::from_str(r#"{"items":[],"pan_x":-83}"#).unwrap();
        assert!(d.marks.is_empty());
        d.marks = vec![
            topic(1, None, (-100., 0.)),
            topic(2, Some(1), (50., 40.)),
            topic(3, Some(2), (200., 100.)),
        ];
        d.remove_mark(2);
        let d: canvas::CanvasDoc =
            serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        assert!(matches!(
            d.mark(3).unwrap().kind,
            Kind::Topic {
                parent: Some(1),
                ..
            }
        ));
        assert_eq!(d.pan_x, -83.);
        assert_eq!(d.bounds(&HashMap::new()), Some((-100., 0., 384., 136.)));
        assert_eq!(d.next_id(), 4);
    }

    #[::core::prelude::v1::test]
    fn highlighter_round_trip_and_eraser_skip_labels() {
        let mut d = canvas::CanvasDoc::default();
        d.marks.push(topic(1, None, (0., 0.)));
        d.marks.push(Mark {
            id: 2,
            pos: (0., 0.),
            kind: Kind::Stroke {
                color: INKS[2],
                points: vec![(0., 0.), (100., 0.)],
                width: Brush::Marker.width(true),
                marker: true,
            },
        });
        let mut restored: canvas::CanvasDoc =
            serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        paths(&restored.marks, |_, _, _, width, alpha| {
            assert_eq!(width, 23.);
            assert_eq!(alpha, 100)
        });
        restored.erase_at((30., 10.));
        assert_eq!(restored.count(), 1);
        assert!(restored.mark(1).unwrap().topic());
    }
    #[::core::prelude::v1::test]
    fn stroke_hit_follows_line_after_move() {
        let mut m = Mark {
            id: 1,
            pos: (100., 100.),
            kind: Kind::Stroke {
                color: INKS[0],
                width: 3.5,
                marker: false,
                points: vec![(0., 0.), (100., 100.)],
            },
        };
        assert!(m.hit((125., 125.), 1.));
        assert!(!m.hit((125., 180.), 1.));
        m.pos = (-50., -40.);
        assert!(m.hit((0., 10.), 2.));
        assert!(!m.hit((125., 125.), 2.));
    }

    #[::core::prelude::v1::test]
    fn selection_mixes_cards_topics_text_and_translucent_ink() {
        let dir=tempfile::tempdir().unwrap();
        let dest=dir.path().join("selection.png");
        let file=dir.path().join("a.png");
        image::RgbaImage::from_pixel(20,20,image::Rgba([11,151,41,255])).save(&file).unwrap();
        let mut doc=canvas::CanvasDoc::default();
        doc.add(file.clone(),0.,0.,20.);
        doc.add(dir.path().join("unselected.png"),2000.,2000.,20.);
        doc.marks=vec![topic(1,None,(0.,40.)),topic(2,Some(1),(180.,40.)),topic(3,None,(5000.,5000.)),
            Mark{id:4,pos:(10.,100.),kind:Kind::Stroke{color:INKS[0],points:vec![(0.,0.),(100.,0.)],width:8.,marker:true}}];
        let mut branch=doc.clone();
        branch.retain_selection(&HashSet::new(),&HashSet::from([1]),true);
        assert_eq!(branch.all_marks(),HashSet::from([1,2]));
        let mut selected=doc.paste_text("粘贴文字",(200.,120.));
        selected.extend([1,2,4]);
        doc.retain_selection(&HashSet::from([file.clone()]),&selected,false);
        assert_eq!(doc.items.len(),1);
        assert_eq!(doc.marks.len(),4);
        let pieces=[canvas::ExportPiece{path:file,x:0.,y:0.,w:20.,h:20.,rot:0.,flip_h:false,flip_v:false}];
        let (w,h)=canvas::compose_png(&pieces,&doc.marks,&dest,true).unwrap();
        assert!(w<640 && h<400);
        let img=image::open(dest).unwrap().into_rgba8();
        assert_eq!(img.get_pixel(5,5).0,[11,151,41,255]);
        assert_eq!(img.get_pixel(110,10)[3],0);
        let ink=img.get_pixel(90,200);
        assert!(ink[0]>245 && ink[3]==100);
        assert!(img.pixels().any(|p|p.0==[114,153,206,255]));
    }

    #[::core::prelude::v1::test]
    fn export_without_media_includes_topics_links_and_strokes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("marks.png");
        let marks = vec![
            topic(1, None, (0., 0.)),
            topic(2, Some(1), (200., 0.)),
            Mark {
                id: 3,
                pos: (0., 60.),
                kind: Kind::Stroke {
                    color: INKS[0],
                    width: 3.5,
                    marker: false,
                    points: vec![(0., 0.), (40., 0.)],
                },
            },
            Mark {
                id: 4,
                pos: (200., 60.),
                kind: Kind::Text("文字".into()),
            },
        ];
        canvas::export_png(&[], &marks, &file).unwrap();
        let img = image::open(file).unwrap().to_rgba8();
        for pixel in [
            [54, 93, 147, 255],
            [114, 153, 206, 255],
            [255, 99, 90, 255],
            [48, 52, 59, 255],
            [255, 255, 255, 255],
        ] {
            assert!(img.pixels().any(|p| p.0 == pixel), "{pixel:?}");
        }
    }
}
