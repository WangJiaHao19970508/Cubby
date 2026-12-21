//! 外部资源库迁移：把 Eagle / Billfish 的库读成统一的导入候选。
//!
//! 设计原则：**只读源库，永不改动**。Eagle 与 Billfish 都是别人正在用的生产库，
//! 迁移工具要是顺手「整理」了人家的目录，是没有办法撤销的。
//!
//! 产出是 [`Candidate`] 列表，交给 `serpent-cli` 的导入管线落库 —— 复制/链接、
//! 哈希、缩略图、标签、合集全部复用同一套实现，不在这里重写一遍。

pub mod billfish;
pub mod eagle;
pub mod eaglepack;

use std::path::PathBuf;

use serpent_core::MediaKind;

/// 一条待导入的素材。字段与 `NewAsset` 对齐，另带迁移来源的元数据。
#[derive(Debug, Clone)]
pub struct Candidate {
    /// 源文件绝对路径。
    pub source_path: PathBuf,
    /// 导入后在库里的相对路径（可移植格式）。
    pub relative_path: String,
    /// `relative_path` 相对于哪个目录。
    ///
    /// **链接模式下这一项是必需的**：库里只存相对路径 + 一个源根，还原绝对路径时
    /// 两者直接拼接。Eagle 的素材真实位置是 `<库>/images/<id>.info/<文件>`，
    /// 和「库根 + 相对路径」对不上 —— 少了这层间接，链接模式下每条素材都会
    /// 指向一个不存在的路径。`None` 表示就用来源库根目录。
    pub source_root: Option<PathBuf>,
    pub display_name: String,
    pub media_type: MediaKind,
    pub byte_size: u64,
    /// ISO-8601 时间戳（由毫秒时间戳换算）。
    pub modified_at: Option<String>,
    pub description: Option<String>,
    /// 0..=5。
    pub rating: u8,
    pub source_url: Option<String>,
    pub tags: Vec<String>,
    /// 来源库的文件夹全路径，用于映射成合集。
    pub collection: Option<String>,
    /// 来源库自带的预览图路径（缩略图优先用它，省一次解码）。
    pub native_thumbnail: Option<PathBuf>,
    /// 来源库声明的宽高（优先于本地探测）。
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("{0}")]
    NotFound(String),

    #[error("库数据损坏：{0}")]
    Corrupt(String),

    #[error("文件读写失败：{0}")]
    Io(String),

    #[error("读取库元数据失败：{0}")]
    Database(String),
}

/// 毫秒时间戳 → ISO-8601（UTC）。负数与越界值返回 `None`。
pub fn iso_from_millis(millis: i64) -> Option<String> {
    if millis < 0 {
        return None;
    }
    chrono::DateTime::from_timestamp_millis(millis).map(|time| {
        time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    })
}

/// Eagle 库 → 候选列表。
///
/// 文件夹映射成合集（`父/子` 全路径），标签、评分、描述、来源 URL 一并带上。
pub fn eagle_candidates(library: &eagle::EagleLibrary) -> Vec<Candidate> {
    library
        .items
        .iter()
        .map(|item| {
            let collection = item
                .folder_ids
                .iter()
                .find_map(|folder_id| library.folder_path(folder_id));
            Candidate {
                source_path: item.source_path.clone(),
                // 相对路径就是「相对于图片目录的真实位置」。用 `<id>.info/<文件名>`
                // 而不是整洁的 `<id>/<文件名>`：前者能在链接模式下拼回真实路径，
                // 后者不能。同库里 name.ext 可能重复，id 不会，唯一性也不受影响。
                relative_path: format!("{}.info/{}", item.item_id, item.file_name),
                source_root: Some(library.root.join("images")),
                display_name: {
                    let stem = item
                        .file_name
                        .rsplit_once('.')
                        .map(|(stem, _)| stem)
                        .unwrap_or(&item.file_name);
                    stem.to_string()
                },
                media_type: serpent_core::detect_media_type(&item.file_name),
                byte_size: item.byte_size,
                modified_at: item.modified_at_ms.and_then(iso_from_millis),
                description: item.description.clone(),
                rating: item.rating,
                source_url: item.source_url.clone(),
                tags: item.tags.clone(),
                collection,
                native_thumbnail: item.thumbnail_path.clone(),
                width: item.width,
                height: item.height,
            }
        })
        .collect()
}

