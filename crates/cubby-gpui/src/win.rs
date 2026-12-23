//! 少量 Win32 调用与窗口边框绘制。
//!
//! 标题栏拖动和最大化按钮使用 GPUI 0.2.2 的 WindowControlArea 原生路径；
//! 不在 GPUI 输入回调里同步发送非客户区按下消息，也不逐帧搬动窗口。

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThread() -> isize;
    fn SetThreadPriority(thread: isize, priority: i32) -> i32;
}

/// 把当前线程降到「低于正常」优先级。
///
/// 缩略图解码是纯后台活：一万张图、或者几十张大模型图的时候，几个解码线程会把
/// 所有核心吃满，界面线程抢不到时间片 —— 表现就是「拖滑轨一顿一顿、滚轮还行」。
/// 用户 2026-11-28 的录屏里滚动阶段每秒只更新 6~10 帧，而布局实测只要 0.1ms。
pub fn lower_current_thread() {
    const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// 单实例：本进程是第一个就返回 true；已有实例则把它的主窗叫到前面并返回 false。
///
/// 用命名互斥体判断，不靠「找进程名」——后者在装了两份、或调试器挂着时容易误判。
/// 互斥体句柄**故意不关**：进程活多久就持有多久，退出时由系统回收。
pub fn claim_single_instance() -> bool {
    const ERROR_ALREADY_EXISTS: u32 = 183;
    let name: Vec<u16> = "Local\\CubbySingleInstance\0".encode_utf16().collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle == 0 {
        // 连互斥体都建不出来（受限环境）就别拦人。
        return true;
    }
    if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
        return true;
    }
    activate_existing_window();
    false
}

/// 把已经在跑的那个 Cubby 主窗恢复并置前。
///
/// `SetForegroundWindow` 对「后台进程」默认只会闪一下任务栏，所以先把本线程挂到
/// 当前前台线程上再调用（Windows 认可这种前台权转移），完事立刻解挂。
fn activate_existing_window() -> bool {
    let title: Vec<u16> = "Cubby\0".encode_utf16().collect();
    let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
    if hwnd == 0 {
        return false;
    }
    show_and_activate(hwnd);
    true
}

/// 把隐藏（托盘常驻）或最小化的主窗口重新显示并带到前台。
pub fn show_and_activate(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        const SW_SHOW: i32 = 5;
        const SW_RESTORE: i32 = 9;
        // SW_SHOW 解除托盘隐藏（IsIconic 对隐藏窗口是 false，只判断最小化会叫不醒）。
        ShowWindow(hwnd, SW_SHOW);
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        let foreground = GetForegroundWindow();
        let foreground_thread = if foreground != 0 { GetWindowThreadProcessId(foreground, std::ptr::null_mut()) } else { 0 };
        let me = GetCurrentThreadId();
        let attached = foreground_thread != 0 && foreground_thread != me && AttachThreadInput(foreground_thread, me, 1) != 0;
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        if attached {
            AttachThreadInput(foreground_thread, me, 0);
        }
    }
    notify_resized(hwnd);
    post_repaint(hwnd);
}

