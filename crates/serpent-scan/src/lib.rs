//! 目录扫描层：遍历、媒体类型识别、内容哈希、快速判重签名。
//!
//! 与导入逻辑分开放置，是为了让「扫描」这件事可以被单独测试与复用
//! （重新扫描、监视增量、只做统计都可以只调这一层）。

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rayon::prelude::*;
use serpent_core::{
    detect_media_type, relative_to, CoreError, DiscoveredFile, MediaKind, PortableRelativePath,
};
use walkdir::WalkDir;

/// 扫描选项。
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// 是否递归进入子目录。
    pub recursive: bool,
    /// 是否跟随符号链接/目录联接。默认关闭，避免自引用目录导致无限遍历。
    pub follow_links: bool,
    /// 是否包含以 `.` 开头的隐藏文件。
    pub include_hidden: bool,
    /// 是否包含媒体类型为 `other` 的文件。
    pub include_unknown: bool,
    /// `None` 表示不限深度（相对 `root` 计）。
    pub max_depth: Option<usize>,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            recursive: true,
            follow_links: false,
            include_hidden: false,
            include_unknown: true,
            max_depth: None,
        }
    }
}

/// 一次扫描的结果。
#[derive(Debug, Default)]
pub struct ScanReport {
    pub files: Vec<DiscoveredFile>,
    /// 因媒体类型为 `other` 而跳过的数量。
    pub skipped_unknown: usize,
    /// 因隐藏或属于系统噪声而跳过的数量。
    pub skipped_hidden: usize,
    /// 因无权限/损坏等原因读不到元数据的数量。
    pub unreadable: usize,
}

/// 系统生成的噪声文件，导入永远没有意义。
const NOISE_FILE_NAMES: &[&str] = &["desktop.ini", "thumbs.db", ".ds_store", "ehthumbs.db"];

/// Serpent 自己的数据目录名，扫描时必须跳过，否则会把库索引自己导进库里。
pub const LIBRARY_INTERNAL_DIR: &str = ".serpent-rs";

/// 扫描单个目录，产出可导入的候选文件列表。
///
/// 不递归时不进入子目录；`relative_path` 始终相对 `root` 计算并归一化为 POSIX 形式。
pub fn scan_directory(root: &Path, options: &ScanOptions) -> Result<ScanReport, CoreError> {
    if !root.exists() {
        return Err(CoreError::NotFound(format!(
            "扫描路径不存在：{}",
            root.display()
        )));
    }
    if !root.is_dir() {
        return Err(CoreError::Conflict(format!(
            "扫描路径不是目录：{}",
            root.display()
        )));
    }

    let mut report = ScanReport::default();
    let walker = WalkDir::new(root)
        .follow_links(options.follow_links)
        .max_depth(if options.recursive {
            options.max_depth.map_or(usize::MAX, |depth| depth + 1)
        } else {
            1
        });

    for entry in walker.into_iter() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                report.unreadable += 1;
                continue;
            }
        };

        if !entry.file_type().is_file() {
            // 目录、符号链接、设备文件等一律不作为资产。
            continue;
        }

        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();

        // 跳过 Serpent 自己的数据目录。
        if path
            .components()
            .any(|component| component.as_os_str() == LIBRARY_INTERNAL_DIR)
        {
            continue;
        }

        if !options.include_hidden && name.starts_with('.') {
            report.skipped_hidden += 1;
            continue;
        }
        if NOISE_FILE_NAMES.contains(&name.to_ascii_lowercase().as_str()) {
            report.skipped_hidden += 1;
            continue;
        }

        let media_type = detect_media_type(&name);
        if media_type == MediaKind::Other && !options.include_unknown {
            report.skipped_unknown += 1;
            continue;
        }

        match discover_file(root, path, name, media_type) {
            Some(file) => report.files.push(file),
            None => report.unreadable += 1,
        }
    }

    // 稳定的输出顺序，保证同一目录两次扫描结果可比对。
    report
        .files
        .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(report)
}

fn discover_file(
    root: &Path,
    path: &Path,
    display_name: String,
    media_type: MediaKind,
) -> Option<DiscoveredFile> {
    let metadata = std::fs::metadata(path).ok()?;
    let byte_size = metadata.len();
    let modified_at = system_time_to_utc(metadata.modified().ok()?)?;
    // 创建时间在部分文件系统上不可得，退回修改时间。
    let created_at = metadata
        .created()
        .ok()
        .and_then(system_time_to_utc)
        .unwrap_or(modified_at);
    let relative_path = relative_to(root, path)?;

    Some(DiscoveredFile {
        absolute_path: path.to_path_buf(),
        relative_path,
        display_name,
        media_type,
        byte_size,
        modified_at,
        created_at,
    })
}

