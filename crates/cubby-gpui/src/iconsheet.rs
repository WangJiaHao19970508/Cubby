//! 诊断用：把所有（修过之后的）库图标画成一张大图，`--icon-sheet <out.png> [cell]`。
//!
//! 走的是和界面同一份 `kubai::geometry()`（含 `normalize` 的平移/去孤立小方块），
//! 所以这张图能代表界面里真正画出来的样子 —— 用来核对某颗图标有没有跑偏/被裁。
use crate::kubai;

pub fn write(out: &str, cell: u32) -> std::io::Result<()> {
    let names: Vec<&'static str> = kubai::names().collect();
    let cols = 10u32;
    let rows = (names.len() as u32).div_ceil(cols);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(cols * cell, rows * cell)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "画布太大"))?;
    pixmap.fill(resvg::tiny_skia::Color::from_rgba8(0x14, 0x14, 0x14, 255));
    for (index, name) in names.iter().enumerate() {
        let gx = (index as u32 % cols) * cell;
        let gy = (index as u32 / cols) * cell;
        let Some(geom) = kubai::geometry(name) else { continue };
        let scale = cell as f32 * 0.82 / 31.0;
        // 数据坐标 x∈[0,31]、y∈[-3,28] → 格子坐标。
        let map = |(x, y): (f32, f32)| (gx as f32 + 2.0 + x * scale, gy as f32 + 2.0 + (y + 3.0) * scale);
        let mut paint = |line: &[(f32, f32)], fill: bool| {
            let mut pb = if fill {
                resvg::tiny_skia::PathBuilder::new()
            } else {
                resvg::tiny_skia::PathBuilder::new()
            };
            for (i, p) in line.iter().enumerate() {
                let (x, y) = map(*p);
                if i == 0 { pb.move_to(x, y) } else { pb.line_to(x, y) }
            }
            if fill { pb.close(); }
            let Some(path) = pb.finish() else { return };
            let mut paint = resvg::tiny_skia::Paint::default();
            paint.set_color(resvg::tiny_skia::Color::from_rgba8(0xff, 0xff, 0xff, if fill { 46 } else { 255 }));
            paint.anti_alias = true;
            if fill {
                pixmap.fill_path(&path, &paint, resvg::tiny_skia::FillRule::Winding, resvg::tiny_skia::Transform::identity(), None);
            } else {
                let stroke = resvg::tiny_skia::Stroke { width: (1.4 * scale).max(1.0), ..Default::default() };
                pixmap.stroke_path(&path, &paint, &stroke, resvg::tiny_skia::Transform::identity(), None);
            }
        };
        for (rest, _) in &geom.fills { paint(rest, true); }
        for (rest, _) in &geom.strokes { paint(rest, false); }
    }
    pixmap.save_png(out)?;
    println!("图标表：{} 颗 → {out}（{cols} 列，每格 {cell}px）", names.len());
    Ok(())
}
