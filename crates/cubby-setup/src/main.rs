//! Cubby 安装器：单文件 exe，GPUI 原生浅色界面，自己解压、建快捷方式、写卸载项。
//!
//! 界面：只让用户选「安装位置」+ 实时进度 + 完成页。
//! 配置目录不再问（用户 2026-11-24：安装界面去掉配置文件夹路径），固定用
//! `%APPDATA%\cubby-gpui`，写进 Cubby 原生指针文件 `%APPDATA%\cubby-gpui-location.txt`，
//! 软件启动时会读它，不需要用户第一次启动再选一次。
//!
//! 参数（沿用 Inno 约定）：
//!   /S            静默安装（不弹任何界面）
//!   /D=<目录>     指定安装目录，必须放在最后一个参数
//!   /CFG=<目录>   指定配置目录（静默安装用；界面上已不提供这个选项）
//!   --uninstall   卸载（安装目录里的 uninstall.exe 就是本程序的副本，带 /S 可静默）
#![cfg_attr(windows, windows_subsystem = "windows")]

mod input;

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use flate2::read::DeflateDecoder;
use gpui::{
    prelude::*, *, App, Application, Bounds, Context, FontWeight, PathPromptOptions, SharedString,
    TitlebarOptions, Window, WindowBounds, WindowOptions, px, rgb, size,
};
use input::TextInput;
use windows::core::{HSTRING, Interface, PCWSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE,
    REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_YESNO,
    MESSAGEBOX_STYLE,
};

const APP: &str = "Cubby";
const APP_DESC: &str = "Cubby 数字资产管理工具";
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Cubby";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const APP_VERSION: &str = include_str!(concat!(env!("OUT_DIR"), "/app_version.txt"));

/// build.rs 压进来的 payload（`Cubby.exe` / `Cubby.ico` / `README.md` / FFmpeg）。
const PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CONTENT_W: f32 = 676.0; // 窗口 720 - 左右各 22

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

fn msg(text: &str, title: &str, flags: MESSAGEBOX_STYLE) {
    let (t, c) = (wide(text), wide(title));
    unsafe {
        MessageBoxW(None, PCWSTR(t.as_ptr()), PCWSTR(c.as_ptr()), flags);
    }
}

fn ask(text: &str, title: &str) -> bool {
    let (t, c) = (wide(text), wide(title));
    unsafe {
        MessageBoxW(None, PCWSTR(t.as_ptr()), PCWSTR(c.as_ptr()), MB_YESNO | MB_ICONQUESTION) == IDYES
    }
}

fn fail(text: &str) -> ! {
    msg(text, &format!("{APP} 安装失败"), MB_ICONERROR);
    std::process::exit(1)
}

// ---------------------------------------------------------------------------
// 路径
// ---------------------------------------------------------------------------

fn default_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("Programs").join(APP)
}

fn default_config_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("cubby-gpui")
}

/// 与 cubby-gpui 的 `backend::location_file()` 同一个位置、同一个格式。
fn location_file() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("cubby-gpui-location.txt")
}

fn save_config_pointer(config: &Path, force: bool) -> Result<(), String> {
    // 指针文件已存在 = 这台机器以前装过（用户可能选过自定义配置目录）：
    // 界面上已经没有那个选项了，这里就别把人家原有的收藏/标签「搬」到默认目录。
    // 只有 `/CFG=` 显式指定（`force`）才覆盖。
    if !force {
        if let Ok(existing) = fs::read_to_string(location_file()) {
            let existing = existing.trim();
            if !existing.is_empty() && Path::new(existing).is_dir() {
                return Ok(());
            }
        }
    }
    fs::create_dir_all(config)
        .map_err(|e| format!("创建配置目录失败：\n{}\n\n{e}", config.display()))?;
    // 和 Cubby 的 `save_location()` 一样写用户选的原路径：canonicalize 会带上 `\\?\`，
    // 虽然能读，但用户在「设置 → 数据」里看到会觉得奇怪。
    let file = location_file();
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建配置指针所在目录失败：{e}"))?;
    }
    fs::write(&file, config.to_string_lossy().as_bytes())
        .map_err(|e| format!("保存配置目录位置失败：\n{}\n\n{e}", file.display()))
}

/// 配置目录不能放在安装目录里：卸载会把用户数据一起删掉。
fn within(child: &Path, parent: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        s.trim_end_matches('\\').to_string()
    };
    let (c, p) = (norm(child), norm(parent));
    c == p || c.starts_with(&(p + "\\"))
}

