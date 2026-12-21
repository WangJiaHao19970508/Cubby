//! `list` / `search` 的共用查询逻辑。

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use serpent_core::{AssetFilter, Availability, MediaKind, SearchRequest, SortField, SortOrder};
use serpent_db::Library;

use crate::cli::FilterArgs;
use crate::output;

/// 校验媒体类型名，拼错时明确报错。
///
/// 刻意不用 `MediaKind::parse`：它为了宽容读取会把无法识别的值降级成 `other`，
/// 但在命令行上「用户把 `video` 打成 `vido`」应该是报错并在选项里挑明，
/// 而不是静默返回一堆 other 类型的结果。
fn parse_kind(value: &str) -> Result<MediaKind> {
    let normalized = value.trim().to_ascii_lowercase();
    let known = [
        MediaKind::Image,
        MediaKind::Video,
        MediaKind::Audio,
        MediaKind::Text,
        MediaKind::Model,
        MediaKind::Document,
        MediaKind::Font,
        MediaKind::Other,
    ];
    known
        .into_iter()
        .find(|kind| kind.as_str() == normalized)
        .ok_or_else(|| {
            anyhow!(
                "未知的媒体类型 {value:?}，可选：image / video / audio / text / model / document / font / other"
            )
        })
}

/// 把命令行参数编译成 [`SearchRequest`]。需要库上下文来把合集名解析成 id。
pub fn build_request(
    filter: &FilterArgs,
    text: Option<String>,
    library: &Library,
) -> Result<SearchRequest> {
    let kinds = filter
        .kinds
        .iter()
        .map(|value| parse_kind(value))
        .collect::<Result<Vec<_>>>()?;

    let sort = SortField::parse(&filter.sort).ok_or_else(|| {
        anyhow!(
            "未知的排序字段 {:?}，可选：name / modified / created / size / long_edge / duration / rating",
            filter.sort
        )
    })?;

    let collection_id = match &filter.collection {
        Some(reference) => Some(
            serpent_db::resolve_collection(library, reference)
                .with_context(|| format!("无法解析合集 {reference:?}"))?,
        ),
        None => None,
    };

    Ok(SearchRequest {
        text,
        filter: AssetFilter {
            kinds,
            extensions: filter.extensions.clone(),
            min_rating: filter.rating,
            favorite_only: filter.favorite,
            tags_all: filter.tags.clone(),
            tags_any: filter.any_tags.clone(),
            collection_id,
            folder_prefix: filter.folder.clone(),
            min_width: filter.min_width,
            min_height: filter.min_height,
            min_long_edge: filter.min_long_edge,
            include_trashed: filter.with_trash,
            trashed_only: filter.trash,
            availability: if filter.missing {
                Some(Availability::Missing)
            } else {
                None
            },
        },
        sort,
        order: if filter.desc {
            SortOrder::Desc
        } else {
            SortOrder::Asc
        },
        limit: filter.limit,
        offset: filter.offset,
    })
}

pub fn run_list(library_path: &str, filter: &FilterArgs) -> Result<()> {
    run(library_path, filter, None)
}

pub fn run_search(
    library_path: &str,
    filter: &FilterArgs,
    query: &[String],
    exclude: &[String],
) -> Result<()> {
    // 排除词统一编码成查询串里的 `-词`，让持久层只有一条排除逻辑。
    let mut terms: Vec<String> = query
        .iter()
        .map(|term| term.trim().to_string())
        .filter(|term| !term.is_empty())
        .collect();
    for term in exclude {
        let trimmed = term.trim();
        if !trimmed.is_empty() {
            terms.push(format!("-{trimmed}"));
        }
    }

    let text = if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    };
    run(library_path, filter, text)
}

fn run(library_path: &str, filter: &FilterArgs, text: Option<String>) -> Result<()> {
    let library = Library::open(Path::new(library_path))
        .with_context(|| format!("无法打开资源库 {library_path}"))?;
    let request = build_request(filter, text, &library)?;

    let total = serpent_db::count(&library, &request)?;
    let assets = serpent_db::search(&library, &request)?;

    if filter.json {
        let payload = serde_json::json!({
            "total": total,
            "returned": assets.len(),
            "offset": request.offset,
            "assets": assets,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    output::print_asset_table(&assets);
    if total == 0 {
        // 明确区分「库里本来就空」和「这次只是没匹配上」——两者该做的事完全不同。
        if library.stats()?.assets == 0 {
            println!("\n资源库里还没有资产，先用 `serpent import` 导入一些吧。");
        } else {
            println!("\n没有匹配的条目。");
        }
    } else {
        println!(
            "\n共 {} 条，本次显示 {} 条（offset {}）",
            output::format_count(total),
            assets.len(),
            request.offset
        );
    }
    Ok(())
}
