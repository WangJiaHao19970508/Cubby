//! Eagle 库读取器。
//!
//! 格式（与原项目 `src/worker/eagle-library.ts` 逐条对齐）：
//!
//! ```text
//! <库根>/
//!   metadata.json            { folders: [ {id, name, description, children:[...]} ], ... }
//!   images/
//!     <itemId>.info/
//!       metadata.json        { id, name, ext, size, lastModified, annotation,
//!                              star, url, tags[], folders[], width, height, isDeleted }
//!       <name>.<ext>         源文件
//!       <name>_thumbnail.png Eagle 自己生成的预览
//! ```
//!
//! 几个容易踩的点，都在这里显式处理：
//! - `metadata.json` 与 `metadata.*` 系列是 Eagle 的备份文件，**不是素材**，
//!   选源文件时必须排除，否则会把库的元数据当成资产导入；
//! - `isDeleted: true` 的条目要跳过；
//! - 源文件优先按 `name.ext` 精确匹配，匹配不到再按「文件名与 metadata 的
//!   相关度 + 文件大小」排序挑选，兼容手工改过名的库；
//! - 预览图优先 `<name>_thumbnail.png`，退化到目录里最大的 `*thumbnail*` 文件。

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::ImportError;

/// 单个 metadata.json 的大小上限。超过就当损坏，避免把几个 GB 的日志文件读进内存。
const MAX_METADATA_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TEXT_LENGTH: usize = 10_000;
const MAX_TAG_LENGTH: usize = 255;
const MAX_URL_LENGTH: usize = 8_192;

#[derive(Debug, Clone)]
pub struct EagleFolder {
    pub folder_id: String,
    pub parent_folder_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone)]
pub struct EagleItem {
    pub item_id: String,
    pub source_path: PathBuf,
    pub thumbnail_path: Option<PathBuf>,
    pub file_name: String,
    pub byte_size: u64,
    pub modified_at_ms: Option<i64>,
    pub description: Option<String>,
    /// 0..=5，与 Serpent 的评分口径一致。
    pub rating: u8,
    pub source_url: Option<String>,
    pub tags: Vec<String>,
    pub folder_ids: Vec<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct EagleLibrary {
    pub display_name: String,
    pub root: PathBuf,
    pub folders: Vec<EagleFolder>,
    pub items: Vec<EagleItem>,
    /// 跳过的条目数（已删除 / 无源文件）。
    pub skipped: usize,
    /// 其中因数据损坏而跳过的数量。
    pub invalid: usize,
}

/// 清掉不可打印控制字符 —— 它们经不起一次可移植库的往返。
fn clean_text(value: &str, max_length: usize) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\r' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .chars()
        .take(max_length)
        .collect()
}

fn text_field(value: Option<&Value>, max_length: usize) -> String {
    value
        .and_then(Value::as_str)
        .map(|raw| clean_text(raw, max_length))
        .unwrap_or_default()
}

fn string_array(value: Option<&Value>, max_length: usize) -> Vec<String> {
    let mut seen = Vec::new();
    if let Some(array) = value.and_then(Value::as_array) {
        for entry in array {
            let text = text_field(Some(entry), max_length);
            if !text.is_empty() && !seen.contains(&text) {
                seen.push(text);
            }
        }
    }
    seen
}

fn finite_number(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(number)) => number.as_f64().filter(|v| v.is_finite()),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.parse::<f64>().ok().filter(|v| v.is_finite())
        }
        _ => None,
    }
}

fn epoch_millis(value: Option<&Value>) -> Option<i64> {
    finite_number(value).filter(|ms| *ms >= 0.0).map(|ms| ms as i64)
}

fn rating_value(value: Option<&Value>) -> u8 {
    finite_number(value)
        .map(|number| number.trunc().clamp(0.0, 5.0) as u8)
        .unwrap_or(0)
}

fn positive_dimension(value: Option<&Value>) -> Option<u32> {
    let number = finite_number(value)?;
    if number < 1.0 {
        return None;
    }
    let truncated = number.trunc();
    (1.0..=1_000_000.0).contains(&truncated).then(|| truncated as u32)
}

/// 只接受 http/https 且不带凭据的 URL。
fn http_url(value: Option<&Value>) -> Option<String> {
    let candidate = text_field(value, MAX_URL_LENGTH);
    if candidate.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(&candidate).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    Some(candidate)
}

fn read_metadata(path: &Path) -> Result<Value, ImportError> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| ImportError::Io(format!("{}：{error}", path.display())))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ImportError::Corrupt(format!(
            "{} 不是普通文件",
            path.display()
        )));
    }
    if metadata.len() > MAX_METADATA_BYTES {
        return Err(ImportError::Corrupt(format!(
            "{} 超过 {} 字节上限",
            path.display(),
            MAX_METADATA_BYTES
        )));
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|error| ImportError::Io(format!("{}：{error}", path.display())))?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|error| ImportError::Corrupt(format!("{}：JSON 解析失败：{error}", path.display())))?;
    if !parsed.is_object() {
        return Err(ImportError::Corrupt(format!(
            "{} 顶层不是对象",
            path.display()
        )));
    }
    Ok(parsed)
}

