//! 媒体缩略图层。
//!
//! 职责：**把任意受支持的媒体变成一张 PNG**，并统一缩放策略（长边内缩放、
//! 只缩不放、Lanczos3）。解码按格式分流：
//!
//! | 格式 | 解码路径 |
//! |---|---|
//! | JPEG/PNG/GIF/WebP/BMP/TIFF/ICO/TGA/PNM/HDR/EXR/DDS/QOI | `image` crate |
//! | AVIF | [`serpent_media`] 抽帧（FFmpeg 外挂） |
//! | PSD / PSB | 自研 [`psd`] 模块（复合图 + RLE/ZIP） |
//! | 相机 RAW（CR2/NEF/ARW/DNG/ORF/RW2/RAF…） | 自研 [`raw`] 模块：`rawloader` 原生解传感器数据，<br>失败才退内嵌 JPEG 预览 |
//! | 视频 | [`serpent_media`] 抽帧（FFmpeg 外挂） |
//! | 音频 | [`serpent_media`] 波形图（FFmpeg 外挂） |
//!
//! 不支持的格式返回 [`ThumbError::Unsupported`] 并带**具体原因**，绝不静默产出
//! 一张空白图 —— 空白图会被当成「这张素材坏了」，比明确的跳过更难排查。

pub mod psd;
pub mod raw;
pub mod tx;

use std::path::Path;

use image::imageops::FilterType;
use image::{DynamicImage, ImageReader};
use serpent_core::media::{
    detect_media_type, is_audio_extension, is_raw_image_extension, is_raw_video_extension,
    is_video_extension, looks_like_mpeg_ts, normalize_extension, MediaKind, IMAGE_EXTENSIONS,
};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, ThumbError>;

/// 缩略图默认长边像素。与原项目卡片场景的分辨率量级一致。
pub const DEFAULT_MAX_EDGE: u32 = 512;

#[derive(Debug, Error)]
pub enum ThumbError {
    #[error("该格式不支持生成缩略图：{0}")]
    Unsupported(String),

    #[error("文件读写失败：{0}")]
    Io(String),

    #[error("图像解码失败：{0}")]
    Decode(String),

    #[error("需要 FFmpeg 外挂：{0}")]
    ExternalTool(String),
}

impl From<std::io::Error> for ThumbError {
    fn from(error: std::io::Error) -> Self {
        ThumbError::Io(error.to_string())
    }
}

impl From<psd::PsdError> for ThumbError {
    fn from(error: psd::PsdError) -> Self {
        match error {
            psd::PsdError::Io(message) => ThumbError::Io(message),
            other => ThumbError::Decode(other.to_string()),
        }
    }
}

impl From<raw::RawError> for ThumbError {
    fn from(error: raw::RawError) -> Self {
        match error {
            raw::RawError::Io(message) => ThumbError::Io(message),
            raw::RawError::NoPreview => {
                ThumbError::Unsupported("RAW 文件里没有可用的 JPEG 预览".to_string())
            }
            other => ThumbError::Decode(other.to_string()),
        }
    }
}

impl From<serpent_media::MediaError> for ThumbError {
    fn from(error: serpent_media::MediaError) -> Self {
        if error.is_tool_missing() {
            ThumbError::ExternalTool(error.to_string())
        } else {
            ThumbError::Decode(error.to_string())
        }
    }
}

/// 一张已生成的缩略图。
#[derive(Debug, Clone, PartialEq)]
pub struct Thumbnail {
    /// 相对 artifacts 目录的文件名。
    pub file_name: String,
    /// 缩略图自身尺寸。
    pub width: u32,
    pub height: u32,
    /// 源图尺寸，供卡片先占位再取图（避免布局跳动）。
    pub source_width: u32,
    pub source_height: u32,
    pub byte_size: u64,
}

/// 缩略图文件名。带长边参数，便于将来同一资产保留多档尺寸。
pub fn thumbnail_file_name(asset_id: &str, max_edge: u32) -> String {
    format!("{asset_id}.{max_edge}.png")
}

/// 该扩展名是否能生成缩略图。
///
/// 视频与音频依赖外挂 FFmpeg：这里返回 `true`，因为**装了 ffmpeg 就能出图**；
/// 具体在 `generate` 里才判定工具是否真的存在。这样 `info`/导入统计不会把视频
/// 一律算成「永久不支持」。
pub fn is_supported(extension_or_filename: &str) -> bool {
    // 用带兜底的 `resolve_extension`：裸扩展名（`"tx"`）也要能判定，
    // `normalize_extension` 只认文件名 / 带点写法。
    let extension = serpent_core::media::resolve_extension(extension_or_filename);
    if extension.is_empty() {
        return false;
    }
    if is_raw_video_extension(&extension) {
        return false;
    }
    if is_video_extension(&extension) || is_audio_extension(&extension) {
        return true;
    }
    if matches!(extension.as_str(), "psd" | "psb") {
        return true;
    }
    if is_raw_image_extension(&extension) {
        return true;
    }
    IMAGE_EXTENSIONS.contains(&extension.as_str()) && !matches!(extension.as_str(), "svg")
}

