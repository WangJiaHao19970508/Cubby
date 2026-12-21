//! 界面线程看门狗：确认「界面线程还在转」，卡住时先催、催不回来就自愈重启。
//!
//! 用户 2026-12-10：「放后台时间长了，再唤醒就起不来了」（进程还在、窗口点不动，
//! 只能任务管理器杀）。这类假死分两种，症状从外面看一模一样：
//!
//! - **消息循环死了**：界面线程卡在某个同步调用里（OLE 拖放模态循环、睡眠后失效的
//!   目录句柄、拿不到的锁……），`GetMessage` 再也不转。
//! - **渲染管线死了**：消息循环还在，但显卡设备丢失后没恢复成功 / vsync 线程停了，
//!   窗口永远不再画一帧 —— 看着就是「点不动」。
//!
//! 两种都靠**独立线程**盯着（看门狗自己不用 GPUI、不碰界面线程的任何状态）：
//!
//! 1. `beat()`：`pump` 每拍打一次心跳，证明界面线程的任务队列还在跑。
//! 2. `note_paint()`：窗口过程每次收到 `WM_PAINT` 打一次 —— GPUI 的 vsync 线程每帧
//!    都会 `RedrawWindow`，所以**只要窗口活着，`WM_PAINT` 就该源源不断**。它断了
//!    说明消息循环或渲染管线至少有一个死了。
//! 3. `note_message()`：任意消息，证明消息循环在转（用来区分上面两种）。
//!
//! 判定到「卡住」之后：先给每扇窗补 `WM_PAINT` 催一次；仍然不动并且窗口确实可见、
//! 没人正在拖放，就记现场日志、拉起新实例（等旧进程退出后再接管单实例锁）、
//! 把自己 `TerminateProcess` 掉。
//!
//! 休眠 / 挂起回来不算卡死：看门狗自己这一拍如果睡了很久（>5s），说明整个进程
//! 都被冻结过，直接跳过这一轮，不记违规。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 界面线程此刻在做什么。卡住时写进 `watchdog.log`，好知道是死在哪一步。
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    Idle = 0,
    Pump = 1,
    Reload = 2,
    Watch = 3,
    Save = 4,
    Render = 5,
    Drop = 6,
    Other = 7,
}

const STAGE_NAMES: [&str; 8] = ["idle", "pump", "reload", "watch", "save", "render", "drop", "other"];

static BOOT: OnceLock<Instant> = OnceLock::new();

fn now_ms() -> u64 {
    BOOT.get_or_init(Instant::now).elapsed().as_millis() as u64
}

static LAST_BEAT: AtomicU64 = AtomicU64::new(0);
static LAST_MSG: AtomicU64 = AtomicU64::new(0);
static LAST_PAINT: AtomicU64 = AtomicU64::new(0);
static STAGE: AtomicU8 = AtomicU8::new(0);
/// 已知的长阻塞计数（OLE 拖放的模态循环等）。> 0 时不算卡死。
static MODAL: AtomicU32 = AtomicU32::new(0);
static QUITTING: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
/// 当前目录：自愈重启时原样交给新实例，免得醒来停在别的地方。
static CURRENT_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// 心跳超过这么久没更新 → 界面线程的任务队列停了。
const BEAT_STALL_MS: u64 = 4_000;
/// 窗口在前台时，`WM_PAINT` 超过这么久没来 → 消息循环或渲染管线死了。
const PAINT_STALL_MS: u64 = 8_000;
/// 催了还不动、拖到这么久就自愈重启。
const RESTART_MS: u64 = 30_000;
/// 两次自愈重启的最小间隔：防止「启动就卡 → 重启 → 又卡」无限循环。
const RESTART_COOLDOWN_SECS: u64 = 300;
/// 看门狗自己这一拍睡了超过这么久 → 进程 / 机器被冻结过，这一轮不算违规。
const FROZEN_TICK_MS: u64 = 5_000;

