//! LUT（`.cube`）解析与套用。
//!
//! 目的只有一个：让用户在素材列表里就能看出一个 LUT 会把画面变成什么样。
//! 做法是把**内置的参考图**刷上这个 LUT —— 参考图是人像（肤色 + 红帽 + 蓝牛仔
//! + 绿松 + 中性黑），色相齐全，偏色与对比变化一眼可见。
//!
//! 支持 3D LUT（`LUT_3D_SIZE`）和 1D LUT（`LUT_1D_SIZE`）。
//!
//! 数据顺序按 Adobe 规范：**R 变化最快，然后 G，最后 B**，也就是
//! `index = b * N * N + g * N + r`。顺序搞反不会报错，只会让画面莫名其妙地偏色，
//! 所以 `tests::keeps_the_cube_axis_order` 专门盯着这一点。

use std::path::Path;
use std::sync::OnceLock;

use image::{DynamicImage, Rgba, RgbaImage};



/// 参考图的长边。查看器与缩略图都从它缩，保证两边看到的是同一张图。
pub const REFERENCE_EDGE: u32 = 900;

/// LUT 读不出来 / 用不了的原因。
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum LutError {
    #[error("读不了这个文件：{0}")]
    Io(String),
    #[error("{0}")]
    Parse(String),
    #[error("{0}")]
    Unsupported(String),
}

/// 表的形状。
#[derive(Debug, Clone)]
enum Table {
    /// `LUT_3D_SIZE N`：N³ 个采样点，R 变化最快。
    Cube { size: usize, data: Vec<[f32; 3]> },
    /// `LUT_1D_SIZE N`：N 行，每行是 [R 曲线, G 曲线, B 曲线] 同一位置的采样。
    Ramp { size: usize, data: Vec<[f32; 3]> },
}

/// 一个解析好的 LUT。
#[derive(Debug, Clone)]
pub struct Lut {
    /// 文件里 `TITLE "..."` 写的内容（多数导出器都会写）。
    pub title: Option<String>,
    /// 输入范围。`.cube` 里由 `DOMAIN_MIN` / `DOMAIN_MAX` 给出，默认 0–1。
    pub domain_min: [f32; 3],
    pub domain_max: [f32; 3],
    table: Table,
}

impl Lut {
    /// 采样边长（3D）或采样点数（1D）。
    pub fn size(&self) -> usize {
        match &self.table {
            Table::Cube { size, .. } | Table::Ramp { size, .. } => *size,
        }
    }

    pub fn is_3d(&self) -> bool {
        matches!(self.table, Table::Cube { .. })
    }

    /// 给界面用的一行说明，例如 `33³ · 输入 0–1`。
    pub fn summary(&self) -> String {
        let shape = if self.is_3d() {
            format!("{}³", self.size())
        } else {
            format!("1D × {}", self.size())
        };
        let uniform = self.domain_min[0] == self.domain_min[1]
            && self.domain_min[1] == self.domain_min[2]
            && self.domain_max[0] == self.domain_max[1]
            && self.domain_max[1] == self.domain_max[2];
        let domain = if uniform {
            format!(
                "输入 {}–{}",
                trim_float(self.domain_min[0]),
                trim_float(self.domain_max[0])
            )
        } else {
            "输入范围逐通道不同".to_string()
        };
        format!("{shape} · {domain}")
    }

    /// 查表。输入是 0–1 的线性值（domain 之外的会被夹住）。
    pub fn sample(&self, input: [f32; 3]) -> [f32; 3] {
        let t = [
            normalize(input[0], self.domain_min[0], self.domain_max[0]),
            normalize(input[1], self.domain_min[1], self.domain_max[1]),
            normalize(input[2], self.domain_min[2], self.domain_max[2]),
        ];
        match &self.table {
            Table::Cube { size, data } => cube_sample(*size, data, t),
            Table::Ramp { size, data } => ramp_sample(*size, data, t),
        }
    }

