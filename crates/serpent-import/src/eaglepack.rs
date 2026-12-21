//! Eagle 导出包（`.eaglepack`）解包。
//!
//! Eagle 的「导出文件夹」产物其实就是一个 ZIP，解开来长这样：
//!
//! ```text
//! pack.json                         { images: [ {...} ], folder: {...} }
//! <itemId>.info/metadata.json       单项元数据（与库里的那份同构）
//! <itemId>.info/<name>.<ext>        素材本体
//! <itemId>.info/<name>_thumbnail.png Eagle 自己生成的预览
//! ```
//!
//! 和 `.library` 目录只差两处：库里素材在 `images/` 下、包里在根下；库里文件夹树在
//! `metadata.json` 的 `folders` 里、包里在 `pack.json` 的 `folder` 里。所以解包时**就地
//! 摆成库的样子**（`images/<id>.info/…` + 现写一份 `metadata.json`），后面直接走
//! [`super::eagle::read`]：一条代码路径同时服务「整个库文件夹」和「导出包」。
//!
//! 解包落在系统临时目录里，导入复制完就整棵删掉（[`Unpacked`] 的 `Drop`）。源包只读。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::ImportError;

/// `pack.json` 上限。正常十几万条素材也就几十 MB，超过当损坏。
const MAX_PACK_BYTES: u64 = 128 * 1024 * 1024;
/// 解包时的搬运块大小，同时作为进度回报的粒度。
const CHUNK: usize = 1 << 20;
/// 解包总字节上限（声明值与**实际写入**都要过这道闸）。
///
/// zip 里声明的 size 可以撒谎：一个几百 KB 的包能声明并解出几十 GB（zip bomb）。
/// 以前只限了 `pack.json`，素材条目没有任何总量上限 —— 导入一个恶意/损坏的包
/// 就能把磁盘写满。64 GiB 对正常的整库导出绰绰有余。
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
/// 条目数上限，防止几十万个小文件把目录树和 inode 撑爆。
const MAX_ENTRIES: usize = 2_000_000;

/// 临时目录守卫：失败路径上也要把解到一半的目录清掉。
///
/// 以前只有成功返回的 `Unpacked` 会在 `Drop` 里删临时根，中途报错时几个 GB 的
/// 半成品会一直留在系统 temp 里。
struct TempDir {
    path: PathBuf,
    keep: bool,
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// 一个解包出来的「库目录」。`Drop` 时连临时根一起删掉。
pub struct Unpacked {
    /// 摆好的库目录：里面有 `images/` 和 `metadata.json`，`eagle::read` 直接能吃。
    pub root: PathBuf,
    /// 本次解包的临时根（`root` 是它的 `library` 子目录）。
    temp: PathBuf,
}

impl Drop for Unpacked {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp);
    }
}

/// 是不是 Eagle 导出包。只看扩展名 —— 内容校验留给 [`unpack`]。
pub fn looks_like_pack(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .map(|ext| ext.to_string_lossy().eq_ignore_ascii_case("eaglepack"))
            .unwrap_or(false)
}

/// 在 `scratch` 下建一个本次专用的临时目录。名字带 pid + 纳秒，重名概率可以忽略。
fn unique_temp_dir(scratch: &Path) -> Result<PathBuf, ImportError> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for attempt in 0..64 {
        let name = format!("cubby-eaglepack-{}-{stamp}-{attempt}", std::process::id());
        let dir = scratch.join(name);
        if !dir.exists() {
            std::fs::create_dir_all(&dir)
                .map_err(|error| ImportError::Io(format!("{}：{error}", dir.display())))?;
            return Ok(dir);
        }
    }
    Err(ImportError::Io("建临时解包目录失败（重名太多次）".to_string()))
}

/// 包里的 `pack.json`：优先根目录那份，退一步接受任意深度同名文件（有些导出工具会多包一层目录）。
fn find_pack(archive: &mut zip::ZipArchive<std::fs::File>) -> Result<usize, ImportError> {
    let mut deep: Option<usize> = None;
    for index in 0..archive.len() {
        let entry = archive
            .by_index_raw(index)
            .map_err(|error| ImportError::Corrupt(format!("读包内目录失败：{error}")))?;
        let name = entry.name().replace('\\', "/");
        let name = name.trim_start_matches('/');
        let base = name.rsplit('/').next().unwrap_or(name);
        if !base.eq_ignore_ascii_case("pack.json") {
            continue;
        }
        if name.contains('/') {
            deep.get_or_insert(index);
        } else {
            return Ok(index);
        }
    }
    deep.ok_or_else(|| {
        ImportError::Corrupt("包里没有 pack.json —— 不像 Eagle 导出的 eaglepack".to_string())
    })
}

