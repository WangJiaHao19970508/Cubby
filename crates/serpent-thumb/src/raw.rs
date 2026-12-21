//! 相机 RAW：**原生解码**为主，内嵌 JPEG 预览为兜底。
//!
//! # 两条路
//!
//! 1. **原生**：用 `rawloader` 解出传感器马赛克数据（Bayer / 线性 RGB），自己做
//!    「半尺寸合并去马赛克 → 黑电平 → 白平衡 → 相机色彩矩阵 → sRGB 传递函数」。
//!    这条路不需要 LibRaw / dcraw / OIIO，单文件 exe 里直接跑，也不依赖相机里
//!    有没有写好那张预览 JPEG（很多 DNG / 老机型干脆没有）。
//! 2. **预览**：文件里通常还嵌着一张相机生成的全尺寸 JPEG。原生解不了时（未知机型、
//!    X-Trans 这类非 2×2 排布、CR3 这种 `rawloader` 还不认的封装）退回它 ——
//!    总比一张空白卡片强。
//!
//! # 为什么是「半尺寸合并」而不是全尺寸去马赛克
//!
//! 缩略图长边 512、查看器也就 2048，全尺寸去马赛克（4500 万像素 × 3 通道 f32 ≈
//! 540 MB）纯属浪费，而且慢一个数量级。这里按**整数倍合并 2×2 CFA 单元**：每个
//! 输出像素直接取若干单元里 R/G/B 的均值，等价于 dcraw 的 `-h` 半尺寸模式。
//! 对「看清这张素材是什么」绰绰有余，内存只跟输出尺寸有关。

use std::path::Path;

use image::metadata::Orientation as ExifOrientation;

