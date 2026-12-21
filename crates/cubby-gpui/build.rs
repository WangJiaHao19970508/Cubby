//! exe 图标：`assets/cubby.rc` 里只有一行 `1 ICON "cubby.ico"`，
//! 用 mingw 的 windres 编成 COFF 对象交给链接器。
//!
//! 之前没有这个 build.rs，rc / ico 躺在 assets 里从没进过 PE 资源段，
//! 资源管理器 / 任务栏显示的都是系统默认 exe 图标。

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/cubby.rc");
    println!("cargo:rerun-if-changed=assets/cubby.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let object = out.join("cubby_icon.o");

    let windres = env::var_os("WINDRES")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("windres"));
    // `-I assets`：rc 里的 `cubby.ico` 相对它找。
    let status = Command::new(&windres)
        .args(["-I", "assets", "-c", "65001", "-i", "assets/cubby.rc", "-o"])
        .arg(&object)
        .status()
        .unwrap_or_else(|e| panic!("调不起 windres（{}）：{e}", windres.display()));
    if !status.success() {
        panic!("windres 编译 assets/cubby.rc 失败（{status}）");
    }

    println!("cargo:rustc-link-arg={}", object.display());
}
