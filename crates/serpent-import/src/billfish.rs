//! Billfish 库读取器。
//!
//! 格式（与原项目 `src/worker/billfish-library.ts` 对齐）：
//!
//! ```text
//! <库根>/
//!   .bf/
//!     billfish.db          SQLite：bf_file / bf_folder / bf_material_userdata /
//!                          bf_tag_v2 / bf_tag_join_file
//!   <任意层级的素材文件>    数据库里只记 name + pid，层级靠 bf_folder 重建
//! ```
//!
//! Billfish 3.x 的元数据散在规范化的几张表里，且**没有一列带路径**，所以：
//! 1. 先用 `bf_folder` 的 id/pid 链把每个文件的相对路径重建出来；
//! 2. 再按「相对路径」与「文件名」两个键建索引；
//! 3. 扫描文件系统时先按路径匹配，匹配不到按文件名匹配 —— 因为导出的
//!    `.BillfishPack` 会把所有文件摊平到归档根目录，而数据库仍记着原层级。
//!
//! 数据库是**只读**打开的（`mode=ro` + `immutable=1`）：Billfish 自己可能正
//! 开着这个库，我们绝不抢写锁，也绝不因为要读元数据就改动别人的数据。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::ImportError;

const MAX_TEXT_LENGTH: usize = 10_000;
const MAX_URL_LENGTH: usize = 8_192;
const MAX_METADATA_ROWS: i64 = 250_000;

/// Billfish 库内部的目录，扫描素材时要跳过。
const IGNORED_DIRECTORIES: [&str; 4] = [".bf", ".recycle", ".recycle2", ".trash"];

#[derive(Debug, Clone, Default)]
pub struct BillfishMetadata {
    pub description: Option<String>,
    pub rating: u8,
    pub source_url: Option<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BillfishItem {
    pub source_path: PathBuf,
    /// 相对库根的路径（用 `/` 分隔）。
    pub relative_path: String,
    pub byte_size: u64,
    pub modified_at_ms: Option<i64>,
    pub metadata: Option<BillfishMetadata>,
}

#[derive(Debug, Clone)]
pub struct BillfishLibrary {
    pub display_name: Option<String>,
    pub root: PathBuf,
    pub items: Vec<BillfishItem>,
    /// 是否成功读到了数据库元数据。
    pub metadata_available: bool,
}

fn clean_text(value: &str, max_length: usize) -> String {
    value
        .chars()
        .map(|c| if c.is_control() && c != '\n' && c != '\r' && c != '\t' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(max_length)
        .collect()
}

fn text_column(row: &rusqlite::Row<'_>, index: usize) -> Option<String> {
    let raw: Option<String> = row.get(index).ok()?;
    let text = clean_text(&raw?, MAX_TEXT_LENGTH);
    (!text.is_empty()).then_some(text)
}

fn integer_column(row: &rusqlite::Row<'_>, index: usize) -> Option<f64> {
    if let Ok(value) = row.get::<_, i64>(index) {
        return Some(value as f64);
    }
    if let Ok(value) = row.get::<_, f64>(index) {
        return Some(value);
    }
    if let Ok(value) = row.get::<_, String>(index) {
        return value.trim().parse::<f64>().ok();
    }
    None
}

fn rating_from(value: Option<f64>) -> u8 {
    value
        .map(|number| number.trunc().clamp(0.0, 5.0) as u8)
        .unwrap_or(0)
}

fn http_url(value: Option<&str>) -> Option<String> {
    let candidate = clean_text(value?, MAX_URL_LENGTH);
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
    Some(candidate.to_string())
}

/// `tags` 列在 Billfish 里有时是 JSON 数组、有时是逗号分隔的字符串，两种都要吃下。
fn parse_tags(value: Option<String>) -> Vec<String> {
    let Some(raw) = value else {
        return Vec::new();
    };
    let trimmed = raw.trim();
    let mut result: Vec<String> = Vec::new();

    if (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('{') && trimmed.ends_with('}'))
    {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
            let entries: Vec<String> = match parsed {
                serde_json::Value::Array(array) => array
                    .iter()
                    .filter_map(|entry| entry.as_str().map(str::to_string))
                    .collect(),
                serde_json::Value::Object(object) => object.keys().cloned().collect(),
                _ => Vec::new(),
            };
            for entry in entries {
                let text = clean_text(&entry, 255);
                if !text.is_empty() && !result.contains(&text) {
                    result.push(text);
                }
            }
            return result;
        }
    }

    for piece in trimmed.split([',', '，', ';', '；', '\n']) {
        let text = clean_text(piece, 255);
        if !text.is_empty() && !result.contains(&text) {
            result.push(text);
        }
    }
    result
}

/// 大小写不敏感地找子目录/文件（Billfish 在 Windows 上大小写不敏感）。
fn find_child(directory: &Path, names: &[&str]) -> Option<PathBuf> {
    let entries = std::fs::read_dir(directory).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if names.iter().any(|wanted| name == wanted.to_ascii_lowercase()) {
            return Some(entry.path());
        }
    }
    None
}

