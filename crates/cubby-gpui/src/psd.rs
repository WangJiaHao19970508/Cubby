//! 最小可用的分层 PSD 写出器。
//!
//! 只覆盖拼贴需要的子集：8 位 RGB + 透明通道、普通混合（`norm`）、RLE 压缩。
//! 这样 Photoshop / Affinity /  Photopea 打开后每张图是独立图层，位置和大小都对得上，
//! 还能继续逐个换图或调色（用户 2026-12-04：「希望支持输出 psd」）。
//!
//! 格式参考 Adobe Photoshop File Format Specification：
//! 文件头 → 颜色模式数据 → 图像资源 → 图层与蒙版信息 → 合成图数据。
//! 所有整数都是**大端**。

use std::io::Write;
use std::path::Path;

/// 一层要写进 PSD 的位图：`x/y` 是它在画布上的左上角。
pub struct Layer {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub image: image::RgbaImage,
}

/// 分层 PSD 的节点。`Group` 会写成真正的 PSD 图层组；`nodes` 的顺序就是
/// Photoshop 面板里**从上到下**的顺序。
pub enum Node {
    Group {
        name: String,
        visible: bool,
        children: Vec<Node>,
    },
    Layer {
        layer: Layer,
        visible: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Layer,
    GroupHead,
    GroupEnd,
}

struct FlatRecord<'a> {
    name: &'a str,
    visible: bool,
    section: Section,
    layer: Option<&'a Layer>,
}

fn flatten<'a>(nodes: &'a [Node], out: &mut Vec<FlatRecord<'a>>, depth: usize) -> anyhow::Result<()> {
    if depth > 64 {
        anyhow::bail!("PSD 图层组嵌套超过 64 层");
    }
    for node in nodes {
        match node {
            Node::Group { name, visible, children } => {
                out.push(FlatRecord { name, visible: *visible, section: Section::GroupHead, layer: None });
                flatten(children, out, depth + 1)?;
                out.push(FlatRecord { name: "</Layer group>", visible: true, section: Section::GroupEnd, layer: None });
            }
            Node::Layer { layer, visible } => {
                out.push(FlatRecord { name: &layer.name, visible: *visible, section: Section::Layer, layer: Some(layer) });
            }
        }
    }
    Ok(())
}

/// PackBits 行程编码（PSD 的 RLE 就是它）。
fn packbits(row: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(row.len() + 8);
    let mut i = 0;
    while i < row.len() {
        // 先看有没有连续重复
        let mut run = 1;
        while i + run < row.len() && row[i + run] == row[i] && run < 128 {
            run += 1;
        }
        if run >= 3 {
            out.push((257 - run) as u8); // -(run-1) 的补码
            out.push(row[i]);
            i += run;
            continue;
        }
        // 字面量：直到出现三连重复或满 128
        let start = i;
        let mut j = i;
        while j < row.len() && j - start < 128 {
            if j + 2 < row.len() && row[j] == row[j + 1] && row[j] == row[j + 2] {
                break;
            }
            j += 1;
        }
        let len = j - start;
        out.push((len - 1) as u8);
        out.extend_from_slice(&row[start..j]);
        i = j;
    }
    out
}

/// 把一个通道按行做 RLE，返回（每行字节数, 打包后的数据）。
fn rle_rows(plane: &[u8], width: usize, height: usize) -> (Vec<u32>, Vec<u8>) {
    let mut counts = Vec::with_capacity(height);
    let mut body = Vec::with_capacity(plane.len() / 2);
    for y in 0..height {
        let row = &plane[y * width..(y + 1) * width];
        let packed = packbits(row);
        counts.push(packed.len() as u32);
        body.extend_from_slice(&packed);
    }
    (counts, body)
}

fn plane_of(image: &image::RgbaImage, channel: usize) -> Vec<u8> {
    image.pixels().map(|p| p.0[channel]).collect()
}

