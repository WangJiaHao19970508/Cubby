//! `import`：扫描 → 可选复制 → 索引入库 → 可选生成缩略图。

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use serpent_core::{
    detect_media_type, DiscoveredFile, MediaKind, NewAsset, PortableRelativePath,
};
use serpent_db::{Library, LocationKind, UpsertOutcome};
use serpent_scan::{scan_directory, ScanOptions};

use crate::cli::ImportArgs;
use crate::output;

/// 导入结果汇总。
#[derive(Debug, Default)]
pub struct ImportSummary {
    pub discovered: usize,
    pub inserted: u64,
    pub updated: u64,
    pub unchanged: u64,
    pub copied: u64,
    pub skipped_unknown: usize,
    pub skipped_hidden: usize,
    pub unreadable: usize,
    pub thumbnails_ok: u64,
    pub thumbnails_unsupported: u64,
    /// 因为缺少 FFmpeg 而跳过的条数。这不是「失败」—— 文件本身没问题，
    /// 装好外挂重跑一次就能补上。混进失败计数会让人以为素材坏了。
    pub thumbnails_missing_tool: u64,
    pub thumbnails_failed: u64,
    pub failures: Vec<String>,
    /// 缺外挂的说明只留一条，避免每个文件重复打印同一段安装指引。
    pub missing_tool_hint: Option<String>,
}

pub fn run(args: &ImportArgs) -> Result<()> {
    let started = Instant::now();
    let library = Library::open(Path::new(&args.library))
        .with_context(|| format!("无法打开资源库 {}（先执行 init 创建）", args.library))?;

    let scan_options = ScanOptions {
        recursive: !args.no_recursive,
        follow_links: false,
        include_hidden: args.include_hidden,
        include_unknown: !args.only_known,
        max_depth: None,
    };

    let mut summary = ImportSummary::default();
    let mut imported_ids: Vec<String> = Vec::new();

    for source in &args.sources {
        let source_path = PathBuf::from(source);
        let files = collect_files(&source_path, &scan_options, &mut summary)?;
        if files.is_empty() {
            eprintln!("提示：{source} 下没有发现可导入的文件");
            continue;
        }

        // linked 模式下每条资产都要记住自己的源根，absolute_path 才能还原。
        let source_root = if source_path.is_dir() {
            source_path.clone()
        } else {
            source_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        };
        let source_root_text = source_root.to_string_lossy().to_string();
        if !args.copy {
            library.add_scan_root(&source_root)?;
        }

        for file in files {
            let relative = apply_prefix(&file.relative_path, args.prefix.as_deref())?;

            let target_absolute = if args.copy {
                let destination = library.absolute_path(&relative, LocationKind::Managed, None);
                match copy_into_library(&file.absolute_path, &destination) {
                    Ok(CopyOutcome::Copied) => summary.copied += 1,
                    Ok(CopyOutcome::AlreadySame) => {}
                    Err(error) => {
                        // 单条复制失败不中断整批，但必须如实记下来。
                        summary.failures.push(format!("{}：{error}", file.relative_path));
                        continue;
                    }
                }
                destination
            } else {
                file.absolute_path.clone()
            };

            // 哈希算在最终落地的文件上（复制模式下即库内副本）。
            let hash = if args.hash {
                serpent_scan::hash_file(&target_absolute).ok()
            } else {
                None
            };

            let new_asset = NewAsset {
                relative_path: relative.clone(),
                display_name: file.display_name.clone(),
                media_type: file.media_type,
                byte_size: file.byte_size,
                modified_at: file.modified_at,
                created_at: file.created_at,
                content_hash: hash,
            };

            let location = if args.copy {
                LocationKind::Managed
            } else {
                LocationKind::Linked
            };
            let root_for_row = if args.copy {
                None
            } else {
                Some(source_root_text.as_str())
            };

            match serpent_db::upsert_asset(&library, &new_asset, location, root_for_row) {
                Ok(UpsertOutcome::Inserted(asset_id)) => {
                    summary.inserted += 1;
                    imported_ids.push(asset_id);
                }
                Ok(UpsertOutcome::Updated(asset_id)) => {
                    summary.updated += 1;
                    imported_ids.push(asset_id);
                }
                Ok(UpsertOutcome::Unchanged(_)) => summary.unchanged += 1,
                Err(error) => summary
                    .failures
                    .push(format!("{}：{error}", file.relative_path)),
            }
        }
    }

    // 图片尺寸：只读文件头，不解码整图。
    for asset_id in &imported_ids {
        fill_media_metrics(&library, asset_id, &mut summary)?;
    }

    if args.thumb {
        // 只给本批入库的资产生成缩略图。用全库查询会让「导入一个小文件」顺带
        // 重试库里所有历史失败项 —— 那些失败会被反复打印，读起来像是这次的问题。
        // 全库补齐是 `serpent thumb` 的职责。
        let pending = serpent_db::list_file_records_for(&library, &imported_ids, true)?;
        generate_thumbnails(&library, &pending, args.max_edge, &mut summary)?;
    }

    let elapsed = started.elapsed();
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "discovered": summary.discovered,
                "inserted": summary.inserted,
                "updated": summary.updated,
                "unchanged": summary.unchanged,
                "copied": summary.copied,
                "skippedUnknown": summary.skipped_unknown,
                "skippedHidden": summary.skipped_hidden,
                "unreadable": summary.unreadable,
                "thumbnailsOk": summary.thumbnails_ok,
                "thumbnailsUnsupported": summary.thumbnails_unsupported,
                "thumbnailsSkippedMissingTool": summary.thumbnails_missing_tool,
                "thumbnailsFailed": summary.thumbnails_failed,
                "missingToolHint": summary.missing_tool_hint,
                "failures": summary.failures,
                "elapsedMs": elapsed.as_millis() as u64,
            }))?
        );
        return Ok(());
    }

    output::print_section("导入完成");
    let mut pairs = vec![
        ("发现文件".to_string(), output::format_count(summary.discovered as u64)),
        ("新增".to_string(), output::format_count(summary.inserted)),
        ("更新".to_string(), output::format_count(summary.updated)),
        (
            "未变化（跳过写入）".to_string(),
            output::format_count(summary.unchanged),
        ),
    ];
    if args.copy {
        pairs.push(("复制进库".to_string(), output::format_count(summary.copied)));
    }
    pairs.extend([
        (
            "跳过（未知格式）".to_string(),
            output::format_count(summary.skipped_unknown as u64),
        ),
        (
            "跳过（隐藏/系统文件）".to_string(),
            output::format_count(summary.skipped_hidden as u64),
        ),
        (
            "读取失败".to_string(),
            output::format_count(summary.unreadable as u64),
        ),
        ("耗时".to_string(), format!("{:.2}s", elapsed.as_secs_f64())),
    ]);
    output::print_pairs(&pairs);

    if args.thumb {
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
                "缩略图跳过（缺少 FFmpeg）".to_string(),
                output::format_count(summary.thumbnails_missing_tool),
            ),
            (
                "缩略图失败".to_string(),
                output::format_count(summary.thumbnails_failed),
            ),
        ]);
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

    // 缺外挂的安装指引只打印一次 —— 一个都没装的话，逐条重复毫无信息量。
    if let Some(hint) = &summary.missing_tool_hint {
        output::print_section("缺少外部工具");
        for line in hint.lines() {
            println!("  {line}");
        }
        println!("  装好后重跑一遍即可补齐（未生成缩略图的条目会被再次纳入）。");
    }
    Ok(())
}

