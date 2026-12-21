//! 临时测速工具（不属于产品代码，可随时删除）。
//!
//! 对目录里的视频逐个生成 320px 缩略图，对比两条抽帧路径：
//! * `old`：全尺寸 PNG → Rust 解码 → Lanczos 缩到 320（2026-12-03 之前的做法）
//! * `new`：ffmpeg 解码时直接缩到 320 出 JPEG
//!
//! cargo run --release --example thumb_bench -- <目录> [个数]

use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().unwrap_or_else(|| ".".into());
    let limit: usize = args.next().and_then(|v| v.parse().ok()).unwrap_or(8);
    let out = std::env::temp_dir().join("cubby-thumb-bench");
    let _ = std::fs::create_dir_all(&out);

    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("目录读不了")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .map(|ext| ext.eq_ignore_ascii_case("mp4"))
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    if files.is_empty() {
        println!("{} 里没有 mp4", dir);
        return;
    }

    for (mode, path, index) in files
        .iter()
        .take(limit)
        .enumerate()
        .flat_map(|(index, path)| [("old", path, index), ("new", path, index)])
    {
        let id = format!("bench-{mode}-{index}");
        let start = Instant::now();
        let outcome = if mode == "old" {
            serpent_media::frame::decode_poster(path).map_err(|e| e.to_string()).and_then(|(frame, _)| {
                serpent_thumb::write_png(frame, &id, &out, 320)
                    .map(|thumb| (thumb.source_width, thumb.source_height))
                    .map_err(|e| e.to_string())
            })
        } else {
            serpent_thumb::generate(path, &id, &out, 320)
                .map(|thumb| (thumb.source_width, thumb.source_height))
                .map_err(|e| e.to_string())
        };
        let millis = start.elapsed().as_millis();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        match outcome {
            Ok((width, height)) => println!("{mode:>3} {millis:>5} ms  {width}x{height}  {name}"),
            Err(error) => println!("{mode:>3} {millis:>5} ms  FAIL {name}：{error}"),
        }
    }
}