/// 只保留 `<id>.info/…` 下的条目：那是素材本体和它的元数据 / 预览。
/// 其余（`pack.json`、导出说明之类）不进库目录。
fn plan_entries(
    archive: &mut zip::ZipArchive<std::fs::File>,
    pack_index: usize,
) -> Result<Vec<(usize, PathBuf, u64)>, ImportError> {
    let mut plan = Vec::new();
    for index in 0..archive.len() {
        if index == pack_index {
            continue;
        }
        let entry = archive
            .by_index_raw(index)
            .map_err(|error| ImportError::Corrupt(format!("读包内目录失败：{error}")))?;
        if entry.is_dir() {
            continue;
        }
        // `enclosed_name` 会挡掉绝对路径和 `..`，挡住的一律不落盘。
        let Some(relative) = entry.enclosed_name() else {
            continue;
        };
        let in_info = relative
            .components()
            .next()
            .map(|first| {
                first
                    .as_os_str()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".info")
            })
            .unwrap_or(false);
        if !in_info {
            continue;
        }
        plan.push((index, relative, entry.size()));
        if plan.len() > MAX_ENTRIES {
            return Err(ImportError::Corrupt(format!(
                "包内素材条目超过 {MAX_ENTRIES} 个上限，可能已损坏"
            )));
        }
    }
    Ok(plan)
}

/// `pack.json` → Eagle 库的 `metadata.json`。
///
/// 单个文件夹导出时是 `folder: {...}`，整库导出时是 `folders: [...]`（少数版本两个都给）。
/// 两种都收，统一成 `{ "folders": [...] }`，好让 [`super::eagle::read`] 原样处理。
fn library_metadata(pack: &Value) -> Value {
    let mut folders: Vec<Value> = Vec::new();
    for key in ["folders", "folder"] {
        match pack.get(key) {
            Some(Value::Array(items)) => folders.extend(items.iter().cloned()),
            Some(Value::Object(_)) => folders.push(pack[key].clone()),
            _ => {}
        }
    }
    json!({ "folders": folders })
}

/// item id 直接当目录名用，先确认它不会带出路径分隔符。
fn usable_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && !id.contains(['/', '\\', ':'])
        && !id.chars().any(|c| c.is_control())
}

