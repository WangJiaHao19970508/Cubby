use anyhow::{bail, Context, Result};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};
use crate::backend::{Store, TrashKind};

/// 落点已经有同名项时怎么办。
///
/// 以前只有一个行为：直接报「目标已存在，未覆盖」—— 从外面拖一张同名图片进来，
/// 状态栏就是一句「复制失败」，除了改名重来没有别的路（用户 2026-12-10：
/// 「重复图片拖入时候应该有提示是覆盖还是附加，而不是直接无法拖入」）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Conflict {
    /// 照旧报错，绝不覆盖。右键「复制 / 剪切到」和不问就来的调用方保留这个。
    #[default]
    Fail,
    /// 覆盖：先删掉落点那份，再把这份搬进去（只对文件；同名目录仍然拒绝）。
    Overwrite,
    /// 附加：两份都留，新来的自动改名成 `名字 (2).扩展名`。
    KeepBoth,
}

#[derive(Clone)]
pub enum Job { Transfer { paths: Vec<PathBuf>, target: PathBuf, cut: bool, conflict: Conflict }, Rename { path: PathBuf, name: String }, Delete { paths: Vec<PathBuf>, kind: TrashKind } }

/// 落点里和这些文件同名（但内容未必相同）的项，用来在拖入前问一句「覆盖还是附加」。
pub fn name_conflicts(paths: &[PathBuf], target: &Path) -> Vec<PathBuf> {
    paths
        .iter()
        .filter_map(|path| path.file_name().map(|name| target.join(name)))
        .filter(|dest| fs::symlink_metadata(dest).is_ok())
        .collect()
}