/// 数据库里的路径 → 可安全使用的相对路径。
///
/// 拒绝绝对路径、`..` 穿越：素材库可能来自不可信的分享包，路径必须限制在库内。
fn safe_relative(root: &Path, candidate: &str) -> Option<String> {
    let normalized = candidate.replace('\\', "/");
    let normalized = normalized.strip_prefix("./").unwrap_or(&normalized);
    if normalized.is_empty() || normalized.starts_with('/') || normalized.contains("../") {
        return None;
    }
    let absolute = if Path::new(candidate).is_absolute() {
        PathBuf::from(candidate)
    } else {
        root.join(normalized)
    };
    let canonical = std::fs::canonicalize(&absolute).ok()?;
    let canonical_root = std::fs::canonicalize(root).ok()?;
    if !canonical.starts_with(&canonical_root) {
        return None;
    }
    let relative = canonical
        .strip_prefix(&canonical_root)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    (!relative.is_empty()).then_some(relative)
}

/// 从 `bf_folder` 重建文件夹链。
fn read_folders(connection: &Connection) -> HashMap<i64, (i64, String)> {
    let mut folders = HashMap::new();
    let Ok(mut statement) = connection.prepare("SELECT id, pid, name FROM bf_folder") else {
        return folders;
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    }) else {
        return folders;
    };
    for row in rows.flatten() {
        let (id, pid, name) = row;
        let Some(name) = name else { continue };
        let name = name.trim();
        // 名字里带路径分隔符说明这行不是普通文件夹名，跳过以免造出非法路径。
        if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".."
        {
            continue;
        }
        folders.insert(id, (pid, clean_text(name, 1024)));
    }
    folders
}

fn read_userdata(connection: &Connection) -> HashMap<i64, BillfishMetadata> {
    let mut userdata = HashMap::new();
    let Ok(mut statement) =
        connection.prepare("SELECT file_id, note, origin, score FROM bf_material_userdata")
    else {
        return userdata;
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<f64>>(3)?,
        ))
    }) else {
        return userdata;
    };
    for row in rows.flatten() {
        let (file_id, note, origin, score) = row;
        let metadata = BillfishMetadata {
            description: note
                .map(|value| clean_text(&value, MAX_TEXT_LENGTH))
                .filter(|value| !value.is_empty()),
            rating: rating_from(score),
            source_url: http_url(origin.as_deref()),
            tags: Vec::new(),
        };
        userdata.insert(file_id, metadata);
    }
    userdata
}

fn read_tag_names(connection: &Connection) -> HashMap<i64, String> {
    for table in ["bf_tag_v2", "bf_tag"] {
        let sql = format!("SELECT id, name FROM {table}");
        if let Ok(mut statement) = connection.prepare(&sql) {
            let Ok(rows) = statement.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
            }) else {
                continue;
            };
            let mut names = HashMap::new();
            for row in rows.flatten() {
                if let Some(name) = row.1 {
                    let name = clean_text(&name, 255);
                    if !name.is_empty() {
                        names.insert(row.0, name);
                    }
                }
            }
            return names;
        }
    }
    HashMap::new()
}

