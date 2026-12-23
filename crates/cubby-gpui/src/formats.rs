//! 内置格式表：**每一种格式归哪个预览组、用哪条渲染管线、查看器怎么呈现**。
//!
//! 以前这些是用 `.cbp` 插件包声明的（`manifest.json` 里写 `exts` + `engine` +
//! `capability`，宿主读包再分派）。2026-11-02 用户：「不要弄插件了，完全集成了
//! 得了」—— 十来种格式全在同一份二进制里编译，装/卸/启停那一套只增加噪音，
//! 所以合成一张静态表，**每组自己那段渲染逻辑原样保留**（都是 [`crate::render`]
//! 里的函数），只是不再需要从磁盘读清单。
//!
//! 认领规则和当年一样：
//! - 写了扩展名：命中扩展名，且（`kinds` 为空 或 类型匹配）才算；
//! - 只写类型不写扩展名（文本组）：这类格式全归它；
//! - 谁都不认领 → `builtin.shell`（资源管理器缩略图接口）兜底。

use std::path::Path;

use image::DynamicImage;
use serpent_core::MediaKind;

/// 一次渲染请求。
pub struct Request<'a> {
    pub path: &'a Path,
    pub kind: MediaKind,
    /// 长边上限（点）。查看器会传很大的值，缩略图传 448。
    pub edge: u32,
    /// 需要落盘中间文件时用的目录（视频抽帧、PSD 缓存）。
    pub scratch: &'a Path,
    /// 缓存文件名用的 id。
    pub id: &'a str,
    /// 是不是「看大图」请求（查看器）。内置实现要靠它决定用原图还是缩略图路径。
    pub full: bool,
}

/// 渲染失败的原因。查看器据此告诉用户为什么没图。
#[derive(Clone, Debug, PartialEq)]
pub enum RenderError {
    /// 没有任何一条管线认领，兜底也没出图。
    Unsupported,
}

/// 查看器该怎么呈现这一类格式。
///
/// 现在由 [`Group::viewer`] 直接写死，不再是包里的 `capability` 字符串。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerKind {
    /// 一张静态图（可缩放 / 平移）。
    Image,
    /// 逐帧播放（GIF）。
    Animation,
    /// 音视频播放器：播放、暂停、拖进度、悬停预览。
    Player,
    /// 三维：轨道相机、环境光、显示模式。
    Model,
    /// 多页文档：翻页。
    Pages,
    /// 纯文本全文。
    Text,
    /// 压缩包目录。
    Archive,
    /// 调色 LUT：参考图 + 套用后的对比。
    Lut,
}

/// 一条渲染管线：把源文件变成一张长边不超过 `edge` 的图。
pub type RenderFn = fn(&Request) -> Option<DynamicImage>;

/// 一个预览组。顺序就是认领优先级。
pub struct Group {
    /// 组的标识（沿用当年插件包的 id，日志和调试时好对照）；
    /// 表元数据，测试按 id 取组。
    #[allow(dead_code)]
    pub id: &'static str,
    /// 认领的扩展名（不带点、小写）。空 = 只按类型认领。
    pub exts: &'static [&'static str],
    /// 限定媒体类型，空 = 不限。
    pub kinds: &'static [MediaKind],
    /// 缩略图和查看器共用一条管线（内置实现里两者只有 `full` 一个差别）。
    pub render: RenderFn,
    pub viewer: ViewerKind,
}