/// 隐藏主窗口但不销毁 HWND（最小化到系统托盘常驻后台）。
pub fn hide_to_tray(hwnd: isize) {
    if hwnd != 0 {
        const SW_HIDE: i32 = 0;
        unsafe { ShowWindow(hwnd, SW_HIDE); };
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(attrs: *const core::ffi::c_void, owner: i32, name: *const u16) -> isize;
    fn GetLastError() -> u32;
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentProcess() -> isize;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
    fn WaitForSingleObject(handle: isize, ms: u32) -> u32;
    fn CloseHandle(handle: isize) -> i32;
    fn SetProcessInformation(process: isize, class: i32, info: *const core::ffi::c_void, size: u32) -> i32;
}

/// 等某个进程退出（自愈重启用：新实例必须等卡死的旧进程把单实例锁放掉）。
///
/// 拿不到句柄（进程已经没了）直接返回；最多等 `timeout_ms`，超时就当它没了。
pub fn wait_for_pid_exit(pid: u32, timeout_ms: u32) {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle == 0 {
        return;
    }
    unsafe {
        WaitForSingleObject(handle, timeout_ms);
        CloseHandle(handle);
    }
}

/// 关掉系统对本进程的电源节流（EcoQoS / 定时器降频）。
///
/// Win11 会把「长期在后台」的进程降成节能档：执行速度被压、定时器分辨率被降。
/// 表现就是放后台久了再切回来，界面线程和 vsync 线程慢得像死了（用户 2026-12-10：
/// 「放后台时间长了，再唤醒就起不来了」）。这里明确声明「不要节流我」。
pub fn disable_power_throttling() {
    #[repr(C)]
    struct PowerThrottling {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }
    const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
    const EXECUTION_SPEED: u32 = 1;
    const IGNORE_TIMER_RESOLUTION: u32 = 4;
    const PROCESS_POWER_THROTTLING: i32 = 4;
    let state = PowerThrottling {
        version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        // 声明「这两项由我控制」，再把 StateMask 留 0 = 全部关闭。
        control_mask: EXECUTION_SPEED | IGNORE_TIMER_RESOLUTION,
        state_mask: 0,
    };
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            PROCESS_POWER_THROTTLING,
            &state as *const PowerThrottling as *const core::ffi::c_void,
            std::mem::size_of::<PowerThrottling>() as u32,
        );
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetActiveWindow() -> isize;
    fn FindWindowW(class: *const u16, title: *const u16) -> isize;
    fn IsIconic(hwnd: isize) -> i32;
    fn AttachThreadInput(attach: u32, attach_to: u32, on: i32) -> i32;
    fn GetForegroundWindow() -> isize;
    fn GetAsyncKeyState(key: i32) -> i16;
    fn ScreenToClient(hwnd: isize, point: *mut Point) -> i32;
    fn GetCursorPos(p: *mut Point) -> i32;
    fn GetWindowRect(h: isize, r: *mut Rect) -> i32;
    fn IsZoomed(h: isize) -> i32;
    fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
    fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
    fn BringWindowToTop(hwnd: isize) -> i32;
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn EnumWindows(callback: unsafe extern "system" fn(isize, isize) -> i32, lparam: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    fn IsWindowVisible(hwnd: isize) -> i32;
    fn GetCurrentProcessId() -> u32;
}

/// 窗口的 DPI 缩放（150% 屏 = 1.5）。GPUI 内部全用逻辑像素，Win32 给的是物理像素，
/// 混着用会让尺寸差 1.5 倍。
pub fn dpi_scale(hwnd: isize) -> f32 {
    if hwnd == 0 { return 1.0; }
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

/// 客户区尺寸（**逻辑像素**）；拿不到时给一个保守值。
pub fn client_size(hwnd: isize) -> (f32, f32) {
    if hwnd == 0 { return (900., 600.); }
    let mut r = Rect { left: 0, top: 0, right: 0, bottom: 0 };
    let ok = unsafe { GetClientRect(hwnd, &mut r) };
    if ok == 0 { return (900., 600.); }
    let s = dpi_scale(hwnd).max(0.5);
    (((r.right - r.left).max(1) as f32) / s, ((r.bottom - r.top).max(1) as f32) / s)
}

/// 让某个窗口走正常的关闭流程（和点系统 ✕ 一样）。
pub fn close(hwnd: isize) {
    if hwnd == 0 { return; }
    unsafe { PostMessageW(hwnd, 0x0010, 0, 0) }; // WM_CLOSE
}


/// 从事件所属 GPUI 窗口取句柄，绝不使用前台窗口猜主窗口。
pub fn hwnd(window: &gpui::Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

pub fn is_topmost(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { GetWindowLongPtrW(hwnd, -20) & 0x8 != 0 }
}

/// 在 App::defer 中调用，避免 SetWindowPos 同步消息重入 GPUI 更新回调。
pub fn set_topmost(hwnd: isize, enabled: bool) -> bool {
    hwnd != 0 && unsafe {
        SetWindowPos(hwnd, if enabled { -1 } else { -2 }, 0, 0, 0, 0, 0x1 | 0x2 | 0x10) != 0
            && is_topmost(hwnd) == enabled
    }
}

/// 把窗口挂成 `owner` 的 owned window —— Windows 保证 owned 窗口永远压在 owner 之上，
/// owner 最小化时它跟着收起、切到别的程序时两者一起退到后面。
///
/// 这是「弹窗始终在主页面上方」的正解：GPUI 的 `WindowKind::Floating` 在 Windows 上
/// 只是普通窗口（`PopUp` 也只多一个 `WS_EX_TOOLWINDOW`），z-order 全靠系统按激活顺序排，
/// 点一下主窗口弹窗就被压下去了。`WS_EX_TOPMOST`（`set_topmost`）过头了 —— 切到浏览器
/// 它还会赖在最前面。
pub fn set_owned(hwnd: isize, owner: isize) -> bool {
    if hwnd == 0 || owner == 0 {
        return false;
    }
    unsafe {
        // GWLP_HWNDPARENT = -8。返回值是旧 owner（可能是 0），不能拿它判成败。
        SetWindowLongPtrW(hwnd, -8, owner);
        // 改 owner 不会立刻重排 z-order，推一下让它贴到 owner 上方。
        SetWindowPos(hwnd, 0 /* HWND_TOP */, 0, 0, 0, 0, 0x1 | 0x2 | 0x10) != 0
    }
}

pub fn active_window() -> isize {
    unsafe { GetActiveWindow() }
}

// ---------------------------------------------------------------------------
// 全屏取色在 `picker.rs`（原生吸管窗口 + 全局钩子）。
// ---------------------------------------------------------------------------

unsafe extern "system" fn collect_own(hwnd: isize, lparam: isize) -> i32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    if pid == unsafe { GetCurrentProcessId() } && unsafe { IsWindowVisible(hwnd) } != 0 {
        let list = unsafe { &mut *(lparam as *mut Vec<isize>) };
        list.push(hwnd);
    }
    1
}

fn own_windows() -> Vec<isize> {
    let mut list: Vec<isize> = Vec::new();
    unsafe { EnumWindows(collect_own, &mut list as *mut Vec<isize> as isize) };
    list
}

/// 本进程当前可见的顶层窗口（看门狗用：它没有 GPUI 上下文，只能自己枚举）。
pub fn visible_own_windows() -> Vec<isize> {
    own_windows()
}

/// 窗口是不是最小化了。
pub fn is_iconic(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { IsIconic(hwnd) != 0 }
}

/// 当前前台窗口**是不是就是这一扇**。
///
/// 看门狗判「渲染管线死了」时用它：锁屏 / 切到别的桌面时 `GetForegroundWindow`
/// 会返回 0 或别的桌面的窗口，那时收不到 `WM_PAINT` 是正常的，不能当成卡死。
pub fn foreground_is(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { GetForegroundWindow() } == hwnd
}

/// 催一扇窗：补一条 `WM_NULL` 把消息循环叫醒。
///
/// **故意不发 `WM_PAINT`**：看门狗用「收不到 `WM_PAINT`」判断渲染管线死了，
/// 自己补一条只会把计时器清零，永远判不出卡死。真正需要重绘的场景（睡眠唤醒 /
/// 切回前台）走 `pump` 里那条「脏标记 + 帧请求」的路，不靠这里。
pub fn nudge(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        PostMessageW(hwnd, 0x0000 /* WM_NULL */, 0, 0);
    }
}

thread_local! {
    /// 本进程可见窗口 + 窗口矩形，缓存 2 秒。
    ///
    /// 拖拽时「指针是不是压在兄弟窗口上」被问得非常频繁（每条 `WM_MOUSEMOVE`
    /// 一次、每 4ms 的泵一次）。每次 `EnumWindows` 都要遍历全系统顶层窗口，
    /// 拖着文件走的时候界面就一顿一顿的（用户 2026-11-24：「容易卡死」）。
    /// 窗口列表在拖拽期间基本不变，缓存一帧到几帧足够。
    static SIBLING_RECTS: std::cell::RefCell<Option<(std::time::Instant, Vec<(isize, Rect)>)>> =
        const { std::cell::RefCell::new(None) };
}

fn sibling_rects() -> Vec<(isize, Rect)> {
    SIBLING_RECTS.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some((at, list)) = slot.as_ref() {
            if at.elapsed().as_millis() < 2000 {
                return list.clone();
            }
        }
        let mut list: Vec<(isize, Rect)> = Vec::new();
        for hwnd in own_windows() {
            let mut rect = Rect { left: 0, top: 0, right: 0, bottom: 0 };
            unsafe {
                if GetWindowRect(hwnd, &mut rect) != 0 {
                    list.push((hwnd, rect));
                }
            }
        }
        *slot = Some((std::time::Instant::now(), list.clone()));
        list
    })
}

/// 只读状态检查，不捕获鼠标、不激活窗口；离开客户区即取消应用内拖放。
pub fn item_drag_alive(hwnd: isize) -> bool {
    let mut p = Point { x: 0, y: 0 };
    let mut r = Rect { left: 0, top: 0, right: 0, bottom: 0 };
    // 探针：隐藏桌面上 `GetCursorPos` 拿不到这张桌面的光标（窗口通常也不是前台），
    // 这两条会把刚按下的拖拽立刻判死，拖动行为就没法验收。`lbutton.txt` 存在时
    // 只认「窗口句柄有效 + 左键按着（探针恒真）」。
    if button_probe() {
        return hwnd != 0;
    }
    unsafe {
        // 按键一律问 `left_button_down`，别在这里再写一遍 `GetAsyncKeyState` ——
        // 两处判断不一致时，刚按下就被判「松手」，拖拽状态一帧都活不下来。
        if hwnd == 0 || !left_button_down() { return false; }
        // 前台窗口只要求「还是**本进程**的窗口」：弹出小窗是主窗的 owned window，
        // 在它上面按下时 `GetForegroundWindow()` 未必等于它自己（owned window 和
        // owner 共用前台状态）。只认「等于 hwnd」会让泵在按下后的下一拍（4ms）
        // 就判这次按下已经结束、`clear_item_drag()` —— 用户在小窗里点文件夹
        // 就成了「点了完全没反应」（用户 2026-11-27：「悬浮窗无法切换中间内容」）。
        let fg = GetForegroundWindow();
        if fg != hwnd && !same_process_window(fg) { return false; }
        GetCursorPos(&mut p) != 0 && ScreenToClient(hwnd, &mut p) != 0
            && GetClientRect(hwnd, &mut r) != 0
            && p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
    }
}

/// 这个窗口是不是本进程的（0 / 取不到 PID 都算不是）。
fn same_process_window(hwnd: isize) -> bool {
    if hwnd == 0 { return false; }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    pid != 0 && pid == unsafe { GetCurrentProcessId() }
}

