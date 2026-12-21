//! 资产、标签、合集的读写，以及全文索引的同步。
//!
//! 所有写入都经过这里，全文索引的维护也就只可能有一个入口 —— 避免「某条路径忘了
//! 更新 FTS」导致搜索结果与库内容不一致。

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serpent_core::{
    fold_tag_name, ids, Asset, AssetPatch, Availability, Collection, CoreError, LibraryStats,
    MediaKind, NewAsset, PortableRelativePath, Tag,
};

use crate::library::{Library, LocationKind, Result};

/// `assets` 的列清单。`SELECT` 与 [`map_asset_row`] 必须始终成对修改。
pub(crate) const ASSET_COLUMNS: &str = "a.asset_id, a.relative_path, a.display_name, a.media_type, \
     a.extension, a.byte_size, a.modified_at, a.created_at, a.content_hash, a.width, a.height, \
     a.duration_ms, a.rating, a.favorite, a.description, a.author, a.source_url, a.deleted_at, \
     a.availability, a.thumbnail";

/// 行 → [`Asset`] 映射。`tags` 留空，由 [`attach_tags`] 批量补齐。
pub(crate) fn map_asset_row(row: &Row<'_>) -> rusqlite::Result<Asset> {
    let relative_path: String = row.get(1)?;
    let media_type: String = row.get(3)?;
    let availability: String = row.get(18)?;
    Ok(Asset {
        asset_id: row.get(0)?,
        relative_path: PortableRelativePath::parse(&relative_path)
            .unwrap_or_else(|_| PortableRelativePath::parse("__invalid__").expect("占位路径合法")),
        display_name: row.get(2)?,
        media_type: MediaKind::parse(&media_type),
        byte_size: row.get::<_, i64>(5)?.max(0) as u64,
        modified_at: parse_time(row.get::<_, String>(6)?),
        created_at: parse_time(row.get::<_, String>(7)?),
        content_hash: row.get(8)?,
        width: row.get::<_, Option<i64>>(9)?.map(|value| value.max(0) as u32),
        height: row.get::<_, Option<i64>>(10)?.map(|value| value.max(0) as u32),
        duration_ms: row.get::<_, Option<i64>>(11)?.map(|value| value.max(0) as u64),
        rating: row.get::<_, i64>(12)?.clamp(0, 5) as u8,
        favorite: row.get::<_, i64>(13)? != 0,
        description: row.get(14)?,
        author: row.get(15)?,
        source_url: row.get(16)?,
        deleted_at: row.get::<_, Option<String>>(17)?.map(parse_time),
        availability: Availability::parse(&availability),
        thumbnail: row.get(19)?,
        tags: Vec::new(),
    })
}

fn parse_time(value: String) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&value)
        .map(|parsed| parsed.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

/// 批量补齐标签，避免逐个资产查一次（列表页的 N+1）。
pub(crate) fn attach_tags(library: &Library, assets: &mut [Asset]) -> Result<()> {
    if assets.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = assets.iter().map(|asset| asset.asset_id.clone()).collect();
    let placeholders = vec!["?"; ids.len()].join(", ");
    let sql = format!(
        "SELECT at.asset_id, t.name FROM asset_tags at JOIN tags t ON t.tag_id = at.tag_id \
         WHERE at.asset_id IN ({placeholders}) ORDER BY t.name_folded"
    );
    let params: Vec<Value> = ids.into_iter().map(Value::Text).collect();

    let connection = library.connection();
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| CoreError::Database(error.to_string()))?;
    let rows = statement
        .query_map(params_from_iter(params), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| CoreError::Database(error.to_string()))?;

    let mut by_asset: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (asset_id, name) = row.map_err(|error| CoreError::Database(error.to_string()))?;
        by_asset.entry(asset_id).or_default().push(name);
    }
    for asset in assets.iter_mut() {
        if let Some(tags) = by_asset.remove(&asset.asset_id) {
            asset.tags = tags;
        }
    }
    Ok(())
}

/// 导入结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpsertOutcome {
    /// 新条目。
    Inserted(String),
    /// 已存在且内容有变化，已更新。
    Updated(String),
    /// 已存在且完全没变，未做任何写入。
    Unchanged(String),
}

impl UpsertOutcome {
    pub fn asset_id(&self) -> &str {
        match self {
            UpsertOutcome::Inserted(id)
            | UpsertOutcome::Updated(id)
            | UpsertOutcome::Unchanged(id) => id,
        }
    }
}

