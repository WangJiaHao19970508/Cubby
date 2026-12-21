//! GPUI 配色与尺寸，基础值继承 egui；2026-11-15 分栏与搜索按 GPUI 新要求独立调整。

/// 标题带整高（标签 32 贴底，上面留 6）。
pub const TITLE_H: f32 = 38.0;
/// 标签块高度。
pub const TAB_H: f32 = 32.0;
/// 标签最大宽度。
pub const TAB_W: f32 = 135.0;
/// 激活标签上两角圆角（和 egui 的 TAB_R 一致，比卡片圆角小）。
pub const TAB_R: f32 = 6.0;
/// 拖标签换位的边界余量（单位：格）。正好卡在 0.5 格边界上时，
/// 亚像素抖动会让相邻两格来回翻 —— 多要一点余量才换，就不抖了。
pub const TAB_DRAG_HYST: f32 = 0.06;
/// 标签底部「喇叭脚」的张开量（egui TAB_FOOT = 4）。
pub const TAB_FOOT: f32 = 4.0;
/// 连续分栏无间隙，标题标签与中间栏同起点。
pub const GAP: f32 = 0.0;
/// 窗口四周留白。
pub const PAD: f32 = 8.0;
/// 左栏左右留白。
pub const SIDE_PAD_L: f32 = 16.0;
pub const SIDE_PAD_R: f32 = 8.0;
/// 左栏行高与底色圆角。
pub const SIDE_ROW_H: f32 = 28.0;
pub const SIDE_ROW_R: f32 = 7.0;
/// 行与行之间留的缝：两块圆角高亮挨在一起会「粘成一条」，用户 2026-11-21：
/// 「每行稍微拉开一点距离，让两个圆角矩形不要挤在一起」。
pub const SIDE_ROW_GAP: f32 = 3.0;
/// 回收站分段标题的高度（文件夹 / 文件两段各一行小字）。
pub const TRASH_HEAD_H: f32 = 26.0;
/// 回收站两段之间的额外留白。
pub const TRASH_SECTION_GAP: f32 = 10.0;
/// 卡片圆角。
pub const CARD_R: f32 = 10.0;
/// 导航行高度。
pub const NAV_H: f32 = 40.0;
/// 「详情」标题行高度。
pub const DETAIL_LABEL_H: f32 = 26.0;
/// 搜索框固定尺寸。
pub const SEARCH_H: f32 = 30.0;
pub const SEARCH_R: f32 = 15.0;
/// 三个面板/置顶按钮、四段间隔、分隔线与原生窗口三键。
pub const TITLE_TOOLS_W: f32 = 4. * 26. + 5. * 6. + 5. + 3. * CTRL_W;
/// 工具胶囊里每个图标格宽度。
pub const TOOL_SEG_W: f32 = 26.0;
/// 标题带右侧窗口按钮宽度。
pub const CTRL_W: f32 = 46.0;

#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: u32,
    pub card: u32,
    pub text: u32,
    pub weak: u32,
    pub line: u32,
    pub widget: u32,
    pub hover: u32,
    pub active: u32,
    pub well: u32,
    pub folder_well: u32,
    /// 调色板角色槽，两套主题对称定义。
    #[allow(dead_code)]
    pub select: u32,
    pub accent: u32,
    pub danger: u32,
    /// 调色板角色槽，两套主题对称定义。
    #[allow(dead_code)]
    pub ok: u32,
    pub search_well: u32,
    pub inset: u32,
}

static PAPER_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
impl Palette {
    pub fn set_paper(value:bool) {
        PAPER_ACTIVE.store(value,std::sync::atomic::Ordering::Relaxed);
    }
    pub const DARK: Palette = Palette {
        bg: 0x232323,
        card: 0x141414,
        text: 0xd5d8da,
        weak: 0x8b9299,
        line: 0x2e3238,
        widget: 0x2a2e33,
        hover: 0x33383e,
        active: 0x2f353c,
        well: 0x1b1e21,
        folder_well: 0x262a2e,
        select: 0x2c3d52,
        accent: 0x4a9eff,
        danger: 0xd06e6e,
        ok: 0x8cc896,
        search_well: 0x2a2a2a,
        inset: 0x1e1e1e,
    };
    pub const LIGHT: Palette = Palette {
        bg: 0xecedef,
        card: 0xffffff,
        text: 0x222529,
        weak: 0x6e7379,
        line: 0xe2e4e7,
        widget: 0xffffff,
        hover: 0xe6e8eb,
        active: 0xdde0e4,
        well: 0xf2f3f5,
        folder_well: 0xf5f6f8,
        select: 0xdfe9f8,
        accent: 0x1f6feb,
        danger: 0xb32a22,
        ok: 0x1a7f4b,
        search_well: 0xf7f8fa,
        inset: 0xe3e5e8,
    };
    pub const PAPER: Palette = Palette {
        bg: 0xf6edcf, card: 0xfffae8, text: 0x3b3426, weak: 0x756649,
        line: 0xdcd0aa, widget: 0xfff9e4, hover: 0xefe3bd, active: 0xe9d9a6,
        well: 0xf9f1d7, folder_well: 0xfff6db, select: 0xe9dec3, accent: 0x336994,
        danger: 0xad3926, ok: 0x38704b, search_well: 0xfff8df, inset: 0xe5d8af,
    };
    pub fn of(dark: bool) -> Palette {
        if !dark && PAPER_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) { return Self::PAPER; }
        if dark { Palette::DARK } else { Palette::LIGHT }
    }
    /// 图标默认墨色（深色纯白，浅色深墨）。
    pub fn icon(self) -> u32 {
        if self.text == Self::PAPER.text { self.text } else if self.text == Palette::LIGHT.text { 0x2a2d31 } else { 0xffffff }
    }
}
