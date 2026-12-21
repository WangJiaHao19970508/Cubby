pub const SPLIT_HIT: f32 = 8.;
#[derive(Debug, Clone, Copy)]
pub struct Columns { pub side: f32, pub center: f32, pub detail: f32 }
/// 中区可用的最小宽度：再小卡片就排不开了（用户 2026-11-22 要求窗口能缩到很窄）。
pub const CENTER_MIN: f32 = 400.;
/// 详情栏被挤压时的下限。
pub const DETAIL_MIN: f32 = 192.;
/// 左栏滑轨下限（用户拖动时生效）。
pub const SIDE_MIN: f32 = 180.;
/// 窗口最小客户区。左栏在窄窗口里会被压到 0（自动收起），所以只算中区 + 详情：
/// 886 的老下限让窗口缩不下去（用户：「最小只能这么小，我希望可以再小」）。
pub const CLIENT_MIN: f32 = CENTER_MIN + DETAIL_MIN;

/// 连续三栏填满客户区；分割线与拖动命中区覆盖边界，不占布局宽度。
pub fn columns(client: f32, side: f32, detail: f32, show_tree: bool, show_detail: bool) -> Columns {
    let available = client.max(0.);
    // **详情栏优先**：宽度只由设置和窗口决定，**跟左栏开不开无关**。
    //
    // 以前是「先压详情再压左栏」，后果是窄窗口里左栏占 246 时详情被压到 170，
    // 一折左栏它又弹回 250 —— 用户看到的就是「详情跑到分割线左边」（2026-11-29）。
    // 现在的顺序：详情先定死 → 左栏吃剩下的 → 中区保 `CENTER_MIN`（不够就继续压左栏）。
    let mut detail_w = if show_detail {
        detail
            .clamp(246., 420.)
            .min((available - CENTER_MIN).max(DETAIL_MIN))
            .min(available)
    } else {
        0.
    };
    let mut side_w = if show_tree {
        side.clamp(SIDE_MIN, 360.)
            .min((available - detail_w - CENTER_MIN).max(0.))
    } else {
        0.
    };
    let mut center = available - side_w - detail_w;
    // 1) 先压左栏（一路到 0）—— 左栏是「导航」，被压掉可以再点开关叫回来。
    if center < CENTER_MIN {
        let need = (CENTER_MIN - center).min(side_w);
        side_w -= need;
        center = available - side_w - detail_w;
    }
    // 2) 左栏见底还挤不下，才让详情栏让一点（最小 `DETAIL_MIN`）。
    //    这一步只在很窄的窗口里走到；正常宽度下详情栏的宽度和位置都不动，
    //    折叠左栏也就不会把它「挤宽」（用户 2026-11-29）。
    if center < CENTER_MIN {
        let need = (CENTER_MIN - center).min((detail_w - DETAIL_MIN).max(0.));
        detail_w -= need;
        center = available - side_w - detail_w;
    }
    // 3) 极端窄：详情栏最多占满窗口。
    if detail_w > available {
        detail_w = available.max(0.);
        center = available - side_w - detail_w;
    }
    if center < 0. {
        let need = (-center).min(side_w);
        side_w -= need;
        center = available - side_w - detail_w;
    }
    // 兜底：差额补给中区，别在右边留空白（同 `columns_anim`）。
    let mut center = center.max(0.);
    let used = side_w.max(0.) + detail_w.max(0.) + center;
    if used < available {
        center += available - used;
    }
    Columns { side: side_w.max(0.), center, detail: detail_w.max(0.) }
}
// 折叠动画不再改三栏宽度（`columns_anim` 已删）：主体几何由 `columns` 按目标状态
// 一次算好，左右两栏改画成覆盖层、只裁浮层宽度。详见 `main.rs::body`。
/// 搜索入口、四个工具与右侧滑轨共用胶囊，统计使用剩余宽度。
#[derive(Debug, Clone, Copy)]
pub struct Toolbar { pub rail: f32, pub summary: f32 }
impl Toolbar {
    pub fn new(center: f32) -> Self {
        // **固定 116**，不随窗口宽度伸缩：以前 `min(76 + (center-400)*0.15, 116)`，
        // 窗口一变宽滑轨就跟着变，用户嫌「太宽、还不是固定大小」（2026-11-29）。
        // 行程 = 116 - 32 = 84，和圆点渲染公式一致，拖动全程线性、跟手。
        let rail = 116.;
        let summary = (center - 16. - 58. - 12. - (rail + 143.)).max(0.);
        Self { rail, summary }
    }
}
/// 卡片模式下，一个子文件夹卡片的**目标**短边 —— 跟缩略图滑轨线性走。
///
/// 滑轨 100~260 映射到这里 118~232（文件夹段比内容卡收一点，导航不该喧宾夺主），
/// 再由 `folder_card_grid` 定列数、按列反算实际边长把整行铺满。
/// 以前两个极端做法都不对：固定一排三个 → 宽窗口右边空一块；不跟滑轨 → 滑轨失效。
pub fn folder_card_edge(card: f32) -> f32 {
    let k = ((card.clamp(100., 260.) - 100.) / 160.).clamp(0., 1.);
    118. + k * 114.
}

