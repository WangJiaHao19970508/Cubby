//! 拖入 / 粘贴时的**内容**查重（不看文件名）。
//!
//! 判定顺序：**文件大小先筛 → 只有大小相同的候选才算全文件 blake3 哈希**。
//! 大小这一步只读元数据，绝大多数文件在这一步就被排除，所以一个几百 GB 的
//! 素材文件夹拖东西进来也只哈希真正可疑的那几个。
//!
//! Eagle 的查重之所以「很快」，是因为它在入库时就把每个文件的哈希算好写进了
//! 库索引，拖入时只比索引不重扫磁盘。这里没有那份索引，用进程内缓存顶替：
//! 哈希按「路径 + 大小 + 修改时间」记账，同一个文件夹反复拖东西进来不用重算。
//!
//! 范围：只看落点文件夹**这一层**（用户 2026-12-09 定的范围），子目录不参与。

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

#[derive(Clone, Copy)]
struct Stamp {
    size: u64,
    mtime: u128,
    hash: blake3::Hash,
}

/// 哈希缓存上限：一次拖进来几万个文件也不至于把内存吃光，超了整份清掉重来。
const CACHE_LIMIT: usize = 200_000;

static CACHE: OnceLock<Mutex<HashMap<PathBuf, Stamp>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<PathBuf, Stamp>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn stamp_of(meta: &fs::Metadata) -> (u64, u128) {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (meta.len(), mtime)
}

/// 符号链接 / 目录联接：一律不参与查重（`file_ops` 本来也不搬它们）。
fn is_reparse(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}

/// 全文件内容哈希。流式读，不把整个文件读进内存。
///
/// 命中缓存时直接返回：缓存键是「路径 + 大小 + mtime」，和缩略图缓存同一套
/// 假设 —— 内容改了而大小和修改时间都没变的极端情况会读到旧值。
pub fn content_hash(path: &Path) -> std::io::Result<blake3::Hash> {
    let meta = fs::metadata(path)?;
    let (size, mtime) = stamp_of(&meta);
    if let Ok(guard) = cache().lock() {
        if let Some(hit) = guard.get(path).filter(|stamp| stamp.size == size && stamp.mtime == mtime) {
            return Ok(hit.hash);
        }
    }
    let mut file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let hash = hasher.finalize();
    if let Ok(mut guard) = cache().lock() {
        if guard.len() >= CACHE_LIMIT {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), Stamp { size, mtime, hash });
    }
    Ok(hash)
}

fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// 落点文件夹这一层的「大小 → 路径」索引。构建只读元数据，不读任何文件内容。
#[derive(Default)]
pub struct TargetIndex {
    by_size: HashMap<u64, Vec<PathBuf>>,
}

impl TargetIndex {
    pub fn build(dir: &Path) -> Self {
        let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                // `DirEntry::metadata` 不跟随符号链接，正是这里想要的。
                let Ok(meta) = entry.metadata() else { continue };
                if !meta.is_file() || meta.len() == 0 || is_reparse(&meta) {
                    continue;
                }
                by_size.entry(meta.len()).or_default().push(entry.path());
            }
        }
        Self { by_size }
    }

    /// 搬运成功后把新落地的文件也记进去：同一次拖入里两个内容相同的文件，
    /// 第二个要能认出第一个刚放进去的那份。
    pub fn add(&mut self, path: PathBuf) {
        let Ok(meta) = fs::symlink_metadata(&path) else { return };
        if !meta.is_file() || meta.len() == 0 || is_reparse(&meta) {
            return;
        }
        self.by_size.entry(meta.len()).or_default().push(path);
    }

    /// 落点里有没有和 `source` **内容完全相同**的文件；有就返回那个文件的路径。
    ///
    /// 空文件不算重复（复制一个空文件被跳过会让人以为没生效）。
    pub fn duplicate_of(&self, source: &Path) -> Option<PathBuf> {
        let meta = fs::symlink_metadata(source).ok()?;
        if !meta.is_file() || meta.len() == 0 || is_reparse(&meta) {
            return None;
        }
        let candidates = self.by_size.get(&meta.len())?;
        let hash = content_hash(source).ok()?;
        candidates
            .iter()
            .find(|candidate| {
                // 源自己就在落点里、和候选是同一个文件：那是「拖回原处」，
                // 交给调用方原有的「目标已存在」逻辑，不能算成内容重复。
                !same_file(source, candidate) && content_hash(candidate).ok() == Some(hash)
            })
            .cloned()
    }
}

/// 目录整体判重：两边结构一致、每个文件内容一致才算重复。
///
/// 只在落点里已经有同名目录时才需要问；层级超过上限一律当「不相同」，宁可
/// 多报一次「目标已存在」，也不要为了判重把后台线程的栈撑爆。
pub fn dir_identical(source: &Path, dest: &Path) -> bool {
    if same_file(source, dest) {
        return false;
    }
    trees_identical(source, dest, 0)
}

