//! 编译 vendored 的 ufbx（MIT，单文件 C 库）与本地桥接。
//!
//! 本机是 `x86_64-pc-windows-gnu` 工具链，`cc` 会挑 gcc（mingw），不需要 MSVC。
//! 集成要点见 crates/serpent-model/third_party/ufbx/ 下的文件。

fn main() {
    let dir = std::path::Path::new("third_party/ufbx");
    let mut build = cc::Build::new();
    build
        .file(dir.join("ufbx.c"))
        .file(dir.join("fbx_bridge.c"))
        .include(dir)
        // ufbx 是大型第三方 C 源码，自带的告警对我们没意义。
        .warnings(false);
    if build.get_compiler().is_like_gnu() {
        build.flag_if_supported("-w");
    }
    build.compile("serpent_ufbx");

    for name in ["ufbx.c", "ufbx.h", "fbx_bridge.c", "fbx_bridge.h"] {
        println!("cargo:rerun-if-changed={}", dir.join(name).display());
    }
}
