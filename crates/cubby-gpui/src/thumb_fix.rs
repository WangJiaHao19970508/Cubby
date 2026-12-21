//! 第三方软件的**文件缩略图外壳扩展**修复。
//!
//! `.blend` / `.max` / `.c4d` 在资源管理器里能不能出缩略图，取决于对应软件有没有把
//! 自己的 `IThumbnailProvider` COM 组件注册进 `HKCR\.<ext>\ShellEx\{e357fccd-…}`。
//! 老式的 `IExtractImage` 处理器才挂在 `ShellEx\ThumbnailHandler` 下 —— 两个都要认，
//! 现代 regsvr32 写的都是接口 IID 那个键。
//! 实测本机三个全是空的 —— 解压版 Blender 不会注册，3ds Max / C4D 安装时也只注册自己
//! 的缩略图管道，不碰系统外壳扩展。
//!
//! 这里只做三件事：**找到 DLL → 判断有没有注册 → 提权跑 regsvr32**。
//! `regsvr32` 会弹 UAC，用户在弹窗里确认后才写入 HKCR。
//!
//! **不随软件分发 Autodesk / Maxon 的 DLL**：那是商业软件的组件，复制分发属于侵权，
//! 所以 Max / C4D 一律从用户自己的安装目录里找。公开版本不附带 DLL。

use std::path::{Path, PathBuf};

/// 认得的三个缩略图外壳扩展。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Blender,
    Max,
    C4d,
}

impl Target {
    pub const ALL: [Target; 3] = [Target::Blender, Target::Max, Target::C4d];

    /// 软件名，UI 上直接显示。
    pub fn label(self) -> &'static str {
        match self {
            Target::Blender => "Blender",
            Target::Max => "3ds Max",
            Target::C4d => "Cinema 4D",
        }
    }

    /// 认领的扩展名（不带点）。
    pub fn ext(self) -> &'static str {
        match self {
            Target::Blender => "blend",
            Target::Max => "max",
            Target::C4d => "c4d",
        }
    }

    /// DLL 文件名，用来在目录里认。
    pub fn dll_name(self) -> &'static str {
        match self {
            Target::Blender => "BlendThumb.dll",
            Target::Max => "MaxThumbnailShellExt.dll",
            Target::C4d => "win_thumbnail.dll",
        }
    }
}

/// 一个目标当前的实际情况，UI 每帧直接读这份快照（不重复扫盘 / 查注册表）。
#[derive(Clone, Debug)]
pub struct State {
    pub target: Target,
    /// 找到的 DLL；`None` = 本机没装这个软件（或路径认不出来）。
    pub dll: Option<PathBuf>,
    /// 外壳扩展是否已经注册。
    pub registered: bool,
}

impl State {
    pub fn refresh(target: Target) -> State {
        State { target, dll: locate(target), registered: is_registered(target) }
    }
}

/// 会随程序分发的 DLL 目录（`<exe 所在目录>/thumbnails`）。
///
/// 只该放 GPL 的 `BlendThumb.dll`；商业软件的 DLL 不放这里。
fn bundled_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("thumbnails"))
}

/// 在目录里找 DLL，找不到就返回 `None`（不递归）。
fn dll_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let candidate = dir.join(name);
    candidate.is_file().then_some(candidate)
}

/// 从形如 `"...\3ds Max 2027\max.exe"` 的命令行里抠出目录。
fn dir_of_command(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    let exe = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next()?
    } else {
        trimmed.split_whitespace().next()?
    };
    Some(PathBuf::from(exe).parent()?.to_path_buf())
}

/// 现代缩略图处理器（`IThumbnailProvider`）的接口 IID。
///
/// `regsvr32` 注册外壳扩展时，把 CLSID 写在 `HKCR\.<ext>\ShellEx\` 下**以这个 IID 命名的子键**
/// 上；`ThumbnailHandler` 是更老的 `IExtractImage` 用的名字，两个都得查。
const THUMBNAIL_PROVIDER_IID: &str = "{e357fccd-a995-4576-b01f-234630154e96}";