fn is_metadata_backup(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "metadata.json" || lower.starts_with("metadata.") || lower.starts_with("metadata-")
}

fn is_thumbnail_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with("thumbnail.png")
        || lower.ends_with("thumbnail.jpg")
        || lower.ends_with("thumbnail.jpeg")
        || lower.ends_with("thumbnail.webp")
        || lower.ends_with("thumbnail.gif")
        || lower.ends_with("_thumbnail")
        || lower.contains("_thumbnail.")
}

/// Eagle 预览图的扩展名优先级（与原项目一致）。
const THUMBNAIL_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];

fn regular_file(path: &Path) -> Option<u64> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    Some(metadata.len())
}

fn preferred_thumbnail(info_path: &Path, metadata_name: &str) -> Option<PathBuf> {
    if !metadata_name.is_empty() {
        for extension in THUMBNAIL_EXTENSIONS {
            let candidate = info_path.join(format!("{metadata_name}_thumbnail.{extension}"));
            if regular_file(&candidate).is_some_and(|size| size > 0) {
                return Some(candidate);
            }
        }
    }
    let fallback = info_path.join("_thumbnail.png");
    if regular_file(&fallback).is_some_and(|size| size > 0) {
        return Some(fallback);
    }
    None
}

/// 源文件候选打分：完全匹配 metadata 的 name.ext 得 100 分。
fn candidate_score(file_name: &str, metadata: &Value) -> u32 {
    let name = text_field(metadata.get("name"), 255);
    let extension = text_field(metadata.get("ext"), 32);
    let extension = extension.trim_start_matches('.');
    let mut expected = vec![name.clone()];
    if !extension.is_empty() {
        expected.push(format!("{name}.{extension}"));
    }
    if expected.iter().any(|candidate| candidate == file_name) {
        return 100;
    }
    let stem = file_name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(file_name);
    if expected.iter().any(|candidate| candidate == stem) {
        return 90;
    }
    if !name.is_empty() && file_name.starts_with(&name) {
        return 80;
    }
    0
}

struct SourceChoice {
    path: PathBuf,
    file_name: String,
    byte_size: u64,
    thumbnail_path: Option<PathBuf>,
}

fn choose_source_file(info_path: &Path, metadata: &Value) -> Option<SourceChoice> {
    // 先按 name.ext 精确匹配 —— 这是 Eagle 写入时的布局，命中就不必扫目录。
    let name = text_field(metadata.get("name"), 255);
    let extension = text_field(metadata.get("ext"), 32);
    let extension = extension.trim_start_matches('.');
    if !name.is_empty() && !extension.is_empty() {
        let file_name = format!("{name}.{extension}");
        if !is_metadata_backup(&file_name) && !is_thumbnail_file(&file_name) {
            let path = info_path.join(&file_name);
            if let Some(size) = regular_file(&path) {
                return Some(SourceChoice {
                    path,
                    file_name,
                    byte_size: size,
                    thumbnail_path: preferred_thumbnail(info_path, &name),
                });
            }
        }
    }

    let entries = std::fs::read_dir(info_path).ok()?;
    let mut candidates: Vec<(PathBuf, String, u64, u32)> = Vec::new();
    let mut thumbnails: Vec<(PathBuf, u64, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().to_string();
        if is_metadata_backup(&file_name) {
            continue;
        }
        let Some(size) = regular_file(&path) else {
            continue;
        };
        if is_thumbnail_file(&file_name) {
            thumbnails.push((path, size, file_name));
            continue;
        }
        let score = candidate_score(&file_name, metadata);
        candidates.push((path, file_name, size, score));
    }
    if candidates.is_empty() {
        return None;
    }
    // 分数高 → 文件大 → 文件名字典序，三级排序保证结果稳定可复现。
    candidates.sort_by(|left, right| {
        right
            .3
            .cmp(&left.3)
            .then(right.2.cmp(&left.2))
            .then(left.1.cmp(&right.1))
    });
    thumbnails.sort_by(|left, right| right.1.cmp(&left.1).then(left.2.cmp(&right.2)));

    let (path, file_name, byte_size, _) = candidates.remove(0);
    Some(SourceChoice {
        path,
        file_name,
        byte_size,
        thumbnail_path: thumbnails.first().map(|(path, _, _)| path.clone()),
    })
}

