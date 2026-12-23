//! 目录监视：`ReadDirectoryChangesW` 事件驱动，取代定时整目录重读。
//!
//! 和 egui 版 `crates/cubby/src/watch.rs` 同一套 Win32 用法，只把「叫醒界面」
//! 换成了 `take_change()`：GPUI 侧本来就有每帧的 `pump`，在那里取一次即可，
//! 不需要跨线程持有 UI 上下文。
//!
//! 监视建不起来（网络盘、权限、线程退出）时 `fallen_back = true`，调用方退回
//! 低频轮询 —— 宁可偶尔多读一次盘，也不能让用户看到「磁盘变了界面没变」。

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 去抖的安静窗口：最后一个事件之后再等这么久，才认为「这一波改动结束了」。
const QUIET: Duration = Duration::from_millis(400);

/// 一个目录的监视器。换目录时 `retarget`，旧线程靠 stop 事件退出再 join。
pub struct DirWatch {
    dir: Option<PathBuf>,
    recursive: bool,
    rx: Option<Receiver<()>>,
    inner: Option<Inner>,
    /// 监视不可用（建句柄失败 / 线程退出）时退回轮询。
    pub fallen_back: bool,
    /// 最近一次收到事件的时间；去抖用（见 [`DirWatch::take_change`]）。
    last_event: Option<Instant>,
}

struct Inner {
    stop_event: isize,
    thread: JoinHandle<()>,
}

impl Default for DirWatch {
    fn default() -> Self {
        Self { dir: None, recursive:false, rx: None, inner: None, fallen_back: false, last_event: None }
    }
}

impl Drop for DirWatch {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl DirWatch {
    /// 换监视目标。同一目录不重开。
    pub fn retarget(&mut self, dir: &Path, recursive:bool) {
        if self.inner.is_some() && recursive==self.recursive && self.dir.as_deref().is_some_and(|current| current == dir) {
            return;
        }
        self.shutdown();
        self.recursive=recursive;
        self.dir = Some(dir.to_path_buf());
        #[cfg(windows)]
        {
            let (tx, rx) = channel();
            match win::spawn(dir, tx, recursive) {
                Some(inner) => {
                    self.inner = Some(inner);
                    self.rx = Some(rx);
                    self.fallen_back = false;
                    return;
                }
                None => self.fallen_back = true,
            }
        }
        #[cfg(not(windows))]
        {
            self.fallen_back = true;
        }
    }

    fn shutdown(&mut self) {
        if let Some(inner) = self.inner.take() {
            #[cfg(windows)]
            {
                // **不在调用线程上 join**：换目录是在界面线程上做的，而监视线程可能正
                // 卡在一次失效的 `ReadDirectoryChangesW` / 网络盘调用里（睡眠唤醒后尤其
                // 常见）。join 一旦等不到，界面线程就整个冻住 —— 用户 2026-12-10：
                // 「放后台时间长了，再唤醒就起不来了」。
                // 这里只发停止信号，线程自己收尾并关掉两个句柄；`JoinHandle` 直接丢弃
                // （detach），它活多久都不影响界面。
                win::stop(&inner);
                drop(inner.thread);
            }
            #[cfg(not(windows))]
            {
                let _ = inner.thread.join();
            }
        }
        self.rx = None;
        self.dir = None;
        self.last_event = None;
    }

    /// 这一帧有没有「目录变了、并且已经安静下来」。收到了就返回 true，调用方去重读目录。
    ///
    /// 尾沿去抖：外部批量改动（往目录里拷 5000 张图）会让 `ReadDirectoryChangesW`
    /// 连续几分钟都有事件。原来每批事件都算一次「变了」，而大目录（条目 > 4000）
    /// 会反复启动后台重扫。拷一个文件夹的工夫，
    /// 界面反复全量重扫。现在把事件攒起来，等**最后一个事件之后安静 400ms** 才报一次。
    /// 代价是单次改动要多等 0.4s 才刷新，对「外部程序存了张图」这种场景可以接受。
    pub fn take_change(&mut self) -> bool {
        let now = Instant::now();
        if let Some(rx) = &self.rx {
            loop {
                match rx.try_recv() {
                    Ok(()) => self.last_event = Some(now),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.rx = None;
                        self.fallen_back = true;
                        break;
                    }
                }
            }
        }
        match self.last_event {
            Some(at) if now.duration_since(at) >= QUIET => {
                self.last_event = None;
                true
            }
            _ => false,
        }
    }
}

