//! 终端输出。
//!
//! 自己算显示宽度而不是用 `chars().count()`：中日韩字符在等宽终端里占两列，
//! 用字符数对齐会让含中文文件名的表格彻底错位 —— 这在本工具的主要使用场景
//! （中文素材库）里是高频情况，必须处理。

use serpent_core::Asset;

/// 单个字符的终端显示宽度。
fn char_width(character: char) -> usize {
    let code = character as u32;
    // 组合附加符号不占位。
    if (0x0300..=0x036F).contains(&code) {
        return 0;
    }
    let wide = matches!(code,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD
    );
    if wide {
        2
    } else {
        1
    }
}

pub fn display_width(value: &str) -> usize {
    value.chars().map(char_width).sum()
}

/// 按显示宽度左侧补齐。
fn pad(value: &str, width: usize) -> String {
    let current = display_width(value);
    if current >= width {
        value.to_string()
    } else {
        format!("{value}{}", " ".repeat(width - current))
    }
}

/// 按显示宽度截断，超长时用 `…` 收尾。
fn truncate(value: &str, max_width: usize) -> String {
    if display_width(value) <= max_width {
        return value.to_string();
    }
    let mut result = String::new();
    let mut used = 0;
    for character in value.chars() {
        let step = char_width(character);
        // 留一列给省略号。
        if used + step > max_width.saturating_sub(1) {
            break;
        }
        result.push(character);
        used += step;
    }
    result.push('…');
    result
}

/// 人类可读的字节数。用 1024 进制（与文件管理器一致）。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// 带千位分隔的整数。
pub fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut result = String::new();
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            result.push(',');
        }
        result.push(character);
    }
    result
}

/// 打印资产表格。
pub fn print_asset_table(assets: &[Asset]) {
    if assets.is_empty() {
        println!("（没有匹配的资产）");
        return;
    }

    let name_width = 40;
    println!(
        "{} {} {} {} {} {}",
        pad("类型", 8),
        pad("名称", name_width),
        pad("尺寸", 12),
        pad("评分", 4),
        pad("标签", 18),
        "路径"
    );
    println!("{}", "-".repeat(110));

    for asset in assets {
        let dimensions = match (asset.width, asset.height) {
            (Some(width), Some(height)) => format!("{width}×{height}"),
            _ => format_bytes(asset.byte_size),
        };
        let rating = match asset.rating {
            0 => "-".to_string(),
            value => "★".repeat(value as usize),
        };
        let tags = if asset.tags.is_empty() {
            "-".to_string()
        } else {
            asset.tags.join(",")
        };
        let name = if asset.is_trashed() {
            format!("[废纸篓] {}", asset.display_name)
        } else {
            asset.display_name.clone()
        };

        println!(
            "{} {} {} {} {} {}",
            pad(asset.media_type.as_str(), 8),
            pad(&truncate(&name, name_width), name_width),
            pad(&dimensions, 12),
            pad(&rating, 4),
            pad(&truncate(&tags, 18), 18),
            asset.relative_path
        );
    }
}

/// 打印 `键: 值` 形式的清单，键按显示宽度对齐。
pub fn print_pairs(pairs: &[(String, String)]) {
    let width = pairs
        .iter()
        .map(|(key, _)| display_width(key))
        .max()
        .unwrap_or(0);
    for (key, value) in pairs {
        println!("{}  {}", pad(key, width), value);
    }
}

/// 打印一节标题。
pub fn print_section(title: &str) {
    println!("\n{title}");
    println!("{}", "-".repeat(display_width(title).max(20)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_counts_as_two_columns() {
        assert_eq!(display_width("hero"), 4);
        assert_eq!(display_width("英雄"), 4);
        assert_eq!(display_width("hero英雄"), 8);
        // 全角标点同样是双宽。
        assert_eq!(display_width("，"), 2);
    }

    #[test]
    fn truncation_respects_display_width() {
        assert_eq!(truncate("hero", 10), "hero");
        // 4 列宽只能放下 1 个汉字加省略号。
        assert_eq!(truncate("英雄素材", 4), "英…");
    }

    #[test]
    fn bytes_use_binary_units() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1024 * 1024 * 3 / 2), "1.5 MB");
    }

    #[test]
    fn counts_get_thousand_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(12_345_678), "12,345,678");
    }
}