/// 写一个分层 PSD。
///
/// `merged` 是合成图（必须是 `width × height`），`layers` 顺序 = 从下到上。
pub fn write(
    dest: &Path,
    width: u32,
    height: u32,
    merged: &image::RgbaImage,
    layers: &[Layer],
) -> anyhow::Result<()> {
    if merged.width() != width || merged.height() != height {
        anyhow::bail!("合成图尺寸和画布不一致");
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(dest)?;
    let mut out = std::io::BufWriter::new(file);

    // ---- 文件头 ----
    out.write_all(b"8BPS")?;
    out.write_all(&1u16.to_be_bytes())?; // version
    out.write_all(&[0u8; 6])?; // reserved
    out.write_all(&4u16.to_be_bytes())?; // channels
    out.write_all(&height.to_be_bytes())?;
    out.write_all(&width.to_be_bytes())?;
    out.write_all(&8u16.to_be_bytes())?; // depth
    out.write_all(&3u16.to_be_bytes())?; // RGB
    out.write_all(&0u32.to_be_bytes())?; // color mode data
    out.write_all(&0u32.to_be_bytes())?; // image resources

    // ---- 图层与蒙版信息 ----
    let mut records: Vec<u8> = Vec::new();
    let mut pixels: Vec<u8> = Vec::new();
    for layer in layers {
        let (w, h) = (layer.image.width(), layer.image.height());
        let (left, top) = (layer.x, layer.y);
        // 每层四个通道（R/G/B/A），先算好长度，因为记录里要填。
        let mut channels: Vec<Vec<u8>> = Vec::with_capacity(4);
        for channel in 0..4 {
            let plane = plane_of(&layer.image, channel);
            let (counts, body) = rle_rows(&plane, w as usize, h as usize);
            let mut data = Vec::with_capacity(2 + counts.len() * 2 + body.len());
            data.extend_from_slice(&1u16.to_be_bytes()); // RLE
            for count in counts {
                data.extend_from_slice(&(count.min(u16::MAX as u32) as u16).to_be_bytes());
            }
            data.extend_from_slice(&body);
            channels.push(data);
        }

        records.extend_from_slice(&top.to_be_bytes());
        records.extend_from_slice(&left.to_be_bytes());
        records.extend_from_slice(&(top + h as i32).to_be_bytes());
        records.extend_from_slice(&(left + w as i32).to_be_bytes());
        records.extend_from_slice(&4u16.to_be_bytes());
        for (index, data) in channels.iter().enumerate() {
            let id: i16 = match index {
                0 => 0,
                1 => 1,
                2 => 2,
                _ => -1,
            };
            records.extend_from_slice(&id.to_be_bytes());
            records.extend_from_slice(&(data.len() as u32).to_be_bytes());
        }
        records.extend_from_slice(b"8BIM");
        records.extend_from_slice(b"norm");
        records.push(255); // opacity
        records.push(0); // clipping
        records.push(0); // flags
        records.push(0); // filler

        // 扩展数据：蒙版信息、混合范围、图层名（Pascal 串补齐到 4 字节）。
        let mut extra: Vec<u8> = Vec::new();
        extra.extend_from_slice(&0u32.to_be_bytes()); // layer mask
        extra.extend_from_slice(&0u32.to_be_bytes()); // blending ranges
        let mut name = layer.name.as_bytes().to_vec();
        name.truncate(255);
        extra.push(name.len() as u8);
        extra.extend_from_slice(&name);
        // Pascal 名按 4 字节对齐；否则下面的 luni 块会从错误位置开始，
        // Photoshop / 自带解析器都会把图层名读成乱码，也会错过 lsct 分组标记。
        while extra.len() % 4 != 0 {
            extra.push(0);
        }
        // 额外的 Unicode 图层名：Pascal 名是单字节，中文文件名在 PS 里会乱码。
        let unicode: Vec<u16> = layer.name.encode_utf16().collect();
        let mut luni: Vec<u8> = Vec::with_capacity(4 + unicode.len() * 2);
        luni.extend_from_slice(&(unicode.len() as u32).to_be_bytes());
        for unit in &unicode {
            luni.extend_from_slice(&unit.to_be_bytes());
        }
        while luni.len() % 4 != 0 {
            luni.push(0);
        }
        extra.extend_from_slice(b"8BIM");
        extra.extend_from_slice(b"luni");
        extra.extend_from_slice(&(luni.len() as u32).to_be_bytes());
        extra.extend_from_slice(&luni);
        while extra.len() % 4 != 0 {
            extra.push(0);
        }
        records.extend_from_slice(&(extra.len() as u32).to_be_bytes());
        records.extend_from_slice(&extra);

        for data in channels {
            pixels.extend_from_slice(&data);
        }
    }

    let mut layer_info: Vec<u8> = Vec::new();
    layer_info.extend_from_slice(&(layers.len() as i16).to_be_bytes());
    layer_info.extend_from_slice(&records);
    layer_info.extend_from_slice(&pixels);
    if layer_info.len() % 2 == 1 {
        layer_info.push(0); // 这一节要求偶数长度
    }

    let mut section: Vec<u8> = Vec::new();
    section.extend_from_slice(&(layer_info.len() as u32).to_be_bytes());
    section.extend_from_slice(&layer_info);
    section.extend_from_slice(&0u32.to_be_bytes()); // 全局图层蒙版信息
    out.write_all(&(section.len() as u32).to_be_bytes())?;
    out.write_all(&section)?;

    // ---- 合成图数据（RLE，逐通道） ----
    out.write_all(&1u16.to_be_bytes())?;
    let mut counts: Vec<u32> = Vec::with_capacity(4 * height as usize);
    let mut body: Vec<u8> = Vec::new();
    for channel in 0..4 {
        let plane = plane_of(merged, channel);
        let (row_counts, rows) = rle_rows(&plane, width as usize, height as usize);
        counts.extend_from_slice(&row_counts);
        body.extend_from_slice(&rows);
    }
    for count in counts {
        out.write_all(&count.to_be_bytes())?;
    }
    out.write_all(&body)?;
    out.flush()?;
    Ok(())
}

/// 写一棵带真实图层组的分层 PSD（Photoshop / Affinity / Photopea 可继续编辑）。
///
/// `nodes` 的顺序 = 图层面板从**上到下**。`merged` 是打开文件时先看到的合成图。
pub fn write_tree(
    dest: &Path,
    width: u32,
    height: u32,
    merged: &image::RgbaImage,
    nodes: &[Node],
) -> anyhow::Result<()> {
    if merged.width() != width || merged.height() != height {
        anyhow::bail!("合成图尺寸和画布不一致");
    }
    let mut flat = Vec::new();
    flatten(nodes, &mut flat, 0)?;
    if flat.len() > i16::MAX as usize {
        anyhow::bail!("PSD 图层数量过多（{}）", flat.len());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(dest)?;
    let mut out = std::io::BufWriter::new(file);

    out.write_all(b"8BPS")?;
    out.write_all(&1u16.to_be_bytes())?;
    out.write_all(&[0u8; 6])?;
    out.write_all(&4u16.to_be_bytes())?;
    out.write_all(&height.to_be_bytes())?;
    out.write_all(&width.to_be_bytes())?;
    out.write_all(&8u16.to_be_bytes())?;
    out.write_all(&3u16.to_be_bytes())?;
    out.write_all(&0u32.to_be_bytes())?;
    out.write_all(&0u32.to_be_bytes())?;

    let mut records: Vec<u8> = Vec::new();
    let mut pixels: Vec<u8> = Vec::new();
    // `flat` 是面板顺序（自上而下：组头 → 内容 → 结束标记），但 PSD 文件里图层记录
    // 和像素都必须**自下而上**存。这里反着写，否则读回来组头排在内容前面，
    // 面板里所有图层会缩进在同一级（`written_grouped_psd_*` 测出来的）。
    for flat_record in flat.iter().rev() {
        let (w, h, left, top) = match flat_record.layer {
            Some(layer) => (layer.image.width(), layer.image.height(), layer.x, layer.y),
            None => (0, 0, 0, 0),
        };
        records.extend_from_slice(&top.to_be_bytes());
        records.extend_from_slice(&left.to_be_bytes());
        records.extend_from_slice(&(top + h as i32).to_be_bytes());
        records.extend_from_slice(&(left + w as i32).to_be_bytes());

        let channel_count = if flat_record.section == Section::Layer && w > 0 && h > 0 { 4u16 } else { 0 };
        records.extend_from_slice(&channel_count.to_be_bytes());
        if let Some(layer) = flat_record.layer {
            let mut encoded: Vec<Vec<u8>> = Vec::with_capacity(4);
            for channel in 0..4 {
                let plane = plane_of(&layer.image, channel);
                let (counts, body) = rle_rows(&plane, w as usize, h as usize);
                let mut data = Vec::with_capacity(2 + counts.len() * 2 + body.len());
                data.extend_from_slice(&1u16.to_be_bytes());
                for count in counts {
                    data.extend_from_slice(&(count.min(u16::MAX as u32) as u16).to_be_bytes());
                }
                data.extend_from_slice(&body);
                encoded.push(data);
            }
            for (index, data) in encoded.iter().enumerate() {
                let id: i16 = match index {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    _ => -1,
                };
                records.extend_from_slice(&id.to_be_bytes());
                records.extend_from_slice(&(data.len() as u32).to_be_bytes());
            }
            for data in encoded {
                pixels.extend_from_slice(&data);
            }
        }

        records.extend_from_slice(b"8BIM");
        records.extend_from_slice(b"norm");
        records.push(255);
        records.push(0);
        records.push(if flat_record.visible { 0 } else { 2 });
        records.push(0);

        let mut extra: Vec<u8> = Vec::new();
        extra.extend_from_slice(&0u32.to_be_bytes());
        extra.extend_from_slice(&0u32.to_be_bytes());
        let mut name = flat_record.name.as_bytes().to_vec();
        name.truncate(255);
        extra.push(name.len() as u8);
        extra.extend_from_slice(&name);
        while extra.len() % 4 != 0 {
            extra.push(0);
        }
        let unicode: Vec<u16> = flat_record.name.encode_utf16().collect();
        let mut luni: Vec<u8> = Vec::with_capacity(4 + unicode.len() * 2);
        luni.extend_from_slice(&(unicode.len() as u32).to_be_bytes());
        for unit in &unicode {
            luni.extend_from_slice(&unit.to_be_bytes());
        }
        while luni.len() % 4 != 0 {
            luni.push(0);
        }
        extra.extend_from_slice(b"8BIM");
        extra.extend_from_slice(b"luni");
        extra.extend_from_slice(&(luni.len() as u32).to_be_bytes());
        extra.extend_from_slice(&luni);
        if flat_record.section != Section::Layer {
            let kind: u32 = match flat_record.section {
                Section::GroupHead => 1,
                Section::GroupEnd => 3,
                Section::Layer => unreachable!(),
            };
            let mut lsct = Vec::with_capacity(12);
            lsct.extend_from_slice(&kind.to_be_bytes());
            if kind != 3 {
                lsct.extend_from_slice(b"norm");
                lsct.extend_from_slice(&0u32.to_be_bytes());
            }
            extra.extend_from_slice(b"8BIM");
            extra.extend_from_slice(b"lsct");
            extra.extend_from_slice(&(lsct.len() as u32).to_be_bytes());
            extra.extend_from_slice(&lsct);
        }
        while extra.len() % 4 != 0 {
            extra.push(0);
        }
        records.extend_from_slice(&(extra.len() as u32).to_be_bytes());
        records.extend_from_slice(&extra);
    }

    let mut layer_info: Vec<u8> = Vec::new();
    layer_info.extend_from_slice(&(flat.len() as i16).to_be_bytes());
    layer_info.extend_from_slice(&records);
    layer_info.extend_from_slice(&pixels);
    if layer_info.len() % 2 == 1 {
        layer_info.push(0);
    }
    let mut section: Vec<u8> = Vec::new();
    section.extend_from_slice(&(layer_info.len() as u32).to_be_bytes());
    section.extend_from_slice(&layer_info);
    section.extend_from_slice(&0u32.to_be_bytes());
    out.write_all(&(section.len() as u32).to_be_bytes())?;
    out.write_all(&section)?;

    out.write_all(&1u16.to_be_bytes())?;
    let mut counts: Vec<u32> = Vec::with_capacity(4 * height as usize);
    let mut body: Vec<u8> = Vec::new();
    for channel in 0..4 {
        let plane = plane_of(merged, channel);
        let (row_counts, rows) = rle_rows(&plane, width as usize, height as usize);
        counts.extend_from_slice(&row_counts);
        body.extend_from_slice(&rows);
    }
    for count in counts {
        out.write_all(&count.to_be_bytes())?;
    }
    out.write_all(&body)?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 自解析：把写出来的文件按格式再走一遍，确认长度字段自洽、图层矩形对得上。
    #[test]
    fn written_grouped_psd_keeps_real_layer_folders() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("grouped.psd");
        let merged = image::RgbaImage::from_pixel(8, 6, image::Rgba([30, 40, 50, 255]));
        let child = Layer { name: "左球".into(), x: 0, y: 0, image: merged.clone() };
        let solo = Layer { name: "地板".into(), x: 0, y: 0, image: merged.clone() };
        let nodes = vec![
            Node::Group {
                name: "角色".into(), visible: true,
                children: vec![Node::Layer { layer: child, visible: true }],
            },
            Node::Layer { layer: solo, visible: true },
            Node::Layer { layer: Layer { name: "原始图像".into(), x: 0, y: 0, image: merged.clone() }, visible: true },
        ];
        write_tree(&dest, 8, 6, &merged, &nodes).unwrap();
        let stack = serpent_thumb::psd::decode_layers_file(&dest).unwrap();
        assert_eq!(stack.width, 8);
        assert_eq!(stack.height, 6);
        assert!(stack.layers.iter().any(|layer| layer.is_group && layer.name == "角色"));
        let child = stack.layers.iter().find(|layer| layer.name == "左球").unwrap();
        assert_eq!(child.path, vec!["角色".to_string()]);
        assert!(stack.layers.iter().any(|layer| layer.name == "原始图像"));
    }

    #[test]
    fn written_psd_is_self_consistent() {
        let dir = std::env::temp_dir().join("cubby-psd-probe");
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("probe.psd");

        let mut small = image::RgbaImage::from_pixel(24, 16, image::Rgba([200, 40, 60, 255]));
        small.put_pixel(0, 0, image::Rgba([0, 0, 0, 0]));
        let merged = image::RgbaImage::from_pixel(40, 30, image::Rgba([255, 255, 255, 255]));
        let layers = vec![
            Layer { name: "背景".into(), x: 0, y: 0, image: merged.clone() },
            Layer { name: "a.png".into(), x: 5, y: 7, image: small },
        ];
        write(&dest, 40, 30, &merged, &layers).unwrap();

        let bytes = std::fs::read(&dest).unwrap();
        assert_eq!(&bytes[0..4], b"8BPS");
        assert_eq!(u16::from_be_bytes([bytes[4], bytes[5]]), 1);
        assert_eq!(u16::from_be_bytes([bytes[12], bytes[13]]), 4);
        assert_eq!(u32::from_be_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]), 30); // height
        assert_eq!(u32::from_be_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]), 40); // width

        let mut offset = 26usize;
        let color_mode = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4 + color_mode;
        let resources = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4 + resources;
        let section_len = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        assert!(offset + section_len <= bytes.len(), "图层节越界");
        let layer_info_len = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        assert_eq!(section_len, 4 + layer_info_len + 4, "节长度 = 长度字段 + 图层节 + 全局蒙版");
        let count = i16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
        assert_eq!(count, 2);
        offset += 2;
        // 第一层记录：矩形 + 通道数
        let top = i32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap());
        assert_eq!(top, 0, "背景层 top");
        // 第二层矩形
        let mut walk = offset;
        for _ in 0..2 {
            walk += 16; // rect
            walk += 2; // channels
            walk += 4 * 6; // 4 个通道：id(2) + len(4)
            walk += 4 + 4 + 4; // 8BIM + norm + opacity/clipping/flags/filler
            let extra_len = u32::from_be_bytes(bytes[walk..walk + 4].try_into().unwrap()) as usize;
            walk += 4 + extra_len;
        }
        assert!(walk > offset && walk < offset + layer_info_len, "记录之后还应跟着通道数据");
        // 图层节后面是全局蒙版（长度 0），再往后是合成图的压缩标志。
        // `offset` 已经越过图层计数（2 字节），而 `layer_info_len` 从计数开始算。
        let after = offset - 2 + layer_info_len;
        assert_eq!(&bytes[after..after + 4], &[0, 0, 0, 0], "全局图层蒙版长度应为 0");
        let compression = u16::from_be_bytes([bytes[after + 4], bytes[after + 5]]);
        assert_eq!(compression, 1, "合成图应为 RLE 压缩");
        // 合成图行计数：4 通道 × 30 行 × 4 字节
        assert!(bytes.len() >= after + 6 + 4 * 30 * 4);
    }

    /// PackBits：重复段和字面量都要能还原。
    #[test]
    fn packbits_roundtrip() {
        let cases: [&[u8]; 4] = [
            &[1, 1, 1, 1, 1, 2, 3, 4, 5],
            &[],
            &[7],
            &[9u8; 300],
        ];
        for case in cases {
            let packed = packbits(case);
            // 解回来（只处理我们自己会产出的两种控制字节）
            let mut out = Vec::new();
            let mut i = 0;
            while i < packed.len() {
                let n = packed[i] as i8;
                i += 1;
                if n >= 0 {
                    let len = n as usize + 1;
                    out.extend_from_slice(&packed[i..i + len]);
                    i += len;
                } else {
                    let len = (1 - n as i16) as usize;
                    out.extend(vec![packed[i]; len]);
                    i += 1;
                }
            }
            assert_eq!(&out[..], case);
        }
    }
}