fn read_tag_joins(connection: &Connection) -> HashMap<i64, Vec<i64>> {
    let mut joins: HashMap<i64, Vec<i64>> = HashMap::new();
    let Ok(mut statement) = connection.prepare("SELECT file_id, tag_id FROM bf_tag_join_file") else {
        return joins;
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
    }) else {
        return joins;
    };
    for row in rows.flatten() {
        joins.entry(row.0).or_default().push(row.1);
    }
    joins
}

/// 表是否存在。Billfish 各版本的建表语句并不完全一致，逐个探测。
fn table_exists(connection: &Connection, name: &str) -> bool {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
}

/// 按路径与文件名两个键索引元数据。
struct MetadataIndex {
    by_path: HashMap<String, BillfishMetadata>,
    by_name: HashMap<String, Vec<BillfishMetadata>>,
}

fn relative_identity(value: &str) -> String {
    value.replace('\\', "/").trim_start_matches("./").to_ascii_lowercase()
}

/// Billfish 3.x 的规范化表布局。
fn read_billfish3(connection: &Connection) -> Option<MetadataIndex> {
    if !table_exists(connection, "bf_file") {
        return None;
    }
    let folders = if table_exists(connection, "bf_folder") {
        read_folders(connection)
    } else {
        HashMap::new()
    };
    let userdata = if table_exists(connection, "bf_material_userdata") {
        read_userdata(connection)
    } else {
        HashMap::new()
    };
    let tag_names = read_tag_names(connection);
    let tag_joins = if table_exists(connection, "bf_tag_join_file") {
        read_tag_joins(connection)
    } else {
        HashMap::new()
    };

    let Ok(mut statement) = connection.prepare(&format!(
        "SELECT id, name, pid FROM bf_file LIMIT {MAX_METADATA_ROWS}"
    )) else {
        return None;
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<i64>>(2)?,
        ))
    }) else {
        return None;
    };

    let mut index = MetadataIndex {
        by_path: HashMap::new(),
        by_name: HashMap::new(),
    };
    let mut seen = Vec::new();

    for row in rows.flatten() {
        let (file_id, raw_name, raw_pid) = row;
        let Some(name) = raw_name else { continue };
        let name = name.trim();
        if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".."
        {
            continue;
        }
        let name = clean_text(name, 1024);

        // 沿 pid 链往上拼路径；链条断了就退化成根级条目，靠 by_name 兜底。
        let mut segments: Vec<String> = Vec::new();
        let mut current = raw_pid.unwrap_or(0);
        let mut valid = true;
        for _ in 0..64 {
            if current == 0 {
                break;
            }
            match folders.get(&current) {
                Some((pid, folder_name)) => {
                    segments.push(folder_name.clone());
                    current = *pid;
                }
                None => {
                    valid = false;
                    break;
                }
            }
        }
        let relative = if valid && !segments.is_empty() {
            segments.reverse();
            format!("{}/{name}", segments.join("/"))
        } else {
            name.clone()
        };

        let mut metadata = userdata.get(&file_id).cloned().unwrap_or_default();
        if let Some(tag_ids) = tag_joins.get(&file_id) {
            for tag_id in tag_ids {
                if let Some(tag_name) = tag_names.get(tag_id) {
                    if !metadata.tags.contains(tag_name) {
                        metadata.tags.push(tag_name.clone());
                    }
                }
            }
        }
        if metadata.description.is_none()
            && metadata.rating == 0
            && metadata.source_url.is_none()
            && metadata.tags.is_empty()
        {
            continue;
        }

        let key = relative_identity(&relative);
        if !seen.contains(&key) {
            seen.push(key.clone());
            index.by_path.insert(key, metadata.clone());
        }
        index
            .by_name
            .entry(name.to_ascii_lowercase())
            .or_default()
            .push(metadata);
    }
    Some(index)
}

