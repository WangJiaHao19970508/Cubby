//! 库 schema 与版本。
//!
//! 设计取舍（与原项目的关系）：
//!
//! - 原项目每个资源库一个 SQLite 文件，schema 靠 39+ 条只增不改的迁移滚动前进。
//!   v0.1 只有一个版本，但表结构与字段语义逐一对齐 `AssetSummary` /
//!   `AssetMetadataResult`，后续加切片时可以按同样纪律追加迁移。
//! - 全文索引沿用原项目的关键决策：**trigram 分词器**。默认的 `unicode61` 对中文
//!   几乎不可用（整个 CJK 串会被当成一个 token），trigram 让任意 ≥3 字符的子串
//!   都能命中，这正是原项目中文搜索能工作的原因。
//! - 原项目用「外部内容表 + 触发器」同步 FTS。这里改为普通 FTS5 表 + 显式写入，
//!   少一层隐式性，`DELETE` / 重建都更直白。

/// 当前 schema 版本。修改表结构时必须递增，并在 `migrations` 中补一条。
pub const SCHEMA_VERSION: i64 = 2;

/// 库数据文件名。
pub const DATABASE_FILE_NAME: &str = "library.db";

/// 第一次打开库时写入的全部 DDL。
pub const INITIAL_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS library_meta (
  key   TEXT PRIMARY KEY NOT NULL,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS assets (
  asset_id      TEXT PRIMARY KEY NOT NULL,
  relative_path TEXT NOT NULL UNIQUE,
  display_name  TEXT NOT NULL,
  media_type    TEXT NOT NULL,
  -- 末级扩展名（不带点、小写）。独立成列是为了让「按格式过滤」走索引，
  -- 而不是在 display_name 上做 LIKE '%.png' 这种无法用索引的扫描。
  extension     TEXT NOT NULL DEFAULT '',
  byte_size     INTEGER NOT NULL DEFAULT 0,
  modified_at   TEXT NOT NULL,
  created_at    TEXT NOT NULL,
  content_hash  TEXT,
  width         INTEGER,
  height        INTEGER,
  duration_ms   INTEGER,
  rating        INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN 0 AND 5),
  favorite      INTEGER NOT NULL DEFAULT 0,
  description   TEXT,
  author        TEXT,
  source_url    TEXT,
  deleted_at    TEXT,
  availability  TEXT NOT NULL DEFAULT 'available',
  -- 'managed'：文件被复制进库的 Assets/ 目录
  -- 'linked' ：文件留在原地，只被索引（对应原项目的 linked folder）
  location_kind TEXT NOT NULL DEFAULT 'managed',
  -- 仅 linked 时有值：源根目录的绝对路径，用于还原资产的真实位置
  source_root   TEXT,
  thumbnail     TEXT
);

CREATE INDEX IF NOT EXISTS assets_media_type_idx ON assets(media_type);
CREATE INDEX IF NOT EXISTS assets_extension_idx ON assets(extension);
CREATE INDEX IF NOT EXISTS assets_deleted_at_idx ON assets(deleted_at);
CREATE INDEX IF NOT EXISTS assets_name_idx ON assets(display_name COLLATE NOCASE);
-- 去重查询走这里；刻意不做 UNIQUE —— 原项目允许库内存在重复内容，
-- 是否合并由用户显式操作决定，不由数据库替用户做主。
CREATE INDEX IF NOT EXISTS assets_content_hash_idx ON assets(content_hash);
-- v2 补的排序/过滤索引：排序白名单里有 rating / favorite / created_at /
-- modified_at / byte_size，v1 只有上面这几个，十万级库上会退化成全表扫描 + 临时 B 树。
CREATE INDEX IF NOT EXISTS assets_rating_idx ON assets(rating);
CREATE INDEX IF NOT EXISTS assets_favorite_idx ON assets(favorite);
CREATE INDEX IF NOT EXISTS assets_created_at_idx ON assets(created_at);
CREATE INDEX IF NOT EXISTS assets_modified_at_idx ON assets(modified_at);
CREATE INDEX IF NOT EXISTS assets_byte_size_idx ON assets(byte_size);

CREATE TABLE IF NOT EXISTS tags (
  tag_id      TEXT PRIMARY KEY NOT NULL,
  name        TEXT NOT NULL,
  -- 大小写/空白折叠后的唯一键，保证「Hero」与「hero」是同一个标签。
  name_folded TEXT NOT NULL UNIQUE,
  created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS asset_tags (
  asset_id TEXT NOT NULL REFERENCES assets(asset_id) ON DELETE CASCADE,
  tag_id   TEXT NOT NULL REFERENCES tags(tag_id) ON DELETE CASCADE,
  source   TEXT NOT NULL DEFAULT 'user',
  PRIMARY KEY (asset_id, tag_id)
);
CREATE INDEX IF NOT EXISTS asset_tags_tag_idx ON asset_tags(tag_id);

CREATE TABLE IF NOT EXISTS collections (
  collection_id  TEXT PRIMARY KEY NOT NULL,
  parent_id      TEXT REFERENCES collections(collection_id) ON DELETE CASCADE,
  name           TEXT NOT NULL,
  description    TEXT,
  cover_asset_id TEXT,
  position       INTEGER NOT NULL DEFAULT 0,
  created_at     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS collections_parent_idx ON collections(parent_id);

CREATE TABLE IF NOT EXISTS collection_assets (
  collection_id TEXT NOT NULL REFERENCES collections(collection_id) ON DELETE CASCADE,
  asset_id      TEXT NOT NULL REFERENCES assets(asset_id) ON DELETE CASCADE,
  position      INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (collection_id, asset_id)
);
CREATE INDEX IF NOT EXISTS collection_assets_asset_idx ON collection_assets(asset_id);

-- 全文索引：一个资产一行，body 把可搜索字段拼平。
-- trigram 分词器让「任意 ≥3 字符子串」可命中，中文文件名与描述因此可搜。
-- 少于 3 字符的词条无法进入 trigram 索引，由 search.rs 用 LIKE 兜底。
CREATE VIRTUAL TABLE IF NOT EXISTS asset_search USING fts5(
  asset_id UNINDEXED,
  body,
  tokenize = 'trigram case_sensitive 0'
);

CREATE TABLE IF NOT EXISTS scan_roots (
  scan_root_id  TEXT PRIMARY KEY NOT NULL,
  absolute_path TEXT NOT NULL UNIQUE,
  added_at      TEXT NOT NULL,
  last_scanned_at TEXT
);
"#;

/// v1 → v2：给已存在的库补上排序/过滤索引。
///
/// `Library::create` 走 `INITIAL_SCHEMA_SQL`（已含这些索引），而 `Library::open`
/// 不跑 DDL —— 所以老库要靠这条迁移补齐，否则它们会一直停留在全表扫描。
/// 只增不改，和「后续加切片时按同样纪律追加迁移」的约定一致。
pub const MIGRATION_V2_SQL: &str = r#"
CREATE INDEX IF NOT EXISTS assets_rating_idx ON assets(rating);
CREATE INDEX IF NOT EXISTS assets_favorite_idx ON assets(favorite);
CREATE INDEX IF NOT EXISTS assets_created_at_idx ON assets(created_at);
CREATE INDEX IF NOT EXISTS assets_modified_at_idx ON assets(modified_at);
CREATE INDEX IF NOT EXISTS assets_byte_size_idx ON assets(byte_size);
"#;