    /// 整张图刷一遍。alpha 原样保留。
    pub fn apply(&self, image: &RgbaImage) -> RgbaImage {
        let (width, height) = image.dimensions();
        let mut out = RgbaImage::new(width, height);
        for (x, y, pixel) in image.enumerate_pixels() {
            let mapped = self.sample([
                f32::from(pixel[0]) / 255.0,
                f32::from(pixel[1]) / 255.0,
                f32::from(pixel[2]) / 255.0,
            ]);
            out.put_pixel(
                x,
                y,
                Rgba([
                    to_byte(mapped[0]),
                    to_byte(mapped[1]),
                    to_byte(mapped[2]),
                    pixel[3],
                ]),
            );
        }
        out
    }
}

// ---------------------------------------------------------------- 查表

/// 3D 表的三线性插值。
///
/// 索引顺序是 `(b, g, r)`：R 走得最快。反过来的话红蓝会互换，
/// 而且因为是连续渐变，肉眼看更像「白平衡错了」而不是「读错了」。
fn cube_sample(size: usize, data: &[[f32; 3]], t: [f32; 3]) -> [f32; 3] {
    if size < 2 || data.len() < size * size * size {
        return t;
    }
    let last = (size - 1) as f32;
    let mut base = [0usize; 3];
    let mut frac = [0.0f32; 3];
    for axis in 0..3 {
        let coord = t[axis] * last;
        let low = coord.floor().max(0.0).min(last - 1.0);
        base[axis] = low as usize;
        frac[axis] = coord - low;
    }
    let at = |r: usize, g: usize, b: usize| data[(b * size + g) * size + r];

    let (r0, g0, b0) = (base[0], base[1], base[2]);
    let (fr, fg, fb) = (frac[0], frac[1], frac[2]);

    let mut out = [0.0f32; 3];
    for channel in 0..3 {
        let c000 = at(r0, g0, b0)[channel];
        let c100 = at(r0 + 1, g0, b0)[channel];
        let c010 = at(r0, g0 + 1, b0)[channel];
        let c110 = at(r0 + 1, g0 + 1, b0)[channel];
        let c001 = at(r0, g0, b0 + 1)[channel];
        let c101 = at(r0 + 1, g0, b0 + 1)[channel];
        let c011 = at(r0, g0 + 1, b0 + 1)[channel];
        let c111 = at(r0 + 1, g0 + 1, b0 + 1)[channel];

        let c00 = c000 + (c100 - c000) * fr;
        let c10 = c010 + (c110 - c010) * fr;
        let c01 = c001 + (c101 - c001) * fr;
        let c11 = c011 + (c111 - c011) * fr;
        let c0 = c00 + (c10 - c00) * fg;
        let c1 = c01 + (c11 - c01) * fg;
        out[channel] = c0 + (c1 - c0) * fb;
    }
    out
}

/// 1D 表：三条独立曲线，各自只取自己那一分量。
fn ramp_sample(size: usize, data: &[[f32; 3]], t: [f32; 3]) -> [f32; 3] {
    if size < 2 || data.len() < size {
        return t;
    }
    let mut out = [0.0f32; 3];
    for channel in 0..3 {
        let coord = t[channel] * (size - 1) as f32;
        let low = coord.floor().max(0.0).min((size - 2) as f32);
        let index = low as usize;
        let frac = coord - low;
        let a = data[index][channel];
        let b = data[index + 1][channel];
        out[channel] = a + (b - a) * frac;
    }
    out
}

fn normalize(value: f32, min: f32, max: f32) -> f32 {
    if !(max > min) {
        return value.clamp(0.0, 1.0);
    }
    ((value - min) / (max - min)).clamp(0.0, 1.0)
}

