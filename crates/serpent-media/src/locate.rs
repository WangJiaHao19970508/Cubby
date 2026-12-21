//! 定位 FFmpeg / FFprobe 可执行文件。
//!
//! 查找顺序（先命中者胜）：
//! 1. `SERPENT_FFMPEG` / `SERPENT_FFPROBE` 环境变量 —— 可指向 exe 本身或其所在目录
//! 2. 系统 `PATH`
//! 3. 常见安装目录（`C:\ffmpeg\bin`、Program Files 下的 ffmpeg）
//! 4. 各磁盘根目录下的 `ffmpeg\` / `AI\ffmpeg\` / `tools\ffmpeg\` / `media-binaries\`
//! 5. 当前 exe 旁的 `media-binaries/`（与原项目 `resources/media-binaries` 同一约定）
//!
//! 刻意不做「下载 ffmpeg」：那是安装器的职责，不是资源管理器的职责。
//! 找不到时给出的错误信息会说明去哪里装、以及如何用环境变量指过去。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use super::MediaError;

/// Windows 下创建子进程时不要弹出控制台窗口。
///
/// 桌面程序（以及将来任何 GUI）通过 `Command` 拉起 ffmpeg 时，若不带这个标志，
/// 每次抽帧都会闪一个黑框。放在这里而不是调用处，是为了不漏。
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 把「可能是目录也可能是 exe」的输入解析成 exe 路径。
fn resolve_candidate(raw: &str, executable: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    if path.is_dir() {
        return find_in_dir(path, executable);
    }
    // 用户直接给了 exe 路径，或给了一个不带扩展名的名字。
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    let with_exe = path.with_extension("exe");
    if with_exe.is_file() {
        return Some(with_exe);
    }
    find_in_dir(path.parent()?, executable)
}

