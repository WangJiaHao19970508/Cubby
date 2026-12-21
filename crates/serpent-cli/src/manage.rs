//! `init` / `info` / `verify` / `tag` / `collection` / `thumb` / `dedupe` / `roots` / `reindex`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serpent_db::Library;

use crate::cli::{
    CollectionAction, CollectionArgs, DedupeArgs, LibraryArg, TagAction, TagArgs, ThumbArgs,
};
use crate::output;

pub fn init(args: &LibraryArg) -> Result<()> {
    let library = Library::create(Path::new(&args.library))
        .with_context(|| format!("无法创建资源库 {}", args.library))?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "library": library.root().to_string_lossy(),
                "database": Library::database_path(library.root()).to_string_lossy(),
                "assets": library.assets_dir().to_string_lossy(),
                "schemaVersion": serpent_db::SCHEMA_VERSION,
            }))?
        );
        return Ok(());
    }
    output::print_section("资源库已就绪");
    output::print_pairs(&[
        ("库根目录".to_string(), library.root().to_string_lossy().to_string()),
        (
            "数据库".to_string(),
            Library::database_path(library.root())
                .to_string_lossy()
                .to_string(),
        ),
        (
            "资产目录".to_string(),
            library.assets_dir().to_string_lossy().to_string(),
        ),
        (
            "缩略图目录".to_string(),
            library.thumbnails_dir().to_string_lossy().to_string(),
        ),
    ]);
    Ok(())
}

pub fn set(args: &crate::cli::SetArgs) -> Result<()> {
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}", args.library))?;

    if let Some(rating) = args.rating {
        if rating > 5 {
            return Err(anyhow::anyhow!("评分必须在 0–5 之间，收到 {rating}"));
        }
    }

    // 先解析 `--clear`，未知字段直接报错，避免用户以为清空了其实没有。
    let mut clear_description = false;
    let mut clear_author = false;
    let mut clear_source_url = false;
    for field in &args.clear {
        match field.trim().to_ascii_lowercase().as_str() {
            "description" | "desc" => clear_description = true,
            "author" => clear_author = true,
            "source-url" | "source_url" | "url" => clear_source_url = true,
            other => {
                return Err(anyhow::anyhow!(
                    "未知的字段 {other:?}，可选：description / author / source-url"
                ))
            }
        }
    }

    let favorite = if args.favorite {
        Some(true)
    } else if args.unfavorite {
        Some(false)
    } else {
        None
    };

    let patch = serpent_core::AssetPatch {
        rating: args.rating,
        favorite,
        // Some(None) 表示清空；Some(Some(v)) 表示写入；None 表示不改。
        description: if clear_description {
            Some(None)
        } else {
            args.description.clone().map(Some)
        },
        author: if clear_author {
            Some(None)
        } else {
            args.author.clone().map(Some)
        },
        source_url: if clear_source_url {
            Some(None)
        } else {
            args.source_url.clone().map(Some)
        },
    };

    let mut changed = 0u64;
    for asset_id in &args.asset_ids {
        serpent_db::update_asset(&library, asset_id, &patch)?;
        changed += 1;
    }

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &serde_json::json!({ "updated": changed, "assetIds": args.asset_ids })
            )?
        );
    } else {
        println!("已更新 {} 个资产", output::format_count(changed));
    }
    Ok(())
}

pub fn trash(args: &crate::cli::IdArgs) -> Result<()> {
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}", args.library))?;
    let moved = serpent_db::trash_assets(&library, &args.asset_ids)?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "trashed": moved }))?
        );
    } else {
        println!(
            "已移入回收站 {} 个（可随时用 restore 恢复）",
            output::format_count(moved)
        );
    }
    Ok(())
}

pub fn restore(args: &crate::cli::IdArgs) -> Result<()> {
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}", args.library))?;
    let restored = serpent_db::restore_assets(&library, &args.asset_ids)?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "restored": restored }))?
        );
    } else {
        println!("已从回收站恢复 {} 个", output::format_count(restored));
    }
    Ok(())
}