/// 探针实例里「假装左键一直按着」吗（`<配置根>/lbutton.txt`）。
///
/// 隐藏桌面上没法真的按住鼠标（`GetAsyncKeyState` 永远是松的），拖动相关的
/// 行为（拖动中不预览 / 交不交接 / 判不判死）都得靠这个口子才能验收。
/// 只在配置目录带 `.workbuddy` 的实例里生效。
fn button_probe() -> bool {
    let Some(cfg) = std::env::var_os("CUBBY_GPUI_CONFIG") else { return false };
    let root = std::path::PathBuf::from(cfg);
    root.to_string_lossy().to_lowercase().contains(".workbuddy")
        && root.join("lbutton.txt").exists()
}

/// 左键现在是否真的按着（系统级状态）。
///
/// GPUI 的 `MouseMoveEvent::pressed_button` 在按下后的头一帧可能是 `None`，
/// 拿它判断"松手了没有"会把正常拖动误杀。这个直接问系统，时序无关。
pub fn left_button_down() -> bool {
    if button_probe() {
        return true;
    }
    unsafe { GetAsyncKeyState(1) < 0 }
}

// ─────────────────────────────────────────── 拖出窗口：把本次拖拽交给系统 OLE
//
// 和 egui 版同一条流程（`cubby/src/shelldnd.rs`）：拖到一半指针带着左键离开窗口，
// 就在那一刻交出 `DoDragDrop`，而不是等松手再补一次 —— 松手之后第一次
// `QueryContinueDrag` 就得到「没按键」，After Effects 这类程序会直接不理。
//
// 这里**不能**在 GPUI 的更新回调里调 `DoDragDrop`：它自己跑消息循环，期间
// 到达的消息会被 `platform_window.on_input` 再借一次 App，而那时 App 正被
// `pump` 的可变借用占着 —— 直接撞 panic。改挂到窗口过程里（见 `chrome_proc`）：
// 那段代码在 `CallWindowProcW` 之前跑，没有任何 GPUI 借用在手。