/// 全部格式组。顺序按 id 排（和当年插件的安装顺序一致）。
pub static GROUPS: &[Group] = &[
    Group {
        id: "cubby.audio",
        exts: &["wav", "mp3", "ogg", "oga", "m4a", "aac", "flac", "opus", "aif", "aiff", "ac3"],
        kinds: &[],
        render: crate::render::plugin_ffmpeg,
        viewer: ViewerKind::Player,
    },
    Group {
        id: "cubby.avif",
        exts: &["avif"],
        kinds: &[],
        render: crate::render::plugin_ffmpeg,
        viewer: ViewerKind::Image,
    },
    Group {
        id: "cubby.font",
        exts: &["ttf", "otf", "woff", "woff2", "ttc"],
        kinds: &[],
        render: crate::render::plugin_font,
        viewer: ViewerKind::Image,
    },
    Group {
        id: "cubby.gif",
        exts: &["gif"],
        kinds: &[],
        // 卡片取首帧，查看器逐帧播（`capability: animation`）。
        render: crate::render::plugin_image,
        viewer: ViewerKind::Animation,
    },
    Group {
        // IES 光域网：不是图，是一盏灯的配光曲线；卡片和查看器都给一块圆角矩形的光预览。
        id: "cubby.ies",
        exts: &["ies"],
        kinds: &[],
        render: crate::render::plugin_ies,
        viewer: ViewerKind::Image,
    },
    Group {
        id: "cubby.image",
        exts: &[
            "png", "jpg", "jpeg", "jfif", "bmp", "ico", "tif", "tiff", "webp", "tga", "hdr", "exr",
            "dds", "qoi", "ppm", "pgm", "pbm", "pam", "pnm", "ff",
        ],
        kinds: &[],
        render: crate::render::plugin_image,
        viewer: ViewerKind::Image,
    },
    Group {
        id: "cubby.lut",
        exts: &["cube"],
        kinds: &[],
        render: crate::render::plugin_lut,
        viewer: ViewerKind::Lut,
    },
    Group {
        // Blender 文件走内嵌的 TEST 预览块；`blend1` 是它的自动备份，格式相同。
        id: "cubby.blend",
        exts: &["blend", "blend1"],
        kinds: &[],
        render: crate::render::plugin_blend,
        viewer: ViewerKind::Image,
    },
    Group {
        id: "cubby.model",
        exts: &["fbx", "obj", "gltf", "glb", "stl", "ply", "dae", "usd", "usda", "usdc", "usdz", "bvh"],
        kinds: &[],
        render: crate::render::plugin_model,
        viewer: ViewerKind::Model,
    },
    Group {
        id: "cubby.pdf",
        exts: &["pdf", "ai"],
        kinds: &[],
        render: crate::render::plugin_pdf,
        viewer: ViewerKind::Pages,
    },
    Group {
        id: "cubby.psd",
        exts: &["psd", "psb"],
        kinds: &[],
        render: crate::render::plugin_psd,
        viewer: ViewerKind::Image,
    },
    Group {
        id: "cubby.raw",
        // 直接引用媒体注册表：加一种 RAW 封装只改 `serpent-core` 一处，
        // 卡片、查看器、筛选不会各写一份然后脱节。
        exts: serpent_core::media::RAW_IMAGE_EXTENSIONS,
        kinds: &[],
        render: crate::render::plugin_raw,
        viewer: ViewerKind::Image,
    },
    Group {
        id: "cubby.svg",
        exts: &["svg"],
        kinds: &[],
        render: crate::render::plugin_svg,
        viewer: ViewerKind::Image,
    },
    Group {
        id: "cubby.substance",
        exts: &["sbsar"],
        kinds: &[],
        render: crate::substance::thumbnail,
        viewer: ViewerKind::Image,
    },
    Group {
        id: "cubby.texture",
        // OIIO 的 tiled 纹理：`.tx` 本质是分块 TIFF（HDR 时是分块 EXR），
        // 常见 4K/8K。`image` crate 不认它的 YCbCr 色彩模型，交给 FFmpeg 解码，
        // 并在解码时直接缩到目标尺寸（见 `serpent_thumb::is_texture_extension`）。
        exts: &["tx"],
        kinds: &[],
        render: crate::render::plugin_ffmpeg,
        viewer: ViewerKind::Image,
    },
    Group {
        id: "cubby.text",
        // 只按类型认领：.txt / .md / .rs 这些都是 `MediaKind::Text`。
        exts: &[],
        kinds: &[MediaKind::Text],
        render: crate::render::plugin_text,
        viewer: ViewerKind::Text,
    },
    Group {
        id: "cubby.video",
        // `.ts` 是 MPEG-TS 视频，但同名扩展名也用于 TypeScript 源码：
        // 只有按内容判定为 Video 时才归这组（见 `detect_media_type_for_file`），
        // 源码仍由 `cubby.text` 认领。`kinds` 就是这道闸门。
        exts: &["mp4", "mov", "avi", "wmv", "webm", "mkv", "m4v", "flv", "ts"],
        kinds: &[MediaKind::Video],
        render: crate::render::plugin_ffmpeg,
        viewer: ViewerKind::Player,
    },
    Group {
        id: "cubby.zip",
        exts: &["zip"],
        kinds: &[],
        // 卡片不出图，查看器里列目录。
        render: crate::render::plugin_none,
        viewer: ViewerKind::Archive,
    },
];

