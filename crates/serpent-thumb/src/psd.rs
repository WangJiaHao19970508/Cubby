//! PSD / PSB 复合图解码器（自包含实现，无外部依赖）。
//!
//! # 为什么自己写
//!
//! 原项目走 OIIO 运行时，Rust 版要单文件交付就不能再依赖外挂二进制。PSD 的
//! 「合并复合图」是格式里最独立、最稳定的部分（Photoshop 保存时就已经把混合
//! 模式、调整层、图层样式全部烘进去了），读它只需要四步：跳过三个长度前缀
//! 段、解压 RLE、按通道拼像素。
//!
//! # 通道顺序
//!
//! 复合图数据是平面存储的（先一整个 R 通道，再 G、B……）。**合并图的顺序是
//! 固定的：颜色通道在前，alpha 通道在后**（RGB → R,G,B,A；CMYK → C,M,Y,K,A；
//! 灰度 → Gray,A）。psd_tools / GIMP / ImageMagick 都按这个顺序读。
//!
//! **不要拿图层记录里的通道 ID 去套合并图**：图层记录里 alpha 的 ID 是 `-1`
//! 且排在颜色通道前面（图层数为负表示「第一个 alpha 通道承载整篇透明度」，
//! 这条讲的也是合并图里**颜色通道之后**的那个 alpha）。以前这里用图层 ID
//! 给合并图排角色，于是 4 通道的 RGB+alpha 文件变成「R 当 alpha、alpha 当 B」：
//! 透明区域整片变成 `(255,255,0)` 的黄色、物件偏色
//!（用户 2026-12-10：Q00821.psd 透明底显示成黄底）。
//!
//! 图层平面的通道 ID 仍然按图层记录里的 `-1 / 0..3` 解析（见 `decode_layers_file`）。
//!
//! 支持：PSD(1) 与 PSB(2)、8/16/32 位、1/8/16/32 深度、raw / RLE / ZIP 压缩、
//! RGB / 灰度 / CMYK / 索引色。Lab 与 Duotone 明确不支持（会给出错误）。

use std::path::Path;

/// 解码后的 PSD 图像，RGBA8 像素。
#[derive(Debug, Clone)]
pub struct PsdImage {
    pub width: u32,
    pub height: u32,
    /// 文件头声明的通道数（含 alpha）。
    pub channels: u16,
    /// 每通道位数。
    pub depth: u16,
    pub color_mode: ColorMode,
    /// `width * height * 4` 字节，行优先 RGBA。
    pub pixels: Vec<u8>,
}