// A notification may contain several FILE_NOTIFY_INFORMATION records. Keep
// mixed batches, and rescan on overflow or a malformed notification.
#[cfg(windows)]
fn relevant(dir:&Path, mut bytes:&[u8])->bool {
    use std::os::windows::ffi::OsStringExt;
    loop {
        if bytes.len()<12 {return true;}
        let next=u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let len=u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        if len==0 || len%2!=0 || len>bytes.len()-12 {return true;}
        let words:Vec<_>=bytes[12..12+len].chunks_exact(2).map(|b|u16::from_le_bytes([b[0],b[1]])).collect();
        let name=std::ffi::OsString::from_wide(&words);
        let rel=Path::new(&name);
        let hidden=rel.components().any(|c| {
            let part=c.as_os_str().to_string_lossy();
            part==".cubby-gpui-trash" || part.starts_with(".cubby-tmp-") || (part.starts_with(".cubby-capture-") && part.ends_with(".part"))
        });
        if !hidden && !crate::backend::is_config_path(&dir.join(rel)) {return true;}
        if next==0 {return false;}
        if next<12+len || next>=bytes.len(){return true;}
        bytes=&bytes[next..];
    }
}

#[cfg(windows)]
mod win {
    use std::path::Path;
    use std::sync::mpsc::Sender;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING, ReadDirectoryChangesW,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Threading::{
        CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects,
    };

    use super::Inner;

