//! 媒体格式注册表。
//!
//! 移植自 Serpent 的 `src/shared/media-formats.ts`、`audio-media.ts`、`text-media.ts`。
//! 扩展名同时接受「带点」与「不带点」两种输入，内部一律归一化为不带点的小写形式。
//!
//! 判定优先级（与 `LibraryService.detectMediaType` 完全一致，顺序不可调整）：
//! image → video → model → audio → document → font → text → other
//!
//! 注意 `.html` / `.htm` / `.pdf` / `.ai` 属于 document 而非 text，必须在 text 白名单之前判定。

use serde::{Deserialize, Serialize};

/// 资产媒体大类。字符串形式与原项目 `AssetSummary.mediaType` 逐字一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    Text,
    Model,
    Document,
    Font,
    /// 调色 LUT（`.cube`）：不是图，但能刷到参考图上看出效果。
    Lut,
    Other,
}

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Image => "image",
            MediaKind::Video => "video",
            MediaKind::Audio => "audio",
            MediaKind::Text => "text",
            MediaKind::Model => "model",
            MediaKind::Document => "document",
            MediaKind::Font => "font",
            MediaKind::Lut => "lut",
            MediaKind::Other => "other",
        }
    }

    /// 宽容解析：无法识别的取值降级为 `Other`，不报错（对应原项目的宽容读取纪律）。
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "image" => MediaKind::Image,
            "video" => MediaKind::Video,
            "audio" => MediaKind::Audio,
            "text" => MediaKind::Text,
            "model" => MediaKind::Model,
            "document" => MediaKind::Document,
            "font" => MediaKind::Font,
            "lut" => MediaKind::Lut,
            _ => MediaKind::Other,
        }
    }
}

impl std::fmt::Display for MediaKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 含 JPEG 比特流的扩展名。JFIF 是 JPEG 的别名，共用 `image/jpeg`。
pub const JPEG_IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "jfif"];

/// 由 sharp 解码的图像扩展名。
pub const SHARP_IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "jfif", "gif", "tif", "tiff", "webp", "avif", "svg",
];

/// 由 OIIO 运行时解码的图像扩展名。
pub const OIIO_IMAGE_EXTENSIONS: &[&str] = &["bmp", "ico", "psd", "exr", "tga"];

/// 由 OIIO 的 LibRaw 插件解码的相机 RAW 格式。
///
/// 这份清单以 `rawloader` 的解码器为准（`rawloader::decode_file` 认哪些封装，
/// 这里就登记哪些），这样「卡片能出图」和「格式被当成图片」不会脱节：
/// CR2/CRW、NEF/NRW、ARW、ORF、RW2/RWL、RAF、PEF、SRW、DNG、IIQ、MOS/MRW、
/// KDC/DCR/DCS/ERF/MEF/TFR、X3F、ARI（ARRIRAW 单帧）。
/// CR3 目前 `rawloader` 还不支持，留在名单里只为了走内嵌 JPEG 预览。
pub const RAW_IMAGE_EXTENSIONS: &[&str] = &[
    "raw", "dng", "cr2", "cr3", "crw", "nef", "nrw", "arw", "raf", "orf",
    "rw2", "rwl", "pef", "srw", "x3f", "iiq", "mos", "mrw", "kdc", "dcr",
    "dcs", "erf", "mef", "tfr", "ari", "sr2",
];

/// **视频** RAW：整段 RAW 流，不是「一张图」。
///
/// 这三个都是厂商私有封装（Blackmagic BRAW / RED R3D / ARRIRAW 的 ARX），
/// 解码必须挂官方 SDK，纯 Rust 生态里没有实现。单帧 ARRIRAW（`.ari`）不在此列，
/// 它按图片处理。CinemaDNG 也不是独立封装 —— 它就是一堆 `.dng`，走图片序列。
pub const RAW_VIDEO_EXTENSIONS: &[&str] = &["braw", "r3d", "arx"];