/// 子文件夹卡片段：**边长固定**，只按宽度决定一行放几个。
///
/// 以前是「按列反算边长、把一行铺满」，行尾确实不留缝，但代价是**卡片大小随宽度变**：
/// 折叠左栏时内容区变宽，卡片就被拉大；再展开又缩回去 —— 用户 2026-11-29：
/// 「子文件大小是不变的，所以你这放大再缩小就不合理」。
/// 现在边长只由滑轨（`folder_card_edge`）决定，宽度只影响列数，行尾的余量留给右边界。
pub fn folder_card_grid(width: f32, card: f32) -> (usize, f32) {
    let width = width.max(1.);
    let edge = folder_card_edge(card);
    let columns = columns_for(width, edge);
    (columns, edge)
}

/// 紧凑子文件夹条的尺寸：走**布局面板里那条独立滑轨**（`Settings::folder_card`），
/// 不再跟工具栏的缩略图滑轨（用户 2026-11-20：子文件夹的缩放不要按整体的滑轨来）。
/// 返回（行高, 图标边长, 字号）。滑轨最左（100）就是原来的 30 / 20 / 16，
/// 往右同步放大，最大 64 / 40 / 28；段高预留用同一个函数，两处不会打架。
pub fn compact_folder_metrics(card: f32) -> (f32, f32, f32) {
    let k = (card / 100.).clamp(1., 2.6);
    ((30. * k).min(64.), (20. * k).min(40.), (16. * k).min(28.))
}

/// 紧凑条流式排布时相邻两条的水平缝。条与条本身只有图标宽窄，缝大了就散了。
pub const CHIP_GAP: f32 = 10.;

/// 一条紧凑条的宽度估算（像素）：左内边 8 + 图标 + 图标与文字的缝 6 + 文字 + 右内边 8。
///
/// 真正的排布交给 `flex-wrap` 自己量，这个估算只用来**数行数**（内容区虚拟化的
/// 偏移要扣掉整个段高）。全角字按 1 个字宽、半角按 0.56 字宽，跟这张字体基本对得上；
/// 估偏一行（26px）对虚拟化窗口（上下各留 400）没有影响。
pub fn compact_chip_width(name: &str, icon: f32, font: f32) -> f32 {
    let mut width = icon + 16. + 6.;
    for ch in name.chars() {
        width += if (ch as u32) < 0x2e80 { font * 0.56 } else { font };
    }
    width
}

/// 按 `flex-wrap` 的规则数一下这些条会占几行（只用宽度、不识字）。
pub fn compact_flow_rows(widths: &[f32], inner: f32, gap: f32) -> usize {
    let inner = inner.max(1.);
    let (mut rows, mut x) = (0usize, 0.0f32);
    for &raw in widths {
        let width = raw.min(inner);
        if rows == 0 || x + gap + width > inner {
            rows += 1;
            x = width;
        } else {
            x += gap + width;
        }
    }
    rows
}

/// 搜索浮层以整个主窗口为中轴，左右至少留 20 逻辑像素。
pub fn search_panel(client: f32) -> (f32, f32) {
    let width = (client - 40.).clamp(0., 680.);
    ((client - width).max(0.) / 2., width)
}

#[derive(Debug, Clone, Copy)]
pub struct Grid {pub columns:usize,pub height:f32}
impl Grid {
    pub fn new(width:f32,preferred:f32,list:bool)->Self {let width=width.max(1.);let gap=GRID_GAP;let columns=if list{1}else{columns_for(width,preferred)};let cell=(width-gap*(columns-1) as f32)/columns as f32;Self{columns,height:if list{(preferred*0.34).clamp(36.,120.)}else{cell/1.215+50.}}}
}
/// 网格里卡片之间的缝（与 egui 版一致）。
pub const GRID_GAP: f32 = 12.;
/// 卡片下方文件名 + 信息两行，**含卡片上下内边距与两条缝**的高度。
/// 卡片内部：p(4) 上下 8 + gap 6 + 文件名 18 + gap 6 + 说明 14 = 52。
/// 别写 46（漏掉文件名和说明之间那条 6 的缝）—— 那样图坑会多占 6px，
/// 说明行被卡片的 `overflow_hidden` 切掉半行（用户：「他把分辨率大小裁切了」）。
pub const CAPTION: f32 = 52.;