pub fn purge(args: &crate::cli::IdArgs) -> Result<()> {
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}", args.library))?;

    // 只允许彻底删除已经在回收站里的条目：跳过这一步就等于给了一个无提示的永久删除，
    // 那不是这个工具该有的默认行为。
    let assets = serpent_db::get_many(&library, &args.asset_ids)?;
    let (trashed, live): (Vec<_>, Vec<_>) = assets
        .iter()
        .partition(|asset| asset.is_trashed());

    if !live.is_empty() {
        let names: Vec<&str> = live
            .iter()
            .map(|asset| asset.relative_path.as_str())
            .collect();
        return Err(anyhow::anyhow!(
            "以下资产还在回收站之外，拒绝彻底删除（请先 trash）：{}",
            names.join("、")
        ));
    }

    let trashed_ids: Vec<String> = trashed.iter().map(|asset| asset.asset_id.clone()).collect();
    let removed = serpent_db::purge_assets(&library, &trashed_ids)?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "purged": removed }))?
        );
    } else {
        println!("已彻底删除 {} 条记录", output::format_count(removed));
    }
    Ok(())
}

pub fn info(args: &LibraryArg) -> Result<()> {
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}", args.library))?;
    let stats = library.stats()?;
    let roots = library.scan_roots()?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "library": library.root().to_string_lossy(),
                "schemaVersion": serpent_db::SCHEMA_VERSION,
                "stats": {
                    "assets": stats.assets,
                    "trashed": stats.trashed,
                    "missing": stats.missing,
                    "totalBytes": stats.total_bytes,
                    "tags": stats.tags,
                    "collections": stats.collections,
                    "thumbnails": stats.thumbnails,
                },
                "byKind": stats.by_kind.iter()
                    .map(|(kind, count)| serde_json::json!({ "kind": kind.as_str(), "count": count }))
                    .collect::<Vec<_>>(),
                "scanRoots": roots.iter().map(|root| root.absolute_path.clone()).collect::<Vec<_>>(),
            }))?
        );
        return Ok(());
    }

    output::print_section("资源库");
    output::print_pairs(&[
        ("库根目录".to_string(), library.root().to_string_lossy().to_string()),
        ("资产".to_string(), output::format_count(stats.assets)),
        ("占用".to_string(), output::format_bytes(stats.total_bytes)),
        ("标签".to_string(), output::format_count(stats.tags)),
        ("合集".to_string(), output::format_count(stats.collections)),
        ("缩略图".to_string(), output::format_count(stats.thumbnails)),
        ("回收站".to_string(), output::format_count(stats.trashed)),
        ("文件缺失".to_string(), output::format_count(stats.missing)),
    ]);

    if !stats.by_kind.is_empty() {
        output::print_section("按类型");
        let rows: Vec<(String, String)> = stats
            .by_kind
            .iter()
            .map(|(kind, count)| (kind.as_str().to_string(), output::format_count(*count)))
            .collect();
        output::print_pairs(&rows);
    }

    if !roots.is_empty() {
        output::print_section("扫描根");
        for root in &roots {
            println!("  {}", root.absolute_path);
        }
    }
    Ok(())
}

pub fn verify(args: &LibraryArg) -> Result<()> {
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}", args.library))?;
    let report = library.verify()?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "sqliteOk": report.sqlite_ok,
                "sqliteMessage": report.sqlite_message,
                "checkedAssets": report.checked_assets,
                "missingCount": report.missing_asset_ids.len(),
                "missingAssetIds": report.missing_asset_ids,
            }))?
        );
        return Ok(());
    }

    output::print_section("完整性校验");
    output::print_pairs(&[
        (
            "SQLite".to_string(),
            if report.sqlite_ok {
                "正常".to_string()
            } else {
                format!("异常：{}", report.sqlite_message)
            },
        ),
        (
            "已检查资产".to_string(),
            output::format_count(report.checked_assets),
        ),
        (
            "文件缺失".to_string(),
            output::format_count(report.missing_asset_ids.len() as u64),
        ),
    ]);
    for asset_id in report.missing_asset_ids.iter().take(20) {
        println!("  缺失：{asset_id}");
    }
    if report.missing_asset_ids.len() > 20 {
        println!("  …还有 {} 条", report.missing_asset_ids.len() - 20);
    }
    println!(
        "\n校验只做检查，不会改动任何数据。若要修正状态，请显式执行后续命令。"
    );
    Ok(())
}