/// 必须借 FFmpeg 才能解码的**静态图**扩展名。
///
/// 与视频/音频的区别在于：这些文件的媒体类型仍是 `image`，只是解码器不在
/// `image` crate 里。单独列出，避免把 AVIF 从图片分类里挪出去。
pub fn is_ffmpeg_image_extension(extension_or_filename: &str) -> bool {
    // 必须用带兜底的 `resolve_extension`：`generate` 传进来的是**裸扩展名**，
    // 而 `normalize_extension` 只认文件名 / 带点写法，会把 `"avif"` 判成没有扩展名
    //（这里曾经因此让 AVIF 的 ffmpeg 分支永远不命中，回落 `image` crate 后失败）。
    matches!(serpent_core::media::resolve_extension(extension_or_filename).as_str(), "avif")
}

/// OIIO 的 tiled 纹理（`.tx`）。
///
/// 容器通常是**分块 TIFF + JPEG 压缩 + YCbCr 色彩模型**（HDR 时是分块 EXR）。
/// `image`/`tiff` 直接拒收（"Unhandled TIFF color type YCbCr"），所以走 FFmpeg；
/// 而且它常是 4K/8K，必须让 ffmpeg 解码时就缩到目标尺寸 —— 先解全尺寸再缩，
/// 一张 8K 纹理就是 268 MB。
pub fn is_texture_extension(extension_or_filename: &str) -> bool {
    serpent_core::media::is_texture_extension(extension_or_filename)
}

/// 给出该扩展名不支持的原因，用于向用户解释而不是无声跳过。
///
/// 措辞要分清「这是矢量/三维/文本，本来就没有栅格缩略图」和「这个扩展名我不认识」——
/// 把 `.blend` 说成「未知格式」会让用户以为程序坏了。
pub fn unsupported_reason(extension_or_filename: &str) -> Option<&'static str> {
    let extension = serpent_core::media::resolve_extension(extension_or_filename);
    match extension.as_str() {
        "svg" => return Some("SVG 是矢量格式，不经过光栅缩放"),
        "" => return Some("文件没有扩展名"),
        other if serpent_core::media::is_raw_video_extension(other) => {
            return Some("视频 RAW（BRAW / R3D / ARX）是厂商私有封装，解码必须挂官方 SDK")
        }
        other if is_video_extension(other) => return Some("视频抽帧需要 FFmpeg 外挂（未安装）"),
        other if is_audio_extension(other) => return Some("音频波形需要 FFmpeg 外挂（未安装）"),
        other if is_ffmpeg_image_extension(other) => {
            return Some("AVIF 解码需要 FFmpeg 外挂（未安装）")
        }
        _ => {}
    }

    Some(match detect_media_type(&extension) {
        MediaKind::Model => "三维模型不生成栅格缩略图",
        MediaKind::Document => "文档格式不生成栅格缩略图",
        MediaKind::Font => "字体文件不生成栅格缩略图",
        MediaKind::Text => "纯文本不生成栅格缩略图",
        // 走到这里说明扩展名不在媒体注册表里 —— 那才是真正的「不认识」。
        _ => "该格式不在缩略图支持列表内",
    })
}