fn desktop_lnk() -> PathBuf {
    let base = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("Desktop").join(format!("{APP}.lnk"))
}

fn menu_lnk() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(r"Microsoft\Windows\Start Menu\Programs")
        .join(format!("{APP}.lnk"))
}

// ---------------------------------------------------------------------------
// payload
// ---------------------------------------------------------------------------

/// payload 头：`u32 文件数` + `u64 解压总字节`（进度条分母）。
fn payload_total() -> u64 {
    let mut decoder = DeflateDecoder::new(PAYLOAD);
    let mut count = [0u8; 4];
    let mut total = [0u8; 8];
    if decoder.read_exact(&mut count).is_ok() && decoder.read_exact(&mut total).is_ok() {
        u64::from_le_bytes(total)
    } else {
        0
    }
}

/// 流式解压，每写满 1MB 报一次进度（FFmpeg 单个 exe 就 160MB，按文件报会卡住）。
fn unpack(dir: &Path, tx: Option<&mpsc::Sender<Progress>>) -> std::io::Result<u64> {
    let mut decoder = DeflateDecoder::new(PAYLOAD);
    let mut head = [0u8; 4];
    decoder.read_exact(&mut head)?;
    let count = u32::from_le_bytes(head) as usize;
    let mut expected = [0u8; 8];
    decoder.read_exact(&mut expected)?;

    let mut total = 0u64;
    for _ in 0..count {
        let mut short = [0u8; 2];
        decoder.read_exact(&mut short)?;
        let mut name = vec![0u8; u16::from_le_bytes(short) as usize];
        decoder.read_exact(&mut name)?;
        let name = String::from_utf8_lossy(&name).into_owned();
        let mut size_bytes = [0u8; 8];
        decoder.read_exact(&mut size_bytes)?;
        let len = u64::from_le_bytes(size_bytes);

        let dest = dir.join(&name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::File::create(&dest)?;
        let mut copied = 0u64;
        let mut last_report = total;
        {
            let mut limited = (&mut decoder).take(len);
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = limited.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n])?;
                copied += n as u64;
                total += n as u64;
                if total - last_report >= 1024 * 1024 {
                    if let Some(tx) = tx {
                        let _ = tx.send(Progress::Written(total));
                    }
                    last_report = total;
                }
            }
        }
        if copied != len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("{name} 的数据不完整（{copied}/{len}）"),
            ));
        }
    }
    if let Some(tx) = tx {
        let _ = tx.send(Progress::Written(u64::from_le_bytes(expected)));
    }
    Ok(total)
}

// ---------------------------------------------------------------------------
// 快捷方式 / 卸载项
// ---------------------------------------------------------------------------

fn make_shortcut(lnk: &Path, exe: &Path, icon: &Path) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Ok(link) = CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER) {
            let _ = link.SetPath(&HSTRING::from(exe.to_string_lossy().into_owned()));
            if let Some(parent) = exe.parent() {
                let _ = link.SetWorkingDirectory(&HSTRING::from(parent.to_string_lossy().into_owned()));
            }
            let _ = link.SetIconLocation(&HSTRING::from(icon.to_string_lossy().into_owned()), 0);
            let _ = link.SetDescription(&HSTRING::from(APP_DESC));
            if let Ok(file) = link.cast::<IPersistFile>() {
                let _ = file.Save(&HSTRING::from(lnk.to_string_lossy().into_owned()), true);
            }
        }
        CoUninitialize();
    }
}

