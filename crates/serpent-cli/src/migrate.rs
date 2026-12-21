//! `import-eagle` / `import-billfish`：把外部资源库迁进 serpent。
//!
//! 落库这一段刻意与 `import` 复用同一套原语（`upsert_asset` / `copy_into_library`
//! / `generate_thumbnails`），只是「文件从哪来」不同：`import` 靠文件系统扫描，
//! 这里靠读来源库的元数据。
//!
//! **只读来源库**。Eagle 与 Billfish 都是别人正经在用的生产库，迁移工具顺手改动
//! 人家的目录是无法撤销的，所以全程只读，连 `metadata.json` 都不回写。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serpent_core::{AssetPatch, NewAsset, PortableRelativePath};
use serpent_db::{Library, LocationKind, UpsertOutcome};

use crate::cli::MigrateArgs;
use crate::import::{copy_into_library, CopyOutcome, ImportSummary};
use crate::output;

/// 迁移结果汇总。
#[derive(Debug, Default)]
pub struct MigrateSummary {
    /// 来源库里认出的条目总数。
    pub discovered: usize,
    /// 来源库里读不动的条目（Eagle 用 invalid/skipped 表达）。
    pub source_invalid: usize,
    pub inserted: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub copied: u64,
    /// 只索引、但源文件已不在磁盘上的条目。
    pub missing_source: u64,
    pub tags_applied: u64,
    pub collections_created: u64,
    pub collections_reused: u64,
    pub thumbnails_ok: u64,
    pub thumbnails_unsupported: u64,
    pub thumbnails_failed: u64,
    pub failures: Vec<String>,
}

