//! OIIO `.tx`（tiled mipmapped texture）解码。
//!
//! `txmake` 产出的是**分块 TIFF**：典型是 64×64 的块、JPEG 压缩（`Compression=7`）、
//! YCbCr 色彩模型（`Photometric=6`）。每块是**缩写 JPEG**（只有 SOI + SOF + 扫描数据），
//! 量化表/哈夫曼表放在 TIFF 的 `JPEGTables`(347) 里共享。
//!
//! 为什么不能用现成的库：
//! - `image` / `tiff` 直接拒收 YCbCr（"Unhandled TIFF color type YCbCr(8)"）；
//! - FFmpeg 能打开、也不报错，但解出来是**纯色**（实测一张混凝土漫反射：
//!   期望 R/G/B≈134/134/134，FFmpeg 给的是 R=0/G=135/B=0，std=0）——
//!   它把缩写 JPEG 的块当成了不完整的数据。
//!
//! 这里的做法和 libtiff 一致：`JPEGTables` 去掉 EOI、分块去掉 SOI，拼成一条完整
//! JPEG 再解。只解**够用的那一层 mipmap**（tx 里带整条 mip 链）：8K 纹理取 1024 层
//! 只有 256 个块，而基层级是 16384 个块 —— 差两个数量级。

use image::{DynamicImage, ImageFormat, RgbaImage};

/// TIFF 里一层 mipmap 的元数据。
struct Level {
    width: u32,
    height: u32,
    tile_width: u32,
    tile_height: u32,
    tile_offsets: Vec<u32>,
    tile_counts: Vec<u32>,
    /// 共享的 JPEG 头（DQT/DHT/SOF…），缩写块要用它补全。
    jpeg_tables: Option<Vec<u8>>,
    compression: u16,
    photometric: u16,
    samples: u16,
    bits: Vec<u16>,
    planar: u16,
}

struct Reader {
    data: Vec<u8>,
    big_endian: bool,
}

impl Reader {
    fn new(data: Vec<u8>) -> Result<Self, String> {
        let big_endian = match data.get(0..2) {
            Some(b"II") => false,
            Some(b"MM") => true,
            _ => return Err("不是 TIFF（头两个字节既不是 II 也不是 MM）".into()),
        };
        let magic = Self { data: Vec::new(), big_endian }.u16_at(&data, 2)?;
        if magic != 42 {
            return Err(format!("TIFF 魔数不对：{magic}"));
        }
        Ok(Self { data, big_endian })
    }

    /// 在**别的缓冲区**（比如文件头）里读 u16 —— 构造时 data 还没就位，只能这样。
    fn u16_at(&self, buf: &[u8], at: usize) -> Result<u16, String> {
        let bytes = buf.get(at..at + 2).ok_or("TIFF 头被截断")?;
        Ok(if self.big_endian {
            u16::from_be_bytes([bytes[0], bytes[1]])
        } else {
            u16::from_le_bytes([bytes[0], bytes[1]])
        })
    }

    fn u16(&self, at: usize) -> Result<u16, String> {
        self.u16_at(&self.data, at)
    }

    fn u32(&self, at: usize) -> Result<u32, String> {
        let b = self.data.get(at..at + 4).ok_or("TIFF 数据越界")?;
        Ok(if self.big_endian {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        })
    }

    fn bytes(&self, at: usize, len: usize) -> Result<&[u8], String> {
        self.data.get(at..at + len).ok_or_else(|| "TIFF 数据越界".to_string())
    }
}

fn type_size(typ: u16) -> usize {
    match typ {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 => 4,
        5 | 10 | 12 => 8,
        _ => 1,
    }
}

/// 从 IFD 里把「标签 → 原始值」取出来（只保留我们关心的几个）。
fn read_ifd(reader: &Reader, offset: usize) -> Result<(Level, usize), String> {
    let count = reader.u16(offset)? as usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut tile_width = 0u32;
    let mut tile_height = 0u32;
    let mut offsets: Vec<u32> = Vec::new();
    let mut counts: Vec<u32> = Vec::new();
    let mut jpeg_tables: Option<Vec<u8>> = None;
    let mut compression = 0u16;
    let mut photometric = 0u16;
    let mut samples = 0u16;
    let mut bits: Vec<u16> = Vec::new();
    let mut planar = 1u16;

    for index in 0..count {
        let entry = offset + 2 + index * 12;
        let tag = reader.u16(entry)?;
        let typ = reader.u16(entry + 2)?;
        let n = reader.u32(entry + 4)? as usize;
        let value_size = type_size(typ).saturating_mul(n);
        // 值不超过 4 字节时直接内联在条目里，否则跟一个指针。
        let value_at = if value_size <= 4 {
            entry + 8
        } else {
            reader.u32(entry + 8)? as usize
        };
        let read_u16s = || -> Result<Vec<u16>, String> {
            (0..n).map(|i| reader.u16(value_at + i * 2)).collect()
        };
        let read_u32s = || -> Result<Vec<u32>, String> {
            (0..n).map(|i| reader.u32(value_at + i * 4)).collect()
        };
        match tag {
            256 => width = read_u32s()?.first().copied().unwrap_or(0),
            257 => height = read_u32s()?.first().copied().unwrap_or(0),
            258 => bits = read_u16s()?,
            259 => compression = read_u16s()?.first().copied().unwrap_or(0),
            262 => photometric = read_u16s()?.first().copied().unwrap_or(0),
            277 => samples = read_u16s()?.first().copied().unwrap_or(0),
            284 => planar = read_u16s()?.first().copied().unwrap_or(1),
            322 => tile_width = read_u32s()?.first().copied().unwrap_or(0),
            323 => tile_height = read_u32s()?.first().copied().unwrap_or(0),
            324 => offsets = read_u32s()?,
            325 => counts = read_u32s()?,
            347 => jpeg_tables = Some(reader.bytes(value_at, n)?.to_vec()),
            _ => {}
        }
    }

    let level = Level {
        width,
        height,
        tile_width,
        tile_height,
        tile_offsets: offsets,
        tile_counts: counts,
        jpeg_tables,
        compression,
        photometric,
        samples,
        bits,
        planar,
    };
    let next = reader.u32(offset + 2 + count * 12)? as usize;
    Ok((level, next))
}