fn system_time_to_utc(time: std::time::SystemTime) -> Option<DateTime<Utc>> {
    let duration = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    DateTime::from_timestamp(duration.as_secs() as i64, duration.subsec_nanos())
}

/// 计算整文件 blake3 内容哈希。用于精确去重。
pub fn hash_file(path: &Path) -> Result<String, CoreError> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// 批量计算内容哈希，保持输入顺序。
///
/// 大素材库首次导入时，哈希是主要耗时项，因此这里走 rayon 并行。
pub fn hash_files(paths: &[PathBuf]) -> Vec<Option<String>> {
    paths.par_iter().map(|path| hash_file(path).ok()).collect()
}

/// 快速判重签名：文件大小 + 头尾各 64 KiB 的哈希。
///
/// 比整文件哈希快一到两个数量级，用于「先按签名分组、再对同组做精确哈希」的两段式去重。
pub fn quick_signature(path: &Path, byte_size: u64) -> Result<String, CoreError> {
    const CHUNK: u64 = 64 * 1024;
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&byte_size.to_le_bytes());

    let mut head = vec![0u8; CHUNK as usize];
    let read = file.read(&mut head)?;
    hasher.update(&head[..read]);

    // 文件比两个块还小的时候，头尾其实是同一段内容，跳过以免重复计算。
    if byte_size > CHUNK * 2 {
        file.seek(SeekFrom::End(-(CHUNK as i64)))?;
        let mut tail = vec![0u8; CHUNK as usize];
        let read = file.read(&mut tail)?;
        hasher.update(&tail[..read]);
    }

    Ok(hasher.finalize().to_hex().to_string())
}

/// 把若干扫描根合并去重（按相对路径），用于一次导入多个目录。
pub fn merge_reports(reports: Vec<ScanReport>) -> ScanReport {
    let mut merged = ScanReport::default();
    let mut seen: std::collections::HashSet<PortableRelativePath> = std::collections::HashSet::new();
    for report in reports {
        merged.skipped_unknown += report.skipped_unknown;
        merged.skipped_hidden += report.skipped_hidden;
        merged.unreadable += report.unreadable;
        for file in report.files {
            if seen.insert(file.relative_path.clone()) {
                merged.files.push(file);
            }
        }
    }
    merged
        .files
        .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn scans_recursively_and_classifies() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(&root.join("a.png"), b"png");
        write(&root.join("sub/b.mp4"), b"mp4");
        write(&root.join("sub/c.unknownext"), b"??");
        write(&root.join(".hidden.png"), b"hidden");
        write(&root.join("desktop.ini"), b"noise");

        let report = scan_directory(root, &ScanOptions::default()).unwrap();
        let paths: Vec<&str> = report
            .files
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect();
        assert_eq!(paths, vec!["a.png", "sub/b.mp4", "sub/c.unknownext"]);
        assert_eq!(report.skipped_hidden, 2);
    }

    #[test]
    fn non_recursive_scan_stays_at_top_level() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(&root.join("a.png"), b"png");
        write(&root.join("sub/b.png"), b"png");

        let options = ScanOptions {
            recursive: false,
            ..ScanOptions::default()
        };
        let report = scan_directory(root, &options).unwrap();
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].relative_path.as_str(), "a.png");
    }

    #[test]
    fn skips_library_internal_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        write(&root.join("a.png"), b"png");
        write(&root.join(LIBRARY_INTERNAL_DIR).join("library.db"), b"sqlite");
        write(&root.join(LIBRARY_INTERNAL_DIR).join("thumbnails/x.png"), b"png");

        let report = scan_directory(root, &ScanOptions::default()).unwrap();
        assert_eq!(report.files.len(), 1);
    }

    #[test]
    fn quick_signature_separates_same_size_different_content() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first.bin");
        let second = temp.path().join("second.bin");
        // 长度相同但内容不同；头尾签名必须区分开。
        write(&first, &vec![0u8; 4096]);
        write(&second, &vec![1u8; 4096]);

        let left = quick_signature(&first, 4096).unwrap();
        let right = quick_signature(&second, 4096).unwrap();
        assert_ne!(left, right);
        assert_eq!(left, quick_signature(&first, 4096).unwrap());
    }

    #[test]
    fn hash_files_preserves_order() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("a.bin");
        let second = temp.path().join("b.bin");
        write(&first, b"alpha");
        write(&second, b"beta");

        let hashes = hash_files(&[first.clone(), second.clone()]);
        assert_eq!(hashes.len(), 2);
        assert_eq!(hashes[0], Some(hash_file(&first).unwrap()));
        assert_eq!(hashes[1], Some(hash_file(&second).unwrap()));
        assert_ne!(hashes[0], hashes[1]);
    }
}