fn trees_identical(left: &Path, right: &Path, depth: usize) -> bool {
    if depth >= crate::file_ops::MAX_DEPTH {
        return false;
    }
    let (Ok(a), Ok(b)) = (fs::read_dir(left), fs::read_dir(right)) else { return false };
    let list = |dir: fs::ReadDir| -> HashMap<std::ffi::OsString, PathBuf> {
        dir.flatten().map(|entry| (entry.file_name(), entry.path())).collect()
    };
    let (a, b) = (list(a), list(b));
    if a.len() != b.len() {
        return false;
    }
    for (name, path) in &a {
        let Some(other) = b.get(name) else { return false };
        let (Ok(la), Ok(lb)) = (fs::symlink_metadata(path), fs::symlink_metadata(other)) else { return false };
        match (la.is_dir(), lb.is_dir()) {
            (true, true) => {
                if !trees_identical(path, other, depth + 1) {
                    return false;
                }
            }
            (false, false) => {
                if la.is_file() != lb.is_file() || la.len() != lb.len() {
                    return false;
                }
                // 空文件大小相同即可，内容哈希对空文件没有额外信息。
                if la.len() > 0 && content_hash(path).ok() != content_hash(other).ok() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "cubby-dedupe-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn identical_content_with_different_name_is_a_duplicate() {
        let root = fixture("same");
        fs::write(root.join("a.png"), b"same-bytes").unwrap();
        fs::write(root.join("copy-of-a.png"), b"same-bytes").unwrap();
        fs::write(root.join("other.png"), b"other-bytes").unwrap();
        let index = TargetIndex::build(&root);
        let found = index.duplicate_of(&root.join("copy-of-a.png")).expect("应当判为重复");
        assert_eq!(found, root.join("a.png"));
        assert_eq!(index.duplicate_of(&root.join("other.png")), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_size_but_different_content_is_not_a_duplicate() {
        let root = fixture("size");
        fs::write(root.join("a.bin"), vec![1u8; 4096]).unwrap();
        fs::write(root.join("b.bin"), vec![2u8; 4096]).unwrap();
        let index = TargetIndex::build(&root);
        assert_eq!(index.duplicate_of(&root.join("b.bin")), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn empty_files_and_itself_are_never_duplicates() {
        let root = fixture("empty");
        fs::write(root.join("zero.bin"), b"").unwrap();
        fs::write(root.join("data.bin"), b"data").unwrap();
        let index = TargetIndex::build(&root);
        assert_eq!(index.duplicate_of(&root.join("zero.bin")), None);
        // 源自己就在索引里：那是「拖回原处」，不算内容重复。
        assert_eq!(index.duplicate_of(&root.join("data.bin")), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn added_destination_is_seen_by_the_next_source() {
        let root = fixture("add");
        let target = root.join("target");
        fs::create_dir_all(&target).unwrap();
        let mut index = TargetIndex::build(&target);
        fs::write(root.join("first.bin"), b"payload").unwrap();
        fs::write(root.join("second.bin"), b"payload").unwrap();
        assert_eq!(index.duplicate_of(&root.join("second.bin")), None);
        // 第一个搬进去之后，第二个必须能认出它。
        let landed = target.join("first.bin");
        fs::copy(root.join("first.bin"), &landed).unwrap();
        index.add(landed.clone());
        assert_eq!(index.duplicate_of(&root.join("second.bin")), Some(landed));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hash_follows_content_changes() {
        let root = fixture("change");
        let path = root.join("a.bin");
        fs::write(&path, b"one").unwrap();
        let first = content_hash(&path).unwrap();
        fs::write(&path, b"two").unwrap();
        let second = content_hash(&path).unwrap();
        assert_ne!(first, second);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_trees_compare_by_content() {
        let root = fixture("tree");
        let source = root.join("source");
        let dest = root.join("dest");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::create_dir_all(dest.join("sub")).unwrap();
        fs::write(source.join("sub/a.txt"), b"alpha").unwrap();
        fs::write(dest.join("sub/a.txt"), b"alpha").unwrap();
        assert!(dir_identical(&source, &dest));
        // 多一个文件：不是同一棵树。
        fs::write(dest.join("extra.txt"), b"x").unwrap();
        assert!(!dir_identical(&source, &dest));
        fs::remove_file(dest.join("extra.txt")).unwrap();
        // 同名但内容不同：也不是。
        fs::write(dest.join("sub/a.txt"), b"beta!").unwrap();
        assert!(!dir_identical(&source, &dest));
        // 自己和自己：那是「拖回原处」，不算重复。
        assert!(!dir_identical(&source, &source));
        fs::remove_dir_all(root).unwrap();
    }
}