pub fn roots(args: &LibraryArg) -> Result<()> {
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}", args.library))?;
    let roots = library.scan_roots()?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&roots)?);
        return Ok(());
    }
    if roots.is_empty() {
        println!("（没有登记任何扫描根；只有复制模式或从未导入过才会有此情况）");
        return Ok(());
    }
    output::print_section("扫描根");
    for root in &roots {
        println!("  {}", root.absolute_path);
        println!(
            "    加入于 {}，上次扫描 {}",
            root.added_at,
            root.last_scanned_at.as_deref().unwrap_or("从未")
        );
    }
    Ok(())
}

pub fn reindex(args: &LibraryArg) -> Result<()> {
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}", args.library))?;
    let count = serpent_db::rebuild_search_index(&library)?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "reindexed": count }))?
        );
    } else {
        println!("已重建全文索引：{} 条", output::format_count(count));
    }
    Ok(())
}

pub fn tag(args: &TagArgs) -> Result<()> {
    match &args.action {
        TagAction::Add {
            library,
            asset_ids,
            tags,
            json,
        } => {
            let library = Library::open(Path::new(library))
                .with_context(|| format!("无法打开资源库 {library}"))?;
            let linked = serpent_db::tag_assets(&library, asset_ids, tags)?;
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({ "linked": linked, "tags": tags })
                    )?
                );
            } else {
                println!(
                    "已建立 {linked} 条标签关联（{} 个资产 × {} 个标签）",
                    asset_ids.len(),
                    tags.len()
                );
            }
            Ok(())
        }
        TagAction::Remove {
            library,
            asset_ids,
            tags,
            json,
        } => {
            let library = Library::open(Path::new(library))
                .with_context(|| format!("无法打开资源库 {library}"))?;
            let removed = serpent_db::untag_assets(&library, asset_ids, tags)?;
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "removed": removed }))?
                );
            } else {
                println!("已移除 {removed} 条标签关联");
            }
            Ok(())
        }
        TagAction::List { library, json } => {
            let library = Library::open(Path::new(library))
                .with_context(|| format!("无法打开资源库 {library}"))?;
            let tags = serpent_db::list_tags(&library)?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&tags)?);
                return Ok(());
            }
            if tags.is_empty() {
                println!("（还没有任何标签）");
                return Ok(());
            }
            output::print_section("标签");
            let rows: Vec<(String, String)> = tags
                .iter()
                .map(|tag| (tag.name.clone(), output::format_count(tag.asset_count)))
                .collect();
            output::print_pairs(&rows);
            Ok(())
        }
    }
}