/// 解出的 RAW 图像。
#[derive(Debug, Clone)]
pub struct RawImage {
    /// 像素尺寸（缩略图会按这个比例缩放）。
    pub width: u32,
    pub height: u32,
    /// 传感器真实像素尺寸，没有则为 `None`。
    pub full_width: Option<u32>,
    pub full_height: Option<u32>,
    pub make: Option<String>,
    pub model: Option<String>,
    /// RGBA8 像素。
    pub pixels: Vec<u8>,
    /// 像素是否来自**传感器数据**（`true`）还是内嵌 JPEG 预览（`false`）。
    pub native: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum RawError {
    #[error("文件里找不到可解码的 JPEG 预览")]
    NoPreview,

    #[error("预览图解码失败：{0}")]
    Decode(String),

    #[error("这个 RAW 暂时解不了：{0}")]
    Unsupported(String),

    #[error("文件读写失败：{0}")]
    Io(String),
}

// ─────────────────────────────────────────── 入口
/// 解一张 RAW：**先原生**，失败再退内嵌 JPEG 预览。
///
/// `max_edge` 是输出长边上限，原生解码直接按它做整数倍合并，不会先铺满传感器尺寸。
pub fn decode_best(source: &Path, max_edge: u32) -> Result<RawImage, RawError> {
    match decode_native(source, max_edge) {
        Ok(image) => Ok(image),
        Err(native_error) => {
            let preview = decode_preview(source);
            match preview {
                Ok(mut image) => {
                    image.native = false;
                    Ok(image)
                }
                Err(preview_error) => Err(RawError::Decode(format!(
                    "原生解码失败（{native_error}），内嵌预览也不可用（{preview_error}）"
                ))),
            }
        }
    }
}

/// 只解内嵌 JPEG 预览（老 API，测试与兜底用）。
pub fn decode(source: &Path) -> Result<RawImage, RawError> {
    decode_preview(source)
}

/// 该扩展名是否走 RAW 路径。
pub fn is_raw(extension_or_filename: &str) -> bool {
    serpent_core::media::is_raw_image_extension(extension_or_filename)
}

// ─────────────────────────────────────────── 原生解码
/// 解传感器数据。失败时返回**具体原因**，由 [`decode_best`] 决定要不要退回预览。
pub fn decode_native(source: &Path, max_edge: u32) -> Result<RawImage, RawError> {
    let decoded = rawloader::decode_file(source).map_err(|error| RawError::Decode(error.to_string()))?;
    let sensor_w = decoded.width;
    let sensor_h = decoded.height;
    if sensor_w < 2 || sensor_h < 2 {
        return Err(RawError::Decode("RAW 尺寸异常".to_string()));
    }
    let [top, right, bottom, left] = decoded.crops;
    let width = sensor_w.saturating_sub(left.saturating_add(right));
    let height = sensor_h.saturating_sub(top.saturating_add(bottom));
    if width < 2 || height < 2 {
        return Err(RawError::Unsupported("有效像素区域为空".to_string()));
    }
    let samples = match &decoded.data {
        rawloader::RawImageData::Integer(values) => Samples::Integer(values),
        rawloader::RawImageData::Float(values) => Samples::Float(values),
    };
    if samples.len() < sensor_w.saturating_mul(sensor_h).saturating_mul(decoded.cpp) {
        return Err(RawError::Decode("RAW 像素数量与尺寸不符".to_string()));
    }
    let color = ColorPipeline::new(&decoded);
    let target = max_edge.max(16) as usize;

    let (out_w, out_h, pixels) = if decoded.cpp >= 3 {
        // 线性 DNG / 已经是 RGB 的 RAW：直接按整数倍合并。
        let step = ((width.max(height) + target - 1) / target).max(1);
        let out_w = (width / step).max(1);
        let out_h = (height / step).max(1);
        let mut pixels = vec![0u8; out_w * out_h * 4];
        for oy in 0..out_h {
            for ox in 0..out_w {
                let mut sums = [0.0f32; 3];
                let mut count = 0.0f32;
                for by in 0..step {
                    for bx in 0..step {
                        let x = ox * step + bx;
                        let y = oy * step + by;
                        if x >= width || y >= height {
                            continue;
                        }
                        let index = ((top + y) * sensor_w + (left + x)) * decoded.cpp;
                        for channel in 0..3 {
                            sums[channel] += color.normalize(samples.get(index + channel), channel);
                        }
                        count += 1.0;
                    }
                }
                let count = count.max(1.0);
                let cam = [sums[0] / count, sums[1] / count, sums[2] / count];
                write_pixel(&mut pixels, (oy * out_w + ox) * 4, color.to_srgb(cam));
            }
        }
        (out_w, out_h, pixels)
    } else {
        let cfa = decoded.cropped_cfa();
        if cfa.width != 2 || cfa.height != 2 {
            return Err(RawError::Unsupported(format!(
                "CFA 排布 {} 不是 2×2 拜耳阵列",
                if cfa.name.is_empty() { "未知".to_string() } else { cfa.name.clone() }
            )));
        }
        // 半尺寸：一个输出像素覆盖 2×2 个传感器像素；再按 `step` 合并更多单元。
        let half = (width / 2).max(1).max(height / 2);
        let step = ((half + target - 1) / target).max(1);
        let out_w = (width / (2 * step)).max(1);
        let out_h = (height / (2 * step)).max(1);
        let mut pixels = vec![0u8; out_w * out_h * 4];
        for oy in 0..out_h {
            for ox in 0..out_w {
                let mut sums = [0.0f32; 3];
                let mut counts = [0.0f32; 3];
                for by in 0..step {
                    for bx in 0..step {
                        let cell_x = ox * step + bx;
                        let cell_y = oy * step + by;
                        for dy in 0..2 {
                            for dx in 0..2 {
                                let x = left + 2 * cell_x + dx;
                                let y = top + 2 * cell_y + dy;
                                if x >= sensor_w || y >= sensor_h {
                                    continue;
                                }
                                // 4 色阵列里的「E」并入绿通道，宁可偏一点也别丢像素。
                                let channel = match cfa.color_at(2 * cell_y + dy, 2 * cell_x + dx) {
                                    0 => 0,
                                    2 => 2,
                                    _ => 1,
                                };
                                sums[channel] += color.normalize(samples.get(x + y * sensor_w), channel);
                                counts[channel] += 1.0;
                            }
                        }
                    }
                }
                let cam = [
                    sums[0] / counts[0].max(1.0),
                    sums[1] / counts[1].max(1.0),
                    sums[2] / counts[2].max(1.0),
                ];
                write_pixel(&mut pixels, (oy * out_w + ox) * 4, color.to_srgb(cam));
            }
        }
        (out_w, out_h, pixels)
    };

    let buffer = image::RgbaImage::from_raw(out_w as u32, out_h as u32, pixels)
        .ok_or_else(|| RawError::Decode("RAW 像素缓冲尺寸不符".to_string()))?;
    let mut picture = image::DynamicImage::ImageRgba8(buffer);
    // RAW 里存的是传感器方向，EXIF 方向才说明「该怎么看」——不转导出/预览就是歪的。
    if let Some(orientation) = exif_orientation(decoded.orientation) {
        picture.apply_orientation(orientation);
    }
    let (picture_w, picture_h) = (picture.width(), picture.height());

    Ok(RawImage {
        width: picture_w,
        height: picture_h,
        full_width: Some(width as u32),
        full_height: Some(height as u32),
        make: non_empty(&decoded.clean_make).or_else(|| non_empty(&decoded.make)),
        model: non_empty(&decoded.clean_model).or_else(|| non_empty(&decoded.model)),
        pixels: picture.into_rgba8().into_raw(),
        native: true,
    })
}

fn write_pixel(pixels: &mut [u8], at: usize, rgb: [f32; 3]) {
    pixels[at] = (rgb[0].clamp(0.0, 1.0) * 255.0).round() as u8;
    pixels[at + 1] = (rgb[1].clamp(0.0, 1.0) * 255.0).round() as u8;
    pixels[at + 2] = (rgb[2].clamp(0.0, 1.0) * 255.0).round() as u8;
    pixels[at + 3] = 255;
}

fn non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// `rawloader` 的 8 个方向 → `image` 的 EXIF 方向（照着 1..=8 的编号走，不自己推）。
fn exif_orientation(orientation: rawloader::Orientation) -> Option<ExifOrientation> {
    let value = match orientation {
        rawloader::Orientation::Normal => 1,
        rawloader::Orientation::HorizontalFlip => 2,
        rawloader::Orientation::Rotate180 => 3,
        rawloader::Orientation::VerticalFlip => 4,
        rawloader::Orientation::Transpose => 5,
        rawloader::Orientation::Rotate90 => 6,
        rawloader::Orientation::Transverse => 7,
        rawloader::Orientation::Rotate270 => 8,
        rawloader::Orientation::Unknown => return None,
    };
    ExifOrientation::from_exif(value)
}

/// 像素来源：整数（绝大多数 RAW）或浮点（部分 DNG）。
enum Samples<'a> {
    Integer(&'a [u16]),
    Float(&'a [f32]),
}

impl Samples<'_> {
    fn len(&self) -> usize {
        match self {
            Samples::Integer(values) => values.len(),
            Samples::Float(values) => values.len(),
        }
    }

    fn get(&self, index: usize) -> f32 {
        match self {
            Samples::Integer(values) => values.get(index).copied().unwrap_or(0) as f32,
            Samples::Float(values) => values.get(index).copied().unwrap_or(0.0),
        }
    }
}

/// 黑电平 / 白电平 / 白平衡 / 相机→sRGB 矩阵。
struct ColorPipeline {
    black: [f32; 3],
    white: [f32; 3],
    gain: [f32; 3],
    matrix: [[f32; 3]; 3],
    float_data: bool,
}

impl ColorPipeline {
    fn new(image: &rawloader::RawImage) -> Self {
        let channel = |index: usize| match index {
            0 => 0,
            2 => 2,
            _ => 1,
        };
        let mut black = [0.0f32; 3];
        let mut white = [65535.0f32; 3];
        for c in 0..3 {
            black[c] = image.blacklevels[channel(c)] as f32;
            white[c] = image.whitelevels[channel(c)] as f32;
        }

        // 白平衡系数是「按相机通道」的倍数，绿为基准（dcraw 的做法）。
        let wb = image.wb_coeffs;
        let green = if wb[1].is_finite() && wb[1] > 0.0 { wb[1] } else { 1.0 };
        let mut gain = [1.0f32; 3];
        for c in 0..3 {
            let raw_gain = wb[channel(c)];
            if raw_gain.is_finite() && raw_gain > 0.0 {
                gain[c] = raw_gain / green;
            }
        }
        // 归一化到最大增益：否则强光下的红/蓝通道会先被削平，整体发白。
        let peak = gain[0].max(gain[1]).max(gain[2]).max(0.0001);
        for value in &mut gain {
            *value /= peak;
        }

        Self {
            black,
            white,
            gain,
            matrix: cam_to_srgb(&image.xyz_to_cam),
            float_data: matches!(image.data, rawloader::RawImageData::Float(_)),
        }
    }

