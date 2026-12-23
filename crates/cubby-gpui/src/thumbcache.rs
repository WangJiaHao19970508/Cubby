//! 缩略图磁盘缓存键。
//!
//! 单独成模块是为了能写单元测试（`main.rs` 是 crate 根，`#[test]` 在根上展开会
//! 踩 rustc 的递归上限）。算法必须和 `request_thumb` 里生成缓存时用的完全一致，
//! 否则换参考图之后旧缓存还会被命中。

/// 缓存键：只看「路径 + 大小 + 修改时间」，`.cube` 再混进参考图指纹。
///
/// 不读内容哈希：一次目录扫描要算上百个，读整份文件太慢。
///
/// `lut_token` 只对 `.cube` 生效：LUT 的缩略图是「参考图刷了 LUT」，参考图一换，
/// 同一个 `.cube` 的产出就变了 —— 键里不带它，换完图别的文件夹里的旧缓存还会被
/// 命中，显示的还是旧参考图的效果。`0` 表示用内置参考图。
pub fn id(path: &std::path::Path, lut_token: u64) -> String {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hash);
    if let Ok(meta) = std::fs::metadata(path) {
        meta.len().hash(&mut hash);
        meta.modified().ok().hash(&mut hash);
    }
    if is_model(path) {
        // 0.1.228 起资源卡片的模型缩略图是透明背景；不能让旧的浅灰底缓存继续命中。
        "model-transparent-v1".hash(&mut hash);
    }
    if path.extension().map(|e| e.eq_ignore_ascii_case("sbsar")).unwrap_or(false) {
        // 0.1.341 起 .sbsar 直接用本机 Substance 引擎烘焙并渲染材质球，不再拿周边同名图片凑数。
        "sbsar-engine-ball-v1".hash(&mut hash);
    }
    if is_texture(path) {
        // 0.1.245 起 `.tx` 解码失败时先按魔数用 image crate 解（此前直接退 FFmpeg，
        // 解出来是纯黑）。缓存键只含路径+大小+mtime，文件没变就会一直命中旧的黑图，
        // 所以必须给 `.tx` 换个标记让旧缓存失效。
        "texture-magic-fallback-v1".hash(&mut hash);
    }
    if is_psd(path) {
        // 0.1.276 起 PSD 合并图按格式规定读「颜色通道在前、alpha 在后」。旧缓存里
        // 透明底被当成 B 通道涂成了黄色（用户 2026-12-10 的 Q00821.psd），
        // 文件本身没改，只能靠换键让它们重出。
        "psd-merged-alpha-last-v1".hash(&mut hash);
    }
    if is_video(path) {
        // 0.1.289 起视频缩略图按**显示方向**出图（竖拍手机视频以前被 resize_exact
        // 压成 16:9），旁边的 `.dims` 也改成了显示尺寸。文件没变，旧缓存还会命中，
        // 卡片就仍然是压扁的那张 —— 换个键让它们重出（用户 2026-12-12）。
        "video-display-orientation-v1".hash(&mut hash);
    }
    if is_exr(path) && crate::cry::has_manifest(path) {
        // 带 Cryptomatte manifest 的 EXR 从「HDR 色调映射」换成了对象彩色预览。
        // 只给这类文件换键：普通 EXR 的旧缓存还能继续用，不用全部重解。
        "exr-cryptomatte-preview-v1".hash(&mut hash);
    }
    if is_ies(path) {
        // 0.1.329 起 IES 的解析改成「按数字总数对齐」：3ds Max / ERCO 导出的文件在
        // 10 个标准头字段后还多 3 个字段，不对齐的话垂直角整段错位，光斑形状全错。
        // 旧缓存里存的是错图，文件本身没变 → 必须换键让它们重出。
        "ies-layout-sync-v2".hash(&mut hash);
    }
    if lut_token != 0 && is_lut(path) {
        lut_token.hash(&mut hash);
    }
    format!("preview-v2-{:x}", hash.finish())
}

/// 磁盘上的缓存文件路径（长边 320 那一档）。
pub fn file(cache: &std::path::Path, path: &std::path::Path, lut_token: u64) -> std::path::PathBuf {
    cache.join(serpent_thumb::thumbnail_file_name(&id(path, lut_token), 320))
}

fn is_ies(path: &std::path::Path) -> bool {
    path.extension()
        .map(|ext| ext.to_string_lossy().eq_ignore_ascii_case("ies"))
        .unwrap_or(false)
}

fn is_lut(path: &std::path::Path) -> bool {
    path.extension()
        .map(|ext| ext.to_string_lossy().eq_ignore_ascii_case("cube"))
        .unwrap_or(false)
}

fn is_model(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| serpent_model::MODEL_FORMATS.iter().any(|own| ext.eq_ignore_ascii_case(own)))
        .unwrap_or(false)
}

fn is_texture(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| serpent_core::media::is_texture_extension(ext))
        .unwrap_or(false)
}

fn is_video(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(serpent_core::media::is_video_extension)
        .unwrap_or(false)
}

fn is_psd(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("psd") || ext.eq_ignore_ascii_case("psb"))
        .unwrap_or(false)
}

