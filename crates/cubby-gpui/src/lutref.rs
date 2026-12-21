//! LUT 参考图的读取（`.cube` 卡片预览、悬停对比、查看器共用一张图）。
//!
//! 单独成一个模块是为了能写单元测试：`main.rs` 是 crate 根，`#[test]` 在根上
//! 展开会踩到 rustc 的递归上限（本项目已经踩过一次），所以逻辑放子模块。

/// 读一张用户选来当 LUT 参考图的图片，长边缩到 [`serpent_lut::REFERENCE_EDGE`] 以内。
///
/// 太大没意义：查看器最多按 1200 出图，900 和内置那张同档，还能省内存。
pub fn load(path: &std::path::Path) -> Option<image::DynamicImage> {
    let image = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let edge = serpent_lut::REFERENCE_EDGE;
    Some(if image.width().max(image.height()) > edge {
        image.resize(edge, edge, image::imageops::FilterType::Lanczos3)
    } else {
        image
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_image(width: u32, height: u32, tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("cubby-lutref-{}-{tag}.png", std::process::id()));
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([90, 120, 150, 255]));
        image.save(&path).unwrap();
        path
    }

    #[test]
    fn big_image_is_scaled_to_the_reference_edge() {
        let path = temp_image(2000, 1000, "big");
        let image = load(&path).expect("应该能读");
        // 长边压到 900，比例保持 2:1。
        assert_eq!((image.width(), image.height()), (900, 450));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn small_image_is_left_alone() {
        let path = temp_image(320, 200, "small");
        let image = load(&path).expect("应该能读");
        assert_eq!((image.width(), image.height()), (320, 200));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn unreadable_file_returns_none_instead_of_panicking() {
        let path = std::env::temp_dir().join(format!("cubby-lutref-{}-bad.lut", std::process::id()));
        std::fs::write(&path, b"not an image").unwrap();
        assert!(load(&path).is_none());
        std::fs::remove_file(&path).ok();
    }
}