thread_local! {
    /// 应用内正在拖的那批文件。拖出窗口时由窗口过程取走。
    static DRAG_PAYLOAD: std::cell::RefCell<Option<Vec<std::path::PathBuf>>> =
        std::cell::RefCell::new(None);
    /// 「刚刚交给系统」：(带出去的数量, 实际带走的数量, 是否真的放下)。泵循环读一次就清。
    static DRAG_HANDOFF: std::cell::Cell<Option<(usize, usize, bool)>> = const { std::cell::Cell::new(None) };
    /// 睡眠唤醒 / 最小化还原 / 长时间后台切回来：这些窗口需要重绘一次。
    static WAKE_WINDOWS: std::cell::RefCell<Vec<isize>> = const { std::cell::RefCell::new(Vec::new()) };
    // GPUI 0.2.2 在 SIZE_MINIMIZED 时 take 帧回调，重复消息会把暂存的回调覆盖为空。
    static MINIMIZED: std::cell::RefCell<std::collections::HashSet<isize>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// 系统刚把哪些窗口叫醒（睡眠唤醒 / 还原 / 长时间后台切回）。读一次即清。
///
/// 调用方（`pump`）要做两件事：先 `refresh_windows()` 打脏标记（顺便禁用 prepaint
/// 缓存），再对每个句柄 [`post_repaint`]。DirectComposition 上原来那一帧可能已经
/// 丢了，而 GPUI 只在「有脏标记」且**收到帧请求**时才 draw + present —— 窗口闲着时
/// 没人给它发帧请求，结果就是一片空白。
pub fn take_wake_windows() -> Vec<isize> {
    WAKE_WINDOWS.with(|slot| std::mem::take(&mut *slot.borrow_mut()))
}

/// 让窗口自己再画一帧（Post，不能 Send：Send 会重入消息循环）。
pub fn post_repaint(hwnd: isize) {
    if hwnd != 0 {
        unsafe { PostMessageW(hwnd, WM_PAINT, 0, 0); }
    }
}

/// 登记 / 注销「这一次拖拽要交给系统的文件」。`None` = 拖拽结束。
pub fn set_drag_payload(paths: Option<Vec<std::path::PathBuf>>) {
    // 新一次拖拽开始：窗口列表可能刚变过（弹窗/画布），把矩形缓存作废；
    // 「出界计时」也要归零 —— 否则按下时指针恰好在窗口外，一拖就跳过宽限期。
    if paths.is_some() {
        SIBLING_RECTS.with(|slot| *slot.borrow_mut() = None);
        OUTSIDE_SINCE.with(|slot| slot.set(None));
    }
    DRAG_PAYLOAD.with(|slot| *slot.borrow_mut() = paths);
}

/// 还挂着一批等着交给系统的文件吗（已经交出去 / 取消之后是 false）。
pub fn drag_payload_pending() -> bool {
    DRAG_PAYLOAD.with(|slot| slot.borrow().is_some())
}

thread_local! {
    /// 上一次「催交接」的时间，别每帧都往消息队列里塞。
    static NUDGE_AT: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// 指针已经在窗口外，但之后不会再有鼠标移动消息了 —— 自己补一条，
/// 让窗口过程有机会走一次 `handoff_if_outside`。
///
/// 拖得手快的时候，「越过阈值」和「指针出窗口」会落在同一条 `WM_MOUSEMOVE` 里：
/// 窗口过程先跑（那时还没有载荷），GPUI 后跑（这才登记载荷），然后指针停住不再
/// 产生消息 —— 交接永远不发生，拖拽就挂在那儿，用户看到的是「拖出去卡住、
/// 松手也没反应」（用户 2026-11-24）。
pub fn nudge_drag_handoff(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let now = std::time::Instant::now();
    let due = NUDGE_AT.with(|at| {
        if at.get().is_some_and(|last| now.duration_since(last).as_millis() < 250) {
            return false;
        }
        at.set(Some(now));
        true
    });
    if !due {
        return;
    }
    let mut point = Point { x: 0, y: 0 };
    unsafe {
        if GetCursorPos(&mut point) == 0 || ScreenToClient(hwnd, &mut point) == 0 {
            return;
        }
    }
    let lp = ((point.y as isize) << 16) | ((point.x as isize) & 0xFFFF);
    unsafe {
        PostMessageW(hwnd, WM_MOUSEMOVE, MK_LBUTTON_MASK, lp);
    }
}

/// 上一次拖拽是否已经交给系统（读一次即清）。
pub fn take_handoff() -> Option<(usize, usize, bool)> {
    DRAG_HANDOFF.with(|cell| cell.take())
}

const WM_MOUSEMOVE: u32 = 0x0200;
/// `WM_PAINT`：窗口要重画。唤醒后我们主动补一条当「帧请求」。
const WM_PAINT: u32 = 0x000F;
/// `WM_SIZE`：窗口客户区变了（gpui 靠它刷新 `viewport_size`）。
const WM_SIZE: u32 = 0x0005;
/// `WM_MOUSEMOVE` 的 wParam 位：左键按着。
const MK_LBUTTON_MASK: usize = 0x0001;

/// 指针是否已经离开客户区。`margin` 是容差：
///
/// - 交给系统时留 4px 余量（见 [`cursor_outside_client`]）：离开窗口时最后一条
///   鼠标消息常常只差一两像素，那时用户其实还在调整落点，抢着交出去会把应用内
///   拖放（拖到左栏、拖到别的标签页）打断。
fn outside_client(hwnd: isize, margin: i32) -> bool {
    if hwnd == 0 {
        return false;
    }
    // 隐藏桌面上 `SetCursorPos` 是失败的（光标锁在 0,0），「指针出窗口」这条路
    // 就没法验收。探针实例用 `<配置根>/cursor.txt` 里的屏幕坐标代替真实光标。
    let mut point = match probe_cursor() {
        Some(point) => point,
        None => {
            let mut point = Point { x: 0, y: 0 };
            unsafe {
                if GetCursorPos(&mut point) == 0 {
                    return false;
                }
            }
            point
        }
    };
    let mut client = Rect { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe {
        if ScreenToClient(hwnd, &mut point) == 0 || GetClientRect(hwnd, &mut client) == 0 {
            return false;
        }
    }
    point.x < client.left - margin
        || point.x >= client.right + margin
        || point.y < client.top - margin
        || point.y >= client.bottom + margin
}

/// 指针是否已经「真的」离开了客户区。交给系统之前用这个。
///
/// **余量要够大**：左侧栏就是窗口最左边，拖到收藏区时手很容易擦出去几像素。
/// 4px 就判「出界」的话，一擦出去就把拖拽交给 OLE，界面随即冻在模态循环里
/// （用户 2026-11-24：「拖到侧栏收藏区一直卡到结束进程」）。真往外拖的人
/// 会移动几十上百像素，12px 不会误伤。
pub fn cursor_outside_client(hwnd: isize) -> bool {
    outside_client(hwnd, 12)
}

/// 光标是否停在**本进程的另一个窗口**上（弹出小窗 / 独立视口）。
///
/// 返回 `(hwnd, 客户区坐标)`，坐标已换算成 GPUI 的逻辑像素（除以该窗口的 DPI 比例）。
///
/// 应用内跨窗口拖放靠它反查落点：这种拖拽**不能**交给 OLE —— 两个窗口同属一个
/// 进程、同一个 UI 线程，`DoDragDrop` 的模态循环会一边等另一边的事件，直接卡死
/// （用户 2026-11-21：「这俩之间移动软件会卡死」）。
/// 探针：`<配置根>/cursor.txt` 写 `x y`（屏幕坐标）时，用它代替真实光标位置。
///
/// 隐藏桌面上 `SetCursorPos` 是失败的（光标锁在 0,0），跨窗口拖放的落点判定
/// 就没法验；这个口子只在配置目录带 `.workbuddy` 的探针实例里生效。
fn probe_cursor() -> Option<Point> {
    let cfg = std::env::var_os("CUBBY_GPUI_CONFIG")?;
    let root = std::path::PathBuf::from(cfg);
    if !root.to_string_lossy().to_lowercase().contains(".workbuddy") {
        return None;
    }
    let text = std::fs::read_to_string(root.join("cursor.txt")).ok()?;
    let mut it = text.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty());
    let x: i32 = it.next()?.parse().ok()?;
    let y: i32 = it.next()?.parse().ok()?;
    Some(Point { x, y })
}

pub fn cursor_over_sibling_window(own: isize) -> Option<(isize, f32, f32)> {
    if own == 0 {
        return None;
    }
    let mut cursor = Point { x: 0, y: 0 };
    if let Some(p) = probe_cursor() {
        cursor = p;
    } else {
        unsafe {
            if GetCursorPos(&mut cursor) == 0 {
                return None;
            }
        }
    }
    // **不要用 WindowFromPoint**：它按值吃一个 POINT 结构，Rust 这边的小结构体传参
    // ABI 和 C 不一致时拿到的是错的窗口（实测永远返回主窗口）。改成枚举本进程的
    // 可见窗口按矩形判断 —— 我们只关心自己的几个窗口，这样最可靠。
    // 列表走 `sibling_rects()` 的短缓存：拖拽时这个函数每秒被问上百次。
    // **按 z-order 从上到下取第一个命中的窗口**：`EnumWindows` 就是从上到下枚举的，
    // 而弹出小窗永远浮在主窗上面，主窗那张大矩形把小窗整块包住。
    // 以前这里「跳过自己再继续找」，于是在小窗里按下/拖动时命中的是**主窗** ——
    // 这次拖拽被 `sync_cross_window` 整条接管：落点按主窗的 `tree_hits` 算（小窗里
    // 永远没有描边）、`drag_position` 不再更新（预览标签不跟手）、松手还被当成
    // 拖放而不是点击（用户 2026-11-27：「悬浮窗没法点、拖拽没有可视化提示」）。
    for (hwnd, rect) in sibling_rects() {
        if cursor.x < rect.left || cursor.x >= rect.right || cursor.y < rect.top || cursor.y >= rect.bottom {
            continue;
        }
        // 命中的最上层窗口就是自己 → 光标在自己身上，别再往下找被自己盖住的兄弟。
        if hwnd == own {
            return None;
        }
        let mut client = Point { x: cursor.x, y: cursor.y };
        unsafe {
            if ScreenToClient(hwnd, &mut client) == 0 {
                continue;
            }
        }
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let scale = if dpi >= 96 { dpi as f32 / 96.0 } else { 1.0 };
        return Some((hwnd, client.x as f32 / scale, client.y as f32 / scale));
    }
    None
}

/// 光标在某个窗口客户区里的位置（**逻辑像素**）；窗口无效/取不到就 None。
pub fn cursor_client(hwnd: isize) -> Option<(f32, f32)> {
    if hwnd == 0 { return None; }
    let mut p = Point { x: 0, y: 0 };
    unsafe {
        if GetCursorPos(&mut p) == 0 { return None; }
        if let Some(probe) = probe_cursor() { p = probe; }
        if ScreenToClient(hwnd, &mut p) == 0 { return None; }
    }
    let s = dpi_scale(hwnd).max(0.5);
    Some((p.x as f32 / s, p.y as f32 / s))
}

/// 拖出交接的探针日志（只在配置目录带 `.workbuddy` 的实例里写）。
///
/// 拖出卡住只能在用户机器上复现，`DoDragDrop` 阻塞期间界面本来就不刷新，
/// 这份日志是唯一能拿到的现场：进来了几次、判定成窗口内/外、载荷有没有、耗时多少。
fn drag_probe(text: &str) {
    let Some(cfg) = std::env::var_os("CUBBY_GPUI_CONFIG") else { return };
    let root = std::path::PathBuf::from(cfg);
    if !root.to_string_lossy().to_lowercase().contains(".workbuddy") {
        return;
    }
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(root.join("dragout.log")) {
        let _ = writeln!(file, "{text}");
    }
}

thread_local! {
    /// 指针「带着左键出客户区」是从什么时候开始的。
    ///
    /// 拖到左栏收藏区时，指针贴着窗口左边缘走，很容易越出去一两像素。以前一越界
    /// （4px 余量）就当场交给系统 OLE，`DoDragDrop` 起自己的模态循环 —— 界面直接冻住，
    /// 用户看到的是「拖到侧栏就卡死，只能结束进程」（2026-11-24）。
    /// 出界后先给一段宽限期：回到窗口里就当作没出去过。
    static OUTSIDE_SINCE: std::cell::Cell<Option<std::time::Instant>> =
        const { std::cell::Cell::new(None) };
}

/// 出界多久才算「真的要拖到别的程序去」，而不是贴着窗口边拖。
const HANDOFF_GRACE: std::time::Duration = std::time::Duration::from_millis(350);

/// 指针带着左键离开客户区、且正拖着一批文件 → 交给 OLE（会阻塞到用户松手）。
///
/// 返回 `true` 表示这次拖拽已经交给系统，调用方应吞掉这条 `WM_MOUSEMOVE`。
fn handoff_if_outside(hwnd: isize, wparam: usize) -> bool {
    if wparam & MK_LBUTTON_MASK == 0 {
        OUTSIDE_SINCE.with(|slot| slot.set(None));
        return false;
    }
    // **先做便宜的那一步**：拖拽期间每条 `WM_MOUSEMOVE` 都会进来（高回报率鼠标
    // 一秒几百条），指针还在客户区里就直接走 —— 不要在这里 take 载荷、更不要
    // 枚举窗口。
    let outside = cursor_outside_client(hwnd);
    if !outside {
        OUTSIDE_SINCE.with(|slot| slot.set(None));
        return false;
    }
    let now = std::time::Instant::now();
    let since = OUTSIDE_SINCE.with(|slot| {
        if let Some(at) = slot.get() {
            at
        } else {
            slot.set(Some(now));
            now
        }
    });
    if now.duration_since(since) < HANDOFF_GRACE {
        // 刚出界：贴着窗口边拖侧栏的人经常擦出去一两像素，别急着起 OLE 模态循环。
        drag_probe(&format!("handoff grace {}ms", now.duration_since(since).as_millis()));
        return false;
    }
    let paths = DRAG_PAYLOAD.with(|slot| slot.borrow_mut().take());
    let Some(paths) = paths else { return false };
    // 已经出窗口了：这时才需要分辨「落在本进程另一个窗口上」（应用内跨窗口拖放）
    // 和「真的拖到别的程序去了」。
    if cursor_over_sibling_window(hwnd).is_some() {
        DRAG_PAYLOAD.with(|slot| *slot.borrow_mut() = Some(paths));
        OUTSIDE_SINCE.with(|slot| slot.set(None));
        return false;
    }
    if paths.is_empty() {
        // 空列表：原样放回去，继续等（下一个真正有货的拖拽会覆盖它）。
        DRAG_PAYLOAD.with(|slot| *slot.borrow_mut() = Some(paths));
        return false;
    }
    OUTSIDE_SINCE.with(|slot| slot.set(None));
    let wanted = paths.len();
    // 载荷已经摘掉了：`DoDragDrop` 期间它的消息循环会再进到这里，不能交第二次。
    // 模态循环期间界面线程本来就不跑 pump —— 告诉看门狗「这是已知的长阻塞」，
    // 别把用户拖个文件当成卡死。
    crate::watchdog::enter_modal();
    let (carried, dropped) = match crate::shelldnd::drag_out_with(&paths) {
        Ok(out) => (out.count, out.dropped),
        Err(_) => (0, false),
    };
    crate::watchdog::leave_modal();
    DRAG_HANDOFF.with(|cell| cell.set(Some((wanted, carried, dropped))));
    true
}

pub fn is_zoomed(hwnd: isize) -> bool {
    hwnd != 0 && unsafe { IsZoomed(hwnd) != 0 }
}

// ─────────────────────────────────────────── 全屏播放
//
// GPUI 的 `Window::toggle_fullscreen` 在 Windows 后端**没有实现**（只有 Linux / mac
// 有那条分支），所以这里自己铺窗口：记下原来的 `WINDOWPLACEMENT`（含最大化状态和
// 「还原」矩形），把窗口按**显示器整块**（不是工作区）摆满；退出时原样还原。
//
// 用户 2026-11-25：「全屏后底部黑色的部分变成透明的叠加在视频上」—— 那部分在
// `media_viewer.rs` 里做，这里只负责窗口本身。

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WindowPlacement {
    length: u32,
    flags: u32,
    show_cmd: u32,
    pt_min: Point,
    pt_max: Point,
    normal: Rect,
}

thread_local! {
    /// 进全屏前的窗口摆放 + 原来的置顶状态，按句柄存（多窗口只有主窗会进全屏）。
    static FULLSCREEN_STATE: std::cell::RefCell<std::collections::HashMap<isize, FullscreenState>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

#[derive(Clone, Copy)]
struct FullscreenState {
    placement: WindowPlacement,
    topmost: bool,
}

/// 进入 / 退出全屏（铺满当前显示器，含任务栏那条）。
///
/// 返回 `false` = 系统调用失败（句柄无效 / 显示器取不到），调用方不要改自己的状态。
pub fn set_fullscreen(hwnd: isize, on: bool) -> bool {
    if hwnd == 0 {
        return false;
    }
    if !on {
        let saved = FULLSCREEN_STATE.with(|map| map.borrow_mut().remove(&hwnd));
        let Some(state) = saved else { return false };
        // 先按原来的置顶状态回到对应层（`SetWindowPlacement` 不动 z-order）。
        unsafe {
            SetWindowPos(
                hwnd,
                if state.topmost { -1 /* HWND_TOPMOST */ } else { -2 /* HWND_NOTOPMOST */ },
                0, 0, 0, 0,
                0x0001 /* NOSIZE */ | 0x0002 /* NOMOVE */ | 0x0010 /* NOACTIVATE */,
            );
        }
        // `SetWindowPlacement` 连 showCmd 一起还原：进全屏前是最大化的话，退出来还是最大化。
        let ok = unsafe { SetWindowPlacement(hwnd, &state.placement) != 0 };
        notify_resized(hwnd);
        return ok;
    }
    let mut placement = WindowPlacement {
        length: std::mem::size_of::<WindowPlacement>() as u32,
        ..Default::default()
    };
    if unsafe { GetWindowPlacement(hwnd, &mut placement) } == 0 {
        return false;
    }
    let mut info = MonitorInfo {
        size: std::mem::size_of::<MonitorInfo>() as u32,
        monitor: Rect::default(),
        work: Rect::default(),
        flags: 0,
    };
    let monitor = unsafe { MonitorFromWindow(hwnd, 2 /* NEAREST */) };
    if monitor == 0 || unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return false;
    }
    let state = FullscreenState { placement, topmost: is_topmost(hwnd) };
    FULLSCREEN_STATE.with(|map| {
        map.borrow_mut().insert(hwnd, state);
    });
    // 最大化状态下 `SetWindowPos` 会被系统夹回工作区：先还原再铺满。
    if is_zoomed(hwnd) {
        unsafe { ShowWindow(hwnd, 9 /* SW_RESTORE */) };
    }
    let (x, y) = (info.monitor.left, info.monitor.top);
    let (w, h) = (
        (info.monitor.right - info.monitor.left).max(1),
        (info.monitor.bottom - info.monitor.top).max(1),
    );
    // **必须置顶**：任务栏本身就是 `WS_EX_TOPMOST`，不置顶的话它照样压在
    // 铺满屏幕的窗口上（用户 2026-11-25：「全屏为啥开始菜单栏还漏的」）。
    // 顺带把窗口抬到最前，免得「全屏了却还在别的程序后面」。
    // `FRAMECHANGED` 让窗口过程重算一次非客户区（全屏那一支会把整块矩形都算成客户区）。
    let ok = unsafe {
        SetWindowPos(
            hwnd,
            -1 /* HWND_TOPMOST */,
            x, y, w, h,
            0x0010 /* NOACTIVATE */ | 0x0020 /* FRAMECHANGED */,
        ) != 0
    };
    notify_resized(hwnd);
    ok
}

/// 我们替 GPUI 挪完窗口后补一条 `WM_SIZE`。
///
/// **Windows 在最大化状态下不发送 `WM_SIZE`**（gpui 自己的源码里也注了这条），
/// 而 `ShowWindow(SW_RESTORE)` 后紧接着 `SetWindowPos` 时窗口可能还没真的还原完，
/// 于是 gpui 的 `viewport_size` 停在旧值 —— 界面照旧尺寸排版，全屏后画面只画在
/// 左上角一截（用户 2026-11-25 的全屏需求踩到的就是这个）。
/// 手工 Post 一条 `WM_SIZE`（lParam = 客户区宽高，物理像素）让它重新读一次。
pub fn notify_resized(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let mut rect = Rect::default();
    unsafe {
        if GetClientRect(hwnd, &mut rect) == 0 {
            return;
        }
        let width = (rect.right - rect.left).max(1);
        let height = (rect.bottom - rect.top).max(1);
        let lparam = (((height as usize) << 16) | (width as usize & 0xFFFF)) as isize;
        PostMessageW(hwnd, WM_SIZE, 0 /* SIZE_RESTORED */, lparam);
    }
}

/// 这个窗口现在是不是我们摆成的「铺满整块显示器」状态（托盘 / Esc 兜底用）。
pub fn is_fullscreen(hwnd: isize) -> bool {
    FULLSCREEN_STATE.with(|map| map.borrow().contains_key(&hwnd))
}

// Only paint the actual non-client top inset. Do not change NCCALCSIZE for normal windows:
// GPUI owns the resize border and DPI calculations there.
//
// 这里用 `SetWindowLongPtr(GWLP_WNDPROC)` 串联窗口过程，而不是 comctl32 的
// `SetWindowSubclass` —— 后者在没有 v6 清单的进程里会安装失败，而且失败是静默的。
type WndProc = unsafe extern "system" fn(isize, u32, usize, isize) -> isize;
#[link(name = "user32")]
unsafe extern "system" {
    fn GetClientRect(hwnd: isize, rect: *mut Rect) -> i32;
    fn ClientToScreen(hwnd: isize, point: *mut Point) -> i32;
    fn GetWindowDC(hwnd: isize) -> isize;
    fn ReleaseDC(hwnd: isize, dc: isize) -> i32;
    fn FillRect(dc: isize, rect: *const Rect, brush: isize) -> i32;
    fn PostMessageW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> i32;
    fn MonitorFromWindow(hwnd: isize, flags: u32) -> isize;
    fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
    fn GetDpiForWindow(hwnd: isize) -> u32;
    fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    fn DefWindowProcW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
    fn CallWindowProcW(previous: isize, hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize;
    fn GetWindowPlacement(hwnd: isize, placement: *mut WindowPlacement) -> i32;
    fn SetWindowPlacement(hwnd: isize, placement: *const WindowPlacement) -> i32;
}
#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateSolidBrush(color: u32) -> isize;
    fn DeleteObject(object: isize) -> i32;
}
#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(hwnd: isize, attribute: u32, value: *const u32, size: u32) -> i32;
}

#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}
#[repr(C)]
struct NcCalcSizeParams {
    rgrc: [Rect; 3],
    window_pos: *mut isize,
}

const GWLP_WNDPROC: i32 = -4;
/// `WM_NCHITTEST`：系统问「这个点算客户区还是标题栏」。
const WM_NCHITTEST: u32 = 0x0084;
/// `WM_NCLBUTTONDOWN`：标题栏上按下。
const WM_NCLBUTTONDOWN: u32 = 0x00A1;
/// `WM_SYSCOMMAND`：让系统执行「移动窗口」这类窗口命令。
const WM_SYSCOMMAND: u32 = 0x0112;
/// `SC_MOVE | 2`（2 = 用鼠标移动，不是键盘）。
const SC_MOVE_HTCAPTION: usize = 0xF012;
/// 告诉系统这是标题栏 → 交给它做原生移动 / 边缘吸附。
const HTCAPTION: isize = 2;
const WM_SYNC_CHROME: u32 = 0x8000 + 0x351;
const WM_NCCALCSIZE: u32 = 0x0083;

struct ChromeState {
    original: isize,
    color: u32,
    posts: u32,
    /// 标题带里可以拖动窗口的几何（物理像素）：高度 + 两段可拖 x 区间。
    /// 由 `set_drag_zones` 每帧同步；`None` 表示还没算过（此时整条标题带都不可拖）。
    drag: Option<DragZones>,
}

/// 标题带的可拖动几何（物理像素）。区间是半开区间 `[x0, x1)`。
#[derive(Clone, Copy, Debug)]
pub struct DragZones {
    pub title_h: f32,
    /// 品牌 + 胶囊占据的左边一段：这段全是控件，不能拖。
    pub left_end: f32,
    /// 标签条占据的区间：标签要点，不能拖。
    pub tabs: (f32, f32),
    /// 右侧工具段起点：从这儿到窗口右边全是控件。
    pub right_start: f32,
}

impl DragZones {
    /// 这个客户坐标点是否落在「可拖空白」上。
    fn is_drag_spot(&self, x: f32, y: f32) -> bool {
        if y < 0.0 || y >= self.title_h {
            return false;
        }
        (x >= self.left_end && x < self.tabs.0) || (x >= self.tabs.1 && x < self.right_start)
    }
}

fn update_chrome_state(states: &mut std::collections::HashMap<isize, ChromeState>, hwnd: isize, rgb: u32) -> bool {
    let Some(state) = states.get_mut(&hwnd) else { return false; };
    let changed = state.color != rgb;
    state.color = rgb;
    let early = state.posts < 30;
    state.posts = state.posts.saturating_add(1);
    changed || early
}

fn chrome_states() -> &'static std::sync::Mutex<std::collections::HashMap<isize, ChromeState>> {
    static STATES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<isize, ChromeState>>> =
        std::sync::OnceLock::new();
    STATES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn colorref(rgb: u32) -> u32 {
    ((rgb & 0xff) << 16) | (rgb & 0xff00) | ((rgb >> 16) & 0xff)
}

fn paint_top_inset(hwnd: isize, rgb: u32) {
    let mut rect = Rect { left: 0, top: 0, right: 0, bottom: 0 };
    let mut client = Rect { left: 0, top: 0, right: 0, bottom: 0 };
    let mut origin = Point { x: 0, y: 0 };
    unsafe {
        if GetWindowRect(hwnd, &mut rect) == 0 || GetClientRect(hwnd, &mut client) == 0
            || ClientToScreen(hwnd, &mut origin) == 0 || client.right <= 0 || client.bottom <= 0 {
            return;
        }
        let height = (origin.y - rect.top).clamp(0, rect.bottom - rect.top);
        if height == 0 { return; }
        let dc = GetWindowDC(hwnd);
        if dc == 0 { return; }
        let brush = CreateSolidBrush(colorref(rgb));
        if brush != 0 {
            let strip = Rect { left: 0, top: 0, right: rect.right - rect.left, bottom: height };
            FillRect(dc, &strip, brush);
            DeleteObject(brush);
        }
        ReleaseDC(hwnd, dc);
    }
}

unsafe extern "system" fn chrome_proc(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize {
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_SHOWWINDOW: u32 = 0x0018;
    const WM_ACTIVATEAPP: u32 = 0x001C;
    const WM_POWERBROADCAST: u32 = 0x0218;
    /// 从睡眠手动唤醒 / 自动唤醒。
    const PBT_APMRESUMESUSPEND: usize = 0x0007;
    const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;

    let restored = match msg {
        WM_SIZE if wp == 1 => {
            if !MINIMIZED.with(|set| set.borrow_mut().insert(hwnd)) { return 0; }
            false
        }
        WM_SIZE if wp == 0 || wp == 2 => MINIMIZED.with(|set| set.borrow_mut().remove(&hwnd)),
        WM_NCDESTROY => {
            MINIMIZED.with(|set| set.borrow_mut().remove(&hwnd));
            false
        }
        _ => false,
    };
    // 看门狗的两个探针：任意消息证明消息循环在转，`WM_PAINT` 证明渲染管线在出帧。
    crate::watchdog::note_message();
    if msg == WM_PAINT {
        crate::watchdog::note_paint();
    }
    // 窗口从「彻底没在画」回到前台：DirectComposition 上那一帧很可能已经没了，
    // 而 GPUI 只在**有脏标记**时才重画，于是窗口一片空白、点哪儿都不刷
    //（用户 2026-12-10：「放后台唤醒不起来，唤醒后是空白」）。
    // 这里只登记意图，真正重绘交给 `pump`（那边有 `Context`，能调 `refresh_windows`）。
    let woke = match msg {
        WM_POWERBROADCAST => wp == PBT_APMRESUMESUSPEND || wp == PBT_APMRESUMEAUTOMATIC,
        WM_SHOWWINDOW => wp == 1,
        WM_SIZE => restored,
        // WM_PAINT 也可能来自辅助窗或最小化期间，不能据此跳过激活重绘。
        WM_ACTIVATEAPP => wp != 0,
        0x0006 /* WM_ACTIVATE */ => wp & 0xffff != 0 && wp >> 16 == 0,
        0x0007 /* WM_SETFOCUS */ => true,
        _ => false,
    };
    if woke {
        WAKE_WINDOWS.with(|slot| {
            let mut windows = slot.borrow_mut();
            if !windows.contains(&hwnd) {
                windows.push(hwnd);
            }
        });
        drag_probe("wake: 这扇窗需要重绘一帧");
    }
    // 拖拽中途指针带着左键走出窗口：在这里（GPUI 还没接手这条消息、也没有任何
    // App 的可变借用在手）把这次拖拽交给系统 OLE。理由见 `handoff_if_outside`。
    if msg == WM_MOUSEMOVE && handoff_if_outside(hwnd, wp) {
        return 0;
    }
    let snapshot = {
        let states = chrome_states().lock().unwrap();
        states.get(&hwnd).map(|state| (state.original, state.color))
    };
    let Some((original, color)) = snapshot else {
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    };
    // 标题带空白 → 报 HTCAPTION，让系统认为这是标题栏（双击最大化、
    // 右键系统菜单、拖到屏幕边缘吸附全都由它接管）。
    // 控件区不报，点击照常落到 GPUI。几何由 `set_drag_zones` 每帧同步。
    if msg == WM_NCHITTEST {
        let zones = {
            let states = chrome_states().lock().unwrap();
            states.get(&hwnd).and_then(|state| state.drag)
        };
        if let Some(zones) = zones {
            let mut pt = Point { x: 0, y: 0 };
            unsafe { GetCursorPos(&mut pt) };
            if unsafe { ScreenToClient(hwnd, &mut pt) } != 0
                && zones.is_drag_spot(pt.x as f32, pt.y as f32)
            {
                return HTCAPTION;
            }
        }
    }
    // 无边框窗口的 `DefWindowProc` 不会为 HTCAPTION 启动移动循环（它只认有标题栏的
    // 窗口），所以这里自己发 `SC_MOVE`。**必须 Post 不能 Send**：移动循环会在本次
    // 消息返回之后才跑，Send 会重入 GPUI 的消息循环。
    if msg == WM_NCLBUTTONDOWN && wp == HTCAPTION as usize {
        let draggable = {
            let states = chrome_states().lock().unwrap();
            states.get(&hwnd).is_some_and(|state| state.drag.is_some())
        };
        if draggable {
            unsafe { PostMessageW(hwnd, WM_SYSCOMMAND, SC_MOVE_HTCAPTION, 0); }
            return 0;
        }
    }
    // 只拆除仍处于链顶的自身 hook，不能覆盖后来安装的窗口过程。
    // 原过程可能重入消息处理，所有 Win32 调用均在状态锁之外执行。
    if msg == WM_NCDESTROY {
        unsafe {
            if GetWindowLongPtrW(hwnd, GWLP_WNDPROC) == chrome_proc as WndProc as isize {
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, original);
            }
        }
    }
    // 最大化时 Windows 把窗口矩形向外扩出 `frame_thickness`（175% 下 12px）。
    // 那条非客户区在 DirectComposition 下透出桌面，看着就是一条脏色边。
    // 最大化没有缩放需求，直接把客户区改成显示器工作区，整窗归界面。
    // 普通窗口：GPUI 在 Win11 上会给顶部留 round(dpi/96) 的非客户区（100% 下 1px、
    // 175% 下 2px）。那一条在 DirectComposition 下透出桌面，就是用户看到的「上边」。
    // 把这一条让给客户区，界面自己的底色会盖住它。
    // 全屏：窗口矩形整块归客户区。不然那一圈 11px 的缩放边框还在，屏幕最下 / 最右会
    // 漏一条桌面（任务栏就在那条里，看起来就是「全屏了开始菜单还露着」）。
    if msg == WM_NCCALCSIZE && wp != 0 && is_fullscreen(hwnd) {
        let result = unsafe { CallWindowProcW(original, hwnd, msg, wp, lp) };
        {
            let mut info = MonitorInfo {
                size: std::mem::size_of::<MonitorInfo>() as u32,
                monitor: Rect::default(),
                work: Rect::default(),
                flags: 0,
            };
            let monitor = unsafe { MonitorFromWindow(hwnd, 2) };
            if monitor != 0 && unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
                unsafe { (*(lp as *mut NcCalcSizeParams)).rgrc[0] = info.monitor; }
            }
        }
        return result;
    }
    if msg == WM_NCCALCSIZE && wp != 0 && !is_zoomed(hwnd) {
        let result = unsafe { CallWindowProcW(original, hwnd, msg, wp, lp) };
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let inset = (dpi as f32 / 96.0).round().max(1.0) as i32;
        unsafe { (*(lp as *mut NcCalcSizeParams)).rgrc[0].top -= inset; }
        return result;
    }
    // 最大化：客户区改成整块工作区（不含任务栏），同上——把边框那条让给界面。
    if msg == WM_NCCALCSIZE && wp != 0 && is_zoomed(hwnd) {
        let result = unsafe { CallWindowProcW(original, hwnd, msg, wp, lp) };
        {
            let mut info = MonitorInfo {
                size: std::mem::size_of::<MonitorInfo>() as u32,
                monitor: Rect { left: 0, top: 0, right: 0, bottom: 0 },
                work: Rect { left: 0, top: 0, right: 0, bottom: 0 },
                flags: 0,
            };
            let monitor = unsafe { MonitorFromWindow(hwnd, 2) };
            if monitor != 0 && unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
                let work = Rect { left: info.work.left, top: info.work.top, right: info.work.right, bottom: info.work.bottom };
                unsafe { (*(lp as *mut NcCalcSizeParams)).rgrc[0] = work; }
            }
        }
        return result;
    }
    if msg == WM_SYNC_CHROME {
        let rgb = color;
        let color = colorref(rgb);
        // Windows 11 有效；老系统返回失败，忽略即可。
        unsafe { DwmSetWindowAttribute(hwnd, 34, &color, 4); }
        paint_top_inset(hwnd, rgb);
        return 0;
    }
    let result = unsafe { CallWindowProcW(original, hwnd, msg, wp, lp) };
    if msg == WM_NCDESTROY {
        let mut states = chrome_states().lock().unwrap();
        if states.get(&hwnd).is_some_and(|state| state.original == original) {
            states.remove(&hwnd);
        }
        return result;
    }
    // NC paint / activation / size / move 都会重画边框。
    if matches!(msg, 0x85 | 0x86 | 0x05 | 0x47) {
        paint_top_inset(hwnd, color);
    }
    result
}

