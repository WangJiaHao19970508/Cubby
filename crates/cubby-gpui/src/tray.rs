//! Windows 系统托盘图标（任务栏右下角通知区域）与「关闭后常驻后台」支持。
//!
//! 设计要点：
//! - 托盘跑在独立工作线程的隐藏消息窗口（`HWND_MESSAGE`）上，拥有独立的 Win32
//!   消息循环。`TrackPopupMenu` 的模态循环只阻塞这条线程，绝不会重入或卡死 GPUI 界面线程。
//! - 托盘点击 / 菜单选择通过 `mpsc` 发给界面线程（`Root` 的 16ms 定时泵消费），
//!   主窗口隐藏期间事件照样即时响应。
//! - 监听 `TaskbarCreated`：资源管理器（explorer.exe）重启后自动把图标补回通知区。

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{
    ExtractIconExW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::HICON;

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Msg {
    hwnd: isize,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: Point,
    private: u32,
}

#[repr(C)]
struct WndClass {
    style: u32,
    proc: usize,
    cls_extra: i32,
    wnd_extra: i32,
    instance: isize,
    icon: isize,
    cursor: isize,
    background: isize,
    menu: *const u16,
    class: *const u16,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn GetCurrentThreadId() -> u32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(class: *const WndClass) -> u16;
    fn CreateWindowExW(ex: u32, class: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: isize, menu: isize, instance: isize, param: *const core::ffi::c_void) -> isize;
    fn DefWindowProcW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize;
    fn DestroyWindow(hwnd: isize) -> i32;
    fn PostMessageW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> i32;
    fn PeekMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn MsgWaitForMultipleObjectsEx(count: u32, handles: *const isize, ms: u32, wake_mask: u32, flags: u32) -> u32;
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn CreatePopupMenu() -> isize;
    fn AppendMenuW(menu: isize, flags: u32, id: usize, text: *const u16) -> i32;
    fn SetMenuDefaultItem(menu: isize, id: u32, by_pos: i32) -> i32;
    fn TrackPopupMenu(menu: isize, flags: u32, x: i32, y: i32, reserved: i32, hwnd: isize, rect: *const core::ffi::c_void) -> i32;
    fn DestroyMenu(menu: isize) -> i32;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn LoadIconW(instance: isize, name: *const u16) -> isize;
    fn DestroyIcon(icon: isize) -> i32;
}

const WM_TRAYICON: u32 = 0x8000 + 42; // WM_APP + 42
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_CONTEXTMENU: u32 = 0x007B;
const NIN_SELECT: u32 = 0x0400;

const MENU_SHOW: usize = 1001;
const MENU_SETTINGS: usize = 1002;
const MENU_QUIT: usize = 1003;

const HWND_MESSAGE: isize = -3;
const QS_ALLINPUT: u32 = 0x04FF;
const PM_REMOVE: u32 = 0x0001;

static WANT_ICON: AtomicBool = AtomicBool::new(true);
static ICON_ADDED: AtomicBool = AtomicBool::new(false);
static TRAY_ICON: AtomicIsize = AtomicIsize::new(0);
static ICON_OWNED: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static EVENT_SINK: OnceLock<Mutex<Option<mpsc::Sender<TrayEvent>>>> = OnceLock::new();

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn send_event(event: TrayEvent) {
    let slot = EVENT_SINK.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = slot.lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(event);
        }
    }
}

fn load_app_icon() -> isize {
    if let Ok(exe) = std::env::current_exe() {
        let path = wide(&exe.to_string_lossy());
        let mut large = HICON::default();
        let mut small = HICON::default();
        unsafe {
            ExtractIconExW(
                PCWSTR(path.as_ptr()),
                0,
                Some(&mut large as *mut HICON),
                Some(&mut small as *mut HICON),
                1,
            );
            if !large.0.is_null() {
                let _ = DestroyIcon(large.0 as isize);
            }
        }
        if !small.0.is_null() {
            ICON_OWNED.store(true, Ordering::SeqCst);
            return small.0 as isize;
        }
    }
    // 兜底系统应用图标（共享句柄，不可 DestroyIcon）。
    unsafe { LoadIconW(0, 32512usize as *const u16) } // IDI_APPLICATION
}

