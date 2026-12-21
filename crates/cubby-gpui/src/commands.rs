use super::*;

fn moved_path(path:&std::path::Path,from:&std::path::Path,to:&std::path::Path) -> Option<PathBuf> {
    let from_key=Root::path_key(from);
    let prefix = path.ancestors().find(|p| Root::path_key(p)==from_key)?;
    let tail = path.strip_prefix(prefix).ok()?;
    Some(if tail.as_os_str().is_empty() { to.to_owned() } else { to.join(tail) })
}

fn sync_smart_links(groups:&mut [backend::SmartFolder], moved:&[(PathBuf,PathBuf)]) {
    if moved.is_empty() {return}
    let targets:HashMap<_,_>=moved.iter().map(|(a,b)|(Root::path_key(a),b)).collect();
    for group in groups {
        let mut seen=HashSet::new();
        group.items.retain_mut(|item| {
            let replacement=item.ancestors().find_map(|p|targets.get(&Root::path_key(p))
                .and_then(|dest|moved_path(item,p,dest)));
            if let Some(dest)=replacement { *item=dest; }
            seen.insert(Root::path_key(item))
        });
    }
}

#[::core::prelude::v1::test]
fn smart_links_follow_successful_moves_across_groups() {
    let group=|name:&str|backend::SmartFolder{name:name.into(),group:None,icon:None,
        items: vec!["C:/Downloads/a.jpg".into(),"C:/Downloads/folder/icons/b.jpg".into(),
            "C:/Downloads/skipped.jpg".into(),"D:/Art/a (2).jpg".into()]};
    let mut groups=[group("A"),group("B")];
    sync_smart_links(&mut groups,&[("c:/downloads/A.jpg".into(),"D:/Art/a (2).jpg".into()),
        ("C:/Downloads/folder".into(),"D:/Art/library".into())]);
    for g in groups {
        assert_eq!(g.items.len(),3);
        assert_eq!(g.items[0].as_os_str(),"D:/Art/a (2).jpg");
        assert_eq!(g.items[1],PathBuf::from("D:/Art/library/icons/b.jpg"));
        assert_eq!(g.items[2],PathBuf::from("C:/Downloads/skipped.jpg"));
    }
}

#[::core::prelude::v1::test]
fn download_links_survive_move_conflict_and_reload() {
    use std::fs;
    let root=tempfile::tempdir().unwrap();
    let config=root.path().join("config");
    let inbox=root.path().join("下载");
    let archive=root.path().join("archive");
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&archive).unwrap();
    let source=inbox.join("demo.txt");
    fs::write(&source,b"original").unwrap();
    fs::write(archive.join("demo.txt"),b"existing").unwrap();
    let mut store=Store::open(config.clone()).unwrap();
    for name in ["Reference","Project"] {
        store.link_file(&source,Some(name)).unwrap();
    }
    assert_eq!(fs::read(&source).unwrap(),b"original");
    let downloads=inbox.canonicalize().unwrap();
    assert!(leaving_downloads(&[source.clone()],&archive,&downloads));
    let (tx,rx)=std::sync::mpsc::channel();
    file_ops::spawn(file_ops::Job::Transfer {
        paths:vec![source.canonicalize().unwrap()],target:archive.clone(),cut:true,
        conflict:file_ops::Conflict::KeepBoth,
    },Store::open(config.clone()).unwrap(),tx);
    let moved=loop {
        if let file_ops::Event::Done {moved,..}=rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(){break moved;}
    };
    assert_eq!(moved.len(),1);
    assert!(!source.exists());
    assert_eq!(fs::read(archive.join("demo.txt")).unwrap(),b"existing");
    sync_smart_links(&mut store.settings.smart,&moved);
    store.save().unwrap();
    let loaded=Store::open(config).unwrap();
    assert_eq!(loaded.settings.smart.len(),2);
    for folder in loaded.settings.smart {
        assert_eq!(folder.items,vec![moved[0].1.clone()]);
        assert_eq!(fs::read(&folder.items[0]).unwrap(),b"original");
    }
}

fn leaving_downloads(paths:&[PathBuf],target:&std::path::Path,downloads:&std::path::Path) -> bool {
    let download_key=Root::path_key(downloads);
    let inside=|path:&std::path::Path| path.ancestors().any(|p| Root::path_key(p)==download_key);
    !inside(target) && paths.iter().any(|p|p.parent().is_some_and(inside))
}