/// 迁移入口。`kind` 决定读哪种来源库。
pub fn run(args: &MigrateArgs, kind: MigrateKind) -> Result<()> {
    let started = Instant::now();
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}（先执行 init 创建）", args.library))?;

    let source_root = PathBuf::from(&args.source);
    if !source_root.is_dir() {
        anyhow::bail!("来源库目录不存在：{}", args.source);
    }

    // ---- 1) 读来源库，转成统一候选 ----
    let (candidates, source_label, mut summary) = match kind {
        MigrateKind::Eagle => {
            let parsed = serpent_import::eagle::read(&source_root)
                .map_err(|error| anyhow::anyhow!("读取 Eagle 库失败：{error}"))?;
            let mut summary = MigrateSummary {
                source_invalid: parsed.invalid + parsed.skipped,
                ..MigrateSummary::default()
            };
            summary.discovered = parsed.items.len();
            let label = if parsed.display_name.is_empty() {
                source_root
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| "Eagle 库".to_string())
            } else {
                parsed.display_name.clone()
            };
            (serpent_import::eagle_candidates(&parsed), label, summary)
        }
        MigrateKind::Billfish => {
            let parsed = serpent_import::billfish::read(&source_root)
                .map_err(|error| anyhow::anyhow!("读取 Billfish 库失败：{error}"))?;
            let mut summary = MigrateSummary {
                source_invalid: 0,
                ..MigrateSummary::default()
            };
            summary.discovered = parsed.items.len();
            let label = parsed.display_name.clone().unwrap_or_else(|| {
                source_root
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| "Billfish 库".to_string())
            });
            (serpent_import::billfish_candidates(&parsed), label, summary)
        }
    };

    if !args.dry_run {
        // linked 模式下要记住源根，absolute_path 才能还原回磁盘路径。
        // 逐条候选可能自带更细的源根（Eagle 的素材不在库根之下而在 images/ 里），
        // 那些根也要登记，否则「列出扫描根」会漏掉真实位置。
        if !args.copy {
            library.add_scan_root(&source_root)?;
            let mut extra_roots: Vec<PathBuf> = candidates
                .iter()
                .filter_map(|candidate| candidate.source_root.clone())
                .collect();
            extra_roots.sort();
            extra_roots.dedup();
            for root in extra_roots {
                if root != source_root {
                    library.add_scan_root(&root)?;
                }
            }
        }
    }

    // ---- 2) 落库 ----
    // 标签 / 合集先攒起来，最后批量写，避免每条资产都开一次事务。
    let mut pending_tags: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut pending_collections: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut imported_ids: Vec<(String, PathBuf)> = Vec::new();
    let mut native_thumbs: Vec<(String, PathBuf)> = Vec::new();
    // 指标回填的失败单独收集，循环结束后并进总失败列表。
    let mut metrics_summary = ImportSummary::default();

    for candidate in &candidates {
        if !candidate.source_path.exists() {
            summary.missing_source += 1;
        }

        let Ok(relative) = PortableRelativePath::parse(&candidate.relative_path) else {
            summary
                .failures
                .push(format!("{}：相对路径非法", candidate.relative_path));
            continue;
        };

        if args.dry_run {
            summary.inserted += 1;
            if candidate.native_thumbnail.is_some() {
                imported_ids.push((String::new(), PathBuf::new()));
            }
            continue;
        }

        // 每条候选的源根可能不同（Eagle 的素材在 images/ 之下），
        // 链接模式下「源根 + 相对路径」必须能拼回原文件。
        let candidate_root = candidate
            .source_root
            .clone()
            .unwrap_or_else(|| source_root.clone());
        let candidate_root_text = candidate_root.to_string_lossy().to_string();

        // 复制模式下把文件搬进库；只索引则直接引用原路径。
        let (location, root_for_row) = if args.copy {
            let destination = library.absolute_path(&relative, LocationKind::Managed, None);
            match copy_into_library(&candidate.source_path, &destination) {
                Ok(CopyOutcome::Copied) => summary.copied += 1,
                Ok(CopyOutcome::AlreadySame) => {}
                Err(error) => {
                    summary
                        .failures
                        .push(format!("{}：{error}", candidate.relative_path));
                    continue;
                }
            }
            (LocationKind::Managed, None)
        } else {
            (LocationKind::Linked, Some(candidate_root_text.as_str()))
        };

        let new_asset = NewAsset {
            relative_path: relative.clone(),
            display_name: candidate.display_name.clone(),
            media_type: candidate.media_type,
            byte_size: candidate.byte_size,
            modified_at: resolve_modified_at(candidate),
            created_at: resolve_modified_at(candidate),
            content_hash: None,
        };

        let asset_id = match serpent_db::upsert_asset(&library, &new_asset, location, root_for_row) {
            Ok(UpsertOutcome::Inserted(id)) => {
                summary.inserted += 1;
                id
            }
            Ok(UpsertOutcome::Updated(id)) => {
                summary.updated += 1;
                id
            }
            Ok(UpsertOutcome::Unchanged(_)) => {
                summary.unchanged += 1;
                continue;
            }
            Err(error) => {
                summary
                    .failures
                    .push(format!("{}：{error}", candidate.relative_path));
                continue;
            }
        };

        // 元数据：只在来源库确实有值时才写，避免把用户后来在 serpent 里改过的
        // 评分/描述用空值覆盖掉。
        let patch = AssetPatch {
            rating: Some(candidate.rating),
            favorite: None,
            description: candidate.description.clone().map(Some),
            author: None,
            source_url: candidate.source_url.clone().map(Some),
        };
        serpent_db::update_asset(&library, &asset_id, &patch)?;

        // 宽高先用来源库声明的（Eagle 会写真实值），随后无论有没有声明都再补一遍：
        // 图片读文件头、音视频问 ffprobe（顺带拿时长）。`set_asset_metrics` 用
        // COALESCE 更新，探测不到时不会把已声明的值抹掉。
        if let (Some(width), Some(height)) = (candidate.width, candidate.height) {
            serpent_db::set_asset_metrics(&library, &asset_id, Some(width), Some(height), None)?;
        }
        crate::import::fill_media_metrics(&library, &asset_id, &mut metrics_summary)?;

        if !args.no_tags && !candidate.tags.is_empty() {
            pending_tags.insert(asset_id.clone(), candidate.tags.clone());
        }
        if !args.no_collections {
            if let Some(collection) = &candidate.collection {
                pending_collections
                    .entry(collection.clone())
                    .or_default()
                    .push(asset_id.clone());
            }
        }

        // 来源库自带的预览图优先——它通常比现解的缩略图更贴合作者意图，
        // 而且省一次完整解码。解码不了再回退到源文件。
        let thumb_source = match &candidate.native_thumbnail {
            Some(preview) if preview.is_file() => {
                native_thumbs.push((asset_id.clone(), preview.clone()));
                preview.clone()
            }
            _ => candidate.source_path.clone(),
        };
        if args.thumb {
            imported_ids.push((asset_id, thumb_source));
        }
    }

    if args.dry_run {
        let elapsed = started.elapsed();
        report_json_or_text(
            args,
            &summary,
            &source_label,
            kind,
            elapsed.as_secs_f64(),
            true,
        );
        return Ok(());
    }

    // ---- 3) 批量写标签与合集 ----
    summary.failures.extend(metrics_summary.failures);
    for (asset_id, tags) in &pending_tags {
        match serpent_db::tag_assets(&library, &[asset_id.clone()], tags) {
            Ok(count) => summary.tags_applied += count,
            Err(error) => summary.failures.push(format!("标签写入失败：{error}")),
        }
    }
    for (name, asset_ids) in &pending_collections {
        let collection_id = match serpent_db::resolve_collection(&library, name) {
            Ok(id) => {
                summary.collections_reused += 1;
                id
            }
            Err(_) => {
                // 不存在（或名字有歧义）就新建。合集迁移是一次性的，
                // 重名歧义时新建一个独立的合集比猜一个更安全。
                match serpent_db::create_collection(&library, name, None, None) {
                    Ok(id) => {
                        summary.collections_created += 1;
                        id
                    }
                    Err(error) => {
                        summary
                            .failures
                            .push(format!("合集「{name}」创建失败：{error}"));
                        continue;
                    }
                }
            }
        };
        if let Err(error) = serpent_db::add_to_collection(&library, &collection_id, asset_ids) {
            summary
                .failures
                .push(format!("合集「{name}」加入资产失败：{error}"));
        }
    }

    // ---- 4) 缩略图 ----
    if args.thumb {
        // 逐条算：来源库的预览图尺寸/格式千奇百怪，先筛掉不存在的。
        for (asset_id, thumb_source) in &imported_ids {
            if !thumb_source.is_file() {
                summary.thumbnails_failed += 1;
                continue;
            }
            match serpent_thumb::generate(
                thumb_source,
                asset_id,
                &library.thumbnails_dir(),
                args.max_edge,
            ) {
                Ok(thumbnail) => {
                    serpent_db::set_asset_thumbnail(&library, asset_id, &thumbnail.file_name)?;
                    summary.thumbnails_ok += 1;
                }
                Err(serpent_thumb::ThumbError::Unsupported(reason)) => {
                    summary.thumbnails_unsupported += 1;
                    summary.failures.push(format!("缩略图跳过：{reason}"));
                }
                Err(error) => {
                    summary.thumbnails_failed += 1;
                    summary.failures.push(format!("缩略图失败：{error}"));
                }
            }
        }
    }

    let elapsed = started.elapsed();
    report_json_or_text(
        args,
        &summary,
        &source_label,
        kind,
        elapsed.as_secs_f64(),
        false,
    );
    Ok(())
}

