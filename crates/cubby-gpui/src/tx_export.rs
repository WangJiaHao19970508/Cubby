//! Classic little-endian tiled TIFF with a complete mip pyramid.
//! Raw channel values only. No display transform or OCIO look is baked in.
use image::DynamicImage;
use std::io::{self, BufWriter, Write};
use std::path::Path;

const TILE: u32 = 64;
pub fn write(path: &Path, image: DynamicImage) -> io::Result<()> {
    let (mut w, mut h) = (image.width(), image.height());
    let bits = match image.color() {
        image::ColorType::Rgb32F | image::ColorType::Rgba32F => 32u32,
        c if c.bytes_per_pixel() > c.channel_count() => 16,
        _ => 8,
    };
    let bytes = bits / 8 * 4;
    let tile_size = TILE * TILE * bytes;
    if w == 0 || h == 0 || w as u64 * h as u64 * bytes as u64 > 1_000_000_000 {
        return Err(io::Error::other("TX 图像尺寸超出限制"));
    }
    let mut level = match bits {
        32 => DynamicImage::ImageRgba32F(image.into_rgba32f()),
        16 => DynamicImage::ImageRgba16(image.into_rgba16()),
        _ => DynamicImage::ImageRgba8(image.into_rgba8()),
    };
    let mut out = BufWriter::new(std::fs::File::create_new(path)?);
    out.write_all(b"II\x2a\0\x08\0\0\0")?;
    let mut offset = 8u32;
    let mut tile = vec![0u8; tile_size as usize];
    loop {
        let (cols, rows) = (w.div_ceil(TILE), h.div_ceil(TILE));
        let n = cols * rows;
        const TAGS: u16 = 15;
        let aux = offset + 2 + 12 * TAGS as u32 + 4;
        let tables = aux + 8 + 8 + 16;
        let pixels = tables + if n > 1 { n * 8 } else { 0 };
        let end = pixels
            .checked_add(n * tile_size)
            .ok_or_else(|| io::Error::other("TX 文件过大"))?;
        let next = if w == 1 && h == 1 { 0 } else { end };
        let entries: [(u16, u16, u32, u32); TAGS as usize] = [
            (254, 4, 1, u32::from(offset != 8)),
            (256, 4, 1, w),
            (257, 4, 1, h),
            (258, 3, 4, aux),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (277, 3, 1, 4),
            (284, 3, 1, 1),
            (322, 4, 1, TILE),
            (323, 4, 1, TILE),
            (324, 4, n, if n > 1 { tables } else { pixels }),
            (325, 4, n, if n > 1 { tables + 4 * n } else { tile_size }),
            (338, 3, 1, 2),
            (339, 3, 4, aux + 8),
            (33302, 2, 14, aux + 16),
        ];
        out.write_all(&TAGS.to_le_bytes())?;
        for (id, kind, count, value) in entries {
            out.write_all(&id.to_le_bytes())?;
            out.write_all(&kind.to_le_bytes())?;
            out.write_all(&count.to_le_bytes())?;
            out.write_all(&value.to_le_bytes())?;
        }
        out.write_all(&next.to_le_bytes())?;
        for _ in 0..4 {
            out.write_all(&(bits as u16).to_le_bytes())?;
        }
        let sample = if bits == 32 { 3u16 } else { 1u16 };
        for _ in 0..4 {
            out.write_all(&sample.to_le_bytes())?;
        }
        out.write_all(b"Plain Texture\0\0\0")?;
        if n > 1 {
            for i in 0..n {
                out.write_all(&(pixels + i * tile_size).to_le_bytes())?;
            }
            for _ in 0..n {
                out.write_all(&tile_size.to_le_bytes())?;
            }
        }
        for y in (0..h).step_by(TILE as usize) {
            for x in (0..w).step_by(TILE as usize) {
                tile.fill(0);
                let len = ((w - x).min(TILE) * bytes) as usize;
                for j in 0..(h - y).min(TILE) {
                    let a = (((y + j) * w + x) * bytes) as usize;
                    let b = (j * TILE * bytes) as usize;
                    tile[b..b + len].copy_from_slice(&level.as_bytes()[a..a + len]);
                }
                out.write_all(&tile)?;
            }
        }
        if next == 0 {
            break;
        }
        offset = next;
        w = (w / 2).max(1);
        h = (h / 2).max(1);
        level = level.resize_exact(w, h, image::imageops::FilterType::Triangle);
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detail::{ConvertTarget, convert_image};
    #[test]
    fn tx_round_trip_tiles_mips_and_alpha() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("sample.png");
        let img =
            image::RgbaImage::from_fn(131, 65, |x, y| image::Rgba([x as u8, y as u8, 251, 177]));
        img.save(&src).unwrap();
        let tx = convert_image(&src, ConvertTarget::Tx).unwrap().0;
        let data = std::fs::read(&tx).unwrap();
        let mut at = 8;
        let mut levels = 0;
        while at != 0 {
            let count = u16::from_le_bytes(data[at..at + 2].try_into().unwrap()) as usize;
            let end = at + 2 + 12 * count;
            at = u32::from_le_bytes(data[end..end + 4].try_into().unwrap()) as usize;
            levels += 1;
            assert!(levels <= 8);
        }
        assert_eq!(levels, 8);
        let png = convert_image(&tx, ConvertTarget::Png).unwrap().0;
        assert_ne!(png, src);
        assert_eq!(image::open(png).unwrap().into_rgba8(), img);
    }
    #[test]
    fn tx_retains_float_range() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("hdr.tx");
        let hdr = image::Rgba32FImage::from_pixel(8, 9, image::Rgba([2.0, 0.5, 0.01, 1.]));
        write(&path, DynamicImage::ImageRgba32F(hdr.clone())).unwrap();
        assert_eq!(
            serpent_thumb::decode_oriented(&path)
                .unwrap()
                .into_rgba32f(),
            hdr
        );
    }
}