#[::core::prelude::v1::test]
fn moving_out_of_downloads_requires_confirmation() {
    let downloads=std::path::Path::new("C:/user/Downloads/下载");
    let files=vec![downloads.join("abc.png"),downloads.join("icons/sub.png")];
    assert!(leaving_downloads(&files,std::path::Path::new("D:/art"),downloads));
    assert!(!leaving_downloads(&files,downloads,downloads));
    assert!(!leaving_downloads(&files,&downloads.join("icons"),downloads));
    assert!(!leaving_downloads(&["C:/user/Downloads/下载2/demo.png".into()],std::path::Path::new("D:/art"),downloads));
}

impl Root {
    pub(super) fn visible_paths(&self,cx:&App)->Vec<PathBuf>{let q=self.nav.search.read(cx).content.as_ref();self.nav.entries.iter().filter(|e|backend::matches(e,q)).map(|e|e.path.clone()).collect()}
    /// 序列卡片在磁盘上是一整串帧：删 / 复制 / 拖出去都要展开，不能只动首帧。
    ///
    /// **只对「目录页里那张折叠卡片」成立**：卡片的 `path` 是首帧、`sequence` 指向整段。
    /// 「展开序列」标签里每一行都是 `Entry::read` 出来的单帧（`sequence == None`），
    /// 所以在那页拖一张出去交的就是这一张 —— 用户 2026-12-10：
    /// 「序列拖进 AE 要整段拖进去，展开后拖入是单张图」。
    pub(super) fn expand_paths(&self,paths:Vec<PathBuf>)->Vec<PathBuf>{
        expand_selected(&self.nav.entries,paths)
    }
    pub(super) fn chosen_paths(&self,cx:&App)->Vec<PathBuf>{self.expand_paths(self.visible_paths(cx).into_iter().filter(|p|self.selection.paths.contains(p) && !self.file_locked(p)).collect())}
    /// 路径比对用的统一键值：大小写和斜杠都抹平（卡片来自扫描、拖入来自系统，
    /// 两种来源写同一个文件时不能因为 `F:/a` / `F:\a` 的差异漏掉灰化）。
    pub(super) fn path_key(path:&std::path::Path)->String{
        let key=path.to_string_lossy().replace('\\',"/").trim_end_matches('/').to_lowercase();
        if let Some(unc)=key.strip_prefix("//?/unc/") { return format!("//{unc}"); }
        key.strip_prefix("//?/").unwrap_or(&key).to_owned()
    }
    /// 这个文件是否正被后台任务搬运（暂停 / 结束后立刻解锁）。
    pub(super) fn file_locked(&self,path:&std::path::Path)->bool{
        !self.job.job_paused && self.job.job_transfer && self.job.job_locked.contains(&Self::path_key(path))
    }
    pub(super) fn toggle_transfer_pause(&mut self,cx:&mut Context<Self>){
        if !self.job.busy || !self.job.job_transfer { return; }
        let paused=file_ops::toggle_paused();
        self.job.job_paused=paused;
        self.status=if paused{"文件任务已暂停，传输中的文件现在可以操作".into()}else{"文件任务已继续".into()};
        self.status_bad=false;
        cx.notify();
    }
    /// 正在拖出去的是不是**一整段序列**（目录页那张折叠卡片）：返回 (序列名, 帧数)。
    ///
    /// 拖拽提示和「已交给其他程序」的文案都靠它说实话 —— 交出去的是整段还是单帧，
    /// 不能都写成「N 个文件」（用户 2026-12-10 对 AE 的要求正是这两种要分清）。
    pub(super) fn dragged_sequence(&self)->Option<(String,usize)>{
        let DragItem::Files(paths)=self.drag.dragging.as_ref()? else{return None};
        let first=paths.first()?;
        let sequence=self.nav.entries.iter().find(|entry|&entry.path==first)?.sequence.as_ref()?;
        (paths.len()==sequence.frames()).then(||(sequence.name(),sequence.frames()))
    }
    pub(super) fn choose(&mut self,path:PathBuf,ctrl:bool,shift:bool,cx:&mut Context<Self>){let v=self.visible_paths(cx);self.selection.click(path.clone(),&v,ctrl,shift);self.nav.selected=Some(path);self.menu.menu_at=None;cx.notify();}
    pub(super) fn copy_files(&mut self,cut:bool,cx:&mut Context<Self>){if self.job.busy{return;}let paths=self.chosen_paths(cx);if paths.is_empty(){return;}self.status=format!("已{} {} 项，进入目标目录后 Ctrl+V",if cut{"剪切"}else{"复制"},paths.len());self.clipboard=Some((paths,cut));cx.notify();}
    pub(super) fn paste_files(&mut self,cx:&mut Context<Self>){
        if let Page::Smart(index)=self.nav.page {
            if let (Some(smart),Some((paths,_)))=(self.store.settings.smart.get(index),self.clipboard.clone()) {
                let name=smart.name.clone();
                self.add_to_smart(&name,DragItem::Files(paths),cx);
                if !self.status_bad {
                    if let Some((_,cut))=&mut self.clipboard { *cut=false; }
                }
            }
            return;
        }
        if self.nav.page!=Page::Files{self.status="请进入真实目录后粘贴".into();cx.notify();return;}
        let Some((paths,cut))=self.clipboard.clone() else {return};
        let target=self.nav.tabs[self.nav.active].path().to_owned();
        // 目标里已经有同名项：和「从外面拖进来」走同一套问答（覆盖 / 附加），
        // 而不是丢一句「目标已存在」就算失败。
        if !file_ops::name_conflicts(&paths,&target).is_empty(){
            self.status="有同名文件：选覆盖还是附加".into();self.status_bad=false;
            self.menu.drop_conflict=Some((paths,target,cut));cx.notify();return;
        }
        self.start_job(file_ops::Job::Transfer{paths,target,cut,conflict:file_ops::Conflict::Fail},cx);}
    pub(super) fn start_job(&mut self,job:file_ops::Job,cx:&mut Context<Self>){if self.job.busy{self.job.job_quiet=None;self.status="请等待当前文件任务完成".into();cx.notify();return;}
        if let file_ops::Job::Transfer{paths,target,cut:true,..}=&job {
            let dir=self.capture_dir.clone().unwrap_or_else(capture::default_download_dir);
            if leaving_downloads(paths,target,&dir) {
                self.menu.download_move=Some(job);
                self.status=tr("确认移动").into();
                self.status_bad=false;
                cx.notify();
                return;
            }
        }
        self.submit_job(job,cx);
    }