/// `名字 (2).扩展名`：从 2 开始挑第一个没被占用的名字。
fn unique_path(dest: &Path) -> PathBuf {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let stem = dest.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = dest
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    for index in 2..10_000u32 {
        let candidate = parent.join(format!("{stem} ({index}){ext}"));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    parent.join(format!("{stem}-{}{ext}", std::process::id()))
}

/// 后台文件任务的进度快照。
///
/// 一个文件夹在 `paths` 里只算**一项**，所以「搬一个 60 GB 的素材目录」按项报
/// 进度会一直停在 0/1 —— 界面只能显示一句「正在进行」。这里同时记字节数，
/// 进度条才有东西可画；只有一项的迁移也能走到 100%。
#[derive(Clone, Default)]
pub struct Progress {
    /// 移动 / 复制 / 回收 / 重命名。
    pub label: String,
    /// 正在处理的那一项（文件名，不含目录）。
    pub current: String,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// 任务被用户暂停（界面据此把「传输中」的文件解锁）。
    pub paused: bool,
}

impl Progress {
    /// 优先按字节：目录整体复制时这才是真实进度。
    pub fn ratio(&self) -> f32 {
        if self.bytes_total > 0 {
            (self.bytes_done as f64 / self.bytes_total as f64) as f32
        } else if self.files_total > 0 {
            self.files_done as f32 / self.files_total as f32
        } else {
            0.0
        }
    }
}

pub enum Event { Progress(Progress), Done { messages: Vec<String>, moved: Vec<(PathBuf,PathBuf)>, deleted_settings: Option<crate::backend::Settings>, skipped: usize } }

/// 同一时刻只允许一个文件任务（界面有 busy 闸），所以暂停标志也只需全局一份。
/// 后台线程在「每块拷贝之间 / 每项开始前」看它，界面点一下就能让正在搬的文件解锁。
static CANCELLED: AtomicBool = AtomicBool::new(false);
pub fn cancelled()->bool {CANCELLED.load(Ordering::Acquire)}
pub fn stop() { CANCELLED.store(true, Ordering::Release); set_paused(false); }
pub fn reset() { CANCELLED.store(false, Ordering::Release); set_paused(false); }
static PAUSED: AtomicBool = AtomicBool::new(false);

pub fn paused() -> bool { PAUSED.load(Ordering::Relaxed) }
pub fn set_paused(value: bool) { PAUSED.store(value, Ordering::Relaxed); }
pub fn toggle_paused() -> bool {
    let next = !paused();
    set_paused(next);
    next
}
/// 暂停期间就地等待；用 40ms 一醒而不是条件变量，界面与后台都不需要额外的同步对象。
fn wait_while_paused() {
    while paused() && !CANCELLED.load(Ordering::Acquire) { std::thread::sleep(Duration::from_millis(40)); }
}

/// 后台线程与界面共享的计数板。复制线程只做 `fetch_add`，计时线程按拍快照。
#[derive(Default)]
struct Shared {
    /// 阶段名（「复制 / 移动」或「查重」）。查重阶段可能对着几十 GB 的文件算哈希，
    /// 不换标签的话状态栏会一直停在「移动中 0%」，看着像卡死。
    label: Mutex<String>,
    current: Mutex<String>,
    files_done: AtomicU64,
    files_total: AtomicU64,
    bytes_done: AtomicU64,
    bytes_total: AtomicU64,
}

impl Shared {
    fn set_label(&self, text: &str) {
        if let Ok(mut label) = self.label.lock() {
            *label = text.to_string();
        }
    }
    fn snapshot(&self) -> Progress {
        Progress {
            label: self.label.lock().map(|l| l.clone()).unwrap_or_default(),
            current: self.current.lock().map(|c| c.clone()).unwrap_or_default(),
            files_done: self.files_done.load(Ordering::Relaxed),
            files_total: self.files_total.load(Ordering::Relaxed),
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            bytes_total: self.bytes_total.load(Ordering::Relaxed),
            paused: paused(),
        }
    }
}

// MoveFileExW 不设置 REPLACE_EXISTING，连并发创建的同名目标也不会覆盖。
#[cfg(windows)]
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name="kernel32")] unsafe extern "system" { fn MoveFileExW(from:*const u16,to:*const u16,flags:u32)->i32; }
    let a:Vec<u16>=from.as_os_str().encode_wide().chain(Some(0)).collect();
    let b:Vec<u16>=to.as_os_str().encode_wide().chain(Some(0)).collect();
    if unsafe { MoveFileExW(a.as_ptr(),b.as_ptr(),0) }==0 {Err(io::Error::last_os_error())} else {Ok(())}
}
pub fn crosses_volume(error: &io::Error) -> bool { error.raw_os_error()==Some(17) }
fn check_source(path:&Path)->Result<()> {
    let meta=fs::symlink_metadata(path)?;
    use std::os::windows::fs::MetadataExt;
    if meta.file_attributes() & 0x400 != 0 { bail!("暂不处理符号链接或目录联接：{}",path.display()); }
    Ok(())
}
/// 目录递归的层数上限。真实素材库远小于它，超过只可能是畸形目录树（脚本批量
/// 生成的嵌套、损坏的备份目录）。递归跑在后台线程里（默认 2MB 栈），而栈溢出
/// **拦不住** —— `catch_unwind` 对它无效，整个进程直接没了 —— 所以必须在进栈之前停下。
pub(crate) const MAX_DEPTH: usize = 256;