fn write_reg(dir: &Path, total: u64, uninstaller: &Path) {
    unsafe {
        let mut hkey = HKEY::default();
        let sub = wide(UNINSTALL_KEY);
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .is_err()
        {
            return;
        }
        let set = |name: &str, value: &str| {
            let (n, v) = (wide(name), wide(value));
            let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
            let _ = RegSetValueExW(hkey, PCWSTR(n.as_ptr()), None, REG_SZ, Some(bytes));
        };
        set("DisplayName", APP);
        set("DisplayVersion", VERSION);
        set("Publisher", APP);
        set("DisplayIcon", &format!(r"{}\Cubby.ico", dir.display()));
        set("InstallLocation", &dir.to_string_lossy());
        set("UninstallString", &format!(r#""{}" --uninstall"#, uninstaller.display()));
        set("QuietUninstallString", &format!(r#""{}" --uninstall /S"#, uninstaller.display()));
        let n = wide("NoModify");
        let one: u32 = 1;
        let _ = RegSetValueExW(
            hkey,
            PCWSTR(n.as_ptr()),
            None,
            REG_DWORD,
            Some(std::slice::from_raw_parts(&one as *const u32 as *const u8, 4)),
        );
        let n = wide("EstimatedSize");
        let kb = (total / 1024) as u32;
        let _ = RegSetValueExW(
            hkey,
            PCWSTR(n.as_ptr()),
            None,
            REG_DWORD,
            Some(std::slice::from_raw_parts(&kb as *const u32 as *const u8, 4)),
        );
        let _ = RegCloseKey(hkey);
    }
}

fn drop_reg() {
    unsafe {
        let sub = wide(UNINSTALL_KEY);
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(sub.as_ptr()));
    }
}

// ---------------------------------------------------------------------------
// 安装 / 卸载
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Choose,
    Installing,
    Done,
    Failed,
}

enum Progress {
    Written(u64),
    Done(Result<u64, String>),
}

fn install(dir: &Path, config: &Path, force_config: bool, tx: Option<&mpsc::Sender<Progress>>) -> Result<u64, String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("创建安装目录失败：\n{}\n\n{e}", dir.display()))?;
    let total = unpack(dir, tx).map_err(|e| {
        format!(
            "写入失败：\n{}\n\n{e}\n\n如果是「拒绝访问」，先关掉正在运行的 {APP} 再装一次。",
            dir.display()
        )
    })?;

    let exe = dir.join("Cubby.exe");
    let icon = dir.join("Cubby.ico");
    let uninstaller = dir.join("uninstall.exe");
    if let Ok(me) = std::env::current_exe() {
        let _ = fs::copy(me, &uninstaller);
    }
    make_shortcut(&desktop_lnk(), &exe, &icon);
    make_shortcut(&menu_lnk(), &exe, &icon);
    write_reg(dir, total, &uninstaller);
    save_config_pointer(config, force_config)?;
    Ok(total)
}

fn uninstall(silent: bool) {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(default_dir);

    if !silent
        && !ask(
            &format!("确定要卸载 {APP} 吗？\n\n会删除安装目录、桌面和开始菜单的快捷方式。\n{}\n配置文件夹不会删除。", dir.display()),
            &format!("卸载 {APP}"),
        )
    {
        return;
    }

    let _ = fs::remove_file(desktop_lnk());
    let _ = fs::remove_file(menu_lnk());
    drop_reg();

    // 自己就在要删的目录里：交给系统命令等两秒再 rmdir（本进程那时已经退出）。
    // 必须用 `raw_arg` 原样拼命令行：走 `args()` 的话 Rust 会给含空格的那整段
    // 加引号，`/C` 看到首字符是引号会剥一层，里面路径的引号就错位。
    let script = format!(
        "/C ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"",
        dir.display()
    );
    let _ = Command::new("cmd")
        .raw_arg(script)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    if !silent {
        msg(&format!("{APP} 已卸载。配置文件夹已保留。"), &format!("卸载 {APP}"), MB_ICONINFORMATION);
    }
}

// ---------------------------------------------------------------------------
// GPUI 安装界面（Windows 原生浅色）
// ---------------------------------------------------------------------------

struct Setup {
    install: Entity<TextInput>,
    /// 配置目录不再让用户改：固定 `%APPDATA%\cubby-gpui`（`/CFG=` 静默安装时可覆盖）。
    config: PathBuf,
    stage: Stage,
    written: u64,
    expected: u64,
    status: String,
    status_bad: bool,
    rx: Option<mpsc::Receiver<Progress>>,
    /// 订阅必须挂在实体上，否则输入框的事件订阅当场掉。
    _subs: Vec<gpui::Subscription>,
}