/// 这一组认不认领这个格式。
fn matches(group: &Group, ext: &str, kind: MediaKind) -> bool {
    if group.exts.iter().any(|own| *own == ext) {
        // 写了扩展名又写了类型：类型是额外约束，别越界去抢别的类型。
        return group.kinds.is_empty() || group.kinds.contains(&kind);
    }
    // 只写类型不写扩展名：这类格式全归它。
    group.exts.is_empty() && !group.kinds.is_empty() && group.kinds.contains(&kind)
}

/// 谁认领这个格式就由谁出图；出不来就往下试，最后走系统缩略图兜底。
pub fn render(request: &Request) -> Result<DynamicImage, RenderError> {
    let ext = crate::render::ext_of(request.path);
    for group in GROUPS {
        if !matches(group, &ext, request.kind) {
            continue;
        }
        // 认领了却没出图（文件本身解不开 / 缺 FFmpeg）：继续往下试，
        // 好让兜底接住。
        if let Some(image) = (group.render)(request) {
            return Ok(image);
        }
    }
    if let Some(image) = crate::render::plugin_shell(request) {
        return Ok(image);
    }
    Err(RenderError::Unsupported)
}

/// 这个格式的查看器该走哪条分支。`None` = 没有管线认领。
pub fn viewer_kind(ext: &str, kind: MediaKind) -> Option<ViewerKind> {
    GROUPS
        .iter()
        .find(|group| matches(group, ext, kind))
        .map(|group| group.viewer)
}