pub const IMAGE_EXTENSIONS: &[&str] = &[
    // SHARP
    "png", "jpg", "jpeg", "jfif", "gif", "tif", "tiff", "webp", "avif", "svg",
    // OIIO
    "bmp", "ico", "psd", "exr", "tga",
    // OIIO/OCIO 生态的 tiled 纹理（`txmake` 产出：分块 TIFF，HDR 时是分块 EXR）。
    // 解码走 FFmpeg：`image`/`tiff` 不认它的 YCbCr 色彩模型。
    "tx",
    // RAW
    "raw", "dng", "cr2", "cr3", "crw", "nef", "nrw", "arw", "raf", "orf",
    "rw2", "rwl", "pef", "srw", "x3f", "iiq", "mos", "mrw", "kdc", "dcr",
    "dcs", "erf", "mef", "tfr", "ari", "sr2",
];

pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "avi", "wmv", "webm", "mkv", "m4v", "flv",
];

/// Chromium 可直接播放的容器，查看器可源文件直出。
pub const CHROMIUM_DIRECT_PLAY_VIDEO_EXTENSIONS: &[&str] = &["mp4", "webm", "m4v"];

/// T1 3D 格式。`.blend` 刻意不在内：无可靠的公开网格解析器覆盖 Blender 3–4.x。
pub const MODEL_EXTENSIONS: &[&str] = &[
    "fbx", "obj", "gltf", "glb", "stl", "ply", "dae", "usd", "usda", "usdc", "usdz", "bvh",
];

/// 具备原生预览/查看路径的文档格式。
pub const DOCUMENT_EXTENSIONS: &[&str] = &["pdf", "html", "htm", "ai"];

/// 具备卡片样例 + 查看器预览的字体格式。
pub const FONT_EXTENSIONS: &[&str] = &["ttf", "otf", "woff", "woff2", "ttc"];

/// 调色 LUT。只认 `.cube`（Adobe / DaVinci / AE 通用），旧式 `.3dl` 结构不同，先不收。
pub const LUT_EXTENSIONS: &[&str] = &["cube"];

pub const AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "mp3", "ogg", "oga", "m4a", "aac", "flac", "opus", "aif", "aiff", "ac3",
];

pub const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "md", "markdown", "json", "csv", "tsv", "log", "xml", "yaml", "yml", "toml", "ini",
    "cfg", "conf", "css", "js", "ts", "tsx", "jsx", "py", "rs", "go", "sh", "bat", "ps1", "sql",
    "rst", "tex", "vue", "svelte", "kt", "swift", "rb", "php", "java", "c", "cpp", "h", "hpp",
    "cs", "lua", "r", "plist",
    // 着色器源码：OSL（Open Shading Language）是纯文本，预览器直接按代码读。
    "osl", "glsl", "hlsl", "wgsl",
];

/// 列表很短（最长 46 项），线性扫描即可；刻意不用二分查找，避免依赖「数组必须有序」
/// 这种一旦有人插入新扩展名就会静默失效的隐式前提。
fn contains(list: &[&str], extension: &str) -> bool {
    list.iter().any(|candidate| *candidate == extension)
}

/// 从文件名、路径或扩展名中归一化出「不带点的小写扩展名」。
///
/// `"A/B/Photo.JPG"` → `"jpg"`；`".Jpeg"` → `"jpeg"`；`"README"` → `""`。
///
/// 与原项目 `normalizedExtension` 一致：取最后一个 `.` 之后的全部内容，
/// 因此 `.gitignore` 会归一化成 `gitignore`（不匹配任何注册表，最终判为 `other`）。
pub fn normalize_extension(extension_or_filename: &str) -> String {
    let lower = extension_or_filename.trim().to_ascii_lowercase();
    // 路径分隔符在 Windows 上可能是 `\`，统一处理。
    let tail = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
    match tail.rfind('.') {
        Some(index) => tail[index + 1..].to_string(),
        None => String::new(),
    }
}