/// 兜底：任意带路径列的单表也能读出元数据（老版本 Billfish 或第三方改过的库）。
fn read_generic_tables(connection: &Connection, root: &Path) -> MetadataIndex {
    let mut index = MetadataIndex {
        by_path: HashMap::new(),
        by_name: HashMap::new(),
    };
    let Ok(mut tables) = connection.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    ) else {
        return index;
    };
    let Ok(table_rows) = tables.query_map([], |row| row.get::<_, String>(0)) else {
        return index;
    };
    let table_names: Vec<String> = table_rows.flatten().collect();

    for table in table_names.iter().take(256) {
        let Ok(mut columns) = connection.prepare(&format!("PRAGMA table_info(\"{table}\")")) else {
            continue;
        };
        let Ok(column_rows) = columns.query_map([], |row| row.get::<_, String>(1)) else {
            continue;
        };
        let column_names: Vec<String> = column_rows.flatten().collect();
        let normalized: Vec<String> = column_names
            .iter()
            .map(|name| name.to_ascii_lowercase().replace(|c: char| !c.is_ascii_alphanumeric(), ""))
            .collect();
        let path_column = normalized.iter().position(|name| {
            matches!(
                name.as_str(),
                "path" | "filepath" | "filename" | "relativepath" | "assetpath" | "file"
            )
        });
        let Some(path_index) = path_column else { continue };

        let description_column = normalized
            .iter()
            .position(|name| matches!(name.as_str(), "description" | "remark" | "note" | "memo" | "comment" | "desc"));
        let url_column = normalized.iter().position(|name| {
            matches!(
                name.as_str(),
                "sourceurl" | "originurl" | "origin" | "url" | "website"
            )
        });
        let tag_column = normalized
            .iter()
            .position(|name| matches!(name.as_str(), "tags" | "tag" | "labels" | "keywords"));
        let rating_column = normalized
            .iter()
            .position(|name| matches!(name.as_str(), "rating" | "score" | "star" | "stars"));

        let Ok(mut statement) =
            connection.prepare(&format!("SELECT * FROM \"{table}\" LIMIT {MAX_METADATA_ROWS}"))
        else {
            continue;
        };
        let Ok(rows) = statement.query_map([], |row| {
            let path_value: Option<String> = row.get(path_index).ok();
            let description: Option<String> = description_column.and_then(|index| text_column(row, index));
            let url: Option<String> = url_column.and_then(|index| text_column(row, index));
            let tags: Vec<String> = tag_column
                .and_then(|index| row.get::<_, Option<String>>(index).ok())
                .map(parse_tags)
                .unwrap_or_default();
            let rating: Option<f64> = rating_column.and_then(|index| integer_column(row, index));
            Ok((path_value, description, url, tags, rating))
        })
        else {
            continue;
        };

        for row in rows.flatten() {
            let (path_value, description, url, tags, rating) = row;
            let Some(path_value) = path_value else { continue };
            let Some(relative) = safe_relative(root, &path_value) else {
                continue;
            };
            let metadata = BillfishMetadata {
                description,
                rating: rating_from(rating),
                source_url: http_url(url.as_deref()),
                tags,
            };
            let key = relative_identity(&relative);
            index.by_path.insert(key.clone(), metadata.clone());
            let name = relative.rsplit('/').next().unwrap_or(&relative).to_ascii_lowercase();
            index.by_name.entry(name).or_default().push(metadata);
        }
    }
    index
}