/// 按 id 取一组（单测用）。
#[cfg(test)]
pub fn group(id: &str) -> Option<&'static Group> {
    GROUPS.iter().find(|group| group.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 写了扩展名就别越界：`exts` 命中且（`kinds` 空 或 类型匹配）才算。
    #[test]
    fn extensions_do_not_leak_across_kinds() {
        let image = group("cubby.image").expect("位图组该在表里");
        assert!(matches(image, "png", MediaKind::Image));
        // 没写 kinds = 不限类型，`png` 一律归它（有的系统给的类型不准）。
        assert!(matches(image, "png", MediaKind::Other));
        assert!(!matches(image, "blend", MediaKind::Image), "没写 blend 就不该认领");

        // 文本组写了 kinds：只认 Text，别去抢别的类型。
        let text = group("cubby.text").expect("文本组该在表里");
        assert!(matches(text, "md", MediaKind::Text));
        assert!(!matches(text, "md", MediaKind::Image));
    }

    /// 只写类型不写扩展名：这类格式全归文本组。
    #[test]
    fn kind_only_groups_take_the_whole_kind() {
        let text = group("cubby.text").expect("文本组该在表里");
        assert!(matches(text, "md", MediaKind::Text));
        assert!(matches(text, "rs", MediaKind::Text));
        assert!(!matches(text, "png", MediaKind::Image));
    }

    /// 每一组的扩展名都小写、去重，别让大小写把认领搞漏。
    #[test]
    fn extensions_are_lowercase_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for group in GROUPS {
            for ext in group.exts {
                assert_eq!(*ext, ext.to_ascii_lowercase(), "{} 里有大写扩展名", group.id);
                assert!(seen.insert(*ext), "扩展名 {ext} 被两组同时认领");
            }
        }
    }

    /// 每条管线都得能查回一个组，查看器分支同理。
    #[test]
    fn every_group_has_a_viewer_branch() {
        assert_eq!(viewer_kind("mp4", MediaKind::Video), Some(ViewerKind::Player));
        assert_eq!(viewer_kind("gif", MediaKind::Image), Some(ViewerKind::Animation));
        assert_eq!(viewer_kind("obj", MediaKind::Model), Some(ViewerKind::Model));
        assert_eq!(viewer_kind("pdf", MediaKind::Document), Some(ViewerKind::Pages));
        assert_eq!(viewer_kind("zip", MediaKind::Other), Some(ViewerKind::Archive));
        assert_eq!(viewer_kind("cube", MediaKind::Other), Some(ViewerKind::Lut));
        assert_eq!(viewer_kind("md", MediaKind::Text), Some(ViewerKind::Text));
        assert_eq!(viewer_kind("png", MediaKind::Image), Some(ViewerKind::Image));
        // 没人认领的格式：查看器显示「没有可用的预览」。
        // 注意别拿 `blend` 当反例 —— 它有自己的组（`cubby.blend`，读 TEST 预览块）。
        assert_eq!(viewer_kind("zzz", MediaKind::Other), None);
    }

    /// `.ts` 的归属取决于内容判定出的类型：视频进播放器，源码进文本查看器。
    #[test]
    fn ts_extension_is_split_by_media_kind() {
        assert_eq!(viewer_kind("ts", MediaKind::Video), Some(ViewerKind::Player));
        assert_eq!(viewer_kind("ts", MediaKind::Text), Some(ViewerKind::Text));
        // 视频组带了 kinds 约束，别把 mp4 在类型不准时也挡掉。
        assert_eq!(viewer_kind("mp4", MediaKind::Video), Some(ViewerKind::Player));
    }

    /// IES 必须能从格式表里直接出图（卡片缩略图走的就是这条）。
    #[test]
    fn ies_group_renders_a_light_preview() {
        let group = group("cubby.ies").expect("IES 应该有独立的格式组");
        assert!(matches(group, "ies", MediaKind::Other));
        assert_eq!(viewer_kind("ies", MediaKind::Other), Some(ViewerKind::Image));

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("lamp.ies");
        std::fs::write(
            &source,
            "IESNA:LM-63-1995\nTILT=NONE\n1 1000 1.0 2 1 1 2 0.1 0.1 0.05\n0 90\n0\n100 0\n",
        )
        .unwrap();
        let request = Request {
            path: &source,
            kind: MediaKind::Other,
            edge: 160,
            scratch: temp.path(),
            id: "ies-format-test",
            full: false,
        };
        let image = render(&request).expect("IES 应当能出光预览图");
        assert!(image.width() > 0 && image.height() > 0);
        // 四角是透明的：这就是一块圆角矩形。
        let pixels = image.to_rgba8();
        assert_eq!(pixels.get_pixel(0, 0).0[3], 0, "左上角该在圆角之外");
    }

    /// 序列门槛跟当年 `cubby.sequence` 包里写的一致。
    #[test]
    fn sequence_needs_three_frames() {
        // 常量已并入唯一真源 `sequence::MIN_FRAMES`，断言跟着指过去。
        assert_eq!(crate::sequence::MIN_FRAMES, 3);
    }
}

#[cfg(test)]
mod texture_group_tests {
    use super::*;

    #[test]
    fn tx_has_an_image_viewer() {
        let group = group("cubby.texture").expect(".tx 应该有独立的格式组");
        assert!(matches(group, "tx", MediaKind::Image));
        assert_eq!(viewer_kind("tx", MediaKind::Image), Some(ViewerKind::Image));
    }
}