//! Blender `.blend` 内嵌预览图提取。
//!
//! 算法照搬 Blender 官方 `blender-thumbnailer.py::blend_extract_thumb`（GPL）：
//! `.blend` 是 12 字节文件头 + 一串 BHead（24 字节/20 字节）+ 数据块；紧跟在 `REND`
//! 后面的 `TEST` 块就是文件缩略图 —— 前 8 字节是宽高，后面 `w*h*4` 字节 RGBA，
//! 行序是自下而上的。
//!
//! 实测本机 Auto-Rig Pro 骨架库（Blender 4.01）的 `TEST` 块是 128×75 / 38408 字节，
//! 直接按这个解就能拿到 Blender 界面的预览图。没有 `TEST` 块的文件返回 `None`，
//! 让 `formats::render` 继续往下走系统缩略图兜底。
//!
//! 限制：只解未压缩的 `.blend`。Blender 新版默认存的 Zstd 压缩文件里预览块在压缩段内，
//! 这里不做解压（项目没引 zstd 依赖），遇到就当没有预览。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use image::{DynamicImage, RgbaImage};

/// 防恶意尺寸：超过 4000 万像素直接拒绝，不给 4 GB 的分配机会。
const MAX_PIXELS: u32 = 40_000_000;

fn u32_at(b: &[u8], big: bool) -> u32 {
    let a = [b[0], b[1], b[2], b[3]];
    if big { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) }
}

/// 成功返回 RGBA 预览图；任何格式不符 / 读不动都返回 `None`，交给下一级兜底。
pub fn extract(path: &Path) -> Option<DynamicImage> {
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; 12];
    file.read_exact(&mut head).ok()?;
    if &head[..7] != b"BLENDER" {
        return None;
    }
    // 2.4x 及更早没有 TEST 缩略图块。
    if &head[9..11] <= &b"24"[..] {
        return None;
    }
    let big = head[8] == b'V';                       // 'v' = 小端, 'V' = 大端
    let ptr = if head[7] == b'-' { 8 } else { 4 };    // '-' = 64 位, '_' = 32 位
    let bhead_len = 16 + ptr;                        // BHead: code4 + len4 + old(ptr) + nr4 + cnt4
    let mut bhead = vec![0u8; bhead_len];

    loop {
        file.read_exact(&mut bhead).ok()?;
        let code = &bhead[0..4];
        let len = u32_at(&bhead[4..8], big) as usize;
        if code == b"REND" {
            file.seek(SeekFrom::Current(len as i64)).ok()?;
            continue;
        }
        if code != b"TEST" {
            return None;
        }
        let mut wh = [0u8; 8];
        file.read_exact(&mut wh).ok()?;
        let (w, h) = (u32_at(&wh[0..4], big), u32_at(&wh[4..8], big));
        if len < 8 || w == 0 || h == 0 || w.checked_mul(h)? > MAX_PIXELS {
            return None;
        }
        let bytes = w as usize * h as usize * 4;
        if len - 8 != bytes {
            return None;
        }
        let mut rgba = vec![0u8; bytes];
        file.read_exact(&mut rgba).ok()?;
        // Blender 存的第一行是图片底部，翻过来才是正常朝向（官方 write_png 也这么干）。
        let stride = w as usize * 4;
        for y in 0..h as usize / 2 {
            let top = y * stride;
            let bottom = (h as usize - 1 - y) * stride;
            for x in 0..stride {
                rgba.swap(top + x, bottom + x);
            }
        }
        return RgbaImage::from_raw(w, h, rgba).map(DynamicImage::ImageRgba8);
    }
}
