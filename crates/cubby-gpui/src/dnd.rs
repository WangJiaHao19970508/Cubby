use super::{Root, DragItem, backend, file_ops, PathBuf, Instant, Duration};
use gpui::{prelude::*, Point, Pixels, MouseMoveEvent, MouseUpEvent, MouseButton, Context, Stateful, Div, rgb, px, point, ExternalPaths};

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(super) enum DropTarget {
    Folder(PathBuf),
    Current(PathBuf),
    Group(Option<String>),
    /// 落在某个**智能文件夹**那一行上：文件要以「链接」的形式进这个智能文件夹
    /// （按名字找，索引会随列表变）。
    Smart(String),
    /// 收藏区的空白处：只接「已经在收藏里的东西」（把它们移出分组），
    /// **文件拖到这里不算落点**（用户 2026-11-24：文件根本没法直接拖进收藏区空白，
    /// 却亮着「加入收藏」，纯误导）。
    Ungroup,
    /// 落在悬浮参考画布上（具体坐标另存在 `board_drop_at`，免得每动一像素就判定「落点变了」）。
    Board,
    /// 落在拼贴窗上：加进拼贴网格（格子位置由数量决定，拖到哪儿都一样）。
    Tile,
    /// 落在水印工作台上：加进待加水印的素材队列（用户 2026-12-05：
    /// 「素材库的东西可以拖到加号位置」）。
    Watermark,
    /// 从素材库拖到 PBR 材质球窗口的某个贴图输入槽。
    Pbr(usize),
    ModelMap(usize),
    /// 落在 Cry 工具侧栏的「原始图像」卡片上。
    CrySource,
    /// 落在 Cry 工具侧栏的「Cryptomatte EXR」卡片上。
    CryCrypto,
    /// 落在「LUT 参考图」悬浮窗上：把这张图作为待确认的参考图。
    LutRef,
    #[default]
    None,
}
impl DropTarget {
    pub fn label(&self) -> String {
        match self {
            // 只显示末级名字：完整路径太长，拖着的时候整条压在光标旁边挡视线。
            Self::Folder(p) | Self::Current(p) => format!("移动到 {}", short_name(p)),
            Self::Group(Some(g)) => format!("加入收藏分组「{g}」"),
            Self::Group(None) => "加入收藏 / 移出分组".into(),
            Self::Smart(name) => format!("加入智能文件夹「{name}」"),
            Self::Ungroup => "移出分组（不删除收藏）".into(),
            Self::Board => "放入参考画布".into(),
            Self::Tile => "加入拼贴".into(),
            Self::Watermark => "加入水印素材".into(),
            Self::Pbr(index) | Self::ModelMap(index) => format!("替换{}", serpent_model::pbr::TextureKind::ALL[*index].label()),
            Self::CrySource => "设为 Cry 原始图像".into(),
            Self::CryCrypto => "设为遮罩 / 遮罩序列".into(),
            Self::LutRef => "设为 LUT 参考图".into(),
            Self::None => "无落点 · 松开取消".into(),
        }
    }
}

fn short_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}
/// 路径已规范化时的纯语义检查；文件系统别名由 transfer 的 canonicalize 再校验。
pub(super) fn forbidden(source: &std::path::Path, target: &std::path::Path) -> bool {
    let norm = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_lowercase();
    let s = norm(source);
    let t = norm(target);
    t == s || t.starts_with(&(s + "/"))
}
pub(super) fn resolve(files: bool, target: DropTarget) -> DropTarget {
    match target {
        DropTarget::Folder(_) | DropTarget::Current(_) if !files => DropTarget::None,
        // 文件拖到收藏区空白：没有落点，提示「无落点 · 松开取消」。
        DropTarget::Ungroup if files => DropTarget::None,
        // Cry 的两张卡片只收真实文件：文件夹树 / 收藏项拖过去没有意义。
        DropTarget::CrySource | DropTarget::CryCrypto | DropTarget::LutRef if !files => DropTarget::None,
        other => other,
    }
}
pub(super) fn passed_drag_threshold(dx: f32, dy: f32) -> bool {
    dx * dx + dy * dy >= 16.0
}

/// 这次拖拽能交给系统的文件列表；`None` = 没有真实路径，交不出去。
///
/// 智能文件夹（`DragItem::Smart`）只是内存里的一个筛选结果，落盘上并不存在对应
/// 目录，所以拖到别的程序没有意义，直接不给载荷。
pub(super) fn drag_out_paths(item: &DragItem) -> Option<Vec<PathBuf>> {
    let paths = match item {
        DragItem::Files(paths) => paths.clone(),
        DragItem::Tree(path) | DragItem::Favorite(path) => vec![path.clone()],
        DragItem::Smart(_) | DragItem::Group(_) => return None,
    };
    let existing: Vec<PathBuf> = paths.into_iter().filter(|path| path.exists()).collect();
    (!existing.is_empty()).then_some(existing)
}

/// 返回滚动偏移速度；短视口的热区不重叠，越靠边越快。
fn edge_speed(y: f32, top: f32, bottom: f32) -> f32 {
    if !y.is_finite() || !top.is_finite() || !bottom.is_finite() || bottom <= top || y < top || y >= bottom { return 0.0; }
    let edge = 32.0_f32.min((bottom - top) / 2.0);
    if y < top + edge { 480.0 * (1.0 - (y - top) / edge) }
    else if y > bottom - edge { -480.0 * (1.0 - (bottom - y) / edge) }
    else { 0.0 }
}

/// 拖拽状态的临时探针（只在配置目录带 `.workbuddy` 的实例里写）。
pub(super) fn drag_state_note(text: &str) {
    let Some(cfg) = std::env::var_os("CUBBY_GPUI_CONFIG") else { return };
    let root = PathBuf::from(cfg);
    // 隔离测试可能使用纯 ASCII 路径；正式运行未设置该变量，不写日志。
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(root.join("drag-state.log")) {
        let _ = writeln!(file, "{text}");
    }
}