/// 归一化**用户输入**的扩展名。
///
/// 与 [`normalize_extension`] 的区别：后者要求输入是文件名或带点的扩展名
/// （裸写 `"png"` 会被判成「没有扩展名」），而用户在命令行上写 `--ext png`
/// 是最自然的形式。这里统一接受 `png` / `.png` / `PNG` / `a.png` 四种写法。
pub fn normalize_extension_input(value: &str) -> String {
    let trimmed = value.trim();
    let tail = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .trim_start_matches('.');
    match tail.rfind('.') {
        Some(index) => tail[index + 1..].to_ascii_lowercase(),
        None => tail.to_ascii_lowercase(),
    }
}

/// 按原项目顺序判定媒体类型。这是导入、过滤、缩略图路由的共同入口。
pub fn detect_media_type(filename_or_mime: &str) -> MediaKind {
    let extension = normalize_extension(filename_or_mime);
    if extension.is_empty() {
        return MediaKind::Other;
    }

    if contains(IMAGE_EXTENSIONS, &extension) {
        return MediaKind::Image;
    }
    if contains(VIDEO_EXTENSIONS, &extension) || is_raw_video_extension(&extension) {
        return MediaKind::Video;
    }
    if contains(MODEL_EXTENSIONS, &extension) {
        return MediaKind::Model;
    }
    if contains(AUDIO_EXTENSIONS, &extension) {
        return MediaKind::Audio;
    }
    if contains(DOCUMENT_EXTENSIONS, &extension) {
        return MediaKind::Document;
    }
    if contains(FONT_EXTENSIONS, &extension) {
        return MediaKind::Font;
    }
    if contains(LUT_EXTENSIONS, &extension) {
        return MediaKind::Lut;
    }
    if contains(TEXT_EXTENSIONS, &extension) {
        return MediaKind::Text;
    }
    MediaKind::Other
}

/// 按**路径**判定媒体类型：`.ts` 既是 TypeScript 源码，也是 MPEG-TS 视频，
/// 只能读文件头区分。其余格式只看扩展名，不做任何 IO。
///
/// 目录扫描、卡片缩略图、查看器都该用这个入口；只有「手上真的没有路径」
/// （比如导入时的 MIME / 文件名）才退回 [`detect_media_type`]。
pub fn detect_media_type_for_file(path: &std::path::Path) -> MediaKind {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let kind = detect_media_type(&name);
    if kind == MediaKind::Text && resolve_extension(&name) == "ts" && looks_like_mpeg_ts(path) {
        return MediaKind::Video;
    }
    kind
}

/// MPEG-TS 的同步字节：每 188 字节一个 `0x47`（BDAV/M2TS 是 192，前面多 4 字节时间戳）。
///
/// 只读文件头 768 字节，不启动 ffprobe：目录里可能有上千个 `.ts`，扫描阶段
/// 每个都起一次进程会把整棵树的读取拖垮。TypeScript 源码里连续三个
/// 「间隔 188 的 0x47」概率可以忽略。
pub fn looks_like_mpeg_ts(path: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let mut head = [0u8; 768];
    let Ok(read) = file.read(&mut head) else { return false };
    if read < 188 * 3 {
        return false;
    }
    let sync = |start: usize, step: usize| {
        (0..3).all(|i| head.get(start + step * i) == Some(&0x47))
    };
    sync(0, 188) || sync(4, 188) || sync(0, 192) || sync(4, 192)
}

/// 把「文件名 / 带点扩展名 / 裸扩展名」统一解析成裸扩展名。
///
/// `is_*_extension` 系列是给各处过滤与路由用的入口，调用方手里有时只有裸扩展名
/// （例如已经从 `detect_media_type` 里拿到的 `"mp4"`），有时只有文件名。两种都
/// 必须工作，否则会出现「明明写着支持 mp4，却判成不支持」的静默错误。
/// 把「文件名 / 带点扩展名 / 裸扩展名」统一解析成裸扩展名。
///
/// 裸扩展名（`"tx"`、`"avif"`）也要能解析：`normalize_extension` 只认文件名或
/// 带点的写法，传裸扩展名会返回空串 —— 调用方（`serpent_thumb::generate`）
/// 手里拿到的恰恰就是裸扩展名，踩过一次：`.tx` / `.avif` 的分支永远不命中。
pub fn resolve_extension(value: &str) -> String {
    let strict = normalize_extension(value);
    if !strict.is_empty() {
        return strict;
    }
    normalize_extension_input(value)
}