    pub(super) fn submit_job(&mut self,job:file_ops::Job,cx:&mut Context<Self>){
        if self.job.busy { self.status="请等待当前文件任务完成".into(); cx.notify(); return; }
        // 复制 / 移动要把内容区按住（见 `transfer_overlay`）；删除 / 改名一瞬就完，
        // 按住了反而像卡了一下。
        self.job.job_transfer=matches!(&job,file_ops::Job::Transfer{..});
        self.job.job_paused=false;
        file_ops::set_paused(false);
        self.job.job_locked.clear();
        if let file_ops::Job::Transfer{paths,..}=&job {
            // 整批都锁：排队中的那几张也别让人删 / 改，否则轮到它时会报「源不存在」。
            self.job.job_locked.extend(paths.iter().map(|p|Self::path_key(p)));
        }
        self.job.job_progress=None;
        // 移动 / 复制不再弹中间的悬浮卡片：进度直接进标题栏胶囊的任务列表，
        // 开始搬运时自动展开，让用户点一下就能看到字节进度（用户 2026-12-06）。
        if self.job.job_transfer {
            self.job.progress_open=true;
            self.view_state.volume_open=false;
            self.view_state.layout_open=false;
        }
        self.job.busy=true;self.status="文件任务已提交后台".into();let store=Store{root:self.store.root.clone(),settings:self.store.settings.clone()};file_ops::spawn(job,store,self.job.op_tx.clone());cx.notify();}
    /// 默认删除**不再弹确认**：直接进回收站（用户 2026-11-21：「默认删除不用提示，
    /// 直接删到回收站就行」）。回收站里还能还原，误删也有退路。
    pub(super) fn request_delete(&mut self,cx:&mut Context<Self>){
        if self.job.busy||self.nav.page==Page::Trash{return;}
        self.job.delete_paths=self.chosen_paths(cx);
        self.job.delete_kind=match self.nav.page{Page::Favorites=>TrashKind::Favorite,Page::Smart(i)=>match self.store.settings.smart.get(i){Some(g)=>TrashKind::Smart(g.name.clone()),None=>return},_=>TrashKind::File};
        self.menu.confirm=None;
        self.menu.menu_at=None;
        self.confirm_delete(cx);
    }
    /// 真正执行删除（回收站 / 移除链接）。`request_delete` 直接调它，不再经过确认框。
    pub(super) fn confirm_delete(&mut self,cx:&mut Context<Self>){
        self.menu.confirm=None;
        if self.job.delete_paths.is_empty(){return;}
        let paths=std::mem::take(&mut self.job.delete_paths);
        self.start_job(file_ops::Job::Delete{paths,kind:self.job.delete_kind.clone()},cx);
    }
    pub(super) fn request_rename(&mut self,w:&mut Window,cx:&mut Context<Self>){if self.job.busy{return;}let paths=self.chosen_paths(cx);if paths.len()>1{self.open_batch_rename(cx);return;}if paths.len()!=1{self.status="F2 需要恰好选择一个项目".into();cx.notify();return;}self.nav.selected=paths.first().cloned();self.show_dialog(Dialog::Rename,w,cx);}
    pub(super) fn pump_jobs(&mut self,cx:&mut Context<Self>){while let Ok(event)=self.job.op_rx.try_recv(){match event{
        file_ops::Event::Progress(progress)=>{
            // 计时线程可能比 `Done` 慢半拍：任务已经收尾时到的进度直接扔掉，
            // 否则进度条会永远停在 99%。
            if !self.job.busy{continue;}
            self.status=if progress.bytes_total>0{
                format!("{}中 {}%（{}）",progress.label,(progress.ratio()*100.0).round() as u32,progress.current)
            }else{
                format!("{} {}/{}：{}",progress.label,progress.files_done.min(progress.files_total),progress.files_total,progress.current)
            };
            if progress.paused { self.status=format!("已暂停 · {}（文件现在可以操作）",self.status); }
            if self.job.job_transfer{
                self.job.job_paused=progress.paused;
                self.job.job_progress=Some(progress);
            }
        },
        file_ops::Event::Done{messages,moved,deleted_settings,skipped}=>{
            self.job.busy=false;
            self.job.job_progress=None;
            self.job.job_transfer=false;
            self.job.job_paused=false;
            file_ops::set_paused(false);
            self.job.job_locked.clear();
            if let Some(settings)=deleted_settings{self.store.settings.trash=settings.trash;self.store.settings.favorites=settings.favorites;self.store.settings.smart=settings.smart;}
            sync_smart_links(&mut self.store.settings.smart,&moved);
            for (from,to) in &moved{
                let repath=|p:&mut PathBuf|{if let Some(new)=moved_path(p,from,to){*p=new;}};
                for p in &mut self.store.settings.roots{repath(p);}for p in &mut self.store.settings.favorites{repath(p);}
                for g in &mut self.store.settings.favorite_groups { for p in &mut g.items { repath(p); } }
                for tab in &mut self.nav.tabs{for p in &mut tab.history{repath(p);}}
                if let Some((paths,true))=&mut self.clipboard{paths.retain(|p|p!=from);}
                // 树的子项缓存和展开状态跟着路径走；否则移动后整行消失，
                // 看起来就像文件夹被折叠了（用户 2026-12-06）。
                self.tree_repath_prefix(from, to);
            }
            if self.clipboard.as_ref().is_some_and(|(p,_)|p.is_empty()){self.clipboard=None;}
            let failures=messages.iter().filter(|m|m.contains("失败：")).count();
            // 跳过的不算成功：单独报出来，用户才知道「拖进去 10 个只落地 7 个」。
            let summary=if skipped>0{
                format!("任务结束：成功 {}，内容重复跳过 {}，失败 {}",messages.len()-failures-skipped,skipped,failures)
            }else{
                format!("任务结束：成功 {}，失败 {}",messages.len()-failures,failures)
            };
            
            let save=self.store.save();
            // 左侧树里删目录只摘这一条：整棵树清空 / 整页重扫会让列表闪一下，
            // 当前标签在已删目录里时还会冒出 os error 3（用户 2026-11-30）。
            if let Some(paths)=self.job.job_quiet.take(){self.drop_paths_quiet(&paths,cx);}
            else{
                // 以前这里 `tree.clear()`：任何复制 / 移动 / 删除都会把整棵树的
                // 子项缓存清掉，展开状态还在、行却没了，看起来就是「文件夹自己折叠了」。
                // 现在只重读正展开的目录（移动过的路径已按前缀搬到新位置）。
                self.refresh_expanded_tree();
                self.refresh_light(cx);
            }
            self.status=summary;
            self.status_bad=failures>0;
            if let Err(e)=save{self.status=format!("文件任务已结束，但配置保存失败：{e:#}");self.status_bad=true;}
        }
    }cx.notify();}}
}

