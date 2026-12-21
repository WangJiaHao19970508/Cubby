//! 资源库句柄：打开/创建、目录布局、元数据、统计与完整性校验。
//!
//! 目录布局（相对库根）：
//!
//! ```text
//! <library>/
//! ├── Assets/               # managed 模式下资产副本的落地位置
//! └── .serpent-rs/          # Serpent 自己的数据，扫描时永远跳过
//!     ├── library.db
//!     └── thumbnails/
//! ```
//!
//! 刻意使用 `.serpent-rs/` 而不是原项目的 `.serpent/`：这样即使误把本工具指向一个
//! 真实的 Serpent 资源库，也只会新建一个并存目录，**不会破坏**原有数据库。

use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serpent_core::{CoreError, LibraryStats, MediaKind, PortableRelativePath};

use crate::schema::{DATABASE_FILE_NAME, INITIAL_SCHEMA_SQL, MIGRATION_V2_SQL, SCHEMA_VERSION};

pub type Result<T> = std::result::Result<T, CoreError>;

/// 资产的文件存放方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationKind {
    /// 复制进库，库是自包含的。
    Managed,
    /// 只索引，文件留在原地。
    Linked,
}

impl LocationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LocationKind::Managed => "managed",
            LocationKind::Linked => "linked",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "linked" => LocationKind::Linked,
            _ => LocationKind::Managed,
        }
    }
}

/// 打开的资源库。
pub struct Library {
    connection: Connection,
    root: PathBuf,
}

impl Library {
    /// 库数据目录名。扫描时与之同名的目录会被跳过。
    pub const INTERNAL_DIR: &'static str = ".serpent-rs";
    /// managed 模式的资产落地目录。
    pub const ASSETS_DIR: &'static str = "Assets";

    /// 数据库文件路径。
    pub fn database_path(root: &Path) -> PathBuf {
        root.join(Self::INTERNAL_DIR).join(DATABASE_FILE_NAME)
    }

    /// 创建（或打开已存在的）资源库。
    ///
    /// 幂等：目录已存在且库已初始化时，直接打开，不会重建或清空。
    pub fn create(root: &Path) -> Result<Self> {
        let internal = root.join(Self::INTERNAL_DIR);
        std::fs::create_dir_all(&internal)?;
        std::fs::create_dir_all(root.join(Self::ASSETS_DIR))?;
        std::fs::create_dir_all(internal.join("thumbnails"))?;

        let connection = Connection::open(internal.join(DATABASE_FILE_NAME))
            .map_err(|error| CoreError::Database(error.to_string()))?;
        Self::configure(&connection)?;
        connection
            .execute_batch(INITIAL_SCHEMA_SQL)
            .map_err(|error| CoreError::Database(error.to_string()))?;

        let library = Self {
            connection,
            root: root.to_path_buf(),
        };
        library.set_meta("schema_version", &SCHEMA_VERSION.to_string())?;
        if library.meta("created_at")?.is_none() {
            library.set_meta("created_at", &Utc::now().to_rfc3339())?;
        }
        Ok(library)
    }

    /// 打开已存在的资源库；库不存在时报错（不隐式创建，避免把错路径变成新库）。
    pub fn open(root: &Path) -> Result<Self> {
        let database = Self::database_path(root);
        if !database.exists() {
            return Err(CoreError::LibraryNotInitialized(format!(
                "{} 下没有找到 {}，请先执行 init",
                root.display(),
                database.display()
            )));
        }
        let connection = Connection::open(&database)
            .map_err(|error| CoreError::Database(error.to_string()))?;
        Self::configure(&connection)?;
        let library = Self {
            connection,
            root: root.to_path_buf(),
        };
        library.check_schema_version()?;
        library.migrate()?;
        Ok(library)
    }

    fn configure(connection: &Connection) -> Result<()> {
        connection
            .execute_batch(
                // WAL 让「读浏览」与「写导入」可以并行；批量导入时 NORMAL 已足够安全。
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA busy_timeout = 5000;",
            )
            .map_err(|error| CoreError::Database(error.to_string()))?;
        Ok(())
    }