/// 收集待导入文件：目录走扫描，单文件直接构造一条记录。
fn collect_files(
    source: &Path,
    options: &ScanOptions,
    summary: &mut ImportSummary,
) -> Result<Vec<DiscoveredFile>> {
    if !source.exists() {
        return Err(anyhow!("路径不存在：{}", source.display()));
    }

    if source.is_file() {
        let name = source
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .ok_or_else(|| anyhow!("无法取得文件名：{}", source.display()))?;
        let relative = PortableRelativePath::parse(&name)?;
        let metadata = std::fs::metadata(source)?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|duration| {
                chrono::DateTime::from_timestamp(duration.as_secs() as i64, duration.subsec_nanos())
            })
            .unwrap_or_else(chrono::Utc::now);
        summary.discovered += 1;
        return Ok(vec![DiscoveredFile {
            absolute_path: source.to_path_buf(),
            relative_path: relative,
            display_name: name,
            media_type: detect_media_type(&source.to_string_lossy()),
            byte_size: metadata.len(),
            modified_at: modified,
            created_at: modified,
        }]);
    }

    let report = scan_directory(source, options)?;
    summary.skipped_unknown += report.skipped_unknown;
    summary.skipped_hidden += report.skipped_hidden;
    summary.unreadable += report.unreadable;
    summary.discovered += report.files.len();
    Ok(report.files)
}

/// 给相对路径加上一层前缀，用于区分多个来源目录。
fn apply_prefix(
    relative: &PortableRelativePath,
    prefix: Option<&str>,
) -> Result<PortableRelativePath> {
    let Some(prefix) = prefix else {
        return Ok(relative.clone());
    };
    let cleaned = serpent_core::to_posix(prefix)
        .trim_matches('/')
        .to_string();
    if cleaned.is_empty() {
        return Ok(relative.clone());
    }
    PortableRelativePath::parse(&format!("{cleaned}/{relative}")).map_err(Into::into)
}

pub enum CopyOutcome {
    Copied,
    AlreadySame,
}

