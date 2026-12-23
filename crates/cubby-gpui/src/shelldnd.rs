//! 把文件交给系统：拖到别的程序里，或者放进剪贴板等粘贴。
//!
//! 两件事共用一个 **shell 数据对象**（`SHCreateDataObject` 生成的 `IDataObject`，
//! 里面是 CF_HDROP 等标准格式）：
//!
//! - **拖出去**：`DoDragDrop` + 自己实现的 `IDropSource`。拖起来之后光标、反馈
//!   都由系统画，Photoshop / 资源管理器 / 其他程序接的是同一份数据。
//! - **放剪贴板**：`OleSetClipboard` + `OleFlushClipboard`。Flush 很关键 ——
//!   不 Flush 的话剪贴板上只是「一个指向本进程的引用」，Cubby 一关就粘不出东西。
//!
//! 为什么不用 egui 的拖拽：它只在窗口内部发事件，跨进程拖放是 OLE 的活儿
//! （`IDropTarget` / `DoDragDrop`），winit 只注册了**接收**那一半。

use std::path::{Path, PathBuf};

use windows::core::{implement, BOOL, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, S_OK,
};
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::Ole::{
    DoDragDrop, IDropSource, IDropSource_Impl, OleFlushClipboard, OleInitialize, OleSetClipboard,
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::Shell::{
    Common::ITEMIDLIST, ILFindLastID, ILFree, ILCreateFromPathW, SHCreateDataObject,
};

/// OLE 只在第一次用之前初始化一次。
///
/// winit 为了接收拖放可能已经初始化过（同线程重入返回 `S_FALSE`，无害）；
/// 如果主线程被别处初始化成 MTA，会返回 `RPC_E_CHANGED_MODE` —— 那种情况下
/// 拖放仍然能用，所以两种结果都只忽略、不报错。
fn ensure_ole() {
    use std::cell::Cell;
    thread_local!(static READY: Cell<bool> = const { Cell::new(false) });
    READY.with(|ready| {
        if !ready.get() {
            unsafe {
                let _ = OleInitialize(None);
            }
            ready.set(true);
        }
    });
}

// 配置目录经 canonicalize 后带扩展路径前缀，Shell PIDL 要用普通盘符或 UNC 路径。
fn shell_path(path: &Path) -> PathBuf {
    use std::path::{Component, Prefix};
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else { return path.to_owned() };
    let mut plain = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:\\", drive as char)),
        Prefix::VerbatimUNC(server, share) => {
            let mut base = PathBuf::from(r"\\");
            base.push(server);
            base.push(share);
            base
        }
        _ => return path.to_owned(),
    };
    for c in parts {
        if let Component::Normal(name) = c { plain.push(name); }
    }
    plain
}