    /// 库版本比本程序更新时明确拒绝，而不是带着缺列的风险继续跑。
    fn check_schema_version(&self) -> Result<()> {
        let version = self
            .meta("schema_version")?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        if version > SCHEMA_VERSION {
            return Err(CoreError::Conflict(format!(
                "该资源库的 schema 版本为 {version}，高于本程序支持的 {SCHEMA_VERSION}；\
                 请升级 Serpent（Rust 版），不要用旧版本打开，以免写坏数据。"
            )));
        }
        Ok(())
    }

    /// 按 `schema_version` 逐级补齐结构（只增不改）。
    ///
    /// `create` 每次都会跑 `INITIAL_SCHEMA_SQL`，所以新库不需要迁移；老库走 `open`
    /// 时必须在这里补，否则新加的索引/列永远落不到它们身上。
    fn migrate(&self) -> Result<()> {
        let version = self
            .meta("schema_version")?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        if version < 2 {
            self.connection
                .execute_batch(MIGRATION_V2_SQL)
                .map_err(|error| CoreError::Database(error.to_string()))?;
            self.set_meta("schema_version", "2")?;
        }
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }

    /// managed 模式的资产目录。
    pub fn assets_dir(&self) -> PathBuf {
        self.root.join(Self::ASSETS_DIR)
    }

    /// 缩略图目录。
    pub fn thumbnails_dir(&self) -> PathBuf {
        self.root.join(Self::INTERNAL_DIR).join("thumbnails")
    }

