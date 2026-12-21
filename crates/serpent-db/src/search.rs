//! 查询构造与执行。
//!
//! 过滤语义与原项目一致：**同一子句内多个值取 OR，不同子句之间取 AND**。
//!
//! 全文搜索走 `asset_search` 上的 trigram FTS5。trigram 要求词条至少 3 个字符，
//! 否则索引里根本不存在对应的 gram；原项目对此的处理是「Worker 侧用同样的精确谓词
//! 兜底」，这里用 `LIKE` 实现同一件事 —— 否则搜「猫」这类单字会静默返回空结果，
//! 那是最糟糕的一种 bug：用户以为库里没有，其实是搜索坏了。

use rusqlite::types::Value;
use serpent_core::{fold_tag_name, CoreError, SearchRequest};

use crate::library::{Library, Result};

/// trigram 分词器的最短可索引长度。
const TRIGRAM_MIN_CHARS: usize = 3;

/// 一条 WHERE 子句及其绑定参数。
pub struct QueryPlan {
    pub where_sql: String,
    pub params: Vec<Value>,
}

/// 可搜索文本拼平后的表达式。
///
/// 用于给不足 3 字符的词条做 `LIKE` 兜底；与写入 `asset_search.body` 的内容保持一致，
/// 否则「短词能搜到、长词搜不到」这类不一致会非常难查。
pub const SEARCHABLE_TEXT_EXPRESSION: &str = "COALESCE(a.display_name, '') || ' ' || \
     COALESCE(a.description, '') || ' ' || COALESCE(a.author, '') || ' ' || \
     COALESCE(a.source_url, '') || ' ' || COALESCE(a.relative_path, '') || ' ' || \
     COALESCE((SELECT group_concat(t.name, ' ') FROM asset_tags at \
               JOIN tags t ON t.tag_id = at.tag_id WHERE at.asset_id = a.asset_id), '')";

/// 把 [`SearchRequest`] 编译成 SQL。
pub fn build_plan(request: &SearchRequest) -> QueryPlan {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();

    // ---- 回收站可见性 ----
    if request.filter.trashed_only {
        clauses.push("a.deleted_at IS NOT NULL".to_string());
    } else if !request.filter.include_trashed {
        clauses.push("a.deleted_at IS NULL".to_string());
    }

    // ---- 媒体类型 ----
    if !request.filter.kinds.is_empty() {
        let placeholders = vec!["?"; request.filter.kinds.len()].join(", ");
        clauses.push(format!("a.media_type IN ({placeholders})"));
        for kind in &request.filter.kinds {
            params.push(Value::Text(kind.as_str().to_string()));
        }
    }

    // ---- 扩展名 ----
    if !request.filter.extensions.is_empty() {
        let placeholders = vec!["?"; request.filter.extensions.len()].join(", ");
        clauses.push(format!("a.extension IN ({placeholders})"));
        for extension in &request.filter.extensions {
            // 用户在命令行上写 `--ext png`，这里必须接受裸扩展名。
            params.push(Value::Text(
                serpent_core::media::normalize_extension_input(extension),
            ));
        }
    }

    // ---- 评分 / 收藏 ----
    if let Some(min_rating) = request.filter.min_rating {
        clauses.push("a.rating >= ?".to_string());
        params.push(Value::Integer(i64::from(min_rating)));
    }
    if request.filter.favorite_only {
        clauses.push("a.favorite = 1".to_string());
    }

    // ---- 标签（全部具备 = AND）----
    for tag in &request.filter.tags_all {
        clauses.push(
            "EXISTS (SELECT 1 FROM asset_tags at JOIN tags t ON t.tag_id = at.tag_id \
             WHERE at.asset_id = a.asset_id AND t.name_folded = ?)"
                .to_string(),
        );
        params.push(Value::Text(fold_tag_name(tag)));
    }

    // ---- 标签（至少一个 = OR）----
    if !request.filter.tags_any.is_empty() {
        let placeholders = vec!["?"; request.filter.tags_any.len()].join(", ");
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM asset_tags at JOIN tags t ON t.tag_id = at.tag_id \
             WHERE at.asset_id = a.asset_id AND t.name_folded IN ({placeholders}))"
        ));
        for tag in &request.filter.tags_any {
            params.push(Value::Text(fold_tag_name(tag)));
        }
    }

    // ---- 合集 ----
    if let Some(collection_id) = &request.filter.collection_id {
        clauses.push(
            "EXISTS (SELECT 1 FROM collection_assets ca \
             WHERE ca.asset_id = a.asset_id AND ca.collection_id = ?)"
                .to_string(),
        );
        params.push(Value::Text(collection_id.clone()));
    }

    // ---- 目录前缀 ----
    if let Some(prefix) = &request.filter.folder_prefix {
        let trimmed = prefix.trim_matches('/');
        if !trimmed.is_empty() {
            clauses.push("(a.relative_path = ? OR a.relative_path LIKE ? ESCAPE '\\')".to_string());
            params.push(Value::Text(trimmed.to_string()));
            params.push(Value::Text(format!("{}/%", escape_like(trimmed))));
        }
    }

    // ---- 尺寸 ----
    if let Some(min_width) = request.filter.min_width {
        clauses.push("a.width IS NOT NULL AND a.width >= ?".to_string());
        params.push(Value::Integer(i64::from(min_width)));
    }
    if let Some(min_height) = request.filter.min_height {
        clauses.push("a.height IS NOT NULL AND a.height >= ?".to_string());
        params.push(Value::Integer(i64::from(min_height)));
    }
    if let Some(min_long_edge) = request.filter.min_long_edge {
        clauses.push(
            "a.width IS NOT NULL AND a.height IS NOT NULL AND MAX(a.width, a.height) >= ?"
                .to_string(),
        );
        params.push(Value::Integer(i64::from(min_long_edge)));
    }

    if let Some(availability) = request.filter.availability {
        clauses.push("a.availability = ?".to_string());
        params.push(Value::Text(availability.as_str().to_string()));
    }

    // ---- 全文 ----
    if let Some(text) = request.text.as_deref() {
        apply_text_search(text, &mut clauses, &mut params);
    }

    QueryPlan {
        where_sql: if clauses.is_empty() {
            "1 = 1".to_string()
        } else {
            clauses.join(" AND ")
        },
        params,
    }
}