impl PsdImage {
    pub fn to_dynamic(&self) -> image::DynamicImage {
        let buffer =
            image::RgbaImage::from_raw(self.width, self.height, self.pixels.clone())
                .unwrap_or_else(|| image::RgbaImage::new(self.width.max(1), self.height.max(1)));
        image::DynamicImage::ImageRgba8(buffer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    Bitmap,
    Grayscale,
    Indexed,
    Rgb,
    Cmyk,
    Multichannel,
    Duotone,
    Lab,
}

impl ColorMode {
    fn from_code(code: u16) -> Option<Self> {
        Some(match code {
            0 => ColorMode::Bitmap,
            1 => ColorMode::Grayscale,
            2 => ColorMode::Indexed,
            3 => ColorMode::Rgb,
            4 => ColorMode::Cmyk,
            7 => ColorMode::Multichannel,
            8 => ColorMode::Duotone,
            9 => ColorMode::Lab,
            _ => return None,
        })
    }

    /// 该颜色模式的「颜色通道」数（不含 alpha）。
    fn color_channel_count(self) -> u16 {
        match self {
            ColorMode::Bitmap | ColorMode::Grayscale | ColorMode::Indexed => 1,
            ColorMode::Rgb | ColorMode::Lab => 3,
            ColorMode::Cmyk => 4,
            ColorMode::Multichannel | ColorMode::Duotone => 0,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PsdError {
    #[error("不是 PSD/PSB 文件：签名不是 8BPS")]
    BadSignature,

    #[error("PSD 版本 {0} 不支持（只支持 1=PSD 与 2=PSB）")]
    UnsupportedVersion(u16),

    #[error("颜色模式 {0} 不支持生成缩略图")]
    UnsupportedColorMode(u16),

    #[error("位深 {0} 不支持（只支持 1/8/16/32）")]
    UnsupportedDepth(u16),

    #[error("压缩方式 {0} 不支持")]
    UnsupportedCompression(u16),

    #[error("文件在 {0} 处被截断")]
    Truncated(&'static str),

    #[error("PSD 数据损坏：{0}")]
    Corrupt(String),

    #[error("文件读写失败：{0}")]
    Io(String),

    #[error("PSD 超过安全上限：{0}")]
    TooLarge(String),
}

/// 带边界检查的读取游标。所有越界都变成 [`PsdError::Truncated`] 而不是 panic。
struct Cursor<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.position)
    }

    fn take(&mut self, count: usize, context: &'static str) -> Result<&'a [u8], PsdError> {
        if self.remaining() < count {
            return Err(PsdError::Truncated(context));
        }
        let slice = &self.data[self.position..self.position + count];
        self.position += count;
        Ok(slice)
    }

    fn u16(&mut self, context: &'static str) -> Result<u16, PsdError> {
        let bytes = self.take(2, context)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn i16(&mut self, context: &'static str) -> Result<i16, PsdError> {
        Ok(self.u16(context)? as i16)
    }

    fn u32(&mut self, context: &'static str) -> Result<u32, PsdError> {
        let bytes = self.take(4, context)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn i32(&mut self, context: &'static str) -> Result<i32, PsdError> {
        Ok(self.u32(context)? as i32)
    }

    fn u64(&mut self, context: &'static str) -> Result<u64, PsdError> {
        let bytes = self.take(8, context)?;
        let mut buffer = [0u8; 8];
        buffer.copy_from_slice(bytes);
        Ok(u64::from_be_bytes(buffer))
    }

    fn skip(&mut self, count: usize, context: &'static str) -> Result<(), PsdError> {
        self.take(count, context).map(|_| ())
    }
}

/// 每样本字节数（位图按 1 位打包，单独处理）。
fn bytes_per_sample(depth: u16) -> Result<usize, PsdError> {
    match depth {
        1 | 8 => Ok(1),
        16 => Ok(2),
        32 => Ok(4),
        other => Err(PsdError::UnsupportedDepth(other)),
    }
}

/// 一行占用的字节数。位图是位打包，其余按样本宽度。
fn row_byte_count(width: u32, depth: u16) -> Result<usize, PsdError> {
    match depth {
        1 => Ok((width as usize + 7) / 8),
        other => Ok(width as usize * bytes_per_sample(other)?),
    }
}

/// PackBits 解压一行。
///
/// 控制字节 `n`：`0..=127` 表示后续 `n+1` 字节原样复制；`-127..=-1` 表示后续
/// 1 字节重复 `1-n` 次；`-128` 是空操作。输出不足或超出 `expected` 都算损坏 ——
/// 严格校验能避免把压缩流错位后的垃圾当像素。
fn packbits_decode(input: &[u8], expected: usize) -> Result<Vec<u8>, PsdError> {
    let mut output = Vec::with_capacity(expected);
    let mut index = 0;
    while index < input.len() {
        let control = input[index] as i8;
        index += 1;
        match control {
            n if n >= 0 => {
                let count = n as usize + 1;
                if index + count > input.len() {
                    return Err(PsdError::Corrupt(
                        "PackBits 字面段越界".to_string(),
                    ));
                }
                output.extend_from_slice(&input[index..index + count]);
                index += count;
            }
            -128 => {}
            n => {
                let count = (1 - i32::from(n)) as usize;
                if index >= input.len() {
                    return Err(PsdError::Corrupt("PackBits 重复段缺字节".to_string()));
                }
                let value = input[index];
                index += 1;
                output.resize(output.len() + count, value);
            }
        }
        if output.len() > expected {
            return Err(PsdError::Corrupt(format!(
                "PackBits 解出行超长（期望 {expected} 字节，实际至少 {}）",
                output.len()
            )));
        }
    }
    if output.len() != expected {
        return Err(PsdError::Corrupt(format!(
            "PackBits 解出行长度不符（期望 {expected}，实际 {}）",
            output.len()
        )));
    }
    Ok(output)
}

/// 通道角色：这一平面是哪种数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelRole {
    /// 颜色通道，索引对应该颜色模式里的第几个通道。
    Color(u8),
    /// alpha。
    Alpha,
}

/// 合并复合图的通道角色：**颜色通道在前，alpha 通道在后**（格式规定的固定顺序）。
///
/// 图层记录里的通道 ID 只描述**图层平面**的顺序（alpha 的 ID 是 `-1` 且靠前），
/// 拿它来套合并图会把 R 当 alpha、把 alpha 当 B —— 透明底会变成一片黄色。
fn merged_channel_roles(channel_count: u16, color_mode: ColorMode) -> Result<Vec<ChannelRole>, PsdError> {
    let colors = color_mode.color_channel_count();
    // 通道数少于颜色通道的文件确实存在（第三方工具写坏的头）。这种情况保持宽容：
    // 缺的平面在 `assemble` 里按 255（白）补，别让一张能用合并图的文件直接打不开。
    Ok((0..channel_count)
        .map(|index| {
            if index < colors {
                ChannelRole::Color(index as u8)
            } else {
                ChannelRole::Alpha
            }
        })
        .collect())
}

/// 位图（1 位）平面取第 `x` 个像素的位。
fn bitmap_bit(row: &[u8], x: usize) -> u8 {
    let byte = row[x / 8];
    (byte >> (7 - (x % 8))) & 1
}

/// 解码安全上限（单边 / 总像素 / 解压后总字节）。
///
/// PSD/PSB 的宽高是文件头里的 4 字节字段，声明值可以任意大（PSB 规范上限 300000），
/// 而 ZIP 压缩段能在 1 MB 里膨胀出 GB 级数据。没有闸门的话，一个伪造头部的文件就能
/// 让 `vec![0u8; width*height*4]` 把进程撑爆 —— 分配失败在 Rust 里是 abort，配合
/// 发布版的 `panic = "abort"` 连报错的机会都没有。
/// 上限与查看器的源图闸门（`preview.rs` 的 32768 边长 / 3 亿像素）对齐。
pub const MAX_DECODE_EDGE: u32 = 32_768;
pub const MAX_DECODE_PIXELS: u64 = 300_000_000;
/// 所有通道平面解压后的总字节上限（1.5 GiB）。
pub const MAX_DECODE_BYTES: u64 = 1_610_612_736;

/// 用默认上限解码。
pub fn decode(data: &[u8]) -> Result<PsdImage, PsdError> {
    decode_with_limit(data, MAX_DECODE_PIXELS)
}

/// 用指定的像素上限解码（缩略图链路可以传更小的值，省掉无意义的大图解码）。
pub fn decode_with_limit(data: &[u8], max_pixels: u64) -> Result<PsdImage, PsdError> {
    let mut cursor = Cursor::new(data);

    let signature = cursor.take(4, "signature").map_err(|_| PsdError::BadSignature)?;
    if signature != b"8BPS" {
        return Err(PsdError::BadSignature);
    }
    let version = cursor.u16("version")?;
    if !matches!(version, 1 | 2) {
        return Err(PsdError::UnsupportedVersion(version));
    }
    let is_psb = version == 2;
    cursor.skip(6, "reserved")?;
    let channels = cursor.u16("channels")?;
    let height = cursor.u32("height")?;
    let width = cursor.u32("width")?;
    let depth = cursor.u16("depth")?;
    let color_mode_code = cursor.u16("color mode")?;

    if width == 0 || height == 0 {
        return Err(PsdError::Corrupt("图像尺寸为 0".to_string()));
    }
    if channels == 0 || channels > 56 {
        return Err(PsdError::Corrupt(format!("通道数 {channels} 非法")));
    }
    // 尺寸闸门必须在任何分配之前：文件头声明的宽高不可信。
    if width > MAX_DECODE_EDGE
        || height > MAX_DECODE_EDGE
        || u64::from(width) * u64::from(height) > max_pixels
    {
        return Err(PsdError::TooLarge(format!(
            "{width}×{height} 超过安全上限（单边 {MAX_DECODE_EDGE}、{max_pixels} 像素）"
        )));
    }
    bytes_per_sample(depth)?;

    let color_mode = ColorMode::from_code(color_mode_code)
        .ok_or(PsdError::UnsupportedColorMode(color_mode_code))?;
    if matches!(color_mode, ColorMode::Lab | ColorMode::Duotone | ColorMode::Multichannel) {
        // Lab 的编码依赖 PCS 色彩管理，Duotone/Multichannel 没有固定语义，
        // 强行按 RGB 解释会产出错颜色的图，不如明确报错。
        return Err(PsdError::UnsupportedColorMode(color_mode_code));
    }

    // ---- 颜色模式数据：索引色在这里带 256×3 调色板 ----
    let palette_length = cursor.u32("color mode data length")? as usize;
    let palette = if color_mode == ColorMode::Indexed {
        let bytes = cursor.take(palette_length, "palette")?;
        if bytes.len() < 768 {
            return Err(PsdError::Corrupt("索引色调色板不足 768 字节".to_string()));
        }
        Some(bytes[..768].to_vec())
    } else {
        cursor.skip(palette_length, "color mode data")?;
        None
    };

    // ---- 图像资源段：整个跳过（缩略图/EXIF/ICC 都不用于生成缩略图）----
    let resources_length = cursor.u32("image resources length")? as usize;
    cursor.skip(resources_length, "image resources")?;

    // ---- 图层与蒙版段：合并图不需要它，整段跳过（不用再为拿通道 ID 解一遍）----
    let layer_mask_length = cursor.u32("layer and mask length")? as usize;
    cursor.skip(layer_mask_length, "layer and mask info")?;

    let roles = merged_channel_roles(channels, color_mode)?;

    // ---- 图像数据段 ----
    let compression = cursor.u16("compression")?;
    let channel_count = channels as usize;
    let row_bytes = row_byte_count(width, depth)?;
    // 下面所有乘法都走 checked：即便闸门放行，声明值也不该有溢出路径。
    let total_rows = (height as usize)
        .checked_mul(channel_count)
        .ok_or_else(|| PsdError::TooLarge("行数溢出".to_string()))?;
    let plane_bytes = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| PsdError::TooLarge("单通道字节数溢出".to_string()))?;
    let total_plane_bytes = row_bytes
        .checked_mul(total_rows)
        .ok_or_else(|| PsdError::TooLarge("总字节数溢出".to_string()))?;
    if total_plane_bytes as u64 > MAX_DECODE_BYTES {
        return Err(PsdError::TooLarge(format!(
            "解压后 {total_plane_bytes} 字节超过 {} 字节上限",
            MAX_DECODE_BYTES
        )));
    }

    // 先把每个平面解出来（每平面 height 行）。
    let mut planes: Vec<Vec<u8>> = Vec::with_capacity(channel_count);

    match compression {
        0 => {
            for _ in 0..channel_count {
                let mut plane = Vec::with_capacity(plane_bytes);
                for _ in 0..height {
                    plane.extend_from_slice(cursor.take(row_bytes, "raw row")?);
                }
                planes.push(plane);
            }
        }
        1 => {
            // 行长度表：PSD 每行 **2 字节**，PSB 每行 **4 字节**
            // （Adobe 文档 Image Data Section / RLE）。这里早先写成了 u32/u64，
            // 多读一级 —— RLE 压缩的 PSD 全都解不出来（2026-11-02 用户报
            // 「这个文件夹里的 psd 预览不起作用」，两个文件都是 compression=1）。
            //
            // 表里每一项是**某个通道某一行的压缩后字节数**，顺序是
            // 「通道 0 的全部行 → 通道 1 的全部行 …」。读完表再逐行取数据，
            // 一个通道的所有行拼成一个平面（别每行 push 一个平面 —— 那样
            // 后面按 `y * row_bytes` 取像素会直接越界）。
            let mut lengths = Vec::with_capacity(total_rows);
            for _ in 0..total_rows {
                lengths.push(if is_psb {
                    cursor.u32("row byte count")? as usize
                } else {
                    cursor.u16("row byte count")? as usize
                });
            }
            let mut lengths = lengths.into_iter();
            for _ in 0..channel_count {
                let mut plane = Vec::with_capacity(plane_bytes);
                for _ in 0..height {
                    let length = lengths.next().unwrap_or(0);
                    let chunk = cursor.take(length, "rle row")?;
                    plane.extend_from_slice(&packbits_decode(chunk, row_bytes)?);
                }
                planes.push(plane);
            }
        }
        2 | 3 => {
            // ZIP：整段 deflate 流，解压后布局与 raw 完全相同。
            let stream = &data[cursor.position..];
            let decoder = flate2::read::DeflateDecoder::new(stream);
            use std::io::Read;
            let mut decompressed = Vec::with_capacity(total_plane_bytes);
            // `take` 是解压炸弹的最后一道闸：`read_to_end` 只受内存限制，
            // 声明超大尺寸的头部能让 1 MB 的 deflate 流膨胀出几十 GB。
            // 多读 1 字节是为了区分「正好够」和「超了」。
            decoder
                .take(total_plane_bytes as u64 + 1)
                .read_to_end(&mut decompressed)
                .map_err(|error| PsdError::Corrupt(format!("ZIP 解压失败：{error}")))?;
            if decompressed.len() < total_plane_bytes {
                return Err(PsdError::Corrupt(format!(
                    "ZIP 解压后数据不足（期望 {} 字节，实际 {}）",
                    total_plane_bytes,
                    decompressed.len()
                )));
            }
            let mut offset = 0;
            for _ in 0..channel_count {
                let end = offset + plane_bytes;
                planes.push(decompressed[offset..end].to_vec());
                offset = end;
            }
        }
        other => return Err(PsdError::UnsupportedCompression(other)),
    }

    assemble(
        &planes,
        &roles,
        width,
        height,
        depth,
        color_mode,
        palette.as_deref(),
    )
}

/// 把平面数据拼成 RGBA8。
fn assemble(
    planes: &[Vec<u8>],
    roles: &[ChannelRole],
    width: u32,
    height: u32,
    depth: u16,
    color_mode: ColorMode,
    palette: Option<&[u8]>,
) -> Result<PsdImage, PsdError> {
    let width = width as usize;
    let height = height as usize;
    let row_bytes = row_byte_count(width as u32, depth)?;
    // RGBA8 输出缓冲走 checked：width*height*4 一旦在 usize 上回绕成小值，
    // `vec![0; 小值]` 不会报错，后面按 target 下标写入就变成越界 panic。
    let pixel_bytes = width
        .checked_mul(height)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| PsdError::TooLarge("RGBA 缓冲区字节数溢出".to_string()))?;
    let mut pixels = vec![0u8; pixel_bytes];

    // 取某个平面第 (x, y) 个样本的高 8 位。
    let sample = |plane: &[u8], x: usize, y: usize| -> u8 {
        let offset = y * row_bytes + x * bytes_per_sample(depth).unwrap_or(1);
        match depth {
            1 => {
                let row = &plane[y * row_bytes..(y + 1) * row_bytes];
                if bitmap_bit(row, x) == 1 {
                    255
                } else {
                    0
                }
            }
            8 => plane[offset],
            16 => plane[offset],
            32 => plane[offset],
            _ => 0,
        }
    };

    let mut alpha_plane: Option<&Vec<u8>> = None;
    let mut color_planes: Vec<Option<&Vec<u8>>> = vec![None; 4];

    for (plane, role) in planes.iter().zip(roles.iter()) {
        match role {
            ChannelRole::Alpha => {
                if alpha_plane.is_none() {
                    alpha_plane = Some(plane);
                }
            }
            ChannelRole::Color(index) => {
                let slot = *index as usize;
                if slot < 4 && color_planes[slot].is_none() {
                    color_planes[slot] = Some(plane);
                }
            }
        }
    }

    let index_of = |x: usize, y: usize, plane: Option<&Vec<u8>>| -> u8 {
        match plane {
            Some(plane) => sample(plane, x, y),
            None => 255,
        }
    };

    for y in 0..height {
        for x in 0..width {
            let target = (y * width + x) * 4;
            match color_mode {
                ColorMode::Grayscale | ColorMode::Bitmap => {
                    let value = index_of(x, y, color_planes[0]);
                    pixels[target] = value;
                    pixels[target + 1] = value;
                    pixels[target + 2] = value;
                }
                ColorMode::Indexed => {
                    let entry = index_of(x, y, color_planes[0]) as usize;
                    let base = entry * 3;
                    let palette = palette.unwrap_or(&[]);
                    if base + 2 < palette.len() {
                        pixels[target] = palette[base];
                        pixels[target + 1] = palette[base + 1];
                        pixels[target + 2] = palette[base + 2];
                    }
                }
                ColorMode::Rgb => {
                    pixels[target] = index_of(x, y, color_planes[0]);
                    pixels[target + 1] = index_of(x, y, color_planes[1]);
                    pixels[target + 2] = index_of(x, y, color_planes[2]);
                }
                ColorMode::Cmyk => {
                    // 简单的 CMYK→RGB，不做色彩管理。缩略图用途足够。
                    let c = f32::from(index_of(x, y, color_planes[0])) / 255.0;
                    let m = f32::from(index_of(x, y, color_planes[1])) / 255.0;
                    let yy = f32::from(index_of(x, y, color_planes[2])) / 255.0;
                    let k = f32::from(index_of(x, y, color_planes[3])) / 255.0;
                    pixels[target] = (255.0 * (1.0 - c) * (1.0 - k)).round() as u8;
                    pixels[target + 1] = (255.0 * (1.0 - m) * (1.0 - k)).round() as u8;
                    pixels[target + 2] = (255.0 * (1.0 - yy) * (1.0 - k)).round() as u8;
                }
                _ => unreachable!("不支持的颜色模式已在前面拦下"),
            }
            pixels[target + 3] = match alpha_plane {
                Some(plane) => sample(plane, x, y),
                None => 255,
            };
        }
    }

    Ok(PsdImage {
        width: width as u32,
        height: height as u32,
        channels: planes.len() as u16,
        depth,
        color_mode,
        pixels,
    })
}

/// 从文件解码。
pub fn decode_file(path: &Path) -> Result<PsdImage, PsdError> {
    let data = std::fs::read(path).map_err(|error| PsdError::Io(error.to_string()))?;
    decode(&data)
}

/// 只读文件头拿宽高，不解码像素。
///
/// PSD 的宽高在文件头里是定长字段（签名的 14 字节之后，先高后宽），读 26 字节
/// 就够。导入阶段只要尺寸来布局卡片，为此把整个 PSD 解一遍是纯粹的浪费 ——
/// 一个 500 MB 的 PSB 会卡住整批导入。
pub fn read_dimensions(path: &Path) -> Result<(u32, u32), PsdError> {
    use std::io::Read;

    let mut file = std::fs::File::open(path).map_err(|error| PsdError::Io(error.to_string()))?;
    let mut header = [0u8; 26];
    file.read_exact(&mut header)
        .map_err(|error| PsdError::Io(error.to_string()))?;

    if &header[0..4] != b"8BPS" {
        return Err(PsdError::Corrupt("不是 PSD/PSB 文件".to_string()));
    }
    let height = u32::from_be_bytes([header[14], header[15], header[16], header[17]]);
    let width = u32::from_be_bytes([header[18], header[19], header[20], header[21]]);
    if width == 0 || height == 0 {
        return Err(PsdError::Corrupt("头部声明的宽高为 0".to_string()));
    }
    Ok((width, height))
}

// ---------------------------------------------------------------------------
// 图层（只读，供查看器的「临时开关图层」用）
// ---------------------------------------------------------------------------

/// 一个 PSD 图层。
///
/// 只用于**临时预览 / 导出**：解出来的像素和开关状态都留在内存里，
/// 任何时候都不写回原 PSD（用户 2026-12-08：「都不会修改原图内容，都是临时的」）。
#[derive(Debug, Clone)]
pub struct PsdLayer {
    pub name: String,
    /// 画布坐标（可能为负 / 超出画布；合成时按画布裁剪）。
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    /// 文件里这一层自己的可见标志（已按 PSD 的「bit1 置位=隐藏」反转成正常语义）。
    pub visible: bool,
    /// 生效可见性：自身可见 **且** 所有祖先组都可见。
    pub effective_visible: bool,
    pub opacity: u8,
    /// 混合模式四字符键（`norm` / `mul ` / `scrn` …）。
    pub blend: [u8; 4],
    /// 所在组的名字链（顶层为空）。
    pub path: Vec<String>,
    /// 这一条是图层组的「文件夹头」（自身没有像素）。
    pub is_group: bool,
    /// 缩进层级（= `path.len()`），面板直接拿来缩进。
    pub depth: usize,
    /// RGBA8，`width * height * 4`。组 / 无像素层为空。
    pub pixels: Vec<u8>,
}

/// 一份 PSD 的图层栈（自上而下，和 PSD 文件里的顺序一致）。
#[derive(Debug, Clone)]
pub struct LayerStack {
    pub width: u32,
    pub height: u32,
    pub layers: Vec<PsdLayer>,
}

/// 解析 PSD/PSB 的图层。
///
/// 支持：8 位 RGB/灰度（图层实际几乎都是 8 位 RGB）、raw / RLE / ZIP 压缩、
/// `luni` Unicode 名称、`lsct` 分组结构。Lab/CMYK 等模式直接报错，
/// 调用方退回「只看合并图」即可。
pub fn decode_layers(data: &[u8]) -> Result<LayerStack, PsdError> {
    let mut cursor = Cursor::new(data);
    let signature = cursor.take(4, "signature").map_err(|_| PsdError::BadSignature)?;
    if signature != b"8BPS" {
        return Err(PsdError::BadSignature);
    }
    let version = cursor.u16("version")?;
    if !matches!(version, 1 | 2) {
        return Err(PsdError::UnsupportedVersion(version));
    }
    let is_psb = version == 2;
    cursor.skip(6, "reserved")?;
    let channels = cursor.u16("channels")?;
    let height = cursor.u32("height")?;
    let width = cursor.u32("width")?;
    let depth = cursor.u16("depth")?;
    let color_mode_code = cursor.u16("color mode")?;
    let color_mode = ColorMode::from_code(color_mode_code)
        .ok_or(PsdError::UnsupportedColorMode(color_mode_code))?;
    if matches!(color_mode, ColorMode::Lab | ColorMode::Duotone | ColorMode::Multichannel) {
        return Err(PsdError::UnsupportedColorMode(color_mode_code));
    }
    if width == 0 || height == 0 {
        return Err(PsdError::Corrupt("图像尺寸为 0".to_string()));
    }
    if channels == 0 || channels > 56 {
        return Err(PsdError::Corrupt(format!("通道数 {channels} 非法")));
    }
    if width > MAX_DECODE_EDGE || height > MAX_DECODE_EDGE {
        return Err(PsdError::TooLarge(format!("{width}×{height} 超过单边上限")));
    }
    bytes_per_sample(depth)?;

    let palette_length = cursor.u32("color mode data length")? as usize;
    cursor.skip(palette_length, "color mode data")?;
    let resources_length = cursor.u32("image resources length")? as usize;
    cursor.skip(resources_length, "image resources")?;

    let layer_mask_length = if is_psb {
        cursor.u64("layer and mask length")? as usize
    } else {
        cursor.u32("layer and mask length")? as usize
    };
    if layer_mask_length == 0 || cursor.remaining() < layer_mask_length {
        // 没有图层段：老 PSD 或只有合并图的文件。
        return Ok(LayerStack { width, height, layers: Vec::new() });
    }
    let section_end = cursor.position + layer_mask_length;

    let layer_info_length = if is_psb {
        cursor.u64("layer info length")? as usize
    } else {
        cursor.u32("layer info length")? as usize
    };
    if layer_info_length == 0 {
        return Ok(LayerStack { width, height, layers: Vec::new() });
    }
    let info_end = (cursor.position + layer_info_length).min(section_end);

    let raw_count = cursor.i16("layer count")?;
    // 负数表示合并图的第一个 alpha 承载整篇透明度，图层数取绝对值。
    let count = raw_count.unsigned_abs() as usize;
    if count == 0 {
        return Ok(LayerStack { width, height, layers: Vec::new() });
    }

    /// 图层记录的原始信息（像素稍后按顺序读）。
    struct Record {
        top: i32,
        left: i32,
        bottom: i32,
        right: i32,
        channels: Vec<(i16, usize)>,
        blend: [u8; 4],
        opacity: u8,
        visible: bool,
        name: String,
        /// `lsct` 的分组分隔类型：1/2 = 文件夹头，3 = 组结束标记，None = 普通层。
        section: Option<u8>,
    }

    let mut records: Vec<Record> = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        if cursor.position >= info_end {
            break;
        }
        let top = cursor.i32("layer top")?;
        let left = cursor.i32("layer left")?;
        let bottom = cursor.i32("layer bottom")?;
        let right = cursor.i32("layer right")?;
        let channel_count = cursor.u16("layer channel count")?;
        if channel_count > 56 {
            return Err(PsdError::Corrupt(format!("图层通道数 {channel_count} 非法")));
        }
        let mut layer_channels = Vec::with_capacity(channel_count as usize);
        for _ in 0..channel_count {
            let id = cursor.i16("channel id")?;
            let length = if is_psb {
                cursor.u64("channel length")? as usize
            } else {
                cursor.u32("channel length")? as usize
            };
            layer_channels.push((id, length));
        }
        let blend_sig = cursor.take(4, "blend signature")?;
        if blend_sig != b"8BIM" {
            return Err(PsdError::Corrupt("图层混合模式签名不是 8BIM".to_string()));
        }
        let mut blend = [0u8; 4];
        blend.copy_from_slice(cursor.take(4, "blend mode")?);
        let opacity = cursor.take(1, "opacity")?[0];
        let _clipping = cursor.take(1, "clipping")?[0];
        let flags = cursor.take(1, "flags")?[0];
        let _filler = cursor.take(1, "filler")?[0];
        // bit 1 **置位表示隐藏**（反直觉，但这是 Photoshop 实际写法：
        // TwelveMonkeys #1244 专门修过这个反了的语义）。
        let visible = flags & 0x02 == 0;

        let extra_length = cursor.u32("extra data length")? as usize;
        let extra_start = cursor.position;
        let extra_end = (extra_start + extra_length).min(info_end);

        // 图层蒙版数据 / 混合范围：整段跳过。
        let mask_length = cursor.u32("layer mask length")? as usize;
        cursor.skip(mask_length.min(cursor.remaining()), "layer mask data")?;
        if cursor.position + 4 <= extra_end {
            let ranges_length = cursor.u32("blending ranges length")? as usize;
            cursor.skip(ranges_length.min(cursor.remaining()), "blending ranges")?;
        }
        // Pascal 名称（MacRoman，补齐到 4 字节）。真正的名字在后面的 `luni` 里。
        let mut mac_name = String::new();
        if cursor.position < extra_end {
            let name_length = cursor.take(1, "layer name length")?[0] as usize;
            let raw = cursor.take(name_length.min(cursor.remaining()), "layer name")?;
            mac_name = raw.iter().map(|&b| b as char).collect();
            // 长度字节 + 名字，一起补齐到 4 的倍数。
            let consumed = 1 + name_length;
            let pad = (4 - consumed % 4) % 4;
            cursor.skip(pad.min(cursor.remaining()), "layer name padding")?;
        }

        let mut unicode_name: Option<String> = None;
        let mut section: Option<u8> = None;
        // 附加信息块：8BIM + 4 字符键 + 长度 + 数据。
        while cursor.position + 12 <= extra_end {
            let sig = cursor.take(4, "additional info signature")?;
            if sig != b"8BIM" && sig != b"8B64" {
                break;
            }
            let mut key = [0u8; 4];
            key.copy_from_slice(cursor.take(4, "additional info key")?);
            // PSB 里这几个键的长度是 8 字节（Adobe 规范）；其余仍是 4 字节。
            let wide = is_psb && matches!(&key, b"LMsk" | b"Lr16" | b"Lr32" | b"Layr"
                | b"Mt16" | b"Mt32" | b"Mtrn" | b"Alph" | b"FMsk" | b"lnk2"
                | b"FEid" | b"FXid" | b"PxSD");
            let body_length = if wide {
                cursor.u64("additional info length")? as usize
            } else {
                cursor.u32("additional info length")? as usize
            };
            let body_start = cursor.position;
            let body_end = (body_start + body_length).min(extra_end);
            if &key == b"luni" {
                let units = cursor.u32("unicode name length").unwrap_or(0).min(4096) as usize;
                let mut text = Vec::with_capacity(units);
                for _ in 0..units {
                    match cursor.u16("unicode name unit") {
                        Ok(unit) => text.push(unit),
                        Err(_) => break,
                    }
                }
                if !text.is_empty() {
                    unicode_name = Some(String::from_utf16_lossy(&text));
                }
            } else if &key == b"lsct" || &key == b"lsdk" {
                // 分组类型：1=展开的文件夹 2=收起的文件夹 3=组结束标记。
                if let Ok(kind) = cursor.u32("section type") {
                    section = Some((kind & 0xFF) as u8);
                }
            }
            cursor.position = body_end;
        }
        cursor.position = extra_end;

        let name = unicode_name
            .filter(|name| !name.is_empty())
            .unwrap_or(mac_name);
        records.push(Record {
            top,
            left,
            bottom,
            right,
            channels: layer_channels,
            blend,
            opacity,
            visible,
            name,
            section,
        });
    }

    // Adobe 规范：图层记录**自下而上**存储（第一条是最底层），组在文件里是
    // 「文件夹头 → 组内容 → 组结束标记」。像素数据也按记录顺序排列，游标必须顺着走；
    // 组结构按**文件正序**算（见下面第二遍），图层列表再倒序组装成面板顺序。
    // 以前按「自上而下」读：组嵌套全错，合成顺序也反了 —— 不透明的背景层最后
    // 画，把内容全盖住（2026-12-09 真实文件：合成只剩黑底和灰条）。
    // 像素数据紧跟在所有记录之后，按记录顺序逐层逐通道排列。
    let mut pixel_cursor = Cursor { data: cursor.data, position: cursor.position };

    // 第一遍：按文件顺序解码像素。文件夹头/组结束标记没有像素，但它们的通道
    // 字节（常见是每通道 2 字节压缩标志）仍占着像素流的位置，必须按声明长度
    // 跳过，否则后面所有图层整体错位 —— RLE 被当成未压缩读，整幅画面变成
    // 斜向木纹（2026-12-09 真实文件复现）。
    let mut decoded: Vec<Option<(u32, u32, Vec<u8>)>> = Vec::with_capacity(records.len());
    for record in &records {
        if record.section.is_some() {
            for (_, length) in &record.channels {
                pixel_cursor.position = pixel_cursor
                    .position
                    .saturating_add(*length)
                    .min(pixel_cursor.data.len());
            }
            decoded.push(None);
            continue;
        }

        let layer_width = (record.right - record.left).max(0) as u32;
        let layer_height = (record.bottom - record.top).max(0) as u32;
        let mut pixels = vec![0u8; (layer_width as usize * layer_height as usize * 4).min(MAX_DECODE_BYTES as usize)];
        // 通道：-1 = alpha，0/1/2 = R/G/B（RGB 模式）。
        for (id, length) in &record.channels {
            if *length < 2 {
                // 通道数据缺失：按声明长度对齐后跳过（空图层会写 0 长度）。
                pixel_cursor.position = pixel_cursor
                    .position
                    .saturating_add(*length)
                    .min(pixel_cursor.data.len());
                continue;
            }
            // 这个通道在文件里的区间。**每个通道读完都按声明长度重新对齐** ——
            // 通道长度在文件里是权威的，而我们自己算出来的行数只在「尺寸恰好等于
            // 图层矩形」时才对：图层蒙版（ID -2）和用户通道用的是它们自己的矩形，
            // 以前按图层宽高去解会多读/少读几个字节，于是这一层之后的所有图层都
            // 从错位的位置开始读 —— 整幅画面变成斜向条纹（用户 2026-12-08：「图层
            // 开关一次就变木纹」）。解析出错时同样靠它保住后面各层。
            let channel_start = pixel_cursor.position;
            let channel_end = channel_start.saturating_add(*length).min(pixel_cursor.data.len());
            let target = match id {
                -1 => 3usize,
                0 => 0,
                1 => 1,
                2 => 2,
                // 蒙版 / 用户通道：整段跳过，一个字节都不解。
                _ => usize::MAX,
            };
            if target == usize::MAX || layer_width == 0 || layer_height == 0 {
                pixel_cursor.position = channel_end;
                continue;
            }
            let compression = pixel_cursor.u16("channel compression").unwrap_or(u16::MAX);
            let data_len = channel_end.saturating_sub(pixel_cursor.position);
            let plane = if compression == u16::MAX {
                Err(PsdError::Truncated("layer channel compression"))
            } else {
                decode_layer_plane(&mut pixel_cursor, compression, layer_width, layer_height, depth, is_psb, data_len)
            };
            pixel_cursor.position = channel_end;
            let Ok(plane) = plane else { continue };
            // 行宽按格式算死，不拿 `plane.len() / height` 整除：一旦平面长度不整除，
            // 整除出来的行宽会让每一行都偏移几个字节，同样是斜条纹。
            let bytes_per = bytes_per_sample(depth).unwrap_or(1);
            let row_bytes = row_byte_count(layer_width, depth).unwrap_or(0);
            if row_bytes == 0 || plane.len() < row_bytes * layer_height as usize {
                continue;
            }
            for y in 0..layer_height as usize {
                for x in 0..layer_width as usize {
                    let offset = y * row_bytes + x * bytes_per;
                    // 取高字节：16/32 位图层也能看到一个合理的 8 位近似。
                    let sample = plane[offset];
                    let index = (y * layer_width as usize + x) * 4 + target;
                    if index < pixels.len() {
                        pixels[index] = sample;
                    }
                }
            }
        }
        // alpha 通道不存在时补成不透明，否则整层会"透明看不见"。
        if !record.channels.iter().any(|(id, _)| *id == -1) {
            for chunk in pixels.chunks_exact_mut(4) {
                chunk[3] = 255;
            }
        }
        decoded.push(Some((layer_width, layer_height, pixels)));
    }

    // 第二遍：先把每条记录的组结构（path / depth / 生效可见性）算出来。
    //
    // 方向：文件是**自下而上**，面板是自上而下。组头在面板里压在组内容**上面**，
    // 落到文件里就排在组内容**后面**。所以倒序遍历（= 面板顺序）时**组头先到、
    // 结束标记后到**：组头入栈、结束标记弹栈。
    //
    // 正序走的话组头最后才到，子层的 `path` 必然是空的（`cubby-gpui` 的
    // `written_grouped_psd_*` 测出来的：面板里所有层缩进在同一级）。
    #[derive(Clone)]
    struct GroupState { name: String, visible: bool }
    let mut stack: Vec<GroupState> = Vec::new();
    let mut paths: Vec<(Vec<String>, usize, bool)> = vec![(Vec::new(), 0, true); records.len()];
    // 倒序遍历 = 面板顺序（自上而下）。实测文件里的顺序是
    // `绿 → 结束标记 → 红 → 组头`，倒过来就是 `组头 → 红 → 结束标记 → 绿`：
    // **组头先到、结束标记后到**，所以组头入栈、结束标记弹栈。
    for index in (0..records.len()).rev() {
        let record = &records[index];
        match record.section {
            // 文件夹头：面板顺序里它压在组内容**上面**，倒序时最先遇到 → 入栈。
            Some(1) | Some(2) => {
                let effective = record.visible && stack.iter().all(|g| g.visible);
                let path: Vec<String> = stack.iter().map(|g| g.name.clone()).collect();
                paths[index] = (path, stack.len(), effective);
                stack.push(GroupState { name: record.name.clone(), visible: record.visible });
            }
            // 组结束标记：面板顺序里它在组内容**下面**，倒序时最后遇到 → 弹栈。
            Some(3) => {
                stack.pop();
            }
            _ => {
                let path: Vec<String> = stack.iter().map(|g| g.name.clone()).collect();
                let effective = record.visible && stack.iter().all(|g| g.visible);
                paths[index] = (path, stack.len(), effective);
            }
        }
    }

    // 第三遍：倒序（自上而下）组装图层列表 —— 面板顺序。组结构直接查上面算好的表。
    let mut layers: Vec<PsdLayer> = Vec::with_capacity(records.len());
    for (index, (record, slot)) in records.iter().zip(decoded.iter_mut()).enumerate().rev() {
        let (path, depth, effective_visible) = paths[index].clone();
        match record.section {
            // 组结束标记不进图层列表。
            Some(3) => {}
            // 文件夹头：本身没有像素。
            Some(1) | Some(2) => {
                layers.push(PsdLayer {
                    name: record.name.clone(),
                    left: record.left,
                    top: record.top,
                    width: 0,
                    height: 0,
                    visible: record.visible,
                    effective_visible,
                    opacity: record.opacity,
                    blend: record.blend,
                    path,
                    is_group: true,
                    depth,
                    pixels: Vec::new(),
                });
            }
            _ => {
                let Some((layer_width, layer_height, pixels)) = slot.take() else { continue };
                layers.push(PsdLayer {
                    name: record.name.clone(),
                    left: record.left,
                    top: record.top,
                    width: layer_width,
                    height: layer_height,
                    visible: record.visible,
                    effective_visible,
                    opacity: record.opacity,
                    blend: record.blend,
                    path,
                    is_group: false,
                    depth,
                    pixels,
                });
            }
        }
    }

    Ok(LayerStack { width, height, layers })
}

/// 解一个图层通道平面（未压缩 / RLE / ZIP）。
///
/// `data_len` = 这个通道在压缩标志（2 字节）之后还剩多少字节，也就是记录里声明的
/// 通道长度减 2。调用方读完会把游标按声明长度对齐，所以这里不需要（也不应该）
/// 自己跳到通道末尾。
fn decode_layer_plane(
    cursor: &mut Cursor<'_>,
    compression: u16,
    width: u32,
    height: u32,
    depth: u16,
    is_psb: bool,
    data_len: usize,
) -> Result<Vec<u8>, PsdError> {
    let row_bytes = row_byte_count(width, depth)?;
    let plane_bytes = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| PsdError::TooLarge("图层平面字节数溢出".to_string()))?;
    if plane_bytes as u64 > MAX_DECODE_BYTES {
        return Err(PsdError::TooLarge("图层平面超过上限".to_string()));
    }
    match compression {
        0 => {
            let mut plane = Vec::with_capacity(plane_bytes);
            for _ in 0..height {
                plane.extend_from_slice(cursor.take(row_bytes, "layer raw row")?);
            }
            Ok(plane)
        }
        1 => {
            // 行长度表：PSD 每行 2 字节，PSB 每行 4 字节。
            let mut lengths = Vec::with_capacity(height as usize);
            for _ in 0..height {
                lengths.push(if is_psb {
                    cursor.u32("layer row count")? as usize
                } else {
                    cursor.u16("layer row count")? as usize
                });
            }
            let mut plane = Vec::with_capacity(plane_bytes);
            for length in lengths {
                let chunk = cursor.take(length, "layer rle row")?;
                plane.extend_from_slice(&packbits_decode(chunk, row_bytes)?);
            }
            Ok(plane)
        }
        2 | 3 => {
            // PSD 的 ZIP 通道使用 **zlib 包装**的 deflate：2 字节 zlib header + 压缩数据 + 4 字节 checksum。
            // 通道记录里声明的长度包含那 2 字节压缩标志，所以这里拿到的是「标志之后」的
            // 字节数 —— 去掉 zlib header 和尾部 checksum 才是真正的 deflate 流。
            // 游标由调用方按声明长度对齐，这里不用自己跳。
            if data_len < 6 {
                return Err(PsdError::Corrupt("ZIP 通道长度不足".to_string()));
            }
            let stream_start = cursor.position + 2;
            let stream_end = cursor.position + data_len - 4;
            if stream_end > cursor.data.len() || stream_start >= stream_end {
                return Err(PsdError::Corrupt("ZIP 通道数据越界".to_string()));
            }
            let stream = &cursor.data[stream_start..stream_end];
            let decoder = flate2::read::DeflateDecoder::new(stream);
            use std::io::Read;
            let mut decompressed = Vec::with_capacity(plane_bytes);
            decoder
                .take(plane_bytes as u64)
                .read_to_end(&mut decompressed)
                .map_err(|error| PsdError::Corrupt(format!("图层 ZIP 解压失败：{error}")))?;
            if decompressed.len() < plane_bytes {
                return Err(PsdError::Corrupt("图层 ZIP 数据不足".to_string()));
            }
            let mut plane = decompressed[..plane_bytes].to_vec();
            if compression == 3 {
                // 带预测：每行按字节累加重建。
                for y in 0..height as usize {
                    let start = y * row_bytes;
                    for x in start + 1..start + row_bytes {
                        plane[x] = plane[x].wrapping_add(plane[x - 1]);
                    }
                }
            }
            Ok(plane)
        }
        other => Err(PsdError::UnsupportedCompression(other)),
    }
}

/// 把 `visible[i] == true` 的图层按 alpha-over 合成成一张 RGBA8（原尺寸）。
///
/// 只实现常见的几种混合模式（正常 / 正片叠底 / 滤色 / 变暗 / 变亮 / 差值 / 叠加），
/// 其余模式按「正常」处理 —— 预览足够，且不会画出一片黑。
pub fn composite_layers(stack: &LayerStack, visible: &[bool]) -> image::RgbaImage {
    composite_scaled(stack, visible, 1.0)
}

/// 同 `composite_layers`，但先按 `max_edge` 缩放再合成。
///
/// 图层开关是界面线程上的同步操作：按原尺寸合成要在**整幅画布**上分配 16 字节/像素的
/// f32 缓冲，一张 100 MP 的 PSD 就是 1.6 GB，点一下图层直接卡死。预览只需要长边
/// `max_edge`，所以每一层先各自降采样，再贴到小画布上。
pub fn composite_layers_limited(stack: &LayerStack, visible: &[bool], max_edge: u32) -> image::RgbaImage {
    let edge = stack.width.max(stack.height).max(1);
    let k = if edge > max_edge { max_edge as f32 / edge as f32 } else { 1.0 };
    composite_scaled(stack, visible, k)
}

fn composite_scaled(stack: &LayerStack, visible: &[bool], k: f32) -> image::RgbaImage {
    let full_width = stack.width.max(1);
    let full_height = stack.height.max(1);
    let width = ((full_width as f32 * k).round().max(1.)) as usize;
    let height = ((full_height as f32 * k).round().max(1.)) as usize;
    let mut canvas = vec![0f32; width * height * 4];

    // 图层列表是面板顺序（自上而下），合成要从最底层往上画。
    for (index, layer) in stack.layers.iter().enumerate().rev() {
        if layer.is_group || layer.pixels.is_empty() {
            continue;
        }
        let on = visible.get(index).copied().unwrap_or(layer.effective_visible);
        if !on {
            continue;
        }
        // 这一层自己的像素（必要时已降采样）以及它在缩放后画布上的落点。
        let (pixels, layer_width, layer_height, left, top) = if k >= 1.0 {
            (
                std::borrow::Cow::Borrowed(&layer.pixels[..]),
                layer.width,
                layer.height,
                layer.left,
                layer.top,
            )
        } else {
            let Some(image) = image::RgbaImage::from_raw(layer.width, layer.height, layer.pixels.clone())
            else {
                continue;
            };
            let nw = ((layer.width as f32 * k).round().max(1.)) as u32;
            let nh = ((layer.height as f32 * k).round().max(1.)) as u32;
            let small = image::imageops::thumbnail(&image, nw, nh);
            let (sw, sh) = small.dimensions();
            (
                std::borrow::Cow::Owned(small.into_raw()),
                sw,
                sh,
                (layer.left as f32 * k).round() as i32,
                (layer.top as f32 * k).round() as i32,
            )
        };
        let alpha_scale = layer.opacity as f32 / 255.0;
        for y in 0..layer_height as usize {
            let canvas_y = top + y as i32;
            if canvas_y < 0 || canvas_y >= height as i32 {
                continue;
            }
            for x in 0..layer_width as usize {
                let canvas_x = left + x as i32;
                if canvas_x < 0 || canvas_x >= width as i32 {
                    continue;
                }
                let source = (y * layer_width as usize + x) * 4;
                if source + 3 >= pixels.len() {
                    continue;
                }
                let sr = pixels[source] as f32 / 255.0;
                let sg = pixels[source + 1] as f32 / 255.0;
                let sb = pixels[source + 2] as f32 / 255.0;
                let sa = pixels[source + 3] as f32 / 255.0 * alpha_scale;
                if sa <= 0.0 {
                    continue;
                }
                let target = (canvas_y as usize * width + canvas_x as usize) * 4;
                let dr = canvas[target];
                let dg = canvas[target + 1];
                let db = canvas[target + 2];
                let da = canvas[target + 3];

                // 混合模式先算「混合后的颜色」，再按 alpha 正常合成。
                let blend = |s: f32, d: f32| -> f32 {
                    match &layer.blend {
                        b"mul " => s * d,
                        b"scrn" => 1.0 - (1.0 - s) * (1.0 - d),
                        b"dark" => s.min(d),
                        b"lite" => s.max(d),
                        b"diff" => (s - d).abs(),
                        b"over" => {
                            if d <= 0.5 { 2.0 * s * d } else { 1.0 - 2.0 * (1.0 - s) * (1.0 - d) }
                        }
                        _ => s,
                    }
                };
                let br = blend(sr, dr);
                let bg = blend(sg, dg);
                let bb = blend(sb, db);
                // 正常 alpha-over（Porter-Duff），混合色只在有源像素处生效。
                let out_a = sa + da * (1.0 - sa);
                if out_a <= 0.0 {
                    continue;
                }
                canvas[target] = (br * sa + dr * da * (1.0 - sa)) / out_a;
                canvas[target + 1] = (bg * sa + dg * da * (1.0 - sa)) / out_a;
                canvas[target + 2] = (bb * sa + db * da * (1.0 - sa)) / out_a;
                canvas[target + 3] = out_a;
            }
        }
    }

    let mut out = Vec::with_capacity(width * height * 4);
    for pixel in canvas.chunks_exact(4) {
        out.push((pixel[0].clamp(0.0, 1.0) * 255.0).round() as u8);
        out.push((pixel[1].clamp(0.0, 1.0) * 255.0).round() as u8);
        out.push((pixel[2].clamp(0.0, 1.0) * 255.0).round() as u8);
        out.push((pixel[3].clamp(0.0, 1.0) * 255.0).round() as u8);
    }
    image::RgbaImage::from_raw(width as u32, height as u32, out)
        .unwrap_or_else(|| image::RgbaImage::new(width as u32, height as u32))
}

/// 从文件读图层栈。
pub fn decode_layers_file(path: &Path) -> Result<LayerStack, PsdError> {
    let data = std::fs::read(path).map_err(|error| PsdError::Io(error.to_string()))?;
    decode_layers(&data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真文件探针（`#[ignore]`，手动跑）：
    ///
    /// ```text
    /// CUBBY_PSD="E://路径//某.psd" cargo test -p serpent-thumb -- --ignored --nocapture decodes_a_real_psd
    /// ```
    ///
    /// 2026-11-02 就是靠它抓到「RLE 行长度表读多了一级」的 —— 单测里的样例
    /// 全是现造的 raw/zip，RLE 那条一直是假的。
    #[test]
    #[ignore = "要真实 PSD：用 CUBBY_PSD 指一个文件"]
    fn decodes_a_real_psd() {
        let Ok(path) = std::env::var("CUBBY_PSD") else {
            println!("没设 CUBBY_PSD，跳过");
            return;
        };
        let image = decode_file(std::path::Path::new(&path)).expect("解不开");
        println!("{} → {}×{} 通道 {}", path, image.width, image.height, image.channels);
        assert!(image.width > 0 && image.height > 0);
        // 设了 CUBBY_PSD_OUT 就顺手存一张缩略图：解出来是不是花屏，用眼睛比断言可靠。
        if let Ok(out) = std::env::var("CUBBY_PSD_OUT") {
            let rgba = image::RgbaImage::from_raw(image.width, image.height, image.pixels.clone())
                .expect("像素长度对不上");
            let edge = 640;
            let scaled = image::DynamicImage::ImageRgba8(rgba)
                .resize(edge, edge, image::imageops::FilterType::Triangle);
            scaled.save(&out).expect("存图失败");
            println!("缩略图写到 {out}");
        }
    }

    /// 图层栈的真文件探针（`#[ignore]`，手动跑）：
    ///
    /// ```text
    /// CUBBY_PSD="E://路径//某.psd" CUBBY_PSD_LAYER_OUT="E://out.png" \
    ///   cargo test -p serpent-thumb -- --ignored --nocapture layers_from_a_real_psd
    /// ```
    ///
    /// 图层通道比合并图更容易错位（蒙版/用户通道长度各不相同），错位之后整幅画面
    /// 会变成斜条纹 —— 光看单测里现造的 raw/zip 样例发现不了。
    #[test]
    #[ignore = "要真实 PSD：用 CUBBY_PSD 指一个文件"]
    fn layers_from_a_real_psd() {
        let Ok(path) = std::env::var("CUBBY_PSD") else {
            println!("没设 CUBBY_PSD，跳过");
            return;
        };
        let stack = decode_layers_file(std::path::Path::new(&path)).expect("图层解不开");
        println!("{} → 画布 {}×{}，{} 个图层", path, stack.width, stack.height, stack.layers.len());
        for (index, layer) in stack.layers.iter().enumerate() {
            println!(
                "  [{index}] {:?} {}×{} @ ({},{}) 不透明 {} 像素 {} 字节",
                layer.name, layer.width, layer.height, layer.left, layer.top,
                layer.opacity, layer.pixels.len(),
            );
        }
        if let Ok(out) = std::env::var("CUBBY_PSD_LAYER_OUT") {
            let visible: Vec<bool> = stack.layers.iter().map(|l| l.effective_visible).collect();
            let composed = composite_layers(&stack, &visible);
            composed.save(&out).expect("存图失败");
            println!("合成图写到 {out}");
        }
    }

    /// 「关掉再打开」往返探针（`#[ignore]`，手动跑）：
    ///
    /// ```text
    /// CUBBY_PSD="E://路径//某.psd" CUBBY_PSD_TOGGLE_OUT="E://目录" \
    ///   cargo test -p serpent-thumb -- --ignored --nocapture toggle_round_trip_on_a_real_psd
    /// ```
    ///
    /// 复刻查看器的 `rebuild_layer_composite`：每个图层关一次再开回来，最后的合成图
    /// 必须和最初逐字节相同。用户 2026-12-08 报的「图层开关一次就变木纹」就卡在这里。
    #[test]
    #[ignore = "要真实 PSD：用 CUBBY_PSD 指一个文件"]
    fn toggle_round_trip_on_a_real_psd() {
        let Ok(path) = std::env::var("CUBBY_PSD") else {
            println!("没设 CUBBY_PSD，跳过");
            return;
        };
        let out_dir = std::env::var("CUBBY_PSD_TOGGLE_OUT").ok();
        let stack = decode_layers_file(std::path::Path::new(&path)).expect("图层解不开");
        let mut visible: Vec<bool> = stack.layers.iter().map(|l| l.effective_visible).collect();
        let baseline = composite_layers_limited(&stack, &visible, 4096);
        println!(
            "{} → 画布 {}×{}，合成 {}×{}，{} 个图层",
            path, stack.width, stack.height, baseline.width(), baseline.height(), stack.layers.len()
        );
        if let Some(dir) = &out_dir {
            baseline.save(format!("{dir}/00_baseline.png")).expect("存图失败");
        }
        for index in 0..visible.len() {
            if stack.layers[index].is_group {
                continue;
            }
            let before = composite_layers_limited(&stack, &visible, 4096);
            visible[index] = !visible[index];
            let toggled = composite_layers_limited(&stack, &visible, 4096);
            visible[index] = !visible[index];
            let after = composite_layers_limited(&stack, &visible, 4096);
            if let Some(dir) = &out_dir {
                toggled.save(format!("{dir}/{:02}_toggle_{index}.png", index * 2 + 1)).expect("存图失败");
                after.save(format!("{dir}/{:02}_restore_{index}.png", index * 2 + 2)).expect("存图失败");
            }
            assert_eq!(
                after.as_raw(),
                before.as_raw(),
                "图层 {index}（{:?}）关掉再打开后合成图变了",
                stack.layers[index].name
            );
            println!("  [{index}] {:?} 往返一致", stack.layers[index].name);
        }
    }

    /// 头部声明超大尺寸时必须在**任何分配之前**拒绝，不能真的去 `vec![0; w*h*4]`。
    #[test]
    fn rejects_oversized_header_without_allocating() {
        let mut out = Vec::new();
        out.extend_from_slice(b"8BPS");
        out.extend_from_slice(&1u16.to_be_bytes()); // PSD
        out.extend_from_slice(&[0u8; 6]); // reserved
        out.extend_from_slice(&4u16.to_be_bytes()); // channels
        out.extend_from_slice(&300_000u32.to_be_bytes()); // height
        out.extend_from_slice(&300_000u32.to_be_bytes()); // width
        out.extend_from_slice(&8u16.to_be_bytes()); // depth
        out.extend_from_slice(&3u16.to_be_bytes()); // RGB
        // 只要头部 26 字节：后面的段读不到会是 Truncated，尺寸闸门应该先触发。
        let error = decode(&out).expect_err("超大尺寸必须被拒绝");
        assert!(matches!(error, PsdError::TooLarge(_)), "实际是 {error:?}");
    }

    /// 自定义上限也要生效（缩略图链路会用更小的值）。
    #[test]
    fn honours_custom_pixel_limit() {
        let mut out = Vec::new();
        out.extend_from_slice(b"8BPS");
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&[0u8; 6]);
        out.extend_from_slice(&3u16.to_be_bytes());
        out.extend_from_slice(&2000u32.to_be_bytes());
        out.extend_from_slice(&2000u32.to_be_bytes());
        out.extend_from_slice(&8u16.to_be_bytes());
        out.extend_from_slice(&3u16.to_be_bytes());
        // 400 万像素在默认上限内，但超过自定义的 100 万。
        assert!(matches!(decode_with_limit(&out, 1_000_000), Err(PsdError::TooLarge(_))));
    }

    fn psd_bytes(
        rows: &[Vec<u8>],
        width: u32,
        height: u32,
        depth: u16,
        color_mode: u16,
        version: u16,
        compression: u16,
    ) -> Vec<u8> {
        let channels = (rows.len() / height as usize) as u16;
        let mut out = Vec::new();
        out.extend_from_slice(b"8BPS");
        out.extend_from_slice(&version.to_be_bytes());
        out.extend_from_slice(&[0u8; 6]);
        out.extend_from_slice(&channels.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&depth.to_be_bytes());
        out.extend_from_slice(&color_mode.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes()); // color mode data
        out.extend_from_slice(&0u32.to_be_bytes()); // image resources
        out.extend_from_slice(&0u32.to_be_bytes()); // layer & mask info
        out.extend_from_slice(&compression.to_be_bytes());
        for row in rows {
            out.extend_from_slice(row);
        }
        out
    }

    fn rgb_rows(width: usize, height: usize, offset: u8) -> Vec<Vec<u8>> {
        let mut rows = Vec::new();
        for channel in 0..3u8 {
            for y in 0..height {
                rows.push(
                    (0..width)
                        .map(|x| {
                            (x as u8)
                                .wrapping_mul(10 + channel)
                                .wrapping_add(y as u8)
                                .wrapping_add(offset)
                        })
                        .collect(),
                );
            }
        }
        rows
    }

    fn expected_rgb(width: usize, height: usize, offset: u8) -> Vec<(u8, u8, u8, u8)> {
        let mut out = Vec::new();
        for y in 0..height {
            for x in 0..width {
                out.push((
                    (x as u8).wrapping_mul(10).wrapping_add(y as u8).wrapping_add(offset),
                    (x as u8).wrapping_mul(11).wrapping_add(y as u8).wrapping_add(offset),
                    (x as u8).wrapping_mul(12).wrapping_add(y as u8).wrapping_add(offset),
                    255,
                ));
            }
        }
        out
    }

    #[test]
    fn decodes_raw_rgb() {
        let rows = rgb_rows(24, 16, 0);
        let data = psd_bytes(&rows, 24, 16, 8, 3, 1, 0);
        let image = decode(&data).unwrap();
        assert_eq!((image.width, image.height), (24, 16));
        assert_eq!(image.pixels.len(), 24 * 16 * 4);
        assert_eq!(pixel_tuples(&image), expected_rgb(24, 16, 0));
    }

    /// RLE（compression=1）：行长度表在 PSD 里是**每行 2 字节**，而且一个通道的
    /// 所有行要拼成一个平面。2026-11-02 之前两处都写错（读成 u32、每行当成一个
    /// 平面），结果所有 RLE 压缩的 PSD 都解不出来 —— 而设计稿和相机导出的 PSD
    /// 恰恰基本都是 RLE。
    #[test]
    fn decodes_rle_compressed_psd() {
        let (width, height) = (9usize, 5usize);
        let rows = rgb_rows(width, height, 7);
        // 每行一个 PackBits 字面段：控制字节 = 字节数 - 1，后面跟原字节。
        let encoded: Vec<Vec<u8>> = rows
            .iter()
            .map(|row| {
                assert!(row.len() <= 128, "字面段最长 128 字节");
                let mut chunk = Vec::with_capacity(row.len() + 1);
                chunk.push((row.len() - 1) as u8);
                chunk.extend_from_slice(row);
                chunk
            })
            .collect();
        let mut table = Vec::new();
        for chunk in &encoded {
            table.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
        }
        let data: Vec<u8> = encoded.iter().flatten().copied().collect();
        // `psd_bytes` 只是按顺序拼接 rows，所以：第一段给长度表、第二段给数据、
        // 其余补空 —— 通道数由「段数 / height」推出来，正好是 3。
        let mut parts = vec![table, data];
        while parts.len() < 3 * height {
            parts.push(Vec::new());
        }
        let bytes = psd_bytes(&parts, width as u32, height as u32, 8, 3, 1, 1);
        let image = decode(&bytes).expect("RLE 压缩的 PSD 应该能解");
        assert_eq!((image.width, image.height), (width as u32, height as u32));
        assert_eq!(pixel_tuples(&image), expected_rgb(width, height, 7));
    }

    #[test]
    fn rejects_non_psd_signature() {
        let mut data = psd_bytes(&rgb_rows(4, 4, 0), 4, 4, 8, 3, 1, 0);
        data[0] = b'X';
        assert!(matches!(decode(&data), Err(PsdError::BadSignature)));
    }

    #[test]
    fn rejects_unsupported_version_and_mode() {
        let rows = rgb_rows(4, 4, 0);
        let bad_version = psd_bytes(&rows, 4, 4, 8, 3, 7, 0);
        assert!(matches!(
            decode(&bad_version),
            Err(PsdError::UnsupportedVersion(7))
        ));

        let bad_mode = psd_bytes(&rows, 4, 4, 8, 9, 1, 0);
        assert!(matches!(
            decode(&bad_mode),
            Err(PsdError::UnsupportedColorMode(9))
        ));
    }

    #[test]
    fn rejects_truncated_file() {
        let data = psd_bytes(&rgb_rows(8, 8, 0), 8, 8, 8, 3, 1, 0);
        let cut = &data[..data.len() - 20];
        assert!(matches!(decode(cut), Err(PsdError::Truncated(_))));
    }

    #[test]
    fn rejects_bad_compression_code() {
        let rows = rgb_rows(4, 4, 0);
        let data = psd_bytes(&rows, 4, 4, 8, 3, 1, 9);
        assert!(matches!(
            decode(&data),
            Err(PsdError::UnsupportedCompression(9))
        ));
    }

    #[test]
    fn packbits_round_trips_and_validates() {
        // 用一份独立的参考编码器反过来验证解码器：字面段、重复段、跨 128 边界的
        // 长游程、以及 -128 空操作都要能原样还原。
        fn encode(raw: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            let mut index = 0;
            while index < raw.len() {
                let mut run = 1;
                while index + run < raw.len() && run < 128 && raw[index + run] == raw[index] {
                    run += 1;
                }
                if run >= 2 {
                    // 有符号 `-（run-1）`：run 个重复字节。
                    out.push((256 - (run - 1)) as u8);
                    out.push(raw[index]);
                    index += run;
                } else {
                    let start = index;
                    while index < raw.len()
                        && index - start < 128
                        && !(index + 1 < raw.len() && raw[index] == raw[index + 1])
                    {
                        index += 1;
                    }
                    out.push((index - start - 1) as u8);
                    out.extend_from_slice(&raw[start..index]);
                }
            }
            out
        }

        let cases: Vec<Vec<u8>> = vec![
            // 纯字面段
            (1..=100u8).collect(),
            // 纯重复段
            vec![7u8; 300],
            // 混合：字面 + 长游程（跨过 128 的编码边界）
            {
                let mut row = vec![1u8, 2, 3, 4, 5];
                row.extend_from_slice(&[9u8; 200]);
                row
            },
            // 恰好 128/129 个重复字节 —— 单段容量边界
            vec![3u8; 128],
            vec![3u8; 129],
            // 单字节
            vec![42u8],
        ];

        for case in cases {
            let encoded = encode(&case);
            let decoded = packbits_decode(&encoded, case.len()).unwrap_or_else(|error| {
                panic!("长度 {} 的输入解码失败：{error}", case.len())
            });
            assert_eq!(decoded, case, "长度 {} 的输入没能原样还原", case.len());
        }
    }

    #[test]
    fn packbits_nop_is_skipped() {
        // -128 是空操作，必须被跳过而不是当成数据：
        // 首字节 128（有符号 -128）空转，随后 `1` 表示「原样复制 2 字节」。
        let encoded = [128u8, 1u8, 0x2A, 0x2B];
        let decoded = packbits_decode(&encoded, 2).unwrap();
        assert_eq!(decoded, vec![0x2A, 0x2B]);
    }

    #[test]
    fn packbits_rejects_length_mismatch() {
        // 声称 10 字节却只解出 3 字节
        let encoded = [2u8, 1, 2, 3];
        assert!(packbits_decode(&encoded, 10).is_err());
        // 解出比声称更多的数据
        let encoded = [2u8, 1, 2, 3, 0, 9];
        assert!(packbits_decode(&encoded, 3).is_err());
    }

    #[test]
    fn grayscale_expands_to_rgb() {
        let rows: Vec<Vec<u8>> = (0..16).map(|y| (0..24).map(|x| (x + y) as u8).collect()).collect();
        let data = psd_bytes(&rows, 24, 16, 8, 1, 1, 0);
        let image = decode(&data).unwrap();
        for (index, pixel) in pixel_tuples(&image).iter().enumerate() {
            let value = (index % 24 + index / 24) as u8;
            assert_eq!(pixel, &(value, value, value, 255));
        }
    }

    #[test]
    fn sixteen_bit_keeps_high_byte() {
        // 16 位：0x0102 → 取高字节 0x01
        let mut rows = Vec::new();
        for _ in 0..16 {
            let mut row = Vec::new();
            for x in 0..24u32 {
                let value: u16 = 0x0100 + x as u16;
                row.extend_from_slice(&value.to_be_bytes());
            }
            rows.push(row);
        }
        let data = psd_bytes(&rows, 24, 16, 16, 3, 1, 0);
        let image = decode(&data).unwrap();
        assert_eq!(image.pixels[0], 0x01);
        assert_eq!(image.pixels[4], 0x01);
    }

    /// 4 通道 RGB+alpha：alpha 在**最后**（格式规定的合并图顺序）。
    ///
    /// 透明区域在 Photoshop 里写的是「白底 + alpha=0」，读错顺序会变成
    /// `(255,255,0)` 的黄块 —— 用户 2026-12-10 报的就是这个。
    #[test]
    fn alpha_is_the_last_plane_of_the_merged_image() {
        let mut rows = rgb_rows(24, 16, 0);
        for _ in 0..16 {
            rows.push(vec![128u8; 24]); // alpha 在最后
        }
        let data = psd_bytes(&rows, 24, 16, 8, 3, 1, 0);
        let image = decode(&data).unwrap();
        let expected = expected_rgb(24, 16, 0);
        for (index, pixel) in pixel_tuples(&image).iter().enumerate() {
            assert_eq!(&pixel.0, &expected[index].0);
            assert_eq!(&pixel.1, &expected[index].1);
            assert_eq!(&pixel.2, &expected[index].2);
            assert_eq!(pixel.3, 128, "alpha 应来自最后一个平面");
        }
    }

    /// 透明底不能被涂成黄色：白底 RGB + alpha=0 的四通道合并图。
    #[test]
    fn transparent_background_keeps_its_colour_and_zero_alpha() {
        let mut rows = Vec::new();
        for _ in 0..3 {
            rows.push(vec![255u8; 8]); // R/G/B 全白
        }
        rows.push(vec![0u8; 8]); // alpha 全透明
        let data = psd_bytes(&rows, 8, 1, 8, 3, 1, 0);
        let image = decode(&data).unwrap();
        for pixel in pixel_tuples(&image) {
            assert_eq!((pixel.0, pixel.1, pixel.2), (255, 255, 255), "透明区域不该被涂色");
            assert_eq!(pixel.3, 0);
        }
    }

    /// 图层记录里的通道 ID（alpha 的 `-1` 排在最前）**不能**用来给合并图排序。
    #[test]
    fn layer_channel_ids_do_not_reorder_the_merged_image() {
        let mut rows = rgb_rows(24, 16, 0);
        for _ in 0..16 {
            rows.push(vec![200u8; 24]); // 合并图里 alpha 仍在最后
        }
        let mut data = Vec::new();
        data.extend_from_slice(b"8BPS");
        data.extend_from_slice(&1u16.to_be_bytes());
        data.extend_from_slice(&[0u8; 6]);
        data.extend_from_slice(&4u16.to_be_bytes());
        data.extend_from_slice(&16u32.to_be_bytes());
        data.extend_from_slice(&24u32.to_be_bytes());
        data.extend_from_slice(&8u16.to_be_bytes());
        data.extend_from_slice(&3u16.to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes());

        // 图层信息：1 个图层、4 个通道，ID 顺序 -1,0,1,2（Photoshop 的图层写法）
        let mut layer_info = Vec::new();
        layer_info.extend_from_slice(&1i16.to_be_bytes());
        layer_info.extend_from_slice(&[0u8; 16]); // bounds
        layer_info.extend_from_slice(&4u16.to_be_bytes());
        for id in [-1i16, 0, 1, 2] {
            layer_info.extend_from_slice(&id.to_be_bytes());
            layer_info.extend_from_slice(&0u32.to_be_bytes());
        }
        let mut layer_and_mask = Vec::new();
        layer_and_mask.extend_from_slice(&(layer_info.len() as u32).to_be_bytes());
        layer_and_mask.extend_from_slice(&layer_info);
        data.extend_from_slice(&(layer_and_mask.len() as u32).to_be_bytes());
        data.extend_from_slice(&layer_and_mask);
        data.extend_from_slice(&0u16.to_be_bytes()); // compression: raw
        for row in &rows {
            data.extend_from_slice(row);
        }

        let image = decode(&data).unwrap();
        let expected = expected_rgb(24, 16, 0);
        for (index, pixel) in pixel_tuples(&image).iter().enumerate() {
            assert_eq!(&pixel.0, &expected[index].0, "R 不该被当成 alpha");
            assert_eq!(&pixel.1, &expected[index].1);
            assert_eq!(&pixel.2, &expected[index].2);
            assert_eq!(pixel.3, 200, "合并图的 alpha 始终在最后一个平面");
        }
    }

    #[test]
    fn indexed_mode_uses_palette() {
        let rows: Vec<Vec<u8>> = (0..4).map(|_| vec![0u8, 1, 2, 3]).collect();
        let mut data = Vec::new();
        data.extend_from_slice(b"8BPS");
        data.extend_from_slice(&1u16.to_be_bytes());
        data.extend_from_slice(&[0u8; 6]);
        data.extend_from_slice(&1u16.to_be_bytes());
        data.extend_from_slice(&4u32.to_be_bytes());
        data.extend_from_slice(&4u32.to_be_bytes());
        data.extend_from_slice(&8u16.to_be_bytes());
        data.extend_from_slice(&2u16.to_be_bytes()); // indexed
        let palette: Vec<u8> = (0..768u32).map(|i| (i % 256) as u8).collect();
        data.extend_from_slice(&(palette.len() as u32).to_be_bytes());
        data.extend_from_slice(&palette);
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&0u32.to_be_bytes());
        data.extend_from_slice(&0u16.to_be_bytes());
        for row in &rows {
            data.extend_from_slice(row);
        }
        let image = decode(&data).unwrap();
        // 索引 1 → 调色板第 1 项 = (3, 4, 5)
        assert_eq!(&image.pixels[4..8], &[3, 4, 5, 255]);
    }