pub fn beat() {
    LAST_BEAT.store(now_ms(), Ordering::Relaxed);
}

pub fn note_message() {
    LAST_MSG.store(now_ms(), Ordering::Relaxed);
}

pub fn note_paint() {
    LAST_PAINT.store(now_ms(), Ordering::Relaxed);
}

pub fn stage(stage: Stage) {
    STAGE.store(stage as u8, Ordering::Relaxed);
}

pub fn enter_modal() {
    MODAL.fetch_add(1, Ordering::SeqCst);
}

pub fn leave_modal() {
    // 饱和减：多 leave 一次（比如拖放中途进程状态被重置）不能把计数下溢成天文数字，
    // 否则看门狗会永远认为「正在模态里」而不再监控。
    let _ = MODAL.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| Some(value.saturating_sub(1)));
}

pub fn mark_quitting() {
    QUITTING.store(true, Ordering::SeqCst);
}

pub fn set_current_dir(path: PathBuf) {
    if let Ok(mut slot) = CURRENT_DIR.lock() {
        *slot = Some(path);
    }
}

fn config_root() -> PathBuf {
    let root = crate::backend::configured_root()
        .unwrap_or_else(|| std::env::temp_dir().join("cubby-gpui-noconfig"));
    let _ = std::fs::create_dir_all(&root);
    root
}

fn log_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| config_root().join("watchdog.log")).clone()
}

fn restart_marker() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| config_root().join("watchdog.restart")).clone()
}

fn log(text: &str) {
    use std::io::Write;
    let line = format!("[{:>9}ms] {text}", now_ms());
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(log_path()) {
        let _ = writeln!(file, "{line}");
    }
}

/// 本地时间 `YYYY-MM-DD HH:MM:SS`（不引 chrono，直接问系统）。
fn local_stamp() -> String {
    let mut local = LocalTime { year: 0, month: 0, day_of_week: 0, day: 0, hour: 0, minute: 0, second: 0, millis: 0 };
    unsafe {
        GetLocalTime(&mut local);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        local.year, local.month, local.day, local.hour, local.minute, local.second, local.millis
    )
}

/// 把 panic 写进 `<配置根>/crash.log`。
///
/// 这个 exe 是 GUI 子系统、没有控制台：默认的 panic 输出**直接丢掉**，进程就那么
/// 无声消失，Windows 事件日志里也不会有 Application Error（panic 不是访问违规，
/// 没人写 WER 报告）。用户看到的就是「莫名其妙崩了，日志里什么都没有」
/// （2026-12-10 现场：`watchdog.log` 只有两次「看门狗启动」、没有任何卡死记录）。
///
/// 所以这里兜住每一处 panic：时间、版本、线程名、位置、消息、当时的 stage /
/// 心跳年龄，再加一份 backtrace。只有真的 panic 时才写，平时零开销。
pub fn install_crash_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|text| (*text).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "（无法读取 panic 消息）".to_string());
        let location = info
            .location()
            .map(|at| format!("{}:{}:{}", at.file(), at.line(), at.column()))
            .unwrap_or_else(|| "位置未知".to_string());
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("（未命名线程）");
        let beat_age = now_ms().saturating_sub(LAST_BEAT.load(Ordering::Relaxed));
        let stage = STAGE_NAMES[(STAGE.load(Ordering::Relaxed) as usize).min(STAGE_NAMES.len() - 1)];
        let backtrace = std::backtrace::Backtrace::force_capture();
        let report = format!(
            "\n==== Cubby {} panic ====\n时间: {}\n线程: {thread}\n位置: {location}\n\
             stage: {stage}  beat={beat_age}ms\n消息: {message}\nbacktrace:\n{backtrace}\n",
            env!("CARGO_PKG_VERSION"),
            local_stamp(),
        );
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(config_root().join("crash.log"))
        {
            let _ = writeln!(file, "{report}");
            let _ = file.flush();
        }
        // 原来的 hook 也照跑：调试构建里控制台仍然能看到，别把默认行为吞掉。
        previous(info);
    }));
}