/// 卡片下方文字区该留多高（名称 / 尺寸·大小 各自可关）。
///
/// 必须和 `card()` 里的真实排版对上：卡片 padding 上下各 4、子项 gap 6、
/// 名称行 18、说明行 14 —— 少算 6~8px 就会让图坑比可用高度高，
/// 卡片 `overflow_hidden` 会把图裁掉一条（用户 2026-11-20：「关闭名称就被裁剪了」）。
///   两行都有 = 8 + 6 + 18 + 6 + 14 = 52
///   只有名称 = 8 + 6 + 18 = 32
///   只有说明 = 8 + 6 + 14 = 28
///   全关     = 8（只剩卡片自己的上下内边距）
pub fn caption_height(name: bool, meta: bool) -> f32 {
    match (name, meta) {
        (true, true) => CAPTION,
        (true, false) => 32.,
        (false, true) => 28.,
        (false, false) => 8.,
    }
}

/// 一张卡片在内容区里的位置与尺寸（逻辑像素）。
#[derive(Clone, Copy, Debug, Default)]
pub struct Cell { pub x: f32, pub y: f32, pub w: f32, pub h: f32 }

/// 一次排版的结果：每张卡的位置（与输入同序）与内容总高度。
#[derive(Clone)]
pub struct Plan { pub cells: Vec<Cell>, pub height: f32 }

/// 极端细长的图限制在 1:4 ~ 4:1，否则一张竖长图能占满一整屏。
pub fn clamp_aspect(aspect: f32) -> f32 {
    if aspect.is_finite() && aspect > 0. { aspect.clamp(0.25, 4.) } else { 1. }
}

/// 卡片宽高比：**源像素尺寸 > 缩略图自身比例 > 兜底值**。
///
/// 第二档是给 `.max` 这类「探不到源尺寸、缩略图由 Windows 外壳提供」的格式加的：
/// 外壳可能给 480×270（16:9）这样的宽图，而以前拿不到尺寸就一律按 1:1 方卡排，
/// 方卡里 `Contain` 一张宽图，上下自然各空一条（用户 2026-12-03：
/// 「.max 的大小应该是缩略图的大小，而不是上下有空隙」）。
///
/// `fallback` 由调用方按媒体类型给（视频 16:9、音频 2:1、其它 1:1）。
pub fn card_aspect(dims: Option<(u32, u32)>, thumb_aspect: Option<f32>, fallback: f32) -> f32 {
    if let Some((w, h)) = dims {
        if w > 0 && h > 0 {
            return clamp_aspect(w as f32 / h as f32);
        }
    }
    if let Some(aspect) = thumb_aspect {
        if aspect.is_finite() && aspect > 0.0 {
            return clamp_aspect(aspect);
        }
    }
    fallback
}

/// 一行能放几列（和 egui `columns_for` 同一套公式）。
pub fn columns_for(width: f32, tile: f32) -> usize {
    // 上限不再卡 260：工具栏滑轨拉到底要能「一排只有一个文件」（用户 2026-11-29）。
    let tile = tile.max(100.);
    if tile * 2. >= width { return 1; }
    (((width + GRID_GAP) / (tile + GRID_GAP)).floor() as usize).max(1)
}

impl Plan {
    /// 瀑布流：列宽一致，**每张卡按自己的宽高比定高**，放进当前最矮的那一列。
    /// 用户要的就是这个 —— 16:9 的视频和竖版长图不该被塞进同一种方框。
    pub fn masonry(aspects: &[f32], width: f32, tile: f32, caption: f32) -> Self {
        let width = width.max(1.);
        let columns = columns_for(width, tile);
        let column_width = ((width - GRID_GAP * (columns as f32 - 1.)) / columns as f32).max(1.);
        // 图坑左右各内缩 4。
        let inner = (column_width - 8.).max(1.);
        let mut heights = vec![0f32; columns];
        let mut cells = Vec::with_capacity(aspects.len());
        for aspect in aspects {
            let (column, top) = heights
                .iter()
                .copied()
                .enumerate()
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap_or((0, 0.));
            let image = (inner / clamp_aspect(*aspect)).round().max(24.);
            let x = column as f32 * (column_width + GRID_GAP);
            cells.push(Cell { x, y: top, w: column_width, h: image + caption });
            heights[column] = top + image + caption + GRID_GAP;
        }
        Self { height: heights.into_iter().fold(0., f32::max), cells }
    }
    /// 网格：列宽一致、行首对齐，**每张卡按自己的宽高比定高**。
    ///
    /// 以前这里把所有卡强制成 `cw / 1.215` 的等高格子，图片只能 `Contain`
    /// 留白或 `Cover` 裁切；`.cube` 的 3:2 参考图因此要么角标落在空白里，
    /// 要么被裁成方形。现在同一行的卡片顶部对齐，下一行从该行最高卡片后面
    /// 开始，既保留网格的列秩序，也让卡片边界始终等于图片边界。
    pub fn grid(aspects: &[f32], width: f32, tile: f32, caption: f32) -> Self {
        let width = width.max(1.);
        let columns = columns_for(width, tile);
        let cw = ((width - GRID_GAP * (columns as f32 - 1.)) / columns as f32).max(1.);
        let inner = (cw - 8.).max(1.);
        let mut cells = Vec::with_capacity(aspects.len());
        let mut y = 0.;
        for row in aspects.chunks(columns) {
            let mut row_h: f32 = 0.;
            for (slot, aspect) in row.iter().enumerate() {
                let h = (inner / clamp_aspect(*aspect)).round().max(24.) + caption;
                cells.push(Cell {
                    x: slot as f32 * (cw + GRID_GAP),
                    y,
                    w: cw,
                    h,
                });
                row_h = row_h.max(h);
            }
            y += row_h + GRID_GAP;
        }
        let height = if cells.is_empty() { 0. } else { y - GRID_GAP };
        Self { cells, height }
    }

