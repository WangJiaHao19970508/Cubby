use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{fs, path::{Path, PathBuf}, sync::{Mutex, atomic::{AtomicU64, Ordering}}, time::{SystemTime, UNIX_EPOCH}};

#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub modified: u64,
    /// 按**内容**判定的媒体类型：`.ts` 可能是 TypeScript 源码，也可能是
    /// MPEG-TS 视频，只看扩展名分不出来。列表、筛选、缩略图、查看器统一用它，
    /// 避免每个调用点各自再判一次（也避免每帧重复读文件头）。
    pub kind: serpent_core::MediaKind,
    /// 非 `None` = 这是一条折叠出来的图片序列，`path` 是首帧。
    pub sequence: Option<std::sync::Arc<crate::sequence::Sequence>>,
}
impl Entry {
    pub fn read(path: PathBuf) -> Result<Self> {
        let meta = fs::metadata(&path)?;
        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned();
        let dir = meta.is_dir();
        // 目录不嗅探内容；`.ts` 文件才需要读 768 字节文件头。
        let kind = if dir {
            serpent_core::MediaKind::Other
        } else {
            serpent_core::media::detect_media_type_for_file(&path)
        };
        Ok(Self { path, name, dir, size: meta.len(), modified: meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs()), kind, sequence: None })
    }
    pub fn is_sequence(&self) -> bool { self.sequence.is_some() }
    /// 缩略图取中间帧（动画中段比首帧更有代表性）；普通条目就是自己。
    pub fn thumb_path(&self) -> &Path {
        self.sequence.as_ref().and_then(|s| s.middle()).map(|p| p.as_path()).unwrap_or(self.path.as_path())
    }
}
/// 只判断「有没有子目录」，不读条目元数据：左栏箭头要不要画就看它。
/// 用 `file_type()`（Windows 上直接来自目录枚举结果）——找第一个目录就返回，
/// 文件夹上千个文件时也不会把整目录 stat 一遍。
pub fn has_subdir(path: &Path) -> bool {
    let Ok(items) = fs::read_dir(path) else { return false };
    for item in items.flatten() {
        let name = item.file_name();
        if name == "cubbydeletehome" || name == ".cubby-gpui-trash" {
            continue;
        }
        if item.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            return true;
        }
    }
    false
}

pub fn read_dir(path: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(path).with_context(|| format!("无法读取 {}", path.display()))? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_string_lossy();
        if name == "cubbydeletehome" || name == ".cubby-gpui-trash" || is_sidecar_name(&name) { continue; }
        // 配置目录常常就建在素材库根下；露出来就会进去浏览→生成缩略图→写回自己。
        if is_config_path(&item.path()) { continue; }
        // 写盘的临时文件不能进列表：`.cubby-tmp-…tmp` 是现在用的，
        // `…cubby-tmp.jpg` 是 0.1.12 之前留下的 0 字节残留（拿它当条目会出现
        // 一张打不开的坏图，还会顶掉原图的封面）。
        if name.starts_with(".cubby-tmp-") || (name.starts_with(".cubby-capture-") && name.ends_with(".part")) || name.contains(".cubby-tmp.") { continue; }
        if let Ok(entry) = Entry::read(item.path()) { entries.push(entry); }
    }
    sort_entries(&mut entries, SortKey::Name, false);
    Ok(entries)
}
/// 递归收集后代文件（不取消的版本）。
///
/// 生产路径一律用 [`descendant_files_while`]（要能中止），这个留着给测试与一次性
/// 统计用。
#[allow(dead_code)]
pub fn descendant_files(root: &Path) -> Vec<Entry> {
    descendant_files_while(root, || true).unwrap_or_default()
}

/// 递归收集后代文件；`keep_going()` 返回 false 时立刻放弃并返回 `None`。
///
/// 「显示子文件夹内容」在大树上要走上万个子目录，用户切到别的目录后旧任务
/// 没有理由继续 —— 靠这个回调在遍历途中收工，避免多棵树的遍历叠着跑。
pub fn descendant_files_while(root: &Path, keep_going: impl Fn() -> bool) -> Option<Vec<Entry>> {
    use std::os::windows::fs::MetadataExt;
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = pending.pop() {
        // 每 32 个目录检查一次取消：单次 `read_dir` 的开销远小于一次原子读，
        // 但也不必每个目录都读一次。
        visited += 1;
        if visited % 32 == 0 && !keep_going() {
            return None;
        }
        if fs::symlink_metadata(&dir).map_or(true, |m| m.file_attributes() & 0x400 != 0) { continue; }
        if let Ok(entries) = read_dir(&dir) {
            for entry in entries { if entry.dir { pending.push(entry.path); } else { files.push(entry); } }
        }
    }
    keep_going().then_some(files)
}
/// 把新扫到的条目并进旧列表：**同路径复用旧对象**（尺寸、序列、缓存都跟着走），
/// 新出现的用新对象，消失的自然不再出现。
///
/// 返回 `(合并结果, 新增数, 消失的路径)`。顺序以 `fresh` 为准（调用方先排好序）。
pub fn merge_entries(previous: Vec<Entry>, fresh: Vec<Entry>) -> (Vec<Entry>, usize, Vec<PathBuf>) {
    let mut pool: std::collections::HashMap<PathBuf, Entry> =
        previous.into_iter().map(|entry| (entry.path.clone(), entry)).collect();
    let mut merged = Vec::with_capacity(fresh.len());
    let mut added = 0usize;
    for entry in fresh {
        match pool.remove(&entry.path) {
            Some(old) => {
                // 序列的帧数变了就换成新的（老对象里的帧表已经过时）。
                let same = match (&old.sequence, &entry.sequence) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.files.len() == b.files.len(),
                    _ => false,
                };
                merged.push(if same { old } else { entry });
            }
            None => {
                added += 1;
                merged.push(entry);
            }
        }
    }
    let gone = pool.into_keys().collect();
    (merged, added, gone)
}

/// 排序主键。名字本身是次键，所以 `SortKey::Name` 的主键是 `None`。
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum SortPrimary {
    None,
    Size(u64),
    Modified(u64),
    Kind(&'static str),
}

fn primary_of(entry: &Entry, key: SortKey) -> SortPrimary {
    match key {
        SortKey::Name => SortPrimary::None,
        SortKey::Size => SortPrimary::Size(entry.size),
        SortKey::Modified => SortPrimary::Modified(entry.modified),
        SortKey::Kind => SortPrimary::Kind(kind_label(entry)),
    }
}

pub fn sort_entries(entries: &mut [Entry], key: SortKey, descending: bool) {
    // 比较器里**不再** `to_lowercase()`：原来每次比较都分配两个 String，10 万条目约
    // 340 万次比较 = 680 万次分配（代码注释自己承认「6.7 万条要好几秒」）。
    // `sort_by_cached_key` 每个条目只算一次键。
    //
    // 语义保持不变：目录永远在前（`descending` 不影响这一段），其余按主键 + 小写名次键，
    // `descending` 只反转主键与次键；`sort_by_cached_key` 是稳定排序，与原来的 `sort_by` 一致。
    if descending {
        entries.sort_by_cached_key(|entry| {
            (
                !entry.dir,
                std::cmp::Reverse(primary_of(entry, key)),
                std::cmp::Reverse(entry.name.to_lowercase()),
            )
        });
    } else {
        entries.sort_by_cached_key(|entry| {
            (!entry.dir, primary_of(entry, key), entry.name.to_lowercase())
        });
    }
}
/// 把保存下来的手动顺序套回列表；没记录过的条目保持原有相对顺序排在后面。
pub fn apply_manual_order(entries: &mut Vec<Entry>, order: &[String]) {
    if order.is_empty() { return; }
    let rank: std::collections::HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect();
    entries.sort_by_key(|entry| rank.get(entry.name.as_str()).copied().unwrap_or(usize::MAX));
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey { Name, Size, Modified, Kind }
impl SortKey {
    pub const ALL: [SortKey; 4] = [SortKey::Name, SortKey::Size, SortKey::Modified, SortKey::Kind];
    pub fn label(self) -> &'static str {
        match self { SortKey::Name => "名称", SortKey::Size => "大小", SortKey::Modified => "修改时间", SortKey::Kind => "类型" }
    }
}
/// 详情面板「类型」列的中文名（与 egui 版 `kind_label` 同一套口径）。
pub fn kind_label(entry: &Entry) -> &'static str {
    if entry.dir { return "文件夹"; }
    match entry.kind {
        serpent_core::media::MediaKind::Image => "图片",
        serpent_core::media::MediaKind::Video => "视频",
        serpent_core::media::MediaKind::Audio => "音频",
        serpent_core::media::MediaKind::Text => "文本",
        serpent_core::media::MediaKind::Model => "模型",
        serpent_core::media::MediaKind::Document => "文档",
        serpent_core::media::MediaKind::Font => "字体",
        serpent_core::media::MediaKind::Lut => "调色",
        serpent_core::media::MediaKind::Other => "文件",
    }
}
/// 回收站里的一条记录 → 一张卡片。
///
/// 名字用**原来的**文件名（回收站目录里那份被加了 id 前缀，直接拿来显示很难认），
/// 路径用现在待着的地方。文件已经不在磁盘上也照样给一张卡：
/// 悄悄跳过就会「导航行说 4 条、列表只看见 3 个」，剩下那条既看不见也清不掉。
pub fn trash_entries(items: &[TrashItem]) -> Vec<Entry> {
    items
        .iter()
        .map(|item| {
            let name = item
                .original
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| item.current.to_string_lossy().into_owned());
            match Entry::read(item.current.clone()) {
                Ok(mut entry) => {
                    entry.name = name;
                    entry
                }
                Err(_) => Entry {
                    path: item.current.clone(),
                    name,
                    dir: item.current.is_dir(),
                    size: 0,
                    modified: 0,
                    kind: serpent_core::media::detect_media_type_for_file(&item.current),
                    sequence: None,
                },
            }
        })
        .collect()
}

