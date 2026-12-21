//! Windows 原生屏幕吸管：独立顶层放大镜，不隐藏 Cubby 的窗口。
// 屏幕坐标必须是 Win32 的 POINT / RECT；不能用 GPUI 的 Point<T> 泛型几何类型。
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Point { x: i32, y: i32 }
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Rect { left: i32, top: i32, right: i32, bottom: i32 }
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

static PICKING: AtomicBool = AtomicBool::new(false);
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static COLOR: AtomicU32 = AtomicU32::new(0);
static ARMED: AtomicBool = AtomicBool::new(false);
static DONE: AtomicBool = AtomicBool::new(false);
static DPI: AtomicU32 = AtomicU32::new(96);
static RESULT: std::sync::Mutex<Option<Option<u32>>> = std::sync::Mutex::new(None);

#[repr(C)]
struct WndClass { style: u32, proc: usize, cls_extra: i32, wnd_extra: i32, instance: isize, icon: isize, cursor: isize, background: isize, menu: *const u16, class: *const u16 }
#[repr(C)]
struct Msg { hwnd: isize, message: u32, wparam: usize, lparam: isize, time: u32, point: Point, private: u32 }
#[repr(C)]
struct KeyboardHook { vk: u32, scan: u32, flags: u32, time: u32, extra: usize }
#[repr(C)]
struct MouseHook { point: Point, data: u32, flags: u32, time: u32, extra: usize }

#[link(name = "kernel32")]
unsafe extern "system" {
    // 自定义窗口类必须归属到当前 exe 的模块实例；传 NULL 时 Windows 会拒绝注册。
    fn GetModuleHandleW(name: *const u16) -> isize;
}
#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(class: *const WndClass) -> u16;
    fn CreateWindowExW(ex: u32, class: *const u16, title: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32, parent: isize, menu: isize, instance: isize, param: *const core::ffi::c_void) -> isize;
    fn DefWindowProcW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize;
    fn DestroyWindow(hwnd: isize) -> i32;
    fn SetCapture(hwnd: isize) -> isize;
    fn ReleaseCapture() -> i32;
    fn GetCursorPos(point: *mut Point) -> i32;
    fn GetAsyncKeyState(key: i32) -> i16;
    fn GetSystemMetrics(index: i32) -> i32;
    fn SetThreadDpiAwarenessContext(context: isize) -> isize;
    fn GetDpiForSystem() -> u32;
    fn LoadCursorW(instance: isize, name: *const u16) -> isize;
    fn SetTimer(hwnd: isize, id: usize, ms: u32, callback: usize) -> usize;
    fn KillTimer(hwnd: isize, id: usize) -> i32;
    fn GetDC(hwnd: isize) -> isize;
    fn ReleaseDC(hwnd: isize, dc: isize) -> i32;
    fn PostMessageW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> i32;
    fn SetWindowsHookExW(id: i32, callback: usize, instance: isize, thread: u32) -> isize;
    fn UnhookWindowsHookEx(hook: isize) -> i32;
    fn CallNextHookEx(hook: isize, code: i32, wp: usize, lp: isize) -> isize;
    fn PeekMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn ShowWindow(hwnd: isize, command: i32) -> i32;
    fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
    fn UpdateWindow(hwnd: isize) -> i32;
}
#[link(name = "gdi32")]
unsafe extern "system" {
    fn GetPixel(dc: isize, x: i32, y: i32) -> u32;
    fn CreateCompatibleDC(dc: isize) -> isize;
    fn DeleteDC(dc: isize) -> i32;
    fn CreateCompatibleBitmap(dc: isize, w: i32, h: i32) -> isize;
    fn SelectObject(dc: isize, object: isize) -> isize;
    fn DeleteObject(object: isize) -> i32;
    fn StretchBlt(dst: isize, x: i32, y: i32, w: i32, h: i32, src: isize, sx: i32, sy: i32, sw: i32, sh: i32, op: u32) -> i32;
    fn CreateSolidBrush(color: u32) -> isize;
    fn FillRect(dc: isize, rect: *const Rect, brush: isize) -> i32;
    fn SetStretchBltMode(dc: isize, mode: i32) -> i32;
    fn CreateFontW(height: i32, width: i32, escapement: i32, orientation: i32, weight: i32, italic: u32, underline: u32, strike: u32, charset: u32, output: u32, clip: u32, quality: u32, pitch: u32, face: *const u16) -> isize;
    fn SetTextColor(dc: isize, color: u32) -> u32;
    fn SetBkMode(dc: isize, mode: i32) -> i32;
    fn TextOutW(dc: isize, x: i32, y: i32, text: *const u16, length: i32) -> i32;
}

const WIDTH: i32 = 254;
const HEIGHT: i32 = 298;
const GRID: i32 = 15;
const CELL: i32 = 14;
const WM_CANCEL: u32 = 0x8000 + 771;