/// 生成缩略图并写入 `out_dir`，返回相对文件名与尺寸信息。
///
/// 长边按 `max_edge` 缩放，只缩不放（放大只会变糊且白占体积）。
/// 动画 GIF 取首帧 —— 与原项目卡片行为一致。
pub fn generate(
    source: &Path,
    asset_id: &str,
    out_dir: &Path,
    max_edge: u32,
) -> Result<Thumbnail> {
    if max_edge == 0 {
        return Err(ThumbError::Decode("缩略图长边必须大于 0".to_string()));
    }

    // 传文件名而不是 `path.extension()`：后者的返回值不带点，会被
    // `normalize_extension` 判成「没有扩展名」（它期望文件名或 `.ext`）。
    let file_name = source
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let extension = normalize_extension(&file_name);

    // `.ts` 既可能是 TypeScript 源码也可能是 MPEG-TS 视频：只有内容像 TS 流
    // 才按视频走 FFmpeg，源码继续判成不支持（文本组另有自己的缩略图）。
    let ts_video = extension == "ts" && looks_like_mpeg_ts(source);

    if !is_supported(&file_name) && !ts_video {
        let reason = unsupported_reason(&file_name).unwrap_or("未知格式");
        return Err(ThumbError::Unsupported(format!("{file_name} — {reason}")));
    }

    // ---- 按格式分流解码 ----
    // `source_edge` 只在「ffmpeg 已经帮我们缩过」时有值：那时帧不再是原始尺寸，
    // 卡片上要显示的 `1920×1080` 得从 ffprobe 的元数据里取，不能拿缩略图量。
    let mut source_edge: Option<(u32, u32)> = None;
    let image: DynamicImage = if matches!(extension.as_str(), "psd" | "psb") {
        psd::decode_file(source)?.to_dynamic()
    } else if is_video_extension(&extension) || ts_video {
        // 视频走「解码时就缩放」的那条：全尺寸帧存 PNG 再解回来，光解码就够把
        // 一屏 60 个片子的首屏拖成十几秒（用户 2026-12-03：「换到固态还是慢」）。
        match serpent_media::frame::decode_poster_scaled(source, max_edge) {
            Ok((frame, info)) => {
                source_edge = info.width.zip(info.height);
                frame
            }
            // 2026-11-07 用户「这是个音频，能不能和其他音频一样应该显示成波纹」：
            // 容器扩展名是视频（webm / mkv / mp4 / m4a 都可能），里面其实只有一条
            // 音频流 —— 抽帧必然失败，卡片就只剩一个「视频」占位图标。这时退回
            // 波形图，和本地音频文件长得一样。
            Err(_) if is_audio_only(source) => {
                let wave_height = (max_edge / 2).max(64);
                serpent_media::waveform::waveform_image(source, max_edge, wave_height)?
            }
            Err(error) => return Err(error.into()),
        }
    } else if is_texture_extension(&extension) {
        // `.tx`（OIIO tiled 纹理）：自己解析分块 TIFF + 拼 JPEG 表来解。
        //
        // 不能交给 FFmpeg：它能打开、也不报错，但解出来是**纯色**
        //（实测混凝土漫反射期望 ~134/134/134，FFmpeg 给 0/135/0、std=0）。
        // `image`/`tiff` 也不行（拒收 YCbCr）。EXR 容器的 tx 等解析失败时再退回 FFmpeg。
        match tx::decode(source, max_edge) {
            Ok(image) => image,
            Err(_) => {
                // 不是所有 `.tx` 都是 OIIO 分块 TIFF：素材库里常有「普通 PNG/JPEG
                // 改扩展名成 .tx」或别的 tiled TIFF 变体。查看器那条路
                //（`preview::raster`）用 `image` crate 按魔数嗅探，照样能显示；
                // 缩略图以前却直接退 FFmpeg —— FFmpeg 打开分块 TIFF 不报错，
                // 但解出来是纯黑/纯色，于是「查看器有图、卡片是黑的」
                //（用户 2026-12-08：`lan_Normal_2048.tx`）。
                // 这里和查看器对齐：按魔数先解一次，解不了才交给 FFmpeg。
                match decode_oriented(source) {
                    Ok(image) => image,
                    Err(_) => match serpent_media::frame::decode_poster_scaled(source, max_edge) {
                        Ok((frame, info)) => {
                            source_edge = info.width.zip(info.height);
                            frame
                        }
                        Err(error) => return Err(error.into()),
                    },
                }
            }
        }
    } else if is_ffmpeg_image_extension(&extension) {
        // AVIF 和视频共用 ffmpeg 那条路（`image` crate 只带 AV1 编码器不带解码器），
        // 但它是静态图，不需要为速度牺牲原始尺寸。
        match serpent_media::frame::decode_poster(source) {
            Ok((frame, _info)) => frame,
            Err(error) => return Err(error.into()),
        }
    } else if is_audio_extension(&extension) {
        // 波形图按目标尺寸直接渲染，避免先解出大图再缩小。
        // 高度取长边的一半（2:1）：以前是死写 96，卡片上被压成一条细带，
        // 波形根本看不出起伏。
        let wave_height = (max_edge / 2).max(64);
        serpent_media::waveform::waveform_image(source, max_edge, wave_height)?
    } else if is_raw_image_extension(&extension) {
        // 原生先来：解传感器数据，自己去做马赛克 / 白平衡 / 色彩矩阵；
        // 解不了（未知机型、X-Trans、CR3 这种 rawloader 还不认的封装）才退内嵌 JPEG。
        let raw = raw::decode_best(source, max_edge)?;
        source_edge = Some(raw.declared_dimensions());
        raw.to_dynamic()
    } else {
        decode_oriented(source)?
    };

    write_png_sized(image, asset_id, out_dir, max_edge, source_edge)
}