    fn pixel_tuples(image: &PsdImage) -> Vec<(u8, u8, u8, u8)> {
        image
            .pixels
            .chunks_exact(4)
            .map(|chunk| (chunk[0], chunk[1], chunk[2], chunk[3]))
            .collect()
    }

    /// 一整个通道的载荷：2 字节压缩标志 + 数据。
    fn raw_channel(width: u32, height: u32, value: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(2 + (width * height) as usize);
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend(std::iter::repeat_n(value, (width * height) as usize));
        out
    }

    /// ZIP 通道：zlib 包装（2 字节头 + deflate + 4 字节校验和）。
    fn zip_channel(width: u32, height: u32, values: &[u8], predict: bool) -> Vec<u8> {
        use std::io::Write;
        assert_eq!(values.len(), (width * height) as usize);
        let mut stored = values.to_vec();
        if predict {
            // PSD 的「带预测」：存的是水平差分，解码时逐字节累加还原。
            for row in 0..height as usize {
                let start = row * width as usize;
                for x in (start + 1..start + width as usize).rev() {
                    stored[x] = stored[x].wrapping_sub(stored[x - 1]);
                }
            }
        }
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&stored).expect("写 zlib 失败");
        let stream = encoder.finish().expect("收尾 zlib 失败");
        let mut out = Vec::with_capacity(2 + stream.len());
        out.extend_from_slice(&(if predict { 3u16 } else { 2u16 }).to_be_bytes());
        out.extend_from_slice(&stream);
        out
    }

    /// 造一份**带图层**的最小 PSD，通道完全由调用方给。
    ///
    /// `layers` 顺序 = 文件顺序（自上而下），每层是 `(名字, 可见, [(通道 ID, 载荷)])`。
    /// 载荷长度由调用方决定 —— 蒙版（-2）和用户通道的矩形和图层不一样，正是靠这个
    /// 才能复现「按图层矩形去解蒙版 → 后面各层全部错位」。
    fn layered_psd_with_channels(
        width: u32,
        height: u32,
        layers: &[(&str, bool, Vec<(i16, Vec<u8>)>, Option<u8>)],
    ) -> Vec<u8> {
        let mut records: Vec<u8> = Vec::new();
        let mut pixel_blob: Vec<u8> = Vec::new();
        // 输入是面板顺序（自上而下）；文件里记录和像素都自下而上存，倒过来写。
        for (name, visible, channels, section) in layers.iter().rev() {
            // 每层都是整幅画布大小，便于断言。
            records.extend_from_slice(&0i32.to_be_bytes()); // top
            records.extend_from_slice(&0i32.to_be_bytes()); // left
            records.extend_from_slice(&(height as i32).to_be_bytes()); // bottom
            records.extend_from_slice(&(width as i32).to_be_bytes()); // right
            records.extend_from_slice(&(channels.len() as u16).to_be_bytes());
            for (id, payload) in channels {
                records.extend_from_slice(&id.to_be_bytes());
                records.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            }
            records.extend_from_slice(b"8BIM");
            records.extend_from_slice(b"norm");
            records.push(255); // opacity
            records.push(0); // clipping
            // bit1 置位 = 隐藏（Photoshop 的实际写反语义）。
            records.push(if *visible { 0u8 } else { 0x02 });
            records.push(0); // filler

            // 附加数据：mask + ranges + Pascal 名 + luni
            let mut extra: Vec<u8> = Vec::new();
            if channels.iter().any(|(id, _)| *id == -2) {
                // 20 字节的蒙版数据块，矩形故意比图层小。
                let mut mask: Vec<u8> = Vec::new();
                mask.extend_from_slice(&0i32.to_be_bytes());
                mask.extend_from_slice(&0i32.to_be_bytes());
                mask.extend_from_slice(&2i32.to_be_bytes());
                mask.extend_from_slice(&2i32.to_be_bytes());
                mask.push(0); // 默认颜色
                mask.push(0); // 标志
                mask.extend_from_slice(&0u16.to_be_bytes()); // 填充
                extra.extend_from_slice(&(mask.len() as u32).to_be_bytes());
                extra.extend_from_slice(&mask);
            } else {
                extra.extend_from_slice(&0u32.to_be_bytes());
            }
            extra.extend_from_slice(&0u32.to_be_bytes());
            let mut name_bytes = name.as_bytes().to_vec();
            name_bytes.truncate(255);
            extra.push(name_bytes.len() as u8);
            extra.extend_from_slice(&name_bytes);
            let consumed = 1 + name_bytes.len();
            let pad = (4 - consumed % 4) % 4;
            extra.extend(std::iter::repeat_n(0u8, pad));
            let units: Vec<u16> = name.encode_utf16().collect();
            let mut luni: Vec<u8> = Vec::new();
            luni.extend_from_slice(&(units.len() as u32).to_be_bytes());
            for unit in &units {
                luni.extend_from_slice(&unit.to_be_bytes());
            }
            while luni.len() % 4 != 0 {
                luni.push(0);
            }
            extra.extend_from_slice(b"8BIM");
            extra.extend_from_slice(b"luni");
            extra.extend_from_slice(&(luni.len() as u32).to_be_bytes());
            extra.extend_from_slice(&luni);
            if let Some(kind) = section {
                extra.extend_from_slice(b"8BIM");
                extra.extend_from_slice(b"lsct");
                extra.extend_from_slice(&4u32.to_be_bytes());
                extra.extend_from_slice(&u32::from(*kind).to_be_bytes());
            }
            while extra.len() % 4 != 0 {
                extra.push(0);
            }
            records.extend_from_slice(&(extra.len() as u32).to_be_bytes());
            records.extend_from_slice(&extra);

            for (_, payload) in channels {
                pixel_blob.extend_from_slice(payload);
            }
        }

        let mut layer_info: Vec<u8> = Vec::new();
        layer_info.extend_from_slice(&(layers.len() as i16).to_be_bytes());
        layer_info.extend_from_slice(&records);
        layer_info.extend_from_slice(&pixel_blob);
        if layer_info.len() % 2 == 1 {
            layer_info.push(0);
        }

        let mut section: Vec<u8> = Vec::new();
        section.extend_from_slice(&(layer_info.len() as u32).to_be_bytes());
        section.extend_from_slice(&layer_info);
        section.extend_from_slice(&0u32.to_be_bytes()); // global mask

        let mut data: Vec<u8> = Vec::new();
        data.extend_from_slice(b"8BPS");
        data.extend_from_slice(&1u16.to_be_bytes());
        data.extend_from_slice(&[0u8; 6]);
        data.extend_from_slice(&4u16.to_be_bytes()); // channels
        data.extend_from_slice(&height.to_be_bytes());
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&8u16.to_be_bytes()); // depth
        data.extend_from_slice(&3u16.to_be_bytes()); // RGB
        data.extend_from_slice(&0u32.to_be_bytes()); // color mode data
        data.extend_from_slice(&0u32.to_be_bytes()); // resources
        data.extend_from_slice(&(section.len() as u32).to_be_bytes());
        data.extend_from_slice(&section);
        // 合成图（raw，4 通道）
        data.extend_from_slice(&0u16.to_be_bytes());
        for _ in 0..4 {
            data.extend(std::iter::repeat_n(0u8, (width * height) as usize));
        }
        data
    }

    /// 造一份**带图层**的最小 PSD：每层都是整幅画布大小的 raw RGB(A)。
    ///
    /// `layers` 顺序 = 面板顺序（自上而下），写文件时倒成自下而上。
    fn layered_psd(
        width: u32,
        height: u32,
        layers: &[(/*name*/ &str, /*visible*/ bool, /*rgb*/ [u8; 3], /*alpha*/ u8)],
    ) -> Vec<u8> {
        let built: Vec<(&str, bool, Vec<(i16, Vec<u8>)>, Option<u8>)> = layers
            .iter()
            .map(|(name, visible, rgb, alpha)| {
                (
                    *name,
                    *visible,
                    vec![
                        (0i16, raw_channel(width, height, rgb[0])),
                        (1, raw_channel(width, height, rgb[1])),
                        (2, raw_channel(width, height, rgb[2])),
                        (-1, raw_channel(width, height, *alpha)),
                    ],
                    None,
                )
            })
            .collect();
        layered_psd_with_channels(width, height, &built)
    }

    /// 图层蒙版（通道 -2）和用户通道用的是**它们自己的矩形**，不是图层的矩形。
    ///
    /// 通道长度在文件里才是权威的：以前按图层宽高去解蒙版，会多读几个字节，这一层
    /// 之后的所有图层都从错位的位置开始读 —— 整幅画面变成斜条纹
    ///（用户 2026-12-08：「图层开关一次就变木纹」）。
    #[test]
    fn layer_mask_does_not_desync_following_layers() {
        let (width, height) = (4u32, 3u32);
        let mut top = vec![
            (0i16, raw_channel(width, height, 255)),
            (1, raw_channel(width, height, 0)),
            (2, raw_channel(width, height, 0)),
            (-1, raw_channel(width, height, 255)),
        ];
        // 蒙版只有 2×2，用户通道只有 1×1 —— 都比图层的 4×3 小。
        top.push((-2, raw_channel(2, 2, 128)));
        top.push((3, raw_channel(1, 1, 7)));
        let bottom = vec![
            (0i16, raw_channel(width, height, 0)),
            (1, raw_channel(width, height, 255)),
            (2, raw_channel(width, height, 0)),
            (-1, raw_channel(width, height, 255)),
        ];
        let data = layered_psd_with_channels(width, height, &[("上", true, top, None), ("下", true, bottom, None)]);
        let stack = decode_layers(&data).expect("带蒙版的图层应该能解");
        assert_eq!(stack.layers.len(), 2);
        assert_eq!(&stack.layers[0].pixels[0..4], &[255, 0, 0, 255], "蒙版不该混进图层像素");
        // 整层都要对，不只是第一个像素：错位之后最先看到的就是斜条纹。
        assert!(
            stack.layers[1].pixels.chunks_exact(4).all(|pixel| pixel == [0, 255, 0, 255]),
            "上一层的蒙版长度把这一层的通道读错位了：{:?}",
            &stack.layers[1].pixels[..16],
        );
    }

    /// 文件夹头/组结束标记没有像素，但像素流里仍占着声明的通道字节（真实文件
    /// 里是每通道 2 字节压缩标志）。以前直接跳过不消费，后面所有图层整体错位，
    /// RLE 被当成未压缩读 —— 整幅画面变成斜向木纹（2026-12-09 真实文件复现）。
    #[test]
    fn group_divider_channel_bytes_do_not_desync() {
        let (width, height) = (4u32, 3u32);
        let divider = || {
            vec![
                (0i16, vec![0, 0]),
                (1, vec![0, 0]),
                (2, vec![0, 0]),
                (-1, vec![0, 0]),
            ]
        };
        let red = vec![
            (0i16, raw_channel(width, height, 255)),
            (1, raw_channel(width, height, 0)),
            (2, raw_channel(width, height, 0)),
            (-1, raw_channel(width, height, 255)),
        ];
        let green = vec![
            (0i16, raw_channel(width, height, 0)),
            (1, raw_channel(width, height, 255)),
            (2, raw_channel(width, height, 0)),
            (-1, raw_channel(width, height, 255)),
        ];
        let data = layered_psd_with_channels(
            width,
            height,
            &[
                ("组", true, divider(), Some(1)),
                ("红", true, red, None),
                ("</Layer group>", true, divider(), Some(3)),
                ("绿", true, green, None),
            ],
        );
        let stack = decode_layers(&data).expect("带组的图层应该能解");
        assert_eq!(stack.layers.len(), 3, "组结束标记不该进图层列表");
        assert!(stack.layers[0].is_group);
        assert_eq!(stack.layers[1].depth, 1, "红色层应嵌套在组里");
        assert_eq!(stack.layers[1].path, ["组"]);
        assert_eq!(stack.layers[2].depth, 0, "绿色层在组外");
        assert!(
            stack.layers[1].pixels.chunks_exact(4).all(|p| p == [255, 0, 0, 255]),
            "文件夹头的通道字节把红色层读错位了：{:?}",
            &stack.layers[1].pixels[..16],
        );
        assert!(
            stack.layers[2].pixels.chunks_exact(4).all(|p| p == [0, 255, 0, 255]),
            "组结束标记的通道字节把绿色层读错位了：{:?}",
            &stack.layers[2].pixels[..16],
        );
    }

    /// ZIP 图层通道：声明长度**包含**那 2 字节压缩标志，流本身是 zlib 包装的。
    #[test]
    fn decodes_zip_layer_channels() {
        let (width, height) = (6u32, 4u32);
        let red: Vec<u8> = (0..width * height).map(|i| (i % 251) as u8).collect();
        let green: Vec<u8> = (0..width * height).map(|i| (i * 3 % 251) as u8).collect();
        let layer = vec![
            (0i16, zip_channel(width, height, &red, false)),
            (1, zip_channel(width, height, &green, false)),
            // 带预测（compression=3）的那条走另一条还原路径。
            (2, zip_channel(width, height, &green, true)),
            (-1, zip_channel(width, height, &vec![255u8; (width * height) as usize], false)),
        ];
        let data = layered_psd_with_channels(width, height, &[("zip", true, layer, None)]);
        let stack = decode_layers(&data).expect("ZIP 图层应该能解");
        let pixels = &stack.layers[0].pixels;
        for index in 0..(width * height) as usize {
            let at = index * 4;
            assert_eq!(
                &pixels[at..at + 4],
                &[red[index], green[index], green[index], 255],
                "第 {index} 个像素不对",
            );
        }
    }

    /// 预览用的缩放合成：长边封顶后每一层各自降采样再贴，画布不按原图尺寸分配
    ///（图层开关在界面线程上跑，100 MP 的 PSD 按原尺寸要 1.6 GB 的 f32 画布）。
    #[test]
    fn limited_composite_scales_the_canvas() {
        let data = layered_psd(8, 4, &[("上", true, [200, 100, 50], 255)]);
        let stack = decode_layers(&data).unwrap();
        assert_eq!(composite_layers(&stack, &[true]).dimensions(), (8, 4));
        assert_eq!(composite_layers_limited(&stack, &[true], 4).dimensions(), (4, 2));
        // 上限不小于原图时不该缩。
        assert_eq!(composite_layers_limited(&stack, &[true], 4096).dimensions(), (8, 4));
    }

    /// 图层解析：名称（luni 优先）、可见性（bit1 反转）、像素颜色都要对。
    #[test]
    fn parses_layers_with_visibility_and_pixels() {
        let data = layered_psd(4, 3, &[
            ("顶层红", true, [255, 0, 0], 255),
            ("底层绿", false, [0, 255, 0], 255),
        ]);
        let stack = decode_layers(&data).unwrap();
        assert_eq!(stack.layers.len(), 2, "两层都应解出来");
        assert_eq!(stack.layers[0].name, "顶层红");
        assert_eq!(stack.layers[1].name, "底层绿");
        assert!(stack.layers[0].visible, "顶层是可见的");
        assert!(!stack.layers[1].visible, "底层标志是隐藏（bit1 置位）");
        // 像素：每层同色，取自 RGB 三个通道。
        assert_eq!(&stack.layers[0].pixels[0..4], &[255, 0, 0, 255]);
        assert_eq!(&stack.layers[1].pixels[0..4], &[0, 255, 0, 255]);
        assert_eq!((stack.layers[0].width, stack.layers[0].height), (4, 3));
    }

    /// 合成：隐藏的层不出现在结果里；只留可见层时就是那层的颜色。
    #[test]
    fn composites_only_visible_layers() {
        let data = layered_psd(4, 3, &[
            ("上", true, [10, 20, 30], 255),
            ("下", false, [200, 100, 50], 255),
        ]);
        let stack = decode_layers(&data).unwrap();
        let only_top = composite_layers(&stack, &[true, false]);
        assert_eq!(only_top.get_pixel(0, 0).0, [10, 20, 30, 255], "隐藏层不该露出来");
        // 把下层打开：上层不透明，仍然盖住下层。
        let both = composite_layers(&stack, &[true, true]);
        assert_eq!(both.get_pixel(0, 0).0, [10, 20, 30, 255]);
        // 只留下层：看到下层的颜色。
        let only_bottom = composite_layers(&stack, &[false, true]);
        assert_eq!(only_bottom.get_pixel(0, 0).0, [200, 100, 50, 255]);
    }

    /// 真文件探针：`CUBBY_PSD` 指定的 PSD 打印图层栈（手动跑）。
    #[test]
    #[ignore = "要真实 PSD：用 CUBBY_PSD 指一个文件"]
    fn decodes_layers_from_a_real_psd() {
        let Ok(path) = std::env::var("CUBBY_PSD") else { return };
        let stack = decode_layers_file(std::path::Path::new(&path))
            .unwrap_or_else(|error| panic!("解图层失败：{error}"));
        println!("{} → {}x{} 图层 {} 个", path, stack.width, stack.height, stack.layers.len());
        for (index, layer) in stack.layers.iter().enumerate() {
            println!(
                "  [{index}] {:?} visible={} effective={} group={} {}x{} at({},{}) px={}",
                layer.name, layer.visible, layer.effective_visible, layer.is_group,
                layer.width, layer.height, layer.left, layer.top, layer.pixels.len()
            );
        }
    }

    /// 没有图层段的 PSD（只有合并图）：返回空图层栈，调用方退回"只看合并图"。
    #[test]
    fn psd_without_layers_returns_empty_stack() {
        let data = layered_psd(2, 2, &[]);
        let stack = decode_layers(&data).unwrap();
        assert!(stack.layers.is_empty());
    }
}