/// 开一个事务。
///
/// 这些函数拿的是 `&Library`（不可变借用），所以走 `unchecked_transaction`：
/// 库句柄是单线程持有的，调用方保证同一时间只有一个写者。
/// 事务的价值有两个：① 主表与 FTS 两处写入要么都成、要么都不成（否则会留下
/// 「行更新了但搜不到」的资产）；② 批量操作从「每条语句一次 commit」变成
/// 「整批一次 commit」—— 导入 10 万条时这是分钟级的差别。
fn begin(connection: &Connection) -> Result<rusqlite::Transaction<'_>> {
    connection
        .unchecked_transaction()
        .map_err(|error| CoreError::Database(error.to_string()))
}

fn commit(transaction: rusqlite::Transaction<'_>) -> Result<()> {
    transaction
        .commit()
        .map_err(|error| CoreError::Database(error.to_string()))
}

/// 按相对路径插入或更新一条资产。
///
/// 幂等：同一路径重复导入不会产生重复行；内容（大小/修改时间/哈希）都没变时
/// 直接跳过写入，这样「重新扫描一遍大库」不会把所有行都改一遍。
pub fn upsert_asset(
    library: &Library,
    new_asset: &NewAsset,
    location: LocationKind,
    source_root: Option<&str>,
) -> Result<UpsertOutcome> {
    let connection = library.connection();
    let transaction = begin(connection)?;
    let relative_path = new_asset.relative_path.as_str();

    let existing: Option<(String, i64, String, Option<String>)> = connection
        .query_row(
            "SELECT asset_id, byte_size, modified_at, content_hash FROM assets \
             WHERE relative_path = ?1",
            params![relative_path],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|error| CoreError::Database(error.to_string()))?;

    let extension = new_asset.relative_path.extension();
    let modified_at = new_asset.modified_at.to_rfc3339();

    let outcome = match existing {
        Some((asset_id, byte_size, old_modified_at, old_hash)) => {
            let unchanged = byte_size == new_asset.byte_size as i64
                && old_modified_at == modified_at
                && old_hash == new_asset.content_hash;
            if unchanged {
                return Ok(UpsertOutcome::Unchanged(asset_id));
            }
            connection
                .execute(
                    "UPDATE assets SET display_name = ?2, media_type = ?3, extension = ?4, \
                     byte_size = ?5, modified_at = ?6, content_hash = COALESCE(?7, content_hash), \
                     location_kind = ?8, source_root = ?9, availability = 'available' \
                     WHERE asset_id = ?1",
                    params![
                        asset_id,
                        new_asset.display_name,
                        new_asset.media_type.as_str(),
                        extension,
                        new_asset.byte_size as i64,
                        modified_at,
                        new_asset.content_hash,
                        location.as_str(),
                        source_root,
                    ],
                )
                .map_err(|error| CoreError::Database(error.to_string()))?;
            reindex_asset_in(connection, &asset_id)?;
            Ok(UpsertOutcome::Updated(asset_id))
        }
        None => {
            let asset_id = ids::new_asset_id();
            connection
                .execute(
                    "INSERT INTO assets (asset_id, relative_path, display_name, media_type, \
                     extension, byte_size, modified_at, created_at, content_hash, location_kind, \
                     source_root, availability) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'available')",
                    params![
                        asset_id,
                        relative_path,
                        new_asset.display_name,
                        new_asset.media_type.as_str(),
                        extension,
                        new_asset.byte_size as i64,
                        modified_at,
                        new_asset.created_at.to_rfc3339(),
                        new_asset.content_hash,
                        location.as_str(),
                        source_root,
                    ],
                )
                .map_err(|error| CoreError::Database(error.to_string()))?;
            reindex_asset_in(connection, &asset_id)?;
            Ok(UpsertOutcome::Inserted(asset_id))
        }
    };
    commit(transaction)?;
    // `outcome` 本身就是 `Result`（各分支返回 `Ok(...)`），不能在外面再包一层。
    outcome
}

