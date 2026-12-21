//! 浏览器扩展（`browser-extension/`）的分发与安装引导。
//!
//! 设计要点：
//!
//! * 扩展**不是**编进 exe 的（几十 KB 的 JS/图标，没必要塞进二进制）。
//!   随安装包分发成 `<程序目录>\browser-extension\`，运行时从这里拷到
//!   `%USERPROFILE%\.cubby\browser-extension` —— 一个固定、不随安装位置
//!   变化的路径，用户在浏览器里「加载解压缩的扩展」只需要选这一个目录。
//! * 浏览器没法被静默安装扩展（Chrome/Edge 只允许商店或策略强制安装，
//!   策略版又要管理员权限），所以本模块能做的最有用的事是：
//!   ①把扩展准备好到固定目录 ②打开对应浏览器的扩展管理页
//!   ③把目录路径复制到剪贴板，方便用户粘贴。
//! * Edge / Chrome 的扩展页会记住上一次「加载解压缩的扩展」的目录，
//!   所以第二次换版本时只要重新拷贝文件即可，不用再选目录。

use std::path::{Path, PathBuf};

/// 扩展在用户目录里的固定位置：`<USERPROFILE>\.cubby\browser-extension`。
pub fn install_dir() -> Option<PathBuf> {
    let profile = user_profile()?;
    Some(profile.join(".cubby").join("browser-extension"))
}

/// 用户主目录。`USERPROFILE` 是 Windows 上一贯的写法，比 `HOME` 可靠
/// （Git Bash / MSYS 会把 `HOME` 指到别处）。
pub fn user_profile() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(PathBuf::from).filter(|path| !path.as_os_str().is_empty())
}

/// 扩展的「源」目录：优先用 exe 旁边的 `browser-extension`。
///
/// 开发时 exe 在 `target\debug\`，扩展在仓库根 —— 那就退回仓库里的相对位置。
pub fn source_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if let Some(parent) = exe.parent() {
        let beside = parent.join("browser-extension");
        if beside.join("manifest.json").is_file() {
            return Some(beside);
        }
        // 安装版是 `<Program Files>\Cubby\cubby-gpui.exe`。
        let parent_of_parent = parent.parent().map(|root| root.join("browser-extension"));
        if let Some(candidate) = parent_of_parent {
            if candidate.join("manifest.json").is_file() {
                return Some(candidate);
            }
        }
    }
    // 开发态：当前工作目录往上找 `browser-extension`。
    let mut dir = std::env::current_dir().ok()?;
    for _ in 0..4 {
        let candidate = dir.join("browser-extension");
        if candidate.join("manifest.json").is_file() {
            return Some(candidate);
        }
        dir = dir.parent()?.to_path_buf();
    }
    None
}

/// 拷贝整个目录（覆盖同名文件，不删目标里的多余文件 —— 浏览器加载的是
/// 一个目录，多余的旧文件留着也不影响）。
fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<usize> {
    std::fs::create_dir_all(dst)?;
    let mut copied = 0usize;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let target = dst.join(&name);
        if path.is_dir() {
            copied += copy_dir(&path, &target)?;
        } else {
            std::fs::copy(&path, &target)?;
            copied += 1;
        }
    }
    Ok(copied)
}

/// 把扩展复制到固定安装目录。
///
/// 返回 `(目标目录, 复制的文件数)`。目录相同（源码就在目标位置）时直接算成功。
pub fn deploy() -> Result<(PathBuf, usize), String> {
    let source = source_dir().ok_or_else(|| {
        "找不到扩展源目录（期望在程序目录下的 browser-extension 文件夹）".to_string()
    })?;
    let target = install_dir().ok_or_else(|| "找不到用户目录（USERPROFILE 没设置）".to_string())?;
    if source == target {
        return Ok((target, 0));
    }
    let copied = copy_dir(&source, &target).map_err(|error| format!("复制扩展失败：{error}"))?;
    Ok((target, copied))
}

/// 扩展是否已经部署到固定目录（判据：`manifest.json` 在）。
pub fn deployed() -> Option<PathBuf> {
    let dir = install_dir()?;
    dir.join("manifest.json").is_file().then_some(dir)
}