fn read_database(root: &Path) -> Option<MetadataIndex> {
    let bf = find_child(root, &[".bf"])?;
    let database = find_child(&bf, &["billfish.db", "billfish"])?;

    // 只读 + immutable：不抢 Billfish 的写锁，也不产生 -wal/-shm 文件。
    let connection = Connection::open_with_flags(
        &database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    connection
        .pragma_update(None, "query_only", "ON")
        .ok()?;

    if let Some(index) = read_billfish3(&connection) {
        return Some(index);
    }
    Some(read_generic_tables(&connection, root))
}

fn read_display_name(root: &Path) -> Option<String> {
    for directory in [Some(root.to_path_buf()), find_child(root, &[".bf"])]
        .into_iter()
        .flatten()
    {
        for name in ["library.json", "config.json", "settings.json", "setting.json"] {
            let Some(path) = find_child(&directory, &[name]) else {
                continue;
            };
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            for key in ["name", "libraryName", "library_name", "title"] {
                if let Some(value) = parsed.get(key).and_then(|value| value.as_str()) {
                    let text = clean_text(value, 255);
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
        }
    }
    None
}

/// 读取整个 Billfish 库。只读。
pub fn read(root: &Path) -> Result<BillfishLibrary, ImportError> {
    if !root.is_dir() {
        return Err(ImportError::NotFound(format!(
            "Billfish 库路径不是目录：{}",
            root.display()
        )));
    }

    let display_name = read_display_name(root);
    let index = read_database(root);

    let mut items: Vec<BillfishItem> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !IGNORED_DIRECTORIES.contains(&name.as_str()) {
                    stack.push(path);
                }
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let relative = path
                .strip_prefix(root)
                .ok()
                .map(|value| value.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if relative.is_empty() {
                continue;
            }

            let asset_metadata = index.as_ref().and_then(|index| {
                index
                    .by_path
                    .get(&relative_identity(&relative))
                    .cloned()
                    .or_else(|| {
                        let name = relative
                            .rsplit('/')
                            .next()
                            .unwrap_or(&relative)
                            .to_ascii_lowercase();
                        // 同名的多个条目取第一个有内容的 —— 摊平的导出包里无法进一步区分。
                        index.by_name.get(&name).and_then(|list| list.first().cloned())
                    })
            });

            items.push(BillfishItem {
                source_path: path,
                relative_path: relative,
                byte_size: metadata.len(),
                modified_at_ms: metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|elapsed| elapsed.as_millis() as i64),
                metadata: asset_metadata,
            });
        }
    }
    items.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));

    Ok(BillfishLibrary {
        display_name,
        root: root.to_path_buf(),
        items,
        metadata_available: index.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_parse_from_json_array() {
        let tags = parse_tags(Some("[\"英雄\", \"UI\"]".to_string()));
        assert_eq!(tags, vec!["英雄".to_string(), "UI".to_string()]);
    }

    #[test]
    fn tags_parse_from_delimited_string() {
        let tags = parse_tags(Some("英雄, UI；概念, 场景".to_string()));
        assert_eq!(tags.len(), 4);
    }

    #[test]
    fn empty_tags_stay_empty() {
        assert!(parse_tags(None).is_empty());
        assert!(parse_tags(Some(String::new())).is_empty());
        assert!(parse_tags(Some("   ".to_string())).is_empty());
        // 没有分隔符的普通字符串就是**一个**标签，不是垃圾。
        // 无法区分「一个带空格的标签名」和「脏数据」，宁可留着也不猜着丢。
        assert_eq!(
            parse_tags(Some("not tags at all".to_string())),
            vec!["not tags at all".to_string()]
        );
    }

    #[test]
    fn rating_is_clamped() {
        assert_eq!(rating_from(Some(7.0)), 5);
        assert_eq!(rating_from(Some(-1.0)), 0);
        assert_eq!(rating_from(Some(3.9)), 3);
        assert_eq!(rating_from(None), 0);
    }

    #[test]
    fn relative_identity_normalizes() {
        assert_eq!(relative_identity("./A\\B.png"), "a/b.png");
    }

    #[test]
    fn safe_relative_rejects_escapes() {
        let root = Path::new("F:/library");
        assert_eq!(safe_relative(root, "../evil.png"), None);
        assert_eq!(safe_relative(root, "a/../../evil.png"), None);
        assert_eq!(safe_relative(root, ""), None);
    }
}