/// 卡片上的格式徽标（扩展名大写，最多 4 个字符）。
pub fn format_badge(name: &str) -> String {
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if ext.is_empty() { "文件".into() } else { ext.to_ascii_uppercase().chars().take(4).collect() }
}
pub fn kind_icon(entry: &Entry) -> &'static str {
    if entry.dir { return "folder"; }
    // 画布文件用画布图标（列表视图 / 详情都走这里）。
    if entry.path.extension().and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(crate::canvas::CANVAS_EXT)) { return "canvas"; }
    match entry.kind {
        serpent_core::media::MediaKind::Image => "image",
        serpent_core::media::MediaKind::Video => "video",
        serpent_core::media::MediaKind::Audio => "music",
        serpent_core::media::MediaKind::Text => "type",
        serpent_core::media::MediaKind::Model => "box",
        serpent_core::media::MediaKind::Document => "archive",
        _ => "archive",
    }
}
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 { value /= 1024.0; unit += 1; }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}
pub fn format_time(secs: u64) -> String {
    use chrono::{Local, TimeZone};
    Local.timestamp_opt(secs as i64, 0).single().map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}
pub fn matches(entry: &Entry, query: &str) -> bool {
    query.split_whitespace().all(|term| contains_ignore_ascii_case(&entry.name, term))
}

/// 大小写不敏感的子串匹配，**不分配**。
///
/// 以前是 `entry.name.to_lowercase().contains(&term.to_lowercase())`：每一帧
/// 对每一条都要分配一个 String。大目录（`show_folder_files` 摊平出几万条）
/// 光这一项就是每帧几十万次分配 —— 滚动会明显发涩。
///
/// 非 ASCII 字节按原样比较（中文没有大小写，语义完全一样；西里尔/希腊文
/// 这种有大小写的少数情况会退化成区分大小写，可以接受）。
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let hay = haystack.as_bytes();
    let nee = needle.as_bytes();
    if nee.is_empty() {
        return true;
    }
    if nee.len() > hay.len() {
        return false;
    }
    // 先比首字节再比整段：绝大多数位置在第一次比较就被剪掉，
    // `windows().any(zip().all())` 的迭代器开销在这里是实打实的（实测慢 3~4 倍）。
    let first = nee[0];
    let last_start = hay.len() - nee.len();
    for start in 0..=last_start {
        if hay[start].eq_ignore_ascii_case(&first)
            && hay[start..start + nee.len()]
                .iter()
                .zip(nee)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
pub fn decode_preview(path: &Path) -> Result<image::RgbaImage> {
    use image::ImageDecoder;
    let mut reader=image::ImageReader::open(path)?.with_guessed_format()?;
    let mut limits=image::Limits::default();
    limits.max_image_width=Some(16384);
    limits.max_image_height=Some(16384);
    limits.max_alloc=Some(512*1024*1024);
    reader.limits(limits);
    let mut decoder=reader.into_decoder()?;
    let (width,height)=decoder.dimensions();
    if u64::from(width)*u64::from(height)>64*1024*1024 { bail!("图像超过 6400 万像素预览上限，未降采样冒充原图"); }
    let orientation=decoder.orientation()?;
    let mut image=image::DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image.into_rgba8())
}
pub fn validate_name(name: &str) -> Result<()> {
    if name.trim().is_empty()||name=="."||name==".."||name.ends_with(['.',' '])||name.chars().any(|c|c<' '||"<>:\"/\\|?*".contains(c)){bail!("请输入有效文件名，不能包含路径分隔符或 Windows 保留字符");}
    let stem=name.split('.').next().unwrap_or("").to_ascii_uppercase();
    if ["CON","PRN","AUX","NUL"].contains(&stem.as_str())||((stem.starts_with("COM")||stem.starts_with("LPT"))&&stem.len()==4&&matches!(stem.as_bytes()[3],b'1'..=b'9')){bail!("不能使用 Windows 保留设备名");}
    Ok(())
}
pub fn create_folder(parent: &Path,name: &str) -> Result<PathBuf> {validate_name(name)?;let path=parent.join(name);fs::create_dir(&path).context("新建目录失败（不会覆盖已有目录）")?;Ok(path)}
/// 「新建文件夹」的默认名字：`新建文件夹`，重名就 `新建文件夹 (2)`、`(3)` …
///
/// 新建走的是「先建出来、名字在列表里就地改」（用户 2026-11-21），
/// 所以默认名必须一次就建得出来，不能撞名让用户以为没反应。
pub fn next_folder_name(parent: &Path) -> String {
    let base = "新建文件夹";
    if !parent.join(base).exists() { return base.to_string(); }
    for n in 2..=9999 {
        let name = format!("{base} ({n})");
        if !parent.join(&name).exists() { return name; }
    }
    format!("{base} ({})", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0))
}
pub fn selection_step(current: Option<usize>, count: usize, delta: isize) -> Option<usize> {
    if count==0 { None } else { Some(current.map_or(if delta<0 {count-1} else {0},|i|i.saturating_add_signed(delta).min(count-1))) }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum TrashKind { File, Favorite, Smart(String) }
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrashItem { pub id: String, pub original: PathBuf, pub current: PathBuf, pub kind: TrashKind }
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SmartFolder { pub name: String, pub items: Vec<PathBuf>,
    /// 归到哪个收藏夹分组（`FavoriteGroup.name`）；None = 未分组。
    #[serde(default)]
    pub group: Option<String>,
    /// 行首图标名（`icons.rs` 里的名字）；None = 默认的「叠层」。
    /// 画布自动收藏的「画布」文件夹用 `canvas`（用户 2026-12-17：「图标是画布」）。
    #[serde(default)]
    pub icon: Option<String> }
/// 收藏夹分组：只存成员路径，不碰磁盘。
///
/// **分组可以套分组**（用户 2026-11-21）：`parent = Some(名字)` 表示挂在那个分组下面，
/// None = 顶层。名字在全局唯一（沿用旧约定：拖放、智能文件夹归档都按名字找）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FavoriteGroup {
    pub name: String,
    #[serde(default)] pub items: Vec<PathBuf>,
    #[serde(default)] pub parent: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub language: crate::i18n::Language,
    pub roots: Vec<PathBuf>, pub favorites: Vec<PathBuf>, pub smart: Vec<SmartFolder>, pub trash: Vec<TrashItem>,
    pub dark: bool, pub paper: bool, pub list: bool, pub sidebar: f32, pub detail: f32, pub card: f32,
    pub volume: f32,
    pub muted: bool,
    /// 内容区是否在网格前单独铺一段「子文件夹」。
    pub show_subfolders: bool,
    /// 子文件夹段用哪种样式：`true` = 卡片（96 高的缩略卡），`false` = 紧凑条。
    /// 只在 `show_subfolders` 为真时有意义。
    #[serde(default)]
    pub folder_cards: bool,
    /// 子文件夹自己的尺寸（100…260），**不跟工具栏那条缩略图滑轨**：
    /// 工具栏滑轨管的是内容卡片，子文件夹在布局面板里有自己的一条（用户 2026-11-20）。
    #[serde(default = "default_folder_card")]
    pub folder_card: f32,
    /// 卡片下面三样信息的开关：文件名 / 尺寸（副标题）/ 文件大小。
    /// 全关时卡片只剩图，行距也跟着收紧。
    #[serde(default = "default_true")]
    pub show_name: bool,
    #[serde(default = "default_true")]
    pub show_dims: bool,
    #[serde(default = "default_true")]
    pub show_size: bool,
    /// 内容区布局：0 瀑布流 / 1 平铺 / 2 网格 / 3 列表。
    #[serde(default)]
    pub layout_mode: u8,
    /// 每个目录上次滚到哪（目录路径 → 已滚动的像素，正值）。
    /// 切换标签、重启程序都按这个恢复，不要一点击就弹回顶部
    ///（用户 2026-11-29：「如果我打开就是这个窗口……记录我当前移动到那个位置，切换时候不变」）。
    #[serde(default)]
    pub scroll_by_path: std::collections::HashMap<String, f32>,
    /// 列表模式里手动拖动出来的文件顺序：目录路径 → 文件名顺序。
    /// 只在这个目录按名称升序排列时生效；换排序方式就当没有它。
    #[serde(default)]
    pub manual_order: std::collections::HashMap<String, Vec<String>>,
    /// 文件夹树里手动调整的子文件夹顺序：父目录路径 → 子文件夹名顺序。
    /// 只影响显示顺序，不改变磁盘目录结构。
    #[serde(default)]
    pub folder_order: std::collections::HashMap<String, Vec<String>>,
    /// 收藏夹里手动调整的收藏顺序：容器（空串 = 未分组，或分组名）→ 收藏路径。
    #[serde(default)]
    pub fav_order: std::collections::HashMap<String, Vec<String>>,
    /// 是否把子文件夹里的文件摊平到当前列表（egui 的「显示子文件夹内容」）。
    #[serde(default)]
    pub show_folder_files: bool,
    /// `.cube` 卡片 / 查看器用的**参考图**（用户自己换的那张）。
    ///
    /// `None` = 内置那张（900×600）。换图后所有 `.cube` 的缩略图都要重算 ——
    /// 缓存键只看路径/大小/时间，认不出参考图变了，所以换图时由主程序显式清理。
    #[serde(default)]
    pub lut_reference: Option<PathBuf>,
    /// 标签：只存路径到标签名的映射，不碰磁盘文件。
    pub tags: std::collections::HashMap<PathBuf, Vec<String>>,
    /// 文件夹自定义颜色 / 图标（左栏树行用，只写配置）。
    pub folder_colors: std::collections::HashMap<PathBuf, u32>,
    pub folder_icons: std::collections::HashMap<PathBuf, String>,
    /// 分组 / 智能文件夹的自定义**颜色**（图标保持内置的 box / layers，用户 2026-11-21：
    /// 「默认图标不要改了，就原先的吧，支持改颜色就行」）。
    #[serde(default)]
    pub group_colors: std::collections::HashMap<String, u32>,
    #[serde(default)]
    pub smart_colors: std::collections::HashMap<String, u32>,
    /// 左栏「文件夹 / 收藏夹」两段的上下分栏比例（0.2~0.8）。
    pub tree_split: f32,
    /// 收藏夹分组。
    pub favorite_groups: Vec<FavoriteGroup>,
    /// 收藏夹排序：按名字 / 按加入顺序，是否倒序。
    pub fav_by_name: bool,
    pub fav_desc: bool,
    /// 上一次把文件「加入收藏」时用的智能文件夹（Ctrl+D 这种没有界面的入口拿它当默认落点）。
    #[serde(default)]
    pub smart_last: Option<String>,
    /// 缩略图缓存上限（MB）。超过就按修改时间淘汰最旧的（近似 LRU）。
    #[serde(default = "default_thumb_limit_mb")]
    pub thumb_limit_mb: u32,
    /// 每个文件夹 / 智能文件夹自己的布局（0 瀑布流 / 1 平铺 / 2 网格 / 3 列表 / 4 画布）。
    /// 键和画布存档同一口径：`<kind>\u{1}<path|name>`，切页时自动套回去
    ///（用户 2026-11-22：「a 文件夹是瀑布流，b 文件夹是画布」）。
    #[serde(default)]
    pub layout_by_page: std::collections::HashMap<String, u8>,
    /// 每页仅记录手动移动过的卡片。坐标为未缩放的看板坐标，最后移动的卡片排在上层。
    pub wall_positions: std::collections::HashMap<String, std::collections::HashMap<PathBuf, (f32, f32, u64)>>,
    /// 上次用的水印参数（文字 / 图片、位置、大小、旋转、透明度）。
    #[serde(default)]
    pub watermark: Option<crate::watermark::Options>,
    /// 多层水印：上次的全部图层（旧版只有 `watermark` 单层，那时为空）。
    #[serde(default)]
    pub watermark_layers: Vec<crate::watermark::Options>,
    /// 用户保存的水印预设，包含水印图片路径和全部变换。
    #[serde(default)]
    pub watermark_presets: Vec<crate::watermark::Preset>,
    /// 详情面板增强（0.1.312）：评分（1…5，存 0 视为没打过分；不存 0），按路径记。
    #[serde(default)]
    pub ratings: std::collections::HashMap<PathBuf, u8>,
    /// 备注：路径 → 多行文字。
    #[serde(default)]
    pub notes: std::collections::HashMap<PathBuf, String>,
    /// 来源链接：路径 → URL / 来源描述。
    #[serde(default)]
    pub sources: std::collections::HashMap<PathBuf, String>,
    /// 启动时显示欢迎界面（默认开；欢迎页左下角「下次打开软件时候不再显示」与它联动）。
    #[serde(default = "default_true")]
    pub show_welcome: bool,
    /// 系统托盘图标与「关闭到托盘常驻后台」（默认开；alias 兼容 0.1.351 的 corner_badge 键名）。
    #[serde(default = "default_true", alias = "corner_badge")]
    pub tray_icon: bool,
}
pub fn default_thumb_limit_mb() -> u32 { 2048 }
pub fn default_folder_card() -> f32 { 100. }
pub fn default_true() -> bool { true }
impl Default for Settings { fn default() -> Self { Self { language: Default::default(), roots: vec![], favorites: vec![], smart: vec![], trash: vec![], dark: true, paper: false, list: false, volume: 0.8, muted: false, sidebar: 246., detail: 250., card: 150., show_subfolders: true, folder_cards: false, folder_card: default_folder_card(), show_name: true, show_dims: true, show_size: true, layout_mode: 0, show_folder_files: false, lut_reference: None, tags: Default::default(), folder_colors: Default::default(), folder_icons: Default::default(), group_colors: Default::default(), smart_colors: Default::default(), tree_split: 0.5, favorite_groups: vec![], fav_by_name: true, fav_desc: false, smart_last: None, thumb_limit_mb: default_thumb_limit_mb(), layout_by_page: Default::default(), wall_positions: Default::default(), scroll_by_path: Default::default(), manual_order: Default::default(), folder_order: Default::default(), fav_order: Default::default(), watermark: None, watermark_layers: vec![], watermark_presets: vec![], ratings: Default::default(), notes: Default::default(), sources: Default::default(), show_welcome: true, tray_icon: true } } }
// ---------------------------------------------------------------------------
// 配置目录
// ---------------------------------------------------------------------------
//
// 收藏 / 智能文件夹 / 回收站 / 标签全写在配置目录的 settings.json 里，所以没设目录
// 之前这些功能都不能用（egui 版也是这套规矩）。目录可以在设置里迁移，位置记在
// 一个固定不动的指针文件里；`CUBBY_GPUI_CONFIG` 环境变量优先级最高（绿色版/探针用）。