fn flatten_folders(
    value: &Value,
    parent: Option<&str>,
    folders: &mut Vec<EagleFolder>,
    seen: &mut Vec<String>,
) {
    let Some(array) = value.as_array() else {
        return;
    };
    for entry in array {
        let folder_id = text_field(entry.get("id"), 255);
        let name = text_field(entry.get("name"), 255);
        if folder_id.is_empty() || name.is_empty() || seen.contains(&folder_id) {
            continue;
        }
        seen.push(folder_id.clone());
        folders.push(EagleFolder {
            folder_id: folder_id.clone(),
            parent_folder_id: parent.map(str::to_string),
            name,
            description: {
                let text = text_field(entry.get("description"), MAX_TEXT_LENGTH);
                (!text.is_empty()).then_some(text)
            },
        });
        if let Some(children) = entry.get("children") {
            flatten_folders(children, Some(&folder_id), folders, seen);
        }
    }
}

fn item_from_info_directory(info_path: &Path, metadata: &Value) -> Option<EagleItem> {
    let choice = choose_source_file(info_path, metadata)?;
    let modified_at = epoch_millis(metadata.get("lastModified"))
        .or_else(|| epoch_millis(metadata.get("modificationTime")));
    let item_id = {
        let id = text_field(metadata.get("id"), 255);
        if id.is_empty() {
            info_path
                .file_name()
                .map(|value| value.to_string_lossy().trim_end_matches(".info").to_string())
                .unwrap_or_default()
        } else {
            id
        }
    };

    Some(EagleItem {
        item_id,
        source_path: choice.path,
        thumbnail_path: choice.thumbnail_path,
        file_name: choice.file_name,
        byte_size: choice.byte_size,
        modified_at_ms: modified_at,
        description: {
            let text = text_field(metadata.get("annotation"), MAX_TEXT_LENGTH);
            (!text.is_empty()).then_some(text)
        },
        rating: rating_value(metadata.get("star")),
        source_url: http_url(metadata.get("url")),
        tags: string_array(metadata.get("tags"), MAX_TAG_LENGTH),
        folder_ids: string_array(metadata.get("folders"), 255),
        width: positive_dimension(metadata.get("width")),
        height: positive_dimension(metadata.get("height")),
    })
}

/// 读取整个 Eagle 库。只读，不修改源库。
pub fn read(root: &Path) -> Result<EagleLibrary, ImportError> {
    if !root.is_dir() {
        return Err(ImportError::NotFound(format!(
            "Eagle 库路径不是目录：{}",
            root.display()
        )));
    }
    let root_metadata = read_metadata(&root.join("metadata.json"))?;
    if root_metadata.get("folders").and_then(Value::as_array).is_none() {
        return Err(ImportError::Corrupt(
            "Eagle 根 metadata.json 缺少 folders 数组".to_string(),
        ));
    }

    let mut folders = Vec::new();
    flatten_folders(
        root_metadata.get("folders").unwrap_or(&Value::Null),
        None,
        &mut folders,
        &mut Vec::new(),
    );

    let display_name = {
        let base = root
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default();
        let stripped = base.strip_suffix(".library").unwrap_or(&base);
        let cleaned = clean_text(stripped, 255);
        if cleaned.is_empty() {
            "Eagle Library".to_string()
        } else {
            cleaned
        }
    };

    let mut items = Vec::new();
    let mut skipped = 0usize;
    let mut invalid = 0usize;

    let images = root.join("images");
    if images.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&images)
            .map_err(|error| ImportError::Io(format!("{}：{error}", images.display())))?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_dir()
                    && path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_ascii_lowercase().ends_with(".info"))
                        .unwrap_or(false)
            })
            .collect();
        entries.sort();

        for info_path in entries {
            let metadata = match read_metadata(&info_path.join("metadata.json")) {
                Ok(metadata) => metadata,
                Err(_) => {
                    skipped += 1;
                    invalid += 1;
                    continue;
                }
            };
            if metadata.get("isDeleted").and_then(Value::as_bool) == Some(true) {
                skipped += 1;
                continue;
            }
            match item_from_info_directory(&info_path, &metadata) {
                Some(item) => items.push(item),
                None => {
                    skipped += 1;
                    invalid += 1;
                }
            }
        }
    }

    Ok(EagleLibrary {
        display_name,
        root: root.to_path_buf(),
        folders,
        items,
        skipped,
        invalid,
    })
}

impl EagleLibrary {
    /// 文件夹 ID → 全路径名（`父/子`）。用于映射成 Serpent 的合集。
    pub fn folder_path(&self, folder_id: &str) -> Option<String> {
        let mut segments = Vec::new();
        let mut current = Some(folder_id.to_string());
        let mut guard = 0;
        while let Some(id) = current {
            guard += 1;
            if guard > 64 {
                return None; // 环形引用，防御性退出
            }
            let folder = self.folders.iter().find(|folder| folder.folder_id == id)?;
            segments.push(folder.name.clone());
            current = folder.parent_folder_id.clone();
        }
        segments.reverse();
        Some(segments.join("/"))
    }
}