/// 这个容器里是不是**只有音频流**（扩展名是视频，内容其实是声音）。
///
/// webm / mkv / mp4 都是「容器」而不是「编码」：yt-dlp 之类下下来的成品经常是
/// 一个 webm 里只装一条 opus 音频。抽帧必然失败，但波形图完全画得出来。
fn is_audio_only(source: &Path) -> bool {
    serpent_media::probe::probe(source)
        .map(|info| !info.has_video() && info.has_audio())
        .unwrap_or(false)
}

/// 解码并按 EXIF 方向摆正。
///
/// JPEG / TIFF / WebP 里存的是传感器排出来的像素，`Orientation` 才说明「该怎么看」。
/// 资源管理器和照片应用都会照着转 —— 一张 1456×10800 的竖条在那边显示是横的，
/// 不转就成了用户说的「为啥在软件里成竖向的了」。`image` crate 默认**不**应用
/// 方向（`decode()` 只管像素），必须自己问解码器要方向再转。
///
/// 方向拿不到（解码器不支持、EXIF 损坏）就按原样返回，宁可显示「没转」
/// 也不要因为一个坏 EXIF 丢掉整张图。
pub fn decode_oriented(source: &Path) -> Result<DynamicImage> {
    use image::ImageDecoder;

    let reader = ImageReader::open(source)
        .map_err(|error| ThumbError::Io(error.to_string()))?
        // 按魔数嗅探真实格式，而不是盲信扩展名。原项目专门要求覆盖
        // 「格式声明和内容不一致」的文件，这里同样不信任扩展名。
        .with_guessed_format()
        .map_err(|error| ThumbError::Io(error.to_string()))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| ThumbError::Decode(error.to_string()))?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder)
        .map_err(|error| ThumbError::Decode(error.to_string()))?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// 这个方向会不会把宽高对调（90° / 270° 那四档）。
fn swaps_axes(orientation: image::metadata::Orientation) -> bool {
    use image::metadata::Orientation;
    matches!(
        orientation,
        Orientation::Rotate90 | Orientation::Rotate270 | Orientation::Rotate90FlipH | Orientation::Rotate270FlipH
    )
}

/// 缩放并落盘。所有解码路径共用，保证「长边内缩放、只缩不放」只有一份实现。
pub fn write_png(
    image: DynamicImage,
    asset_id: &str,
    out_dir: &Path,
    max_edge: u32,
) -> Result<Thumbnail> {
    write_png_sized(image, asset_id, out_dir, max_edge, None)
}

/// 同 [`write_png`]，但可以显式声明源尺寸。
///
/// 视频这条路上帧已经被 ffmpeg 缩过了，`image` 自己的宽高是缩略图尺寸；
/// 卡片上要显示的原始分辨率由 `source` 给。
pub fn write_png_sized(
    image: DynamicImage,
    asset_id: &str,
    out_dir: &Path,
    max_edge: u32,
    source: Option<(u32, u32)>,
) -> Result<Thumbnail> {
    let (source_width, source_height) = source.unwrap_or((image.width(), image.height()));
    if source_width == 0 || source_height == 0 {
        return Err(ThumbError::Decode("解出的图像尺寸为 0".to_string()));
    }

    // 缩放按**手上这张图**的比例，绝不按 `source`。
    //
    // `source` 是容器里写的编码尺寸：手机竖拍的片子写着 1920×1080，而 ffmpeg 抽帧时
    // 已经按显示矩阵转成了 1080×1920。以前这里用 `source` 算目标尺寸再
    // `resize_exact`，等于把竖屏画面硬塞进 16:9 —— 整张图被压扁
    //（用户 2026-12-12：「手机拍摄的视频很多比例不对，导致都是压扁的」）。
    // 尺寸标签 / 侧栏过滤仍然用 `source`（那是源素材的真实像素）。
    let (width, height) = fit_within(image.width(), image.height(), max_edge);
    // 和**手上这张图**比，而不是和源尺寸比：视频帧进到这里时已经缩好了，
    // 再按 source 判一次就会多做一遍无意义的重采样（Lanczos 不便宜）。
    let scaled = if (width, height) == (image.width(), image.height()) {
        image
    } else {
        image.resize_exact(width, height, FilterType::Lanczos3)
    };

    std::fs::create_dir_all(out_dir)?;
    let file_name = thumbnail_file_name(asset_id, max_edge);
    let target = out_dir.join(&file_name);
    scaled
        .save(&target)
        .map_err(|error| ThumbError::Decode(error.to_string()))?;

    let byte_size = std::fs::metadata(&target).map(|data| data.len()).unwrap_or(0);
    // 源尺寸写一份旁文件：卡片上那行 `1920×1080` 和「最小边长」筛选都靠它。
    // 以前是每次进目录都重新探测一遍（视频那就要起 ffprobe），现在缓存命中就
    // 直接读这 10 个字节。
    let _ = std::fs::write(
        target.with_extension("dims"),
        format!("{source_width}x{source_height}"),
    );

    Ok(Thumbnail {
        file_name,
        width,
        height,
        source_width,
        source_height,
        byte_size,
    })
}