impl Setup {
    fn new(cx: &mut Context<Self>, initial_dir: PathBuf, config: PathBuf) -> Self {
        let install = cx.new(|cx| {
            let mut i = TextInput::new("安装目录", cx);
            i.dark = false;
            i.height = 32.0;
            i.font_size = 13.0;
            i.set(initial_dir.to_string_lossy().into_owned(), cx);
            i
        });
        let subs = vec![
            cx.subscribe(&install, |this, _, _: &input::Submitted, cx| this.begin(cx)),
            cx.observe(&install, |_, _, cx| cx.notify()),
        ];
        let this = Setup {
            install,
            config,
            stage: Stage::Choose,
            written: 0,
            expected: payload_total(),
            status: String::new(),
            status_bad: false,
            rx: None,
            _subs: subs,
        };
        // 和 Cubby 主程序同一个 4ms 主泵思路：try_recv 只花几微秒，
        // 没消息就不重绘；解压线程把进度塞进 channel，这里读出来更新百分比。
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(16)).await;
            if this.update(cx, |s, cx| s.pump(cx)).is_err() {
                break;
            }
        })
        .detach();
        this
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        let Some(rx) = self.rx.as_ref() else { return };
        let mut changed = false;
        while let Ok(event) = rx.try_recv() {
            changed = true;
            match event {
                Progress::Written(n) => {
                    self.written = n;
                    self.status = format!(
                        "正在写入文件… {:.0} / {:.0} MB",
                        n as f64 / 1048576.0,
                        self.expected as f64 / 1048576.0
                    );
                }
                Progress::Done(Ok(bytes)) => {
                    self.written = self.expected.max(bytes);
                    self.stage = Stage::Done;
                    self.status = format!("安装完成，共 {:.0} MB", bytes as f64 / 1048576.0);
                    self.status_bad = false;
                }
                Progress::Done(Err(e)) => {
                    self.stage = Stage::Failed;
                    self.status = e;
                    self.status_bad = true;
                }
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn browse(&mut self, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择安装目录".into()),
        });
        // GPUI 自己的异步文件夹对话框：同步 Shell API 会重入消息循环、把 RefCell 借爆。
        let target = self.install.downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(paths))) = prompt.await else { return };
            let Some(path) = paths.first() else { return };
            let text = path.to_string_lossy().into_owned();
            target.update(cx, |input, cx| input.set(text, cx)).ok();
        })
        .detach();
    }

    fn begin(&mut self, cx: &mut Context<Self>) {
        if self.stage != Stage::Choose {
            return;
        }
        let dir = PathBuf::from(self.install.read(cx).content.to_string());
        let config = self.config.clone();
        if dir.as_os_str().is_empty() {
            self.status = "安装目录不能为空".into();
            self.status_bad = true;
            cx.notify();
            return;
        }
        if within(&config, &dir) {
            self.status = "配置文件夹不能放在安装目录里面，卸载时会把数据一起删掉".into();
            self.status_bad = true;
            cx.notify();
            return;
        }
        self.stage = Stage::Installing;
        self.written = 0;
        self.status = "正在准备文件…".into();
        self.status_bad = false;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let result = install(&dir, &config, false, Some(&tx));
            let _ = tx.send(Progress::Done(result));
        });
        cx.notify();
    }

    fn button(id: &'static str, label: impl Into<SharedString>, primary: bool) -> gpui::Stateful<Div> {
        let bg = if primary { 0x1f6feb } else { 0xffffff };
        let fg = if primary { 0xffffff } else { 0x222529 };
        div()
            .id(id)
            .h(px(34.))
            .px(px(18.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(7.))
            .bg(rgb(bg))
            .border_1()
            .border_color(if primary { rgb(bg) } else { rgb(0xdfe3e8) })
            .text_color(rgb(fg))
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| {
                s.bg(if primary { rgb(0x1a5fd0) } else { rgb(0xf2f3f5) })
            })
            .child(label.into())
    }

    fn path_card(&self, title: &str, hint: &str, input: Entity<TextInput>, cx: &mut Context<Self>) -> Div {
        div()
            .w_full()
            .p(px(16.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .bg(rgb(0xffffff))
            .rounded(px(10.))
            .border_1()
            .border_color(rgb(0xe2e4e7))
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0x222529))
                    .child(title.to_string()),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().w(px(CONTENT_W - 32. - 82. - 8.)).child(input))
                    .child(
                        Self::button("browse-install", "浏览…", false)
                            .on_click(cx.listener(|this, _, _, cx| this.browse(cx))),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(0x6e7379))
                    .child(hint.to_string()),
            )
    }
}