    /// 传感器读数 → 0..1 的线性相机通道值。
    fn normalize(&self, value: f32, channel: usize) -> f32 {
        if self.float_data {
            // 浮点 DNG 已经是线性 0..1，黑电平没有意义。
            return value.max(0.0);
        }
        let span = (self.white[channel] - self.black[channel]).max(1.0);
        ((value - self.black[channel]) / span).max(0.0)
    }

    fn to_srgb(&self, cam: [f32; 3]) -> [f32; 3] {
        let balanced = [
            cam[0] * self.gain[0],
            cam[1] * self.gain[1],
            cam[2] * self.gain[2],
        ];
        let linear = apply3(&self.matrix, balanced);
        [encode_srgb(linear[0]), encode_srgb(linear[1]), encode_srgb(linear[2])]
    }
}

/// 相机 RGB → 线性 sRGB：`xyz_to_cam`（XYZ→相机）求逆得到 cam→XYZ，再乘 XYZ→sRGB。
///
/// 注意 `rawloader` 的一个坑：DNG **没有** `ColorMatrix1` 时它填的默认值是
/// 「sRGB→XYZ」而不是「XYZ→sRGB」（真机的 `color_matrix` 才是 dcraw 的
/// `cam_xyz`，也就是 XYZ→相机）。那份默认值再求一次逆就是「XYZ→sRGB」，
/// 连乘两遍会把整张图放大十二倍、绿色通道直接削成 0，所以这里先认一下它。
fn cam_to_srgb(xyz_to_cam: &[[f32; 3]; 4]) -> [[f32; 3]; 3] {
    let cam_matrix = [
        [xyz_to_cam[0][0], xyz_to_cam[0][1], xyz_to_cam[0][2]],
        [xyz_to_cam[1][0], xyz_to_cam[1][1], xyz_to_cam[1][2]],
        [xyz_to_cam[2][0], xyz_to_cam[2][1], xyz_to_cam[2][2]],
    ];
    // 标准 sRGB (D65)，dcraw 名称 `sRGB`。
    let xyz_to_srgb = [
        [3.2404542, -1.5371385, -0.4985314],
        [-0.9692660, 1.8760108, 0.0415560],
        [0.0556434, -0.2040259, 1.0572252],
    ];
    // sRGB 相机自身的「sRGB→XYZ」，也就是 rawloader 缺矩阵时的默认值。
    let srgb_to_xyz = [
        [0.412453, 0.357580, 0.180423],
        [0.212671, 0.715160, 0.072169],
        [0.019334, 0.119193, 0.950227],
    ];
    let is_default_srgb = (0..3).all(|row| {
        (0..3).all(|col| (cam_matrix[row][col] - srgb_to_xyz[row][col]).abs() < 5e-3)
    });
    let cam_to_xyz = if is_default_srgb {
        // 相机就是 sRGB：这份矩阵已经等于 cam→XYZ，别再求逆。
        cam_matrix
    } else {
        match invert3(&cam_matrix) {
            Some(inverse) => inverse,
            // 矩阵坏了就只做白平衡、不转色彩空间：颜色会偏，但至少不是黑图。
            None => {
                return [
                    [1.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0],
                    [0.0, 0.0, 1.0],
                ]
            }
        }
    };
    multiply3(&xyz_to_srgb, &cam_to_xyz)
}

fn multiply3(a: &[[f32; 3]; 3], b: &[[f32; 3]; 3]) -> [[f32; 3]; 3] {
    let mut out = [[0.0f32; 3]; 3];
    for row in 0..3 {
        for col in 0..3 {
            out[row][col] = (0..3).map(|k| a[row][k] * b[k][col]).sum();
        }
    }
    out
}

fn apply3(matrix: &[[f32; 3]; 3], value: [f32; 3]) -> [f32; 3] {
    [
        matrix[0][0] * value[0] + matrix[0][1] * value[1] + matrix[0][2] * value[2],
        matrix[1][0] * value[0] + matrix[1][1] * value[1] + matrix[1][2] * value[2],
        matrix[2][0] * value[0] + matrix[2][1] * value[1] + matrix[2][2] * value[2],
    ]
}

fn invert3(matrix: &[[f32; 3]; 3]) -> Option<[[f32; 3]; 3]> {
    let m = matrix;
    let determinant = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if !determinant.is_finite() || determinant.abs() < 1e-9 {
        return None;
    }
    let inv = 1.0 / determinant;
    Some([
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) * inv,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * inv,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * inv,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) * inv,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * inv,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * inv,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) * inv,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * inv,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * inv,
        ],
    ])
}

