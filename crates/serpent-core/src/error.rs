//! 核心错误类型。
//!
//! 刻意不依赖 rusqlite / image 等下游 crate 的具体错误类型，统一转成字符串透传，
//! 这样 core 层可以保持在最底层、不产生循环依赖。

use thiserror::Error;

pub type Result<T> = std::result::Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("无效的相对路径 {value:?}：{reason}")]
    InvalidRelativePath { value: String, reason: &'static str },

    #[error("数据库错误：{0}")]
    Database(String),

    #[error("文件系统错误：{0}")]
    Io(String),

    #[error("资源库未初始化：{0}")]
    LibraryNotInitialized(String),

    #[error("未找到：{0}")]
    NotFound(String),

    #[error("参数冲突：{0}")]
    Conflict(String),
}

impl From<std::io::Error> for CoreError {
    fn from(error: std::io::Error) -> Self {
        CoreError::Io(error.to_string())
    }
}