    pub(super) fn spawn(dir: &Path, tx: Sender<()>, recursive:bool) -> Option<Inner> {
        let wide: Vec<u16> = {
            use std::os::windows::ffi::OsStrExt;
            dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
        };
        // 目录句柄要 FILE_FLAG_BACKUP_SEMANTICS 才打得开。
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                None,
            )
        }
        .ok()?;

        let stop_event = match unsafe { CreateEventW(None, true, false, None) } {
            Ok(event) => event,
            Err(_) => {
                // 目录句柄已经开着了：这里直接返回就会把它漏掉（换目录时反复
                // `retarget` 会越积越多，最后撞上进程句柄上限）。先关再放弃。
                unsafe { let _ = CloseHandle(handle); }
                return None;
            }
        };
        let stop_raw = stop_event.0 as isize;
        let handle_raw = handle.0 as isize;

        // 「已挂上 ReadDirectoryChangesW」的信号。不等这一下就返回的话，
        // 从 `retarget` 返回到第一次 `ReadDirectoryChangesW` 之间新建/改名的文件
        // 会**永久**漏掉（事件在订阅生效前就发生完了），只能等下一次整页重读。
        // 测试 `notices_a_new_file` 偶发失败就是这个竞态。
        let (armed_tx, armed_rx) = std::sync::mpsc::channel::<()>();
        let dir=dir.to_owned();
        let thread = std::thread::spawn(move || {
            let handle = HANDLE(handle_raw as _);
            let stop_event = HANDLE(stop_raw as _);
            unsafe {
                watch_loop(handle, stop_event, &tx, Some(armed_tx), &dir, recursive);
                // 两个句柄都由线程自己关：调用方（界面线程）已经不再 join，
                // 提前关会让还挂在 `WaitForMultipleObjects` 上的线程拿到无效句柄。
                let _ = CloseHandle(handle);
                let _ = CloseHandle(stop_event);
            }
        });
        // 有界等待：CreateEventW 失败时线程会直接返回、不发信号，不能无限等。
        let _ = armed_rx.recv_timeout(std::time::Duration::from_millis(300));
        Some(Inner { stop_event: stop_raw, thread })
    }

    pub(super) fn stop(inner: &Inner) {
        unsafe {
            let _ = SetEvent(HANDLE(inner.stop_event as _));
        }
    }

    /// 监视线程现在自己关句柄（见 `spawn`），这个入口留着只是历史包袱。
    #[allow(dead_code)]
    pub(super) fn close(raw: isize) {
        unsafe {
            let _ = CloseHandle(HANDLE(raw as _));
        }
    }

    unsafe fn watch_loop(
        handle: HANDLE,
        stop_event: HANDLE,
        tx: &Sender<()>,
        mut armed: Option<Sender<()>>,
        dir:&Path, recursive:bool,
    ) {
        let io_event = match CreateEventW(None, false, false, None) {
            Ok(event) => event,
            Err(_) => return,
        };
        let mut buffer = vec![0u8; 16 * 1024];
        loop {
            let mut overlapped = OVERLAPPED { hEvent: io_event, ..Default::default() };
            let issued = ReadDirectoryChangesW(
                handle,
                buffer.as_mut_ptr() as *mut _,
                buffer.len() as u32,
                recursive,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE,
                None,
                Some(&mut overlapped),
                None,
            );
            if issued.is_err() {
                break;
            }
            // 第一次挂上就告诉 `spawn`：从这里开始的变化都能收到。
            if let Some(signal) = armed.take() {
                let _ = signal.send(());
            }
            let waits = [overlapped.hEvent, stop_event];
            let index = WaitForMultipleObjects(&waits, false, INFINITE);
            if index == WAIT_OBJECT_0 {
                let mut transferred = 0u32;
                let _ = GetOverlappedResult(handle, &overlapped, &mut transferred, false);
                if super::relevant(dir,&buffer[..transferred as usize]) && tx.send(()).is_err() {
                    break;
                }
            } else if index.0 == WAIT_OBJECT_0.0 + 1 {
                let _ = CancelIoEx(handle, Some(&overlapped));
                break;
            } else {
                break;
            }
        }
        let _ = CloseHandle(io_event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retarget_same_dir_is_a_noop() {
        let mut watch = DirWatch::default();
        let dir = std::env::temp_dir();
        watch.retarget(&dir,false);
        let first = watch.dir.clone();
        watch.retarget(&dir,false);
        assert_eq!(watch.dir, first);
    }

    #[cfg(windows)]
    #[test]
    fn board_edit_does_not_invalidate_parent_grid() {
        let dir=tempfile::tempdir().unwrap();
        let boards=dir.path().join("boards");
        std::fs::create_dir(&boards).unwrap();
        let mut watch=DirWatch::default();
        watch.retarget(dir.path(),false);
        let doc=boards.join("画布.cubby-canvas");
        std::fs::write(&doc,b"hello").unwrap();
        std::fs::write(dir.path().join(".cubby-tmp-download.part"),b"partial").unwrap();
        std::thread::sleep(Duration::from_millis(150));
        assert!(matches!(watch.rx.as_ref().unwrap().try_recv(),Err(TryRecvError::Empty)));
        watch.retarget(dir.path(),true);
        std::fs::write(&doc,b"changed").unwrap();
        assert!(watch.rx.as_ref().unwrap().recv_timeout(Duration::from_secs(2)).is_ok());
    }

    #[test]
    fn notices_a_new_file() {
        let mut watch = DirWatch::default();
        let dir = std::env::temp_dir().join(format!("cubby-watch-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        watch.retarget(&dir,false);
        assert!(!watch.fallen_back, "监视器应当在临时目录上可用");
        std::fs::write(dir.join("hello.txt"), b"hi").unwrap();
        let mut seen = false;
        // 1.5s 足够：`spawn` 现在会等到 ReadDirectoryChangesW 真正挂上才返回，
        // 所以写文件时订阅一定已经生效，事件不会落空（以前这里是竞态）。
        for _ in 0..60 {
            if watch.take_change() {
                seen = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(seen, "新建文件没有触发监视事件");
    }
}