/// 当前生效的配置根目录。`None` = 还没设置，界面应引导用户先选。
static CONFIG_ROOT: std::sync::OnceLock<std::sync::RwLock<Option<PathBuf>>> = std::sync::OnceLock::new();

fn config_lock() -> &'static std::sync::RwLock<Option<PathBuf>> {
    CONFIG_ROOT.get_or_init(|| std::sync::RwLock::new(None))
}

pub fn config_root() -> Option<PathBuf> {
    config_lock().read().ok().and_then(|g| g.clone())
}

pub fn set_config_root(path: Option<PathBuf>) {
    if let Ok(mut g) = config_lock().write() { *g = path; }
}

/// 指针文件固定放在 `%APPDATA%`，不随配置目录迁移而搬家。
pub fn location_file() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("cubby-gpui-location.txt")
}

/// 解析启动时的配置目录：环境变量 > 指针文件 > 旧默认位置（已有配置就自动接管）。
pub fn configured_root() -> Option<PathBuf> {
    // 统一规范化：路径里常带 `..`，扫描给的却是展开后的绝对路径，不 canon 就比不上。
    let canon = |p: PathBuf| fs::canonicalize(&p).unwrap_or(p);
    if let Some(p) = std::env::var_os("CUBBY_GPUI_CONFIG") {
        let p = PathBuf::from(p);
        if p.is_dir() { return Some(canon(p)); }
    }
    if let Ok(text) = fs::read_to_string(location_file()) {
        let p = PathBuf::from(text.trim());
        if p.is_dir() { return Some(canon(p)); }
    }
    let legacy = PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("cubby-gpui");
    if legacy.join("settings.json").is_file() { return Some(canon(legacy)); }
    None
}

pub fn save_location(path: &Path) -> Result<()> {
    let file = location_file();
    if let Some(parent) = file.parent() { fs::create_dir_all(parent)?; }
    fs::write(&file, path.display().to_string())?;
    // 环境变量优先级更高，这种情况下写一个新指针也会在运行期被 env 盖掉，提示用户即可。
    // 这里也规范化：选目录的对话框可能给出带 `..` 的路径。
    set_config_root(Some(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())));
    Ok(())
}

/// 是否位于配置目录内（自身或子项）。两边都规范化，去掉 `\\?\` 和尾部分隔符。
pub fn is_within(path: &Path, root: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy();
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
        // 环境变量里常是 `F:/a/b`，目录扫描给的是 `F:\a\b` —— 不统一分隔符就比不上。
        let s = s.replace('/', "\\");
        PathBuf::from(s.trim_end_matches('\\').to_ascii_lowercase())
    };
    let (path, root) = (norm(path), norm(root));
    path == root || path.starts_with(&root)
}

pub fn is_config_path(path: &Path) -> bool {
    config_root().is_some_and(|root| {
        let inbox = root.join("下载");
        is_within(path, &root) && !(is_within(path, &inbox) && !is_within(&inbox, path))
    })
}

/// 整个目录树复制到新位置（迁移配置用）：已存在的同名文件覆盖，其余保留。
pub fn copy_tree(from: &Path, to: &Path) -> Result<u64> {
    fs::create_dir_all(to)?;
    let mut total = 0u64;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let meta = entry.metadata()?;
        if meta.is_dir() {
            total += copy_tree(&src, &dst)?;
        } else if meta.is_file() {
            fs::create_dir_all(dst.parent().context("没有父目录")?)?;
            fs::copy(&src, &dst)?;
            total += meta.len();
        }
    }
    Ok(total)
}

/// 缓存超上限就按修改时间删到 90%，留一点余量免得每次都删。
/// 命中的缓存不刷新 mtime，所以是「近似 LRU」：很久没看的目录先被淘汰。
pub fn enforce_thumb_limit(dir: &Path, limit_mb: u32) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() { continue; }
        total += meta.len();
        files.push((meta.modified().unwrap_or(UNIX_EPOCH), meta.len(), entry.path()));
    }
    if total <= limit_mb as u64 * 1024 * 1024 { return total; }
    files.sort_by_key(|(time, _, _)| *time);
    let target = limit_mb as u64 * 1024 * 1024 * 9 / 10;
    let mut now = total;
    for (_, len, path) in files {
        if now <= target { break; }
        if fs::remove_file(&path).is_ok() { now -= len; }
    }
    now
}

/// `settings.json` 的进程级写锁。
///
/// UI 线程（改设置、切页、收藏）和后台文件任务（`file_ops::spawn` 里克隆出来的
/// `Store`）都会写同一个配置文件。原来临时文件名固定是 `settings.pending.json`，
/// 两个写者同时往里灌字节会交错，rename 出来的正式文件直接损坏；而这里没有备份，
/// 损坏意味着收藏 / 智能文件夹 / 回收站索引 / 标签一起丢。
static SETTINGS_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 临时文件名用的进程内序号（配合 pid 保证唯一）。
static SETTINGS_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 随文件夹走的元数据侧车文件名：和素材放在同一目录（移动盘 / 拷到别的电脑都会跟着走）。
/// 用隐藏属性 + 本函数双重隐藏，Windows 资源管理器和 Cubby 列表/搜索里都看不到它。
pub const SIDECAR_NAME: &str = ".cubby-meta.json";

pub fn is_sidecar_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(SIDECAR_NAME) || name.to_ascii_lowercase().starts_with(".cubby-meta.json.tmp")
}

fn set_sidecar_hidden(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = windows::Win32::Storage::FileSystem::SetFileAttributesW(
                windows::core::PCWSTR(wide.as_ptr()),
                windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN,
            );
        }
    }
    #[cfg(not(windows))]
    { let _ = path; }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FileSidecarMeta {
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub rating: u8,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}
fn is_zero_u8(v: &u8) -> bool { *v == 0 }

impl FileSidecarMeta {
    fn is_empty(&self) -> bool {
        self.rating == 0 && self.tags.is_empty() && self.note.is_empty() && self.source.is_empty()
    }
}

#[derive(Default, Serialize, Deserialize)]
struct SidecarDoc {
    #[serde(default = "default_sidecar_version")]
    version: u32,
    #[serde(default)]
    files: std::collections::BTreeMap<String, FileSidecarMeta>,
}
fn default_sidecar_version() -> u32 { 1 }

fn meta_for_path(settings: &Settings, p: &Path) -> FileSidecarMeta {
    FileSidecarMeta {
        rating: settings.ratings.get(p).copied().unwrap_or(0).min(5),
        tags: settings.tags.get(p).cloned().unwrap_or_default(),
        note: settings.notes.get(p).cloned().unwrap_or_default(),
        source: settings.sources.get(p).cloned().unwrap_or_default(),
    }
}