/// 解包 `.eaglepack` 到一个临时库目录。
///
/// `scratch` 是临时目录的父目录（一般就是系统 temp），本次的目录由我们自己建、自己删。
/// `progress` 收到的是**已写字节 / 总字节**，解大视频时进度条也能走。
pub fn unpack<F>(pack: &Path, scratch: &Path, mut progress: F) -> Result<Unpacked, ImportError>
where
    F: FnMut(u64, u64, &str),
{
    let file = std::fs::File::open(pack)
        .map_err(|error| ImportError::Io(format!("{}：{error}", pack.display())))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| {
        ImportError::Corrupt(format!("{} 不是有效的 eaglepack：{error}", pack.display()))
    })?;

    let pack_index = find_pack(&mut archive)?;
    let mut payload = Vec::new();
    {
        let entry = archive
            .by_index(pack_index)
            .map_err(|error| ImportError::Corrupt(format!("读 pack.json 失败：{error}")))?;
        if entry.size() > MAX_PACK_BYTES {
            return Err(ImportError::Corrupt(format!(
                "pack.json 超过 {} 字节上限，可能已损坏",
                MAX_PACK_BYTES
            )));
        }
        entry
            .take(MAX_PACK_BYTES + 1)
            .read_to_end(&mut payload)
            .map_err(|error| ImportError::Io(format!("读 pack.json 失败：{error}")))?;
    }
    let parsed: Value = serde_json::from_slice(&payload)
        .map_err(|error| ImportError::Corrupt(format!("pack.json 解析失败：{error}")))?;
    if !parsed.is_object() {
        return Err(ImportError::Corrupt(
            "pack.json 顶层不是对象".to_string(),
        ));
    }

    let temp = unique_temp_dir(scratch)?;
    let mut temp_guard = TempDir { path: temp.clone(), keep: false };
    let root = temp.join("library");
    let images = root.join("images");
    if let Err(error) = std::fs::create_dir_all(&images) {
        let _ = std::fs::remove_dir_all(&temp);
        return Err(ImportError::Io(format!("{}：{error}", images.display())));
    }

    // 先把目录清单算出来，总字节数才知道，进度才有分母。
    let plan = match plan_entries(&mut archive, pack_index) {
        Ok(plan) => plan,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&temp);
            return Err(error);
        }
    };
    let total: u64 = plan.iter().map(|(_, _, size)| *size).sum();
    if total > MAX_TOTAL_BYTES {
        return Err(ImportError::Corrupt(format!(
            "包声明的总大小 {total} 字节超过 {MAX_TOTAL_BYTES} 字节上限，可能已损坏或是压缩炸弹"
        )));
    }
    let mut done: u64 = 0;

    for (index, relative, _) in &plan {
        let label = relative
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        progress(done, total, &label);

        let mut entry = match archive.by_index(*index) {
            Ok(entry) => entry,
            Err(error) => return Err(ImportError::Corrupt(format!("读 {label} 失败：{error}"))),
        };
        let destination = images.join(relative);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| ImportError::Io(format!("{}：{error}", parent.display())))?;
        }
        let mut out = std::fs::File::create(&destination)
            .map_err(|error| ImportError::Io(format!("{}：{error}", destination.display())))?;
        let mut buffer = vec![0u8; CHUNK];
        loop {
            let read = entry
                .read(&mut buffer)
                .map_err(|error| ImportError::Io(format!("解包 {label} 失败：{error}")))?;
            if read == 0 {
                break;
            }
            out.write_all(&buffer[..read])
                .map_err(|error| ImportError::Io(format!("{}：{error}", destination.display())))?;
            done += read as u64;
            // 声明的 size 可以撒谎，所以实际写入量也要过闸。
            if done > MAX_TOTAL_BYTES {
                return Err(ImportError::Corrupt(format!(
                    "解包实际写入超过 {MAX_TOTAL_BYTES} 字节上限，已中止（可能是压缩炸弹）"
                )));
            }
            progress(done, total, &label);
        }
    }

    // 库目录的文件夹树。写不出来就没法映射合集，直接报错。
    std::fs::write(
        root.join("metadata.json"),
        serde_json::to_vec_pretty(&library_metadata(&parsed))
            .map_err(|error| ImportError::Corrupt(format!("生成 metadata.json 失败：{error}")))?,
    )
    .map_err(|error| ImportError::Io(format!("写 metadata.json 失败：{error}")))?;

    // 个别导出包只把元数据放在 pack.json 里、`.info/` 下没有那份 json；补上，
    // 否则 eagle::read 会把这条素材当损坏跳过。
    if let Some(items) = parsed.get("images").and_then(Value::as_array) {
        for item in items {
            let id = item.get("id").and_then(Value::as_str).unwrap_or_default();
            if !usable_id(id) {
                continue;
            }
            let info = images.join(format!("{id}.info"));
            if !info.is_dir() {
                continue;
            }
            let target = info.join("metadata.json");
            if target.is_file() {
                continue;
            }
            if let Ok(bytes) = serde_json::to_vec(item) {
                let _ = std::fs::write(&target, bytes);
            }
        }
    }

    temp_guard.keep = true;
    progress(total, total, "");
    Ok(Unpacked { root, temp })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn build_pack(dir: &Path) -> PathBuf {
        let path = dir.join("测试.eaglepack");
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);

        let pack = json!({
            "images": [
                { "id": "ITEM1", "name": "封面", "ext": "png", "folders": ["F1"], "tags": ["UI"] },
                // 第二条没有 .info/metadata.json，解包时要补一份
                { "id": "ITEM2", "name": "无元数据", "ext": "png", "folders": ["F1"] }
            ],
            "folder": { "id": "F1", "name": "参考图", "children": [] }
        });
        writer.start_file("pack.json", options).unwrap();
        writer.write_all(&serde_json::to_vec(&pack).unwrap()).unwrap();

        writer.start_file("ITEM1.info/metadata.json", options).unwrap();
        writer
            .write_all(
                serde_json::to_vec(&json!({
                    "id": "ITEM1", "name": "封面", "ext": "png", "folders": ["F1"]
                }))
                .unwrap()
                .as_slice(),
            )
            .unwrap();
        writer.start_file("ITEM1.info/封面.png", options).unwrap();
        writer.write_all(b"fake-png-bytes").unwrap();
        writer.start_file("ITEM1.info/封面_thumbnail.png", options).unwrap();
        writer.write_all(b"thumb").unwrap();

        writer.start_file("ITEM2.info/无元数据.png", options).unwrap();
        writer.write_all(b"another").unwrap();

        // 越界路径必须被丢掉
        writer.start_file("../escape.txt", options).unwrap();
        writer.write_all(b"nope").unwrap();

        writer.finish().unwrap();
        path
    }

    #[test]
    fn unpack_lays_out_a_library_and_fills_missing_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let pack = build_pack(dir.path());
        let unpacked = unpack(&pack, dir.path(), |_, _, _| {}).unwrap();

        assert!(unpacked.root.join("images/ITEM1.info/封面.png").is_file());
        assert!(unpacked
            .root
            .join("images/ITEM1.info/封面_thumbnail.png")
            .is_file());
        // 缺失的单项元数据要补出来，否则这条素材会被跳过
        assert!(unpacked.root.join("images/ITEM2.info/metadata.json").is_file());
        // 越界条目没有落到任何地方
        assert!(!dir.path().join("escape.txt").exists());

        let metadata: Value =
            serde_json::from_slice(&std::fs::read(unpacked.root.join("metadata.json")).unwrap())
                .unwrap();
        let folders = metadata.get("folders").and_then(Value::as_array).unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].get("id").and_then(Value::as_str), Some("F1"));

        // 摆好之后，原来的 Eagle 读取器直接能读 —— 这才是解包的全部意义。
        let library = super::super::eagle::read(&unpacked.root).unwrap();
        assert_eq!(library.items.len(), 2);
        assert_eq!(library.folders.len(), 1);
        assert_eq!(library.folder_path("F1").as_deref(), Some("参考图"));
    }

    #[test]
    fn progress_reaches_the_total() {
        let dir = tempfile::tempdir().unwrap();
        let pack = build_pack(dir.path());
        let mut last = (0u64, 0u64);
        let unpacked = unpack(&pack, dir.path(), |done, total, _| {
            last = (done, total);
            assert!(done <= total);
        })
        .unwrap();
        assert!(last.1 > 0);
        assert_eq!(last.0, last.1, "最后一次回包应该走完进度");
        drop(unpacked);
    }

    #[test]
    fn temp_directory_is_removed_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let pack = build_pack(dir.path());
        let unpacked = unpack(&pack, dir.path(), |_, _, _| {}).unwrap();
        let root = unpacked.root.clone();
        assert!(root.exists());
        drop(unpacked);
        assert!(!root.exists(), "临时目录没清掉，会一路堆在 temp 里");
    }

    #[test]
    fn detects_pack_by_extension() {
        let dir = tempfile::tempdir().unwrap();
        let pack = build_pack(dir.path());
        assert!(looks_like_pack(&pack));
        assert!(!looks_like_pack(dir.path()));
        assert!(!looks_like_pack(&dir.path().join("没有这个文件.eaglepack")));
    }

    #[test]
    fn missing_pack_json_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("坏包.eaglepack");
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer.start_file("读我.txt", options).unwrap();
        writer.write_all(b"nothing here").unwrap();
        writer.finish().unwrap();

        let error = unpack(&path, dir.path(), |_, _, _| {}).err().unwrap();
        assert!(error.to_string().contains("pack.json"), "报错要说清缺什么");
    }

    #[test]
    fn library_metadata_accepts_folders_array() {
        let pack = json!({ "folders": [{ "id": "A", "name": "甲" }] });
        let metadata = library_metadata(&pack);
        assert_eq!(metadata["folders"].as_array().unwrap().len(), 1);
    }
}