/// 复制前先估总量：`(字节, 文件数)`。这一步只读元数据，比真正复制便宜几个
/// 数量级；估不出来就按 0 处理，界面退回按项计数。
fn measure(path:&Path)->(u64,u64) { measure_depth(path,0) }
fn measure_depth(path:&Path,depth:usize)->(u64,u64) {
    use std::os::windows::fs::MetadataExt;
    wait_while_paused();
    if cancelled() {return (0,0);}
    let Ok(meta)=std::fs::symlink_metadata(path) else { return (0,0) };
    if meta.file_attributes() & 0x400 != 0 { return (0,0); }
    if meta.is_dir() {
        // 估总量只喂进度条：太深就当估不出来（0），不因为它中止任务。
        if depth >= MAX_DEPTH { return (0,0); }
        let Ok(list)=std::fs::read_dir(path) else { return (0,0) };
        let mut bytes=0; let mut files=0;
        for item in list.flatten() { if cancelled(){break;} let (b,f)=measure_depth(&item.path(),depth+1); bytes+=b; files+=f; }
        (bytes,files)
    } else {
        (meta.len(),1)
    }
}
fn copy_new(from:&Path,to:&Path,shared:Option<&Shared>,depth:usize)->Result<()> {
    if shared.is_some() {
        wait_while_paused();
        if cancelled(){bail!("已取消复制，源文件保留");}
    }
    check_source(from)?;
    if from.is_dir() {
        if depth >= MAX_DEPTH { bail!("目录层级超过 {} 层，已中止（源保留）：{}", MAX_DEPTH, from.display()); }
        fs::create_dir(to).context("目标已存在或无法创建目录，未合并覆盖")?;
        for item in fs::read_dir(from)? {let item=item?;copy_new(&item.path(),&to.join(item.file_name()),shared,depth+1)?;}
    } else {
        let mut source=fs::File::open(from)?;
        let mut dest=fs::OpenOptions::new().write(true).create_new(true).open(to).context("目标已存在或无法创建文件，未覆盖")?;
        // 自己搬缓冲区而不是 `io::copy`：只有逐块累加字节数，进度条才动得起来
        //（同盘移动走 rename，根本不进这条路径）。
        let mut buffer=vec![0u8;1<<20];
        loop {
            // 暂停：停在两个 1MB 块之间，已写出的部分保持完整，继续时从这里接着搬。
            wait_while_paused();
            if shared.is_some() && CANCELLED.load(Ordering::Acquire) {
                drop(dest);
                let _=fs::remove_file(to);
                bail!("已取消复制，源文件保留");
            }
            let read=source.read(&mut buffer)?;
            if read==0 {break}
            dest.write_all(&buffer[..read])?;
            if let Some(shared)=shared { shared.bytes_done.fetch_add(read as u64,Ordering::Relaxed); }
        }
        dest.sync_all()?;
    }
    Ok(())
}
pub fn transfer(from:&Path,target:&Path,cut:bool)->Result<PathBuf>{ transfer_with(from,target,cut,None,Conflict::Fail) }
fn transfer_with(from:&Path,target:&Path,cut:bool,shared:Option<&Shared>,conflict:Conflict)->Result<PathBuf> {
    check_source(from)?;
    let source=fs::canonicalize(from)?;let parent=fs::canonicalize(target)?;
    if parent.starts_with(&source){bail!("不能复制或移动到自身及其子目录");}
    let mut dest=parent.join(from.file_name().context("不能操作磁盘根目录")?);
    if fs::symlink_metadata(&dest).is_ok(){
        match conflict{
            Conflict::Fail=>bail!("目标已存在，未覆盖：{}",dest.display()),
            // 目录不做「覆盖」：把两棵树叠在一起，出了事谁都说不清是哪份的文件。
            Conflict::Overwrite if from.is_dir()=>bail!("落点已有同名文件夹，未覆盖（避免两份内容混在一起）：{}",dest.display()),
            Conflict::Overwrite=>{
                // 先删再搬。删不掉（占用中 / 只读）就直接失败，源保留，绝不半覆盖。
                fs::remove_file(&dest).with_context(||format!("覆盖失败：删不掉落点里的同名文件 {}",dest.display()))?;
            }
            Conflict::KeepBoth=>{dest=unique_path(&dest);}
        }
    }
    if cut {
        match rename_no_replace(&source,&dest) {
            Ok(())=>return Ok(dest),
            Err(e) if crosses_volume(&e)=>{},
            Err(e)=>return Err(e).context("同盘移动失败，未退化为复制"),
        }
    }
    copy_new(&source,&dest,shared,0).context("复制失败；源保留，目标可能含未完成内容，请检查后处理")?;
    if cut {if source.is_dir(){fs::remove_dir_all(&source)?;}else{fs::remove_file(&source)?;}}
    Ok(dest)
}
pub fn rename(path:&Path,name:&str)->Result<PathBuf>{
    crate::backend::validate_name(name)?;check_source(path)?;
    let dest=path.parent().context("不能重命名磁盘根目录")?.join(name);
    if path==dest{return Ok(dest);}
    rename_no_replace(path,&dest).context("重命名失败，未覆盖同名目标")?;Ok(dest)
}
pub fn spawn(job:Job,mut store:Store,tx:mpsc::Sender<Event>){std::thread::spawn(move||{
    // panic 兜底：发布版是 unwind（见 Cargo.toml），线程里的 panic 只杀掉这条线程，
    // 但界面靠 `Event::Done` 解除 `busy` —— 收不到就永远卡在「正在处理」。
    // 以前 JoinHandle 被直接丢弃，线程一崩界面就锁死。
    let outcome=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||run_job(&mut store,&job,&tx)));
    let (messages,moved,deleted_settings,skipped)=match outcome{
        Ok(v)=>v,
        Err(_)=>(vec!["任务异常中止（内部错误），未完成的操作不会继续".to_string()],Vec::new(),None,0),
    };
    let _=tx.send(Event::Done{messages,moved,deleted_settings,skipped});
});}
fn run_job(store:&mut Store,job:&Job,tx:&mpsc::Sender<Event>)->(Vec<String>,Vec<(PathBuf,PathBuf)>,Option<crate::backend::Settings>,usize){
    let mut messages=vec![];let mut moved=vec![];let mut deleted_settings=None;let mut skipped=0usize;
    let (paths,label)=match job{Job::Transfer{paths,cut,..}=>(paths.clone(),if *cut{"移动"}else{"复制"}),Job::Rename{path,..}=>(vec![path.clone()],"重命名"),Job::Delete{paths,..}=>(paths.clone(),"回收")};
    let total=paths.len();
    let shared=Arc::new(Shared{label:Mutex::new(label.to_string()),..Default::default()});
    // 删除 / 改名按「项」计；复制移动下面会用递归出来的文件数覆盖它。
    shared.files_total.store(total as u64,Ordering::Relaxed);
    // 复制 / 移动可能跑上几分钟：开一条计时线程按拍报进度。删除和改名一项一闪
    // 而过，为它们起线程只是白费唤醒。
    let stop=match job{
        Job::Transfer{..}=>{
            let (bytes,files)=paths.iter().map(|p|measure(p)).fold((0u64,0u64),|(b,f),(b2,f2)|(b+b2,f+f2));
            shared.bytes_total.store(bytes,Ordering::Relaxed);
            shared.files_total.store(files.max(total as u64),Ordering::Relaxed);
            let flag=Arc::new(AtomicBool::new(false));
            let tick_flag=flag.clone();let tick_state=shared.clone();let tick_tx=tx.clone();
            std::thread::Builder::new().name("job-progress".into()).spawn(move||{
                while !tick_flag.load(Ordering::Relaxed) {
                    let _=tick_tx.send(Event::Progress(tick_state.snapshot()));
                    std::thread::sleep(Duration::from_millis(80));
                }
            }).ok();
            Some(flag)
        }
        _=>None,
    };
    // 落点这一层的「大小 → 路径」索引：只读元数据，不读内容。搬运过程中新落地的
    // 文件也会记进去，所以同一次拖入里两个内容相同的文件，第二个能认出第一个。
    let mut index=match job{Job::Transfer{target,..}=>Some(crate::dedupe::TargetIndex::build(target)),_=>None};
    for (i,path) in paths.iter().enumerate(){
        // 暂停时停在这一项的起点：已经落地的不回滚，没碰的一概不动。
        wait_while_paused();
        if CANCELLED.load(Ordering::Acquire) { messages.push("已取消剩余文件任务".into()); break; }
        if let Ok(mut current)=shared.current.lock(){
            *current=path.file_name().map(|n|n.to_string_lossy().into_owned()).unwrap_or_else(||path.display().to_string());
        }
        if stop.is_none(){ let _=tx.send(Event::Progress(shared.snapshot())); }
        // 内容查重：落点里已经有内容完全相同的文件就跳过，不改磁盘上任何东西
        // （用户 2026-12-09：「不是单纯名字重复」）。目录只在落点已有同名目录时
        // 才比整棵树；不一样就照旧报「目标已存在」。
        if let (Job::Transfer{target,conflict,..},Some(index))=(&job,index.as_mut()){
            let dest=path.file_name().map(|name|target.join(name));
            // 用户已经就「同名」明确选了覆盖 / 附加：这一项按他说的办，不再按内容
            // 去跳过 —— 否则拖一张一模一样的图进来选「附加」，会被判「内容重复」
            // 直接跳过，等于没执行他的选择。
            let chosen = *conflict != Conflict::Fail
                && dest.as_ref().is_some_and(|dest| fs::symlink_metadata(dest).is_ok());
            if !chosen {
                // 算哈希可能对着几十 GB 的文件跑一阵：把阶段名换成「查重」，否则状态栏
                // 一直停在「移动中 0%」，看着像卡死。
                shared.set_label("查重");
                let existing=match dest{
                    Some(dest) if path.is_dir()=>crate::dedupe::dir_identical(path,&dest).then_some(dest),
                    _=>index.duplicate_of(path),
                };
                shared.set_label(label);
                if let Some(existing)=existing{
                    skipped+=1;
                    shared.files_done.store(i as u64+1,Ordering::Relaxed);
                    messages.push(format!("跳过（内容重复）：{} 与 {} 内容相同",path.display(),existing.display()));
                    continue;
                }
            }
        }
        let result=match &job{
            Job::Transfer{target,cut,conflict,..}=>{
                let outcome=transfer_with(path,target,*cut,Some(&shared),*conflict);
                // 新落地的文件进索引：后面同批次的重复文件靠它认出来。
                if let (Ok(dest),Some(index))=(&outcome,index.as_mut()){index.add(dest.clone());}
                outcome.map(|dest|{if *cut{moved.push((path.clone(),dest));}})
            },
            Job::Rename{name,..}=>rename(path,name).map(|dest|moved.push((path.clone(),dest))),
            Job::Delete{kind,..}=>{
                let result=if *kind==TrashKind::File{store.trash_file(path)}else{store.remove_link(path,kind.clone())};
                // 回收"成功"但源文件还在原位＝没删干净。以前这种情况只写进
                // messages，而状态栏只在 status_bad 时显示，用户完全看不见。
                if result.is_ok() && *kind==TrashKind::File && path.exists(){
                    Err(anyhow::anyhow!("回收后文件仍在原位置"))
                }else{result}
            },
        };
        shared.files_done.store(i as u64+1,Ordering::Relaxed);
        messages.push(match result{Ok(())=>format!("{label}成功：{}",path.display()),Err(e)=>format!("{label}失败：{}：{e:#}",path.display())});
    }
    if let Some(flag)=stop{flag.store(true,Ordering::Relaxed);}
    if matches!(job,Job::Delete{..}){deleted_settings=Some(store.settings.clone());}
    (messages,moved,deleted_settings,skipped)
}
#[cfg(test)]mod tests{
    use super::*;
    fn fixture()->PathBuf{let root=std::env::temp_dir().join(format!("gpui-ops-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));fs::create_dir_all(root.join("target")).unwrap();fs::write(root.join("source.txt"),b"isolated").unwrap();root}
    #[test]fn copy_move_and_collision(){let r=fixture();let p=r.join("source.txt");let d=transfer(&p,&r.join("target"),false).unwrap();assert!(p.exists());assert_eq!(fs::read(&d).unwrap(),b"isolated");assert!(transfer(&p,&r.join("target"),true).is_err());assert!(p.exists());let renamed=rename(&p,"renamed.txt").unwrap();let moved=transfer(&renamed,&r.join("target"),true).unwrap();assert!(!renamed.exists());assert!(moved.exists());fs::remove_dir_all(r).unwrap();}
    #[test]fn rename_collision_and_invalid_names(){let r=fixture();let p=r.join("source.txt");fs::write(r.join("occupied.txt"),b"keep").unwrap();assert!(rename(&p,"occupied.txt").is_err());assert_eq!(fs::read(r.join("occupied.txt")).unwrap(),b"keep");assert!(rename(&p,"../escape").is_err());assert!(p.exists());fs::remove_dir_all(r).unwrap();}
    #[test]fn directory_copy_and_descendant_guard(){let r=fixture();let d=r.join("dir");fs::create_dir_all(d.join("sub")).unwrap();fs::write(d.join("sub/a"),b"tree").unwrap();assert!(transfer(&d,&d.join("sub"),false).is_err());let copy=transfer(&d,&r.join("target"),false).unwrap();assert_eq!(fs::read(copy.join("sub/a")).unwrap(),b"tree");fs::remove_dir_all(r).unwrap();}
    #[test]fn background_batch_reports_partial_success(){let r=fixture();let p=r.join("source.txt");let other=r.join("other.txt");fs::write(&other,b"other").unwrap();fs::write(r.join("target/source.txt"),b"keep").unwrap();let(tx,rx)=mpsc::channel();spawn(Job::Transfer{paths:vec![p.clone(),other],target:r.join("target"),cut:true,conflict:Conflict::Fail},Store::open(r.join("config")).unwrap(),tx);loop{if let Event::Done{messages,moved,..}=rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(){assert_eq!(messages.len(),2);assert_eq!(moved.len(),1);assert!(messages[0].contains("失败"));break;}}assert!(p.exists());assert_eq!(fs::read(r.join("target/source.txt")).unwrap(),b"keep");fs::remove_dir_all(r).unwrap();}
    #[test]fn background_link_delete_never_touches_disk(){let r=fixture();let p=r.join("source.txt");let mut store=Store::open(r.join("config")).unwrap();store.favorite(&p).unwrap();let(tx,rx)=mpsc::channel();spawn(Job::Delete{paths:vec![p.clone()],kind:TrashKind::Favorite},store,tx);loop{if let Event::Done{deleted_settings,..}=rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(){let s=deleted_settings.unwrap();assert!(s.favorites.is_empty());assert_eq!(s.trash[0].kind,TrashKind::Favorite);break;}}assert_eq!(fs::read(p).unwrap(),b"isolated");fs::remove_dir_all(r).unwrap();}
    #[test]fn only_not_same_device_allows_copy(){assert!(crosses_volume(&io::Error::from_raw_os_error(17)));for code in [5,32,80,183,2,3]{assert!(!crosses_volume(&io::Error::from_raw_os_error(code)));}}
    #[test]fn locked_move_does_not_copy(){use std::os::windows::fs::OpenOptionsExt;let r=fixture();let p=r.join("source.txt");let handle=fs::OpenOptions::new().read(true).share_mode(0).open(&p).unwrap();assert!(transfer(&p,&r.join("target"),true).is_err());assert!(!r.join("target/source.txt").exists());drop(handle);assert_eq!(fs::read(p).unwrap(),b"isolated");fs::remove_dir_all(r).unwrap();}
    /// 目录整体复制时进度要按字节走：一个文件夹只有一项，按项计数永远 0/1。
    #[test]fn directory_copy_reports_byte_progress(){let r=fixture();let d=r.join("dir");fs::create_dir_all(&d).unwrap();fs::write(d.join("a"),vec![1u8;4096]).unwrap();fs::write(d.join("b"),vec![2u8;4096]).unwrap();
        let shared=Shared::default();shared.files_total.store(1,Ordering::Relaxed);shared.bytes_total.store(8192,Ordering::Relaxed);
        transfer_with(&d,&r.join("target"),false,Some(&shared),Conflict::Fail).unwrap();
        let snapshot=shared.snapshot();assert_eq!(snapshot.bytes_done,8192);assert!((snapshot.ratio()-1.0).abs()<1e-6);
        assert_eq!(measure(&d),(8192,2));fs::remove_dir_all(r).unwrap();}
    /// 递归必须在层数上限处停下，而不是把后台线程的栈撑爆（栈溢出拦不住）。
    ///
    /// 树只建 40 层：从 0 起步的正常复制必须照常成功；从接近上限的深度起步则
    /// 只剩 8 层预算，必须被拒绝。（不在盘上真建 260 层：`remove_dir_all` 在
    /// Windows 上自己就是递归实现，那么深的树清理时会把测试线程的栈撑爆。）
    #[test]fn deep_recursion_stops_at_the_depth_limit(){
        let r=fixture();let mut d=r.join("deep");fs::create_dir_all(&d).unwrap();
        for _ in 0..40 { d=d.join("d"); fs::create_dir(&d).unwrap(); }
        fs::write(d.join("leaf.txt"),b"x").unwrap();
        // 正常路径：40 层远小于上限，复制必须完整成功。
        copy_new(&r.join("deep"),&r.join("out"),None,0).unwrap();
        let mut leaf=r.join("out");for _ in 0..40 { leaf=leaf.join("d"); }
        assert_eq!(fs::read(leaf.join("leaf.txt")).unwrap(),b"x");
        // 预算只剩 8 层：必须拒绝，并且说清楚是层级问题。
        let result=copy_new(&r.join("deep"),&r.join("out2"),None,MAX_DEPTH-8);
        let message=format!("{:#}",result.expect_err("超过层数上限必须被拒绝"));
        assert!(message.contains("层级"),"应当报层级过深，实际：{message}");
        // 估总量在上限处直接当估不出来（0），不因为它中止任务。
        assert_eq!(measure_depth(&r.join("deep"),MAX_DEPTH),(0,0));
        fs::remove_dir_all(r).unwrap();
    }
    /// 落点里已有**内容相同但名字不同**的文件：跳过，源留在原处，磁盘上什么都不改。
    #[test]fn transfer_skips_content_duplicates(){
        let r=fixture();let target=r.join("target");
        fs::write(target.join("existing.txt"),b"payload").unwrap();
        let dup=r.join("renamed.txt");fs::write(&dup,b"payload").unwrap();
        let fresh=r.join("fresh.txt");fs::write(&fresh,b"brand-new").unwrap();
        let(tx,rx)=mpsc::channel();
        spawn(Job::Transfer{paths:vec![dup.clone(),fresh.clone()],target:target.clone(),cut:true,conflict:Conflict::Fail},Store::open(r.join("config")).unwrap(),tx);
        loop{if let Event::Done{messages,skipped,..}=rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(){
            assert_eq!(skipped,1);assert!(messages[0].contains("跳过（内容重复）"));break;}}
        assert!(dup.exists(),"被跳过的源必须留在原处");
        assert!(!target.join("renamed.txt").exists());
        assert_eq!(fs::read(target.join("fresh.txt")).unwrap(),b"brand-new");
        fs::remove_dir_all(r).unwrap();
    }
    /// 同一次拖入里两个内容相同的文件：只落地一份。
    #[test]fn batch_duplicates_land_once(){
        let r=fixture();let target=r.join("target");
        let a=r.join("a.bin");let b=r.join("b.bin");
        fs::write(&a,b"same").unwrap();fs::write(&b,b"same").unwrap();
        let(tx,rx)=mpsc::channel();
        spawn(Job::Transfer{paths:vec![a.clone(),b.clone()],target:target.clone(),cut:false,conflict:Conflict::Fail},Store::open(r.join("config")).unwrap(),tx);
        loop{if let Event::Done{skipped,..}=rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(){assert_eq!(skipped,1);break;}}
        assert!(target.join("a.bin").exists());assert!(!target.join("b.bin").exists());
        fs::remove_dir_all(r).unwrap();
    }
    /// 同名怎么处理：默认拒绝、覆盖换掉落点那份、附加两份都留（新来的加 `(2)`）。
    #[test]fn conflict_policies_overwrite_and_keep_both(){
        let r=fixture();let target=r.join("target");
        let out=r.join("shot.png");fs::write(&out,b"new").unwrap();
        fs::write(target.join("shot.png"),b"old").unwrap();
        // 拖入前能问得出「哪几个同名」。
        assert_eq!(name_conflicts(std::slice::from_ref(&out),&target),vec![target.join("shot.png")]);
        // 默认策略没变：拒绝，落点那份原样保留（右键「复制 / 剪切到」还是这个行为）。
        assert!(transfer(&out,&target,false).is_err());
        assert_eq!(fs::read(target.join("shot.png")).unwrap(),b"old");
        // 覆盖：落点那份换成新的，源原地不动。
        // 返回的路径是 `canonicalize` 过的（Windows 上带 `\\?\` 前缀），只比文件名。
        let dest=transfer_with(&out,&target,false,None,Conflict::Overwrite).unwrap();
        assert_eq!(dest.file_name().unwrap().to_string_lossy(),"shot.png");
        assert_eq!(fs::read(&dest).unwrap(),b"new");
        assert!(out.exists());
        // 附加：两份都留，新来的叫 `shot (2).png`。
        let dest=transfer_with(&out,&target,false,None,Conflict::KeepBoth).unwrap();
        assert_eq!(dest.file_name().unwrap().to_string_lossy(),"shot (2).png");
        assert_eq!(fs::read(target.join("shot.png")).unwrap(),b"new");
        fs::remove_dir_all(r).unwrap();
    }
    /// 「附加」再来一次要接着往后编号，不能复用已经被占用的 `(2)`。
    #[test]fn keep_both_keeps_counting(){
        let r=fixture();let target=r.join("target");
        let out=r.join("a.txt");fs::write(&out,b"x").unwrap();
        fs::write(target.join("a.txt"),b"1").unwrap();
        let first=transfer_with(&out,&target,false,None,Conflict::KeepBoth).unwrap();
        let second=transfer_with(&out,&target,false,None,Conflict::KeepBoth).unwrap();
        assert_eq!(first.file_name().unwrap().to_string_lossy(),"a (2).txt");
        assert_eq!(second.file_name().unwrap().to_string_lossy(),"a (3).txt");
        fs::remove_dir_all(r).unwrap();
    }
    /// 用户选了「附加」：哪怕内容一模一样，也要真的多留一份（不被内容查重跳过）。
    #[test]fn keep_both_overrides_content_dedupe(){
        let r=fixture();let target=r.join("target");
        let out=r.join("same.png");fs::write(&out,b"same").unwrap();
        fs::write(target.join("same.png"),b"same").unwrap();
        let(tx,rx)=mpsc::channel();
        spawn(Job::Transfer{paths:vec![out.clone()],target:target.clone(),cut:false,conflict:Conflict::KeepBoth},Store::open(r.join("config")).unwrap(),tx);
        loop{if let Event::Done{skipped,messages,..}=rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(){
            assert_eq!(skipped,0,"选了附加就不该按内容重复跳过");
            assert!(messages[0].contains("成功"),"应当真的复制一份，实际：{}",messages[0]);break;}}
        assert!(target.join("same (2).png").exists());
        fs::remove_dir_all(r).unwrap();
    }
    /// 同名**目录**不做覆盖：两棵树叠在一起没法收拾，报清楚并保留两边。
    #[test]fn overwrite_refuses_directories(){
        let r=fixture();let target=r.join("target");
        let dir=r.join("shots");fs::create_dir(&dir).unwrap();fs::write(dir.join("a.png"),b"new").unwrap();
        fs::create_dir(target.join("shots")).unwrap();fs::write(target.join("shots/a.png"),b"old").unwrap();
        let message=format!("{:#}",transfer_with(&dir,&target,false,None,Conflict::Overwrite).expect_err("同名目录必须拒绝"));
        assert!(message.contains("同名文件夹"),"应当说清是同名文件夹，实际：{message}");
        assert_eq!(fs::read(target.join("shots/a.png")).unwrap(),b"old");
        fs::remove_dir_all(r).unwrap();
    }
    /// 暂停要真的停住后台搬运，恢复后继续；进度快照也得把暂停状态带出来。
    #[test]
    fn pause_holds_transfer_until_resumed() {
        struct Reset;
        impl Drop for Reset { fn drop(&mut self) { set_paused(false); } }
        let _reset = Reset;
        set_paused(true);
        assert!(SnapshotPeek::paused_flag());
        let r = fixture();
        let target = r.join("target");
        let source = r.join("a.bin");
        fs::write(&source, b"payload").unwrap();
        let (tx, rx) = mpsc::channel();
        spawn(Job::Transfer{paths:vec![source.clone()],target:target.clone(),cut:false,conflict:Conflict::Fail},Store::open(r.join("config")).unwrap(),tx);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!target.join("a.bin").exists(),"暂停期间不该落地任何文件");
        set_paused(false);
        loop {
            if let Event::Done{messages,..} = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap() {
                assert!(messages[0].contains("成功"),"恢复后应继续，实际：{}",messages[0]);
                break;
            }
        }
        assert!(target.join("a.bin").exists());
        fs::remove_dir_all(r).unwrap();
    }
    struct SnapshotPeek;
    impl SnapshotPeek { fn paused_flag() -> bool { Shared::default().snapshot().paused } }
}