pub fn is_image_extension(extension_or_filename: &str) -> bool {
    let extension = resolve_extension(extension_or_filename);
    !extension.is_empty() && contains(IMAGE_EXTENSIONS, &extension)
}

/// OIIO 的 tiled 纹理（`.tx`：分块 TIFF，HDR 时是分块 EXR）。
pub fn is_texture_extension(extension_or_filename: &str) -> bool {
    resolve_extension(extension_or_filename) == "tx"
}

pub fn is_video_extension(extension_or_filename: &str) -> bool {
    let extension = resolve_extension(extension_or_filename);
    !extension.is_empty() && contains(VIDEO_EXTENSIONS, &extension)
}

pub fn is_audio_extension(extension_or_filename: &str) -> bool {
    let extension = resolve_extension(extension_or_filename);
    !extension.is_empty() && contains(AUDIO_EXTENSIONS, &extension)
}

pub fn is_lut_extension(extension_or_filename: &str) -> bool {
    let extension = resolve_extension(extension_or_filename);
    !extension.is_empty() && contains(LUT_EXTENSIONS, &extension)
}

pub fn is_raw_image_extension(extension_or_filename: &str) -> bool {
    contains(RAW_IMAGE_EXTENSIONS, &resolve_extension(extension_or_filename))
}

/// 是不是**视频** RAW（BRAW / R3D / ARX）。它们归入视频，但不走 FFmpeg ——
/// 必须厂商 SDK，缩略图和查看器都只能明确拒绝。
pub fn is_raw_video_extension(extension_or_filename: &str) -> bool {
    contains(RAW_VIDEO_EXTENSIONS, &resolve_extension(extension_or_filename))
}

/// 只有图像与视频的宽高是真实的像素分辨率。
///
/// 文档带的是页面尺寸、3D 模型带的是包围盒尺寸，用户在卡片与分辨率过滤器里
/// 都不能把它们读成「分辨率」，因此必须排除（原项目 `mediaTypeHasPixelResolution`）。
pub fn media_type_has_pixel_resolution(kind: MediaKind) -> bool {
    matches!(kind, MediaKind::Image | MediaKind::Video)
}

pub fn image_mime_for_extension(extension_or_filename: &str) -> Option<&'static str> {
    Some(match normalize_extension(extension_or_filename).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" | "jfif" => "image/jpeg",
        "gif" => "image/gif",
        "tif" | "tiff" => "image/tiff",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "psd" => "image/vnd.adobe.photoshop",
        "exr" => "image/x-exr",
        "tga" => "image/x-tga",
        "dng" => "image/x-adobe-dng",
        "raw" => "image/x-camera-raw",
        "cr2" => "image/x-canon-cr2",
        "cr3" => "image/x-canon-cr3",
        "nef" => "image/x-nikon-nef",
        "arw" => "image/x-sony-arw",
        "raf" => "image/x-fuji-raf",
        "orf" => "image/x-olympus-orf",
        "rw2" => "image/x-panasonic-rw2",
        _ => return None,
    })
}

/// Chromium 能直接渲染的源图像 MIME；SVG 在查看器中保持矢量。
pub fn direct_image_mime_for_extension(extension_or_filename: &str) -> Option<&'static str> {
    Some(match normalize_extension(extension_or_filename).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" | "jfif" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        _ => return None,
    })
}

pub fn video_mime_for_extension(extension_or_filename: &str) -> Option<&'static str> {
    Some(match normalize_extension(extension_or_filename).as_str() {
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "wmv" => "video/x-ms-wmv",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "m4v" => "video/x-m4v",
        "flv" => "video/x-flv",
        _ => return None,
    })
}

