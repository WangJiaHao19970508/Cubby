//! 把要装的东西压进安装器里，再编一份图标 + 版本信息。
//!
//! payload 格式（整体再做一次 deflate）：
//!   u32 count
//!   每个文件：u16 名字长度 | 名字(utf8, 可带 `\` 子目录) | u64 数据长度 | 数据
//!
//! 之所以自己拼这么个格式：安装器是**单个 exe**，不依赖任何外部打包工具
//! （这台机器上没有 Inno Setup / NSIS），一个 flate2 就够。
//!
//! **FFmpeg 一起装进去**：视频/音频的缩略图与播放全靠它，装出来的版本不能
//! 指望用户机器上已经有一份（也不能指望它在 PATH 里）。两个 exe 共 320MB，
//! 压完安装器约 190MB —— 换来的是装完即用、不依赖任何外部路径。

use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// payload 里的一个条目：内容可以是内存里的字节，也可以是磁盘上的大文件
/// （FFmpeg 两个 exe 各 160MB，整块读进内存没必要，流式过编码器即可）。
enum Entry {
    Bytes(Vec<u8>),
    File(PathBuf),
}

impl Entry {
    fn len(&self) -> u64 {
        match self {
            Entry::Bytes(bytes) => bytes.len() as u64,
            Entry::File(path) => fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        }
    }

    /// 64KB 一块喂给编码器，峰值内存只有这一块。
    fn feed(&self, out: &mut impl Write) -> io::Result<()> {
        match self {
            Entry::Bytes(bytes) => out.write_all(bytes),
            Entry::File(path) => {
                let mut file = File::open(path)?;
                let mut buffer = vec![0u8; 64 * 1024];
                loop {
                    let read = file.read(&mut buffer)?;
                    if read == 0 {
                        return Ok(());
                    }
                    out.write_all(&buffer[..read])?;
                }
            }
        }
    }
}

/// FFmpeg 放在哪：环境变量优先，其次 `dist\media-binaries\`，最后本机 `C:\tools\ffmpeg`。
fn ffmpeg_dir() -> PathBuf {
    let has_tools = |dir: &Path| dir.join("ffmpeg.exe").is_file() && dir.join("ffprobe.exe").is_file();
    if let Some(dir) = env::var_os("CUBBY_FFMPEG_DIR").map(PathBuf::from) {
        if has_tools(&dir) {
            return dir;
        }
        panic!("CUBBY_FFMPEG_DIR={} 里没有 ffmpeg.exe + ffprobe.exe", dir.display());
    }
    for candidate in ["../../dist/media-binaries", r"C:\tools\ffmpeg"] {
        let dir = PathBuf::from(candidate);
        if has_tools(&dir) {
            return dir;
        }
    }
    panic!(
        "找不到 FFmpeg：把 ffmpeg.exe + ffprobe.exe 放进 dist\\media-binaries\\，\
         或者设环境变量 CUBBY_FFMPEG_DIR 指向它们所在目录"
    );
}

