//! 资源库持久层：SQLite（FTS5）+ 目录布局。
//!
//! 分层：`library` 管句柄与布局，`catalog` 管读写，`search` 管查询编译，
//! `schema` 是唯一的 DDL 来源。

pub mod catalog;
pub mod library;
pub mod schema;
pub mod search;

pub use catalog::{
    add_to_collection, create_collection, delete_tag, ensure_tag, get_asset_location,
    list_collections,
    list_file_records, list_file_records_for, list_tags, path_exists, purge_assets,
    query_file_records, rebuild_search_index, reindex_asset, remove_from_collection,
    resolve_collection, restore_assets, set_asset_availability, set_asset_metrics,
    set_asset_thumbnail, tag_assets, trash_assets, untag_assets, update_asset, upsert_asset,
    AssetFileRecord, AssetLocation, FileRecordQuery, UpsertOutcome,
};
pub use library::{IntegrityReport, Library, LocationKind, ScanRoot};
pub use schema::{DATABASE_FILE_NAME, SCHEMA_VERSION};
pub use search::{build_plan, count, get_by_relative_path, get_many, search, QueryPlan};