/// 把「选中的条目路径」换成「磁盘上真正要动的路径」。
///
/// 目录页里折叠出来的序列卡片是**一整段帧的代言人**（`Entry.sequence`）：
/// 删、复制、拖出去都得展开成整段，否则只动首帧。
/// 展开序列标签里的行是单帧（`sequence == None`），原样返回 —— 拖一张就是一张。
pub(super) fn expand_selected(entries: &[Entry], chosen: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(chosen.len());
    for path in chosen {
        match entries.iter().find(|entry| entry.path == path).and_then(|entry| entry.sequence.as_ref()) {
            Some(sequence) => out.extend(sequence.files.iter().cloned()),
            None => out.push(path),
        }
    }
    out
}

#[cfg(test)]
mod transfer_lock_tests {
    use super::Root;
    use std::path::Path;

    #[test]
    fn path_key_ignores_slash_direction_and_case() {
        assert_eq!(Root::path_key(Path::new(r"F:\Shots\A.PNG")), Root::path_key(Path::new("f:/shots/a.png")));
        assert_ne!(Root::path_key(Path::new("f:/shots/a.png")), Root::path_key(Path::new("f:/shots/ab.png")));
    }
}

#[cfg(test)]
mod drag_payload_tests {
    // 只用显式导入：`use super::*` 会把整个 `Root` 的宏展开带进来，
    // `#[test]` 展开时直接撞到递归上限（实测）。
    use super::expand_selected;
    use crate::backend::Entry;
    use std::path::PathBuf;