pub fn collection(args: &CollectionArgs) -> Result<()> {
    match &args.action {
        CollectionAction::Create {
            library,
            name,
            parent,
            description,
            json,
        } => {
            let library = Library::open(Path::new(library))
                .with_context(|| format!("无法打开资源库 {library}"))?;
            let parent_id = match parent {
                Some(reference) => Some(serpent_db::resolve_collection(&library, reference)?),
                None => None,
            };
            let collection_id = serpent_db::create_collection(
                &library,
                name,
                parent_id.as_deref(),
                description.as_deref(),
            )?;
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({ "collectionId": collection_id, "name": name })
                    )?
                );
            } else {
                println!("已创建合集 {name}（{collection_id}）");
            }
            Ok(())
        }
        CollectionAction::List { library, json } => {
            let library = Library::open(Path::new(library))
                .with_context(|| format!("无法打开资源库 {library}"))?;
            let collections = serpent_db::list_collections(&library)?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&collections)?);
                return Ok(());
            }
            if collections.is_empty() {
                println!("（还没有任何合集）");
                return Ok(());
            }
            output::print_section("合集");
            let rows: Vec<(String, String)> = collections
                .iter()
                .map(|collection| {
                    (
                        collection.name.clone(),
                        format!(
                            "{} 个资产 · {} 个子合集 · {}",
                            collection.asset_count, collection.child_count, collection.collection_id
                        ),
                    )
                })
                .collect();
            output::print_pairs(&rows);
            Ok(())
        }
        CollectionAction::Add {
            library,
            collection,
            asset_ids,
            json,
        } => {
            let library = Library::open(Path::new(library))
                .with_context(|| format!("无法打开资源库 {library}"))?;
            let collection_id = serpent_db::resolve_collection(&library, collection)?;
            let added = serpent_db::add_to_collection(&library, &collection_id, asset_ids)?;
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "added": added }))?
                );
            } else {
                println!("已加入 {added} 个资产");
            }
            Ok(())
        }
        CollectionAction::Remove {
            library,
            collection,
            asset_ids,
            json,
        } => {
            let library = Library::open(Path::new(library))
                .with_context(|| format!("无法打开资源库 {library}"))?;
            let collection_id = serpent_db::resolve_collection(&library, collection)?;
            let removed = serpent_db::remove_from_collection(&library, &collection_id, asset_ids)?;
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "removed": removed }))?
                );
            } else {
                println!("已移出 {removed} 个资产");
            }
            Ok(())
        }
    }
}

pub fn thumb(args: &ThumbArgs) -> Result<()> {
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}", args.library))?;

    // --all 时连同已有缩略图一起重做（换尺寸或换算法后用得上）；
    // 默认只补缺失的，重复执行不会做无用功。
    // 图片、视频、音频都能出缩略图（后两者走 FFmpeg 外挂），
    // 只按 image 过滤会让视频素材永远拿不到封面。
    let mut pending = serpent_db::list_file_records(
        &library,
        Some(&serpent_thumb::THUMBNAILABLE_KINDS),
        !args.all,
    )?;
    if let Some(limit) = args.limit {
        pending.truncate(limit as usize);
    }

    let mut summary = crate::import::ImportSummary::default();
    crate::import::generate_thumbnails(&library, &pending, args.max_edge, &mut summary)?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "candidates": pending.len(),
                "generated": summary.thumbnails_ok,
                "unsupported": summary.thumbnails_unsupported,
                "failed": summary.thumbnails_failed,
                "details": summary.failures,
            }))?
        );
        return Ok(());
    }

    output::print_section("缩略图");
    output::print_pairs(&[
        ("候选".to_string(), output::format_count(pending.len() as u64)),
        ("已生成".to_string(), output::format_count(summary.thumbnails_ok)),
        (
            "跳过（当前版本不支持）".to_string(),
            output::format_count(summary.thumbnails_unsupported),
        ),
        ("失败".to_string(), output::format_count(summary.thumbnails_failed)),
    ]);
    for failure in summary.failures.iter().take(10) {
        println!("  {failure}");
    }
    if summary.failures.len() > 10 {
        println!("  …还有 {} 条", summary.failures.len() - 10);
    }
    Ok(())
}