/// Billfish 库 → 候选列表。
pub fn billfish_candidates(library: &billfish::BillfishLibrary) -> Vec<Candidate> {
    library
        .items
        .iter()
        .map(|item| {
            let file_name = item
                .relative_path
                .rsplit('/')
                .next()
                .unwrap_or(&item.relative_path)
                .to_string();
            let metadata = item.metadata.clone().unwrap_or_default();
            Candidate {
                source_path: item.source_path.clone(),
                // Billfish 的素材本来就按真实层级摆在库根之下，直接用这个相对路径。
                relative_path: item.relative_path.clone(),
                source_root: None,
                display_name: file_name
                    .rsplit_once('.')
                    .map(|(stem, _)| stem)
                    .unwrap_or(&file_name)
                    .to_string(),
                media_type: serpent_core::detect_media_type(&file_name),
                byte_size: item.byte_size,
                modified_at: item.modified_at_ms.and_then(iso_from_millis),
                description: metadata.description,
                rating: metadata.rating,
                source_url: metadata.source_url,
                tags: metadata.tags,
                // Billfish 的层级在数据库里，扫描时已还原成相对路径；取父目录当合集。
                collection: item
                    .relative_path
                    .rsplit_once('/')
                    .map(|(parent, _)| parent.to_string())
                    .filter(|parent| !parent.is_empty()),
                native_thumbnail: None,
                width: None,
                height: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_conversion_handles_epoch_and_junk() {
        assert_eq!(
            iso_from_millis(0),
            Some("1970-01-01T00:00:00.000Z".to_string())
        );
        assert_eq!(iso_from_millis(-1), None);
    }

    #[test]
    fn eagle_candidates_use_item_id_as_directory() {
        let library = eagle::EagleLibrary {
            display_name: "Test".to_string(),
            root: std::path::PathBuf::from("F:/lib"),
            folders: vec![eagle::EagleFolder {
                folder_id: "F1".to_string(),
                parent_folder_id: None,
                name: "角色".to_string(),
                description: None,
            }],
            items: vec![eagle::EagleItem {
                item_id: "ITEM1".to_string(),
                source_path: std::path::PathBuf::from("F:/lib/images/ITEM1.info/hero.png"),
                thumbnail_path: None,
                file_name: "hero.png".to_string(),
                byte_size: 1024,
                modified_at_ms: Some(0),
                description: Some("主角".to_string()),
                rating: 4,
                source_url: None,
                tags: vec!["UI".to_string()],
                folder_ids: vec!["F1".to_string()],
                width: Some(2048),
                height: Some(1024),
            }],
            skipped: 0,
            invalid: 0,
        };

        let candidates = eagle_candidates(&library);
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.relative_path, "ITEM1.info/hero.png");
        // 链接模式靠「源根 + 相对路径」还原绝对路径，两者必须拼得回原文件。
        assert_eq!(
            candidate.source_root.as_deref(),
            Some(std::path::Path::new("F:/lib/images"))
        );
        assert_eq!(
            candidate
                .source_root
                .as_ref()
                .unwrap()
                .join(candidate.relative_path.replace('/', std::path::MAIN_SEPARATOR_STR)),
            candidate.source_path,
            "源根与相对路径拼不出原文件路径 —— 链接模式会指向不存在的文件"
        );
        assert_eq!(candidate.display_name, "hero");
        assert_eq!(candidate.media_type, MediaKind::Image);
        assert_eq!(candidate.collection.as_deref(), Some("角色"));
        assert_eq!(candidate.rating, 4);
        assert_eq!(candidate.tags, vec!["UI".to_string()]);
        assert_eq!(candidate.width, Some(2048));
    }

    #[test]
    fn folder_path_walks_parents() {
        let library = eagle::EagleLibrary {
            display_name: "Test".to_string(),
            root: std::path::PathBuf::from("F:/lib"),
            folders: vec![
                eagle::EagleFolder {
                    folder_id: "ROOT".to_string(),
                    parent_folder_id: None,
                    name: "项目".to_string(),
                    description: None,
                },
                eagle::EagleFolder {
                    folder_id: "CHILD".to_string(),
                    parent_folder_id: Some("ROOT".to_string()),
                    name: "场景".to_string(),
                    description: None,
                },
            ],
            items: Vec::new(),
            skipped: 0,
            invalid: 0,
        };
        assert_eq!(library.folder_path("CHILD").as_deref(), Some("项目/场景"));
        assert_eq!(library.folder_path("MISSING"), None);
    }
}
