use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

#[derive(Default,Debug)]
pub struct Control {
    stopped: AtomicBool,
    paused: AtomicBool,
}

impl Control {
    pub fn paused(&self) -> bool { self.paused.load(Ordering::Acquire) }
    pub fn pause(&self) { self.paused.store(true,Ordering::Release); }
    pub fn toggle(&self) { self.paused.fetch_xor(true, Ordering::AcqRel); }
    pub fn cancelled(&self) -> bool { self.stopped.load(Ordering::Acquire) }
    pub fn cancel(&self) { self.stopped.store(true,Ordering::Release); }
    pub fn wait(&self) -> bool {
        while self.paused() && !self.cancelled() { std::thread::sleep(Duration::from_millis(50)); }
        !self.cancelled()
    }
}

// Keep the handle bound to this particular child, even if Windows reuses its PID.
// The worker reading ffmpeg stdout may block, so monitor it on a separate thread.
#[cfg(windows)]
pub fn monitor(child:&std::process::Child, control:&Arc<Control>) -> Monitor {
    use std::os::windows::io::{AsHandle,AsRawHandle};
    use std::ffi::c_void;
    #[link(name="ntdll")]
    unsafe extern "system" {
        fn NtSuspendProcess(handle:*mut c_void)->i32;
        fn NtResumeProcess(handle:*mut c_void)->i32;
    }
    let done=Arc::new(AtomicBool::new(false));
    let stop=done.clone();
    let control=control.clone();
    if let Ok(handle)=child.as_handle().try_clone_to_owned() {
        std::thread::spawn(move || {
            let mut suspended=false;
            loop {
                let exit=stop.load(Ordering::Acquire) || control.cancelled();
                let pause=!exit && control.paused();
                if pause!=suspended {
                    let status=unsafe { if pause {NtSuspendProcess(handle.as_raw_handle())} else {NtResumeProcess(handle.as_raw_handle())} };
                    if status>=0 { suspended=pause; }
                }
                if exit { break; }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
    }
    Monitor(done)
}
pub struct Monitor(Arc<AtomicBool>);
impl Drop for Monitor {
    fn drop(&mut self) {self.0.store(true,Ordering::Release);}
}

#[test]
fn cancel_releases_paused_worker() {
    let c=Arc::new(Control::default());
    c.toggle();
    let a=c.clone();
    let worker=std::thread::spawn(move||a.wait());
    c.cancel();
    assert!(!worker.join().unwrap());
}

#[cfg(windows)]
#[test]
fn ffmpeg_pauses_and_finishes_after_resume() {
    use std::os::windows::process::CommandExt;
    use std::process::{Command,Stdio};
    let Some(binary)=std::env::var_os("SERPENT_FFMPEG") else {return};
    let mut child=Command::new(binary).creation_flags(0x08000000)
        .args(["-nostdin","-loglevel","error","-re","-f","lavfi","-i","color=size=64x64:rate=10","-t","0.6","-f","null","-"])
        .stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap();
    let c=Arc::new(Control::default());
    c.pause();
    let _monitor=monitor(&child,&c);
    std::thread::sleep(Duration::from_millis(1250));
    assert!(child.try_wait().unwrap().is_none());
    c.toggle();
    for _ in 0..80 {
        if let Some(status)=child.try_wait().unwrap(){ assert!(status.success()); return; }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _=child.kill();
    let _=child.wait();
    panic!("transcoder did not resume");
}