/// Resolve this GPUI window, not whichever process owns the foreground.
/// Only posts a native message: never re-enters GPUI from inside render.
pub fn sync_chrome(window: &gpui::Window, rgb: u32) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = HasWindowHandle::window_handle(window) else { return; };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else { return; };
    let hwnd = handle.hwnd.get();
    let installed = chrome_states().lock().unwrap().contains_key(&hwnd);
    if !installed {
        let previous = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, chrome_proc as WndProc as isize) };
        if previous != 0 {
            chrome_states().lock().unwrap().insert(hwnd, ChromeState { original: previous, color: rgb, posts: 0, drag: None });
            unsafe {
                // 窗口四角跟随卡片圆角；系统那条 1px 深色边框尽量关掉。
                let round: u32 = 2; // DWMWCP_ROUND
                DwmSetWindowAttribute(hwnd, 33, &round, 4);
                let none: u32 = 0xFFFF_FFFE; // DWMWA_COLOR_NONE
                DwmSetWindowAttribute(hwnd, 34, &none, 4);
            }
        }
    }
    let should_post = {
        let mut states = chrome_states().lock().unwrap();
        update_chrome_state(&mut states, hwnd, rgb)
    };
    if should_post {
        unsafe { PostMessageW(hwnd, WM_SYNC_CHROME, 0, 0); }
    }
}