/// 起看门狗线程。重复调用只生效一次；`CUBBY_WATCHDOG=off` 可以整个关掉。
pub fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    if std::env::var_os("CUBBY_WATCHDOG").is_some_and(|value| value == "off") {
        return;
    }
    beat();
    note_message();
    note_paint();
    if std::thread::Builder::new()
        .name("cubby-watchdog".into())
        .spawn(run)
        .is_err()
    {
        log("看门狗线程起不来，放弃监控");
    }
}

fn run() {
    // 看门狗不能被后台解码线程挤掉：它要是也被饿着，卡死就永远发现不了。
    unsafe {
        SetThreadPriority(GetCurrentThread(), 1 /* THREAD_PRIORITY_ABOVE_NORMAL */);
    }
    log(&format!("看门狗启动（Cubby {}）", env!("CARGO_PKG_VERSION")));
    let mut strikes = 0u32;
    let mut stall_since = 0u64;
    let mut last_log = 0u64;
    let mut last_tick = now_ms();
    loop {
        std::thread::sleep(Duration::from_millis(1000));
        let now = now_ms();
        let tick_gap = now.saturating_sub(last_tick);
        last_tick = now;
        if QUITTING.load(Ordering::Relaxed) {
            return;
        }
        if tick_gap > FROZEN_TICK_MS {
            // 休眠 / 挂起 / 进程被冻结：这一拍不算违规，重新起算。
            log(&format!("检测到冻结（这一拍 {tick_gap}ms），本轮不计"));
            strikes = 0;
            continue;
        }
        let windows = crate::win::visible_own_windows();
        let Some(&hwnd) = windows.first() else {
            strikes = 0;
            continue;
        };
        if crate::win::is_iconic(hwnd) {
            // 最小化 / 看不见的时候没人盯着，别乱动。
            strikes = 0;
            continue;
        }
        let beat_age = now.saturating_sub(LAST_BEAT.load(Ordering::Relaxed));
        let msg_age = now.saturating_sub(LAST_MSG.load(Ordering::Relaxed));
        let paint_age = now.saturating_sub(LAST_PAINT.load(Ordering::Relaxed));
        // 两条判死标准：
        // - 心跳断了：界面线程的任务队列不跑了（消息循环多半也死了）。
        // - 窗口在前台却一直没有 `WM_PAINT`：GPUI 的 vsync 线程每帧都会
        //   `RedrawWindow`，正常情况下它源源不断；断了说明渲染管线死了（显卡设备
        //   丢失没恢复成功之类），此时消息还可能照常在转，所以不能要求 msg 也停。
        // 只有窗口**就是**前台窗口时才用第二条：被完全遮住、锁屏、切到别的桌面时
        // 系统本来就不发 `WM_PAINT`，那不算卡死。
        let foreground = windows.iter().any(|&window| crate::win::foreground_is(window));
        let stalled = beat_age >= BEAT_STALL_MS || (foreground && paint_age >= PAINT_STALL_MS);
        if !stalled {
            strikes = 0;
            continue;
        }
        if MODAL.load(Ordering::Relaxed) > 0 {
            // 正在拖放 / 系统模态循环里，界面线程本来就不该跑 pump。
            continue;
        }
        if strikes == 0 {
            stall_since = now;
        }
        strikes += 1;
        if now.saturating_sub(last_log) >= 5_000 {
            last_log = now;
            log(&format!(
                "疑似卡死 #{strikes}: beat={beat_age}ms msg={msg_age}ms paint={paint_age}ms \
                 stage={} foreground={foreground} windows={}",
                STAGE_NAMES[(STAGE.load(Ordering::Relaxed) as usize).min(STAGE_NAMES.len() - 1)],
                windows.len()
            ));
        }
        // 每一拍都催：给每扇窗补一条 WM_NULL，能救回来的就不必重启。
        // （不能补 `WM_PAINT` —— 那会把「没重绘」的计时器清零，永远判不出渲染管线死了。）
        for &window in &windows {
            crate::win::nudge(window);
        }
        // 连续卡了这么久（催了也没用）才自愈重启。
        if now.saturating_sub(stall_since) >= RESTART_MS && strikes >= 10 {
            if restart_allowed() {
                log("界面线程长时间无响应，执行自愈重启");
                restart();
                return;
            }
            log("距上次自愈重启太近，本轮只记录、不重启");
            strikes = 0;
        }
    }
}