/// 来源库种类。
#[derive(Debug, Clone, Copy)]
pub enum MigrateKind {
    Eagle,
    Billfish,
}

impl MigrateKind {
    fn label(self) -> &'static str {
        match self {
            MigrateKind::Eagle => "Eagle",
            MigrateKind::Billfish => "Billfish",
        }
    }
}

/// 来源库的时间戳 → `DateTime<Utc>`。
///
/// 三段回退：来源库声明的时间 → 磁盘上的修改时间 → 当前时间。Eagle 的
/// `metadata.json` 里时间戳缺失或明显是垃圾值（0、负数）都很常见，不能让
/// 一条元数据缺失把整条资产的导入拖垮。
fn resolve_modified_at(candidate: &serpent_import::Candidate) -> DateTime<Utc> {
    if let Some(declared) = candidate.modified_at.as_deref() {
        if let Ok(parsed) = DateTime::parse_from_rfc3339(declared) {
            return parsed.with_timezone(&Utc);
        }
    }
    if let Ok(metadata) = std::fs::metadata(&candidate.source_path) {
        if let Ok(modified) = metadata.modified() {
            return DateTime::<Utc>::from(modified);
        }
    }
    Utc::now()
}

fn report_json_or_text(
    args: &MigrateArgs,
    summary: &MigrateSummary,
    source_label: &str,
    kind: MigrateKind,
    elapsed_seconds: f64,
    dry_run: bool,
) {
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "source": kind.label(),
                "sourceName": source_label,
                "dryRun": dry_run,
                "discovered": summary.discovered,
                "sourceInvalid": summary.source_invalid,
                "inserted": summary.inserted,
                "updated": summary.updated,
                "unchanged": summary.unchanged,
                "copied": summary.copied,
                "missingSource": summary.missing_source,
                "tagsApplied": summary.tags_applied,
                "collectionsCreated": summary.collections_created,
                "collectionsReused": summary.collections_reused,
                "thumbnailsOk": summary.thumbnails_ok,
                "thumbnailsUnsupported": summary.thumbnails_unsupported,
                "thumbnailsFailed": summary.thumbnails_failed,
                "failures": summary.failures,
                "elapsedSeconds": elapsed_seconds,
            }))
            .unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }

    output::print_section(&format!(
        "从 {} 迁移{}",
        kind.label(),
        if dry_run { "（预演，未写入）" } else { "" }
    ));
    let mut pairs = vec![
        ("来源库".to_string(), source_label.to_string()),
        (
            "发现条目".to_string(),
            output::format_count(summary.discovered as u64),
        ),
    ];
    if summary.source_invalid > 0 {
        pairs.push((
            "来源库中无法解析".to_string(),
            output::format_count(summary.source_invalid as u64),
        ));
    }
    if summary.missing_source > 0 {
        pairs.push((
            "源文件已丢失".to_string(),
            output::format_count(summary.missing_source),
        ));
    }
    if !dry_run {
        pairs.extend([
            ("新增".to_string(), output::format_count(summary.inserted)),
            ("更新".to_string(), output::format_count(summary.updated)),
            (
                "未变化（跳过写入）".to_string(),
                output::format_count(summary.unchanged),
            ),
        ]);
        if args.copy {
            pairs.push(("复制进库".to_string(), output::format_count(summary.copied)));
        }
        pairs.extend([
            (
                "标签关联".to_string(),
                output::format_count(summary.tags_applied),
            ),
            (
                "合集新建 / 复用".to_string(),
                format!(
                    "{} / {}",
                    summary.collections_created, summary.collections_reused
                ),
            ),
        ]);
    }
    pairs.push(("耗时".to_string(), format!("{elapsed_seconds:.2}s")));
    output::print_pairs(&pairs);

    if args.thumb && !dry_run {
        output::print_pairs(&[
            (
                "缩略图生成".to_string(),
                output::format_count(summary.thumbnails_ok),
            ),
            (
                "缩略图跳过（格式不支持）".to_string(),
                output::format_count(summary.thumbnails_unsupported),
            ),
            (
                "缩略图失败".to_string(),
                output::format_count(summary.thumbnails_failed),
            ),
        ]);
    }

    if dry_run {
        println!("\n以上为预演结果。确认无误后去掉 --dry-run 实际写入。");
    }
    if !summary.failures.is_empty() {
        output::print_section("失败条目");
        for failure in summary.failures.iter().take(20) {
            println!("  {failure}");
        }
        if summary.failures.len() > 20 {
            println!("  …还有 {} 条", summary.failures.len() - 20);
        }
    }
}