/// 线性 → sRGB 传递函数（分段，不是单纯 1/2.2）。
fn encode_srgb(value: f32) -> f32 {
    let value = value.max(0.0);
    if value <= 0.0031308 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

// ─────────────────────────────────────────── 内嵌 JPEG 预览
/// JPEG SOI 之后的第三个字节（`FFD8FF`）与 EOI 标记。
const JPEG_SOI: [u8; 3] = [0xFF, 0xD8, 0xFF];
const JPEG_EOI: [u8; 2] = [0xFF, 0xD9];

/// 找出所有「看似完整 JPEG」的字节区间。
///
/// 收集所有 SOI 起点与其后最近的 EOI。RAW 文件的 EXIF 段里常嵌套一张小缩略图，
/// 外层的大预览同样会被找到，最后按解码后的实际尺寸取最大即可。
fn jpeg_candidates(data: &[u8]) -> Vec<(usize, usize)> {
    let mut candidates = Vec::new();
    let mut index = 0;
    while index + 3 <= data.len() {
        if data[index..index + 3] == JPEG_SOI {
            // 找这个 SOI 之后最近的 EOI。
            let mut end = index + 3;
            while end + 2 <= data.len() {
                if data[end..end + 2] == JPEG_EOI {
                    break;
                }
                end += 1;
            }
            if end + 2 <= data.len() {
                candidates.push((index, end + 2));
            }
        }
        index += 1;
    }
    candidates
}

/// TIFF IFD 里拿到的元数据。
#[derive(Debug, Default)]
struct TiffMetadata {
    make: Option<String>,
    model: Option<String>,
    pixel_x: Option<u32>,
    pixel_y: Option<u32>,
}

fn read_u16(data: &[u8], offset: usize, little_endian: bool) -> Option<u16> {
    let bytes = data.get(offset..offset + 2)?;
    Some(if little_endian {
        u16::from_le_bytes([bytes[0], bytes[1]])
    } else {
        u16::from_be_bytes([bytes[0], bytes[1]])
    })
}

fn read_u32(data: &[u8], offset: usize, little_endian: bool) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(if little_endian {
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    } else {
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    })
}