fn read_sidecar_map(dir: &Path) -> std::collections::BTreeMap<String, FileSidecarMeta> {
    fs::read(dir.join(SIDECAR_NAME)).ok()
        .and_then(|b| serde_json::from_slice::<SidecarDoc>(&b).ok())
        .map(|d| d.files)
        .unwrap_or_default()
}

#[derive(Default)]
pub(crate) struct SidecarCache {
    /// 目录 →（上次已知侧车文件的修改时间，上次已知的完整文件条目表）。
    known: std::collections::HashMap<PathBuf, (Option<std::time::SystemTime>, std::collections::BTreeMap<String, FileSidecarMeta>)>,
    last_read_check: Option<std::time::Instant>,
    /// 首次侧车同步时把老的全局 settings 元数据镜像到目录侧车一次（只跑一次）。
    mirrored_once: bool,
    /// 不存在的目录（比如盘没插）：本进程内不再每次保存都 stat 一遍。
    unavailable_dirs: std::collections::HashSet<PathBuf>,
}

pub struct Store {
    pub root: PathBuf,
    pub settings: Settings,
    pub(crate) sidecars: std::sync::Mutex<SidecarCache>,
}
impl Store {
    pub fn open(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root)?;
        // 和 `save` 共用同一把锁：清理残留临时文件时不能删掉正在写的那一份。
        let _guard = SETTINGS_WRITE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // 上次崩溃可能留下临时文件（正式文件已经 rename 走了，它们没有价值）。
        // 顺带清掉历史遗留的固定名 `settings.pending.json`。
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("settings.") && name.ends_with(".pending") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let path = root.join("settings.json");
        let mut settings = if path.exists() {
            let bytes = fs::read(&path)?;
            match serde_json::from_slice::<Settings>(&bytes) {
                Ok(settings) => settings,
                Err(error) => {
                    // 正式文件坏了：回退到 `save` 覆盖前留下的上一版。
                    let backup = root.join("settings.json.bak");
                    let recovered = fs::read(&backup)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Settings>(&bytes).ok());
                    match recovered {
                        Some(settings) => {
                            eprintln!("settings.json 解析失败（{error}），已回退到 settings.json.bak");
                            settings
                        }
                        None => return Err(error.into()),
                    }
                }
            }
        } else {
            Settings::default()
        };
        // 目录画布（layout 4）已经下线：旧配置里的 4 归一成瀑布流，
        // 按页记录里的 4 直接丢掉，免得一进那个文件夹又跳回看不到入口的布局。
        if settings.layout_mode > 3 && settings.layout_mode != 5 { settings.layout_mode = 0; }
        settings.layout_by_page.retain(|_, mode| *mode <= 3 || *mode == 5);
        Ok(Self { root, settings, sidecars: std::sync::Mutex::new(SidecarCache::default()) })
    }
    pub fn save(&self) -> Result<()> {
        // 串行化所有写者：唯一临时名只解决「字节交错」，两个写者各自 rename 仍会
        // 后写覆盖先写，而后写的那份可能基于已经过期的内存快照。
        let _guard = SETTINGS_WRITE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let path = self.root.join("settings.json");
        let temp = self.root.join(format!(
            "settings.{}.{}.pending",
            std::process::id(),
            SETTINGS_TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let bytes = serde_json::to_vec_pretty(&self.settings)?;
        let written = (|| -> Result<()> {
            use std::io::Write;
            let mut file = fs::File::create(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = written {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        // 覆盖前留一份上一版：正式文件万一解析失败，`open` 会回退到它。
        if path.exists() {
            let _ = fs::copy(&path, self.root.join("settings.json.bak"));
        }
        if let Err(error) = fs::rename(&temp, &path) {
            let _ = fs::remove_file(&temp);
            return Err(error).context("保存 GPUI 独立配置失败");
        }
        // 同步写各素材所在目录的隐藏侧车文件（移动盘搬走不丢信息；只读目录写失败不影响主配置）。
        if let Err(error) = self.save_sidecars_locked() {
            eprintln!("写入同目录元数据文件失败：{error}");
        }
        Ok(())
    }

    /// 把指定目录下的 `.cubby-meta.json` 合并进内存 settings（只覆盖侧车里非空的字段）。
    /// 按 mtime 缓存：同一份文件只读一次；外部改动或从别的电脑拷进来时 mtime 变了会自动重读。
    pub fn load_sidecars_from_dirs(&mut self, dirs: &[PathBuf]) -> usize {
        let mut cache = self.sidecars.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut changed = 0;
        for dir in dirs {
            let file = dir.join(SIDECAR_NAME);
            let mtime = fs::metadata(&file).ok().and_then(|m| m.modified().ok());
            if cache.known.get(dir).map(|(mt, _)| mt) == Some(&mtime) {
                continue;
            }
            if mtime.is_none() {
                cache.known.insert(dir.clone(), (None, std::collections::BTreeMap::new()));
                continue;
            }
            let files = read_sidecar_map(dir);
            for (name, fm) in &files {
                if name.is_empty() || is_sidecar_name(name) { continue; }
                let abs = dir.join(name);
                if fm.rating > 0 {
                    self.settings.ratings.insert(abs.clone(), fm.rating.min(5));
                }
                if !fm.tags.is_empty() {
                    self.settings.tags.insert(abs.clone(), fm.tags.clone());
                }
                if !fm.note.is_empty() {
                    self.settings.notes.insert(abs.clone(), fm.note.clone());
                }
                if !fm.source.is_empty() {
                    self.settings.sources.insert(abs.clone(), fm.source.clone());
                }
            }
            cache.known.insert(dir.clone(), (mtime, files));
            changed += 1;
        }
        changed
    }

    /// 节流（2 秒一次）扫描当前列表条目的所在目录并读取侧车；返回是否有新加载了侧车文件。
    pub fn sync_sidecars_for_entries(&mut self, entries: &[Entry]) -> bool {
        {
            let cache = self.sidecars.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if cache.last_read_check.is_some_and(|t| t.elapsed().as_secs_f64() < 2.0) {
                return false;
            }
        }
        {
            let mut cache = self.sidecars.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.last_read_check = Some(std::time::Instant::now());
        }
        let mut dirs: Vec<PathBuf> = Vec::new();
        for e in entries {
            if let Some(parent) = e.path.parent() {
                let d = parent.to_path_buf();
                if !dirs.contains(&d) {
                    dirs.push(d);
                    if dirs.len() >= 128 { break; }
                }
            }
        }
        let changed = self.load_sidecars_from_dirs(&dirs) > 0;
        let do_mirror = {
            let mut cache = self.sidecars.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if cache.mirrored_once { false } else { cache.mirrored_once = true; true }
        };
        // 把老的全局 settings 元数据镜像一份到各素材目录侧车；必须在所有锁释放后执行，避免重入锁死。
        if do_mirror {
            let _ = self.save();
        }
        changed
    }

    /// 把所有 tags / ratings / notes / sources 写到各文件所在目录的隐藏 `.cubby-meta.json`。
    /// 以相对文件名存储；不会清掉同目录里尚未出现在内存 settings 中的其他文件条目。
    fn save_sidecars_locked(&self) -> Result<()> {
        let mut seen: std::collections::HashMap<PathBuf, std::collections::HashSet<String>> = std::collections::HashMap::new();
        let mut non_empty: std::collections::HashMap<PathBuf, std::collections::BTreeMap<String, FileSidecarMeta>> = std::collections::HashMap::new();
        let mut candidates: std::collections::HashSet<&PathBuf> = std::collections::HashSet::new();
        for k in self.settings.tags.keys()
            .chain(self.settings.ratings.keys())
            .chain(self.settings.notes.keys())
            .chain(self.settings.sources.keys())
        {
            candidates.insert(k);
        }
        for p in candidates {
            let Some(dir) = p.parent() else { continue };
            if dir == self.root { continue; }
            let Some(name) = p.file_name().map(|n| n.to_string_lossy().to_string()) else { continue };
            if name.is_empty() || is_sidecar_name(&name) { continue; }
            seen.entry(dir.to_path_buf()).or_default().insert(name.clone());
            let fm = meta_for_path(&self.settings, p);
            if !fm.is_empty() {
                non_empty.entry(dir.to_path_buf()).or_default().insert(name, fm);
            }
        }
        let mut cache = self.sidecars.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut all_dirs: std::collections::HashSet<PathBuf> = non_empty.keys().cloned().collect();
        all_dirs.extend(seen.keys().cloned());
        all_dirs.extend(cache.known.keys().cloned());

        for dir in all_dirs {
            if dir == self.root || cache.unavailable_dirs.contains(&dir) { continue; }
            let empty_map = std::collections::BTreeMap::new();
            let empty_seen = std::collections::HashSet::new();
            let cur_non_empty = non_empty.get(&dir).unwrap_or(&empty_map);
            let cur_seen = seen.get(&dir).unwrap_or(&empty_seen);

            let base = cache.known.get(&dir).map(|(_, m)| m.clone()).unwrap_or_else(|| read_sidecar_map(&dir));
            let mut target = base;
            for (name, fm) in cur_non_empty {
                target.insert(name.clone(), fm.clone());
            }
            for name in cur_seen {
                if !cur_non_empty.contains_key(name) {
                    target.remove(name);
                }
            }

            let file = dir.join(SIDECAR_NAME);
            let mtime_disk = fs::metadata(&file).ok().and_then(|m| m.modified().ok());
            if let Some((mt_known, map_known)) = cache.known.get(&dir) {
                if *mt_known == mtime_disk && *map_known == target {
                    continue; // 内容没变化，跳过写盘
                }
            }
            if target.is_empty() {
                if file.exists() { let _ = fs::remove_file(&file); }
                cache.known.insert(dir, (None, target));
                continue;
            }
            if !dir.is_dir() {
                cache.unavailable_dirs.insert(dir);
                continue;
            }
            let doc = SidecarDoc { version: 1, files: target.clone() };
            let bytes = serde_json::to_vec_pretty(&doc)?;
            let seq = SETTINGS_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = dir.join(format!(".cubby-meta.json.tmp-{}-{seq}", std::process::id()));
            if let Err(e) = fs::write(&tmp, &bytes).and_then(|_| fs::rename(&tmp, &file)) {
                let _ = fs::remove_file(&tmp);
                return Err(e.into());
            }
            set_sidecar_hidden(&file);
            let new_mtime = fs::metadata(&file).ok().and_then(|m| m.modified().ok());
            cache.known.insert(dir, (new_mtime, target));
        }
        Ok(())
    }

    pub fn smart_add(&mut self,name: &str,path: Option<&Path>) -> Result<()> {
        let name=name.trim();if name.is_empty(){bail!("分组名称不能为空");}
        let old=self.settings.clone();
        if !self.settings.smart.iter().any(|g|g.name==name){self.settings.smart.push(SmartFolder{name:name.into(),items:vec![],group:None,icon:None});}
        if let Some(path)=path {let group=self.settings.smart.iter_mut().find(|g|g.name==name).unwrap();if !group.items.iter().any(|p|p==path){group.items.push(path.to_owned());}}
        if let Err(e)=self.save(){self.settings=old;return Err(e);}Ok(())
    }
    /// 把文件作为**链接**放进某个智能文件夹（不复制文件、也不进侧边栏收藏夹）。
    ///
    /// 用户 2026-11-21：「文件的加入收藏只能加入到智能文件夹中，不是加入到侧边栏的收藏夹里，
    /// 智能文件夹里的东西是链接不是复制文件到收藏夹里」。
    pub fn link_file(&mut self, path: &Path, smart: Option<&str>) -> Result<String> {
        let name = match smart {
            Some(name) => name.to_string(),
            None => self.default_smart()?,
        };
        self.smart_add(&name, Some(path))?;
        if self.settings.smart_last.as_deref() != Some(name.as_str()) {
            self.settings.smart_last = Some(name.clone());
            let _ = self.save();
        }
        Ok(name)
    }
    /// Ctrl+D 之类的默认落点：上次用过的 → 第一个 → 都没有就建一个「收藏」。
    pub fn default_smart(&mut self) -> Result<String> {
        if let Some(name) = self.settings.smart_last.clone() {
            if self.settings.smart.iter().any(|s| s.name == name) {
                return Ok(name);
            }
        }
        if let Some(name) = self.settings.smart.first().map(|s| s.name.clone()) {
            return Ok(name);
        }
        self.smart_add("收藏", None)?;
        Ok("收藏".to_string())
    }
    /// 旧数据里可能已经把文件塞进 `favorites`：挪进智能文件夹（链接），收藏夹只留文件夹。
    /// 返回挪走几个。
    pub fn move_file_favorites_to_smart(&mut self) -> usize {
        let files: Vec<PathBuf> = self.settings.favorites.iter().filter(|p| !p.is_dir()).cloned().collect();
        if files.is_empty() {
            return 0;
        }
        let Ok(name) = self.default_smart() else { return 0 };
        let mut moved = 0;
        for path in files {
            if self.smart_add(&name, Some(&path)).is_ok() {
                moved += 1;
            }
        }
        self.settings.favorites.retain(|p| p.is_dir());
        let _ = self.save();
        moved
    }
    pub fn favorite(&mut self, path: &Path) -> Result<()> {
        if !self.settings.favorites.iter().any(|p| p == path) {
            self.settings.favorites.push(path.to_owned());
            if let Err(e) = self.save() { self.settings.favorites.pop(); return Err(e); }
        }
        Ok(())
    }
    /// 浏览器抓取（0.1.300）：确保收藏夹里「下载」分类对应的真实文件夹存在并已收藏。
    ///
    /// 收藏夹只收文件夹，所以这里建一个真实目录再挂进 `favorites`；幂等，
    /// 启动 / 切换配置目录时调用。返回规范化后的目录。
    pub fn ensure_download_folder(&mut self, dir: &Path) -> Result<PathBuf> {
        fs::create_dir_all(dir).with_context(|| format!("无法创建下载文件夹 {}", dir.display()))?;
        let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let old_settings = self.settings.clone();
        if let Some(home) = std::env::var_os("USERPROFILE") {
            let old = PathBuf::from(home).join("Downloads").join("下载");
            let icons = &self.settings.folder_icons;
            self.settings.favorites.retain(|path| !(is_within(path, &old) && is_within(&old, path)
                && !is_within(path, &canon) && icons.get(path).is_some_and(|icon| icon == "download-tray")));
        }
        let present = self.settings.favorites.iter().any(|path| {
            path == &canon || path == dir || fs::canonicalize(path).map(|p| p == canon).unwrap_or(false)
        });
        let mut changed = old_settings.favorites != self.settings.favorites;
        if !present {
            self.settings.favorites.push(canon.clone());
            changed = true;
        }
        // 「下载」收藏夹的默认图标用用户提供的托盘+箭头（icons.rs 的 download-tray）。
        // 只在用户没手动改过这颗图标时设置；用户自己的选择永远优先。
        if !self.settings.folder_icons.contains_key(&canon) {
            self.settings.folder_icons.insert(canon.clone(), "download-tray".into());
            changed = true;
        }
        if changed {
            if let Err(error) = self.save() {
                self.settings = old_settings;
                return Err(error);
            }
        }
        Ok(canon)
    }
    pub fn remove_link(&mut self, path: &Path, kind: TrashKind) -> Result<()> {
        if kind == TrashKind::File { bail!("文件删除必须走文件回收流程"); }
        let old = self.settings.clone();
        match &kind {
            TrashKind::Favorite => { if !self.settings.favorites.iter().any(|p| p == path) { bail!("收藏不存在"); } self.settings.favorites.retain(|p| p != path); }
            TrashKind::Smart(name) => {
                let group = self.settings.smart.iter_mut().find(|s| &s.name == name).context("智能文件夹不存在")?;
                if !group.items.iter().any(|p| p == path) { bail!("链接不存在"); }
                group.items.retain(|p| p != path);
            }
            TrashKind::File => unreachable!(),
        }
        self.settings.trash.push(TrashItem { id: unique_id(), original: path.to_owned(), current: path.to_owned(), kind });
        if let Err(e) = self.save() { self.settings = old; return Err(e); }
        Ok(())
    }
    pub fn trash_file(&mut self, path: &Path) -> Result<()> {
        use std::os::windows::fs::MetadataExt;
        if fs::symlink_metadata(path)?.file_attributes() & 0x400 != 0 { bail!("暂不回收符号链接或目录联接，避免操作其目标"); }
        let original = fs::canonicalize(path)?;
        let config = fs::canonicalize(&self.root)?;
        let inbox = config.join(crate::capture::FOLDER_NAME);
        let asset = original != inbox && original.starts_with(&inbox);
        if config.starts_with(&original) || (original.starts_with(&config) && !asset) { bail!("不能回收配置目录及其祖先"); }
        if original.components().any(|c| c.as_os_str() == ".cubby-gpui-trash") { bail!("条目已经在回收站"); }
        let parent = original.parent().context("不能回收磁盘根目录")?;
        let home = parent.join(".cubby-gpui-trash"); fs::create_dir_all(&home)?;
        let id = unique_id();
        let current = home.join(format!("{}-{}", id, original.file_name().context("没有文件名")?.to_string_lossy()));
        let item = TrashItem { id, original: original.clone(), current: current.clone(), kind: TrashKind::File };
        // 先持久化恢复记录，任何中断都不能导致已移动文件无账可查。
        self.settings.trash.push(item);
        if let Err(e) = self.save() { self.settings.trash.pop(); return Err(e); }
        if let Err(e) = crate::file_ops::rename_no_replace(&original, &current) { self.settings.trash.pop(); self.save()?; return Err(e.into()); }
        Ok(())
    }
    pub fn restore(&mut self, id: &str) -> Result<()> {
        let index = self.settings.trash.iter().position(|t| t.id == id).context("回收记录不存在")?;
        let item = self.settings.trash[index].clone();
        let old = self.settings.clone();
        match &item.kind {
            TrashKind::File => {
                if item.original.exists() { bail!("原位置已存在同名文件，未覆盖"); }
                // 记录在、文件却不在回收站：多见于「先写记录再移动文件」中途被杀，
                // 或用户自己在资源管理器里删掉了 `.cubby-gpui-trash` 里的那份。
                // 这时还原不可能成功 —— 把话说清楚，别让用户对着一条永远还原不了的记录猜。
                if !item.current.exists() {
                    bail!("回收站里已找不到这个文件（可能被外部删除，或上次移动被中断），无法还原；可以用「彻底删除」清掉这条记录");
                }
                crate::file_ops::rename_no_replace(&item.current, &item.original)?;
            }
            TrashKind::Favorite => { if !self.settings.favorites.contains(&item.original) { self.settings.favorites.push(item.original.clone()); } }
            TrashKind::Smart(name) => {
                let group = self.settings.smart.iter_mut().find(|s| &s.name == name).context("原智能文件夹不存在")?;
                if !group.items.contains(&item.original) { group.items.push(item.original.clone()); }
            }
        }
        self.settings.trash.remove(index);
        if let Err(e) = self.save() {
            self.settings = old;
            if item.kind == TrashKind::File { crate::file_ops::rename_no_replace(&item.original, &item.current).context("记录保存失败且文件回滚失败")?; }
            return Err(e);
        }
        Ok(())
    }
    /// 彻底删除一条回收记录。
    ///
    /// 和 egui 版一致：**真实文件交给 Windows 回收站**（`FOF_ALLOWUNDO`，还能再捞回来），
    /// 收藏 / 智能文件夹链接只清记录，磁盘上一个字节都不动。
    /// 以前这里对 `TrashKind::File` 直接报错「禁止永久删除」，于是回收站里
    /// 真实文件既还原不掉也删不掉 —— 只能一直躺在那儿。
    pub fn purge(&mut self, id: &str) -> Result<()> {
        let index = self.settings.trash.iter().position(|t| t.id == id).context("回收记录不存在")?;
        let item = self.settings.trash[index].clone();
        if item.kind == TrashKind::File && item.current.exists() {
            shell_recycle(&item.current)?;
        }
        self.forget_trash(id)
    }

    /// 只清掉一条回收记录，磁盘上一个字节都不动。
    ///
    /// 「彻底删除」现在拆成两段：真正把文件丢进系统回收站的 `shell_recycle` 交给后台线程
    /// （`SHFileOperationW` 自带消息泵，在界面线程同步调用会重入 GPUI 的借用导致 abort，
    /// 回收站里有大文件时还会把界面卡死），记录清理留在主线程 —— 这样配置只有一个写者，
    /// 不会出现后台 Store 覆盖掉界面刚改的设置。
    pub fn forget_trash(&mut self, id: &str) -> Result<()> {
        let index = self.settings.trash.iter().position(|t| t.id == id).context("回收记录不存在")?;
        let item = self.settings.trash.remove(index);
        if let Err(e) = self.save() { self.settings.trash.insert(index, item); return Err(e); }
        Ok(())
    }
}
/// 把 `\\?\` 扩展长度路径换回普通 Win32 路径。
///
/// 回收记录里的路径统一带 `\\?\` 前缀（为了让资源管理器那套长路径 API 好使），
/// 但 **SHFileOperationW 不认这个前缀** —— 直接喂给它会失败，表现是「长按清空
/// 半天东西还在，也没进系统回收站」（2026-11-19 用户实测）。UNC 那条分支要把
/// `\\?\UNC\server\share` 还原成 `\\server\share`。
#[cfg(windows)]
pub(crate) fn win32_path(path: &Path) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// 交给 Windows 回收站（`FOF_ALLOWUNDO`）：删错了还能从系统回收站捞回来。
#[cfg(windows)]
pub(crate) fn shell_recycle(path: &Path) -> Result<()> {
    let path = win32_path(path);
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFileOperationW,
        SHFILEOPSTRUCTW,
    };
    // `pFrom` 要求双 0 结尾。
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    from.push(0);
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: Default::default(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        fAnyOperationsAborted: Default::default(),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: PCWSTR::null(),
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    // 有的机器上明明已经进了系统回收站，返回的却是 ERROR_FILE_NOT_FOUND(2)：
    // 以磁盘上的实际结果为准，别报一个假失败。
    if code == 0 || !path.exists() { Ok(()) } else { bail!("Windows 回收站拒绝了这次删除（错误码 {code}）") }
}

fn unique_id() -> String {    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("{}-{}-{}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos(), std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}
#[derive(Clone)]
pub struct Tab {
    /// 稳定身份：拖拽让位动画按它记住「这个标签此刻该偏移多少」。
    /// 下标会随换位变化，不能拿下标当身份（否则动画会跳）。
    pub id: u64,
    pub history: Vec<PathBuf>,
    pub cursor: usize,
    /// 这个标签记住的滚动位置（正值 = 向下滚了多少像素）。
    /// 切换标签 / 开关预览 / 刷新目录回来时恢复，不该跳回顶部
    ///（用户 2026-11-29：「要记录我当前移动到那个位置，切换时候不变」）。
    pub scroll: f32,
    /// 「展开序列」标签：标签页内容不是目录，而是这一批帧（标题 + 帧文件）。
    ///
    /// 用户 2026-12-08：「序列右键都要添加展开，展开后是单独的标签页」。
    /// `path()` 仍是序列所在目录（面包屑 / 粘贴目标等沿用目录语义），
    /// 但 `reload` 看到这个字段就直接列帧、不读目录也不折叠。
    /// 任何目录导航（`navigate`）都会清掉它。
    pub frames: Option<(String, Vec<PathBuf>)>,
    /// 这一页对应的是哪一段序列：`前缀 \x1f 后缀 \x1f 扩展名`。
    ///
    /// 有了它，文件被**替换 / 补帧**之后还能认出「还是那段序列」，按目录重算帧列表、
    /// 页签停在展开状态，而不是退回普通目录页（用户 2026-12-10：
    /// 「如果序列导入新文件替换了，刷新页应该刷新序列这个页面，不应该退回没展开的情况」）。
    pub frames_key: Option<String>,
}
impl Tab {
    pub fn new(path: PathBuf) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self { id, history: vec![path], cursor: 0, scroll: 0., frames: None, frames_key: None }
    }
    pub fn path(&self) -> &Path { &self.history[self.cursor] }
    /// 标签标题：展开序列用序列名，普通标签用目录名。
    pub fn label(&self) -> String {
        match &self.frames {
            Some((name, _)) => name.clone(),
            None => tab_label(self.path()),
        }
    }
    pub fn navigate(&mut self, path: PathBuf) {
        // 离开「展开序列」视图：任何目录导航都把它还原成普通标签。
        self.frames = None;
        self.frames_key = None;
        if self.path() != path { self.history.truncate(self.cursor+1); self.history.push(path); self.cursor += 1; }
    }
    pub fn back(&mut self) { self.cursor = self.cursor.saturating_sub(1); }
    pub fn forward(&mut self) { self.cursor = (self.cursor+1).min(self.history.len()-1); }
}
/// 完整文件名（左栏树行 / 收藏行用这个）。`tab_label` 会砍到 8 个字加省略号，
/// 那是给 135 宽的标签页留的 —— 左栏宽度够，不该跟着截（用户 2026-11-21：「名称要显示全」）。
pub fn full_label(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().to_string()
}
pub fn tab_label(path: &Path) -> String { let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy(); let mut label: String = name.chars().take(8).collect(); if name.chars().count() > 8 { label.push('…'); } label }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn welcome_and_tray_icon_default_on_and_persist_off() {
        let s = Settings::default();
        assert!(s.show_welcome && s.tray_icon);
        let mut parsed: Settings = serde_json::from_str("{}").unwrap();
        assert!(parsed.show_welcome && parsed.tray_icon, "老配置缺字段时也要默认开启");

        // 0.1.351 存过 corner_badge 的老配置要能无缝读进 tray_icon。
        let legacy: Settings = serde_json::from_str(r#"{"corner_badge": false}"#).unwrap();
        assert!(!legacy.tray_icon, "旧 corner_badge 字段应作为别名兼容");

        parsed.show_welcome = false;
        parsed.tray_icon = false;
        let json = serde_json::to_string(&parsed).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert!(!back.show_welcome, "勾了下次不再显示后要落盘为 false");
        assert!(!back.tray_icon, "托盘常驻关闭状态也要能保存");
    }

    /// 多个写者并发 `save()`（UI 线程 + 后台文件任务各自持有的 `Store`）
    /// 不能把配置写坏，也不能留下临时文件。
    #[test]
    fn concurrent_saves_never_corrupt_settings() {
        let root = std::env::temp_dir().join(format!("cubby-gpui-save-{}", unique_id()));
        fs::create_dir_all(&root).unwrap();
        let config = root.join("config");
        let file = root.join("a.txt");
        fs::write(&file, b"x").unwrap();

        let mut handles = Vec::new();
        for _ in 0..8 {
            let config = config.clone();
            let path = file.clone();
            handles.push(std::thread::spawn(move || {
                let mut store = Store::open(config).unwrap();
                for _ in 0..25 {
                    // `favorite` 每次都会 save()，等于 8 个写者各写 25 次。
                    store.favorite(&path).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        // 正式文件必须仍然可解析、内容完整。
        let reopened = Store::open(config.clone()).unwrap();
        assert_eq!(reopened.settings.favorites, vec![file.clone()]);
        let leftovers: Vec<String> = fs::read_dir(&config)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".pending"))
            .collect();
        assert!(leftovers.is_empty(), "残留临时文件：{leftovers:?}");
        let _ = fs::remove_dir_all(root);
    }

    /// 正式文件损坏时回退到上一版备份，而不是让整个配置不可读。
    #[test]
    fn falls_back_to_backup_when_settings_corrupt() {
        let root = std::env::temp_dir().join(format!("cubby-gpui-bak-{}", unique_id()));
        fs::create_dir_all(&root).unwrap();
        let config = root.join("config");
        let file = root.join("a.txt");
        fs::write(&file, b"x").unwrap();
        {
            let mut store = Store::open(config.clone()).unwrap();
            store.favorite(&file).unwrap(); // 第一次写入 settings.json
            store.save().unwrap(); // 第二次写入：覆盖前留下 .bak
        }
        assert!(config.join("settings.json.bak").exists(), "覆盖前应留下备份");
        fs::write(config.join("settings.json"), b"{ this is not json").unwrap();
        let recovered = Store::open(config.clone()).unwrap();
        assert_eq!(recovered.settings.favorites, vec![file.clone()], "应从备份恢复收藏");
        let _ = fs::remove_dir_all(root);
    }

    /// 合并只做差集：老的（缩略图/尺寸都在里面）原样留着，新增补进来，消失的只报路径。
    #[test]
    fn merge_entries_keeps_existing_and_reports_delta() {
        let mk = |name: &str, size: u64| Entry {
            path: PathBuf::from(format!("/tmp/{name}")),
            name: name.to_string(),
            dir: false,
            size,
            modified: 0,
            kind: serpent_core::MediaKind::Image,
            sequence: None,
        };
        let previous = vec![mk("a", 1), mk("b", 2), mk("c", 3)];
        // 磁盘上现在是 a（内容变了）、c、d
        let fresh = vec![mk("a", 9), mk("c", 3), mk("d", 4)];
        let (merged, added, gone) = merge_entries(previous, fresh);
        assert_eq!(merged.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["a", "c", "d"]);
        // a 复用了旧对象（size 还是 1），说明没有整条替换
        assert_eq!(merged[0].size, 1);
        assert_eq!(added, 1);
        assert_eq!(gone, vec![PathBuf::from("/tmp/b")]);
    }
    fn fixture() -> (PathBuf, Store, PathBuf) { let root = std::env::temp_dir().join(format!("cubby-gpui-test-{}", unique_id())); fs::create_dir_all(&root).unwrap(); let p = root.join("红色图片.txt"); fs::write(&p, b"fixture-only").unwrap(); let store = Store::open(root.join("config")).unwrap(); (root, store, p) }
    #[test] fn trash_entries_show_original_names() {
        let (root, mut s, p) = fixture();
        s.favorite(&p).unwrap();
        s.remove_link(&p, TrashKind::Favorite).unwrap();
        let entries = trash_entries(&s.settings.trash);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "红色图片.txt", "卡片要显示原来的文件名，不是加了 id 前缀的那份");
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn files_become_smart_links_not_favorites() {
        let (root, mut s, p) = fixture(); // p 是**文件**
        // 文件加入收藏 → 智能文件夹里的链接，绝不进 favorites
        let name = s.link_file(&p, None).unwrap();
        assert_eq!(name, "收藏");
        assert!(s.settings.favorites.is_empty(), "收藏夹只放文件夹");
        assert_eq!(s.settings.smart[0].items, vec![p.clone()]);
        assert!(p.exists(), "链接不能动磁盘文件");
        // 指定智能文件夹
        s.smart_add("素材", None).unwrap();
        s.link_file(&p, Some("素材")).unwrap();
        assert_eq!(s.settings.smart[1].items.len(), 1);
        assert!(s.settings.favorites.is_empty());
        // 旧数据迁移：收藏夹里的文件挪到智能文件夹
        s.settings.favorites.push(p.clone());
        assert_eq!(s.move_file_favorites_to_smart(), 1);
        assert!(s.settings.favorites.is_empty());
        assert!(p.exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[test] fn favorite_purge_never_deletes_source() { let (root, mut s, p)=fixture(); s.favorite(&p).unwrap(); s.remove_link(&p,TrashKind::Favorite).unwrap(); let id=s.settings.trash[0].id.clone(); s.purge(&id).unwrap(); assert_eq!(fs::read(&p).unwrap(),b"fixture-only"); assert!(s.settings.favorites.is_empty()); fs::remove_dir_all(root).unwrap(); }
    #[test] fn smart_purge_never_deletes_source() { let (root,mut s,p)=fixture(); s.settings.smart.push(SmartFolder{name:"测试".into(),items:vec![p.clone()],group:None,icon:None}); s.remove_link(&p,TrashKind::Smart("测试".into())).unwrap(); let id=s.settings.trash[0].id.clone(); s.purge(&id).unwrap(); assert!(p.exists()); fs::remove_dir_all(root).unwrap(); }
    #[test]
    fn download_asset_recycles_without_exposing_config() {
        let (root,mut store,_)=fixture();
        let inbox=store.root.join(crate::capture::FOLDER_NAME);
        fs::create_dir_all(&inbox).unwrap();
        let path=inbox.join("素材.png");
        fs::write(&path,b"test").unwrap();
        store.trash_file(&path).unwrap();
        assert!(!path.exists());
        assert!(store.trash_file(&inbox).is_err());
        assert!(store.trash_file(&store.root.join("settings.json")).is_err());
        store.restore(&store.settings.trash[0].id.clone()).unwrap();
        assert_eq!(fs::read(path).unwrap(),b"test");
        fs::remove_dir_all(root).unwrap();
    }
    #[test] fn file_roundtrip_and_collision() { let (root,mut s,p)=fixture(); s.trash_file(&p).unwrap(); assert!(!p.exists()); let id=s.settings.trash[0].id.clone(); fs::write(&p,b"collision").unwrap(); assert!(s.restore(&id).is_err()); assert_eq!(fs::read(&p).unwrap(),b"collision"); fs::remove_file(&p).unwrap(); s.restore(&id).unwrap(); assert_eq!(fs::read(&p).unwrap(),b"fixture-only"); assert!(s.settings.trash.is_empty()); fs::remove_dir_all(root).unwrap(); }
    #[test] fn link_restore_persists() { let (root,mut s,p)=fixture(); s.favorite(&p).unwrap(); s.remove_link(&p,TrashKind::Favorite).unwrap(); s.restore(&s.settings.trash[0].id.clone()).unwrap(); assert_eq!(Store::open(s.root.clone()).unwrap().settings.favorites,vec![p]); fs::remove_dir_all(root).unwrap(); }
    #[test] fn recursive_files_keep_nested_entries_without_directories(){let(root,_,_)=fixture();let deep=root.join("a/b");fs::create_dir_all(&deep).unwrap();fs::write(deep.join("deep.txt"),b"nested").unwrap();let files=descendant_files(&root.join("a"));assert_eq!(files.len(),1);assert_eq!(files[0].name,"deep.txt");assert!(!files[0].dir);fs::remove_dir_all(root).unwrap();}
    #[test] fn legacy_settings_defaults_and_icon_volume_roundtrip(){let(root,mut s,p)=fixture();let defaults:Settings=serde_json::from_str(r#"{"dark":true,"roots":[]}"#).unwrap();assert_eq!(defaults.volume,0.8);assert!(!defaults.muted);s.settings.folder_icons.insert(p.clone(),"camera".into());s.settings.folder_colors.insert(p.clone(),0xe8a33d);s.settings.volume=0.46;s.settings.muted=true;s.save().unwrap();let loaded=Store::open(s.root.clone()).unwrap().settings;assert_eq!(loaded.folder_icons[&p],"camera");assert_eq!(loaded.folder_colors[&p],0xe8a33d);assert_eq!(loaded.volume,0.46);assert!(loaded.muted);fs::remove_dir_all(root).unwrap();}
    #[test] fn history_branches() { let mut t=Tab::new("a".into()); t.navigate("b".into()); t.back(); t.navigate("c".into()); t.forward(); assert_eq!(t.path(),Path::new("c")); assert_eq!(t.history.len(),2); }

    /// 「展开序列」标签（用户 2026-12-08）：标题用序列名；一旦导航到目录就退回普通标签，
    /// 否则会留下一个"标签写着序列名、内容却是目录"的怪状态。
    #[test]
    fn expanded_sequence_tab_labels_and_resets_on_navigate() {
        let mut t = Tab::new("F:/tex".into());
        t.frames = Some(("tex_0001-0004.png".into(), vec!["F:/tex/tex_0001.png".into()]));
        assert_eq!(t.label(), "tex_0001-0004.png");
        assert_eq!(t.path(), Path::new("F:/tex"), "路径语义仍是序列所在目录");
        t.navigate("F:/other".into());
        assert!(t.frames.is_none(), "导航到目录必须清掉展开状态");
        assert_ne!(t.label(), "tex_0001-0004.png");
    }
    #[test] fn chinese_query_and_tab_label() { let (root,_,p)=fixture(); let e=Entry::read(p).unwrap(); assert!(matches(&e,"红色 图片")); assert!(!matches(&e,"蓝色")); assert_eq!(tab_label(Path::new("一二三四五六七八九")),"一二三四五六七八…"); fs::remove_dir_all(root).unwrap(); }
    #[test] fn preview_retains_original_pixels() {let(root,_,_)=fixture();let path=root.join("original.png");let pixels=image::RgbaImage::from_fn(1537,913,|x,y|image::Rgba([(x%251)as u8,(y%253)as u8,197,255]));pixels.save(&path).unwrap();let decoded=decode_preview(&path).unwrap();assert_eq!(decoded.dimensions(),(1537,913));assert_eq!(decoded.get_pixel(1234,800),pixels.get_pixel(1234,800));fs::remove_dir_all(root).unwrap();}
    #[test] fn folder_creation_rejects_escape_and_collision(){let(root,_,_)=fixture();for name in ["../escape","a/b","a\\b","CON","LPT1.txt","bad.","bad "," "]{assert!(create_folder(&root,name).is_err(),"{name}");}let path=create_folder(&root,"新目录").unwrap();assert!(path.is_dir());assert!(create_folder(&root,"新目录").is_err());fs::remove_dir_all(root).unwrap();}
    #[test] fn new_folder_name_skips_taken_names(){let(root,_,_)=fixture();assert_eq!(next_folder_name(&root),"新建文件夹");fs::create_dir(root.join("新建文件夹")).unwrap();assert_eq!(next_folder_name(&root),"新建文件夹 (2)");fs::create_dir(root.join("新建文件夹 (2)")).unwrap();assert_eq!(next_folder_name(&root),"新建文件夹 (3)");fs::remove_dir_all(root).unwrap();}
    #[test] fn smart_links_roundtrip_and_deduplicate(){let(root,mut s,p)=fixture();s.smart_add("素材",Some(&p)).unwrap();s.smart_add("素材",Some(&p)).unwrap();assert_eq!(s.settings.smart[0].items.len(),1);s.remove_link(&p,TrashKind::Smart("素材".into())).unwrap();s.restore(&s.settings.trash[0].id.clone()).unwrap();assert_eq!(Store::open(s.root.clone()).unwrap().settings.smart[0].items,vec![p.clone()]);assert!(p.exists());fs::remove_dir_all(root).unwrap();}
    #[test] fn invalid_preview_returns_error() {let(root,_,path)=fixture();assert!(decode_preview(&path).is_err());fs::remove_dir_all(root).unwrap();}
    #[test] fn keyboard_selection_clamps_and_handles_empty() {assert_eq!(selection_step(None,0,1),None);assert_eq!(selection_step(None,8,1),Some(0));assert_eq!(selection_step(None,8,-1),Some(7));assert_eq!(selection_step(Some(2),8,-4),Some(0));assert_eq!(selection_step(Some(6),8,4),Some(7));}
    #[test] fn config_roundtrip_stays_in_its_root() {let(root,mut s,p)=fixture();s.settings.roots.push(root.clone());s.favorite(&p).unwrap();s.settings.dark=false;s.save().unwrap();let loaded=Store::open(s.root.clone()).unwrap();assert!(!loaded.settings.dark);assert_eq!(loaded.settings.favorites,vec![p]);assert!(root.join("config/settings.json").is_file());assert!(!root.join("settings.json").exists());fs::remove_dir_all(root).unwrap();}
    #[test]
    fn config_migration_copies_tree_and_lru_drops_oldest_thumbs() {
        let root = std::env::temp_dir().join(format!("cubby-mig-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let from = root.join("old"); let to = root.join("new");
        fs::create_dir_all(from.join("thumbs")).unwrap();
        fs::write(from.join("settings.json"), b"{}").unwrap();
        fs::write(from.join("thumbs/a.png"), b"aaaa").unwrap();
        assert!(copy_tree(&from, &to).unwrap() > 0);
        assert_eq!(fs::read(to.join("settings.json")).unwrap(), b"{}");
        assert_eq!(fs::read(to.join("thumbs/a.png")).unwrap(), b"aaaa");
        // 三张 1MB，上限 2MB：应淘汰最旧两张，留最新那张。
        let dir = to.join("thumbs");
        let base = SystemTime::now() - std::time::Duration::from_secs(300);
        for (i, name) in ["b.png", "c.png", "d.png"].iter().enumerate() {
            let p = dir.join(name);
            let mut f = fs::File::create(&p).unwrap();
            std::io::Write::write_all(&mut f, &vec![b'x'; 1024 * 1024]).unwrap();
            let t = base + std::time::Duration::from_secs(i as u64 * 60);
            f.set_times(fs::FileTimes::new().set_modified(t)).unwrap();
        }
        let left = enforce_thumb_limit(&dir, 2);
        assert!(left <= 2 * 1024 * 1024, "left={left}");
        assert!(dir.join("d.png").exists(), "最新的缩略图应保留");
        fs::remove_dir_all(root).unwrap();
    }

}

#[cfg(test)]
mod scan_bench {
    use super::*;
    use std::time::Instant;

    fn synthetic(count: usize) -> Vec<Entry> {
        (0..count)
            .map(|i| Entry {
                path: PathBuf::from(format!("C:/assets/file_{i:06}.png")),
                name: format!("file_{i:06}.png"),
                dir: false,
                size: (i as u64 * 7919) % 5_000_000,
                modified: 1_700_000_000 + (i as u64 % 100_000),
                kind: serpent_core::MediaKind::Image,
                sequence: None,
            })
            .collect()
    }

    /// 手动跑：`cargo test -p cubby-gpui bench_sort_67k -- --ignored --nocapture`
    ///
    /// 这是「打开显示子文件夹内容、点进大目录就卡住」的直接度量：这段排序以前
    /// 在 UI 线程上跑，67k 条要好几秒 —— 期间一帧都出不来。
    #[test]
    #[ignore]
    fn bench_sort_67k() {
        for key in [SortKey::Name, SortKey::Size, SortKey::Modified, SortKey::Kind] {
            let mut list = synthetic(67_000);
            let started = Instant::now();
            sort_entries(&mut list, key, false);
            println!("sort_entries {:?} 67k -> {:?}", key, started.elapsed());
        }
    }

    /// 取消要够快：新的一代一开始，旧 worker 应该在下一个检查点就退出。
    #[test]
    #[ignore]
    fn bench_descendant_cancel() {
        let root = std::env::temp_dir().join("cubby-scan-bench");
        for d in 0..40 {
            let dir = root.join(format!("d{d}"));
            fs::create_dir_all(&dir).ok();
            for f in 0..20 {
                fs::write(dir.join(format!("f{f}.txt")), b"x").ok();
            }
        }
        let started = Instant::now();
        let all = descendant_files(&root);
        println!("descendant_files 40x20 -> {:?}, {} 个", started.elapsed(), all.len());

        let started = Instant::now();
        let cancelled = descendant_files_while(&root, || false);
        println!("被取消的遍历 -> {:?}, 结果={:?}", started.elapsed(), cancelled.is_some());
        assert!(cancelled.is_none());
        fs::remove_dir_all(&root).ok();
    }
}
#[cfg(test)]
mod filter_bench {
    use super::*;
    use std::time::Instant;

    /// 手动跑：`cargo test -p cubby-gpui bench_matches_67k -- --ignored --nocapture`
    ///
    /// `visible` 每帧都要重算一遍，这个数字直接决定大目录下滚动的顺滑程度。
    #[test]
    #[ignore]
    fn bench_matches_67k() {
        let entries: Vec<Entry> = (0..67_000)
            .map(|i| Entry {
                path: PathBuf::from(format!("C:/assets/file_{i:06}.png")),
                name: format!("file_{i:06}.png"),
                dir: false,
                size: i as u64,
                modified: 0,
                kind: serpent_core::MediaKind::Image,
                sequence: None,
            })
            .collect();
        for query in ["", "file_01", "png"] {
            let started = Instant::now();
            let hit = entries.iter().filter(|e| matches(e, query)).count();
            println!("matches {query:?} 67k -> {:?}（命中 {hit}）", started.elapsed());
        }
    }

    #[test]
    fn case_insensitive_matching_still_works() {
        let entry = Entry {
            path: PathBuf::from("C:/a/Hero_Render_v2.PNG"),
            name: "Hero_Render_v2.PNG".into(),
            dir: false,
            size: 0,
            modified: 0,
            kind: serpent_core::MediaKind::Image,
            sequence: None,
        };
        assert!(matches(&entry, "hero"));
        assert!(matches(&entry, "RENDER"));
        assert!(matches(&entry, "hero render"));
        assert!(matches(&entry, ""));
        assert!(!matches(&entry, "nope"));
        assert!(!matches(&entry, "hero nope"));
        // 中文名：按原样匹配。
        let cjk = Entry { name: "纳米压痕_最终版.ai".into(), ..entry };
        assert!(matches(&cjk, "纳米"));
        assert!(matches(&cjk, "压痕_最终"));
    }
}
#[cfg(test)]
mod lut_reference_settings_tests {
    use super::*;

    /// 旧配置文件里没有 `lut_reference` 这个键，必须照常加载成「用内置参考图」。
    ///
    /// 直接删掉默认配置序列化出来的那个键来模拟老配置：不依赖 Settings 里
    /// 其它字段有没有 `serde(default)`。
    #[test]
    fn missing_key_falls_back_to_builtin_reference() {
        let mut value = serde_json::to_value(Settings::default()).expect("默认配置该能序列化");
        value.as_object_mut().expect("是对象").remove("lut_reference");
        let settings: Settings = serde_json::from_value(value).expect("老配置该能读");
        assert!(settings.lut_reference.is_none());
    }

    #[test]
    fn custom_reference_path_round_trips() {
        let mut settings = Settings::default();
        settings.lut_reference = Some(PathBuf::from("C:/refs/my-reference.png"));
        let text = serde_json::to_string(&settings).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.lut_reference, Some(PathBuf::from("C:/refs/my-reference.png")));
    }
}

#[cfg(test)]
mod capture_folder_tests {
    use super::*;

    /// 浏览器抓取（0.1.300）：启动时建好「下载」文件夹并加入收藏夹，重复调用不重复收藏。
    #[test]
    fn ensure_download_folder_creates_and_favorites_once() {
        let root = std::env::temp_dir().join(format!("cubby-download-fav-{}", unique_id()));
        let mut store = Store::open(root.join("config")).unwrap();
        let dir = root.join("Downloads").join("下载");
        let first = store.ensure_download_folder(&dir).unwrap();
        assert!(dir.is_dir());
        assert_eq!(store.settings.favorites.len(), 1);
        assert!(store.settings.favorites[0].is_dir());
        let second = store.ensure_download_folder(&dir).unwrap();
        assert_eq!(first, second);
        assert_eq!(store.settings.favorites.len(), 1, "重复调用不能重复收藏");
        // 默认图标：托盘+箭头；用户手动改过就不能被覆盖
        assert_eq!(store.settings.folder_icons.get(&second).map(String::as_str), Some("download-tray"));
        store.settings.folder_icons.insert(second.clone(), "my-icon".into());
        let third = store.ensure_download_folder(&dir).unwrap();
        assert_eq!(third, second);
        assert_eq!(store.settings.folder_icons.get(&third).map(String::as_str), Some("my-icon"));
        // 重新打开配置也还在
        let reopened = Store::open(root.join("config")).unwrap();
        assert_eq!(reopened.settings.favorites.len(), 1);
        let _ = fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod sidecar_tests {
    use super::*;

    #[test]
    fn sidecar_hides_from_read_dir_and_survives_folder_move() {
        let root = std::env::temp_dir().join(format!("cubby-sidecar-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cfg1 = root.join("cfg1");
        let folder_a = root.join("diskA").join("素材包");
        fs::create_dir_all(&folder_a).unwrap();
        fs::write(folder_a.join("mamin.mp4"), b"video-a").unwrap();
        fs::write(folder_a.join("cover.png"), b"png-a").unwrap();

        let pa = folder_a.join("mamin.mp4");
        {
            let mut s = Store::open(cfg1.clone()).unwrap();
            s.settings.ratings.insert(pa.clone(), 4);
            s.settings.tags.insert(pa.clone(), vec!["场景".to_string(), "写实".to_string()]);
            s.settings.notes.insert(pa.clone(), "首镜要用这版".to_string());
            s.settings.sources.insert(pa.clone(), "https://example.com/a".to_string());
            // 同目录另一个文件也打标签，验证不会互相覆盖。
            s.settings.tags.insert(folder_a.join("cover.png"), vec!["封面".to_string()]);
            s.save().unwrap();
        }

        // 侧车文件真实存在，但 read_dir（Cubby 列表/递归搜索入口）看不到它。
        assert!(folder_a.join(SIDECAR_NAME).is_file(), "侧车文件应写入素材同目录");
        let listed = read_dir(&folder_a).unwrap();
        assert!(listed.iter().all(|e| e.name != SIDECAR_NAME), "Cubby 目录列表里不应出现侧车文件");
        assert_eq!(listed.len(), 2);

        // 模拟移动硬盘拔到别的盘（目录路径完全变了，但文件和隐藏侧车一起拷过去）。
        let folder_b = root.join("diskB").join("搬走后的目录");
        fs::create_dir_all(&folder_b).unwrap();
        for name in ["mamin.mp4", "cover.png", SIDECAR_NAME] {
            fs::copy(folder_a.join(name), folder_b.join(name)).unwrap();
        }

        // 在另一台电脑/全新配置（全局 settings.json 里完全没有这些信息）下打开新目录：
        let mut fresh = Store::open(root.join("cfg2")).unwrap();
        assert!(fresh.settings.ratings.is_empty());
        let entries = read_dir(&folder_b).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(fresh.sync_sidecars_for_entries(&entries), "节流入口首次调用应读取到新目录侧车");
        let pb = folder_b.join("mamin.mp4");
        assert_eq!(fresh.settings.ratings.get(&pb).copied(), Some(4));
        assert_eq!(fresh.settings.tags.get(&pb).cloned(), Some(vec!["场景".to_string(), "写实".to_string()]));
        assert_eq!(fresh.settings.notes.get(&pb).map(String::as_str), Some("首镜要用这版"));
        assert_eq!(fresh.settings.sources.get(&pb).map(String::as_str), Some("https://example.com/a"));
        assert_eq!(fresh.settings.tags.get(&folder_b.join("cover.png")).cloned(), Some(vec!["封面".to_string()]));

        // 清空 a 的备注后保存，侧车里 a 的 note 消失，但其他标签和别的文件仍在。
        fresh.settings.notes.remove(&pb);
        fresh.save().unwrap();
        let on_disk = read_sidecar_map(&folder_b);
        let fa = on_disk.get("mamin.mp4").expect("a.mp4 仍保留评分与标签");
        assert_eq!(fa.note, "");
        assert_eq!(fa.rating, 4);
        assert!(on_disk.get("cover.png").is_some(), "另一文件标签不能被误删");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn first_sidecar_sync_mirrors_existing_global_metadata() {
        let root = std::env::temp_dir().join(format!("cubby-sidecar-mirror-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let folder = root.join("素材");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("old.mp4"), b"x").unwrap();

        let mut s = Store::open(root.join("cfg")).unwrap();
        // 模拟旧版只存到全局 settings.json 的标签/评分（还没手动 save 过）。
        let p = folder.join("old.mp4");
        s.settings.ratings.insert(p.clone(), 3);
        s.settings.tags.insert(p.clone(), vec!["旧标签".to_string()]);
        let entries = read_dir(&folder).unwrap();
        s.sync_sidecars_for_entries(&entries);
        assert!(folder.join(SIDECAR_NAME).is_file(), "首次侧车同步应自动把旧元数据镜像到目录侧车");
        assert_eq!(read_sidecar_map(&folder).get("old.mp4").map(|m| m.rating), Some(3));

        let _ = fs::remove_dir_all(&root);
    }
}