#[cfg(test)]
mod chrome_tests {
    use super::*;

    #[test]
    fn chrome_updates_are_isolated_and_stop_after_initial_frames() {
        let mut states = std::collections::HashMap::new();
        states.insert(11, ChromeState { original: 101, color: 0x123456, posts: 0, drag: None });
        states.insert(22, ChromeState { original: 202, color: 0xabcdef, posts: 0, drag: None });
        for _ in 0..30 {
            assert!(update_chrome_state(&mut states, 11, 0x123456));
        }
        assert!(!update_chrome_state(&mut states, 11, 0x123456));
        assert_eq!(states[&22].posts, 0);
        assert_eq!(states[&22].color, 0xabcdef);
        assert_eq!(states[&22].original, 202);
        assert!(update_chrome_state(&mut states, 11, 0x654321));
        assert!(update_chrome_state(&mut states, 22, 0xabcdef));
        assert!(!update_chrome_state(&mut states, 33, 0));
        states.get_mut(&11).unwrap().posts = u32::MAX;
        assert!(!update_chrome_state(&mut states, 11, 0x654321));
        assert_eq!(states[&11].posts, u32::MAX);
    }

    unsafe extern "system" fn probe_original(_: isize, _: u32, _: usize, _: isize) -> isize {
        // 不在 FFI 回调里断言；把锁是否已释放作为返回值交给测试断言。
        if chrome_states().try_lock().is_ok() { 731 } else { -731 }
    }