impl Render for Setup {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let installing = self.stage == Stage::Installing;
        let done = self.stage == Stage::Done;
        let failed = self.stage == Stage::Failed;
        let pct = if self.expected > 0 {
            (self.written as f32 / self.expected as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };

        div()
            .size_full()
            .bg(rgb(0xf2f3f5))
            .flex()
            .flex_col()
            .gap(px(14.))
            .p(px(22.))
            // 标题区
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        div()
                            .w(px(44.))
                            .h(px(44.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(11.))
                            .bg(rgb(0x1f6feb))
                            .text_color(rgb(0xffffff))
                            .text_size(px(25.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("C"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .text_size(px(17.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0x222529))
                                    .child(format!("安装 {APP} v{APP_VERSION}")),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(0x6e7379))
                                    .child(format!("{APP_DESC} · 内置 FFmpeg，开箱可用")),
                            ),
                    ),
            )
            // 安装位置（配置文件夹不再让用户选：固定 `%APPDATA%\cubby-gpui`）
            .child(self.path_card(
                "安装位置",
                "Cubby.exe、FFmpeg 和卸载程序会放在这里。",
                self.install.clone(),
                cx,
            ))
            // 状态 / 进度
            .child(
                div()
                    .w_full()
                    .min_h(px(52.))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(if self.status_bad { rgb(0xb32a22) } else { rgb(0x6e7379) })
                            .child(if self.status.is_empty() {
                                if installing { "正在安装…".to_string() } else { "确认路径后点「开始安装」。".to_string() }
                            } else {
                                self.status.clone()
                            }),
                    )
                    .child(
                        div()
                            .w(px(CONTENT_W))
                            .h(px(8.))
                            .rounded(px(4.))
                            .bg(rgb(0xe6e8eb))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(px(CONTENT_W * pct))
                                    .rounded(px(4.))
                                    .bg(if self.status_bad { rgb(0xb32a22) } else { rgb(0x1f6feb) }),
                            ),
                    ),
            )
            // 底部按钮
            .child(
                div()
                    .w_full()
                    .mt_auto()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        Self::button("btn-close", if done || failed { "关闭" } else { "取消" }, false)
                            .on_click(cx.listener(|_, _, _, cx| cx.quit())),
                    )
                    .child(
                        if done {
                            Self::button("btn-launch", "启动 Cubby", true).on_click(cx.listener(|this, _, _, cx| {
                                let dir = this.install.read(cx).content.to_string();
                                let exe = PathBuf::from(dir).join("Cubby.exe");
                                let _ = Command::new(&exe).current_dir(exe.parent().unwrap_or(Path::new("."))).spawn();
                                cx.quit();
                            }))
                        } else {
                            Self::button("btn-install", "开始安装", true)
                                .on_click(cx.listener(|this, _, _, cx| this.begin(cx)))
                        },
                    ),
            )
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // /D= 必须最后，且值里可能有空格 —— 从中截断原样取。
    let dir_arg = args.iter().rev().find_map(|a| {
        a.strip_prefix("/D=")
            .or_else(|| a.strip_prefix("/d="))
            .map(|s| s.trim().trim_matches('"').to_string())
    });
    let config_arg = args.iter().find_map(|a| {
        a.strip_prefix("/CFG=")
            .or_else(|| a.strip_prefix("/cfg="))
            .map(|s| s.trim().trim_matches('"').to_string())
    });
    let silent = args.iter().any(|a| a.eq_ignore_ascii_case("/s"));

    // 卸载的两个入口：显式参数，或者「我自己就叫 uninstall.exe」——
    // 后者是兜底，注册表里那条命令行万一被改坏也能正常卸载。
    let me = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();
    if args.iter().any(|a| a == "--uninstall" || a == "/uninstall") || me == "uninstall.exe" {
        uninstall(silent);
        return;
    }

    let dir = dir_arg.map(PathBuf::from).unwrap_or_else(default_dir);
    // 先记下「用户是否显式给了 /CFG=」，再把这个 Option move 进 PathBuf。
    let config_explicit = config_arg.is_some();
    let config = config_arg.map(PathBuf::from).unwrap_or_else(default_config_dir);

    if silent {
        if within(&config, &dir) {
            fail("配置文件夹不能放在安装目录里面");
        }
        if let Err(e) = install(&dir, &config, config_explicit, None) {
            fail(&e);
        }
        return;
    }

    Application::new().run(|cx: &mut App| {
        input::bind(cx);
        let bounds = Bounds::centered(None, size(px(720.), px(340.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(format!("安装 {APP} v{APP_VERSION}").into()),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                window_min_size: Some(size(px(720.), px(340.))),
                ..Default::default()
            },
            move |window, cx| {
                let (initial_dir, initial_config) = (dir.clone(), config.clone());
                let setup = cx.new(move |cx| Setup::new(cx, initial_dir, initial_config));
                let weak = setup.downgrade();
                // 安装到一半关窗会让后台线程写到一半的文件留在磁盘上，拦一下。
                window.on_window_should_close(cx, move |_, cx| {
                    if let Some(setup) = weak.upgrade() {
                        if setup.read(cx).stage == Stage::Installing {
                            msg("正在安装文件，请等进度条走完。", "Cubby 安装", MB_ICONINFORMATION);
                            return false;
                        }
                    }
                    true
                });
                setup
            },
        )
        .expect("创建安装窗口失败");
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
}

#[allow(dead_code)]
fn _unused(a: OsString) -> OsString {
    a
}