/// 本机装了哪些浏览器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Browser {
    Edge,
    Chrome,
    Firefox,
    Safari,
}

impl Browser {
    pub fn label(self) -> &'static str {
        match self {
            Browser::Edge => "Edge",
            Browser::Chrome => "Chrome",
            Browser::Firefox => "Firefox",
            Browser::Safari => "Safari",
        }
    }

    /// 打开扩展管理页的地址。
    pub fn extensions_url(self) -> &'static str {
        match self {
            Browser::Edge => "edge://extensions",
            Browser::Chrome => "chrome://extensions",
            Browser::Firefox => "about:addons",
            Browser::Safari => "safari://extensions",
        }
    }

    /// 扩展管理页该用哪个程序打开。
    ///
    /// Edge / Chrome：`msedge.exe` / `chrome.exe` 直接带 URL 参数打开。
    /// Firefox：`about:addons` 不能通过命令行打开，只能开 Firefox 再让用户手动进。
    /// Safari：没有扩展管理页 URL，只能开 Safari 的「设置 → 扩展」。
    pub fn launch_target(self) -> Option<(PathBuf, String)> {
        match self {
            Browser::Edge => edge_exe().map(|exe| (exe, self.extensions_url().to_owned())),
            Browser::Chrome => chrome_exe().map(|exe| (exe, "chrome://extensions".to_string())),
            Browser::Firefox => firefox_exe().map(|exe| (exe, "about:addons".to_string())),
            Browser::Safari => None,
        }
    }
}