/// 按 TIFF 类型取出条目值（只支持本项目用到的几种）。
fn entry_value(
    data: &[u8],
    entry_offset: usize,
    little_endian: bool,
) -> Option<(u16, u32, Vec<u8>)> {
    let tag = read_u16(data, entry_offset, little_endian)?;
    let kind = read_u16(data, entry_offset + 2, little_endian)?;
    let count = read_u32(data, entry_offset + 4, little_endian)? as usize;
    let value_field = entry_offset + 8;
    let size = match kind {
        1 | 2 | 6 | 7 => count,
        3 => count * 2,
        4 | 9 => count * 4,
        5 | 10 => count * 8,
        _ => return Some((tag, 0, Vec::new())),
    };
    let bytes = if size <= 4 {
        data.get(value_field..value_field + size)?.to_vec()
    } else {
        let pointer = read_u32(data, value_field, little_endian)? as usize;
        data.get(pointer..pointer + size)?.to_vec()
    };
    Some((tag, u32::from(kind), bytes))
}

fn ascii_value(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_matches(char::from(0)).trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn integer_value(bytes: &[u8], kind: u32, little_endian: bool) -> Option<u32> {
    match kind {
        3 if bytes.len() >= 2 => Some(if little_endian {
            u32::from(u16::from_le_bytes([bytes[0], bytes[1]]))
        } else {
            u32::from(u16::from_be_bytes([bytes[0], bytes[1]]))
        }),
        4 if bytes.len() >= 4 => read_u32(bytes, 0, little_endian),
        _ => None,
    }
}

/// 走 IFD 链拿元数据。任何一步失败都安静返回已收集到的部分 —— 元数据是锦上添花，
/// 预览图才是关键，不能因为它让整张图的缩略图失败。
fn parse_tiff_metadata(data: &[u8]) -> TiffMetadata {
    let mut metadata = TiffMetadata::default();

    // TIFF 系 RAW 的头：II/MM + 42（CR2/NEF/DNG/ARW 都是 TIFF，只是有些换了 magic）。
    let little_endian = match data.get(0..2) {
        Some([0x49, 0x49]) => true,
        Some([0x4D, 0x4D]) => false,
        _ => return metadata,
    };
    let Some(ifd0) = read_u32(data, 4, little_endian) else {
        return metadata;
    };

    let mut queue = vec![ifd0 as usize];
    let mut visited: Vec<usize> = Vec::new();
    // IFD0 + SubIFD + ExifIFD 三层足够覆盖真实相机的元数据布局。
    while let Some(offset) = queue.pop() {
        if offset < 8 || offset + 2 > data.len() || visited.contains(&offset) {
            continue;
        }
        visited.push(offset);
        let Some(entries) = read_u16(data, offset, little_endian) else {
            continue;
        };
        let count = entries as usize;
        if offset + 2 + count * 12 + 4 > data.len() {
            continue;
        }
        for index in 0..count {
            let entry_offset = offset + 2 + index * 12;
            let Some((tag, kind, bytes)) = entry_value(data, entry_offset, little_endian) else {
                continue;
            };
            match tag {
                0x010F => metadata.make = ascii_value(&bytes),
                0x0110 => metadata.model = ascii_value(&bytes),
                // EXIF 里的「真实像素尺寸」。RAW 的 EXIF 通常写的就是传感器尺寸；
                // 0x0100/0x0101（ImageWidth/ImageLength）在 SubIFD 里也是同一个数，
                // 取两者较大的那个，免得 EXIF 写的是预览尺寸。
                0xA002 => metadata.pixel_x = max_option(metadata.pixel_x, integer_value(&bytes, u32::from(kind), little_endian)),
                0xA003 => metadata.pixel_y = max_option(metadata.pixel_y, integer_value(&bytes, u32::from(kind), little_endian)),
                0x0100 => metadata.pixel_x = max_option(metadata.pixel_x, integer_value(&bytes, u32::from(kind), little_endian)),
                0x0101 => metadata.pixel_y = max_option(metadata.pixel_y, integer_value(&bytes, u32::from(kind), little_endian)),
                // SubIFD / ExifIFD：继续往下走
                0x014A | 0x8769 => {
                    let step = match u32::from(kind) {
                        3 => 2,
                        4 => 4,
                        _ => continue,
                    };
                    let mut position = 0;
                    while position + step <= bytes.len() {
                        if let Some(pointer) = integer_value(
                            &bytes[position..position + step],
                            u32::from(kind),
                            little_endian,
                        ) {
                            if pointer > 8 {
                                queue.push(pointer as usize);
                            }
                        }
                        position += step;
                    }
                }
                _ => {}
            }
        }
        // IFD 链的下一环
        let next = offset + 2 + count * 12;
        if let Some(pointer) = read_u32(data, next, little_endian) {
            if pointer > 8 {
                queue.push(pointer as usize);
            }
        }
    }

    metadata
}

fn max_option(current: Option<u32>, candidate: Option<u32>) -> Option<u32> {
    match (current, candidate) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, None) => a,
        (None, b) => b,
    }
}