/// 保持比例地装进 `max_edge × max_edge` 的框里，且不放大。
pub fn fit_within(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let long_edge = width.max(height);
    if long_edge == 0 {
        return (width, height);
    }
    if long_edge <= max_edge {
        return (width, height);
    }
    // 用 u64 中间量，避免超大图乘以 max_edge 时溢出 u32。
    let scaled_width = (u64::from(width) * u64::from(max_edge) / u64::from(long_edge)) as u32;
    let scaled_height = (u64::from(height) * u64::from(max_edge) / u64::from(long_edge)) as u32;
    (scaled_width.max(1), scaled_height.max(1))
}

/// 只读文件头拿图片尺寸，不解码像素。
///
/// 大图（尤其 4K 以上）完整解码一次要几百毫秒，而导入阶段只需要宽高来布局卡片，
/// 所以这里走 header-only 路径。读不到返回 `None`，由调用方决定是否记为失败。
///
/// 视频与 RAW 走各自的探测路径（前者问 ffprobe，后者解内嵌预览）。
pub fn read_dimensions(source: &Path) -> Option<(u32, u32)> {
    let file_name = source
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let extension = normalize_extension(&file_name);
    if is_video_extension(&extension) || is_ffmpeg_image_extension(&extension) || is_texture_extension(&extension) {
        // `.tx` 自己解析 IFD 就够，不必惊动 ffprobe（1.7MB 的文件要读整个 IFD 链）。
        if is_texture_extension(&extension) {
            if let Some(dimensions) = tx::dimensions(source) {
                return Some(dimensions);
            }
        }
        if let Ok(info) = serpent_media::probe::probe(source) {
            if let (Some(width), Some(height)) = (info.width, info.height) {
                return Some((width, height));
            }
        }
        return None;
    }
    if is_raw_image_extension(&extension) {
        // 先读文件头（前一兆字节的 IFD）拿传感器尺寸，读不到才退回解内嵌预览。
        if let Some(dimensions) = raw::header_dimensions(source) {
            return Some(dimensions);
        }
        return raw::decode(source)
            .ok()
            .map(|image| image.declared_dimensions());
    }
    // PSD/PSB 走自己的头部读取：`image` crate 不认识这种格式，直接问它会失败，
    // 表现就是「读取图片尺寸失败」而缩略图其实生成得好好的。
    if matches!(extension.as_str(), "psd" | "psb") {
        return psd::read_dimensions(source).ok();
    }

    // 必须 `with_guessed_format()`：`image::image_dimensions` 是按路径扩展名选解码器的，
    // 遇到「扩展名和内容不符」的文件（素材库里很常见：把 PNG 存成 .jpg）会解码失败。
    // 这里与 `generate` 保持一致 —— 都按魔数嗅探真实格式。
    //
    // 尺寸同样要过 EXIF 方向：卡片上写「1456×10800」而图是横的，用户一眼就看出来
    // 这两个数没跟着转。9 个方向里只有 4 个对调宽高，见 `swaps_axes`。
    use image::ImageDecoder;
    let reader = ImageReader::open(source).ok()?.with_guessed_format().ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let (width, height) = decoder.dimensions();
    Some(if swaps_axes(orientation) { (height, width) } else { (width, height) })
}

/// 能生成缩略图的媒体类型。
///
/// 与 [`applies_to`] 共用同一份清单 —— 分开放必然会出现「查询按 image 过滤、
/// 路由却支持 video」这种脱节，表现就是视频永远拿不到封面。
pub const THUMBNAILABLE_KINDS: [MediaKind; 3] =
    [MediaKind::Image, MediaKind::Video, MediaKind::Audio];