    /// 平铺：**行内等高、宽度按比例摊开**，每行凑满整宽（justified）。
    /// 和瀑布流不同，这里不追求每张保持原始宽高比，而是让一行的右边缘对齐。
    pub fn justified(aspects: &[f32], width: f32, target_h: f32, caption: f32) -> Self {
        let width = width.max(1.);
        // 不设 320 的天花板：滑轨拉到底要能「一排只有一个文件」（用户 2026-11-29）。
        // 行高目标直接吃卡片尺寸，一行塞不下第二张时自然就是一列。
        let target = target_h.max(80.);
        let mut cells = Vec::with_capacity(aspects.len());
        let mut row: Vec<f32> = Vec::new();
        let mut acc = 0f32;
        let mut y = 0f32;
        // 一行累计宽度（按目标行高折算）达到容器宽就收行。
        let mut flush = |row: &mut Vec<f32>, acc: &mut f32, y: &mut f32, cells: &mut Vec<Cell>| {
            if row.is_empty() {
                return;
            }
            let gaps = GRID_GAP * (row.len() as f32 - 1.);
            let h = ((width - gaps) / *acc).max(1.);
            let mut x = 0f32;
            for aspect in row.iter() {
                let w = (aspect * h).max(1.);
                cells.push(Cell { x, y: *y, w, h: h + caption });
                x += w + GRID_GAP;
            }
            *y += h + caption + GRID_GAP;
            row.clear();
            *acc = 0.;
        };
        for aspect in aspects {
            let a = clamp_aspect(*aspect);
            row.push(a);
            acc += a;
            if acc * target >= width {
                flush(&mut row, &mut acc, &mut y, &mut cells);
            }
        }
        flush(&mut row, &mut acc, &mut y, &mut cells);
        let height = cells.iter().map(|c| c.y + c.h).fold(0f32, f32::max);
        Self { cells, height }
    }

    /// 列表：单列、固定行高。
    pub fn list(count: usize, width: f32, row: f32) -> Self {
        let cells = (0..count)
            .map(|index| Cell { x: 0., y: index as f32 * row, w: width.max(1.), h: row })
            .collect();
        Self { height: count as f32 * row, cells }
    }
}