fn to_byte(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn trim_float(value: f32) -> String {
    let text = format!("{value:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

// ---------------------------------------------------------------- 解析

/// 单个 LUT 文件的大小上限。
///
/// 65³ 的 `.cube` 光是文本就 7 MB 上下（DaVinci 的 65 点预设很常见），所以
/// 阈值不能按「几 MB 的图」来定；64 MB 只拦明显不是 LUT 的东西。
const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// 采样的边长上限。128³ 已经是 200 万行，再多就纯属拿内存开玩笑。
const MAX_SIZE: usize = 128;

/// 读文件并解析。
pub fn parse_file(path: &Path) -> Result<Lut, LutError> {
    let meta = std::fs::metadata(path).map_err(|error| LutError::Io(error.to_string()))?;
    if meta.len() > MAX_BYTES {
        return Err(LutError::Unsupported(format!(
            "文件有 {:.0} MB，超过 {} MB 的 LUT 不解析（可能不是调色用的）",
            meta.len() as f64 / (1024.0 * 1024.0),
            MAX_BYTES / (1024 * 1024)
        )));
    }
    let text = std::fs::read_to_string(path).map_err(|error| LutError::Io(error.to_string()))?;
    parse_text(&text)
}

/// 解析 `.cube` 文本。
pub fn parse_text(text: &str) -> Result<Lut, LutError> {
    let mut title: Option<String> = None;
    let mut cube_size: Option<usize> = None;
    let mut ramp_size: Option<usize> = None;
    let mut domain_min = [0.0f32; 3];
    let mut domain_max = [1.0f32; 3];
    let mut data: Vec<[f32; 3]> = Vec::new();

    for (index, raw) in text.lines().enumerate() {
        let line_no = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // 用 split_once 取「第一个词 + 余下全文」，TITLE 后面可能带空格。
        let (head, rest) = match line.split_once(char::is_whitespace) {
            Some((head, rest)) => (head, rest.trim()),
            None => (line, ""),
        };
        match head.to_ascii_uppercase().as_str() {
            "TITLE" => {
                let value = rest.trim_matches('"').trim();
                if !value.is_empty() {
                    title = Some(value.to_string());
                }
                continue;
            }
            "LUT_3D_SIZE" => {
                cube_size = Some(read_size(rest, line_no)?);
                continue;
            }
            "LUT_1D_SIZE" => {
                ramp_size = Some(read_size(rest, line_no)?);
                continue;
            }
            "DOMAIN_MIN" => {
                domain_min = read_triple(rest, line_no)?;
                continue;
            }
            "DOMAIN_MAX" => {
                domain_max = read_triple(rest, line_no)?;
                continue;
            }
            _ => {}
        }

        // 数据行必须以数字开头。不认识的键（有的导出器会写 LUT_3D_INPUT_RANGE、
        // LUT_3D_INPUT_RANGE 之类的扩展头）宽容跳过，不要因此让整个文件读不出来。
        if head.parse::<f32>().is_err() {
            continue;
        }
        let triple = read_triple(line, line_no)?;
        data.push(triple);
    }

    let table = match (cube_size, ramp_size) {
        (Some(_), Some(_)) => {
            return Err(LutError::Parse(
                "同时写了 LUT_3D_SIZE 和 LUT_1D_SIZE，不知道该按哪个读".to_string(),
            ))
        }
        (Some(size), None) => {
            if size < 2 {
                return Err(LutError::Parse(format!("LUT_3D_SIZE 是 {size}，至少要 2")));
            }
            if size > MAX_SIZE {
                return Err(LutError::Unsupported(format!(
                    "LUT_3D_SIZE 是 {size}，超过上限 {MAX_SIZE}"
                )));
            }
            let expected = size * size * size;
            if data.len() != expected {
                return Err(LutError::Parse(format!(
                    "LUT_3D_SIZE 是 {size}，应该有 {expected} 行数据，实际 {} 行",
                    data.len()
                )));
            }
            Table::Cube { size, data }
        }
        (None, Some(size)) => {
            if size < 2 {
                return Err(LutError::Parse(format!("LUT_1D_SIZE 是 {size}，至少要 2")));
            }
            if size > MAX_SIZE {
                return Err(LutError::Unsupported(format!(
                    "LUT_1D_SIZE 是 {size}，超过上限 {MAX_SIZE}"
                )));
            }
            if data.len() != size {
                return Err(LutError::Parse(format!(
                    "LUT_1D_SIZE 是 {size}，应该有 {size} 行数据，实际 {} 行",
                    data.len()
                )));
            }
            Table::Ramp { size, data }
        }
        (None, None) => {
            // 没有任何尺寸声明：有的 `.cube` 干脆省略，按行数反推成 3D。
            let count = data.len() as f64;
            let guessed = count.cbrt().round() as usize;
            if guessed >= 2 && guessed * guessed * guessed == data.len() {
                Table::Cube {
                    size: guessed,
                    data,
                }
            } else {
                return Err(LutError::Parse(
                    "文件里没有 LUT_3D_SIZE / LUT_1D_SIZE，数据行数也推不出表的大小"
                        .to_string(),
                ));
            }
        }
    };

    Ok(Lut {
        title,
        domain_min,
        domain_max,
        table,
    })
}

fn read_size(rest: &str, line_no: usize) -> Result<usize, LutError> {
    rest.split_whitespace()
        .next()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| LutError::Parse(format!("第 {line_no} 行的尺寸不是一个正整数")))
}

fn read_triple(text: &str, line_no: usize) -> Result<[f32; 3], LutError> {
    let mut values = [0.0f32; 3];
    let mut count = 0usize;
    for token in text.split_whitespace() {
        if count == 3 {
            break;
        }
        let value = token.parse::<f32>().map_err(|_| {
            LutError::Parse(format!("第 {line_no} 行有个不是数字的东西：{token}"))
        })?;
        values[count] = value;
        count += 1;
    }
    if count != 3 {
        return Err(LutError::Parse(format!(
            "第 {line_no} 行只有 {count} 个数字，要 3 个"
        )));
    }
    Ok(values)
}

// ---------------------------------------------------------------- 参考图

/// 内置参考图（第一次用时才解码）。
pub fn reference() -> &'static DynamicImage {
    static REFERENCE: OnceLock<DynamicImage> = OnceLock::new();
    REFERENCE.get_or_init(|| {
        DynamicImage::ImageRgba8(RgbaImage::from_fn(900, 600, |x,y| {
            let v = (x * 255 / 899) as u8;
            Rgba(match y/100 {
                0 => [v,v,v,255], 1 => [v,0,0,255], 2 => [0,v,0,255],
                3 => [0,0,v,255], 4 => [v,v/2,v/3,255], _ => [255-v,v,255,255],
            })
        }))
    })
}

/// 用户换过的参考图（`None` = 用内置那张）。
///
/// 单独放在 crate 里而不是塞进 `Preview` 参数：卡片缩略图、悬停对比、查看器
/// 三条路径都要用它，而且它们跑在不同线程上 —— 走全局比到处传参省事，
/// 换图时主程序调一次 [`set_custom_reference`] 就全库同步。
static CUSTOM_REFERENCE: std::sync::RwLock<Option<std::sync::Arc<DynamicImage>>> =
    std::sync::RwLock::new(None);

/// 换参考图（`None` = 恢复内置）。传进来的图建议已经缩到 [`REFERENCE_EDGE`] 以内。
pub fn set_custom_reference(image: Option<DynamicImage>) {
    let mut lock = CUSTOM_REFERENCE.write().unwrap_or_else(|poison| poison.into_inner());
    *lock = image.map(std::sync::Arc::new);
}

/// 当前生效的参考图（自定义优先，否则内置）。
///
/// 返回 `Arc` 是为了避免每次预览都深拷贝一张 900×600 的图。
pub fn reference_arc() -> std::sync::Arc<DynamicImage> {
    if let Some(custom) = CUSTOM_REFERENCE
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone()
    {
        return custom;
    }
    static BUILTIN: OnceLock<std::sync::Arc<DynamicImage>> = OnceLock::new();
    BUILTIN.get_or_init(|| std::sync::Arc::new(reference().clone())).clone()
}

/// 当前有没有换成自定义参考图。
pub fn has_custom_reference() -> bool {
    CUSTOM_REFERENCE
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .is_some()
}

/// 参考图刷上 LUT 的结果，长边不超过 `max_edge`。
pub fn preview(lut: &Lut, max_edge: u32) -> DynamicImage {
    let base = reference_arc().to_rgba8();
    shrink(DynamicImage::ImageRgba8(lut.apply(&base)), max_edge)
}

/// 原图与套用后的图，尺寸一致 —— 查看器并排对比用。
pub fn preview_pair(lut: &Lut, max_edge: u32) -> (DynamicImage, DynamicImage) {
    let base = reference_arc().to_rgba8();
    let original = shrink(DynamicImage::ImageRgba8(base.clone()), max_edge);
    let mapped = shrink(DynamicImage::ImageRgba8(lut.apply(&base)), max_edge);
    (original, mapped)
}

fn shrink(image: DynamicImage, max_edge: u32) -> DynamicImage {
    if max_edge == 0 {
        return image;
    }
    let longest = image.width().max(image.height());
    if longest <= max_edge {
        return image;
    }
    image.resize(max_edge, max_edge, image::imageops::FilterType::Lanczos3)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2³ 的恒等 LUT，按 .cube 顺序排（R 最快）。
    fn identity_cube() -> String {
        let mut text = String::from("LUT_3D_SIZE 2\n");
        for b in 0..2 {
            for g in 0..2 {
                for r in 0..2 {
                    text.push_str(&format!("{r} {g} {b}\n"));
                }
            }
        }
        text
    }

    #[test]
    fn parses_a_minimal_3d_cube() {
        let lut = parse_text(&identity_cube()).expect("应该能读");
        assert_eq!(lut.size(), 2);
        assert!(lut.is_3d());
        assert_eq!(lut.domain_min, [0.0, 0.0, 0.0]);
        assert_eq!(lut.domain_max, [1.0, 1.0, 1.0]);
    }

    /// 轴顺序必须与 .cube 规范一致：R 变得最快。
    /// 顺序错了不会报错，只会让整张图红蓝互换 —— 这类 bug 只能靠测试盯着。
    #[test]
    fn keeps_the_cube_axis_order() {
        // 输出 = (b, g, r)：红蓝互换。
        let mut text = String::from("LUT_3D_SIZE 2\n");
        for b in 0..2 {
            for g in 0..2 {
                for r in 0..2 {
                    text.push_str(&format!("{b} {g} {r}\n"));
                }
            }
        }
        let lut = parse_text(&text).unwrap();
        // 纯红输入应该变成纯蓝。
        let mapped = lut.sample([1.0, 0.0, 0.0]);
        assert!((mapped[0]).abs() < 1e-6, "红通道被改写了：{mapped:?}");
        assert!((mapped[2] - 1.0).abs() < 1e-6, "红没有换到蓝：{mapped:?}");
        // 纯蓝输入应该变成纯红。
        let mapped = lut.sample([0.0, 0.0, 1.0]);
        assert!((mapped[0] - 1.0).abs() < 1e-6, "蓝没有换到红：{mapped:?}");
        assert!((mapped[2]).abs() < 1e-6, "蓝通道被改写了：{mapped:?}");
    }

    #[test]
    fn identity_cube_leaves_colors_alone() {
        let lut = parse_text(&identity_cube()).unwrap();
        for value in [0.0f32, 0.25, 0.5, 0.75, 1.0] {
            let mapped = lut.sample([value, value, value]);
            for channel in mapped {
                assert!((channel - value).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn domain_shifts_the_lookup() {
        // 输入 0.5–1.0 映射到表的全程：0.5 处应取到表头。
        let text = format!(
            "DOMAIN_MIN 0.5 0.5 0.5\nDOMAIN_MAX 1 1 1\n{}",
            identity_cube()
        );
        let lut = parse_text(&text).unwrap();
        let mapped = lut.sample([0.5, 0.5, 0.5]);
        for channel in mapped {
            assert!(channel.abs() < 1e-6, "0.5 应该落到表头：{mapped:?}");
        }
        // 低于 domain 的输入被夹在表头，不会跑到表外去。
        let clamped = lut.sample([0.0, 0.0, 0.0]);
        for channel in clamped {
            assert!(channel.abs() < 1e-6);
        }
    }

    #[test]
    fn reports_a_clear_error_when_row_count_is_wrong() {
        let text = "LUT_3D_SIZE 2\n0 0 0\n0 0 1\n";
        let error = parse_text(text).unwrap_err();
        assert!(error.to_string().contains("8 行"), "错误信息要说清差多少：{error}");
    }

    #[test]
    fn parses_a_1d_ramp() {
        // 三条曲线：R 反转、G 原样、B 反转。
        let text = "LUT_1D_SIZE 2\n1 0 1\n0 1 0\n";
        let lut = parse_text(text).unwrap();
        assert!(!lut.is_3d());
        assert_eq!(lut.size(), 2);
        let mapped = lut.sample([0.0, 0.0, 0.0]);
        assert!((mapped[0] - 1.0).abs() < 1e-6, "R 应该被反转：{mapped:?}");
        assert!(mapped[1].abs() < 1e-6, "G 不该动：{mapped:?}");
        assert!((mapped[2] - 1.0).abs() < 1e-6, "B 应该被反转：{mapped:?}");
    }

    #[test]
    fn skips_unknown_header_keys() {
        let text = format!("LUT_3D_INPUT_RANGE 0 1\n{}", identity_cube());
        let lut = parse_text(&text).expect("未知的头不能拖垮整个文件");
        assert_eq!(lut.size(), 2);
    }

    #[test]
    fn reads_the_title() {
        let text = format!("TITLE \"Warm Film Look\"\n{}", identity_cube());
        let lut = parse_text(&text).unwrap();
        assert_eq!(lut.title.as_deref(), Some("Warm Film Look"));
    }

    #[test]
    fn applies_to_every_pixel_and_keeps_alpha() {
        let mut text = String::from("LUT_3D_SIZE 2\n");
        for _b in 0..2 {
            for _g in 0..2 {
                for _r in 0..2 {
                    text.push_str("1 0 0\n");
                }
            }
        }
        let lut = parse_text(&text).unwrap();
        let mut image = RgbaImage::new(3, 2);
        for (x, _y, pixel) in image.enumerate_pixels_mut() {
            *pixel = Rgba([10 * x as u8, 20, 30, 128]);
        }
        let out = lut.apply(&image);
        assert_eq!(out.dimensions(), (3, 2));
        for pixel in out.pixels() {
            assert_eq!(pixel, &Rgba([255, 0, 0, 128]), "alpha 必须原样保留");
        }
    }

    #[test]
    fn the_reference_image_is_decodable() {
        let image = reference();
        assert_eq!(image.width(), 900);
        assert_eq!(image.height(), 600);
    }

    #[test]
    fn preview_follows_the_requested_edge() {
        let lut = parse_text(&identity_cube()).unwrap();
        let small = preview(&lut, 448);
        assert_eq!(small.width().max(small.height()), 448);
        let (original, mapped) = preview_pair(&lut, 300);
        assert_eq!(
            (original.width(), original.height()),
            (mapped.width(), mapped.height())
        );
    }

    #[test]
    fn rejects_missing_rows() {
        // 声明的尺寸对不上实际行数 → 读不出来，不能假装正常。
        let text = "LUT_1D_SIZE 4\n0 0 0\n1 1 1\n";
        assert!(parse_text(text).is_err());
    }
}

#[cfg(test)]
mod custom_reference_tests {
    use super::*;

    /// 自定义参考图必须真的顶替内置那张，恢复默认后又能回到 900×600。
    ///
    /// 全局状态是进程级的，所以这一个测试里按顺序做完再恢复，别留尾巴。
    #[test]
    fn custom_reference_replaces_and_restores() {
        assert!(!has_custom_reference(), "其它测试不该留下自定义参考图");
        let builtin = reference_arc();
        assert_eq!((builtin.width(), builtin.height()), (900, 600));

        let custom = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(400, 100, image::Rgba([10, 20, 30, 255])));
        set_custom_reference(Some(custom));
        assert!(has_custom_reference());
        let now = reference_arc();
        assert_eq!((now.width(), now.height()), (400, 100));
        // 预览跟着换：尺寸由新参考图决定（长边缩到 200）。
        let mut text = String::from("LUT_3D_SIZE 2\n");
        for b in 0..2 {
            for g in 0..2 {
                for r in 0..2 {
                    text.push_str(&format!("{r} {g} {b}\n"));
                }
            }
        }
        let lut = parse_text(&text).expect("恒等 LUT 该能解析");
        let preview = preview(&lut, 200);
        assert_eq!((preview.width(), preview.height()), (200, 50));

        set_custom_reference(None);
        assert!(!has_custom_reference());
        let again = reference_arc();
        assert_eq!((again.width(), again.height()), (900, 600));
    }
}