/// 顺完所有 IFD，拿到 mip 链（从大到小）。
fn read_levels(reader: &Reader) -> Result<Vec<Level>, String> {
    let first = reader.u32(4)? as usize;
    let mut levels = Vec::new();
    let mut offset = first;
    while offset != 0 && levels.len() < 32 {
        let (level, next) = read_ifd(reader, offset)?;
        levels.push(level);
        offset = next;
    }
    if levels.is_empty() {
        return Err("这个 .tx 里没有 IFD".into());
    }
    Ok(levels)
}

/// 挑一层「够用且最小」的 mip：长边 ≥ 目标尺寸，没有就退到最大那层。
fn pick_level(levels: &[Level], target_edge: u32) -> usize {
    let mut best: Option<usize> = None;
    for (index, level) in levels.iter().enumerate() {
        let edge = level.width.max(level.height);
        if edge >= target_edge {
            best = Some(match best {
                Some(current) if levels[current].width.max(levels[current].height) <= edge => current,
                _ => index,
            });
        }
    }
    best.unwrap_or(0)
}

/// 只读尺寸（不解码），给卡片上的 `4096×4096` 与长边过滤用。
pub fn dimensions(path: &std::path::Path) -> Option<(u32, u32)> {
    let data = std::fs::read(path).ok()?;
    let reader = Reader::new(data).ok()?;
    let levels = read_levels(&reader).ok()?;
    let base = levels.first()?;
    (base.width > 0 && base.height > 0).then_some((base.width, base.height))
}

/// 解出长边不超过 `target_edge` 的图（内部只解够用的那一层 mip）。
pub fn decode(path: &std::path::Path, target_edge: u32) -> Result<DynamicImage, String> {
    let data = std::fs::read(path).map_err(|e| format!("读不了 .tx：{e}"))?;
    let reader = Reader::new(data)?;
    let levels = read_levels(&reader)?;
    let index = pick_level(&levels, target_edge.max(1));
    decode_level(&reader, &levels[index])
}

fn decode_level(reader: &Reader, level: &Level) -> Result<DynamicImage, String> {
    // 只处理这种 tx 的标准组合；其它（分平面、非 JPEG、非 8bit、EXR 容器）交给调用方兜底。
    if level.compression != 7 {
        return Err(format!("不支持的 tx 压缩方式：{}", level.compression));
    }
    if level.planar != 1 {
        return Err("不支持分平面（PlanarConfig≠1）的 tx".into());
    }
    if level.samples != 3 || level.bits.iter().any(|b| *b != 8) {
        return Err(format!("不支持的 tx 通道配置：samples={} bits={:?}", level.samples, level.bits));
    }
    if level.photometric != 6 && level.photometric != 2 {
        return Err(format!("不支持的 tx 色彩模型：{}", level.photometric));
    }
    let (tile_w, tile_h) = (level.tile_width, level.tile_height);
    if tile_w == 0 || tile_h == 0 {
        return Err("tx 的块尺寸是 0".into());
    }
    let cols = level.width.div_ceil(tile_w) as usize;
    let rows = level.height.div_ceil(tile_h) as usize;
    if level.tile_offsets.len() < cols * rows {
        return Err(format!(
            "tx 块表不完整：需要 {} 个，只有 {}",
            cols * rows,
            level.tile_offsets.len()
        ));
    }

    let mut canvas = RgbaImage::new(level.width.max(1), level.height.max(1));
    for row in 0..rows {
        for col in 0..cols {
            let index = row * cols + col;
            let offset = level.tile_offsets[index] as usize;
            let count = level.tile_counts.get(index).copied().unwrap_or(0) as usize;
            let tile = reader.bytes(offset, count)?;
            let jpeg = join_tables(level, tile)?;
            let decoded = image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)
                .map_err(|e| format!("解 tx 的块失败：{e}"))?
                .to_rgba8();
            let x = (col as u32 * tile_w).min(level.width);
            let y = (row as u32 * tile_h).min(level.height);
            image::imageops::overlay(&mut canvas, &decoded, x as i64, y as i64);
        }
    }
    Ok(DynamicImage::ImageRgba8(canvas))
}