/// 把源文件复制进库。
///
/// 目标已存在且大小相同就视为「已经复制过」，不重复写 —— 这让重复执行 import
/// 不会每次都把整个库重写一遍。大小不同则不静默覆盖，直接报错交给用户决定。
pub fn copy_into_library(source: &Path, destination: &Path) -> Result<CopyOutcome> {
    if destination.exists() {
        let source_size = std::fs::metadata(source)?.len();
        let destination_size = std::fs::metadata(destination)?.len();
        if source_size == destination_size {
            return Ok(CopyOutcome::AlreadySame);
        }
        return Err(anyhow!(
            "目标已存在且大小不同，未覆盖：{}",
            destination.display()
        ));
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(source, destination).with_context(|| {
        format!(
            "复制失败 {} → {}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(CopyOutcome::Copied)
}

/// 读取图片真实尺寸写入库。
///
/// 只有 image / video 的宽高才是「分辨率」（与原项目 `mediaTypeHasPixelResolution` 一致），
/// 因此只对图片读文件头；读不到就保持 NULL，不猜。
/// 补齐宽高与时长。
///
/// 图片只读文件头；视频与音频问 ffprobe（能顺带拿到时长）。声明了却读不出尺寸的
/// 记一条失败，但不中断导入 —— 一个损坏文件不该让整批素材进不来。
pub fn fill_media_metrics(
    library: &Library,
    asset_id: &str,
    summary: &mut ImportSummary,
) -> Result<()> {
    let Some(asset) = serpent_db::get_many(library, &[asset_id.to_string()])?.pop() else {
        return Ok(());
    };
    let supports_metrics = matches!(
        asset.media_type,
        MediaKind::Image | MediaKind::Video | MediaKind::Audio
    );
    if !supports_metrics {
        return Ok(());
    }

    // 已经有尺寸就不必再探测：迁移场景下来源库（Eagle）会声明宽高，
    // 重复探测既浪费一次解码，失败时还会报出「读取尺寸失败」——
    // 而尺寸明明已经拿到了，那条消息纯属误导。
    // 音视频额外需要时长，所以只在时长也有了的情况下才跳过。
    let metrics_complete = asset.width.is_some()
        && asset.height.is_some()
        && (asset.media_type == MediaKind::Image || asset.duration_ms.is_some());
    if metrics_complete {
        return Ok(());
    }

    let Some(location) = serpent_db::get_asset_location(library, asset_id)? else {
        return Ok(());
    };
    let Some(absolute) = location.absolute_path(library) else {
        return Ok(());
    };

    match asset.media_type {
        MediaKind::Image => {
            // 明确不支持的格式（SVG 是矢量、没有像素尺寸）不算失败 ——
            // 把它记成「读取尺寸失败」会让人以为文件坏了，而它只是不需要尺寸。
            let display_name = location
                .relative_path
                .rsplit('/')
                .next()
                .unwrap_or(&location.relative_path)
                .to_string();
            if !serpent_thumb::is_supported(&display_name) {
                return Ok(());
            }
            match serpent_thumb::read_dimensions(&absolute) {
                Some((width, height)) => {
                    serpent_db::set_asset_metrics(
                        library,
                        asset_id,
                        Some(width),
                        Some(height),
                        None,
                    )?;
                }
                None => {
                    summary.failures.push(format!(
                        "{}：读取图片尺寸失败（文件可能损坏或格式不受支持）",
                        location.relative_path
                    ));
                }
            }
        }
        // 视频与音频走 ffprobe：分辨率与时长的权威来源都是它。
        _ => match serpent_media::probe::probe(&absolute) {
            Ok(info) => {
                serpent_db::set_asset_metrics(
                    library,
                    asset_id,
                    info.width,
                    info.height,
                    // ffprobe 给的是 i64；负数/零表示「未知」而不是「0 毫秒」。
                    info.duration_ms.filter(|value| *value > 0).map(|value| value as u64),
                )?;
            }
            Err(error) if error.is_tool_missing() => {
                // 没装 ffprobe 是环境问题而不是文件问题：只记一次指引，
                // 不要把每个视频都标成「失败」。
                summary.missing_tool_hint.get_or_insert(error.to_string());
            }
            Err(error) => {
                summary.failures.push(format!(
                    "{}：读取媒体信息失败（{error}）",
                    location.relative_path
                ));
            }
        },
    }
    Ok(())
}

/// 批量生成缩略图。
pub fn generate_thumbnails(
    library: &Library,
    pending: &[serpent_db::AssetFileRecord],
    max_edge: u32,
    summary: &mut ImportSummary,
) -> Result<()> {
    for record in pending {
        let Some(source) = record.location.absolute_path(library) else {
            summary.thumbnails_failed += 1;
            continue;
        };
        match serpent_thumb::generate(&source, &record.asset_id, &library.thumbnails_dir(), max_edge)
        {
            Ok(thumbnail) => {
                serpent_db::set_asset_thumbnail(library, &record.asset_id, &thumbnail.file_name)?;
                summary.thumbnails_ok += 1;
            }
            Err(serpent_thumb::ThumbError::Unsupported(reason)) => {
                summary.thumbnails_unsupported += 1;
                summary
                    .failures
                    .push(format!("缩略图跳过 {}：{reason}", record.location.relative_path));
            }
            Err(serpent_thumb::ThumbError::ExternalTool(reason)) => {
                // 缺外挂是环境问题，不是这条素材的问题。只记一次指引。
                summary.thumbnails_missing_tool += 1;
                summary.missing_tool_hint.get_or_insert(reason);
            }
            Err(error) => {
                summary.thumbnails_failed += 1;
                summary.failures.push(format!(
                    "缩略图失败 {}：{error}",
                    record.location.relative_path
                ));
            }
        }
    }
    Ok(())
}