    /// 睡眠唤醒 / 还原 / 长时间后台切回必须打一次「需要整帧重绘」，
    /// 否则 GPUI 没有脏标记就不 draw + present，窗口会一直空白。
    #[test]
    fn wake_messages_request_a_full_repaint() {
        let _ = take_wake_windows(); // 清掉残留
        let hwnd = -733; // 无效句柄：`PostMessage` 会失败，但登记必须发生
        unsafe { chrome_proc(hwnd, 0x0218, 0x0012, 0) }; // WM_POWERBROADCAST / 自动唤醒
        assert_eq!(take_wake_windows(), vec![hwnd], "睡眠唤醒后必须重绘一帧");
        assert!(take_wake_windows().is_empty(), "读一次就清");

        unsafe { chrome_proc(hwnd, 0x0018, 1, 0) }; // WM_SHOWWINDOW 显示
        assert_eq!(take_wake_windows(), vec![hwnd], "最小化还原后必须重绘一帧");

        unsafe { chrome_proc(hwnd, 0x0018, 0, 0) }; // WM_SHOWWINDOW 隐藏
        assert!(take_wake_windows().is_empty(), "隐藏不该触发");
        for restore in [0, 2] {
            unsafe {
                chrome_proc(hwnd, WM_SIZE, 1, 0);
                chrome_proc(hwnd, WM_SIZE, 1, 0);
                chrome_proc(hwnd, WM_SIZE, restore, 0);
            }
            assert_eq!(take_wake_windows(), vec![hwnd]);
            unsafe { chrome_proc(hwnd, WM_SIZE, 0, 0) };
            assert!(take_wake_windows().is_empty(), "补发尺寸不能触发唤醒循环");
        }
        unsafe { chrome_proc(hwnd, 0x001c, 1, 0) };
        assert_eq!(take_wake_windows(), vec![hwnd]);
        unsafe { chrome_proc(hwnd, 0x0218, 0x0004, 0) }; // PBT_APMSUSPEND
        assert!(take_wake_windows().is_empty(), "进入睡眠不该触发");
    }