pub fn audio_mime_for_extension(extension_or_filename: &str) -> Option<&'static str> {
    Some(match normalize_extension(extension_or_filename).as_str() {
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "aif" | "aiff" => "audio/aiff",
        "ac3" => "audio/ac3",
        _ => return None,
    })
}

pub fn model_mime_for_extension(extension_or_filename: &str) -> Option<&'static str> {
    Some(match normalize_extension(extension_or_filename).as_str() {
        "glb" => "model/gltf-binary",
        "gltf" => "model/gltf+json",
        "obj" => "model/obj",
        "fbx" => "model/fbx",
        "stl" => "model/stl",
        "ply" => "model/ply",
        "dae" => "model/vnd.collada+xml",
        "bvh" => "model/vnd.biovision-hierarchy",
        _ => return None,
    })
}

pub fn font_mime_for_extension(extension_or_filename: &str) -> Option<&'static str> {
    Some(match normalize_extension(extension_or_filename).as_str() {
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttc" => "font/collection",
        _ => return None,
    })
}

/// artifact / 派生资源协议的 MIME 选择，与 `artifactProtocolMimeForExtension` 一致。
pub fn artifact_mime_for_extension(extension_or_filename: &str) -> &'static str {
    image_mime_for_extension(extension_or_filename)
        .or_else(|| video_mime_for_extension(extension_or_filename))
        .or_else(|| audio_mime_for_extension(extension_or_filename))
        .or_else(|| font_mime_for_extension(extension_or_filename))
        .unwrap_or_else(|| {
            if normalize_extension(extension_or_filename) == "json" {
                "application/json"
            } else {
                "application/octet-stream"
            }
        })
}

/// 该类型是否具备缩略图路径。3D 之外的文档/字体在 v0.1 走占位卡片。
///
/// LUT 也算：它的缩略图是「参考图刷上这个 LUT」，用户就是靠它挑 LUT 的。
pub fn supports_thumbnail(kind: MediaKind) -> bool {
    matches!(
        kind,
        MediaKind::Image | MediaKind::Video | MediaKind::Audio | MediaKind::Lut
    )
}

