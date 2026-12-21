//! 图片序列：把目录里连续编号的一批图折叠成一条「序列」。
//!
//! 从 egui 版 `sequence.rs` 搬过来，改用本 crate 的 `backend::Entry`。
//! 3D / 合成素材常常是 `tex_01611.png … tex_01621.png` 这么一长串，一张张平铺
//! 既看不到动画也会淹掉目录，所以列目录之后合并成一条（双击就播）。
//! 序列条目的 `path` 是首帧，磁盘上没有「序列」这个文件；所有会写磁盘的操作
//! 都要先走 [`crate::Root`] 的 `expand_paths` 展开成全部帧，别只删首帧。

use std::{collections::{BTreeMap, HashMap, HashSet}, path::PathBuf, sync::Arc};

use serpent_core::media::{detect_media_type, MediaKind};

use crate::backend::Entry;

/// 至少几帧才算序列。两张连续编号的图更像「同一张图的两个版本」，不折叠。
pub const MIN_FRAMES: usize = 3;
/// 序列默认播放帧率（egui 版查看器里也是 24）。
pub const DEFAULT_FPS: f32 = 24.0;

/// 一段连续编号的图片序列。
#[derive(Debug, Clone)]
pub struct Sequence {
    pub dir: PathBuf,
    pub prefix: String,
    pub suffix: String,
    pub ext: String,
    /// 首/末帧的编号（i32）。目前只有测试在读，留给「按编号跳帧」这类功能；
    /// 名字拼接走的是下面的 `*_digits`（要保留前导零和负号原样）。
    #[allow(dead_code)]
    pub first_num: i32,
    #[allow(dead_code)]
    pub last_num: i32,
    /// 首帧的数字串（含前导零 / 负号），名字要照原样拼回去。
    first_digits: String,
    last_digits: String,
    /// 帧文件，按编号升序。
    pub files: Vec<PathBuf>,
}

impl Sequence {
    pub fn frames(&self) -> usize { self.files.len() }
    pub fn name(&self) -> String {
        format!(
            "{}{}-{}{}{}",
            self.prefix,
            self.first_digits,
            self.last_digits,
            self.suffix,
            if self.ext.is_empty() { String::new() } else { format!(".{}", self.ext) }
        )
    }
    /// 卡片缩略图用中间帧：动画中段比首帧更能代表这段素材。
    pub fn middle(&self) -> Option<&PathBuf> { self.files.get(self.files.len() / 2) }
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    }
}

/// 取名字里最后一段连续数字，连同它在 stem 里的起点。
fn digits_tail(stem: &str) -> Option<(usize, &str)> {
    let bytes = stem.as_bytes();
    let mut end = None;
    for index in (0..bytes.len()).rev() {
        if bytes[index].is_ascii_digit() { end = Some(index + 1); break; }
    }
    let end = end?;
    let mut start = end;
    while start > 0 && bytes[start - 1].is_ascii_digit() { start -= 1; }
    Some((start, &stem[start..end]))
}

struct Parsed {
    prefix: String,
    suffix: String,
    ext: String,
    digits: String,
    num: i32,
}

fn parse(name: &str) -> Option<Parsed> {
    let (stem, ext) = split_ext(name);
    let (start, digits) = digits_tail(stem)?;
    // 数字前面紧挨着的 `-` 是负号（`tex_-005.png` = -5）；`tex_1-5.png`
    // 这种范围写法前一位是数字，不能当符号。
    let negative = start > 0
        && stem.as_bytes()[start - 1] == b'-'
        && !(start >= 2 && stem.as_bytes()[start - 2].is_ascii_digit());
    let magnitude: i32 = digits.parse().ok()?;
    let (num, prefix_end, text) = if negative {
        (-magnitude, start - 1, format!("-{digits}"))
    } else {
        (magnitude, start, digits.to_string())
    };
    Some(Parsed {
        prefix: stem[..prefix_end].to_string(),
        suffix: stem[start + digits.len()..].to_string(),
        ext: ext.trim_start_matches('.').to_string(),
        digits: text,
        num,
    })
}

/// 序列条目的总大小 / 最后修改时间（Unix 秒）。
fn sequence_stats(files: &[PathBuf]) -> (u64, u64) {
    let mut size = 0u64;
    let mut modified = 0u64;
    for path in files {
        if let Ok(meta) = std::fs::metadata(path) {
            size += meta.len();
            modified = modified.max(
                meta.modified().ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs()),
            );
        }
    }
    (size, modified)
}

