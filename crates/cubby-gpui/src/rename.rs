//! 批量重命名（纯计算部分）。
//!
//! 玩法对齐 PowerToys 的 PowerRename：查找 / 替换（可选正则、可选区分大小写）、
//! 序号、大小写转换、扩展名保持不动，**先预览后执行**。改名不可逆，没有预览
//! 的批量改名不能上。
//!
//! 这段逻辑与 egui 版 `crates/cubby/src/rename.rs` 里 `plan()` 那半部分逐行对齐
//! （那一份跟着 egui 的 `crate::*` 走，没法直接 `#[path]` 共享），规则语义必须一致：
//! 同一个想法在两个前端得到同一批新名字，否则用户切界面会被吓一跳。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 大小写转换。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CaseMode {
    #[default]
    Keep,
    Lower,
    Upper,
    /// 每个词首字母大写（按空格、下划线、连字符、点分词）。
    Title,
}

impl CaseMode {
    pub const ALL: [CaseMode; 4] = [CaseMode::Keep, CaseMode::Lower, CaseMode::Upper, CaseMode::Title];

    pub fn label(self) -> &'static str {
        match self {
            Self::Keep => "不变",
            Self::Lower => "全小写",
            Self::Upper => "全大写",
            Self::Title => "首字母大写",
        }
    }

    fn apply(self, text: &str) -> String {
        match self {
            Self::Keep => text.to_string(),
            Self::Lower => text.to_lowercase(),
            Self::Upper => text.to_uppercase(),
            Self::Title => text
                .split(|c: char| c == ' ' || c == '_' || c == '-' || c == '.')
                .map(|word| {
                    let mut chars = word.chars();
                    match chars.next() {
                        Some(first) => {
                            first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                        }
                        None => String::new(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

/// 序号放在名字前面还是后面。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum NumberPos {
    #[default]
    Before,
    After,
}

impl NumberPos {
    pub fn label(self) -> &'static str {
        match self {
            Self::Before => "前缀",
            Self::After => "后缀",
        }
    }
}

/// 一套重命名规则。
#[derive(Clone, Debug, PartialEq)]
pub struct RenameRule {
    /// 要查找的文字；开了正则就按正则解释。
    pub find: String,
    /// 替换成什么。开了正则时可以用 `$1` 引用捕获组。
    pub replace: String,
    pub regex: bool,
    pub case_sensitive: bool,
    /// 扩展名不参与改名。
    pub keep_ext: bool,
    pub case: CaseMode,
    pub numbered: bool,
    pub number_start: i32,
    pub number_pad: usize,
    pub number_pos: NumberPos,
    /// 序号与名字之间的分隔符。
    pub number_sep: String,
}

impl Default for RenameRule {
    fn default() -> Self {
        Self {
            find: String::new(),
            replace: String::new(),
            regex: false,
            case_sensitive: false,
            keep_ext: true,
            case: CaseMode::Keep,
            numbered: false,
            number_start: 1,
            number_pad: 3,
            number_pos: NumberPos::Before,
            number_sep: " ".to_string(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RenameItem {
    pub from: PathBuf,
    pub old: String,
    /// 新文件名（只有名字，不含目录）。
    pub new: String,
    /// 非空表示这一条不能执行，里面是给人看的原因。
    pub problem: Option<String>,
}

impl RenameItem {
    /// 真的要动磁盘吗（新旧相同就不用改）。
    pub fn changes(&self) -> bool {
        self.problem.is_none() && self.old != self.new
    }
}

fn split_name(name: &str, keep_ext: bool, is_dir: bool) -> (String, String) {
    if !keep_ext || is_dir {
        return (name.to_string(), String::new());
    }
    let path = Path::new(name);
    match (path.file_stem(), path.extension()) {
        (Some(stem), Some(ext)) => (
            stem.to_string_lossy().to_string(),
            format!(".{}", ext.to_string_lossy()),
        ),
        _ => (name.to_string(), String::new()),
    }
}

/// Windows 文件名里不允许出现的字符。
fn illegal_char(name: &str) -> Option<char> {
    name.chars()
        .find(|c| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (*c as u32) < 0x20)
}

/// 算出每一条的新名字，并标出冲突。
pub fn plan(paths: &[(PathBuf, bool)], rule: &RenameRule) -> Vec<RenameItem> {
    // 正则只编译一次；写错了就整批标成错误，别静默退化成字面替换。
    let pattern = if rule.regex && !rule.find.is_empty() {
        match regex::RegexBuilder::new(&rule.find)
            .case_insensitive(!rule.case_sensitive)
            .build()
        {
            Ok(regex) => Some(regex),
            Err(error) => {
                return paths
                    .iter()
                    .map(|(path, _)| RenameItem {
                        from: path.clone(),
                        old: path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default(),
                        new: String::new(),
                        problem: Some(format!("正则写错了：{error}")),
                    })
                    .collect();
            }
        }
    } else {
        None
    };

    let mut items = Vec::with_capacity(paths.len());
    for (index, (path, is_dir)) in paths.iter().enumerate() {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let (stem, ext) = split_name(&name, rule.keep_ext, *is_dir);

        // 1) 查找替换。查找为空时，替换内容直接当成新的主体 —— 这样
        //    「全部改成 hero_ + 序号」不用先去编一个正则。
        let mut base = if rule.find.is_empty() {
            if rule.replace.is_empty() { stem.clone() } else { rule.replace.clone() }
        } else if let Some(regex) = &pattern {
            regex
                .replace_all(&stem, normalize_refs(&rule.replace).as_str())
                .to_string()
        } else if rule.case_sensitive {
            stem.replace(&rule.find, &rule.replace)
        } else {
            replace_ignore_case(&stem, &rule.find, &rule.replace)
        };

        // 2) 大小写
        base = rule.case.apply(&base);

        // 3) 序号
        if rule.numbered {
            let number = rule.number_start + index as i32;
            let text = if rule.number_pad > 0 {
                format!("{:0width$}", number, width = rule.number_pad)
            } else {
                number.to_string()
            };
            base = match rule.number_pos {
                NumberPos::Before => format!("{text}{}{base}", rule.number_sep),
                NumberPos::After => format!("{base}{}{text}", rule.number_sep),
            };
        }

        let new = format!("{base}{ext}");
        let problem = if new.trim().is_empty() {
            Some("新名字是空的".to_string())
        } else if let Some(ch) = illegal_char(&new) {
            Some(format!("不能包含字符 {ch}"))
        } else {
            None
        };
        items.push(RenameItem { from: path.clone(), old: name, new, problem });
    }

    // 4) 冲突：批内撞名 + 磁盘上已有同名（且不在本批里）
    let mut seen: HashMap<(PathBuf, String), usize> = HashMap::new();
    for index in 0..items.len() {
        let dir = items[index]
            .from
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let key = (dir.clone(), items[index].new.to_lowercase());
        if let Some(previous) = seen.insert(key, index) {
            let (previous_name, current_name) = (items[previous].old.clone(), items[index].old.clone());
            let message = format!("和「{previous_name}」重名");
            if items[index].problem.is_none() {
                items[index].problem = Some(message.clone());
            }
            if items[previous].problem.is_none() {
                items[previous].problem = Some(format!("和「{current_name}」重名"));
            }
        }
        if items[index].new.is_empty() || items[index].old == items[index].new {
            continue;
        }
        let target = dir.join(&items[index].new);
        if target.exists() {
            let in_batch = items.iter().any(|item| same_file(&item.from, &target));
            if !in_batch && items[index].problem.is_none() {
                let name = items[index].new.clone();
                items[index].problem = Some(format!("{name} 已经存在"));
            }
        }
    }
    items
}

fn same_file(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// 把 `$1` / `$2` 这类单数字引用改写成 `${1}` / `${2}`。
///
/// `regex` crate 展开替换串时会**尽可能长地**吃掉名字：`$2_$1` 里它把 `2_`
/// 当成一个叫「2_」的捕获组，找不到就替换成空串 —— 用户写 `$2_$1`，看到的是
/// 「12」而不是「city_12」，而且完全没有报错。这里只在「引用后面紧跟字母或
/// 下划线」时补上花括号，`$1` 单独用、`${1}` 手写、`$12` 这种两位数引用都不动。
fn normalize_refs(replace: &str) -> String {
    let chars: Vec<char> = replace.chars().collect();
    let mut out = String::with_capacity(replace.len() + 4);
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            let followed_by_name = chars.get(j).is_some_and(|c| c.is_alphabetic() || *c == '_');
            if followed_by_name {
                out.push_str("${");
                out.extend(&chars[i + 1..j]);
                out.push('}');
            } else {
                out.extend(&chars[i..j]);
            }
            i = j;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// 大小写不敏感的替换（`str::replace` 只有敏感版）。
fn replace_ignore_case(text: &str, find: &str, replace: &str) -> String {
    if find.is_empty() {
        return text.to_string();
    }
    let haystack = text.to_lowercase();
    let needle = find.to_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(at) = haystack[cursor..].find(&needle) {
        let start = cursor + at;
        out.push_str(&text[cursor..start]);
        out.push_str(replace);
        cursor = start + needle.len();
    }
    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(names: &[&str]) -> Vec<(PathBuf, bool)> {
        names
            .iter()
            .map(|name| (PathBuf::from(format!("C:/tmp/{name}")), false))
            .collect()
    }

    #[test]
    fn literal_replace_keeps_the_extension() {
        let rule = RenameRule {
            find: "IMG".to_string(),
            replace: "hero".to_string(),
            ..RenameRule::default()
        };
        let items = plan(&files(&["IMG_001.png", "IMG_002.JPG"]), &rule);
        assert_eq!(items[0].new, "hero_001.png");
        assert_eq!(items[1].new, "hero_002.JPG");
        assert!(items.iter().all(|item| item.problem.is_none()));
    }

    #[test]
    fn regex_captures_can_be_reordered() {
        let rule = RenameRule {
            find: r"^(\d+)-(.+)$".to_string(),
            replace: "$2_$1".to_string(),
            regex: true,
            ..RenameRule::default()
        };
        let items = plan(&files(&["12-city.png"]), &rule);
        assert_eq!(items[0].new, "city_12.png");
    }

    #[test]
    fn capture_references_survive_adjacent_letters() {
        assert_eq!(normalize_refs("$2_$1"), "${2}_$1");
        assert_eq!(normalize_refs("$1"), "$1");
        assert_eq!(normalize_refs("${1}-${2}"), "${1}-${2}");
        assert_eq!(normalize_refs("$12a"), "${12}a");
        assert_eq!(normalize_refs("$12"), "$12");

        let rule = RenameRule {
            find: r"^(\d+)-(.+)$".to_string(),
            replace: "shot$1_$2".to_string(),
            regex: true,
            ..RenameRule::default()
        };
        let items = plan(&files(&["12-city.png"]), &rule);
        assert_eq!(items[0].new, "shot12_city.png");
    }

    #[test]
    fn numbering_pads_and_can_go_after_the_name() {
        let rule = RenameRule {
            find: "old".to_string(),
            replace: "shot".to_string(),
            numbered: true,
            number_start: 7,
            number_pad: 4,
            number_pos: NumberPos::After,
            number_sep: "_".to_string(),
            ..RenameRule::default()
        };
        let items = plan(&files(&["old.png", "old.png"]), &rule);
        assert_eq!(items[0].new, "shot_0007.png");
        assert_eq!(items[1].new, "shot_0008.png");
    }

    #[test]
    fn same_new_name_is_flagged_as_a_conflict() {
        let rule = RenameRule {
            replace: "same".to_string(),
            ..RenameRule::default()
        };
        let items = plan(&files(&["a.png", "b.png"]), &rule);
        assert!(items[0].problem.is_some());
        assert!(items[1].problem.is_some());
    }

    #[test]
    fn a_broken_regex_marks_everything() {
        let rule = RenameRule {
            find: "([".to_string(),
            replace: "x".to_string(),
            regex: true,
            ..RenameRule::default()
        };
        let items = plan(&files(&["a.png"]), &rule);
        assert!(items[0].problem.as_deref().unwrap_or("").contains("正则"));
    }

    #[test]
    fn case_insensitive_replace_finds_mixed_case() {
        assert_eq!(replace_ignore_case("Image_image", "IMAGE", "pic"), "pic_pic");
    }

    #[test]
    fn directories_keep_their_whole_name() {
        let items = plan(
            &[(PathBuf::from("C:/tmp/v1.2"), true)],
            &RenameRule { find: "v1.2".to_string(), replace: "v2".to_string(), ..RenameRule::default() },
        );
        assert_eq!(items[0].new, "v2");
    }
}