/// 过滤器的「全部格式」token 展开，对应 `product-format-extensions.ts`。
pub fn all_product_extensions() -> Vec<&'static str> {
    let mut all: Vec<&'static str> = Vec::new();
    for list in [
        IMAGE_EXTENSIONS,
        VIDEO_EXTENSIONS,
        MODEL_EXTENSIONS,
        DOCUMENT_EXTENSIONS,
        FONT_EXTENSIONS,
        AUDIO_EXTENSIONS,
        TEXT_EXTENSIONS,
        LUT_EXTENSIONS,
    ] {
        all.extend_from_slice(list);
    }
    all.sort_unstable();
    all.dedup();
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_case_and_separators() {
        assert_eq!(normalize_extension("A/B/Photo.JPG"), "jpg");
        assert_eq!(normalize_extension(r"C:\art\Hero.Psd"), "psd");
        assert_eq!(normalize_extension(".Jpeg"), "jpeg");
        assert_eq!(normalize_extension("README"), "");
        // 前导点文件会被归一化成 `gitignore`，但它不命中任何注册表，最终仍是 other。
        assert_eq!(normalize_extension(".gitignore"), "gitignore");
        assert_eq!(detect_media_type(".gitignore"), MediaKind::Other);
    }

    #[test]
    fn normalizes_user_typed_extensions() {
        // 命令行上最自然的写法必须能用；这四种写法都应得到同一个结果。
        for input in ["png", ".png", "PNG", " .Png "] {
            assert_eq!(normalize_extension_input(input), "png", "输入 {input:?}");
        }
        // 误传完整路径/文件名时取末级扩展名。
        assert_eq!(normalize_extension_input("a/b/c.TIFF"), "tiff");
        assert_eq!(normalize_extension_input("photo.jpeg"), "jpeg");
        assert_eq!(normalize_extension_input("README"), "readme");
    }

    #[test]
    fn document_wins_over_text_for_html() {
        // `.html` 同时出现在文档与文本白名单里，判定顺序必须以 document 为准。
        assert_eq!(detect_media_type("page.html"), MediaKind::Document);
        assert_eq!(detect_media_type("page.htm"), MediaKind::Document);
        assert_eq!(detect_media_type("doc.pdf"), MediaKind::Document);
        assert_eq!(detect_media_type("notes.txt"), MediaKind::Text);
        assert_eq!(detect_media_type("main.rs"), MediaKind::Text);
    }

    #[test]
    fn classifies_every_registry_entry() {
        assert_eq!(detect_media_type("a.png"), MediaKind::Image);
        assert_eq!(detect_media_type("a.cr2"), MediaKind::Image);
        assert_eq!(detect_media_type("a.mov"), MediaKind::Video);
        assert_eq!(detect_media_type("a.glb"), MediaKind::Model);
        assert_eq!(detect_media_type("a.flac"), MediaKind::Audio);
        assert_eq!(detect_media_type("a.woff2"), MediaKind::Font);
        assert_eq!(detect_media_type("TealOrange.cube"), MediaKind::Lut);
        assert_eq!(detect_media_type("a.blend"), MediaKind::Other);
        assert_eq!(detect_media_type("a.unknownext"), MediaKind::Other);
    }

    #[test]
    fn only_image_and_video_have_pixel_resolution() {
        assert!(media_type_has_pixel_resolution(MediaKind::Image));
        assert!(media_type_has_pixel_resolution(MediaKind::Video));
        assert!(!media_type_has_pixel_resolution(MediaKind::Model));
        assert!(!media_type_has_pixel_resolution(MediaKind::Document));
    }

    /// `.ts` 同时是 TypeScript 源码和 MPEG-TS 视频：有路径时必须看内容，
    /// 只看名字的旧入口保持「文本」，免得把源码当视频抽帧。
    #[test]
    fn mpeg_ts_is_told_apart_from_typescript() {
        let dir = std::env::temp_dir().join(format!("cubby-ts-detect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let video = dir.join("clip.ts");
        let mut bytes = vec![0u8; 188 * 4];
        for index in 0..4 {
            bytes[index * 188] = 0x47;
        }
        std::fs::write(&video, &bytes).unwrap();
        assert_eq!(detect_media_type_for_file(&video), MediaKind::Video);
        assert!(looks_like_mpeg_ts(&video));
        assert_eq!(detect_media_type("clip.ts"), MediaKind::Text);

        let script = dir.join("main.ts");
        std::fs::write(&script, b"import { x } from './y';\nexport const a = 1;\n").unwrap();
        assert_eq!(detect_media_type_for_file(&script), MediaKind::Text);
        assert!(!looks_like_mpeg_ts(&script));

        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod texture_extension_tests {
    use super::*;

    #[test]
    fn tx_is_an_image_extension() {
        assert_eq!(detect_media_type("a.tx"), MediaKind::Image);
        assert!(is_image_extension("a.tx"));
    }

    #[test]
    fn texture_helper_accepts_bare_extension_and_filename() {
        // `serpent_thumb::generate` 手里只有裸扩展名，两个写法都必须成立。
        assert!(is_texture_extension("tx"));
        assert!(is_texture_extension("a.tx"));
        assert!(!is_texture_extension("exr"));
    }

    #[test]
    fn resolve_extension_handles_bare_names() {
        // 曾经这里返回空串，导致 `.tx` / `.avif` 的分支永远不命中。
        assert_eq!(resolve_extension("tx"), "tx");
        assert_eq!(resolve_extension("avif"), "avif");
        assert_eq!(resolve_extension(".tx"), "tx");
        assert_eq!(resolve_extension("a.TX"), "tx");
    }
}