pub fn dedupe(args: &DedupeArgs) -> Result<()> {
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}", args.library))?;

    let records = serpent_db::list_file_records(&library, None, false)?;

    // 两段式：先按「大小 + 头尾各 64 KiB」分组（很便宜），再对候选组算整文件哈希（昂贵）。
    // 直接对全库做整文件哈希在几十万条素材上会跑到天荒地老。
    let mut by_signature: HashMap<String, Vec<usize>> = HashMap::new();
    let mut unreadable = 0u64;
    let mut absolute_paths: Vec<Option<PathBuf>> = Vec::with_capacity(records.len());

    for (index, record) in records.iter().enumerate() {
        let absolute = record.location.absolute_path(&library);
        let signature = match &absolute {
            Some(path) => serpent_scan::quick_signature(path, record.byte_size),
            None => Err(serpent_core::CoreError::NotFound(record.asset_id.clone())),
        };
        match signature {
            Ok(signature) => by_signature.entry(signature).or_default().push(index),
            Err(_) => unreadable += 1,
        }
        absolute_paths.push(absolute);
    }

    let mut groups: Vec<Vec<String>> = Vec::new();
    for indices in by_signature.values() {
        if indices.len() < 2 {
            continue;
        }
        let mut by_hash: HashMap<String, Vec<String>> = HashMap::new();
        for index in indices {
            let record = &records[*index];
            match absolute_paths[*index]
                .as_ref()
                .and_then(|path| serpent_scan::hash_file(path).ok())
            {
                Some(hash) => by_hash.entry(hash).or_default().push(record.asset_id.clone()),
                // 哈希失败时**不**分组：把读不到的文件误判成重复然后删掉，是不可接受的。
                None => unreadable += 1,
            }
        }
        for ids in by_hash.into_values() {
            if ids.len() >= 2 {
                groups.push(ids);
            }
        }
    }
    groups.sort_by(|left, right| right.len().cmp(&left.len()));

    // 每组保留相对路径最短的那个（通常是组织得最规整、层级最浅的那份）。
    let path_of: HashMap<&str, &str> = records
        .iter()
        .map(|record| {
            (
                record.asset_id.as_str(),
                record.location.relative_path.as_str(),
            )
        })
        .collect();

    let mut plan: Vec<(String, Vec<String>)> = Vec::new();
    let mut duplicates: Vec<String> = Vec::new();
    for group in &groups {
        let mut sorted = group.clone();
        sorted.sort_by_key(|id| {
            path_of
                .get(id.as_str())
                .map(|path| path.len())
                .unwrap_or(usize::MAX)
        });
        let (keep, rest) = sorted.split_at(1);
        plan.push((keep[0].clone(), rest.to_vec()));
        duplicates.extend(rest.iter().cloned());
    }

    if args.apply && !duplicates.is_empty() {
        // 只做软删除：进回收站，随时可恢复。
        serpent_db::trash_assets(&library, &duplicates)?;
    }

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "scanned": records.len(),
                "unreadable": unreadable,
                "duplicateGroups": plan.len(),
                "duplicateFiles": duplicates.len(),
                "applied": args.apply,
                "groups": plan.iter().map(|(keep, rest)| serde_json::json!({
                    "keep": { "assetId": keep, "path": path_of.get(keep.as_str()) },
                    "duplicates": rest.iter()
                        .map(|id| serde_json::json!({ "assetId": id, "path": path_of.get(id.as_str()) }))
                        .collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            }))?
        );
        return Ok(());
    }

    output::print_section("重复内容检测");
    output::print_pairs(&[
        ("已扫描".to_string(), output::format_count(records.len() as u64)),
        ("无法读取".to_string(), output::format_count(unreadable)),
        ("重复组".to_string(), output::format_count(plan.len() as u64)),
        (
            "重复文件".to_string(),
            output::format_count(duplicates.len() as u64),
        ),
    ]);
    for (keep, rest) in plan.iter().take(10) {
        println!(
            "\n  保留 {}",
            path_of.get(keep.as_str()).copied().unwrap_or(keep)
        );
        for duplicate in rest {
            println!(
                "    重复 {}",
                path_of.get(duplicate.as_str()).copied().unwrap_or(duplicate)
            );
        }
    }
    if plan.len() > 10 {
        println!("\n  …还有 {} 组", plan.len() - 10);
    }
    if !duplicates.is_empty() {
        if args.apply {
            println!("\n已把 {} 个重复项移入回收站（可恢复）。", duplicates.len());
        } else {
            println!("\n以上仅为报告。确认无误后加 --apply 把重复项移入回收站（可恢复）。");
        }
    }
    Ok(())
}