impl Root {
    /// `hwnd` = **发起按下的那个窗口**（监听器里的 `window`）。
    ///
    /// 不能用 `GetActiveWindow()` 猜：开了弹出小窗之后，活动窗口可能是小窗，
    /// 于是主窗里的按下会被记成「小窗的拖拽」，`item_drag_alive` 立刻判死、
    /// 拖拽刚开始就被收掉（用户 2026-11-21：「这俩之间移动会卡死」的一半原因）。
    pub(super) fn begin_item_drag(&mut self, item: DragItem, position: Point<Pixels>, hwnd: isize) {
        if let Some(path) = std::env::var_os("CUBBY_GPUI_POPOUT_LOG") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "begin {item:?}");
            }
        }
        self.clear_item_drag();
        let resolved = if hwnd != 0 { hwnd } else { super::win::active_window() };
        drag_state_note(&format!("begin busy={} arg={hwnd} hwnd={resolved} item={item:?}", self.job.busy));
        if self.job.busy { return; }
        drag_state_note(&format!("armed hwnd={resolved} item={item:?}"));
        self.drag.drag_hwnd = resolved;
        // 这一份**不受 `clear_item_drag` 影响**：点击要靠它，见字段注释。
        self.drag.click_at = Some((item.clone(), position, resolved));
        self.drag.drag_scroll_tick = Some(Instant::now());
        self.drag.drag_item = Some(item);
        self.drag.drag_origin = Some(position);
        self.drag.drag_position = Some(position);
        self.canvas.board_drop_at = None;
    }
    pub(super) fn clear_item_drag(&mut self) {
        // 排序的弹簧留给 `reorder_tree_roots` 做合拢；其它落点立即清掉。
        if !matches!(self.drag.dragging, Some(DragItem::Tree(_))) {
            self.tree_state.tree_sort.clear();
            self.tree_state.tree_landing = None;
        }
        self.drag.list_sort_slot = None;
        // 列表落位由「松手时的旧布局 → 新布局」逐帧插值，不能在清理时抹掉。
        // 一次拖拽结束：把性能计数落盘（只在带 `.workbuddy` 的探针配置里写）。
        if let Some((moves, renders, micros)) = self.probe.drag_perf.take() {
            if renders > 0 {
                drag_state_note(&format!(
                    "perf moves={moves} renders={renders} render_avg={:.1}ms render_total={}ms",
                    micros as f64 / renders as f64 / 1000.0,
                    micros / 1000
                ));
            }
        }
        // 这次拖拽不会交给系统了（落到窗口里、或已被窗口过程交出去）：注销载荷。
        super::win::set_drag_payload(None);
        self.grid_state.wall_drag = None;
        self.drag.drag_item = None;
        self.drag.drag_origin = None;
        self.drag.dragging = None;
        self.drag.drag_position = None;
        self.drag.drag_target = DropTarget::None;
        self.drag.drag_hover_group = None;
        self.drag.drag_hover_since = None;
        self.drag.drag_started = None;
        self.drag.drag_hwnd = 0;
        self.drag.drag_pop = false;
        self.drag.cross_tree_target = None;
        self.drag.fav_landing = None;
        self.drag.fav_sort = [None, None];
        // 一次新的按下不能沿用上次拖拽的弹簧或落位状态。
        self.tree_state.tree_sort.clear();
        self.tree_state.tree_landing = None;
        self.drag.list_sort_springs.clear();
        self.drag.drag_scroll_tick = None;
        self.drag.drop_handled = false;
    }
    pub(super) fn move_item_drag(&mut self, e: &MouseMoveEvent, target: DropTarget, cx: &mut Context<Self>) {
        if let Some(stats) = &mut self.probe.drag_perf {
            stats.0 += 1;
        }
        // 外部拖拽（从资源管理器拖进来）：不参与应用内那套状态机，只记落点和悬停。
        // `active_drag` 只有系统拖放会设，本应用自己的拖拽不碰它。
        if cx.has_active_drag() {
            if self.drag.drag_target != target { self.drag.drag_target = target; }
            cx.notify();
            return;
        }
        // `pressed_button` 来自 `WM_MOUSEMOVE` 的 wParam（MK_LBUTTON）。窗口过程是
        // 子类化的、拖出交接时还会自己补发移动消息，这些路径里 wParam 可能是 0 ——
        // 只信它会把正在进行的拖拽当成「已经松手」清掉（表现：拖拽没有任何预览/
        // 落点高亮，松手还什么都不发生）。所以再问一次真实的按键状态，两个都说没按
        // 才算松开。
        let held = e.pressed_button == Some(MouseButton::Left) || super::win::left_button_down();
        if !held {
            // 抬手可能先被 4ms 的 pump 看到、MouseUp 还没派到窗口。这里必须
            // 按拖拽结算，不能直接 clear：否则树排序的槽位会在鼠标抬起前被抹掉，
            // 表现就是“同一棵树内怎么拖都不改顺序”，而跨窗由 sync_cross_window
            // 结算反而正常（用户 2026-12-07 反馈）。
            if self.drag.dragging.is_some() {
                let target = self.drag.drag_target.clone();
                self.finish_item_drag(target, cx);
            } else if self.drag.drag_item.is_some() {
                self.clear_item_drag();
                cx.notify();
            }
            return;
        }
        if self.drag.dragging.is_none() {
            if let (Some(item), Some(origin)) = (self.drag.drag_item.clone(), self.drag.drag_origin) {
                let dx = f32::from(e.position.x - origin.x);
                let dy = f32::from(e.position.y - origin.y);
                if passed_drag_threshold(dx, dy) {
                    // 过了阈值才算「真在拖」：把文件登记给窗口过程，指针一带左键出窗口
                    // 就由它交给系统 OLE（见 `win::handoff_if_outside`）。
                    super::win::set_drag_payload(drag_out_paths(&item));
                    self.drag.dragging = Some(item);
                    drag_state_note("threshold passed");
                    self.drag.drag_started = Some(Instant::now());
                    self.drag.marquee = None;
                    self.probe.drag_perf = Some((0, 0, 0));
                    // 拖动前停在那张卡片上的预览要立刻收掉：拖动是「移动 / 复制」，
                    // 不该让视频在整段拖拽里继续解码（用户 2026-11-24）。
                    if self.viewer.hover.is_some() {
                        self.set_hover(None, cx);
                    }
                }
            }
        }
        // 光标停在本进程另一个窗口上（弹出小窗）：落点只由 `sync_cross_window` 算，
        // 别让源窗口这边的 move 把它改回 None（会抖、还会丢落点）。
        // 同窗口树排序时，统一由当前指针位置更新，不用被源行消失的 hitbox 卡住。
        if self.drag.dragging.is_some() && super::win::cursor_over_sibling_window(self.drag.drag_hwnd).is_some() {
            self.sync_cross_window(cx);
            return;
        }
        // 光标回到了发起拖拽的窗口：跨树预览必须立刻撤掉，恢复源树自己的槽位。
        self.drag.cross_tree_target = None;
        if matches!(self.drag.dragging, Some(DragItem::Tree(_) | DragItem::Favorite(_))) {
            self.drag.drag_position = Some(e.position);
            self.drag.drag_target = DropTarget::None;
            cx.notify();
            return;
        }
        if let Some(item) = &self.drag.dragging {
            let target = resolve(matches!(item, DragItem::Files(_) | DragItem::Tree(_)), target);
            if self.drag.drag_target != target {
                self.drag.drag_hover_since = Some(Instant::now());
                self.drag.drag_target = target;
            }
            self.drag.drag_position = Some(e.position);
            self.drag.drag_hover_group = match &self.drag.drag_target { DropTarget::Group(g) => g.clone(), _ => None };
            cx.notify();
        }
    }
    pub(super) fn pump_item_drag(&mut self, cx: &mut Context<Self>) {
        // 标签换位的「按住」状态：松手事件丢了（在别的窗口松手、或被 pump 先吃掉）时
        // 没人清它，之后指针在标签条上一划就会换位。每帧按真实按键状态兜一次底。
        if self.drag.tab_drag.is_some() && !super::win::left_button_down() {
            // 走正常收尾：标签要滑回槽位，不能瞬间贴回去。
            self.finish_tab_drag();
            cx.notify();
        }
        // 点击兜底：按下之后左键已经松开，可这次「按下」始终没被结算 ——
        // `drag_item` 被上面的判死分支清掉了，或者鼠标抬起事件压根没送到这个窗口
        //（弹出小窗是 owned window，前台/命中判定都比主窗脆）。只要位移没超阈值，
        // 就当成一次点击。少了这条，用户在小窗里点文件夹会完全没反应
        //（用户 2026-11-27：「悬浮窗无法切换中间内容」）。
        if self.drag.click_at.is_some() && self.drag.drag_item.is_none() && self.drag.dragging.is_none()
            && !super::win::left_button_down()
        {
            if let Some((item, origin, hwnd)) = self.drag.click_at.take() {
                let moved = super::win::cursor_client(hwnd).map_or(true, |(x, y)| {
                    passed_drag_threshold(x - f32::from(origin.x), y - f32::from(origin.y))
                });
                if !moved {
                    self.open_drag_item(item, cx);
                    cx.notify();
                }
            }
        }
        // 窗口过程已经把这次拖拽交给系统了（拖进了 PS / 资源管理器 / AE）。
        if let Some((wanted, carried, dropped)) = super::win::take_handoff() {
            // 必须在 `clear_item_drag` 之前问：交出去的是**整段序列**还是**单帧**。
            let sequence = self.dragged_sequence();
            let single = matches!(&self.drag.dragging, Some(DragItem::Files(paths)) if paths.len() == 1);
            self.clear_item_drag();
            let message = if !dropped {
                // 拖出去又收回来 / 按了 Esc：确实一个文件都没丢下。
                "这次拖拽取消了，没有丢下任何文件".to_string()
            } else if carried == 0 {
                "拖出去了，但系统没有接下这批文件".to_string()
            } else if carried < wanted {
                format!("已交给其他程序 {carried} 个文件（跨文件夹的有 {} 个没带上）", wanted - carried)
            } else if let Some((name, frames)) = sequence {
                format!("已把整段序列「{name}」{frames} 帧交给其他程序（剪辑 / 合成软件会当成一段序列）")
            } else if single {
                // AE 默认会把同文件夹里同一段序列的其他帧一起导入；要单张只能在它的
                // 导入设置里关掉「序列」（那一项是 AE 全局的，改了我们这边也控制不了）。
                "已交给其他程序 1 个文件（单帧）".to_string()
            } else {
                format!("已交给其他程序 {carried} 个文件（复制，原件留在原处）")
            };
            self.status_bad = dropped && carried == 0;
            self.status = message.clone();
            cx.notify();
            return;
        }
        if self.drag.drag_item.is_none() { return; }
        // 跨窗口拖放：另一个窗口收不到鼠标事件，落点只能在这里按光标位置算。
        // 松手（左键抬起）也在这里结算 —— 鼠标可能是在另一个窗口上抬起来的。
        if self.sync_cross_window(cx) {
            if self.drag.dragging.is_some() && !super::win::left_button_down() {
                let target = self.drag.drag_target.clone();
                self.finish_item_drag(target, cx);
            }
            return;
        }
        if !super::win::item_drag_alive(self.drag.drag_hwnd) {
            // 指针带着左键走出窗口：**不能在这里收**。窗口过程会在越过 4px 余量时
            // 把这次拖拽交给系统（`win::handoff_if_outside`），这里先收掉的话载荷
            // 就没了，等于永远交不出去。等松手（或真的丢了前台）再收。
            //
            // 反过来也不行：只要左键还按着就**一律不动**（连「指针是否真的出界」
            // 都不再要求）。`item_drag_alive` 还看前台窗口，拖拽中途前台被别的
            // 窗口抢一下就把载荷清掉 —— 用户看到的是「拖着拖着突然卡住，
            // 松手什么也没发生」（用户 2026-11-24）。
            if self.drag.dragging.is_some() && super::win::left_button_down() {
                // 手快时出窗口那条消息已经被用掉了：补一条，让窗口过程去交接。
                if super::win::drag_payload_pending() && super::win::cursor_outside_client(self.drag.drag_hwnd) {
                    super::win::nudge_drag_handoff(self.drag.drag_hwnd);
                }
                return;
            }
            // 左键已经抬起：同样按拖拽结算，别让 MouseUp 的竞态吞掉槽位。
            if self.drag.dragging.is_some() {
                let target = self.drag.drag_target.clone();
                self.finish_item_drag(target, cx);
            } else {
                self.clear_item_drag();
                cx.notify();
            }
            return;
        }
        let now = Instant::now();
        let dt = self.drag.drag_scroll_tick.replace(now).map_or(0.0, |t| now.duration_since(t).as_secs_f32()).min(0.05);
        if self.drag.dragging.is_none() { return; }
        // 记录当前窗口的指针位置。弹出小窗也要持续收到，不能只靠源窗口的 move。
        if let Some((x, y)) = super::win::cursor_client(self.drag.drag_hwnd) {
            self.drag.drag_position = Some(point(px(x), px(y)));
        }
        // 同窗口树排序用当前指针逐帧更新，鼠标不动时也让弹簧继续收敛。
        if matches!(self.drag.dragging, Some(DragItem::Tree(_) | DragItem::Favorite(_))) {
            self.drag.drag_target = DropTarget::None;
            cx.notify();
        }
        let Some(position) = self.drag.drag_position else { return; };
        for handle in self.split_state.drag_scrolls.iter().rev() {
            let bounds = handle.bounds();
            if !bounds.contains(&position) { continue; }
            let speed = edge_speed(f32::from(position.y), f32::from(bounds.top()), f32::from(bounds.bottom()));
            let old = handle.offset();
            let y = (f32::from(old.y) + speed * dt).clamp(-f32::from(handle.max_offset().height).max(0.0), 0.0);
            if y != f32::from(old.y) {
                handle.set_offset(gpui::point(old.x, gpui::px(y)));
                // 滚动后旧行已移位，不能继续展示旧落点或触发旧行悬停展开。
                self.drag.drag_target = DropTarget::None;
                self.drag.drag_hover_group = None;
                self.drag.drag_hover_since = None;
                cx.notify();
            }
            break;
        }
    }
    /// 跨窗口拖放：光标停在**本进程另一个窗口**（弹出小窗）上时，用它那棵树的
    /// 行几何反查落点。返回 true 表示这次移动/落点由跨窗口逻辑接管。
    ///
    /// 为什么不让系统 OLE 干：两个窗口同属一个进程、同一个 UI 线程，
    /// `DoDragDrop` 的模态循环会一边等另一边的事件 → 直接卡死
    /// （用户 2026-11-21：「这俩之间移动软件会卡死」）。
    fn sync_cross_window(&mut self, cx: &mut Context<Self>) -> bool {
        if self.drag.drag_item.is_none() {
            return false;
        }
        let sibling = super::win::cursor_over_sibling_window(self.drag.drag_hwnd);
        let Some((hwnd, x, y)) = sibling else {
            return false;
        };
        // 手快的时候，越过阈值和「指针已经跑到另一个窗口」可能发生在同一拍：
        // 这时 `dragging` 还没被 move 事件置上，先在这里补一次，别让拖拽直接判死。
        if self.drag.dragging.is_none() {
            let Some(item) = self.drag.drag_item.clone() else { return false; };
            if !super::win::left_button_down() { return false; }
            super::win::set_drag_payload(drag_out_paths(&item));
            self.drag.dragging = Some(item);
            self.drag.drag_started = Some(Instant::now());
        }
        // 悬停的是哪棵树：只用于落点/自动展开，不能改变这次拖拽的源树。
        // 排序源树由按下时写入的 drag_pop 保持到本次拖拽结束。
        // 拼贴窗：整窗只有一个落点（格子位置按数量排，拖到哪儿都一样）。
        if Some(hwnd) == self.tile_hwnd(cx) {
            if self.drag.drag_target != DropTarget::Tile {
                self.drag.drag_target = DropTarget::Tile;
                self.drag.drag_hover_since = Some(Instant::now());
                cx.notify();
            }
            return true;
        }
        // 水印工作台：整窗都算落点（拖到「+」或素材条附近都一样加进队列）。
        if Some(hwnd) == self.watermark_hwnd(cx) {
            if self.drag.drag_target != DropTarget::Watermark {
                self.drag.drag_target = DropTarget::Watermark;
                self.drag.drag_hover_since = Some(Instant::now());
                cx.notify();
            }
            return true;
        }
        // LUT 参考图窗口：整窗都是落点（拖到预览上即可）。这个窗口以前没有接
        // `sync_cross_window`，从素材库拖过去时落点一直是 None，松手什么都不发生
        //（用户 2026-12-12：「拖拽替换功能是坏的」）。
        if let Some(handle) = self.lut_state.lut_ref_window {
            if let Ok(Some(hwnd_lut)) = handle.update(cx, |_, window, _| super::win::hwnd(window)) {
                if hwnd_lut == hwnd {
                    if self.drag.drag_target != DropTarget::LutRef {
                        self.drag.drag_target = DropTarget::LutRef;
                        self.drag.drag_hover_since = Some(std::time::Instant::now());
                        cx.notify();
                    }
                    return true;
                }
            }
        }
        // PBR 窗口：只认六个实际绘制出来的输入槽。坐标由 `pbr_panel` 在 prepaint
        // 时写入，已经包含滚动偏移、窗口缩放及高 DPI 换算，不能再用固定行高估算。
        if let Some(handle) = self.pbr_state.pbr_window {
            if let Ok(Some(pbr_hwnd)) = handle.update(cx, |_, window, _| super::win::hwnd(window)) {
                if pbr_hwnd == hwnd {
                    let target = self.pbr_state.pbr_slot_hits.borrow().iter().position(|bounds| {
                        bounds.is_some_and(|bounds| bounds.contains(&point(px(x), px(y))))
                    }).map_or(DropTarget::None, DropTarget::Pbr);
                    if self.drag.drag_target != target { self.drag.drag_target = target; cx.notify(); }
                    return true;
                }
            }
        }
        // Cry 工具：只认侧栏那两张卡片（原始图像 / Cryptomatte EXR），坐标由
        // `cry_sidebar` 在 prepaint 时写入。文件夹树 / 收藏项拖过来不是文件，
        // 不亮也不落，和 `resolve` 里的规则保持一致。
        if Some(hwnd) == self.cry_hwnd(cx) {
            let target = if matches!(self.drag.dragging, Some(DragItem::Files(_))) {
                let hits = self.export_state.cry.hits.clone();
                let slots = hits.borrow();
                slots.iter().position(|slot| {
                    slot.is_some_and(|s| x >= s[0] && x < s[2] && y >= s[1] && y < s[3])
                }).map_or(DropTarget::None, |index| {
                    if index == 0 { DropTarget::CrySource } else { DropTarget::CryCrypto }
                })
            } else {
                DropTarget::None
            };
            if self.drag.drag_target != target { self.drag.drag_target = target; cx.notify(); }
            return true;
        }
        // 悬浮参考画布：把客户区坐标换成画布的世界坐标，松手就放在这儿。
        if Some(hwnd) == self.board_hwnd(cx) {
            let doc = self.canvas.board.clone();
            let at = super::canvas::world_at(x, y, self.canvas.board_origin.get(), doc.zoom, (doc.pan_x, doc.pan_y));
            self.canvas.board_drop_at = Some(at);
            if self.drag.drag_target != DropTarget::Board {
                self.drag.drag_target = DropTarget::Board;
                self.drag.drag_hover_since = Some(Instant::now());
                cx.notify();
            }
            return true;
        }
        self.canvas.board_drop_at = None;
        // 文件夹树拖到另一棵树：两窗显示的是同一份 roots。目标树要像同窗
        // 排序那样挤出空槽，不能把“另一棵树的任意行”解释成移动到该文件夹。
        if matches!(self.drag.dragging, Some(DragItem::Tree(_)))
            && (hwnd == self.tree_state.pop_folder_hwnd || hwnd == self.main_hwnd)
        {
            self.drag.cross_tree_target = Some((hwnd, x, y));
            if self.drag.drag_target != DropTarget::None {
                self.drag.drag_target = DropTarget::None;
                cx.notify();
            }
            return true;
        }
        // 收藏夹里的行拖到另一个收藏夹：在目标列表算插入槽，不是移动到目标文件夹。
        // 三种行（收藏项 / 智能文件夹 / 分组）都要走这条，否则跨窗口那一侧没有槽位。
        if matches!(self.drag.dragging, Some(DragItem::Favorite(_) | DragItem::Smart(_) | DragItem::Group(_)))
            && (hwnd == self.main_hwnd || hwnd == self.tree_state.pop_fav_hwnd)
        {
            self.drag.cross_tree_target = Some((hwnd, x, y));
            self.drag.drag_target = DropTarget::None;
            cx.notify();
            return true;
        }
        if matches!(self.drag.dragging, Some(DragItem::Files(_))) {
            let hit = self.tree_state.favorite_hits.borrow().get(&hwnd).and_then(|rows|
                rows.iter().find(|(_,rect)|rect.contains(&point(px(x),px(y)))).map(|(t,_)|t.clone()));
            if let Some(hit)=hit {
                if self.drag.drag_target!=hit { self.drag.drag_target=hit; cx.notify(); }
                return true;
            }
        }
        let mut target = DropTarget::None;
        if let Ok(hits) = self.tree_state.tree_hits.try_borrow() {
            if let Some(rows) = hits.get(&hwnd) {
                for (path, rect) in rows {
                    let (left, top) = (f32::from(rect.left()), f32::from(rect.top()));
                    let (right, bottom) = (f32::from(rect.right()), f32::from(rect.bottom()));
                    if x >= left && x <= right && y >= top && y <= bottom {
                        target = DropTarget::Folder(path.clone());
                        break;
                    }
                }
            }
        }
        if self.drag.drag_target != target {
            self.drag.drag_target = target;
            self.drag.drag_hover_since = Some(Instant::now());
            cx.notify();
        }
        true
    }
    pub(super) fn hover_expand(&mut self, cx: &mut Context<Self>) {
        // 文件夹树的「放进这个文件夹」落点：悬停够 450ms 就把目标展开，方便继续往里放。
        // 树拖拽期间 `drag_target` 恒为 None（落点全由渲染算），所以单独看 `tree_sort`。
        if matches!(self.drag.dragging, Some(DragItem::Tree(_))) {
            let due: Vec<(&'static str, PathBuf)> = self.tree_state.tree_sort.iter()
                .filter_map(|(salt, state)| {
                    let target = state.nest.clone()?;
                    let since = state.nest_at?;
                    (since.elapsed() >= Duration::from_millis(450)).then_some((*salt, target))
                })
                .collect();
            for (salt, target) in due {
                let pop = salt == "pop";
                let open = if pop { self.tree_state.expanded_pop.contains(&target) } else { self.tree_state.expanded.contains(&target) };
                if !open && backend::has_subdir(&target) {
                    self.toggle_tree_in(pop, target, cx);
                    for state in self.tree_state.tree_sort.values_mut() { state.nest_at = None; }
                }
            }
        }
        if self.drag.dragging.is_none() || !self.drag.drag_hover_since.is_some_and(|t| t.elapsed() >= Duration::from_millis(450)) { return; }
        self.drag.drag_hover_since = None;
        if let DropTarget::Folder(path) = self.drag.drag_target.clone() {
            // 展开发起拖拽的那棵树（主窗 / 弹出小窗各一份状态）。
            let open = if self.drag.drag_pop { self.tree_state.expanded_pop.contains(&path) } else { self.tree_state.expanded.contains(&path) };
            if !open && backend::has_subdir(&path) { self.toggle_tree_in(self.drag.drag_pop, path, cx); }
        }
        if let DropTarget::Group(Some(name)) = self.drag.drag_target.clone() {
            if self.tree_state.groups_open.insert(name) { cx.notify(); }
        }
    }
    pub(super) fn finish_item_drag(&mut self, target: DropTarget, cx: &mut Context<Self>) {
        drag_state_note(&format!("finish enter dragging={} list_springs={}", self.drag.dragging.is_some(), self.drag.list_sort_springs.len()));
        // 树排序状态完全来自拖动期间的渲染，必须在取走 dragging 之前冻结。
        // 跨窗口预览挂在目标树上，因此不能再要求光标仍停在源窗口。
        let tree_reorder = match self.drag.dragging.as_ref() {
            Some(DragItem::Tree(_)) => self.pending_tree_reorder(),
            _ => None,
        };
        // 收藏夹里三种行都能拖排序：落点槽在拖动期间的渲染里已经算好。
        let fav_drop = match self.drag.dragging.as_ref() {
            Some(DragItem::Favorite(_) | DragItem::Smart(_) | DragItem::Group(_)) => self.pending_fav_drop(),
            _ => None,
        };
        // 保留 dragging 到 list_drag_state 算完：那个函数按源文件路径确认排序是否有效。
        let dragging = self.drag.dragging.clone();
        let click = self.drag.drag_item.clone();
        // 这次按下已经结算过了（拖放或点击），候选作废，免得下一次抬起又导航一次。
        self.drag.click_at = None;
        // 留在同一块看板的文件拖放只改变卡片坐标，跨窗口和侧栏仍走文件投递。
        if matches!(&target, DropTarget::None | DropTarget::Current(_) | DropTarget::Smart(_))
            && self.grid_state.wall_drag.is_some()
            && super::win::cursor_over_sibling_window(self.drag.drag_hwnd).is_none()
            && self.commit_wall_drag(cx)
        {
            self.clear_item_drag();
            cx.notify();
            return;
        }
        // 拖分组时，抬手事件往往还给的是**按下那一行**（GPUI 把 mouse_up 派给发起按下的元素），
        // 真正想去的落点记在 `drag_target` 里。否则「B 拖到 A 上」会被当成「B 放到 B 自己」。
        let target = match &dragging {
            Some(DragItem::Files(_)) if matches!(target,DropTarget::Smart(_) | DropTarget::ModelMap(_)) => target,
            Some(DragItem::Group(name)) => match self.drag.drag_target.clone() {
                DropTarget::Group(Some(g)) if &g != name => DropTarget::Group(Some(g)),
                DropTarget::Group(None) => DropTarget::Group(None),
                _ => target,
            },
            // 落点以「最后悬停到的那一行」为准（`drag_target` 跟着 move 更新）。
            // 抬手那一帧如果差一两像素落在行缝里，只用调用方给的落点就会变成
            // 「无目标」，拖到左栏目录那种窄行特别容易丢。
            // （用户 2026-11-21：「长按支持拖拽到侧边目录」。）
            Some(_) => match self.drag.drag_target.clone() {
                DropTarget::None => target,
                hovered => hovered,
            },
            None => target,
        };
        if let Some(path) = std::env::var_os("CUBBY_GPUI_POPOUT_LOG") {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "finish dragging={dragging:?} target={target:?}");
            }
        }
        // 越过其它行时，drop_zone 会先收到抬起；此时 drag_target 必须是 None，
        // 不能让它恢复成「移动到该文件夹」。真正的插入槽以源树记录为准。
        if matches!(dragging, Some(DragItem::Tree(_))) && tree_reorder.is_some() {
            self.drag.drag_target = DropTarget::None;
        }
        // 列表排序直接使用预览槽位，不要求松手恰好冒泡到“当前目录”。
        let reorder = match &dragging {
            Some(DragItem::Files(paths)) if paths.len() == 1
                && !matches!(target,DropTarget::Smart(_) | DropTarget::Folder(_) | DropTarget::ModelMap(_))
                && !self.drag.list_sort_springs.is_empty()
                && super::win::cursor_over_sibling_window(self.drag.drag_hwnd).is_none() => {
                self.list_drag_state().map(|(from, to, _)| (from, to))
            }
            _ => None,
        };
        // 文件夹树的插入槽已在函数入口取好，见上。
        let list_landing = reorder.is_some().then(|| std::mem::take(&mut self.drag.list_sort_springs));
        let active_hwnd = super::win::active_window();
        drag_state_note(&format!("release tree={:?} list={reorder:?} target={target:?} list_springs={} hwnd={active_hwnd} drag_hwnd={}", tree_reorder.as_ref().map(|drop| (drop.source_slot, drop.target_slot)), self.drag.list_sort_springs.len(), self.drag.drag_hwnd));
        // 清理手势前先取出本次动画状态：clear_item_drag 会清掉全部拖拽弹簧。
        self.clear_item_drag();
        if let Some(springs) = list_landing { self.drag.list_sort_springs = springs; }
        if let Some(drop) = tree_reorder {
            self.apply_tree_drop(drop, cx);
            cx.notify();
            return;
        }
        if let Some(drop) = fav_drop {
            self.apply_fav_drop(drop, cx);
            return;
        }
        if let Some((from, to)) = reorder {
            self.reorder_current_list(from, to, cx);
            cx.notify();
            return;
        }
        match dragging {
            Some(item) => match resolve(matches!(item, DragItem::Files(_) | DragItem::Tree(_)), target) {
                DropTarget::Folder(target) | DropTarget::Current(target) => {
                    let paths = match item { DragItem::Files(p) => p, DragItem::Tree(p) => vec![p], _ => unreachable!() };
                    // 落点就是这些文件自己的上级目录 = 拖出去又拖回来（或拖到当前文件夹
                    // 的空白处）。同目录「移动」在磁盘上什么也不做，却会报一条失败、
                    // 还会让界面卡在拖拽态（用户 2026-11-24：往出拖有时候会卡住）。
                    let already_there = paths.iter().all(|p| p.parent().is_some_and(|dir| crate::same_dir(dir, &target)));
                    // 落到自己 / 自己的子目录：这个操作本来就不成立，静默忽略，
                    // 别弹那条红字「不能移动到自身或子目录」（用户 2026-11-26：「不要显示提示，没用」）。
                    // 和「拖回原目录」一样直接不做，也不卡拖拽态。
                    let into_self = paths.iter().any(|p| forbidden(p, &target));
                    if already_there || into_self {
                    } else if !file_ops::name_conflicts(&paths, &target).is_empty() {
                        // 目标里已有同名项：问一句覆盖 / 附加，而不是直接报「目标已存在」。
                        self.status = "有同名文件：选覆盖还是附加".into();
                        self.status_bad = false;
                        self.menu.drop_conflict = Some((paths, target, true));
                        cx.notify();
                    } else {
                        self.start_job(
                            file_ops::Job::Transfer { paths, target, cut: true, conflict: file_ops::Conflict::Fail },
                            cx,
                        );
                    }
                }
                DropTarget::Group(Some(g)) => self.assign_group(item, g, cx),
                DropTarget::Group(None) => self.release_group(item, cx),
                DropTarget::Smart(name) => self.add_to_smart(&name, item, cx),
                DropTarget::Ungroup => self.release_group(item, cx),
                DropTarget::Board => {
                    let paths = match item {
                        DragItem::Files(p) => p,
                        DragItem::Tree(p) | DragItem::Favorite(p) => vec![p],
                        DragItem::Smart(_) | DragItem::Group(_) => vec![],
                    };
                    let at = self.canvas.board_drop_at.take();
                    self.add_paths_to_board(paths, at, cx);
                }
                DropTarget::Tile => {
                    let paths = match item {
                        DragItem::Files(p) => p,
                        DragItem::Tree(p) | DragItem::Favorite(p) => vec![p],
                        DragItem::Smart(_) | DragItem::Group(_) => vec![],
                    };
                    self.add_to_tile(paths, cx);
                }
                DropTarget::Watermark => {
                    let paths = match item {
                        DragItem::Files(p) => p,
                        DragItem::Tree(p) | DragItem::Favorite(p) => vec![p],
                        DragItem::Smart(_) | DragItem::Group(_) => vec![],
                    };
                    self.watermark_add_paths(paths, cx);
                }
                DropTarget::ModelMap(index) => {
                    if let DragItem::Files(paths) = item {
                        if let Some(path)=paths.into_iter().find(|p|crate::tile::is_image(p)) {
                            if let Some(kind) = serpent_model::pbr::TextureKind::ALL.get(index).copied() {
                                self.apply_model_map(kind,path,cx);
                            }
                        }
                    }
                }
                DropTarget::Pbr(index) => {
                    let Some(DragItem::Files(paths)) = (match item { DragItem::Files(_) => Some(item), _ => None }) else { return };
                    let Some(path) = paths.into_iter().find(|path| crate::tile::is_image(path)) else { return };
                    if let Some(kind) = serpent_model::pbr::TextureKind::ALL.get(index).copied() {
                        self.set_pbr_texture(kind, path);
                    }
                }
                DropTarget::CrySource => {
                    let Some(DragItem::Files(paths)) = (match item { DragItem::Files(_) => Some(item), _ => None }) else { return };
                    // 多选一起拖进来就是一条序列（`CryDoc` 会按帧号去配 Cryptomatte）。
                    let frames: Vec<PathBuf> = paths.into_iter().filter(|path| crate::tile::is_image(path)).collect();
                    if frames.is_empty() {
                        self.export_state.cry.error = Some("原始图像必须是图片".into());
                    } else {
                        self.cry_load_source(frames, cx);
                    }
                }
                DropTarget::CryCrypto => {
                    let Some(DragItem::Files(paths)) = (match item { DragItem::Files(_) => Some(item), _ => None }) else { return };
                    self.cry_masks(paths,cx);
                }
                DropTarget::LutRef => {
                    let Some(DragItem::Files(paths)) = (match item { DragItem::Files(_) => Some(item), _ => None }) else { return };
                    match paths.into_iter().find(|path| crate::tile::is_image(path)) {
                        Some(path) => self.stage_lut_reference(path, cx),
                        None => {
                            self.status = "请拖一张图片进来当 LUT 参考图".into();
                            self.status_bad = true;
                        }
                    }
                }
                DropTarget::None => {},
            },
            None => if let Some(item) = click { self.open_drag_item(item, cx); },
        }
        cx.notify();
    }
    pub(super) fn drop_zone(&self, element: Stateful<Div>, target: DropTarget, cx: &mut Context<Self>) -> Stateful<Div> {
        self.drop_zone_inner(element, target, cx, true, true)
    }

    /// 和 `drop_zone` 一样，但**不铺整块高亮**。
    ///
    /// 分组块里还嵌着子分组/子项，整块铺底色会变成一个大方块，和文件夹列表里
    /// 「只高亮那一行」的观感不一致（用户 2026-11-21：「收藏移动的效果和文件夹不太一样」）。
    /// 分组的落点高亮由组头那一行自己画。
    pub(super) fn drop_zone_quiet(&self, element: Stateful<Div>, target: DropTarget, cx: &mut Context<Self>) -> Stateful<Div> {
        self.drop_zone_inner(element, target, cx, false, true)
    }

    /// 只接应用内拖拽，不接 `ExternalPaths`。LUT 参考图窗要自己处理系统拖放
    /// （先预览、点「确认」再生效），不能让通用落点把文件复制进目录。
    pub(super) fn drop_zone_local(&self, element: Stateful<Div>, target: DropTarget, cx: &mut Context<Self>) -> Stateful<Div> {
        self.drop_zone_inner(element, target, cx, true, false)
    }

    fn drop_zone_inner(&self, element: Stateful<Div>, target: DropTarget, cx: &mut Context<Self>, highlight: bool, external: bool) -> Stateful<Div> {
        // 应用内拖拽看 `dragging`，从窗口外拖进来的看 `active_drag`（系统拖放）。
        let hover = highlight
            && target != DropTarget::None
            && (self.drag.dragging.is_some() || cx.has_active_drag())
            && self.drag.drag_target == target;
        let moving = target.clone();
        let dropping = target.clone();
        let pal = self.pal();
        let element = element.when(hover, move |d| d.bg(rgb(pal.active)))
            .on_mouse_move(cx.listener(move |s, e: &MouseMoveEvent, _, cx| {
                // 树排序不能依赖某一行继续收到 move：源行已经从布局移除，
                // 其它行的 drop_zone 又会截住事件。根层统一驱动插入预览。
                if matches!(s.drag.dragging, Some(DragItem::Tree(_) | DragItem::Favorite(_))) {
                    s.move_item_drag(e, DropTarget::None, cx);
                    cx.stop_propagation();
                    return;
                }
                s.move_item_drag(e, moving.clone(), cx);
                // 外部拖拽也不能让根节点再改一次落点（它是冒泡里最后跑的那个）。
                if s.drag.drag_item.is_some() || cx.has_active_drag() { cx.stop_propagation(); }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(move |s, e: &MouseUpEvent, w, cx| {
                // 系统拖放（从外面拖进来、或自己拖出去又拖回来）一律走下面那个
                // `on_drop`：在这里按应用内拖放处理会变成「移动」，和拖回来的人
                // 想要的结果相反。
                if cx.has_active_drag() { s.drag.click_at = None; return; }
                if s.drag.drag_item.is_some() || s.drag.dragging.is_some() {
                    if s.grid_state.wall_drag.is_some() && super::win::hwnd(w)==Some(s.drag.drag_hwnd) {
                        s.drag.drag_position=Some(e.position);
                    }
                    s.finish_item_drag(target.clone(), cx);
                    cx.stop_propagation();
                    return;
                }
                // 拖拽状态在按下与抬起之间被判死清掉了（`pump_item_drag` 里
                // `item_drag_alive` 判不出「还活着」就会 `clear_item_drag`），
                // 但这一次按下→抬起根本没移动过：按「点击」结算。
                // 没有这条兜底，弹出小窗里点文件夹会完全没反应（用户 2026-11-27：
                // 「悬浮窗无法切换中间内容」）。
                let Some((item, origin, hwnd)) = s.drag.click_at.take() else { return; };
                if hwnd != super::win::hwnd(w).unwrap_or(0) { return; }
                let dx = f32::from(e.position.x - origin.x);
                let dy = f32::from(e.position.y - origin.y);
                if passed_drag_threshold(dx, dy) { return; }
                s.open_drag_item(item, cx);
                cx.stop_propagation();
            }));
        if external {
            // 从资源管理器拖进来的文件落在这个元素上：`ExternalPaths` 是 GPUI 给
            // 系统拖放的载荷类型，`on_drop` 只在**落点命中的那个元素**上触发，
            // 命中后就停掉冒泡，所以这个落点会盖住根节点上「放进当前文件夹」的兜底。
            element.on_drop(cx.listener(move |s, paths: &ExternalPaths, _, cx| {
                s.finish_external_drop(dropping.clone(), paths.paths().to_vec(), cx);
            }))
        } else {
            element
        }
    }
    /// 把拖进来的文件作为**链接**放进指定智能文件夹。
    ///
    /// 用户 2026-11-24：「移动的时候侧边能移动到智能文件夹，而不是整体收藏夹」——
    /// 以前智能文件夹那一行没有落点，文件只会落到外层收藏区（`Group(None)`），
    /// 结果全进了默认智能文件夹，挑不了目标。
    pub(super) fn add_to_smart(&mut self, name: &str, item: DragItem, cx: &mut Context<Self>) {
        let paths = match item {
            DragItem::Files(paths) => paths,
            DragItem::Tree(path) | DragItem::Favorite(path) => vec![path],
            DragItem::Smart(_) | DragItem::Group(_) => Vec::new(),
        };
        // 智能文件夹装的是「文件链接」：文件夹拖进来没有意义（那是收藏夹的事）。
        let files: Vec<PathBuf> = paths.into_iter().filter(|path| !path.is_dir()).collect();
        if files.is_empty() {
            self.status = "智能文件夹只收文件，不收文件夹".into();
            self.status_bad = true;
            cx.notify();
            return;
        }
        // 一次算完、一次落盘：`smart_add` 是「加一个就存一次」，拖几十个会明显卡。
        let old = self.store.settings.clone();
        let mut added = 0usize;
        if !self.store.settings.smart.iter().any(|group| group.name == name) {
            self.store.settings.smart.push(backend::SmartFolder {
                name: name.to_string(),
                items: Vec::new(),
                group: None,
                icon: None,
            });
        }
        if let Some(group) = self.store.settings.smart.iter_mut().find(|group| group.name == name) {
            for path in &files {
                if !group.items.iter().any(|item| Self::path_key(item) == Self::path_key(path)) {
                    group.items.push(path.clone());
                    added += 1;
                }
            }
        }
        self.store.settings.smart_last = Some(name.to_string());
        let result = self.store.save();
        if result.is_err() {
            self.store.settings = old;
            self.report(result, cx);
            return;
        }
        self.status = if added == 0 {
            format!("这些文件已经在「{name}」里了")
        } else {
            format!("{added} 个文件已作为链接加入智能文件夹「{name}」")
        };
        self.status_bad = false;
        if matches!(self.nav.page, super::Page::Smart(i) if self.store.settings.smart.get(i).is_some_and(|g|g.name==name)) {
            self.refresh_light(cx);
        }
        cx.notify();
    }
    pub(super) fn add_drag_favorites(&mut self, paths: Vec<PathBuf>, group: Option<String>, cx: &mut Context<Self>) {
        // **文件不进收藏夹**（那张表只放文件夹）：拖到收藏区的文件改成智能文件夹里的链接
        // （用户 2026-11-21：「文件的加入收藏只能加入到智能文件夹中…是链接不是复制文件」）。
        let (files, dirs): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| !p.is_dir());
        let old = self.store.settings.clone();
        for path in &dirs {
            if !self.store.settings.favorites.contains(path) { self.store.settings.favorites.push(path.clone()); }
            if let Some(name) = &group {
                for g in &mut self.store.settings.favorite_groups { g.items.retain(|p| p != path); }
                if let Some(g) = self.store.settings.favorite_groups.iter_mut().find(|g| &g.name == name) { g.items.push(path.clone()); }
            }
        }
        let mut linked = None;
        if !files.is_empty() {
            if let Ok(name) = self.store.default_smart() {
                // **一次算完再落盘**：`smart_add` 是「加一条存一次盘」，拖几十个文件就是
                // 几十次全量 settings 写盘 —— 用户说的「卡死」有一半是这里
                // （用户 2026-11-24）。
                if !self.store.settings.smart.iter().any(|smart| smart.name == name) {
                    self.store.settings.smart.push(backend::SmartFolder {
                        name: name.clone(),
                        items: Vec::new(),
                        group: None,
                        icon: None,
                    });
                }
                if let Some(smart) = self.store.settings.smart.iter_mut().find(|smart| smart.name == name) {
                    for path in &files {
                        if !smart.items.iter().any(|item| item == path) {
                            smart.items.push(path.clone());
                        }
                    }
                }
                self.store.settings.smart_last = Some(name.clone());
                linked = Some(name);
            }
        }
        let result = self.store.save();
        if result.is_err() { self.store.settings = old; }
        if let Some(g) = group { self.open_group_chain(&g); }
        if let Some(name) = linked {
            self.status = format!("{} 个文件已作为链接加入智能文件夹「{name}」", files.len());
            self.status_bad = false;
            cx.notify();
        } else {
            self.report(result, cx);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn edge_scroll_speed_is_bounded_and_directional() {
        assert_eq!(edge_speed(0.0, 0.0, 200.0), 480.0);
        assert_eq!(edge_speed(16.0, 0.0, 200.0), 240.0);
        assert_eq!(edge_speed(100.0, 0.0, 200.0), 0.0);
        assert_eq!(edge_speed(184.0, 0.0, 200.0), -240.0);
        for y in [-1.0, 200.0, 201.0, f32::NAN] { assert_eq!(edge_speed(y, 0.0, 200.0), 0.0); }
        assert_eq!(edge_speed(10.0, 0.0, 20.0), 0.0);
        assert_eq!(edge_speed(0.0, 0.0, 0.0), 0.0);
    }
    #[test] fn drag_threshold_is_four_pixels() {
        assert!(!passed_drag_threshold(0.0, 0.0));
        assert!(!passed_drag_threshold(3.99, 0.0));
        assert!(!passed_drag_threshold(2.0, 2.0));
        assert!(passed_drag_threshold(4.0, 0.0));
        assert!(passed_drag_threshold(0.0, -4.0));
        assert!(passed_drag_threshold(3.0, 3.0));
    }
    #[test] fn target_resolution() {
        for target in [DropTarget::Folder("a".into()), DropTarget::Current("b".into()), DropTarget::Group(Some("组".into())), DropTarget::Group(None), DropTarget::None] {
            assert_eq!(resolve(true, target.clone()), target);
        }
        assert_eq!(resolve(false, DropTarget::Folder("a".into())), DropTarget::None);
        assert_eq!(resolve(false, DropTarget::Group(None)), DropTarget::Group(None));
        // LUT 参考图窗只收真实图片，收藏 / 智能文件夹拖过去不算落点。
        assert_eq!(resolve(true, DropTarget::LutRef), DropTarget::LutRef);
        assert_eq!(resolve(false, DropTarget::LutRef), DropTarget::None);
    }
    #[test] fn self_and_descendant_rejected() {
        for t in ["C:/A", "c:/a/sub", "C:\\a\\sub"] { assert!(forbidden(std::path::Path::new("C:/A"), std::path::Path::new(t))); }
        assert!(!forbidden(std::path::Path::new("C:/A"), std::path::Path::new("C:/AB")));
    }
    #[test] fn target_labels() {
        assert!(DropTarget::Folder("目录".into()).label().contains("移动到"));
        assert!(DropTarget::Current("当前".into()).label().contains("当前"));
        assert!(DropTarget::Group(Some("素材".into())).label().contains("素材"));
        assert!(DropTarget::Group(None).label().contains("收藏"));
        assert!(DropTarget::None.label().contains("取消"));
    }
    /// Windows 的路径比较必须忽略大小写和斜杠写法，否则「拖回原文件夹」
    /// 会被当成一次重复复制。
    #[test] fn folder_compare_is_case_and_slash_insensitive() {
        let root = std::path::Path::new("C:/Users/A");
        for same in ["C:\\Users\\A", "c:/users/a", "C:\\Users\\A\\", "c:/USERS/A"] {
            assert!(crate::same_dir(root, std::path::Path::new(same)), "{same}");
        }
        for other in ["C:\\Users\\AB", "C:\\Users\\A\\sub", "D:\\Users\\A"] {
            assert!(!crate::same_dir(root, std::path::Path::new(other)), "{other}");
        }
    }
    /// 交不出去的拖拽（智能文件夹）不能给系统空载荷，不然窗口过程会白跑一趟
    /// `DoDragDrop`；磁盘上已经不存在的路径也要先筛掉。
    #[test] fn drag_out_payload_needs_real_paths() {
        assert_eq!(drag_out_paths(&DragItem::Smart("链接".into())), None);
        let gone = std::path::PathBuf::from("Z:\\看起来像路径\\但不存在.bin");
        assert_eq!(drag_out_paths(&DragItem::Files(vec![gone.clone()])), None);
        let temp = std::env::temp_dir();
        assert_eq!(drag_out_paths(&DragItem::Tree(temp.clone())), Some(vec![temp.clone()]));
        assert_eq!(drag_out_paths(&DragItem::Favorite(temp.clone())), Some(vec![temp]));
    }
}