/// 只读文件头拿 RAW 的传感器尺寸（不解码像素、不扫 JPEG）。
///
/// 导入阶段只需要宽高来布局卡片，以前这里会调 [`decode_preview`] —— 那要读整个
/// 文件并把每段 JPEG 都解一遍，一张 80 MB 的 NEF 要几百毫秒。
pub fn header_dimensions(source: &Path) -> Option<(u32, u32)> {
    use std::io::Read;
    const HEAD: usize = 1 << 20;
    let mut file = std::fs::File::open(source).ok()?;
    let mut head = Vec::with_capacity(HEAD);
    file.by_ref().take(HEAD as u64).read_to_end(&mut head).ok()?;
    let metadata = parse_tiff_metadata(&head);
    let width = metadata.pixel_x?;
    let height = metadata.pixel_y?;
    (width > 0 && height > 0).then_some((width, height))
}

/// 从 RAW 文件中提取内嵌预览图。
fn decode_preview(source: &Path) -> Result<RawImage, RawError> {
    let data = std::fs::read(source).map_err(|error| RawError::Io(error.to_string()))?;
    let metadata = parse_tiff_metadata(&data);

    let mut best: Option<(u32, u32, Vec<u8>)> = None;
    for (start, end) in jpeg_candidates(&data) {
        let blob = &data[start..end];
        let Ok(image) = image::load_from_memory_with_format(blob, image::ImageFormat::Jpeg) else {
            continue;
        };
        let area = u64::from(image.width()) * u64::from(image.height());
        let better = match &best {
            Some((width, height, _)) => area > u64::from(*width) * u64::from(*height),
            None => true,
        };
        if better {
            best = Some((image.width(), image.height(), image.to_rgba8().into_raw()));
        }
    }

    let Some((width, height, pixels)) = best else {
        return Err(RawError::NoPreview);
    };

    Ok(RawImage {
        width,
        height,
        full_width: metadata.pixel_x.filter(|value| *value > 0),
        full_height: metadata.pixel_y.filter(|value| *value > 0),
        make: metadata.make,
        model: metadata.model,
        pixels,
        native: false,
    })
}

impl RawImage {
    pub fn to_dynamic(&self) -> image::DynamicImage {
        let buffer = image::RgbaImage::from_raw(self.width, self.height, self.pixels.clone())
            .unwrap_or_else(|| image::RgbaImage::new(self.width.max(1), self.height.max(1)));
        image::DynamicImage::ImageRgba8(buffer)
    }

    /// 对外声明的分辨率：优先传感器尺寸，退回预览尺寸。
    pub fn declared_dimensions(&self) -> (u32, u32) {
        (
            self.full_width.unwrap_or(self.width),
            self.full_height.unwrap_or(self.height),
        )
    }

    /// 卡片/查看器上的来源说明。
    pub fn source_label(&self) -> &'static str {
        if self.native {
            "RAW 原生解码（传感器数据 · 半尺寸去马赛克）"
        } else {
            "RAW 内嵌 JPEG 预览（原生解码不可用）"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用 image crate 造一张真 JPEG，再塞进一个假 TIFF 头里当 RAW 样本。
    fn fake_raw_with_jpeg(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_fn(width, height, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        });
        let mut jpeg = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();

        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        data.extend_from_slice(&42u16.to_le_bytes());
        data.extend_from_slice(&8u32.to_le_bytes());
        // IFD0：2 个 ASCII 条目，一条内联（4 字节恰好塞进值字段）、
        // 一条走偏移（6 字节，超出值字段必须外置）。两条路径都要覆盖。
        // 布局：头 8 字节 + 计数 2 + 2×12 条目 + 下一 IFD 指针 4 = 38
        data.extend_from_slice(&2u16.to_le_bytes());
        // Make = "NIKON\0"（6 字节 → 外置，偏移 38）
        data.extend_from_slice(&0x010Fu16.to_le_bytes());
        data.extend_from_slice(&2u16.to_le_bytes()); // ASCII
        data.extend_from_slice(&6u32.to_le_bytes());
        data.extend_from_slice(&38u32.to_le_bytes());
        // Model = "Z 8\0"（4 字节 → 内联）
        data.extend_from_slice(&0x0110u16.to_le_bytes());
        data.extend_from_slice(&2u16.to_le_bytes());
        data.extend_from_slice(&4u32.to_le_bytes());
        data.extend_from_slice(b"Z 8\0");
        data.extend_from_slice(&0u32.to_le_bytes()); // 下一个 IFD
        data.extend_from_slice(b"NIKON\0");
        data.extend_from_slice(&jpeg);
        data
    }