/// 更新技术元数据（尺寸、时长）。仅当解析出真实值时才写入。
pub fn set_asset_metrics(
    library: &Library,
    asset_id: &str,
    width: Option<u32>,
    height: Option<u32>,
    duration_ms: Option<u64>,
) -> Result<()> {
    library
        .connection()
        .execute(
            "UPDATE assets SET width = COALESCE(?2, width), height = COALESCE(?3, height), \
             duration_ms = COALESCE(?4, duration_ms) WHERE asset_id = ?1",
            params![
                asset_id,
                width.map(i64::from),
                height.map(i64::from),
                duration_ms.map(|value| value as i64),
            ],
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    Ok(())
}

pub fn set_asset_thumbnail(library: &Library, asset_id: &str, file_name: &str) -> Result<()> {
    library
        .connection()
        .execute(
            "UPDATE assets SET thumbnail = ?2 WHERE asset_id = ?1",
            params![asset_id, file_name],
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    Ok(())
}

pub fn set_asset_availability(
    library: &Library,
    asset_id: &str,
    availability: Availability,
) -> Result<()> {
    library
        .connection()
        .execute(
            "UPDATE assets SET availability = ?2 WHERE asset_id = ?1",
            params![asset_id, availability.as_str()],
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    Ok(())
}

/// 更新用户可编辑的元数据。传入 `None` 表示该字段不动；`Some(None)` 表示清空。
pub fn update_asset(library: &Library, asset_id: &str, patch: &AssetPatch) -> Result<()> {
    let connection = library.connection();
    let affected = connection
        .execute(
            "UPDATE assets SET \
               rating      = COALESCE(?2, rating), \
               favorite    = COALESCE(?3, favorite), \
               description = CASE WHEN ?4 THEN ?5 ELSE description END, \
               author      = CASE WHEN ?6 THEN ?7 ELSE author END, \
               source_url  = CASE WHEN ?8 THEN ?9 ELSE source_url END \
             WHERE asset_id = ?1",
            params![
                asset_id,
                patch.rating.map(i64::from),
                patch.favorite.map(|value| i64::from(value)),
                patch.description.is_some(),
                patch.description.clone().flatten(),
                patch.author.is_some(),
                patch.author.clone().flatten(),
                patch.source_url.is_some(),
                patch.source_url.clone().flatten(),
            ],
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    if affected == 0 {
        return Err(CoreError::NotFound(format!("资产不存在：{asset_id}")));
    }
    // 描述与来源 URL 参与全文索引。
    reindex_asset(library, asset_id)?;
    Ok(())
}

/// 移入回收站（软删除）。
pub fn trash_assets(library: &Library, asset_ids: &[String]) -> Result<u64> {
    let now = Utc::now().to_rfc3339();
    let mut affected = 0;
    let connection = library.connection();
    let transaction = begin(connection)?;
    for asset_id in asset_ids {
        affected += connection
            .execute(
                "UPDATE assets SET deleted_at = ?2 WHERE asset_id = ?1 AND deleted_at IS NULL",
                params![asset_id, now],
            )
            .map_err(|error| CoreError::Database(error.to_string()))? as u64;
    }
    // 这里**不**再重建全文索引：`reindex_asset` 的 body 只含名称/描述/作者/来源/路径/标签，
    // 不含 `deleted_at`，可见性由查询侧的 `deleted_at IS NULL` 决定（见 `reindex_asset` 的说明）。
    // 以前每次进回收站都白跑 4 条 SQL。
    commit(transaction)?;
    Ok(affected)
}

pub fn restore_assets(library: &Library, asset_ids: &[String]) -> Result<u64> {
    let mut affected = 0;
    let connection = library.connection();
    let transaction = begin(connection)?;
    for asset_id in asset_ids {
        affected += connection
            .execute(
                "UPDATE assets SET deleted_at = NULL WHERE asset_id = ?1 AND deleted_at IS NOT NULL",
                params![asset_id],
            )
            .map_err(|error| CoreError::Database(error.to_string()))? as u64;
    }
    // 同 `trash_assets`：body 不含 `deleted_at`，重建索引是纯浪费。
    commit(transaction)?;
    Ok(affected)
}

/// 彻底删除资产记录（`asset_tags` / `collection_assets` 靠外键级联清理）。
pub fn purge_assets(library: &Library, asset_ids: &[String]) -> Result<u64> {
    let connection = library.connection();
    let transaction = begin(connection)?;
    let mut affected = 0;
    for asset_id in asset_ids {
        connection
            .execute(
                "DELETE FROM asset_search WHERE asset_id = ?1",
                params![asset_id],
            )
            .map_err(|error| CoreError::Database(error.to_string()))?;
        affected += connection
            .execute("DELETE FROM assets WHERE asset_id = ?1", params![asset_id])
            .map_err(|error| CoreError::Database(error.to_string()))? as u64;
    }
    commit(transaction)?;
    Ok(affected)
}

// ---------------------------------------------------------------- 标签

/// 取标签 id；不存在则创建。名称大小写与空白不敏感。
pub fn ensure_tag(library: &Library, name: &str) -> Result<String> {
    ensure_tag_in(library.connection(), name)
}

/// 同 [`ensure_tag`]，但用调用方给的连接（事务内必须走这条）。
fn ensure_tag_in(connection: &Connection, name: &str) -> Result<String> {
    let folded = fold_tag_name(name);
    if folded.is_empty() {
        return Err(CoreError::Conflict("标签名不能为空".to_string()));
    }
    if let Some(existing) = connection
        .query_row(
            "SELECT tag_id FROM tags WHERE name_folded = ?1",
            params![folded],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| CoreError::Database(error.to_string()))?
    {
        return Ok(existing);
    }
    let tag_id = ids::new_tag_id();
    connection
        .execute(
            "INSERT INTO tags (tag_id, name, name_folded, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![tag_id, name.trim(), folded, Utc::now().to_rfc3339()],
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    Ok(tag_id)
}

/// 给一批资产打标签。返回实际新建的关联条数。
pub fn tag_assets(library: &Library, asset_ids: &[String], tag_names: &[String]) -> Result<u64> {
    let connection = library.connection();
    let transaction = begin(connection)?;
    let tag_ids: Vec<String> = tag_names
        .iter()
        .map(|name| ensure_tag_in(connection, name))
        .collect::<Result<Vec<_>>>()?;

    let mut inserted = 0;
    for asset_id in asset_ids {
        for tag_id in &tag_ids {
            inserted += connection
                .execute(
                    "INSERT OR IGNORE INTO asset_tags (asset_id, tag_id, source) \
                     VALUES (?1, ?2, 'user')",
                    params![asset_id, tag_id],
                )
                .map_err(|error| CoreError::Database(error.to_string()))? as u64;
        }
    }
    for asset_id in asset_ids {
        reindex_asset_in(connection, asset_id)?;
    }
    commit(transaction)?;
    Ok(inserted)
}

pub fn untag_assets(library: &Library, asset_ids: &[String], tag_names: &[String]) -> Result<u64> {
    let connection = library.connection();
    let mut removed = 0;
    for asset_id in asset_ids {
        for name in tag_names {
            let folded = fold_tag_name(name);
            removed += connection
                .execute(
                    "DELETE FROM asset_tags WHERE asset_id = ?1 AND tag_id IN \
                     (SELECT tag_id FROM tags WHERE name_folded = ?2)",
                    params![asset_id, folded],
                )
                .map_err(|error| CoreError::Database(error.to_string()))? as u64;
        }
    }
    // 清掉本次涉及、且已经没人引用的标签。这里**不能**一刀切删所有空标签：
    // 设置页里「新建标签」建的就是空标签，全局清理会把它顺手抹掉。
    for name in tag_names {
        connection
            .execute(
                "DELETE FROM tags WHERE name_folded = ?1 AND tag_id NOT IN \
                 (SELECT tag_id FROM asset_tags)",
                params![fold_tag_name(name)],
            )
            .map_err(|error| CoreError::Database(error.to_string()))?;
    }
    for asset_id in asset_ids {
        reindex_asset(library, asset_id)?;
    }
    Ok(removed)
}

/// 彻底删掉一个标签：先摘掉所有资产上的关联，再删标签本身。
///
/// 返回删掉的标签条数（0 表示本来就没有这个标签）。挂着这个标签的资产会
/// 重新索引一次，否则全文搜索里还能搜到已删的名字。
pub fn delete_tag(library: &Library, name: &str) -> Result<u64> {
    let folded = fold_tag_name(name);
    let connection = library.connection();
    let mut statement = connection
        .prepare(
            "SELECT at.asset_id FROM asset_tags at JOIN tags t ON t.tag_id = at.tag_id \
             WHERE t.name_folded = ?1",
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    let asset_ids: Vec<String> = statement
        .query_map(params![folded], |row| row.get::<_, String>(0))
        .map_err(|error| CoreError::Database(error.to_string()))?
        .filter_map(|row| row.ok())
        .collect();
    drop(statement);

    connection
        .execute(
            "DELETE FROM asset_tags WHERE tag_id IN \
             (SELECT tag_id FROM tags WHERE name_folded = ?1)",
            params![folded],
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    let removed = connection
        .execute("DELETE FROM tags WHERE name_folded = ?1", params![folded])
        .map_err(|error| CoreError::Database(error.to_string()))? as u64;

    for asset_id in asset_ids {
        reindex_asset(library, &asset_id)?;
    }
    Ok(removed)
}

/// 全部标签及引用计数（不含回收站资产）。
pub fn list_tags(library: &Library) -> Result<Vec<Tag>> {
    let mut statement = library
        .connection()
        .prepare(
            "SELECT t.tag_id, t.name, t.created_at, COUNT(at.asset_id) \
             FROM tags t \
             LEFT JOIN asset_tags at ON at.tag_id = t.tag_id \
             LEFT JOIN assets a ON a.asset_id = at.asset_id AND a.deleted_at IS NULL \
             GROUP BY t.tag_id, t.name, t.created_at \
             ORDER BY t.name_folded",
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    let rows = statement
        .query_map([], |row| {
            Ok(Tag {
                tag_id: row.get(0)?,
                name: row.get(1)?,
                created_at: parse_time(row.get::<_, String>(2)?),
                asset_count: row.get::<_, i64>(3)?.max(0) as u64,
            })
        })
        .map_err(|error| CoreError::Database(error.to_string()))?;

    let mut tags = Vec::new();
    for row in rows {
        tags.push(row.map_err(|error| CoreError::Database(error.to_string()))?);
    }
    Ok(tags)
}

// ---------------------------------------------------------------- 合集

pub fn create_collection(
    library: &Library,
    name: &str,
    parent_id: Option<&str>,
    description: Option<&str>,
) -> Result<String> {
    if name.trim().is_empty() {
        return Err(CoreError::Conflict("合集名不能为空".to_string()));
    }
    if let Some(parent) = parent_id {
        let exists = library
            .connection()
            .query_row(
                "SELECT 1 FROM collections WHERE collection_id = ?1",
                params![parent],
                |_| Ok(()),
            )
            .optional()
            .map_err(|error| CoreError::Database(error.to_string()))?;
        if exists.is_none() {
            return Err(CoreError::NotFound(format!("父合集不存在：{parent}")));
        }
    }
    let collection_id = ids::new_collection_id();
    library
        .connection()
        .execute(
            "INSERT INTO collections (collection_id, parent_id, name, description, position, created_at) \
             VALUES (?1, ?2, ?3, ?4, COALESCE((SELECT MAX(position) + 1 FROM collections WHERE parent_id IS ?2), 0), ?5)",
            params![collection_id, parent_id, name.trim(), description, Utc::now().to_rfc3339()],
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    Ok(collection_id)
}

pub fn list_collections(library: &Library) -> Result<Vec<Collection>> {
    let mut statement = library
        .connection()
        .prepare(
            "SELECT c.collection_id, c.parent_id, c.name, c.description, c.cover_asset_id, \
                    c.position, c.created_at, \
                    (SELECT COUNT(*) FROM collection_assets ca \
                     JOIN assets a ON a.asset_id = ca.asset_id AND a.deleted_at IS NULL \
                     WHERE ca.collection_id = c.collection_id), \
                    (SELECT COUNT(*) FROM collections child WHERE child.parent_id = c.collection_id) \
             FROM collections c ORDER BY c.name COLLATE NOCASE",
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    let rows = statement
        .query_map([], |row| {
            Ok(Collection {
                collection_id: row.get(0)?,
                parent_id: row.get(1)?,
                name: row.get(2)?,
                description: row.get(3)?,
                cover_asset_id: row.get(4)?,
                position: row.get(5)?,
                created_at: parse_time(row.get::<_, String>(6)?),
                asset_count: row.get::<_, i64>(7)?.max(0) as u64,
                child_count: row.get::<_, i64>(8)?.max(0) as u64,
            })
        })
        .map_err(|error| CoreError::Database(error.to_string()))?;

    let mut collections = Vec::new();
    for row in rows {
        collections.push(row.map_err(|error| CoreError::Database(error.to_string()))?);
    }
    Ok(collections)
}

/// 解析合集标识：既接受 id，也接受唯一的名字（命令行里手打 id 很不友好）。
pub fn resolve_collection(library: &Library, reference: &str) -> Result<String> {
    let connection = library.connection();
    if let Some(id) = connection
        .query_row(
            "SELECT collection_id FROM collections WHERE collection_id = ?1",
            params![reference],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| CoreError::Database(error.to_string()))?
    {
        return Ok(id);
    }
    let matches: Vec<String> = {
        let mut statement = connection
            .prepare("SELECT collection_id FROM collections WHERE name = ?1 COLLATE NOCASE")
            .map_err(|error| CoreError::Database(error.to_string()))?;
        let rows = statement
            .query_map(params![reference], |row| row.get::<_, String>(0))
            .map_err(|error| CoreError::Database(error.to_string()))?;
        let mut collected = Vec::new();
        for row in rows {
            collected.push(row.map_err(|error| CoreError::Database(error.to_string()))?);
        }
        collected
    };
    match matches.len() {
        0 => Err(CoreError::NotFound(format!("合集不存在：{reference}"))),
        1 => Ok(matches.into_iter().next().expect("长度已判定为 1")),
        _ => Err(CoreError::Conflict(format!(
            "合集名不唯一，请改用 id：{reference}"
        ))),
    }
}

pub fn add_to_collection(
    library: &Library,
    collection_id: &str,
    asset_ids: &[String],
) -> Result<u64> {
    let connection = library.connection();
    let transaction = begin(connection)?;
    let mut inserted = 0;
    for asset_id in asset_ids {
        inserted += connection
            .execute(
                "INSERT OR IGNORE INTO collection_assets (collection_id, asset_id, position) \
                 VALUES (?1, ?2, COALESCE((SELECT MAX(position) + 1 FROM collection_assets \
                 WHERE collection_id = ?1), 0))",
                params![collection_id, asset_id],
            )
            .map_err(|error| CoreError::Database(error.to_string()))? as u64;
    }
    commit(transaction)?;
    Ok(inserted)
}

pub fn remove_from_collection(
    library: &Library,
    collection_id: &str,
    asset_ids: &[String],
) -> Result<u64> {
    let connection = library.connection();
    let transaction = begin(connection)?;
    let mut removed = 0;
    for asset_id in asset_ids {
        removed += connection
            .execute(
                "DELETE FROM collection_assets WHERE collection_id = ?1 AND asset_id = ?2",
                params![collection_id, asset_id],
            )
            .map_err(|error| CoreError::Database(error.to_string()))? as u64;
    }
    commit(transaction)?;
    Ok(removed)
}

// ---------------------------------------------------------------- 全文索引

/// 重建单条资产的全文索引。
///
/// **回收站里的资产同样要入索引**。可见性是查询侧的事（`deleted_at IS NULL`），
/// 由 `where` 子句决定；如果在这里就把回收站条目排除掉，那么用户显式加
/// `--with-trash` / `--trash` 时会静默搜不到 —— 索引与「能不能看见」耦合在一起
/// 是一类很难查的错误。
pub fn reindex_asset(library: &Library, asset_id: &str) -> Result<()> {
    reindex_asset_in(library.connection(), asset_id)
}

/// 同 [`reindex_asset`]，但用调用方给的连接 —— 事务内必须走这条。
fn reindex_asset_in(connection: &Connection, asset_id: &str) -> Result<()> {
    connection
        .execute(
            "DELETE FROM asset_search WHERE asset_id = ?1",
            params![asset_id],
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;

    let row: Option<(String, Option<String>, Option<String>, Option<String>, String)> = connection
        .query_row(
            "SELECT a.display_name, a.description, a.author, a.source_url, a.relative_path \
             FROM assets a WHERE a.asset_id = ?1",
            params![asset_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|error| CoreError::Database(error.to_string()))?;

    let Some((display_name, description, author, source_url, relative_path)) = row else {
        return Ok(());
    };

    let tags: String = connection
        .query_row(
            "SELECT COALESCE(group_concat(t.name, ' '), '') FROM asset_tags at \
             JOIN tags t ON t.tag_id = at.tag_id WHERE at.asset_id = ?1",
            params![asset_id],
            |row| row.get(0),
        )
        .unwrap_or_default();

    let body = [
        display_name,
        description.unwrap_or_default(),
        author.unwrap_or_default(),
        source_url.unwrap_or_default(),
        relative_path,
        tags,
    ]
    .join("\n");

    connection
        .execute(
            "INSERT INTO asset_search (asset_id, body) VALUES (?1, ?2)",
            params![asset_id, body],
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;
    Ok(())
}

/// 全量重建索引。schema 索引策略变化后调用。
pub fn rebuild_search_index(library: &Library) -> Result<u64> {
    let connection = library.connection();
    connection
        .execute("DELETE FROM asset_search", [])
        .map_err(|error| CoreError::Database(error.to_string()))?;
    let ids: Vec<String> = {
        let mut statement = connection
            .prepare("SELECT asset_id FROM assets")
            .map_err(|error| CoreError::Database(error.to_string()))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| CoreError::Database(error.to_string()))?;
        let mut collected = Vec::new();
        for row in rows {
            collected.push(row.map_err(|error| CoreError::Database(error.to_string()))?);
        }
        collected
    };
    let mut count = 0;
    for asset_id in &ids {
        reindex_asset(library, asset_id)?;
        count += 1;
    }
    Ok(count)
}

/// 直接读一条 `SELECT COUNT(*)`。供 CLI 的统计命令复用。
pub fn count_where(connection: &Connection, sql: &str) -> Result<u64> {
    connection
        .query_row(sql, [], |row| row.get::<_, i64>(0))
        .map(|value| value.max(0) as u64)
        .map_err(|error| CoreError::Database(error.to_string()))
}

// ---------------------------------------------------------------- 磁盘定位

/// 还原一条资产在磁盘上的真实位置所需的信息。
#[derive(Debug, Clone)]
pub struct AssetLocation {
    pub relative_path: String,
    pub location_kind: String,
    pub source_root: Option<String>,
}

/// 一条资产的文件记录，供去重等需要访问磁盘的命令使用。
#[derive(Debug, Clone)]
pub struct AssetFileRecord {
    pub asset_id: String,
    pub location: AssetLocation,
    /// 媒体类型。调用方据此决定走哪条解码路径（图片 / 视频抽帧 / 音频波形）。
    pub media_type: MediaKind,
    pub byte_size: u64,
}

impl AssetLocation {
    /// 由库根目录推出磁盘绝对路径。把这段换算放在持久层，
    /// 是为了让 CLI / GUI 不会各自实现一份（那必然会出现不一致）。
    pub fn absolute_path(&self, library: &Library) -> Option<std::path::PathBuf> {
        let relative = PortableRelativePath::parse(&self.relative_path).ok()?;
        Some(library.absolute_path(
            &relative,
            LocationKind::parse(&self.location_kind),
            self.source_root.as_deref(),
        ))
    }
}

fn map_location_row(row: &Row<'_>) -> rusqlite::Result<AssetLocation> {
    Ok(AssetLocation {
        relative_path: row.get(0)?,
        location_kind: row.get(1)?,
        source_root: row.get(2)?,
    })
}

/// 取单条资产的磁盘位置。
pub fn get_asset_location(library: &Library, asset_id: &str) -> Result<Option<AssetLocation>> {
    library
        .connection()
        .query_row(
            "SELECT relative_path, location_kind, source_root FROM assets WHERE asset_id = ?1",
            params![asset_id],
            map_location_row,
        )
        .optional()
        .map_err(|error| CoreError::Database(error.to_string()))
}

/// 文件记录查询条件。
///
/// 过滤维度都是可选的，组合起来覆盖两类调用：`import` 只想要「本批刚入库的那几条」
/// 去生成缩略图（否则每次导入一个小文件都会重跑全库），`thumb` 想要「全库所有
/// 还没缩略图的图片/视频/音频」。
#[derive(Debug, Clone, Copy, Default)]
pub struct FileRecordQuery<'a> {
    /// 限定媒体类型。`None` 表示不限制；**空切片表示「什么都不要」**，
    /// 而不是「不过滤」—— 否则调用方传了空集合反而拿到全库。
    pub kinds: Option<&'a [MediaKind]>,
    /// 限定具体的资产。`None` 表示不限制。
    pub asset_ids: Option<&'a [String]>,
    /// 只取还没生成缩略图的，这样重复执行不会做无用功。
    pub only_without_thumbnail: bool,
}

/// 按条件列出资产的文件记录。
pub fn query_file_records(
    library: &Library,
    query: FileRecordQuery<'_>,
) -> Result<Vec<AssetFileRecord>> {
    let mut sql = String::from(
        "SELECT asset_id, relative_path, location_kind, source_root, media_type, byte_size \
         FROM assets WHERE deleted_at IS NULL",
    );
    let mut params: Vec<Value> = Vec::new();

    // 追加一个 `IN (...)` 条件。`start` 是这批参数在 `params` 里的起始下标，
    // 用于算出连续的占位符编号 —— 两组条件共存时编号必须接续，否则会互相串号。
    fn append_in(sql: &mut String, column: &str, start: usize, count: usize) {
        let placeholders: Vec<String> = (0..count)
            .map(|index| format!("?{}", start + index))
            .collect();
        sql.push_str(&format!(" AND {column} IN ({})", placeholders.join(", ")));
    }

    if let Some(kinds) = query.kinds {
        if kinds.is_empty() {
            return Ok(Vec::new());
        }
        let start = params.len() + 1;
        for kind in kinds {
            params.push(Value::Text(kind.as_str().to_string()));
        }
        append_in(&mut sql, "media_type", start, kinds.len());
    }

    if let Some(asset_ids) = query.asset_ids {
        if asset_ids.is_empty() {
            return Ok(Vec::new());
        }
        let start = params.len() + 1;
        for asset_id in asset_ids {
            params.push(Value::Text(asset_id.clone()));
        }
        append_in(&mut sql, "asset_id", start, asset_ids.len());
    }

    if query.only_without_thumbnail {
        sql.push_str(" AND thumbnail IS NULL");
    }
    sql.push_str(" ORDER BY relative_path");

    let connection = library.connection();
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| CoreError::Database(error.to_string()))?;

    let map = |row: &Row<'_>| -> rusqlite::Result<AssetFileRecord> {
        Ok(AssetFileRecord {
            asset_id: row.get(0)?,
            location: AssetLocation {
                relative_path: row.get(1)?,
                location_kind: row.get(2)?,
                source_root: row.get(3)?,
            },
            media_type: MediaKind::parse(&row.get::<_, String>(4)?),
            byte_size: row.get::<_, i64>(5)?.max(0) as u64,
        })
    };

    let rows = statement
        .query_map(rusqlite::params_from_iter(params), map)
        .map_err(|error| CoreError::Database(error.to_string()))?;

    let mut records = Vec::new();
    for row in rows {
        records.push(row.map_err(|error| CoreError::Database(error.to_string()))?);
    }
    Ok(records)
}

/// 列出资产的文件记录。
///
/// `kinds` 为 `Some` 时按媒体类型过滤（可给多个，例如「图片 + 视频 + 音频」——
/// 这三类都能出缩略图）。
pub fn list_file_records(
    library: &Library,
    kinds: Option<&[MediaKind]>,
    only_without_thumbnail: bool,
) -> Result<Vec<AssetFileRecord>> {
    query_file_records(
        library,
        FileRecordQuery {
            kinds,
            asset_ids: None,
            only_without_thumbnail,
        },
    )
}

/// 列出指定资产的文件记录。`import` 用它把缩略图范围限制在本批。
pub fn list_file_records_for(
    library: &Library,
    asset_ids: &[String],
    only_without_thumbnail: bool,
) -> Result<Vec<AssetFileRecord>> {
    query_file_records(
        library,
        FileRecordQuery {
            kinds: None,
            asset_ids: Some(asset_ids),
            only_without_thumbnail,
        },
    )
}

/// 便于测试与诊断：库中是否存在该路径。
pub fn path_exists(library: &Library, relative_path: &str) -> Result<bool> {
    let found = library
        .connection()
        .query_row(
            "SELECT 1 FROM assets WHERE relative_path = ?1",
            params![relative_path],
            |_| Ok(()),
        )
        .optional()
        .map_err(|error| CoreError::Database(error.to_string()))?;
    Ok(found.is_some())
}

/// 让 `LibraryStats` 在本模块可用（CLI 侧统一从这里取，避免两处实现）。
pub fn stats(library: &Library) -> Result<LibraryStats> {
    library.stats()
}