fn notify_data(hwnd: isize, icon: isize, with_tip: bool) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW::default();
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = HWND(hwnd as *mut core::ffi::c_void);
    data.uID = 1;
    data.uCallbackMessage = WM_TRAYICON;
    data.hIcon = HICON(icon as *mut core::ffi::c_void);
    if with_tip {
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        let tip = "Cubby";
        for (index, unit) in tip.encode_utf16().take(127).enumerate() {
            data.szTip[index] = unit;
        }
    }
    data
}

fn add_icon(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let icon = TRAY_ICON.load(Ordering::SeqCst);
    let data = notify_data(hwnd, icon, true);
    let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &data).as_bool() };
    if ok {
        ICON_ADDED.store(true, Ordering::SeqCst);
    }
}

fn remove_icon(hwnd: isize) {
    if ICON_ADDED.swap(false, Ordering::SeqCst) && hwnd != 0 {
        let data = notify_data(hwnd, 0, false);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        }
    }
}

fn show_popup_menu(hwnd: isize) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu == 0 {
            return;
        }
        let show = wide("显示主窗口");
        let settings = wide("偏好设置");
        let quit = wide("退出 Cubby");
        AppendMenuW(menu, 0 /* MF_STRING */, MENU_SHOW, show.as_ptr());
        AppendMenuW(menu, 0, MENU_SETTINGS, settings.as_ptr());
        AppendMenuW(menu, 0x800 /* MF_SEPARATOR */, 0, std::ptr::null());
        AppendMenuW(menu, 0, MENU_QUIT, quit.as_ptr());
        SetMenuDefaultItem(menu, MENU_SHOW as u32, 0);

        let mut pt = Point::default();
        GetCursorPos(&mut pt);
        // Windows 文档要求：任务栏通知右键菜单前先把前台切到消息窗口，
        // 否则用户点击菜单外部时菜单不会自动消失。
        SetForegroundWindow(hwnd);
        // TPM_LEFTALIGN(0) | TPM_BOTTOMALIGN(8) | TPM_RIGHTBUTTON(2) | TPM_RETURNCMD(256) | TPM_NONOTIFY(128)
        let chosen = TrackPopupMenu(menu, 8 | 2 | 256 | 128, pt.x, pt.y, 0, hwnd, std::ptr::null());
        PostMessageW(hwnd, 0 /* WM_NULL */, 0, 0);
        DestroyMenu(menu);
        match chosen as usize {
            MENU_SHOW => send_event(TrayEvent::Show),
            MENU_SETTINGS => send_event(TrayEvent::Settings),
            MENU_QUIT => send_event(TrayEvent::Quit),
            _ => {}
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize {
    if msg == WM_TRAYICON {
        let mouse = (lp as u32) & 0xFFFF;
        match mouse {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT => send_event(TrayEvent::Show),
            WM_RBUTTONUP | WM_CONTEXTMENU => show_popup_menu(hwnd),
            _ => {}
        }
        return 0;
    }
    let taskbar = TASKBAR_CREATED.load(Ordering::SeqCst);
    if taskbar != 0 && msg == taskbar {
        // Explorer 重启后会丢掉通知区图标；按用户期望的开关状态重新挂上。
        if WANT_ICON.load(Ordering::SeqCst) {
            ICON_ADDED.store(false, Ordering::SeqCst);
            add_icon(hwnd);
        }
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    Show,
    Settings,
    Quit,
}

enum TrayCmd {
    SetVisible(bool),
    Stop,
}

pub struct TrayHandle {
    cmd_tx: mpsc::Sender<TrayCmd>,
    event_rx: mpsc::Receiver<TrayEvent>,
    thread_id: Arc<AtomicU32>,
    join: Option<JoinHandle<()>>,
}

impl TrayHandle {
    /// 启动托盘工作线程。同一进程只应有一个实例（由 `Root` 保证）。
    pub fn spawn() -> Option<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<TrayCmd>();
        let (event_tx, event_rx) = mpsc::channel::<TrayEvent>();
        let slot = EVENT_SINK.get_or_init(|| Mutex::new(None));
        // 用户反复开关「系统托盘图标」时会重建线程，这里必须每次都覆盖为当前发送端。
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(event_tx);
        }
        let thread_id = Arc::new(AtomicU32::new(0));
        let tid_slot = thread_id.clone();
        let join = std::thread::Builder::new()
            .name("cubby-tray".into())
            .spawn(move || run_tray_thread(cmd_rx, tid_slot))
            .ok()?;
        Some(Self { cmd_tx, event_rx, thread_id, join: Some(join) })
    }

    pub fn set_visible(&self, visible: bool) {
        let _ = self.cmd_tx.send(TrayCmd::SetVisible(visible));
        wake_thread(&self.thread_id);
    }

    pub fn poll(&self) -> Vec<TrayEvent> {
        self.event_rx.try_iter().collect()
    }

    pub fn shutdown(mut self) {
        self.stop_thread();
    }

    fn stop_thread(&mut self) {
        let _ = self.cmd_tx.send(TrayCmd::Stop);
        wake_thread(&self.thread_id);
        if let Some(join) = self.join.take() {
            // 正常几毫秒内退出；留 500ms 上限，超时不卡界面，直接放弃等待。
            let deadline = Instant::now() + Duration::from_millis(500);
            while !join.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if join.is_finished() {
                let _ = join.join();
            }
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.stop_thread();
    }
}

fn wake_thread(thread_id: &AtomicU32) {
    let tid = thread_id.load(Ordering::SeqCst);
    if tid != 0 {
        // 向线程投递一条空消息，把 MsgWaitForMultipleObjectsEx 叫醒去读命令队列。
        unsafe {
            PostThreadMessageW(tid, 0x8000 + 43 /* WM_APP + 43 */, 0, 0);
        }
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn PostThreadMessageW(thread_id: u32, msg: u32, wp: usize, lp: isize) -> i32;
}

fn run_tray_thread(cmd_rx: mpsc::Receiver<TrayCmd>, thread_id: Arc<AtomicU32>) {
    thread_id.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    let class_name = wide("CubbyTrayMessageWindow");
    let title = wide("CubbyTray");
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let class = WndClass {
            style: 0,
            proc: tray_wnd_proc as *const () as usize,
            cls_extra: 0,
            wnd_extra: 0,
            instance: module,
            icon: 0,
            cursor: 0,
            background: 0,
            menu: std::ptr::null(),
            class: class_name.as_ptr(),
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            0,
            module,
            std::ptr::null(),
        );
        if hwnd == 0 {
            return;
        }
        TRAY_ICON.store(load_app_icon(), Ordering::SeqCst);
        let tb_name = wide("TaskbarCreated");
        TASKBAR_CREATED.store(RegisterWindowMessageW(tb_name.as_ptr()), Ordering::SeqCst);
        // 默认开启：线程一起来就把托盘图标挂上（与 settings.tray_icon 默认值一致）。
        if WANT_ICON.load(Ordering::SeqCst) {
            add_icon(hwnd);
        }

        let mut stop = false;
        while !stop {
            loop {
                match cmd_rx.try_recv() {
                    Ok(TrayCmd::SetVisible(true)) => {
                        WANT_ICON.store(true, Ordering::SeqCst);
                        add_icon(hwnd);
                    }
                    Ok(TrayCmd::SetVisible(false)) => {
                        WANT_ICON.store(false, Ordering::SeqCst);
                        remove_icon(hwnd);
                    }
                    Ok(TrayCmd::Stop) | Err(mpsc::TryRecvError::Disconnected) => {
                        stop = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            if stop {
                break;
            }
            MsgWaitForMultipleObjectsEx(0, std::ptr::null(), 200, QS_ALLINPUT, 0);
            let mut msg = Msg::default();
            while PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        remove_icon(hwnd);
        DestroyWindow(hwnd);
        let icon = TRAY_ICON.swap(0, Ordering::SeqCst);
        if icon != 0 && ICON_OWNED.swap(false, Ordering::SeqCst) {
            let _ = DestroyIcon(icon);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn notify_data_layout_matches_windows_abi() {
        // x64 下 NOTIFYICONDATAW 固定为 976 字节（0x3D0）；若布局被改坏 cbSize 会立刻暴露。
        assert_eq!(std::mem::size_of::<windows::Win32::UI::Shell::NOTIFYICONDATAW>(), 976);
    }
}