/// 在常见安装位置找浏览器的可执行文件。
fn find_exe(names: &[&str], roots: &[&str]) -> Option<PathBuf> {
    for root in roots {
        for name in names {
            let candidate = Path::new(root).join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn edge_exe() -> Option<PathBuf> {
    find_exe(
        &["Microsoft\\Edge\\Application\\msedge.exe"],
        &[
            "C:\\Program Files (x86)",
            "C:\\Program Files",
            "C:\\Users\\Public",
            "%LOCALAPPDATA%\\Microsoft",
        ],
    )
    .or_else(|| {
        std::env::var_os("LOCALAPPDATA").map(|local| {
            PathBuf::from(local).join("Microsoft\\Edge\\Application\\msedge.exe")
        })
    })
    .filter(|path| path.is_file())
}

fn chrome_exe() -> Option<PathBuf> {
    find_exe(
        &["Google\\Chrome\\Application\\chrome.exe"],
        &["C:\\Program Files", "C:\\Program Files (x86)", "C:\\Users\\Public"],
    )
    .or_else(|| {
        std::env::var_os("LOCALAPPDATA").map(|local| {
            PathBuf::from(local).join("Google\\Chrome\\Application\\chrome.exe")
        })
    })
    .filter(|path| path.is_file())
}

fn firefox_exe() -> Option<PathBuf> {
    find_exe(
        &["Mozilla Firefox\\firefox.exe"],
        &["C:\\Program Files", "C:\\Program Files (x86)"],
    )
    .or_else(|| {
        std::env::var_os("LOCALAPPDATA").map(|local| {
            PathBuf::from(local).join("Mozilla\\Firefox\\firefox.exe")
        })
    })
    .filter(|path| path.is_file())
}

/// 扫一遍本机装了哪些浏览器。
pub fn detect_browsers() -> Vec<Browser> {
    let mut list = Vec::new();
    if edge_exe().is_some() {
        list.push(Browser::Edge);
    }
    if chrome_exe().is_some() {
        list.push(Browser::Chrome);
    }
    if firefox_exe().is_some() {
        list.push(Browser::Firefox);
    }
    // Safari：Windows 上没有，只在 macOS 才有。这里不做平台判断，
    // 让「Safari」这一项在设置页始终可见（引导文案会说明 macOS 步骤）。
    list.push(Browser::Safari);
    list
}

// Edge Add-ons uses the CRX ID, not the Partner Center product GUID.
pub const EDGE_ADDON_URL: &str =
    "https://microsoftedge.microsoft.com/addons/detail/kkadjkjhodahlpoadaenefkmafooabdb";

pub fn open_edge_store() -> Result<(), String> {
    let exe = edge_exe().ok_or_else(|| "未找到 Microsoft Edge".to_string())?;
    std::process::Command::new(exe)
        .arg(EDGE_ADDON_URL)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Microsoft Edge · {e}"))
}

/// 打开某个浏览器的扩展管理页。
pub fn open_extensions_page(browser: Browser) -> Result<(), String> {
    match browser.launch_target() {
        Some((exe, url)) => {
            std::process::Command::new(&exe).arg(&url).spawn().map(|_| ()).map_err(|error| {
                format!("无法启动 {}：{error}", browser.label())
            })
        }
        None => {
            // Safari 没有可直达的扩展页 URI：退一步打开浏览器本体，
            // 引导文案里会写清「设置 → 扩展」。
            let exe = match browser {
                Browser::Safari => safari_exe(),
                _ => None,
            };
            match exe {
                Some(exe) => std::process::Command::new(exe)
                    .spawn()
                    .map(|_| ())
                    .map_err(|error| format!("无法启动 {}：{error}", browser.label())),
                None => Err(format!("没找到 {} 的安装路径", browser.label())),
            }
        }
    }
}

fn safari_exe() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let candidate = PathBuf::from("/Applications/Safari.app/Contents/MacOS/Safari");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_dir_is_under_user_profile() {
        let dir = install_dir();
        if let Some(dir) = dir {
            assert!(dir.to_string_lossy().contains(".cubby"), "{dir:?}");
            assert!(dir.to_string_lossy().contains("browser-extension"), "{dir:?}");
        }
    }

    #[test]
    fn detect_browsers_always_lists_safari_and_has_no_duplicates() {
        let list = detect_browsers();
        assert!(list.contains(&Browser::Safari));
        let mut sorted = list.clone();
        sorted.dedup();
        assert_eq!(sorted.len(), list.len());
    }

    #[test]
    fn extension_urls_are_correct() {
        let id = EDGE_ADDON_URL.strip_prefix("https://microsoftedge.microsoft.com/addons/detail/").unwrap();
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|c| (b'a'..=b'p').contains(&c)));
        assert_eq!(Browser::Edge.extensions_url(), "edge://extensions");
        assert_eq!(Browser::Chrome.extensions_url(), "chrome://extensions");
        assert_eq!(Browser::Firefox.extensions_url(), "about:addons");
    }

    #[test]
    fn copy_dir_copies_nested_files_and_overwrites() {
        let root = std::env::temp_dir().join("cubby-extension-copy-test");
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(src.join("icons")).unwrap();
        std::fs::write(src.join("manifest.json"), b"{\"name\":\"x\"}").unwrap();
        std::fs::write(src.join("icons").join("icon16.png"), b"png").unwrap();
        let copied = copy_dir(&src, &dst).unwrap();
        assert_eq!(copied, 2);
        assert!(dst.join("manifest.json").is_file());
        assert!(dst.join("icons").join("icon16.png").is_file());
        // 覆盖同名文件
        std::fs::write(src.join("manifest.json"), b"{\"name\":\"y\"}").unwrap();
        copy_dir(&src, &dst).unwrap();
        assert_eq!(std::fs::read(dst.join("manifest.json")).unwrap(), b"{\"name\":\"y\"}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deploy_copies_extension_to_install_dir() {
        // 源码目录存在时才测（发布包里扩展就在程序旁边）
        let Some(source) = source_dir() else { return };
        assert!(source.join("manifest.json").is_file(), "{source:?}");
        let target = install_dir().expect("install dir");
        // 部署到真实安装目录：跑完删掉，避免污染用户机器
        let existed = target.exists();
        let result = deploy();
        let (dir, copied) = result.expect("deploy should succeed");
        assert_eq!(dir, target);
        assert!(copied > 0 || !existed, "应该复制了文件或目录已存在");
        assert!(target.join("manifest.json").is_file(), "manifest 应该被复制过去");
        assert!(target.join("icons").is_dir(), "icons 子目录应该被复制过去");
        let _ = std::fs::remove_dir_all(&target);
    }
}