fn scale() -> f32 { DPI.load(Ordering::SeqCst) as f32 / 96.0 }
fn px(base: i32) -> i32 { (base as f32 * scale()).round() as i32 }
fn size() -> (i32, i32) { (px(WIDTH), px(HEIGHT)) }

fn rgb(color: u32) -> u32 { (color >> 16) | (color & 0xff00) | ((color & 0xff) << 16) }
fn fill(dc: isize, rect: Rect, color: u32) {
    unsafe { let brush = CreateSolidBrush(rgb(color)); FillRect(dc, &rect, brush); DeleteObject(brush); }
}
fn text(dc: isize, font: isize, x: i32, y: i32, value: &str, color: u32) {
    let wide: Vec<u16> = value.encode_utf16().collect();
    unsafe { SelectObject(dc, font); SetTextColor(dc, rgb(color)); SetBkMode(dc, 1); TextOutW(dc, x, y, wide.as_ptr(), wide.len() as i32); }
}
fn position(p: Point) -> (i32, i32) {
    unsafe {
        let (vx, vy) = (GetSystemMetrics(76), GetSystemMetrics(77));
        let (vw, vh) = (GetSystemMetrics(78), GetSystemMetrics(79));
        let (w, h) = size();
        let offset = px(24);
        let mut x = p.x + offset;
        let mut y = p.y + offset;
        if x + w > vx + vw { x = p.x - w - offset; }
        if y + h > vy + vh { y = p.y - h - offset; }
        (x.max(vx), y.max(vy))
    }
}
fn draw(hwnd: isize) {
    unsafe {
        let mut p = Point::default();
        GetCursorPos(&mut p);
        let (x, y) = position(p);
        let (w, h) = size();
        let pad = px(12);
        let cell = px(CELL);
        SetWindowPos(hwnd, 0, x, y, 0, 0, 0x1 | 0x4 | 0x10);
        let dc = GetDC(hwnd);
        let mem = CreateCompatibleDC(dc);
        let bitmap = CreateCompatibleBitmap(dc, w, h);
        let old = SelectObject(mem, bitmap);
        fill(mem, Rect { left: 0, top: 0, right: w, bottom: h }, 0x20242a);
        let screen = GetDC(0);
        // 浮层落在取样区域时暂时藏起来，避免放大镜读到自己的像素。
        let source = Rect { left: p.x - GRID / 2, top: p.y - GRID / 2, right: p.x + GRID / 2 + 1, bottom: p.y + GRID / 2 + 1 };
        let panel = Rect { left: x, top: y, right: x + w, bottom: y + h };
        let intersects = source.left < panel.right && source.right > panel.left && source.top < panel.bottom && source.bottom > panel.top;
        if intersects { ShowWindow(hwnd, 0); UpdateWindow(hwnd); }
        SetStretchBltMode(mem, 3);
        StretchBlt(mem, pad, pad, GRID * cell, GRID * cell, screen, source.left, source.top, GRID, GRID, 0x00cc0020);
        COLOR.store(rgb(GetPixel(screen, p.x, p.y)), Ordering::SeqCst);
        if intersects { ShowWindow(hwnd, 8); }
        ReleaseDC(0, screen);
        for i in 0..=GRID {
            fill(mem, Rect { left: pad + i * cell, top: pad, right: pad + i * cell + px(1), bottom: pad + GRID * cell }, 0x363b43);
            fill(mem, Rect { left: pad, top: pad + i * cell, right: pad + GRID * cell, bottom: pad + i * cell + px(1) }, 0x363b43);
        }
        let color = COLOR.load(Ordering::SeqCst);
        let c = pad + (GRID / 2) * cell;
        fill(mem, Rect { left: c - px(2), top: c - px(2), right: c + cell + px(2), bottom: c + cell + px(2) }, 0xffffff);
        fill(mem, Rect { left: c, top: c, right: c + cell, bottom: c + cell }, color);
        let face: Vec<u16> = "Microsoft YaHei UI\0".encode_utf16().collect();
        let font = CreateFontW(px(17), 0, 0, 0, 400, 0, 0, 0, 134, 0, 0, 5, 0, face.as_ptr());
        let small = CreateFontW(px(15), 0, 0, 0, 400, 0, 0, 0, 134, 0, 0, 5, 0, face.as_ptr());
        let (r, g, b) = ((color >> 16) & 255, (color >> 8) & 255, color & 255);
        fill(mem, Rect { left: pad, top: px(230), right: px(48), bottom: px(254) }, color);
        let hex = format!("#{color:06X}");
        text(mem, font, px(58), px(230), &hex, 0xf1f3f5);
        text(mem, small, px(158), px(233), &format!("{r}, {g}, {b}"), 0xb5bdc8);
        text(mem, small, pad, px(269), "左键确认 · 右键 / Esc 取消", 0x8d97a5);
        StretchBlt(dc, 0, 0, w, h, mem, 0, 0, w, h, 0x00cc0020);
        SelectObject(mem, old); DeleteObject(font); DeleteObject(small); DeleteObject(bitmap); DeleteDC(mem); ReleaseDC(hwnd, dc);
    }
}
unsafe extern "system" fn keyboard(code: i32, wp: usize, lp: isize) -> isize {
    if code >= 0 && (wp == 0x100 || wp == 0x104) {
        let data = unsafe { &*(lp as *const KeyboardHook) };
        if data.vk == 0x1b {
            let hwnd = WINDOW.load(Ordering::SeqCst);
            if hwnd != 0 { unsafe { PostMessageW(hwnd, WM_CANCEL, 0, 0); } }
            return 1;
        }
    }
    unsafe { CallNextHookEx(0, code, wp, lp) }
}
unsafe extern "system" fn mouse(code: i32, wp: usize, lp: isize) -> isize {
    if code >= 0 {
        let data = unsafe { &*(lp as *const MouseHook) };
        match wp {
            // 左键按下：钩子直接吃掉事件，底下正在用的软件不会收到这次点击。
            0x0201 => {
                if ARMED.load(Ordering::SeqCst) {
                    // 点在浮层自己身上时，就是确认当前预览颜色（不能取到浮层自己的像素）。
                    let (px_w, px_h) = size();
                    let (x, y) = position(data.point);
                    let over_panel = data.point.x >= x && data.point.x < x + px_w && data.point.y >= y && data.point.y < y + px_h;
                    if over_panel {
                        finish(Some(COLOR.load(Ordering::SeqCst)));
                    } else {
                        let dc = unsafe { GetDC(0) };
                        let color = unsafe { GetPixel(dc, data.point.x, data.point.y) };
                        unsafe { ReleaseDC(0, dc) };
                        if color != 0xffff_ffff {
                            COLOR.store(rgb(color), Ordering::SeqCst);
                            finish(Some(COLOR.load(Ordering::SeqCst)));
                        } else {
                            finish(None);
                        }
                    }
                    let hwnd = WINDOW.load(Ordering::SeqCst);
                    if hwnd != 0 { unsafe { PostMessageW(hwnd, 0x0010, 0, 0); } }
                }
                return 1;
            }
            // 右键取消，同样吞掉，避免弹出下层软件的右键菜单。
            0x0204 => {
                finish(None);
                let hwnd = WINDOW.load(Ordering::SeqCst);
                if hwnd != 0 { unsafe { PostMessageW(hwnd, 0x0010, 0, 0); } }
                return 1;
            }
            // 抬起也吞掉：只吞按下会让下层软件收到一次「悬空松开」。
            0x0202 | 0x0205 => return 1,
            _ => {}
        }
    }
    unsafe { CallNextHookEx(0, code, wp, lp) }
}
unsafe extern "system" fn procedure(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize {
    match msg {
        0x0200 => { draw(hwnd); 0 }
        0x0113 => {
            if !ARMED.load(Ordering::SeqCst) && unsafe { GetAsyncKeyState(1) } >= 0 {
                ARMED.store(true, Ordering::SeqCst);
            }
            draw(hwnd); 0
        }
        // 鼠标钩子没装上时的兜底：窗口自己也能收点击。
        0x0201 if ARMED.load(Ordering::SeqCst) => {
            finish(Some(COLOR.load(Ordering::SeqCst)));
            unsafe { DestroyWindow(hwnd); } 0
        }
        0x0204 | WM_CANCEL => { finish(None); unsafe { DestroyWindow(hwnd); } 0 }
        0x0002 => { WINDOW.store(0, Ordering::SeqCst); 0 }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
fn finish(value: Option<u32>) {
    if DONE.swap(true, Ordering::SeqCst) { return; }
    if let Ok(mut slot) = RESULT.lock() { *slot = Some(value); }
}

pub fn start() -> bool {
    if PICKING.swap(true, Ordering::SeqCst) { return false; }
    DONE.store(false, Ordering::SeqCst);
    if let Ok(mut slot) = RESULT.lock() { *slot = None; }
    if std::thread::Builder::new().name("screen-eyedropper".into()).spawn(run).is_err() {
        PICKING.store(false, Ordering::SeqCst);
        return false;
    }
    true
}
pub fn cancel() {
    let hwnd = WINDOW.load(Ordering::SeqCst);
    if hwnd != 0 { unsafe { PostMessageW(hwnd, WM_CANCEL, 0, 0); } } else { finish(None); }
}
pub fn take() -> Option<Option<u32>> { RESULT.lock().ok().and_then(|mut slot| slot.take()) }

fn pump() {
    let mut msg: Msg = unsafe { std::mem::zeroed() };
    loop {
        let more = unsafe { PeekMessageW(&mut msg, 0, 0, 0, 1) } != 0;
        if !more { break; }
        if msg.message == 0x0012 { break; }
        unsafe { TranslateMessage(&msg); DispatchMessageW(&msg); }
    }
}

fn run() {
    unsafe {
        // 取色的坐标、放大镜尺寸、字体全部按物理像素算。新线程默认是 96 DPI，
        // 不设成 Per-Monitor 会被系统按 150%/200% 缩放：浮层缩水、点击坐标也跟着错位。
        let _ = SetThreadDpiAwarenessContext(-4 /* PER_MONITOR_AWARE_V2 */);
        let dpi = GetDpiForSystem();
        DPI.store(if dpi >= 48 { dpi } else { 96 }, Ordering::SeqCst);
        COLOR.store(0, Ordering::SeqCst);
        ARMED.store(GetAsyncKeyState(1) >= 0, Ordering::SeqCst);
        let name: Vec<u16> = "CubbyScreenEyedropper\0".encode_utf16().collect();
        let title: Vec<u16> = "屏幕取色 · 左键确认 / 右键或 Esc 取消\0".encode_utf16().collect();
        let module = GetModuleHandleW(std::ptr::null());
        let key_hook = SetWindowsHookExW(13 /* WH_KEYBOARD_LL */, keyboard as usize, 0, 0);
        // 全屏吸管的关键：鼠标钩子把点击从**任何软件**手里拦下来。只靠窗口捕获不够 ——
        // 浮层只有两百多像素宽，点在别处时下层程序会先接到这次点击。
        let mouse_hook = SetWindowsHookExW(14 /* WH_MOUSE_LL */, mouse as usize, 0, 0);
        let cursor = LoadCursorW(0, 32515 as *const u16); // IDC_CROSS
        let class = WndClass { style: 0, proc: procedure as usize, cls_extra: 0, wnd_extra: 0, instance: module, icon: 0, cursor, background: 0, menu: std::ptr::null(), class: name.as_ptr() };
        RegisterClassW(&class);
        let mut p = Point::default(); GetCursorPos(&mut p);
        let (x, y) = position(p);
        let (w, h) = size();
        // 无边框、置顶、不进任务栏、不抢焦点；**不要开 WS_EX_LAYERED**（没设颜色键/
        // alpha 的层窗口在部分机器上不绘制内容）。
        let hwnd = CreateWindowExW(0x8 | 0x80 | 0x8000000, name.as_ptr(), title.as_ptr(), 0x80000000, x, y, w, h, 0, 0, module, std::ptr::null());
        if hwnd == 0 {
            // 浮层建不出来也别让吸管失效：钩子仍然能拦点击、取屏幕颜色，
            // 只是没有放大镜预览（受限桌面 / 远程会话下的兜底）。
            if mouse_hook != 0 {
                loop {
                    pump();
                    if DONE.load(Ordering::SeqCst) { break; }
                    if GetAsyncKeyState(0x1b) < 0 { finish(None); break; }
                    std::thread::sleep(std::time::Duration::from_millis(8));
                }
            }
            finish(None);
            if key_hook != 0 { UnhookWindowsHookEx(key_hook); }
            if mouse_hook != 0 { UnhookWindowsHookEx(mouse_hook); }
            PICKING.store(false, Ordering::SeqCst);
            return;
        }
        WINDOW.store(hwnd, Ordering::SeqCst);
        ShowWindow(hwnd, 8); UpdateWindow(hwnd); SetCapture(hwnd); SetTimer(hwnd, 1, 25, 0);
        draw(hwnd);
        // `PeekMessageW` 在没有消息时返回 0，**不能拿它当循环条件** —— 浮层建好后
        // 第一帧通常还没有消息，旧写法会立刻退出、把窗口销毁，表现就是「点了没反应」。
        // 这里一直泵到窗口关闭或已经取到结果；没消息就小睡 8ms。
        loop {
            pump();
            if WINDOW.load(Ordering::SeqCst) == 0 || DONE.load(Ordering::SeqCst) { break; }
            // 键盘钩子万一没装上（受限环境），Esc 也要能退出。
            if GetAsyncKeyState(0x1b) < 0 { cancel(); }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        KillTimer(hwnd, 1); ReleaseCapture();
        if WINDOW.swap(0, Ordering::SeqCst) != 0 { finish(None); DestroyWindow(hwnd); }
        if key_hook != 0 { UnhookWindowsHookEx(key_hook); }
        if mouse_hook != 0 { UnhookWindowsHookEx(mouse_hook); }
        PICKING.store(false, Ordering::SeqCst);
    }
}