    /// 把库内相对路径还原成磁盘上的绝对路径。
    ///
    /// `location_kind` 决定基准目录：managed 落在 `Assets/` 下，
    /// linked 落在导入时记录的 `source_root` 下。
    pub fn absolute_path(
        &self,
        relative_path: &PortableRelativePath,
        location: LocationKind,
        source_root: Option<&str>,
    ) -> PathBuf {
        match location {
            LocationKind::Managed => {
                let mut path = self.assets_dir();
                for segment in relative_path.segments() {
                    path.push(segment);
                }
                path
            }
            LocationKind::Linked => {
                let mut path = PathBuf::from(source_root.unwrap_or(""));
                for segment in relative_path.segments() {
                    path.push(segment);
                }
                path
            }
        }
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        self.connection
            .query_row(
                "SELECT value FROM library_meta WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| CoreError::Database(error.to_string()))
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.connection
            .execute(
                "INSERT INTO library_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|error| CoreError::Database(error.to_string()))?;
        Ok(())
    }

    /// 库级统计。
    pub fn stats(&self) -> Result<LibraryStats> {
        let connection = &self.connection;
        let one = |sql: &str| -> Result<u64> {
            connection
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .map(|value| value.max(0) as u64)
                .map_err(|error| CoreError::Database(error.to_string()))
        };

        let mut by_kind = Vec::new();
        let mut statement = connection
            .prepare(
                "SELECT media_type, COUNT(*) FROM assets
                 WHERE deleted_at IS NULL GROUP BY media_type ORDER BY media_type",
            )
            .map_err(|error| CoreError::Database(error.to_string()))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(|error| CoreError::Database(error.to_string()))?;
        for row in rows {
            let (kind, count) =
                row.map_err(|error| CoreError::Database(error.to_string()))?;
            by_kind.push((MediaKind::parse(&kind), count.max(0) as u64));
        }

        Ok(LibraryStats {
            assets: one("SELECT COUNT(*) FROM assets WHERE deleted_at IS NULL")?,
            trashed: one("SELECT COUNT(*) FROM assets WHERE deleted_at IS NOT NULL")?,
            missing: one(
                "SELECT COUNT(*) FROM assets WHERE availability = 'missing' AND deleted_at IS NULL",
            )?,
            total_bytes: one(
                "SELECT COALESCE(SUM(byte_size), 0) FROM assets WHERE deleted_at IS NULL",
            )?,
            tags: one("SELECT COUNT(*) FROM tags")?,
            collections: one("SELECT COUNT(*) FROM collections")?,
            thumbnails: one(
                "SELECT COUNT(*) FROM assets WHERE thumbnail IS NOT NULL AND deleted_at IS NULL",
            )?,
            by_kind,
        })
    }

    /// 完整性检查：SQLite 自身 + 资产文件是否真的在磁盘上。
    pub fn verify(&self) -> Result<IntegrityReport> {
        let pragma: String = self
            .connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(|error| CoreError::Database(error.to_string()))?;

        // 不修正数据，只报告 —— 校验命令不应有副作用。
        let mut missing = Vec::new();
        let mut statement = self
            .connection
            .prepare(
                "SELECT asset_id, relative_path, location_kind, source_root, thumbnail
                 FROM assets WHERE deleted_at IS NULL",
            )
            .map_err(|error| CoreError::Database(error.to_string()))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(|error| CoreError::Database(error.to_string()))?;

        let mut checked = 0u64;
        for row in rows {
            let (asset_id, relative_path, location_kind, source_root, thumbnail) =
                row.map_err(|error| CoreError::Database(error.to_string()))?;
            checked += 1;
            let Ok(relative) = PortableRelativePath::parse(&relative_path) else {
                missing.push(asset_id);
                continue;
            };
            let absolute = self.absolute_path(
                &relative,
                LocationKind::parse(&location_kind),
                source_root.as_deref(),
            );
            if !absolute.exists() {
                missing.push(asset_id);
                continue;
            }
            // 缩略图记录存在但文件不在，同样算不一致。
            if let Some(thumbnail) = thumbnail {
                if !self.thumbnails_dir().join(thumbnail).exists() {
                    missing.push(asset_id);
                }
            }
        }

        Ok(IntegrityReport {
            sqlite_ok: pragma == "ok",
            sqlite_message: pragma,
            checked_assets: checked,
            missing_asset_ids: missing,
        })
    }

    pub fn add_scan_root(&self, absolute_path: &Path) -> Result<String> {
        let existing: Option<String> = self
            .connection
            .query_row(
                "SELECT scan_root_id FROM scan_roots WHERE absolute_path = ?1",
                params![absolute_path.to_string_lossy()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| CoreError::Database(error.to_string()))?;
        if let Some(id) = existing {
            return Ok(id);
        }
        let id = serpent_core::ids::new_id("root");
        self.connection
            .execute(
                "INSERT INTO scan_roots (scan_root_id, absolute_path, added_at) VALUES (?1, ?2, ?3)",
                params![id, absolute_path.to_string_lossy(), Utc::now().to_rfc3339()],
            )
            .map_err(|error| CoreError::Database(error.to_string()))?;
        Ok(id)
    }

    /// 已登记的扫描根，按加入时间排序。
    pub fn scan_roots(&self) -> Result<Vec<ScanRoot>> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT scan_root_id, absolute_path, added_at, last_scanned_at
                 FROM scan_roots ORDER BY added_at",
            )
            .map_err(|error| CoreError::Database(error.to_string()))?;
        let rows = statement
            .query_map([], |row| {
                Ok(ScanRoot {
                    scan_root_id: row.get(0)?,
                    absolute_path: row.get(1)?,
                    added_at: row.get(2)?,
                    last_scanned_at: row.get(3)?,
                })
            })
            .map_err(|error| CoreError::Database(error.to_string()))?;
        let mut roots = Vec::new();
        for row in rows {
            roots.push(row.map_err(|error| CoreError::Database(error.to_string()))?);
        }
        Ok(roots)
    }

    pub fn touch_scan_root(&self, scan_root_id: &str) -> Result<()> {
        self.connection
            .execute(
                "UPDATE scan_roots SET last_scanned_at = ?2 WHERE scan_root_id = ?1",
                params![scan_root_id, Utc::now().to_rfc3339()],
            )
            .map_err(|error| CoreError::Database(error.to_string()))?;
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScanRoot {
    pub scan_root_id: String,
    pub absolute_path: String,
    pub added_at: String,
    pub last_scanned_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct IntegrityReport {
    pub sqlite_ok: bool,
    pub sqlite_message: String,
    pub checked_assets: u64,
    /// 记录存在但文件/缩略图已不在磁盘上的资产 id。
    pub missing_asset_ids: Vec<String>,
}

impl IntegrityReport {
    pub fn is_healthy(&self) -> bool {
        self.sqlite_ok && self.missing_asset_ids.is_empty()
    }
}