    fn frame(name: &str) -> Entry {
        Entry {
            path: PathBuf::from(format!(r"F:/seq/{name}")),
            name: name.to_string(),
            dir: false,
            size: 1,
            modified: 0,
            kind: serpent_core::MediaKind::Image,
            sequence: None,
        }
    }

    /// 目录页里折叠的序列卡片拖出去 = **整段帧**，而且按编号升序（AE 靠这个认序列）。
    #[test]
    fn folded_sequence_card_hands_the_whole_run() {
        let entries = crate::sequence::collapse(
            vec![frame("shot_0002.png"), frame("shot_0001.png"), frame("shot_0003.png")],
            2,
        );
        let first = entries.iter().find(|entry| entry.is_sequence()).expect("应折成序列").path.clone();
        let expanded = expand_selected(&entries, vec![first.clone()]);
        let names: Vec<String> = expanded.iter().map(|path| path.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["shot_0001.png", "shot_0002.png", "shot_0003.png"]);
    }

    /// 展开序列标签里的一行拖出去 = **只有这一张**（不因为名字像序列就把整段带出去）。
    #[test]
    fn frames_tab_row_hands_a_single_frame() {
        let single = frame("shot_0007.png");
        assert_eq!(expand_selected(std::slice::from_ref(&single), vec![single.path.clone()]), vec![single.path]);
    }

    /// 普通文件与目录原样交出；多个选中项逐个处理，序列只在原位展开一次。
    #[test]
    fn mixed_selection_keeps_order_and_plain_items() {
        let mut entries = crate::sequence::collapse(
            vec![frame("a_0001.png"), frame("a_0002.png")],
            2,
        );
        let seq_first = entries.iter().find(|entry| entry.is_sequence()).expect("应折成序列").path.clone();
        let plain = frame("note.txt");
        entries.push(plain.clone());
        let expanded = expand_selected(&entries, vec![plain.path.clone(), seq_first]);
        assert_eq!(expanded.first(), Some(&plain.path));
        assert_eq!(expanded.len(), 3, "1 个普通文件 + 2 帧");
    }
}