    #[test]
    fn extracts_largest_embedded_jpeg() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sample.NEF");
        std::fs::write(&path, fake_raw_with_jpeg(64, 48)).unwrap();

        let raw = decode_preview(&path).unwrap();
        assert_eq!((raw.width, raw.height), (64, 48));
        assert_eq!(raw.make.as_deref(), Some("NIKON"));
        assert_eq!(raw.model.as_deref(), Some("Z 8"));
        assert_eq!(raw.pixels.len(), 64 * 48 * 4);
        assert!(!raw.native);
    }

    #[test]
    fn reports_missing_preview() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("broken.ARW");
        std::fs::write(&path, b"II*\x00\x08\x00\x00\x00no jpeg here at all").unwrap();
        assert!(matches!(decode_preview(&path), Err(RawError::NoPreview)));
    }

    #[test]
    fn declared_dimensions_prefer_sensor_size() {
        let image = RawImage {
            width: 100,
            height: 80,
            full_width: Some(8256),
            full_height: Some(5504),
            make: None,
            model: None,
            pixels: Vec::new(),
            native: true,
        };
        assert_eq!(image.declared_dimensions(), (8256, 5504));
    }

    #[test]
    fn tiff_parsing_survives_garbage() {
        // 非 TIFF 头：不 panic，只返回空元数据。
        let metadata = parse_tiff_metadata(b"not a tiff at all, just bytes");
        assert!(metadata.make.is_none());
        assert!(metadata.model.is_none());
    }

    #[test]
    fn jpeg_candidates_finds_nested_blob() {
        let mut data = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4, 0xFF, 0xD9];
        data.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0, 9, 9, 9, 0xFF, 0xD9]);
        let found = jpeg_candidates(&data);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0], (0, 10));
        assert_eq!(found[1], (10, 19));
    }

    #[test]
    fn srgb_gamma_is_piecewise() {
        assert!((encode_srgb(0.0) - 0.0).abs() < 1e-6);
        assert!((encode_srgb(1.0) - 1.0).abs() < 1e-6);
        // 线性 0.5 → sRGB 约 0.7354。
        assert!((encode_srgb(0.5) - 0.7354).abs() < 0.001);
    }

    #[test]
    fn matrix_inversion_round_trips() {
        let matrix = [
            [0.6724, 0.1754, 0.1305],
            [0.2616, 0.6944, 0.0440],
            [0.0086, 0.0784, 0.9130],
        ];
        let inverse = invert3(&matrix).expect("可逆");
        let identity = multiply3(&matrix, &inverse);
        for (row, values) in identity.iter().enumerate() {
            for (col, value) in values.iter().enumerate() {
                let expected = if row == col { 1.0 } else { 0.0 };
                assert!((value - expected).abs() < 0.001, "{row},{col} = {value}");
            }
        }
        // 退化矩阵必须返回 None，不能给出一堆 NaN 让整张图变黑。
        assert!(invert3(&[[0.0; 3]; 3]).is_none());
    }

    // ─────────────── 原生解码端到端：手工造一个未压缩的 RGGB DNG
    /// 造一个**最小但合法**的未压缩 DNG（TIFF 容器 + `DNGVersion` + 单 strip）。
    ///
    /// 只用测试，不对应任何真实厂商文件：R/G/B 三个通道填三种不同的读数，
    /// 用来验证「解出传感器数据 → 去马赛克 → 白平衡 → 色彩矩阵」这条链真的通了，
    /// 而不是又退回内嵌 JPEG 预览（那条约等于没测）。
    fn build_dng(width: usize, height: usize, mosaic: &[u16]) -> Vec<u8> {
        const MAKE: &[u8] = b"CUBBY\0";
        const MODEL: &[u8] = b"CUBBY DNG\0";
        let entries: usize = 13;
        let ifd_start = 8usize;
        let ifd_len = 2 + entries * 12 + 4;
        let make_at = ifd_start + ifd_len;
        let model_at = make_at + MAKE.len();
        let data_at = model_at + MODEL.len();

        let mut out = Vec::new();
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&(ifd_start as u32).to_le_bytes());
        out.extend_from_slice(&(entries as u16).to_le_bytes());

        let mut entry = |tag: u16, kind: u16, count: u32, value: [u8; 4]| {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&count.to_le_bytes());
            out.extend_from_slice(&value);
        };
        let long = |value: u32| value.to_le_bytes();
        let short = |value: u16| {
            let mut bytes = [0u8; 4];
            bytes[..2].copy_from_slice(&value.to_le_bytes());
            bytes
        };

        entry(0x0100, 4, 1, long(width as u32)); // ImageWidth
        entry(0x0101, 4, 1, long(height as u32)); // ImageLength
        entry(0x0102, 3, 1, short(16)); // BitsPerSample
        entry(0x0103, 3, 1, short(1)); // Compression = none
        entry(0x0106, 3, 1, short(32803)); // PhotometricInterpretation = CFA
        entry(0x010F, 2, MAKE.len() as u32, long(make_at as u32)); // Make
        entry(0x0110, 2, MODEL.len() as u32, long(model_at as u32)); // Model
        entry(0x0111, 4, 1, long(data_at as u32)); // StripOffsets
        entry(0x0115, 3, 1, short(1)); // SamplesPerPixel
        entry(0x0116, 4, 1, long(height as u32)); // RowsPerStrip
        entry(0x828E, 1, 4, [0, 1, 1, 2]); // CFAPattern = RGGB
        entry(0xC612, 1, 4, [1, 4, 0, 0]); // DNGVersion 1.4.0.0
        entry(0xC61D, 4, 1, long(65535)); // WhiteLevel
        out.extend_from_slice(&0u32.to_le_bytes()); // 没有下一个 IFD
        out.extend_from_slice(MAKE);
        out.extend_from_slice(MODEL);
        assert_eq!(out.len(), data_at);
        for value in mosaic {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    /// RGGB 马赛克：按位置填 R/G/B 三档读数，其余为 0。
    fn rggb_mosaic(width: usize, height: usize) -> Vec<u16> {
        (0..width * height)
            .map(|index| {
                let x = index % width;
                let y = index / width;
                match (y % 2, x % 2) {
                    (0, 0) => 60000, // R
                    (1, 1) => 20000, // B
                    _ => 30000,      // G
                }
            })
            .collect()
    }


    #[test]
    fn decodes_sensor_data_instead_of_preview() {
        let width = 16;
        let height = 12;
        let dng = build_dng(width, height, &rggb_mosaic(width, height));
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("native.dng");
        std::fs::write(&path, &dng).unwrap();

        let raw = decode_native(&path, 512).expect("原生解码应当成功");
        assert!(raw.native, "必须是传感器数据，不是内嵌预览");
        // 半尺寸：16×12 → 8×6
        assert_eq!((raw.width, raw.height), (8, 6));
        assert_eq!(raw.declared_dimensions(), (width as u32, height as u32));

        // 三档读数经白平衡（无 AsShotNeutral → 系数全 1）与 sRGB 曲线后仍应 R > G > B。
        let pixel = |x: u32, y: u32| {
            let at = ((y * raw.width + x) * 4) as usize;
            [raw.pixels[at], raw.pixels[at + 1], raw.pixels[at + 2], raw.pixels[at + 3]]
        };
        for (x, y) in [(0, 0), (7, 5), (3, 2)] {
            let [r, g, b, a] = pixel(x, y);
            assert_eq!(a, 255);
            assert!(r > g && g > b, "({x},{y}) = {r},{g},{b}");
            assert!(r > 200, "红通道应当接近饱和，实际 {r}");
        }
    }

    #[test]
    fn header_dimensions_reads_tiff_without_decoding() {
        let width = 640;
        let height = 480;
        let dng = build_dng(width, height, &rggb_mosaic(width, height));
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("head.dng");
        std::fs::write(&path, dng).unwrap();
        assert_eq!(header_dimensions(&path), Some((width as u32, height as u32)));
    }

    #[test]
    fn unknown_mosaic_falls_back_to_preview() {
        // 没有内嵌 JPEG、又不是 2×2 拜耳：两个入口都必须给出**具体原因**，
        // 不能悄悄返回一张空白图。
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("weird.dng");
        std::fs::write(&path, b"II*\x00\x08\x00\x00\x00\x00\x00").unwrap();
        let error = decode_best(&path, 512).unwrap_err();
        assert!(matches!(error, RawError::Decode(_)), "{error}");
        assert!(error.to_string().contains("原生解码失败"));
    }
}