fn apply_text_search(text: &str, clauses: &mut Vec<String>, params: &mut Vec<Value>) {
    for raw_term in text.split_whitespace() {
        let exclude = raw_term.starts_with('-');
        let term = raw_term.trim_start_matches('-');
        if term.is_empty() {
            continue;
        }

        if term.chars().count() >= TRIGRAM_MIN_CHARS {
            // trigram FTS：把词条整体加上双引号做短语查询，等价于子串匹配。
            let quoted = format!("\"{}\"", term.replace('"', "\"\""));
            if exclude {
                clauses.push(
                    "a.asset_id NOT IN (SELECT asset_id FROM asset_search \
                     WHERE asset_search MATCH ?)"
                        .to_string(),
                );
            } else {
                clauses.push(
                    "a.asset_id IN (SELECT asset_id FROM asset_search \
                     WHERE asset_search MATCH ?)"
                        .to_string(),
                );
            }
            params.push(Value::Text(quoted));
        } else {
            // 词条太短，trigram 索引里不存在 → 用 LIKE 做同样的子串判断。
            let pattern = format!("%{}%", escape_like(term));
            let operator = if exclude { "NOT LIKE" } else { "LIKE" };
            clauses.push(format!(
                "({SEARCHABLE_TEXT_EXPRESSION}) {operator} ? ESCAPE '\\'"
            ));
            params.push(Value::Text(pattern));
        }
    }
}

/// 转义 `LIKE` 的通配符，避免用户输入的 `%` / `_` 被当成通配符。
fn escape_like(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// 按条件统计条目数（用于分页总数）。
pub fn count(library: &Library, request: &SearchRequest) -> Result<u64> {
    let plan = build_plan(request);
    let sql = format!("SELECT COUNT(*) FROM assets a WHERE {}", plan.where_sql);
    library
        .connection()
        .query_row(&sql, rusqlite::params_from_iter(plan.params), |row| {
            row.get::<_, i64>(0)
        })
        .map(|value| value.max(0) as u64)
        .map_err(|error| CoreError::Database(error.to_string()))
}

/// 执行查询，返回资产列表（带标签）。
pub fn search(library: &Library, request: &SearchRequest) -> Result<Vec<serpent_core::Asset>> {
    let plan = build_plan(request);
    // 排序字段与方向都来自白名单枚举，不存在注入面。
    // 末尾固定追加 `relative_path`，保证同值行的顺序稳定（分页不会跳条目）。
    let sql = format!(
        "SELECT {} FROM assets a WHERE {} ORDER BY {} {}, a.relative_path ASC LIMIT ? OFFSET ?",
        crate::catalog::ASSET_COLUMNS,
        plan.where_sql,
        request.sort.sql(),
        request.order.sql(),
    );

    let mut params = plan.params;
    params.push(Value::Integer(i64::from(request.limit)));
    params.push(Value::Integer(i64::from(request.offset)));

    let connection = library.connection();
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| CoreError::Database(error.to_string()))?;
    let rows = statement
        .query_map(
            rusqlite::params_from_iter(params),
            crate::catalog::map_asset_row,
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;

    let mut assets = Vec::new();
    for row in rows {
        assets.push(row.map_err(|error| CoreError::Database(error.to_string()))?);
    }
    crate::catalog::attach_tags(library, &mut assets)?;
    Ok(assets)
}

/// 按 id 批量取资产，保持传入顺序，跳过不存在的 id。
pub fn get_many(library: &Library, asset_ids: &[String]) -> Result<Vec<serpent_core::Asset>> {
    if asset_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; asset_ids.len()].join(", ");
    let sql = format!(
        "SELECT {} FROM assets a WHERE a.asset_id IN ({placeholders})",
        crate::catalog::ASSET_COLUMNS
    );
    let params: Vec<Value> = asset_ids
        .iter()
        .map(|id| Value::Text(id.clone()))
        .collect();

    let connection = library.connection();
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| CoreError::Database(error.to_string()))?;
    let rows = statement
        .query_map(
            rusqlite::params_from_iter(params),
            crate::catalog::map_asset_row,
        )
        .map_err(|error| CoreError::Database(error.to_string()))?;

    let mut found = std::collections::HashMap::new();
    for row in rows {
        let asset = row.map_err(|error| CoreError::Database(error.to_string()))?;
        found.insert(asset.asset_id.clone(), asset);
    }

    let mut ordered: Vec<serpent_core::Asset> = Vec::new();
    for id in asset_ids {
        if let Some(asset) = found.remove(id) {
            ordered.push(asset);
        }
    }
    crate::catalog::attach_tags(library, &mut ordered)?;
    Ok(ordered)
}