/// 缩略图是否适用于该媒体类型。
///
/// 视频与音频在**装有 FFmpeg** 的前提下同样可出图，因此一并返回 `true`。
pub fn applies_to(kind: MediaKind) -> bool {
    THUMBNAILABLE_KINDS.contains(&kind)
}

/// 供 CLI 展示：当前 FFmpeg 外挂是否就绪。
pub fn external_tool_status() -> serpent_media::ToolAvailability {
    serpent_media::availability()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn write_png(path: &Path, width: u32, height: u32) {
        let mut image = RgbImage::new(width, height);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            *pixel = Rgb([(x % 256) as u8, (y % 256) as u8, 128]);
        }
        image.save(path).unwrap();
    }

    #[test]
    fn fit_within_preserves_aspect_and_never_upscales() {
        assert_eq!(fit_within(4000, 2000, 512), (512, 256));
        assert_eq!(fit_within(2000, 4000, 512), (256, 512));
        // 小于目标长边时原样返回。
        assert_eq!(fit_within(100, 80, 512), (100, 80));
        // 极端细长图不能退化成 0。
        assert_eq!(fit_within(10000, 3, 512), (512, 1));
    }

    #[test]
    fn generates_and_scales_real_image() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("hero.png");
        write_png(&source, 1024, 512);
        let out = temp.path().join("thumbnails");

        let thumb = generate(&source, "asset_test", &out, 256).unwrap();
        assert_eq!((thumb.width, thumb.height), (256, 128));
        assert_eq!((thumb.source_width, thumb.source_height), (1024, 512));
        assert!(thumb.byte_size > 0);
        assert!(out.join(&thumb.file_name).exists());
    }

    /// 造一张带 EXIF Orientation 的 JPEG：在 SOI 后面插一段最小 APP1。
    ///
    /// 相机 / 手机拍的照片都是「把传感器像素原样存下来 + 在 EXIF 里记一个方向」，
    /// 资源管理器照着转、我们以前不转 —— 一张 1456×10800 的竖条在那边是横的，
    /// 在 Cubby 里成了竖的（2026-11-02 用户报的问题）。
    fn jpeg_with_orientation(width: u32, height: u32, orientation: u16) -> Vec<u8> {
        let picture =
            image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]));
        let mut buffer = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut buffer)
            .encode_image(&picture)
            .unwrap();

        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II\x2a\x00\x08\x00\x00\x00"); // little-endian TIFF 头
        tiff.extend_from_slice(&1u16.to_le_bytes()); // IFD0 只有一个条目
        tiff.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation
        tiff.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_le_bytes()); // count
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes()); // 值域补到 4 字节
        tiff.extend_from_slice(&0u32.to_le_bytes()); // 没有下一个 IFD

        let mut app1 = Vec::new();
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);

        let mut out = Vec::new();
        out.extend_from_slice(&buffer[..2]); // SOI
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&app1);
        out.extend_from_slice(&buffer[2..]);
        out
    }

    #[test]
    fn exif_orientation_is_applied_when_decoding() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("portrait.jpg");
        // 40×20 存盘 + orientation=6（顺时针 90°）= 应该看成 20×40
        std::fs::write(&source, jpeg_with_orientation(40, 20, 6)).unwrap();
        let image = decode_oriented(&source).unwrap();
        assert_eq!((image.width(), image.height()), (20, 40));
        // 尺寸查询也得跟着转，否则卡片上写 40×20 而图是竖的。
        assert_eq!(read_dimensions(&source), Some((20, 40)));
    }

    #[test]
    fn orientation_one_leaves_the_picture_alone() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("flat.jpg");
        std::fs::write(&source, jpeg_with_orientation(40, 20, 1)).unwrap();
        let image = decode_oriented(&source).unwrap();
        assert_eq!((image.width(), image.height()), (40, 20));
        assert_eq!(read_dimensions(&source), Some((40, 20)));
    }

    #[test]
    fn generated_thumbnail_follows_orientation() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("tall.jpg");
        std::fs::write(&source, jpeg_with_orientation(80, 40, 6)).unwrap();
        let out = temp.path().join("thumbnails");
        let thumb = generate(&source, "asset_rotated", &out, 512).unwrap();
        // 源图尺寸报的是「摆正之后」的，缩略图本身也得是竖的。
        assert_eq!((thumb.source_width, thumb.source_height), (40, 80));
        assert_eq!((thumb.width, thumb.height), (40, 80));
    }

    #[test]
    fn video_frame_keeps_its_own_aspect_instead_of_being_squashed() {
        // 竖拍手机视频：容器写着 1920×1080，ffmpeg 抽出来的帧其实是 180×320（竖的）。
        // 以前按容器尺寸算目标再 resize_exact，得出 320×180 —— 画面被压扁。
        let temp = tempfile::tempdir().unwrap();
        let frame = DynamicImage::ImageRgba8(image::RgbaImage::new(180, 320));
        let out = temp.path().join("thumbnails");
        let thumb = write_png_sized(frame, "asset_portrait", &out, 320, Some((1920, 1080))).unwrap();
        assert_eq!((thumb.width, thumb.height), (180, 320), "缩略图尺寸必须跟帧自己的比例");
        // 卡片上那一行仍然报源素材的真实分辨率（探测时已换算成显示尺寸）。
        assert_eq!((thumb.source_width, thumb.source_height), (1920, 1080));
        let saved = image::image_dimensions(out.join(&thumb.file_name)).unwrap();
        assert_eq!(saved, (180, 320), "落盘的图不能被拉成 16:9");
    }

    /// 真机复现：手机竖拍 = 编码尺寸是横的 + 显示矩阵转 90°。
    ///
    /// 没有 ffmpeg（或版本太老不支持 `-display_rotation`）就跳过 —— 这条测试
    /// 靠外部工具造样本，不能因此把整套测试判成失败。
    #[test]
    fn rotated_phone_video_keeps_a_portrait_thumbnail() {
        let Ok(ffmpeg) = serpent_media::locate::ffmpeg() else { return };
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("base.mp4");
        let ok = std::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25:duration=1",
                "-pix_fmt", "yuv420p",
            ])
            .arg(&base)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !ok {
            return;
        }
        let rotated = temp.path().join("rotated.mp4");
        let ok = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-display_rotation", "90", "-i"])
            .arg(&base)
            .args(["-c", "copy"])
            .arg(&rotated)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !ok {
            return;
        }
        // 探测必须报「显示尺寸」，而不是容器里的编码尺寸。
        let info = serpent_media::probe::probe(&rotated).unwrap();
        assert_eq!((info.width, info.height), (Some(180), Some(320)), "竖拍视频要报 180×320");
        let out = temp.path().join("thumbnails");
        let thumb = generate(&rotated, "asset_rotated_video", &out, 160).unwrap();
        // 旧实现这里会得到 160×90 的横条（画面被压扁），现在是竖的。
        assert!(
            thumb.height > thumb.width,
            "竖拍视频的缩略图必须是竖的，实际 {}×{}",
            thumb.width,
            thumb.height
        );
        assert_eq!((thumb.source_width, thumb.source_height), (180, 320));
    }

    #[test]
    fn small_image_is_copied_at_original_size() {        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("tiny.png");
        write_png(&source, 64, 64);
        let out = temp.path().join("thumbnails");

        let thumb = generate(&source, "asset_tiny", &out, 512).unwrap();
        assert_eq!((thumb.width, thumb.height), (64, 64));
    }

    #[test]
    fn svg_is_rejected_with_a_reason() {        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("icon.svg");
        std::fs::write(&source, b"<svg xmlns='http://www.w3.org/2000/svg'/>").unwrap();

        let error = generate(&source, "asset_svg", temp.path(), 256).unwrap_err();
        assert!(matches!(error, ThumbError::Unsupported(_)));
        assert!(format!("{error}").contains("矢量"));
    }

    #[test]
    fn zero_max_edge_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("a.png");
        write_png(&source, 8, 8);
        let error = generate(&source, "asset_zero", temp.path(), 0).unwrap_err();
        assert!(matches!(error, ThumbError::Decode(_)));
    }

    #[test]
    fn video_and_audio_are_routable() {
        // 不实际调 ffmpeg（测试机可能没装），只验证路由判定。
        assert!(is_supported("clip.mp4"));
        assert!(is_supported("song.flac"));
        assert!(is_supported("a/b/c.MOV"));
        assert!(is_supported("poster.psd"));
        assert!(is_supported("raw.CR2"));
        assert!(!is_supported("icon.svg"));
        assert!(!is_supported("README"));
    }

    #[test]
    fn read_dimensions_works_for_plain_images() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("sized.png");
        write_png(&source, 300, 120);
        assert_eq!(read_dimensions(&source), Some((300, 120)));
    }

    #[test]
    fn read_dimensions_ignores_a_lying_extension() {
        // 回归：素材库里「PNG 存成 .jpg」极其常见。`image::image_dimensions` 是按
        // 扩展名选解码器的，会直接解码失败；必须和 `generate` 一样按魔数嗅探。
        let temp = tempfile::tempdir().unwrap();
        let mislabeled = temp.path().join("photo.jpg");
        write_png(&mislabeled, 321, 123);
        assert_eq!(read_dimensions(&mislabeled), Some((321, 123)));

        // 缩略图与尺寸读取必须给出同一个答案，否则会出现「有图标但没尺寸」。
        let out = temp.path().join("thumbnails");
        let thumb = generate(&mislabeled, "asset_lying", &out, 512).unwrap();
        assert_eq!((thumb.source_width, thumb.source_height), (321, 123));
    }

    #[test]
    fn read_dimensions_handles_psd_header() {        // 回归：PSD 曾经走 `image::image_dimensions`，那条路径不认识 PSD，
        // 结果缩略图生成正常但尺寸永远是空，最小宽度筛选因此永远命中不了。
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("layout.psd");
        let mut data = Vec::new();
        data.extend_from_slice(b"8BPS");
        data.extend_from_slice(&1u16.to_be_bytes());
        data.extend_from_slice(&[0u8; 6]);
        data.extend_from_slice(&3u16.to_be_bytes()); // 通道数
        data.extend_from_slice(&48u32.to_be_bytes()); // 高
        data.extend_from_slice(&64u32.to_be_bytes()); // 宽
        data.extend_from_slice(&8u16.to_be_bytes());
        data.extend_from_slice(&3u16.to_be_bytes());
        std::fs::write(&source, &data).unwrap();
        assert_eq!(read_dimensions(&source), Some((64, 48)));

        // 只有 10 字节的残缺文件：不能 panic，返回 None。
        let broken = temp.path().join("broken.psd");
        std::fs::write(&broken, b"8BPS\x00\x01").unwrap();
        assert_eq!(read_dimensions(&broken), None);
    }

    #[test]
    fn thumbnailable_kinds_match_applies_to() {
        // 清单与判定必须同步，否则查询过滤与解码路由会脱节。
        assert!(applies_to(MediaKind::Image));
        assert!(applies_to(MediaKind::Video));
        assert!(applies_to(MediaKind::Audio));
        assert!(!applies_to(MediaKind::Text));
        assert!(!applies_to(MediaKind::Model));
        for kind in THUMBNAILABLE_KINDS {
            assert!(applies_to(kind));
        }
    }
}