fn restart_allowed() -> bool {
    let path = restart_marker();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(last) = text.trim().parse::<u64>() {
            if now.saturating_sub(last) < RESTART_COOLDOWN_SECS {
                return false;
            }
        }
    }
    let _ = std::fs::write(&path, now.to_string());
    true
}

/// 拉起新实例（它会等本进程退出后再接管单实例锁），然后把自己硬杀掉。
fn restart() {
    let Ok(exe) = std::env::current_exe() else {
        log("拿不到自身 exe 路径，放弃重启");
        return;
    };
    let dir = CURRENT_DIR.lock().ok().and_then(|slot| slot.clone());
    let mut command = std::process::Command::new(exe);
    if let Some(dir) = dir {
        command.arg(dir);
    }
    command.arg("--recover-from").arg(std::process::id().to_string());
    match command.spawn() {
        Ok(_) => log("已拉起新实例，本进程退出"),
        Err(error) => {
            log(&format!("拉起新实例失败：{error}，放弃重启"));
            return;
        }
    }
    // 给新实例一点时间走到「等旧进程退出」那一步。
    std::thread::sleep(Duration::from_millis(300));
    unsafe {
        TerminateProcess(GetCurrentProcess(), 1);
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThread() -> isize;
    fn SetThreadPriority(thread: isize, priority: i32) -> i32;
    fn GetCurrentProcess() -> isize;
    fn TerminateProcess(process: isize, code: u32) -> i32;
    fn GetLocalTime(out: *mut LocalTime) -> ();
}

#[repr(C)]
pub(crate) struct LocalTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    millis: u16,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_are_ordered_so_a_freeze_is_not_mistaken_for_a_stall() {
        // 看门狗自己每 1s 一拍：冻结判定必须比这个间隔宽，否则正常的一拍就算冻结。
        assert!(FROZEN_TICK_MS > 1_000);
        // 冻结判定在卡死判定之前执行，但阈值本身也要小于重启阈值：
        // 睡一觉回来（几十秒）必须被当成冻结跳过，而不是直接判卡死。
        assert!(FROZEN_TICK_MS < RESTART_MS);
        assert!(BEAT_STALL_MS < RESTART_MS);
        assert!(PAINT_STALL_MS < RESTART_MS);
        // 心跳先于「没重绘」发现消息循环死掉。
        assert!(BEAT_STALL_MS <= PAINT_STALL_MS);
    }

    #[test]
    fn stage_names_cover_every_stage() {
        for stage in [
            Stage::Idle,
            Stage::Pump,
            Stage::Reload,
            Stage::Watch,
            Stage::Save,
            Stage::Render,
            Stage::Drop,
            Stage::Other,
        ] {
            let index = stage as usize;
            assert!(index < STAGE_NAMES.len());
            assert!(!STAGE_NAMES[index].is_empty());
        }
    }

    #[test]
    fn modal_depth_never_goes_negative() {
        enter_modal();
        enter_modal();
        leave_modal();
        leave_modal();
        assert_eq!(MODAL.load(Ordering::SeqCst), 0);
        // 多 leave 一次必须饱和在 0，而不是下溢成 u32::MAX。
        leave_modal();
        assert_eq!(MODAL.load(Ordering::SeqCst), 0);
    }
}