#[cfg(test)]mod tests {use super::*;
#[test]fn panels_never_exceed_client(){for w in [0.,640.,800.,CLIENT_MIN,960.,1360.,1920.,2560.]{for side in [180.,246.,360.]{for detail in [246.,250.,420.]{for (t,d) in [(true,true),(true,false),(false,true),(false,false)]{let c=columns(w,side,detail,t,d);assert!((c.side+c.center+c.detail-w.max(0.)).abs()<0.01);assert!(c.center>=0.);assert!(c.side>=0.&&c.detail>=0.);if w>=CLIENT_MIN+SIDE_MIN&&t{assert!(c.side>=0.);}if w>=CLIENT_MIN+SIDE_MIN&&d{assert!(c.detail>=DETAIL_MIN-0.5);}}}}}}
/// 折叠左栏**不能改变详情栏的宽度**（用户 2026-11-29：「右边详情应该固定不动」）。
///
/// 这条比「中区保底」更优先：详情栏是用户拖出来的独立一栏，不该被别人的开关带着变。
#[test]
fn detail_does_not_move_when_sidebar_folds() {
    for w in [600., 700., 800., 960., 1200., 1360., 1920., 2560.] {
        for detail in [246., 250., 300., 420.] {
            let open = columns(w, 246., detail, true, true);
            let folded = columns(w, 246., detail, false, true);
            assert!(
                (open.detail - folded.detail).abs() < 0.01,
                "{w}/{detail}: 折左栏后详情栏宽度 {} → {}",
                open.detail,
                folded.detail
            );
            assert!((open.side + open.center + open.detail - w).abs() < 0.01);
            assert!((folded.side + folded.center + folded.detail - w).abs() < 0.01);
        }
    }
}
/// 窄窗口：左栏先被压掉，中区保住 CENTER_MIN（用户 2026-11-22 要能缩到很窄）。
#[test]fn narrow_window_squeezes_sidebar_before_center(){
    let c = columns(CLIENT_MIN, 246., 246., true, true);
    assert!((c.side + c.center + c.detail - CLIENT_MIN).abs() < 0.01);
    assert!(c.center >= CENTER_MIN - 0.01, "中区不能被压到 {} 以下，实际 {}", CENTER_MIN, c.center);
    assert!(c.side < 1., "极窄窗口里左栏应让位，实际 {}", c.side);
    assert!((c.detail - DETAIL_MIN).abs() < 0.01);
    // 拖宽一档：**详情栏保持一致**（它不该跟着别的开关变），左栏按空间让位。
    let wide = columns(CLIENT_MIN + 246., 246., 246., true, true);
    assert!(
        (wide.detail - 246.).abs() < 0.01,
        "详情栏被压了：{}",
        wide.detail
    );
    assert!(wide.side >= SIDE_MIN - 0.5, "左栏最多让到 SIDE_MIN，实际 {}", wide.side);
    assert!(wide.center >= CENTER_MIN - 0.01);
}
#[test]fn toolbar_preserves_search_tools_and_right_rail(){for width in [CENTER_MIN,480.,600.,800.,1200.]{let t=Toolbar::new(width);assert!(t.rail>=76.);let total=16.+58.+12.+t.rail+143.+t.summary;assert!((total-width).abs()<0.01,"{width}: {total}");}}
#[test]fn compact_folder_rows_follow_the_size_rail(){assert_eq!(compact_folder_metrics(100.),(30.,20.,16.));let (h,i,f)=compact_folder_metrics(260.);assert!(h>30.&&i>20.&&f>16.,"紧凑子文件夹条也要跟滑轨变大");assert!(compact_folder_metrics(400.).0<=64.);}
#[test]fn compact_chips_wrap_by_width_not_by_count(){
    // 一排几条由宽度决定，不写死三个（用户 2026-11-20：要紧凑，没规定一排必须三个）。
    let same = |n: usize| vec![190.0f32; n];
    assert_eq!(compact_flow_rows(&same(8), 600., CHIP_GAP), 3); // 190*3+10*2=590 ≤ 600
    assert_eq!(compact_flow_rows(&same(8), 400., CHIP_GAP), 4); // 只能放两个
    assert_eq!(compact_flow_rows(&same(1), 600., CHIP_GAP), 1);
    assert_eq!(compact_flow_rows(&[], 600., CHIP_GAP), 0);
    // 比整行还宽的名字自己占一行，不会把后面挤掉
    assert_eq!(compact_flow_rows(&[900., 100., 100.], 600., CHIP_GAP), 2);
    // 估算宽度：全角字比半角宽，且宽度随字号放大
    assert!(compact_chip_width("中文", 20., 16.) > compact_chip_width("ab", 20., 16.));
    assert!(compact_chip_width("中文", 32., 24.) > compact_chip_width("中文", 20., 16.));
}
#[test]fn folder_cards_keep_their_size(){for w in [1.,200.,420.,700.,880.,1055.,1600.]{for card in [100.,150.,200.,260.]{let (n,cell)=folder_card_grid(w,card);assert!(n>=1);assert!(cell>0.);assert!((cell-folder_card_edge(card)).abs()<0.01,"{w}/{card} 边长不该随宽度变");if w>=cell { assert!(cell*n as f32+GRID_GAP*(n as f32-1.)<=w+0.01,"放不下"); }}}
    // 宽窗口要多列：固定三列会在右边留一大块空地（用户 2026-11-20）。
    assert!(folder_card_grid(1055.,150.).0>=5);assert!(folder_card_grid(400.,150.).0>=2);}
