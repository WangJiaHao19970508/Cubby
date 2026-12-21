//! 领域模型与查询模型。
//!
//! 字段命名对齐原项目 `AssetSummary` / `AssetMetadataResult` / `FilterClause`，
//! 但 v0.1 只保留「扫得到、搜得到、管得住」所需的那部分：AI 分析、同步、
//! 插件、序列帧等留给后续切片。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::media::MediaKind;
use crate::paths::PortableRelativePath;

/// 文件当前是否真的躺在磁盘上。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Availability {
    Available,
    Missing,
}

impl Availability {
    pub fn as_str(self) -> &'static str {
        match self {
            Availability::Available => "available",
            Availability::Missing => "missing",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "missing" => Availability::Missing,
            _ => Availability::Available,
        }
    }
}

/// 一条资产记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asset {
    pub asset_id: String,
    pub relative_path: PortableRelativePath,
    pub display_name: String,
    pub media_type: MediaKind,
    pub byte_size: u64,
    pub modified_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    /// 内容哈希（blake3），用于去重。首次导入时按需计算。
    pub content_hash: Option<String>,
    /// 仅 image / video 有意义；文档与 3D 的宽高不当作分辨率使用。
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>,
    /// 0–5，与 `assetSummarySchema.rating` 同一取值域。
    pub rating: u8,
    pub favorite: bool,
    pub description: Option<String>,
    pub author: Option<String>,
    pub source_url: Option<String>,
    /// 回收站时间；非空即表示在废纸篓里。
    pub deleted_at: Option<DateTime<Utc>>,
    pub availability: Availability,
    /// 缩略图文件名（相对 artifacts 目录）；未生成为 `None`。
    pub thumbnail: Option<String>,
    pub tags: Vec<String>,
}

impl Asset {
    /// 长边。仅用于排序与过滤，不代表任何「分辨率」语义。
    pub fn long_edge(&self) -> Option<u32> {
        match (self.width, self.height) {
            (Some(width), Some(height)) => Some(width.max(height)),
            _ => None,
        }
    }

    pub fn is_trashed(&self) -> bool {
        self.deleted_at.is_some()
    }
}

/// 导入一条资产所需的输入。
#[derive(Debug, Clone)]
pub struct NewAsset {
    pub relative_path: PortableRelativePath,
    pub display_name: String,
    pub media_type: MediaKind,
    pub byte_size: u64,
    pub modified_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub content_hash: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AssetPatch {
    pub rating: Option<u8>,
    pub favorite: Option<bool>,
    pub description: Option<Option<String>>,
    pub author: Option<Option<String>>,
    pub source_url: Option<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tag {
    pub tag_id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    /// 引用该标签的资产条数（不含回收站）。
    pub asset_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Collection {
    pub collection_id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub cover_asset_id: Option<String>,
    pub position: i64,
    pub created_at: DateTime<Utc>,
    pub asset_count: u64,
    pub child_count: u64,
}

/// 排序字段。对齐 `sortDefinitionSchema.field`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortField {
    Name,
    ModifiedAt,
    CreatedAt,
    ByteSize,
    LongEdge,
    Duration,
    Rating,
}

impl SortField {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "name" => SortField::Name,
            "modified" | "modified_at" => SortField::ModifiedAt,
            "created" | "created_at" => SortField::CreatedAt,
            "size" | "byte_size" => SortField::ByteSize,
            "long_edge" => SortField::LongEdge,
            "duration" | "duration_ms" => SortField::Duration,
            "rating" => SortField::Rating,
            _ => return None,
        })
    }

    /// 映射到 SQL 片段。全部来自白名单，不存在注入面。
    pub fn sql(self) -> &'static str {
        match self {
            SortField::Name => "a.display_name COLLATE NOCASE",
            SortField::ModifiedAt => "a.modified_at",
            SortField::CreatedAt => "a.created_at",
            SortField::ByteSize => "a.byte_size",
            SortField::LongEdge => "MAX(COALESCE(a.width, 0), COALESCE(a.height, 0))",
            SortField::Duration => "COALESCE(a.duration_ms, -1)",
            SortField::Rating => "a.rating",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

impl SortOrder {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "asc" | "ascending" => SortOrder::Asc,
            "desc" | "descending" => SortOrder::Desc,
            _ => return None,
        })
    }

    pub fn sql(self) -> &'static str {
        match self {
            SortOrder::Asc => "ASC",
            SortOrder::Desc => "DESC",
        }
    }
}

/// 结构化过滤条件。
///
/// 与原项目「同一子句内多个值取 OR、不同子句取 AND」的语义保持一致。
#[derive(Debug, Clone, Default)]
pub struct AssetFilter {
    /// 空表示不限制。多个类型之间取 OR。
    pub kinds: Vec<MediaKind>,
    /// 扩展名白名单（不带点）。空表示不限制。
    pub extensions: Vec<String>,
    /// 至少达到该评分。
    pub min_rating: Option<u8>,
    pub favorite_only: bool,
    /// 必须同时具备全部标签（AND）。
    pub tags_all: Vec<String>,
    /// 至少具备其中一个标签（OR）。
    pub tags_any: Vec<String>,
    pub collection_id: Option<String>,
    /// 限定在某目录前缀之下（POSIX 相对路径）。
    pub folder_prefix: Option<String>,
    pub min_width: Option<u32>,
    pub min_height: Option<u32>,
    pub min_long_edge: Option<u32>,
    /// 是否包含回收站条目。
    pub include_trashed: bool,
    /// 只看回收站。
    pub trashed_only: bool,
    pub availability: Option<Availability>,
}

/// 一次搜索请求。
#[derive(Debug, Clone)]
pub struct SearchRequest {
    /// 全文查询串。多个词之间为 AND；`-word` 表示排除。
    pub text: Option<String>,
    pub filter: AssetFilter,
    pub sort: SortField,
    pub order: SortOrder,
    pub limit: u32,
    pub offset: u32,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            text: None,
            filter: AssetFilter::default(),
            sort: SortField::Name,
            order: SortOrder::Asc,
            limit: 100,
            offset: 0,
        }
    }
}

/// 库级统计。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryStats {
    pub assets: u64,
    pub trashed: u64,
    pub missing: u64,
    pub total_bytes: u64,
    pub tags: u64,
    pub collections: u64,
    pub thumbnails: u64,
    pub by_kind: Vec<(MediaKind, u64)>,
}

/// 标签名的折叠形式，用于「`Hero` 与 `hero` 是同一个标签」的大小写无关去重。
///
/// 只折叠大小写与首尾/连续空白，不做 Unicode 规范化 —— 后者需要额外依赖，
/// 且在素材标签这种短文本上收益有限。
pub fn fold_tag_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// 扫描阶段发现的候选文件，尚未入库。
#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    pub absolute_path: std::path::PathBuf,
    /// 相对扫描根目录的 POSIX 路径。
    pub relative_path: PortableRelativePath,
    pub display_name: String,
    pub media_type: MediaKind,
    pub byte_size: u64,
    pub modified_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}
