//! FFmpeg 外挂层。
//!
//! 职责边界：**把媒体文件里的像素取出来**，外加读元数据。缩放、命名、落盘归
//! `serpent-thumb`，这样静态图与视频走同一套「长边内缩放、只缩不放」的策略。
//!
//! ```text
//! serpent-media ──► DynamicImage ──► serpent-thumb ──► artifacts/*.png
//!       │
//!      ffmpeg / ffprobe（外挂，可缺失）
//! ```
//!
//! 工具缺失时的行为是**明确的失败**，不是静默跳过：调用方要把「没装 ffmpeg」
//! 和「这个文件解码不了」区分开呈现给用户。

pub mod frame;
pub mod locate;
pub mod probe;
pub mod waveform;

use std::path::PathBuf;

pub use locate::{availability, ffmpeg, ffprobe, ToolAvailability};

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("缺少外部工具 {0}：{1}")]
    ToolMissing(String, String),

    #[error("探测媒体信息失败：{0}")]
    Probe(String),

    #[error("抽取视频帧失败：{0}")]
    Frame(String),

    #[error("生成音频波形失败：{0}")]
    Waveform(String),
}

impl MediaError {
    /// 是否为「外部工具缺失」类错误。调用方据此给出安装指引而不是重试。
    pub fn is_tool_missing(&self) -> bool {
        matches!(self, MediaError::ToolMissing(_, _))
    }

    /// 工具的绝对路径（若已定位），供诊断输出。
    pub fn tool_path(&self) -> Option<PathBuf> {
        match self {
            MediaError::ToolMissing(name, _) => locate::locate(&[], name),
            _ => None,
        }
    }
}

/// 便捷判断：某个文件是否需要走 FFmpeg 路径。
pub fn needs_external_tool(extension_or_filename: &str) -> bool {
    let extension = serpent_core::media::normalize_extension(extension_or_filename);
    extension.is_empty()
        || serpent_core::media::is_video_extension(&extension)
        || serpent_core::media::is_audio_extension(&extension)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_and_audio_need_the_external_tool() {
        assert!(needs_external_tool("clip.mp4"));
        assert!(needs_external_tool("song.mp3"));
        assert!(needs_external_tool("a/b/c.MOV"));
        assert!(!needs_external_tool("photo.png"));
        assert!(!needs_external_tool("model.blend"));
    }

    #[test]
    fn availability_is_reported_not_assumed() {
        // 只验证不 panic：本机可能装也可能没装 ffmpeg。
        let _ = availability();
    }
}