#[test]fn folder_cards_follow_the_size_rail(){let (small,_)=folder_card_grid(1055.,100.);let (big,cell_big)=folder_card_grid(1055.,260.);assert!(big<small,"滑轨变大 → 每行变少");assert!(cell_big>folder_card_edge(100.)*1.2,"滑轨变大 → 每格变大");assert!((folder_card_edge(100.)-118.).abs()<0.01&&(folder_card_edge(260.)-232.).abs()<0.01);}
#[test]fn search_overlay_is_centered_and_bounded(){for client in [0.,32.,CENTER_MIN,CLIENT_MIN,1360.,1920.]{let (left,width)=search_panel(client);assert!(left>=0.&&width>=0.&&left+width<=client);assert!((left+width/2.-client/2.).abs()<0.01);if client>=40.{assert!(left>=20.);}}}
#[test]fn hidden_panels_give_their_space_to_center(){let full=columns(1360.,246.,250.,true,true);let no_detail=columns(1360.,246.,250.,true,false);assert!(no_detail.center>full.center+200.);let none=columns(1360.,246.,250.,false,false);assert!(none.center>1300.);}
#[test]fn cards_fit_and_share_hit_geometry(){for w in [1.,100.,239.,480.,850.,1400.]{for preferred in [100.,150.,260.]{let g=Grid::new(w,preferred,false);assert!(g.columns>=1);assert!(g.height>0.);}}}
#[test]fn list_has_single_column(){let g=Grid::new(800.,150.,true);assert_eq!(g.columns,1);
    // 列表行高跟着工具栏滑轨走（用户 2026-11-29）：150 * 0.34 = 51。
    assert!((g.height-51.).abs()<0.01, "row {}", g.height);}
}

#[cfg(test)]
mod plan_tests {
    use super::*;
    #[core::prelude::v1::test]
    fn masonry_keeps_each_source_aspect() {
        // 两列、三种比例：高度必须跟着比例走，不能是等高方格。
        let plan = Plan::masonry(&[2.0, 1.0, 0.5], 424.0, 200.0, CAPTION);
        assert_eq!(plan.cells.len(), 3);
        for (cell, aspect) in plan.cells.iter().zip([2.0f32, 1.0, 0.5]) {
            let image = cell.h - CAPTION;
            let ratio = (cell.w - 8.) / image;
            assert!((ratio - aspect).abs() < 0.05, "期望 {aspect}，实际 {ratio}");
        }
        // 第一张 2:1 最矮；第二张进第二列；第三张 0.5 很高，回到最矮的第一列。
        assert!(plan.cells[1].x > plan.cells[0].x, "第二张应进第二列");
        assert!((plan.cells[2].x - plan.cells[0].x).abs() < 0.01, "第三张回到第一列");
    }
    #[core::prelude::v1::test]
    fn masonry_fills_the_shortest_column() {
        let plan = Plan::masonry(&[0.25, 1.0, 1.0], 424.0, 200.0, CAPTION);
        assert_eq!(plan.cells[0].x, 0.);
        assert_eq!(plan.cells[1].x, plan.cells[2].x);
        assert!(plan.cells[2].y > plan.cells[1].y);
    }
    #[core::prelude::v1::test]
    fn justified_fills_each_row_to_the_width() {
        let plan = Plan::justified(&[1.0; 6], 424.0, 140.0, CAPTION);
        assert_eq!(plan.cells.len(), 6);
        // 同一行内的卡片高度一致、顶部对齐。
        for pair in plan.cells.windows(2) {
            if (pair[0].y - pair[1].y).abs() < 0.01 {
                assert!((pair[0].h - pair[1].h).abs() < 0.01);
            }
        }
        for cell in &plan.cells {
            assert!(cell.x + cell.w <= 424.0 + GRID_GAP + 0.5, "越界：{cell:?}");
        }
    }
    #[core::prelude::v1::test]
    fn grid_keeps_each_source_aspect() {
        let aspects = [2.0, 1.0, 0.5, 1.5];
        let plan = Plan::grid(&aspects, 424.0, 200.0, CAPTION);
        assert_eq!(plan.cells.len(), aspects.len());
        for (cell, aspect) in plan.cells.iter().zip(aspects) {
            let image_h = cell.h - CAPTION;
            let actual = (cell.w - 8.) / image_h;
            assert!((actual - aspect).abs() < 0.03, "期望 {aspect}，实际 {actual}");
        }
        // 同一行顶部对齐；下一行从该行最高卡片之后开始，不重叠。
        assert!((plan.cells[0].y - plan.cells[1].y).abs() < 0.01);
        let first_row_bottom = plan.cells[0].y + plan.cells[0].h.max(plan.cells[1].h);
        assert!((plan.cells[2].y - first_row_bottom - GRID_GAP).abs() < 0.01);
    }
    #[core::prelude::v1::test]
    fn grid_same_aspect_cells_share_one_size() {
        let plan = Plan::grid(&[1.215; 7], 424.0, 200.0, CAPTION);
        assert_eq!(plan.cells.len(), 7);
        let first = plan.cells[0];
        for cell in &plan.cells {
            assert!((cell.w - first.w).abs() < 0.01 && (cell.h - first.h).abs() < 0.01);
        }
        assert!(plan.height > 0.);
    }
    #[core::prelude::v1::test]
    fn grid_cells_span_the_width() {
        // 网格必须正好铺满可用宽度（左边缘 0、末列右边缘 = width）。
        // 这条不变量原来靠 `Grid::width`/`Grid::x` 断言，那两个成员删掉后
        // 改为直接在 `Plan::grid` 上验，口径一致。
        for width in [1., 100., 239., 480., 850., 1400.] {
            for tile in [100., 150., 260.] {
                let plan = Plan::grid(&[1.0; 64], width, tile, CAPTION);
                let right = plan.cells.iter().map(|cell| cell.x + cell.w).fold(0.0f32, f32::max);
                assert!((right - width).abs() <= 0.5, "宽度 {width} / 卡片 {tile}：右边缘 {right}");
                for cell in &plan.cells {
                    assert!(cell.x >= 0. && cell.w > 0.);
                }
            }
        }
    }
    #[core::prelude::v1::test]
    fn list_rows_match_the_count() {
        // 列表模式一行一项，总高度 = 项数 × 行高（原来断言在 `Grid::rows` 上）。
        let plan = Plan::list(101, 800.0, 44.0);
        assert_eq!(plan.cells.len(), 101);
        assert_eq!(plan.height, 101.0 * 44.0);
        for cell in &plan.cells {
            assert_eq!(cell.x, 0.0);
            assert_eq!(cell.w, 800.0);
            assert_eq!(cell.h, 44.0);
        }
    }
    #[core::prelude::v1::test]
    fn plan_stays_inside_the_width() {
        for width in [1., 150., 424., 900., 1600.] {
            let plan = Plan::masonry(&[3.0, 0.3, 1.0, 1.0, 4.0], width, 180.0, CAPTION);
            for cell in &plan.cells {
                assert!(cell.x + cell.w <= width + 0.5, "越界：{cell:?} / {width}");
            }
        }
    }
}