    #[test]
    fn chrome_proc_forwards_without_lock_and_cleans_destroyed_state() {
        // 使用无效句柄和自定义原过程，不创建窗口、不移动鼠标、不抢焦点。
        let hwnd = -731;
        chrome_states().lock().unwrap().insert(hwnd, ChromeState {
            drag: None,
            original: probe_original as WndProc as isize, color: 0, posts: 30,
        });
        assert_eq!(unsafe { chrome_proc(hwnd, 0x8001, 0, 0) }, 731);
        assert!(chrome_states().lock().unwrap().contains_key(&hwnd));
        assert_eq!(unsafe { chrome_proc(hwnd, 0x0082, 0, 0) }, 731);
        assert!(!chrome_states().lock().unwrap().contains_key(&hwnd));
    }
    #[test]
    fn drag_spot_only_covers_blank_title_areas() {
        // 与真实布局同量级：标题带 38 逻辑 = 57 物理 @1.5。
        let z = super::DragZones {
            title_h: 57.0,
            left_end: 168.0,
            tabs: (375.0, 810.0),
            right_start: 1800.0,
        };
        // 品牌右侧空白 / 标签右侧空白 → 可以拖
        assert!(z.is_drag_spot(200.0, 27.0));
        assert!(z.is_drag_spot(900.0, 27.0));
        // 品牌段 / 标签段 / 右侧工具段 → 控件，不能拖
        assert!(!z.is_drag_spot(100.0, 27.0));
        assert!(!z.is_drag_spot(500.0, 27.0));
        assert!(!z.is_drag_spot(1900.0, 27.0));
        // 标题带之外（内容区 / 负坐标）一律不算
        assert!(!z.is_drag_spot(200.0, 57.0));
        assert!(!z.is_drag_spot(200.0, -1.0));
    }

    #[test]
    fn native_color_preserves_rgb_channels() {
        assert_eq!(super::colorref(0x232323), 0x232323);
        assert_eq!(super::colorref(0xecedef), 0xefedec);
    }
}

/// 每帧同步「标题带哪几段可以拖」。几何用物理像素，由 `main.rs` 按 DPI 算好传进来。
///
/// 只改状态、不碰窗口过程，可以从 `render` 里直接调。
pub fn set_drag_zones(window: &gpui::Window, zones: DragZones) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = HasWindowHandle::window_handle(window) else { return; };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else { return; };
    let hwnd = handle.hwnd.get();
    if let Some(state) = chrome_states().lock().unwrap().get_mut(&hwnd) {
        state.drag = Some(zones);
    }
}