#[cfg(test)]
#[test]
fn download_drag_uses_real_shell_paths() {
    assert_eq!(shell_path(Path::new(r"\\?\UNC\host\share\下载\a.png")), Path::new(r"\\host\share\下载\a.png"));
    let dir=std::env::temp_dir().join(format!("cubby-下载-{}",std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path=dir.join("素材.png");
    std::fs::write(&path,b"test").unwrap();
    let canon=path.canonicalize().unwrap();
    assert_eq!(shell_path(&canon),path);
    let (_,n)=data_object(&[canon]).unwrap();
    assert_eq!(n,1);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// 两个目录是不是同一个（Windows 下大小写不敏感，斜杠写法也不统一）。
///
/// 这个模块被两个前端（egui 的 `cubby`、GPUI 的 `cubby-gpui`）共用，
/// 所以不能依赖 `crate::same_path` 之类的后端函数 —— 自己收口。
fn same_folder(a: &Path, b: &Path) -> bool {
    let norm = |path: &Path| {
        path.to_string_lossy()
            .to_lowercase()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_string()
    };
    norm(a) == norm(b)
}

/// 给这组文件建一个 shell 数据对象。
///
/// `SHCreateDataObject` 的子 PIDL 是**相对父目录**的，所以一次只能交同一个目录
/// 下的一批 —— 从同一个网格里拖出来的东西天然满足。跨目录多选（比如搜索结果里
/// 混选）时只带第一个文件所在目录的那批，返回实际带上的数量由调用方显示。
pub fn data_object(paths: &[PathBuf]) -> Result<(IDataObject, usize), String> {
    // `SHCreateDataObject` 内部要建 COM 对象，线程没初始化过 COM 会直接报
    // 「尚未调用 CoInitialize」。拖放和剪贴板两条路都要先过这里，所以在这里保证。
    ensure_ole();
    let paths: Vec<_> = paths.iter().map(|path| shell_path(path)).collect();
    let first = paths.first().ok_or_else(|| "没有要交出去的文件".to_string())?;
    let parent = first
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("{} 没有上级目录", first.display()))?
        .to_path_buf();
    let batch: Vec<&PathBuf> = paths
        .iter()
        .filter(|path| path.parent().is_some_and(|other| same_folder(other, &parent)))
        .collect();
    if batch.is_empty() {
        return Err("这些文件不在同一个文件夹里".to_string());
    }

    let parent_wide = wide(&parent);
    let folder = unsafe { ILCreateFromPathW(PCWSTR(parent_wide.as_ptr())) };
    if folder.is_null() {
        return Err(format!("认不出这个目录：{}", parent.display()));
    }

    // 子 PIDL 指向各自完整 PIDL 的最后一项；完整 PIDL 要在建完对象之后再释放。
    let mut full: Vec<*mut ITEMIDLIST> = Vec::new();
    let mut children: Vec<*const ITEMIDLIST> = Vec::new();
    for path in &batch {
        let buffer = wide(path);
        let pidl = unsafe { ILCreateFromPathW(PCWSTR(buffer.as_ptr())) };
        if pidl.is_null() {
            continue;
        }
        children.push(unsafe { ILFindLastID(pidl) });
        full.push(pidl);
    }

    let object: Result<IDataObject, _> = if children.is_empty() {
        Err("这几个路径都认不出来".to_string())
    } else {
        unsafe { SHCreateDataObject(Some(folder), Some(&children), None::<&IDataObject>) }
            .map_err(|error| format!("建不出文件列表：{}", error.message()))
    };

    unsafe {
        for pidl in full {
            ILFree(Some(pidl));
        }
        ILFree(Some(folder));
    }
    let object = object?;
    Ok((object, children.len()))
}

/// 一次拖出的结果。
pub struct DragOut {
    /// 带出去的文件数（跨目录时可能比传进来的少）。
    pub count: usize,
    /// 真的在某个程序里**放下**了吗。`false` = 用户按了 Esc / 拖回原处取消。
    pub dropped: bool,
}

/// 拖出去，并把「到底放下了没有」也报回来 —— 状态栏要说实话：
/// 拖出去又收回来时，确实一个文件都没丢下。
pub fn drag_out_with(paths: &[PathBuf]) -> Result<DragOut, String> {
    // 探针：`<配置根>/dragout.log` 记下每次「交给系统」的开始/结束与耗时。
    // 拖出卡住只能在用户机器上复现，这份日志是唯一能拿到的现场（`DoDragDrop`
    // 阻塞期间界面本来就不刷新，卡多久全靠它说）。
    let log = std::env::var_os("CUBBY_GPUI_CONFIG").and_then(|cfg| {
        let root = std::path::PathBuf::from(cfg);
        root.to_string_lossy().to_lowercase().contains(".workbuddy")
            .then(|| root.join("dragout.log"))
    });
    let note = |text: String| {
        if let Some(path) = &log {
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(file, "{text}");
            }
        }
    };
    let started = std::time::Instant::now();
    let built = data_object(paths);
    match &built {
        Ok((_, count)) => note(format!("begin count={count} paths={}", paths.len())),
        Err(error) => note(format!("begin failed: {error}")),
    }
    let (object, count) = built?;
    let source: IDropSource = Source.into();
    let mut effect = DROPEFFECT_NONE;
    // 先把窗口自己的鼠标捕获放掉：winit 按下时 SetCapture 过，留着的话
    // OLE 的拖放窗口抢不到指针，光标会被我们这边继续吞掉。
    unsafe {
        let _ = ReleaseCapture();
    }
    let result = unsafe {
        DoDragDrop(
            &object,
            &source,
            // **只给 COPY。** 带上 MOVE 的话，拖到桌面 / 资源管理器同盘松手
            // 会被对方当成「移动」，磁盘上真少一个文件 —— 对「只看不改」的
            // 浏览器来说这个后果太重，宁可让人多按一次 Ctrl+X。
            DROPEFFECT_COPY,
            &mut effect,
        )
    };
    note(format!(
        "end result={:?} effect={:?} elapsed={}ms",
        result,
        effect,
        started.elapsed().as_millis()
    ));
    // 松手放下（S_OK / DRAGDROP_S_DROP）和按 Esc 取消（DRAGDROP_S_CANCEL）
    // 都是正常结束，只有真出错才算失败。
    if result == DRAGDROP_S_DROP
        || result == DRAGDROP_S_CANCEL
        || result == S_OK
        || result.is_ok()
    {
        Ok(DragOut {
            count,
            // 放下时对方会选一个效果（这里只给了 COPY），取消则原样是 NONE。
            dropped: result == DRAGDROP_S_DROP || effect.0 != DROPEFFECT_NONE.0,
        })
    } else {
        Err(format!("拖放没有起来：{}", result.message()))
    }
}

/// 放进剪贴板（CF_HDROP）。别的程序里 Ctrl+V 就是「粘贴这些文件」。
///
/// `OleFlushClipboard` 把数据真正渲染进系统剪贴板 —— Cubby 关掉之后仍然粘得出来。
pub fn copy_to_clipboard(paths: &[PathBuf]) -> Result<usize, String> {
    let (object, count) = data_object(paths)?;
    unsafe {
        OleSetClipboard(&object).map_err(|error| format!("放不进剪贴板：{}", error.message()))?;
        OleFlushClipboard().map_err(|error| format!("剪贴板写不实：{}", error.message()))?;
    }
    Ok(count)
}

/// 「什么时候算松手」交给 OLE 问。
///
/// **必须自己判按键**：`DoDragDrop` 在光标移出本窗口之后收不到我们的鼠标事件，
/// 靠 `QueryContinueDrag` 里的 `grfKeyState` 才知道用户还按着没有。
#[implement(IDropSource)]
struct Source;

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        let held = (keys.0 & MK_LBUTTON.0) != 0 || (keys.0 & MK_RBUTTON.0) != 0;
        if held {
            S_OK
        } else {
            // 左右键都松了 = 放下。从「抬起的那一刻」起拖的情况也走这里：
            // 第一次问就答「放下」，OLE 会按当前光标位置找落点。
            DRAGDROP_S_DROP
        }
    }

    fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
        // 系统标准光标（带加号的「复制」图标）比自绘的好认，各程序也一致。
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// 从数据对象里把 CF_HDROP 读回来（只给测试和排查用）。
#[cfg(test)]
fn read_hdrop(object: &IDataObject) -> Result<Vec<String>, String> {
    use windows::Win32::System::Com::{FORMATETC, STGMEDIUM, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::CF_HDROP;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: windows::Win32::System::Com::DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    let mut medium: STGMEDIUM = unsafe { object.GetData(&format) }
        .map_err(|error| format!("取不到 CF_HDROP：{}", error.message()))?;
    let handle = unsafe { medium.u.hGlobal };
    let sdrop = HDROP(handle.0);
    let count = unsafe { DragQueryFileW(sdrop, u32::MAX, None) };
    let mut out = Vec::new();
    for index in 0..count {
        let needed = unsafe { DragQueryFileW(sdrop, index, None) } as usize;
        let mut buffer = vec![0u16; needed + 1];
        let copied = unsafe { DragQueryFileW(sdrop, index, Some(&mut buffer)) } as usize;
        out.push(String::from_utf16_lossy(&buffer[..copied]));
    }
    unsafe { windows::Win32::System::Ole::ReleaseStgMedium(&mut medium) };
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 数据对象里必须是**真的文件列表**：别的程序只认 `CF_HDROP`。
    #[test]
    fn data_object_carries_a_file_list() {
        let dir = tempfile::tempdir().expect("建临时目录");
        let one = dir.path().join("甲.txt");
        let two = dir.path().join("乙 b.jpg");
        std::fs::write(&one, b"1").unwrap();
        std::fs::write(&two, b"2").unwrap();

        let (object, count) = data_object(&[one.clone(), two.clone()]).expect("建数据对象");
        assert_eq!(count, 2);

        let paths = read_hdrop(&object).expect("读回文件列表");
        assert_eq!(paths.len(), 2, "两个文件都该在列表里：{paths:?}");
        // 回来的可能是长短路径，按文件名收口，避免 8.3 名字干扰。
        let names: Vec<String> = paths
            .iter()
            .map(|path| {
                Path::new(path)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(names.contains(&"甲.txt".to_string()), "{names:?}");
        assert!(names.contains(&"乙 b.jpg".to_string()), "{names:?}");
    }

    /// 跨目录混选时只带同一个目录的那批，不能把别处的路径混进来。
    #[test]
    fn keeps_only_one_folder() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let a = first.path().join("a.txt");
        let b = second.path().join("b.txt");
        std::fs::write(&a, b"1").unwrap();
        std::fs::write(&b, b"2").unwrap();

        let (_object, count) = data_object(&[a, b]).expect("建数据对象");
        assert_eq!(count, 1, "只能带同一个父目录的那一个");
    }

    #[test]
    fn reports_empty_input() {
        assert!(data_object(&[]).is_err());
    }
}