#[cfg(test)]
mod card_aspect_tests {
    use super::*;

    #[test]
    fn source_dimensions_win_over_thumbnail() {
        // 4:3 的源图 → 卡片按 4:3，不理会缩略图缓存的比例。
        let aspect = card_aspect(Some((800, 600)), Some(16.0 / 9.0), 1.0);
        assert!((aspect - 4.0 / 3.0).abs() < 0.01, "得到 {aspect}");
    }

    #[test]
    fn thumbnail_aspect_is_used_when_source_size_is_unknown() {
        // `.max` 这类：没有源尺寸时按外壳缩略图的 16:9 排，而不是方卡（方卡会上下留空）。
        let aspect = card_aspect(None, Some(480.0 / 270.0), 1.0);
        assert!((aspect - 16.0 / 9.0).abs() < 0.01, "得到 {aspect}");
    }

    #[test]
    fn fallback_is_used_when_nothing_is_known() {
        assert!((card_aspect(None, None, 16.0 / 9.0) - 16.0 / 9.0).abs() < 0.01);
        assert_eq!(card_aspect(None, None, 1.0), 1.0);
    }

    #[test]
    fn degenerate_values_fall_back_instead_of_collapsing() {
        // 0 高 / NaN / 负数都不许把卡片排成 0 高。
        assert_eq!(card_aspect(Some((100, 0)), None, 1.0), 1.0);
        assert_eq!(card_aspect(None, Some(f32::NAN), 1.0), 1.0);
        assert_eq!(card_aspect(None, Some(-2.0), 1.0), 1.0);
        // 极端细长按 1:4 ~ 4:1 夹住。
        assert!((card_aspect(None, Some(50.0), 1.0) - 4.0).abs() < 0.01);
        assert!((card_aspect(None, Some(0.01), 1.0) - 0.25).abs() < 0.01);
    }
}

/// 排版结果缓存：输入完全一致时直接复用上一帧的结果。
///
/// 排版是纯函数 —— 同样的（模式、宽高比序列、宽度、卡片尺寸、文字区高度、行高）
/// 一定得到同样的格子 —— 而内容区每帧都要把整页重排一遍（几千项的大目录就是每帧
/// 几毫秒）。缓存键就是排版的**全部输入**并且逐项精确比较（不靠哈希），所以命中
/// 必然等价，不存在「忘了作废导致排错」这类问题。
pub struct PlanCache {
    slots: Vec<PlanSlot>,
}

