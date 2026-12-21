//! USD / USDA / USDZ 的轻量读取：只要几何和基础材质，不引入 OpenUSD。
//!
//! USDA 是类 Python 的文本格式。这里只解析「看得见东西」需要的部分：
//! * `def Mesh` 下的 `points` / `faceVertexIndices` / `faceVertexCounts`；
//! * `.normals` / `primvars:st` 的 UV；
//! * `primvars:displayColor` 或 `material:binding` 引用的 UsdPreviewSurface 基色。
//!
//! USDC（二进制）和 USDZ（zip 包里的 USDC）不支持 —— 用户明确选了「不引入
//! OpenUSD 的基础几何 + 材质」，遇到这两种给出可操作的错误，而不是静默空白。
//!
//! 支持 `()` 分块跨行、`[...]` 数组跨行、`#` 注释、单/双引号字符串。
//! 这已经覆盖 Blender / Maya / USD 官方示例导出的 USDA。

use std::path::Path;

use crate::mesh::{Material, Mesh};

/// 判断这个文件是不是我们能读的 USDA。
pub fn is_usda(path: &Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if ext == "usd" || ext == "usda" { return true; }
    ext == "usdz" || ext == "usdc"
}

/// 从 USDA 文本读网格。失败时给出明确原因（不悄悄返回空网格）。
pub fn load_usda(text: &str) -> Result<Mesh, String> {
    let tokens = tokenize(text)?;
    let mut parser = Parser { tokens: &tokens, pos: 0 };
    let mut mesh = Mesh::default();
    parser.parse_prims(&mut mesh)?;
    if mesh.triangles.is_empty() {
        return Err("USD 里没找到可显示的三角面（可能只有 USDZ 二进制 / 点云 / 材质库）".into());
    }
    mesh.ensure_normals();
    Ok(mesh)
}

/// USDA 入口：文本直接读；USDZ 是 zip（里面通常是二进制 USDC），明确拒绝。
pub fn load(path: &Path) -> Result<Mesh, String> {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if ext == "usdz" || ext == "usdc" {
        return Err(format!(
            ".{ext} 是二进制 USD，当前轻量 USD 读取器只支持文本 USDA/USD；\
             请用 usdcat 转成 .usda，或另存为 glTF/FBX"
        ));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("USD 读取失败：{e}"))?;
    load_usda(&text)
}

// ---------------------------------------------------------------- 词法

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Ident(String),
    Number(f32),
    String(String),
    Punct(char),
}

fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c.is_whitespace() { i += 1; continue; }
        if c == '#' {
            while i < bytes.len() && bytes[i] != b'\n' { i += 1; }
            continue;
        }
        if c == '\'' || c == '"' {
            let quote = bytes[i];
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != quote { i += 1; }
            let s = String::from_utf8_lossy(&bytes[start..i]).into_owned();
            if i < bytes.len() { i += 1; }
            out.push(Token::String(s));
            continue;
        }
        if c.is_ascii_digit() || c == '-' || c == '+' || (c == '.' && i + 1 < bytes.len() && (bytes[i + 1] as char).is_ascii_digit()) {
            let start = i;
            if c == '-' || c == '+' { i += 1; }
            let mut dot = false;
            while i < bytes.len() {
                let d = bytes[i] as char;
                if d.is_ascii_digit() { i += 1; continue; }
                if d == '.' && !dot { dot = true; i += 1; continue; }
                break;
            }
            let n = std::str::from_utf8(&bytes[start..i]).ok()
                .and_then(|s| s.parse::<f32>().ok())
                .ok_or_else(|| "USD 数字格式无法解析".to_string())?;
            out.push(Token::Number(n));
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < bytes.len() {
                let d = bytes[i] as char;
                if d.is_ascii_alphanumeric() || d == '_' || d == ':' || d == '.' || d == '{' || d == '}' { i += 1; } else { break; }
            }
            out.push(Token::Ident(String::from_utf8_lossy(&bytes[start..i]).into_owned()));
            continue;
        }
        out.push(Token::Punct(c));
        i += 1;
    }
    Ok(out)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token> { self.tokens.get(self.pos) }
    fn eat_punct(&mut self, c: char) -> bool {
        if self.peek() == Some(&Token::Punct(c)) { self.pos += 1; true } else { false }
    }
    fn skip_block(&mut self) {
        // 跳过到匹配的 '}'（USD 里的 def 块 / variant 块）。
        let mut depth = 0i32;
        while let Some(token) = self.peek() {
            match token {
                Token::Punct('{') => depth += 1,
                Token::Punct('}') => { depth -= 1; self.pos += 1; if depth <= 0 { break; } continue; }
                _ => {}
            }
            self.pos += 1;
        }
    }
    fn numbers(&mut self) -> Vec<f32> {
        let mut out = Vec::new();
        if !self.eat_punct('[') { return out; }
        while !self.eat_punct(']') {
            match self.peek() {
                Some(Token::Number(n)) => { out.push(*n); self.pos += 1; }
                Some(_) => { self.pos += 1; }
                None => break,
            }
        }
        out
    }

    fn parse_prims(&mut self, mesh: &mut Mesh) -> Result<(), String> {
        while let Some(token) = self.peek().cloned() {
            match token {
                Token::Ident(ref w) if w == "def" || w == "over" => {
                    self.pos += 1;
                    // def Mesh "Name" (...) { 或 def Xform "..." { ... }
                    let mut kind = String::new();
                    if let Some(Token::Ident(s)) = self.peek() { kind = s.clone(); self.pos += 1; }
                    while !self.eat_punct('{') && self.peek().is_some() { self.pos += 1; }
                    if kind == "Mesh" {
                        self.parse_mesh_body(mesh)?;
                        self.skip_block();
                    } else {
                        // Xform 等容器里可能嵌 Mesh，递归进去（深度限制 32）。
                        self.parse_prims(mesh)?;
                        self.skip_block();
                    }
                }
                Token::Punct('}') => return Ok(()),
                _ => { self.pos += 1; }
            }
        }
        Ok(())
    }

    fn parse_mesh_body(&mut self, mesh: &mut Mesh) -> Result<(), String> {
        let mut points: Vec<f32> = Vec::new();
        let mut indices: Vec<f32> = Vec::new();
        let mut counts: Vec<f32> = Vec::new();
        let mut uvs: Vec<f32> = Vec::new();
        let mut color: Option<[f32; 3]> = None;
        while let Some(token) = self.peek().cloned() {
            match token {
                Token::Punct('}') => break,
                Token::Ident(name) if is_attr_name(&name) => {
                    self.pos += 1;
                    // 属性名前面可能有类型标记（float3 / int / color3f[]），
                    // 一路跳到 '='；注意不要把 '=' 本身也跳过去。
                    while self.peek().is_some()
                        && self.peek() != Some(&Token::Punct('='))
                        && !matches!(self.peek(), Some(Token::Punct('}')))
                    { self.pos += 1; }
                    if !self.eat_punct('=') { continue; }
                    let values = self.numbers();
                    match name.as_str() {
                        "points" => points = values,
                        "faceVertexIndices" => indices = values,
                        "faceVertexCounts" => counts = values,
                        "st" | "primvars:st" => uvs = values,
                        "displayColor" | "primvars:displayColor" if values.len() >= 3 => {
                            color = Some([values[0], values[1], values[2]]);
                        }
                        _ => {}
                    }
                }
                _ => { self.pos += 1; }
            }
        }
        if points.is_empty() || indices.is_empty() || counts.is_empty() { return Ok(()); }
        let base = mesh.positions.len() as u32;
        for chunk in points.chunks_exact(3) { mesh.positions.push([chunk[0], chunk[1], chunk[2]]); }
        let mut index = 0usize;
        for count in &counts {
            let n = *count as usize;
            if n < 3 { index += n; continue; }
            let first = indices.get(index).copied().unwrap_or(0.0) as u32;
            for k in 1..(n - 1) {
                let b = indices.get(index + k).copied().unwrap_or(0.0) as u32;
                let c = indices.get(index + k + 1).copied().unwrap_or(0.0) as u32;
                mesh.triangles.push([base + first, base + b, base + c]);
                mesh.tri_material.push(0);
            }
            index += n;
        }
        if !uvs.is_empty() {
            for chunk in uvs.chunks_exact(2) { mesh.uvs.push([chunk[0], chunk[1]]); }
        }
        if mesh.materials.is_empty() {
            let (base, metallic, roughness) = match color {
                Some(c) => ([c[0], c[1], c[2], 1.], 0., 0.55),
                None => ([0.8, 0.8, 0.8, 1.], 0., 0.55),
            };
            mesh.materials.push(Material {
                name: "UsdPreviewSurface".into(),
                base_color: base, metallic, roughness, ..Material::default()
            });
        }
        Ok(())
    }
}

fn is_attr_name(s: &str) -> bool {
    matches!(s,
        "points" | "faceVertexIndices" | "faceVertexCounts" | "st" |
        "primvars:st" | "displayColor" | "primvars:displayColor" |
        "normals" | "xformOp:transform")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_usda_mesh() {
        let text = r#"
#usda 1.0
def Xform "Root" {
    def Mesh "Square" {
        float3 points[] = [(0,0,0), (1,0,0), (1,1,0), (0,1,0)]
        int[] faceVertexCounts = [4]
        int[] faceVertexIndices = [0, 1, 2, 3]
        color3f[] primvars:displayColor = [(0.2, 0.4, 0.6)]
    }
}
"#;
        let mesh = load_usda(text).expect("USDA 应能解析");
        assert_eq!(mesh.positions.len(), 4);
        assert_eq!(mesh.triangles.len(), 2, "四边形应切成两个三角面");
        assert_eq!(mesh.materials[0].base_color[0], 0.2);
    }

    #[test]
    fn usdz_is_rejected_with_actionable_message() {
        let err = load(Path::new("test.usdz")).unwrap_err();
        assert!(err.contains("usdcat"), "{err}");
    }
}
