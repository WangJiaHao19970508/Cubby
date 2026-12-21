//! Serpent Rust 版核心层：领域模型、媒体格式注册表、可移植路径、id 生成。
//!
//! 这一层不碰数据库、不碰文件系统（除路径换算），因此可以被 CLI、GUI 或未来的
//! 服务端直接复用。

pub mod error;
pub mod ids;
pub mod media;
pub mod model;
pub mod paths;

pub use error::{CoreError, Result};
pub use media::{
    detect_media_type, detect_media_type_for_file, looks_like_mpeg_ts,
    media_type_has_pixel_resolution, MediaKind,
};
pub use model::{
    fold_tag_name, Asset, AssetFilter, AssetPatch, Availability, Collection, DiscoveredFile,
    LibraryStats, NewAsset, SearchRequest, SortField, SortOrder, Tag,
};
pub use paths::{relative_to, to_posix, PortableRelativePath};