fn from_sequence(sequence: Arc<Sequence>) -> Entry {
    let (size, modified) = sequence_stats(&sequence.files);
    let path = sequence.files.first().cloned().unwrap_or_else(|| sequence.dir.clone());
    Entry {
        path, name: sequence.name(), dir: false, size, modified,
        // 折叠只发生在图片上，序列条目的类型固定是图片。
        kind: MediaKind::Image, sequence: Some(sequence),
    }
}

/// 把 `entries` 里连续编号的图片折叠成序列条目。
///
/// 规则：同一目录内、只认图片、前缀和后缀（含扩展名）都相同、编号严格 +1
/// 连续、至少 `min_frames` 帧。断开就切成两段。
pub fn collapse(entries: Vec<Entry>, min_frames: usize) -> Vec<Entry> {
    let min_frames = min_frames.max(1);
    let mut groups: BTreeMap<(String, String, String), Vec<(i32, usize)>> = BTreeMap::new();
    let mut parsed: HashMap<usize, Parsed> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if entry.dir || entry.sequence.is_some() || detect_media_type(&entry.name) != MediaKind::Image { continue; }
        let Some(info) = parse(&entry.name) else { continue };
        let key = (
            entry.path.parent().map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_default(),
            info.prefix.to_lowercase(),
            format!("{}.{}", info.suffix.to_lowercase(), info.ext.to_lowercase()),
        );
        groups.entry(key).or_default().push((info.num, index));
        parsed.insert(index, info);
    }

    let mut produced: HashMap<usize, Arc<Sequence>> = HashMap::new();
    let mut consumed: HashSet<usize> = HashSet::new();
    for group in groups.values_mut() {
        group.sort_by_key(|(num, _)| *num);
        let mut start = 0usize;
        while start < group.len() {
            let mut end = start + 1;
            while end < group.len() && group[end].0 == group[end - 1].0 + 1 { end += 1; }
            if end - start >= min_frames {
                let slice = &group[start..end];
                let first = &parsed[&slice[0].1];
                let last = &parsed[&slice[slice.len() - 1].1];
                let files: Vec<PathBuf> = slice.iter().map(|(_, i)| entries[*i].path.clone()).collect();
                let dir = entries[slice[0].1].path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
                produced.insert(slice[0].1, Arc::new(Sequence {
                    dir,
                    prefix: first.prefix.clone(),
                    suffix: first.suffix.clone(),
                    ext: first.ext.clone(),
                    first_num: first.num,
                    last_num: last.num,
                    first_digits: first.digits.clone(),
                    last_digits: last.digits.clone(),
                    files,
                }));
                for (_, index) in slice { consumed.insert(*index); }
            }
            start = end;
        }
    }
    if produced.is_empty() { return entries; }
    let mut result = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        if let Some(sequence) = produced.get(&index) {
            result.push(from_sequence(sequence.clone()));
        } else if !consumed.contains(&index) {
            result.push(entry);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> Entry {
        Entry {
            path: PathBuf::from(format!(r"F:\seq\{name}")),
            name: name.to_string(), dir: false, size: 1, modified: 0,
            kind: detect_media_type(name), sequence: None,
        }
    }

    #[core::prelude::v1::test]
    fn collapses_only_strict_runs() {
        let entries: Vec<Entry> = ["tex_0001.png", "tex_0002.png", "tex_0003.png", "tex_0007.png", "other.txt"]
            .iter().map(|n| entry(n)).collect();
        let out = collapse(entries, MIN_FRAMES);
        let seq = out.iter().find(|e| e.sequence.is_some()).expect("应折成序列");
        assert_eq!(seq.sequence.as_ref().unwrap().frames(), 3);
        assert_eq!(seq.sequence.as_ref().unwrap().name(), "tex_0001-0003.png");
        assert_eq!(out.len(), 3);
    }

    #[core::prelude::v1::test]
    fn keeps_zero_padding_and_negative_numbers() {
        let out = collapse(
            vec![entry("a_-002.png"), entry("a_-001.png"), entry("a_000.png"), entry("a_001.png")],
            MIN_FRAMES,
        );
        let seq = &out[0].sequence.as_ref().unwrap();
        assert_eq!(seq.first_num, -2);
        assert_eq!(seq.last_num, 1);
        assert_eq!(seq.name(), "a_-002-001.png");
    }

    #[core::prelude::v1::test]
    fn two_frames_are_not_a_sequence() {
        let out = collapse(vec![entry("b_1.png"), entry("b_2.png")], MIN_FRAMES);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|e| e.sequence.is_none()));
    }
}