/// 把「共享表 + 缩写块」拼成一条完整 JPEG。
///
/// 缩写块以 `FF D8`（SOI）开头、缺 DQT/DHT；`JPEGTables` 是完整的头 + `FF D9`（EOI）。
/// 所以：表的 EOI 去掉、块的 SOI 去掉，拼起来就是一条合法 JPEG。
fn join_tables(level: &Level, tile: &[u8]) -> Result<Vec<u8>, String> {
    let Some(tables) = level.jpeg_tables.as_ref() else {
        // 没有共享表 = 每块自带完整 JPEG。
        return Ok(tile.to_vec());
    };
    let tile_body = tile.strip_prefix(&[0xFF, 0xD8]).ok_or("tx 的块不是以 SOI 开头")?;
    let mut out = Vec::with_capacity(tables.len() + tile_body.len());
    // 表本身可能就完整（少数写入器会把 EOI 放在末尾）。
    let tables_body = tables.strip_suffix(&[0xFF, 0xD9]).unwrap_or(tables);
    out.extend_from_slice(tables_body);
    out.extend_from_slice(tile_body);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(big_endian: bool) -> Reader {
        Reader { data: Vec::new(), big_endian }
    }

    #[test]
    fn reads_both_endiannesses() {
        let mut little = reader(false);
        little.data = vec![0x34, 0x12, 0x78, 0x56, 0x00, 0x00];
        assert_eq!(little.u16(0).unwrap(), 0x1234);
        assert_eq!(little.u32(2).unwrap(), 0x5678);

        let mut big = reader(true);
        big.data = vec![0x12, 0x34, 0x00, 0x00, 0x56, 0x78];
        assert_eq!(big.u16(0).unwrap(), 0x1234);
        assert_eq!(big.u32(2).unwrap(), 0x5678);
    }

    #[test]
    fn rejects_non_tiff() {
        let error = Reader::new(b"BMxxxxxx".to_vec()).err().unwrap();
        assert!(error.contains("不是 TIFF"), "{error}");
        let error = Reader::new(b"II\x2b\x00".to_vec()).err().unwrap();
        assert!(error.contains("魔数"), "{error}");
    }

    fn level(width: u32, height: u32) -> Level {
        Level {
            width,
            height,
            tile_width: 64,
            tile_height: 64,
            tile_offsets: Vec::new(),
            tile_counts: Vec::new(),
            jpeg_tables: None,
            compression: 7,
            photometric: 6,
            samples: 3,
            bits: vec![8, 8, 8],
            planar: 1,
        }
    }

    #[test]
    fn picks_the_smallest_level_that_is_still_big_enough() {
        // 真实 tx 的 mip 链：4096 → 2048 → 1024 → 512 → 256 → 128
        let levels: Vec<Level> = [4096, 2048, 1024, 512, 256, 128]
            .iter()
            .map(|edge| level(*edge, *edge))
            .collect();
        // 320 的缩略图用 512 那层就够（256 太小）；8K 纹理也不会去解 8192 层。
        assert_eq!(levels[pick_level(&levels, 320)].width, 512);
        assert_eq!(levels[pick_level(&levels, 448)].width, 512);
        assert_eq!(levels[pick_level(&levels, 200)].width, 256);
        // 查看器要 1600：用 2048 那层。
        assert_eq!(levels[pick_level(&levels, 1600)].width, 2048);
    }

    #[test]
    fn falls_back_to_the_largest_level_when_all_are_too_small() {
        let levels: Vec<Level> = [512, 256].iter().map(|edge| level(*edge, *edge)).collect();
        assert_eq!(levels[pick_level(&levels, 4096)].width, 512);
    }

    #[test]
    fn joins_shared_tables_with_an_abbreviated_tile() {
        let mut with_tables = level(64, 64);
        with_tables.jpeg_tables = Some(vec![0xFF, 0xD8, 0xAA, 0xBB, 0xFF, 0xD9]);
        let tile = [0xFF, 0xD8, 0x11, 0x22];
        let joined = join_tables(&with_tables, &tile).unwrap();
        // 表的 EOI 和块的 SOI 各去掉一个。
        assert_eq!(joined, vec![0xFF, 0xD8, 0xAA, 0xBB, 0x11, 0x22]);
    }

    #[test]
    fn a_complete_tile_is_passed_through() {
        let plain = level(64, 64);
        let tile = [0xFF, 0xD8, 0x11, 0xFF, 0xD9];
        assert_eq!(join_tables(&plain, &tile).unwrap(), tile);
    }
}
