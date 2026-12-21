//! 外部图标配置：`<配置根>/icons.json`。
//!
//! 由 `tools/icon-manager.html`（Cubby 图标管理器）导出，让用户在不重新编译的前提下
//! 决定软件里每颗图标「用不用」和「换成什么」。
//!
//! 两层：
//! - `builtin`：键 = 内置 SVG 图标名（`icons.rs` 里那 64 个，如 `folder` / `x` / `star`）
//!   `{"box": {"off": true}}` / `{"box": {"to": "layers"}}` / `{"box": {"svg": "<svg…>"}}`
//! - `library`：键 = 图标库编号（1..331，字符串），`{"12": {"off": true}}` / `{"37": {"to": 120}}`
//!   / `{"99": {"svg": "<svg…>"}}`
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Clone, Debug, Deserialize, Default)]
pub struct Rule {
    #[serde(default)]
    pub off: bool,
    #[serde(default)]
    pub to: Option<serde_json::Value>,
    #[serde(default)]
    pub svg: Option<String>,
}

impl Rule {
    /// `to` 可能是名字（builtin 层）也可能是数字（library 层），分开取。
    pub fn to_name(&self) -> Option<&str> { self.to.as_ref().and_then(|v| v.as_str()) }
    pub fn to_index(&self) -> Option<usize> {
        let v = self.to.as_ref()?;
        v.as_u64().map(|n| n as usize).or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    }
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct IconCfg {
    /// 配置版本：**图标库的编号会随删除而重排**，所以只有 v2 起的 `library` 规则才作数。
    /// （v1 是 331 颗时代的编号，套到 133 颗上会误伤。）
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub builtin: HashMap<String, Rule>,
    #[serde(default)]
    pub library: HashMap<String, Rule>,
}

static CFG: OnceLock<IconCfg> = OnceLock::new();

/// 启动时（或配置目录一变）载入。文件不存在就是空配置。
pub fn load(root: Option<&std::path::Path>) {
    let cfg = root
        .map(|root| root.join("icons.json"))
        .filter(|path| path.is_file())
        // 同步读一次小文件（几 KB），不值得为它开后台线程。
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<IconCfg>(&text).ok())
        .unwrap_or_default();
    let _ = CFG.set(cfg);
}

fn cfg() -> &'static IconCfg {
    CFG.get_or_init(IconCfg::default)
}

/// 内置图标这条名字有没有被改（软件图标层）。
pub fn builtin(name: &str) -> Option<&'static Rule> { cfg().builtin.get(name) }

/// 图标库某个编号有没有被改（图标库层）。`index` 是 1 起的编号。
pub fn library(index: usize) -> Option<&'static Rule> {
    let cfg = cfg();
    if cfg.version < 2 { return None; }
    cfg.library.get(&index.to_string())
}

/// 内置图标最终要加载的 SVG 文本：`Some(bytes)` 表示直接用它（自定义 / 停用）。
pub fn builtin_svg(name: &str) -> Option<&'static str> {
    let rule = builtin(name)?;
    rule.svg.as_deref()
}

/// 这个内置图标是不是被停用了（停用就不画）。
pub fn builtin_off(name: &str) -> bool { builtin(name).map(|r| r.off).unwrap_or(false) }

/// 内置图标的替换目标名（可能为空）。
pub fn builtin_to(name: &str) -> Option<&'static str> {
    builtin(name).and_then(|r| r.to_name())
}

/// 图标库这一颗是否停用（选择器里不出现）。
pub fn library_off(index: usize) -> bool { library(index).map(|r| r.off).unwrap_or(false) }

/// 图标库这一颗要换成的目标编号。
pub fn library_to(index: usize) -> Option<usize> { library(index).and_then(|r| r.to_index()) }

/// 图标库这一颗的自定义 SVG 文本。
pub fn library_svg(index: usize) -> Option<&'static str> { library(index).and_then(|r| r.svg.as_deref()) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_both_layers() {
        let text = r#"{"version":1,"builtin":{"box":{"off":true},"folder":{"to":"layers"},
            "star":{"svg":"<svg/>"}},"library":{"12":{"off":true},"37":{"to":120}}}"#;
        let cfg: IconCfg = serde_json::from_str(text).unwrap();
        assert_eq!(cfg.version, 1);
        assert!(cfg.builtin["box"].off);
        assert_eq!(cfg.builtin["folder"].to_name(), Some("layers"));
        assert_eq!(cfg.builtin["star"].svg.as_deref(), Some("<svg/>"));
        assert!(cfg.library["12"].off);
        assert_eq!(cfg.library["37"].to_index(), Some(120));
    }
    #[test]
    fn empty_or_missing_is_harmless() {
        let cfg: IconCfg = serde_json::from_str("{}").unwrap();
        assert!(cfg.builtin.is_empty() && cfg.library.is_empty());
    }
}