fn is_exr(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("exr"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cubby-thumbcache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn lut_token_changes_the_key_for_cubes_only() {
        let cube = temp_file("grade.cube", b"LUT_3D_SIZE 2\n");
        let png = temp_file("photo.png", b"not really a png");
        // 内置 vs 自定义参考图：`.cube` 必须换键，否则换图后旧缓存还会被命中。
        assert_ne!(id(&cube, 0), id(&cube, 7));
        assert_eq!(id(&cube, 7), id(&cube, 7));
        // 其它格式不受参考图影响。
        assert_eq!(id(&png, 0), id(&png, 7));
        std::fs::remove_file(&cube).ok();
        std::fs::remove_file(&png).ok();
    }

    #[test]
    fn model_cache_uses_transparent_render_version_only_for_models() {
        fn old_id(path: &std::path::Path) -> String {
            use std::hash::{Hash, Hasher};
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            path.hash(&mut hash);
            if let Ok(meta) = std::fs::metadata(path) {
                meta.len().hash(&mut hash);
                meta.modified().ok().hash(&mut hash);
            }
            format!("preview-v2-{:x}", hash.finish())
        }
        let model = temp_file("chair.fbx", b"fbx");
        let image = temp_file("chair.png", b"png");
        assert_ne!(id(&model, 0), old_id(&model), "模型必须换掉旧的浅灰底缓存");
        assert_eq!(id(&image, 0), old_id(&image), "其它格式缓存不该被无谓清空");
        std::fs::remove_file(&model).ok();
        std::fs::remove_file(&image).ok();
    }

    #[test]
    fn texture_cache_uses_magic_fallback_version() {
        fn old_id(path: &std::path::Path) -> String {
            use std::hash::{Hash, Hasher};
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            path.hash(&mut hash);
            if let Ok(meta) = std::fs::metadata(path) {
                meta.len().hash(&mut hash);
                meta.modified().ok().hash(&mut hash);
            }
            format!("preview-v2-{:x}", hash.finish())
        }
        let tx = temp_file("normal.tx", b"tx");
        let png = temp_file("normal.png", b"png");
        assert_ne!(id(&tx, 0), old_id(&tx), "tx 必须换掉旧的 FFmpeg 黑图缓存");
        assert_eq!(id(&png, 0), old_id(&png), "其它格式缓存不该被无谓清空");
        std::fs::remove_file(&tx).ok();
        std::fs::remove_file(&png).ok();
    }

    #[test]
    fn psd_cache_uses_alpha_order_version() {
        fn old_id(path: &std::path::Path) -> String {
            use std::hash::{Hash, Hasher};
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            path.hash(&mut hash);
            if let Ok(meta) = std::fs::metadata(path) {
                meta.len().hash(&mut hash);
                meta.modified().ok().hash(&mut hash);
            }
            format!("preview-v2-{:x}", hash.finish())
        }
        let psd = temp_file("motor.psd", b"8BPS");
        let psb = temp_file("motor.psb", b"8BPS");
        let png = temp_file("motor.png", b"png");
        assert_ne!(id(&psd, 0), old_id(&psd), "PSD 必须换掉「透明底被涂黄」的旧缓存");
        assert_ne!(id(&psb, 0), old_id(&psb), "PSB 同理");
        assert_eq!(id(&png, 0), old_id(&png), "其它格式缓存不该被无谓清空");
        std::fs::remove_file(&psd).ok();
        std::fs::remove_file(&psb).ok();
        std::fs::remove_file(&png).ok();
    }

    #[test]
    fn ies_cache_uses_the_fixed_layout_version() {
        fn old_id(path: &std::path::Path) -> String {
            use std::hash::{Hash, Hasher};
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            path.hash(&mut hash);
            if let Ok(meta) = std::fs::metadata(path) {
                meta.len().hash(&mut hash);
                meta.modified().ok().hash(&mut hash);
            }
            format!("preview-v2-{:x}", hash.finish())
        }
        let ies = temp_file("lamp.ies", b"TILT=NONE");
        let png = temp_file("lamp.png", b"png");
        assert_ne!(id(&ies, 0), old_id(&ies), "IES 必须换掉「角度表错位」的旧缓存");
        assert_eq!(id(&png, 0), old_id(&png), "其它格式缓存不该被无谓清空");
        std::fs::remove_file(&ies).ok();
        std::fs::remove_file(&png).ok();
    }

    #[test]
    fn key_follows_size_and_mtime() {
        let path = temp_file("asset.png", b"aaaa");
        let before = id(&path, 0);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, b"aaaaaaaa").unwrap();
        assert_ne!(before, id(&path, 0), "文件变了键必须跟着变");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn cache_file_lives_under_the_cache_dir() {
        let cache = std::env::temp_dir().join("cubby-thumbcache-root");
        let path = std::path::Path::new("C:/assets/grade.cube");
        let file = file(&cache, path, 3);
        assert!(file.starts_with(&cache));
        assert!(file.file_name().unwrap().to_string_lossy().ends_with(".320.png"));
    }
}