#[cfg(test)]
mod texture_routing_tests {
    use super::*;

    #[test]
    fn tx_is_supported_and_routes_to_texture_branch() {
        // `.tx` 走 ffmpeg 分支（分块 TIFF + YCbCr，`image` crate 解不了）。
        assert!(is_supported("tx"));
        assert!(is_supported("a.tx"));
        assert!(is_texture_extension("tx"));
    }

    #[test]
    fn avif_branch_matches_a_bare_extension() {
        // 回归：`generate` 传的是裸扩展名，以前这里匹配不到，AVIF 会掉进
        // `image` crate 的解码路径然后失败。
        assert!(is_ffmpeg_image_extension("avif"));
        assert!(is_ffmpeg_image_extension("a.avif"));
        assert!(!is_ffmpeg_image_extension("tx"));
    }

    /// 回归（2026-12-08）：普通 PNG 改扩展名成 `.tx` 时，`tx::decode` 会因
    /// 「不是 TIFF」失败。以前直接退 FFmpeg，解出来是纯黑 —— 卡片黑但查看器
    /// 能显示（查看器按魔数嗅探）。修复后应先按魔数用 image crate 解。
    #[test]
    fn png_disguised_as_tx_still_gets_a_thumbnail() {
        use image::{Rgb, RgbImage};
        let temp = tempfile::tempdir().unwrap();
        let mut picture = RgbImage::new(64, 64);
        for (x, y, pixel) in picture.enumerate_pixels_mut() {
            *pixel = Rgb([x as u8 * 4, y as u8 * 4, 128]);
        }
        // `image` 按扩展名选编码器，先存成 .png 再改名成 .tx 伪装。
        let png = temp.path().join("lan_Normal_2048.png");
        picture.save(&png).unwrap();
        let source = temp.path().join("lan_Normal_2048.tx");
        std::fs::copy(&png, &source).unwrap();

        let out = temp.path().join("thumbnails");
        let thumb = generate(&source, "asset_fake_tx", &out, 320).unwrap();
        let decoded = image::open(out.join(&thumb.file_name)).unwrap().to_rgba8();
        // 卡片不能是纯黑：角落像素应保留源图的颜色。
        let corner = decoded.get_pixel(2, 2);
        assert!(
            corner[0] as u32 + corner[1] as u32 + corner[2] as u32 > 30,
            "伪装成 tx 的 PNG 缩略图不该是黑的：{corner:?}"
        );
    }
}