struct PlanSlot {
    mode: u8,
    width: u32,
    tile: u32,
    caption: u32,
    list_height: u32,
    aspects: Vec<f32>,
    plan: Plan,
}

/// 同时最多记两套：回收站页分「文件夹 / 收藏夹」两段，各自一份排版。
const PLAN_CACHE_SLOTS: usize = 2;

impl Default for PlanCache {
    fn default() -> Self { Self { slots: Vec::new() } }
}

impl PlanCache {
    pub fn new() -> Self { Self::default() }

    /// 命中就返回缓存的排版（克隆一份，调用方不用和缓存字段借用打架）；
    /// 未命中才调用 `build` 真排一次。
    pub fn get_or_build(
        &mut self,
        mode: u8,
        aspects: &[f32],
        width: f32,
        tile: f32,
        caption: f32,
        list_height: f32,
        build: impl FnOnce() -> Plan,
    ) -> Plan {
        let key = (
            mode,
            width.to_bits(),
            tile.to_bits(),
            caption.to_bits(),
            list_height.to_bits(),
        );
        if let Some(slot) = self.slots.iter().find(|slot| {
            (slot.mode, slot.width, slot.tile, slot.caption, slot.list_height) == key
                && slot.aspects.as_slice() == aspects
        }) {
            return slot.plan.clone();
        }
        let plan = build();
        if self.slots.len() >= PLAN_CACHE_SLOTS { self.slots.remove(0); }
        self.slots.push(PlanSlot {
            mode,
            width: key.1,
            tile: key.2,
            caption: key.3,
            list_height: key.4,
            aspects: aspects.to_vec(),
            plan: plan.clone(),
        });
        plan
    }

}

#[cfg(test)]
mod plan_cache_tests {
    use super::*;

    /// 输入没变就不能重排；任何一个输入变了都必须重排。
    #[test]
    fn reuses_only_when_every_input_matches() {
        let aspects = [1.0f32, 0.5, 2.0, 1.5];
        let mut cache = PlanCache::new();
        let mut builds = 0;
        let mut run = |cache: &mut PlanCache, mode: u8, aspects: &[f32], width: f32, builds: &mut i32| {
            cache.get_or_build(mode, aspects, width, 150., 52., 40., || {
                *builds += 1;
                match mode {
                    2 => Plan::grid(aspects, width, 150., 52.),
                    _ => Plan::masonry(aspects, width, 150., 52.),
                }
            })
        };
        let first = run(&mut cache, 0, &aspects, 800., &mut builds);
        assert_eq!(builds, 1);
        let second = run(&mut cache, 0, &aspects, 800., &mut builds);
        assert_eq!(builds, 1, "输入完全一致时不该重排");
        assert_eq!(first.height, second.height);
        assert_eq!(first.cells.len(), second.cells.len());
        for (a, b) in first.cells.iter().zip(second.cells.iter()) {
            assert_eq!((a.x, a.y, a.w, a.h), (b.x, b.y, b.w, b.h));
        }
        // 宽度 / 宽高比 / 模式 任一变化都要重排。
        run(&mut cache, 0, &aspects, 801., &mut builds);
        assert_eq!(builds, 2, "宽度变了必须重排");
        run(&mut cache, 0, &[1.0, 0.5, 2.0, 1.6], 800., &mut builds);
        assert_eq!(builds, 3, "宽高比变了必须重排");
        run(&mut cache, 2, &aspects, 800., &mut builds);
        assert_eq!(builds, 4, "排版模式变了必须重排");
    }

    /// 回收站那两段要各占一个槽位，不能互相挤掉。
    #[test]
    fn keeps_two_plans_at_once() {
        let a = [1.0f32, 1.0];
        let b = [2.0f32, 0.5];
        let mut cache = PlanCache::new();
        let mut builds = 0;
        let mut run = |cache: &mut PlanCache, aspects: &[f32], builds: &mut i32| {
            cache.get_or_build(0, aspects, 800., 150., 52., 40., || {
                *builds += 1;
                Plan::masonry(aspects, 800., 150., 52.)
            })
        };
        run(&mut cache, &a, &mut builds);
        run(&mut cache, &b, &mut builds);
        assert_eq!(builds, 2);
        run(&mut cache, &a, &mut builds);
        run(&mut cache, &b, &mut builds);
        assert_eq!(builds, 2, "两段各自命中，不该互相挤掉");
        // 第三套输入进来时最老的那套被挤掉，再问它就必须重排。
        let c = [1.8f32, 0.7];
        run(&mut cache, &c, &mut builds);
        assert_eq!(builds, 3);
        run(&mut cache, &a, &mut builds);
        assert_eq!(builds, 4, "被挤掉的那套必须重排");
    }
}