/// 递归收集 `browser-extension/` 下的所有文件，返回 (相对路径, 内容)。
///
/// 相对路径用 `\` 分隔（payload 里的名字就是这么写的），保留 `icons\` 这种子目录。
fn collect_extension(root: &Path, prefix: &str, out: &mut Vec<(String, Vec<u8>)>) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}\\{name}") };
        if path.is_dir() {
            collect_extension(&path, &rel, out);
        } else if let Ok(bytes) = fs::read(&path) {
            out.push((rel, bytes));
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=../../dist/cubby-gpui.exe");
    println!("cargo:rerun-if-changed=../../dist/README.md");
    println!("cargo:rerun-if-changed=../../crates/cubby-gpui/Cargo.toml");
    println!("cargo:rerun-if-changed=../../crates/cubby-gpui/assets/cubby.ico");
    println!("cargo:rerun-if-changed=../../browser-extension");
    if let Some(dir) = env::var_os("CUBBY_FFMPEG_DIR") {
        println!("cargo:rerun-if-env-changed=CUBBY_FFMPEG_DIR");
        let dir = PathBuf::from(dir);
        println!("cargo:rerun-if-changed={}", dir.join("ffmpeg.exe").display());
        println!("cargo:rerun-if-changed={}", dir.join("ffprobe.exe").display());
    }

    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));

    // 界面上显示的内嵌程序版本，跟着 cubby-gpui/Cargo.toml 走（安装包自己的修订号另算）。
    let app_cargo = fs::read_to_string("../../crates/cubby-gpui/Cargo.toml").expect("读 cubby-gpui/Cargo.toml");
    let app_version = app_cargo
        .lines()
        .find_map(|line| line.trim().strip_prefix("version = ").map(|v| v.trim().trim_matches('"')))
        .expect("cubby-gpui/Cargo.toml 里没有 version")
        .to_string();
    fs::write(out.join("app_version.txt"), &app_version).expect("写 app_version.txt");

    // ---- payload ----
    let payload = Path::new("../../dist/cubby-gpui.exe");
    // 读 payload 会踩两个坑，分开说清楚：
    //   1) 还没构建过 / 部署过 → 让用户先跑打包脚本；
    //   2) 文件正被占用（绿色版 Cubby 还开着、杀毒软件在扫 46MB 的新 exe）→
    //      以前一律报「先构建并部署 GPUI 版」，误导成构建没做，实际只需关掉进程。
    let mut last_error = None;
    let mut exe = None;
    for attempt in 0..5 {
        match fs::read(payload) {
            Ok(bytes) => {
                exe = Some(bytes);
                break;
            }
            Err(error) => {
                last_error = Some(error);
                // 占用往往是扫描/退出收尾带来的，等一等通常自己就放开了。
                std::thread::sleep(std::time::Duration::from_millis(200 * (attempt + 1)));
            }
        }
    }
    let exe = exe.unwrap_or_else(|| {
        panic!(
            "读不到 {}（{}）：\n\
             如果还没构建过，用 tools\\package.cmd 打包（它会先构建再复制到这里）；\n\
             如果文件确实存在，多半是被占用了 —— 关掉正在运行的 Cubby（含从 dist 启动的\
             那份），或等杀毒软件扫完再试。",
            payload.display(),
            last_error.map(|e| e.to_string()).unwrap_or_default()
        )
    });
    let media = ffmpeg_dir();
    eprintln!("setup: FFmpeg 来自 {}", media.display());
    let mut files: Vec<(&str, Entry)> = vec![
        ("Cubby.exe", Entry::Bytes(exe)),
        (
            "Cubby.ico",
            Entry::Bytes(fs::read("../../crates/cubby-gpui/assets/cubby.ico").expect("图标")),
        ),
        (
            "README.md",
            Entry::Bytes(fs::read("../../dist/README.md").unwrap_or_else(|_| b"Cubby".to_vec())),
        ),
        (
            r"media-binaries\ffmpeg.exe",
            Entry::File(media.join("ffmpeg.exe")),
        ),
        (
            r"media-binaries\ffprobe.exe",
            Entry::File(media.join("ffprobe.exe")),
        ),
    ];

    // 浏览器扩展（0.1.301）：装到 `<安装目录>\browser-extension\`。
    // 主程序设置页的「安装到本机」会从这里拷到 `%USERPROFILE%\.cubby\`，
    // 让用户在浏览器里只需要选一个固定目录。
    let ext_root = Path::new("../../browser-extension");
    if ext_root.join("manifest.json").is_file() {
        let mut ext_files = Vec::new();
        collect_extension(ext_root, "", &mut ext_files);
        eprintln!("setup: 浏览器扩展 {} 个文件", ext_files.len());
        for (rel, bytes) in ext_files {
            files.push((Box::leak(format!(r"browser-extension\{rel}").into_boxed_str()), Entry::Bytes(bytes)));
        }
    } else {
        eprintln!("setup: 没找到 browser-extension，跳过扩展打包");
    }

    let unpacked: u64 = files.iter().map(|(_, e)| e.len()).sum();
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(6));
    enc.write_all(&(files.len() as u32).to_le_bytes())
        .expect("压缩 payload");
    // 解压总字节数：安装器拿它算进度条百分比（运行时不用再解一遍）。
    enc.write_all(&unpacked.to_le_bytes()).expect("压缩 payload");
    for (name, entry) in &files {
        enc.write_all(&(name.len() as u16).to_le_bytes())
            .expect("压缩 payload");
        enc.write_all(name.as_bytes()).expect("压缩 payload");
        enc.write_all(&entry.len().to_le_bytes()).expect("压缩 payload");
        entry.feed(&mut enc).expect("压缩 payload");
    }
    let packed = enc.finish().expect("压缩 payload");
    eprintln!(
        "setup payload: {:.1} MB → {:.1} MB",
        unpacked as f64 / 1048576.0,
        packed.len() as f64 / 1048576.0
    );
    fs::write(out.join("payload.bin"), packed).expect("写 payload.bin");

    // ---- 图标 + 版本信息 ----
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // 版本号跟着 `Cargo.toml` 走（0.1.58 → 0,1,58,0），资源管理器属性里能看到。
    let version = env::var("CARGO_PKG_VERSION").expect("版本");
    let mut parts: Vec<u32> = version.split('.').filter_map(|p| p.parse().ok()).collect();
    while parts.len() < 4 {
        parts.push(0);
    }
    let rc = format!(
        r#"1 ICON "cubby.ico"
1 VERSIONINFO
FILEVERSION {a},{b},{c},{d}
PRODUCTVERSION {a},{b},{c},{d}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Cubby"
      VALUE "FileDescription", "Cubby 安装程序"
      VALUE "FileVersion", "{v}"
      VALUE "ProductName", "Cubby"
      VALUE "ProductVersion", "{v}"
      VALUE "LegalCopyright", "MIT"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        a = parts[0],
        b = parts[1],
        c = parts[2],
        d = parts[3],
        v = version
    );
    let rc_path = out.join("setup.rc");
    fs::write(&rc_path, rc).expect("写 setup.rc");

    let object = out.join("setup_icon.o");
    let windres = env::var_os("WINDRES")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("windres"));
    // `-I` 指到图标目录：rc 里的 `cubby.ico` 是相对它找的。
    // `-c 65001` 让 windres 按 UTF-8 读 rc —— 否则中文 FileDescription 会变乱码。
    let status = Command::new(&windres)
        .args(["-I", "../../crates/cubby-gpui/assets", "-c", "65001", "-i"])
        .arg(&rc_path)
        .arg("-o")
        .arg(&object)
        .status()
        .unwrap_or_else(|e| panic!("调不起 windres（{}）：{e}", windres.display()));
    if !status.success() {
        panic!("windres 编译 setup.rc 失败（{status}）");
    }
    println!("cargo:rustc-link-arg={}", object.display());
}