/// 老式 `IExtractImage` 处理器的键名。
const LEGACY_THUMBNAIL_HANDLER: &str = "ThumbnailHandler";

/// 读 `HKCR\<subkey>` 的默认字符串值。
#[cfg(windows)]
fn default_value(subkey: &str) -> Option<String> {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{
        HKEY_CLASSES_ROOT, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW,
    };

    let key = HSTRING::from(subkey);
    let mut buffer = [0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CLASSES_ROOT,
            windows::core::PCWSTR(key.as_ptr()),
            windows::core::PCWSTR::null(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            None,
            Some(buffer.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    if status.is_err() || size == 0 {
        return None;
    }
    let len = (size as usize / 2).saturating_sub(1).min(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// 某个扩展名登记的缩略图处理器 CLSID（先查现代接口 IID，再查老键名）。
#[cfg(windows)]
pub fn handler_clsid(target: Target) -> Option<String> {
    for handler in [THUMBNAIL_PROVIDER_IID, LEGACY_THUMBNAIL_HANDLER] {
        let key = format!(".{}\\ShellEx\\{}", target.ext(), handler);
        if let Some(clsid) = default_value(&key) {
            let clsid = clsid.trim().to_string();
            if !clsid.is_empty() {
                return Some(clsid);
            }
        }
    }
    None
}

/// 某个扩展名有没有注册缩略图外壳扩展。
///
/// 除了「键在」，还核对 CLSID 的 `InprocServer32` 是否真指向一个存在的 DLL —— 软件被挪走或
/// 卸载后注册表残留，资源管理器照样出不了缩略图，这种情况要当成没注册。
pub fn is_registered(target: Target) -> bool {
    #[cfg(windows)]
    {
        let Some(clsid) = handler_clsid(target) else { return false };
        let key = format!("CLSID\\{clsid}\\InprocServer32");
        return default_value(&key).is_some_and(|path| Path::new(path.trim().trim_matches('"')).is_file());
    }
    #[cfg(not(windows))]
    {
        let _ = target;
        false
    }
}

/// 在 `root` 下按 `prefix*` 找版本最高的目录（`3ds Max 2027` > `3ds Max 2022`）。
fn newest_dir(root: &Path, prefix: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut best: Option<(u32, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix(prefix) else { continue };
        // 取名字里最后一段数字当版本（`2027` / `2026` / `5.1`）。
        let version: u32 = rest
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse().ok())
            .next()
            .unwrap_or(0);
        if best.as_ref().is_none_or(|(v, _)| version > *v) {
            best = Some((version, path));
        }
    }
    best.map(|(_, path)| path)
}

/// 固定盘符列表（`C:` `D:` …），用来扫解压版 Blender。
fn drive_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for letter in b'C'..=b'Z' {
        let root = PathBuf::from(format!("{}:\\", letter as char));
        if root.is_dir() {
            out.push(root);
        }
    }
    out
}

/// 找到这个目标对应的 DLL。
///
/// 顺序：用户机器上真实安装的那份（路径稳定，软件升级也不变）→ 老版本散在
/// `<exe>/thumbnails` 里的那份（还在就照用）。
/// 能随程序分发的只有 GPL 的 `BlendThumb.dll`。
pub fn locate(target: Target) -> Option<PathBuf> {
    find_installed(target)
        .or_else(|| bundled_dir().and_then(|dir| dll_in(&dir, target.dll_name())))
}

/// 在用户自己的安装位置里找 DLL。
fn find_installed(target: Target) -> Option<PathBuf> {
    let name = target.dll_name();
    match target {
        Target::Blender => {
            // 解压版：用户把它丢在某个盘根目录，形如 `C:\blender-5.1.0-windows-x64`。
            for root in drive_roots() {
                if let Ok(entries) = std::fs::read_dir(&root) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let lname = entry.file_name().to_string_lossy().to_lowercase();
                        if path.is_dir()
                            && lname.starts_with("blender")
                            && let Some(dll) = dll_in(&path, name)
                        {
                            return Some(dll);
                        }
                    }
                }
            }
            // 安装版：Program Files 下。
            for program_files in ["C:\\Program Files", "C:\\Program Files (x86)"] {
                let base = PathBuf::from(program_files).join("Blender Foundation");
                if let Some(ver) = newest_dir(&base, "Blender") {
                    if let Some(dll) = dll_in(&ver, name) {
                        return Some(dll);
                    }
                }
            }
            // 最后用文件关联反查 `blender.exe` 所在目录。
            default_value("blend_auto_file\\shell\\open\\command")
                .and_then(|cmd| dir_of_command(&cmd))
                .and_then(|dir| dll_in(&dir, name))
        }
        Target::Max => {
            let base = PathBuf::from("C:\\Program Files\\Autodesk");
            let dir = newest_dir(&base, "3ds Max ")?;
            dll_in(&dir, name)
        }
        Target::C4d => {
            for program_files in ["C:\\Program Files", "C:\\Program Files (x86)"] {
                let base = PathBuf::from(program_files);
                // 新版布局：`C:\Program Files\Maxon Cinema 4D 2026`（和 `Maxon` 目录平级）。
                if let Some(dir) = newest_dir(&base, "Maxon Cinema 4D ") {
                    if let Some(dll) = dll_in(&dir.join("resource").join("libs").join("win64"), name) {
                        return Some(dll);
                    }
                }
                // 旧版布局：`C:\Program Files\Maxon\Cinema 4D R19`。
                if let Some(dir) = newest_dir(&base.join("Maxon"), "Cinema 4D ") {
                    if let Some(dll) = dll_in(&dir.join("resource").join("libs").join("win64"), name) {
                        return Some(dll);
                    }
                }
            }
            None
        }
    }
}

/// 提权跑 `regsvr32 /s <dll>` 注册外壳扩展。
///
/// `ShellExecuteW` 会同步跑消息循环（GPUI 借用重入 → abort），调用方必须丢到后台执行器。
/// `runas` 会弹 UAC；用户取消时返回的错误码 ≤ 32。
#[cfg(windows)]
pub fn register(dll: &Path) -> Result<(), String> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    if !dll.is_file() {
        return Err(format!("找不到 DLL：{}", dll.display()));
    }
    let params = HSTRING::from(format!("/s \"{}\"", dll.display()));
    let verb = HSTRING::from("runas");
    let file = HSTRING::from("regsvr32.exe");
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_HIDE,
        )
    };
    let code = result.0 as isize;
    if code > 32 {
        Ok(())
    } else if code == 5 {
        Err("提权被拒绝（UAC 取消或权限不足）".into())
    } else {
        Err(format!("启动 regsvr32 失败（代码 {code}）"))
    }
}

#[cfg(not(windows))]
pub fn register(_: &Path) -> Result<(), String> {
    Err("仅 Windows 支持".into())
}

/// 无头探针：打印三个目标找到的 DLL 与注册状态。
///
/// `cargo test --release -p cubby-gpui --target x86_64-pc-windows-gnu \
///  --target-dir target thumb_fix_probe -- --ignored --nocapture`
#[cfg(test)]
mod tests {
    #[test]
    #[ignore]
    fn thumb_fix_probe() {
        for target in crate::thumb_fix::Target::ALL {
            let state = crate::thumb_fix::State::refresh(target);
            println!(
                "{} .{} clsid={:?} dll={:?} registered={}",
                target.label(),
                target.ext(),
                crate::thumb_fix::handler_clsid(target),
                state.dll,
                state.registered
            );
        }
    }
}
