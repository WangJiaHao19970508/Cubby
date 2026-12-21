//! 跨平台可移植的相对路径。
//!
//! 移植自原项目 `asset-types.ts` 的 `portableRelativePathSchema`。不变量：
//!
//! - 一律使用 POSIX 分隔符 `/`（Windows 上也如此），保证库可跨平台搬迁
//! - 拒绝绝对路径、盘符、反斜杠、空段、`.` 与 `..`
//!
//! 这条纪律是「资源库可用性」底线的一部分：一旦库里混入带 `\` 或 `..` 的路径，
//! 换平台打开就会出现找不到文件的假象。

use serde::{Deserialize, Serialize};

use crate::error::CoreError;

/// 已经过校验、可安全跨 GUI/存储边界传递的相对路径。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PortableRelativePath(String);

impl PortableRelativePath {
    /// 校验并构造。输入必须是已经归一化为 POSIX 形式的相对路径。
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        if raw.trim().is_empty() {
            return Err(CoreError::InvalidRelativePath {
                value: raw.to_string(),
                reason: "路径为空",
            });
        }
        if raw.starts_with('/') {
            return Err(CoreError::InvalidRelativePath {
                value: raw.to_string(),
                reason: "不允许绝对路径",
            });
        }
        // 盘符形式（C:foo）与 UNC 前导均视为绝对路径。
        let bytes = raw.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
            return Err(CoreError::InvalidRelativePath {
                value: raw.to_string(),
                reason: "不允许盘符限定路径",
            });
        }
        if raw.contains('\\') {
            return Err(CoreError::InvalidRelativePath {
                value: raw.to_string(),
                reason: "必须使用 POSIX 分隔符",
            });
        }
        for segment in raw.split('/') {
            if segment.is_empty() || segment == "." || segment == ".." {
                return Err(CoreError::InvalidRelativePath {
                    value: raw.to_string(),
                    reason: "只允许规范化的相对路径段",
                });
            }
        }
        Ok(Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    /// 父目录相对路径；顶层条目返回 `None`。
    pub fn parent(&self) -> Option<Self> {
        self.0.rfind('/').map(|index| Self(self.0[..index].to_string()))
    }

    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// 末级扩展名（不带点、小写）。无扩展名时返回空串。
    pub fn extension(&self) -> String {
        crate::media::normalize_extension(self.file_name())
    }

    /// 追加一段路径。传入片段中的 `\` 会被视为分隔符。
    pub fn join(&self, segment: &str) -> Result<Self, CoreError> {
        let normalized = to_posix(segment);
        let combined = format!("{}/{}", self.0, normalized.trim_matches('/'));
        Self::parse(&combined)
    }

    /// 是否位于给定目录之下（含目录本身）。
    pub fn is_under(&self, prefix: &str) -> bool {
        let trimmed = prefix.trim_matches('/');
        if trimmed.is_empty() {
            return true;
        }
        self.0 == trimmed || self.0.starts_with(&format!("{trimmed}/"))
    }
}

impl std::fmt::Display for PortableRelativePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for PortableRelativePath {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// 把平台原生路径归一化为 POSIX 形式。
///
/// `C:\art\hero.png` → `C:/art/hero.png`。不做折叠 `.`/`..`，交由
/// [`PortableRelativePath::parse`] 拒绝。
pub fn to_posix(path: &str) -> String {
    path.replace('\\', "/")
}

/// 计算 `candidate` 相对 `root` 的 POSIX 相对路径。
///
/// 用于导入时把源目录下的绝对路径转成库内相对路径。两者必须真有包含关系，
/// 否则返回 `None` —— 宁可不导入，也不写入一条来路不明的相对路径。
pub fn relative_to(root: &std::path::Path, candidate: &std::path::Path) -> Option<PortableRelativePath> {
    let relative = candidate.strip_prefix(root).ok()?;
    let posix = to_posix(&relative.to_string_lossy());
    PortableRelativePath::parse(&posix).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_relative_paths() {
        let path = PortableRelativePath::parse("textures/hero/diffuse.png").unwrap();
        assert_eq!(path.file_name(), "diffuse.png");
        assert_eq!(path.extension(), "png");
        assert_eq!(path.parent().unwrap().as_str(), "textures/hero");
        assert!(path.is_under("textures"));
        assert!(path.is_under("textures/hero/diffuse.png"));
        assert!(!path.is_under("textures/hero/diffuse.pngx"));
    }

    #[test]
    fn rejects_unsafe_forms() {
        for bad in [
            "/abs/path.png",
            "C:/win.png",
            "C:win.png",
            r"back\slash.png",
            "a//b.png",
            "a/./b.png",
            "a/../b.png",
            "",
            "   ",
        ] {
            assert!(PortableRelativePath::parse(bad).is_err(), "应当拒绝: {bad:?}");
        }
    }

    #[test]
    fn normalizes_native_separators_on_join() {
        let root = PortableRelativePath::parse("textures").unwrap();
        let joined = root.join(r"hero\diffuse.png").unwrap();
        assert_eq!(joined.as_str(), "textures/hero/diffuse.png");
    }

    #[test]
    fn computes_relative_paths() {
        let root = std::path::Path::new(r"C:\art");
        let file = std::path::Path::new(r"C:\art\hero\x.png");
        assert_eq!(relative_to(root, file).unwrap().as_str(), "hero/x.png");
        assert!(relative_to(std::path::Path::new(r"C:\other"), file).is_none());
    }
}