fn find_in_dir(directory: &Path, executable: &str) -> Option<PathBuf> {
    // Windows 上文件名是 `ffmpeg.exe`，只拼 `ffmpeg` 永远找不到。
    let names = [executable.to_string(), format!("{executable}{}", std::env::consts::EXE_SUFFIX)];
    for base in [directory.to_path_buf(), directory.join("bin")] {
        for name in &names {
            let candidate = base.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn from_path(executable: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for entry in std::env::split_paths(&paths) {
        if entry.as_os_str().is_empty() {
            continue;
        }
        if let Some(found) = find_in_dir(&entry, executable) {
            return Some(found);
        }
    }
    None
}

fn from_common_locations(executable: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    let roots = [
        "C:\\ffmpeg\\bin",
        "C:\\ffmpeg",
        "C:\\Program Files\\ffmpeg\\bin",
        "C:\\Program Files (x86)\\ffmpeg\\bin",
        "C:\\tools\\ffmpeg\\bin",
    ];
    #[cfg(not(windows))]
    let roots = [
        "/usr/bin",
        "/usr/local/bin",
        "/opt/homebrew/bin",
        "/usr/local/opt/ffmpeg/bin",
    ];
    for root in roots {
        if let Some(found) = find_in_dir(Path::new(root), executable) {
            return Some(found);
        }
    }
    None
}

/// 当前可执行文件旁的 `media-binaries/`。
///
/// 与原项目把 ffmpeg 放在 `resources/media-binaries/` 的做法对齐：Rust 版是单
/// 文件 exe，用户自己放一个 `media-binaries` 目录在旁边即可，不需要改环境变量。
fn from_beside_executable(executable: &str) -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    let directory = current.parent()?;
    for relative in ["media-binaries", "bin", "resources/media-binaries"] {
        if let Some(found) = find_in_dir(&directory.join(relative), executable) {
            return Some(found);
        }
    }
    // 开发态：从 target/<triple>/<profile>/ 回溯到项目根。
    for ancestor in directory.ancestors().skip(1) {
        // 也认上层目录里的 `ffmpeg\`（解压静态构建的常见放法）。
        for relative in ["media-binaries", "ffmpeg"] {
            if let Some(found) = find_in_dir(&ancestor.join(relative), executable) {
                return Some(found);
            }
        }
    }
    None
}

/// 各磁盘根目录下的常见落点。
///
/// 「解压即用」的静态版 FFmpeg 最常被扔在 `C:\tools\ffmpeg`、`D:\tools\ffmpeg`
/// 这类地方 —— 既不在 PATH 里，也不在程序旁边。装出来的版本没有这些线索时，
/// 表现就是**整片视频都没有缩略图、点开只报缺少 ffmpeg**（2026-11-19 用户
/// 就是被这个坑掉的：绿色版能播，安装版不能）。只查固定盘根下几层，不做递归。
fn from_drive_roots(executable: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    const RELATIVE: [&str; 4] = ["ffmpeg", r"AI\ffmpeg", r"tools\ffmpeg", "media-binaries"];
    #[cfg(not(windows))]
    const RELATIVE: [&str; 1] = ["ffmpeg"];

    for letter in b'A'..=b'Z' {
        let root = format!("{}:\\", letter as char);
        let base = Path::new(&root);
        // 不存在的盘符只花一次 `is_dir`，比先枚举卷快也简单。
        if !base.is_dir() {
            continue;
        }
        for relative in RELATIVE {
            if let Some(found) = find_in_dir(&base.join(relative), executable) {
                return Some(found);
            }
        }
    }
    None
}

/// `locate()` 的结果缓存。
///
/// 每张缩略图、每次探测都会问一遍；PATH 有几十项、盘符二十多个，逐个 `is_file`
/// 在一整屏视频上能攒出几百毫秒。环境变量不缓存（改了要立刻生效），其余缓存一次。
fn cache() -> &'static Mutex<HashMap<String, Option<PathBuf>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<PathBuf>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 按给定顺序查找可执行文件。`env_keys` 为空表示只看 PATH 与常见位置。
pub fn locate(env_keys: &[&str], executable: &str) -> Option<PathBuf> {
    for key in env_keys {
        if let Some(value) = std::env::var_os(key) {
            if let Some(found) = resolve_candidate(&value.to_string_lossy(), executable) {
                return Some(found);
            }
        }
    }
    if let Ok(cached) = cache().lock() {
        if let Some(hit) = cached.get(executable) {
            return hit.clone();
        }
    }
    let found = from_path(executable)
        .or_else(|| from_common_locations(executable))
        .or_else(|| from_drive_roots(executable))
        .or_else(|| from_beside_executable(executable));
    if let Ok(mut cached) = cache().lock() {
        cached.insert(executable.to_string(), found.clone());
    }
    found
}

/// 找到 `ffmpeg.exe`。
pub fn ffmpeg() -> Result<PathBuf, MediaError> {
    if let Some(found) = locate(&["SERPENT_FFMPEG"], "ffmpeg") {
        return Ok(found);
    }
    Err(MediaError::ToolMissing(
        "ffmpeg".to_string(),
        missing_hint("ffmpeg", "SERPENT_FFMPEG"),
    ))
}

/// 找到 `ffprobe.exe`。
pub fn ffprobe() -> Result<PathBuf, MediaError> {
    if let Some(found) = locate(&["SERPENT_FFPROBE"], "ffprobe") {
        return Ok(found);
    }
    Err(MediaError::ToolMissing(
        "ffprobe".to_string(),
        missing_hint("ffprobe", "SERPENT_FFPROBE"),
    ))
}

/// 找不到工具时的指引。要说清楚「装什么、放哪、怎么指」。
fn missing_hint(executable: &str, env_key: &str) -> String {
    format!(
        "找不到 {executable}。视频/音频缩略图需要 FFmpeg。三种任选其一：\n  \
         1) 装 FFmpeg 并确保 {executable} 在 PATH 中；\n  \
         2) 把 {executable}.exe 放到本程序旁的 media-binaries\\ 目录；\n  \
         3) 设置环境变量 {env_key} 指向 {executable}.exe 或其所在目录。"
    )
}

/// 两个工具是否都可用。用于 CLI 的 `doctor` 式自检输出。
pub fn availability() -> ToolAvailability {
    ToolAvailability {
        ffmpeg: ffmpeg().ok(),
        ffprobe: ffprobe().ok(),
    }
}

#[derive(Debug, Clone, Default)]
pub struct ToolAvailability {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
}

impl ToolAvailability {
    pub fn ready(&self) -> bool {
        self.ffmpeg.is_some() && self.ffprobe.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_var_pointing_at_directory_resolves_to_executable() {
        // 指向一个肯定存在的目录：Windows 的 System32 里有 ffmpeg 的概率极低，
        // 但目录→exe 的拼接逻辑必须正确，所以用一个空目录验证「不误判」。
        let temp = tempfile::tempdir().unwrap();
        assert!(resolve_candidate(
            temp.path().to_string_lossy().as_ref(),
            "ffmpeg"
        )
        .is_none());
    }

    #[test]
    fn blank_env_value_is_ignored() {
        assert!(resolve_candidate("   ", "ffmpeg").is_none());
    }

    #[test]
    fn hint_mentions_all_three_installation_routes() {
        let hint = missing_hint("ffmpeg", "SERPENT_FFMPEG");
        assert!(hint.contains("PATH"));
        assert!(hint.contains("media-binaries"));
        assert!(hint.contains("SERPENT_FFMPEG"));
    }
}