/// 按相对路径查一条资产。
pub fn get_by_relative_path(
    library: &Library,
    relative_path: &str,
) -> Result<Option<serpent_core::Asset>> {
    let sql = format!(
        "SELECT {} FROM assets a WHERE a.relative_path = ?1",
        crate::catalog::ASSET_COLUMNS
    );
    let asset = library
        .connection()
        .query_row(&sql, [relative_path], crate::catalog::map_asset_row)
        .ok();
    let mut assets: Vec<serpent_core::Asset> = asset.into_iter().collect();
    crate::catalog::attach_tags(library, &mut assets)?;
    Ok(assets.pop())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serpent_core::{AssetFilter, MediaKind, SearchRequest};

    fn text_params(plan: &QueryPlan) -> Vec<String> {
        plan.params
            .iter()
            .filter_map(|value| match value {
                Value::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn excludes_trashed_by_default() {
        let plan = build_plan(&SearchRequest::default());
        assert!(plan.where_sql.contains("a.deleted_at IS NULL"));
    }

    #[test]
    fn multiple_kinds_become_one_in_clause() {
        let request = SearchRequest {
            filter: AssetFilter {
                kinds: vec![MediaKind::Image, MediaKind::Video],
                ..AssetFilter::default()
            },
            ..SearchRequest::default()
        };
        let plan = build_plan(&request);
        assert!(plan.where_sql.contains("a.media_type IN (?, ?)"));
        assert_eq!(text_params(&plan), vec!["image", "video"]);
    }

    #[test]
    fn long_terms_go_to_fts_and_short_terms_fall_back_to_like() {
        let request = SearchRequest {
            text: Some("hero 猫 -draft".to_string()),
            ..SearchRequest::default()
        };
        let plan = build_plan(&request);

        // hero 走 FTS；猫 只有 1 个字符，必须走 LIKE 兜底，否则会静默搜不到。
        assert!(plan.where_sql.contains("asset_search MATCH"));
        assert!(plan.where_sql.contains("LIKE ?"));
        let params = text_params(&plan);
        assert!(params.contains(&"\"hero\"".to_string()));
        assert!(params.contains(&"%猫%".to_string()));
        // 排除项用 NOT IN / NOT LIKE。
        assert!(plan.where_sql.contains("NOT IN (SELECT asset_id FROM asset_search"));
        assert!(params.contains(&"\"draft\"".to_string()));
    }

    #[test]
    fn like_wildcards_in_user_input_are_escaped() {
        // 必须用「短于 3 字符」的输入才能走到 LIKE 兜底分支：
        // `50%` 是 3 个字符，会被当成 FTS 词条，而 trigram 下 `%` 不是通配符。
        let request = SearchRequest {
            text: Some("a%".to_string()),
            ..SearchRequest::default()
        };
        let plan = build_plan(&request);
        let params = text_params(&plan);
        assert!(params.contains(&"%a\\%%".to_string()), "实际参数：{params:?}");
        assert!(plan.where_sql.contains("ESCAPE"));
    }

    #[test]
    fn three_char_terms_with_percent_stay_in_fts() {
        // 边界确认：3 字符即进入 trigram 索引，此时 `%` 是普通字符。
        let request = SearchRequest {
            text: Some("50%".to_string()),
            ..SearchRequest::default()
        };
        let plan = build_plan(&request);
        assert!(plan.where_sql.contains("asset_search MATCH"));
        assert_eq!(text_params(&plan), vec!["\"50%\"".to_string()]);
    }

    #[test]
    fn tag_names_are_folded_for_matching() {
        let request = SearchRequest {
            filter: AssetFilter {
                tags_all: vec!["  Hero  Art ".to_string()],
                ..AssetFilter::default()
            },
            ..SearchRequest::default()
        };
        let plan = build_plan(&request);
        assert_eq!(text_params(&plan), vec!["hero art"]);
    }

    #[test]
    fn empty_request_is_valid_sql_predicate() {
        let plan = build_plan(&SearchRequest::default());
        assert!(!plan.where_sql.is_empty());
        assert!(!plan.where_sql.contains("AND AND"));
    }
}
