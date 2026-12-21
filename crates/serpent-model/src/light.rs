//! 轻量三维格式：PLY / COLLADA(.dae)。
//!
//! 这两个格式的共同点是「没有重型 SDK 也能拿到几何和基础材质」。
//! 目标不是做完整 DCC 转换器，而是让 Cubby 能打开、能旋转、能看清结构：
//! * PLY：ascii / binary_little_endian / binary_big_endian，三角面与多边形扇切；
//! * DAE：几何 source、vertices、triangles/polylist、diffuse 颜色与贴图。
//!
//! 不支持的分支（顶点色逐顶点保留、碰撞体、动画、相机灯光）直接降级，
//! 不引入 `roxmltree` / `ply-rs` 这类新依赖。

use std::collections::HashMap;
use std::path::Path;

use crate::mesh::{Material, Mesh, Texture};

// ---------------------------------------------------------------- PLY

#[derive(Clone, Copy)]
enum Scalar {
    I8, U8, I16, U16, I32, U32, F32, F64,
}

impl Scalar {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "char" | "int8" => Self::I8,
            "uchar" | "uint8" => Self::U8,
            "short" | "int16" => Self::I16,
            "ushort" | "uint16" => Self::U16,
            "int" | "int32" => Self::I32,
            "uint" | "uint32" => Self::U32,
            "float" | "float32" => Self::F32,
            "double" | "float64" => Self::F64,
            _ => return None,
        })
    }
    fn size(self) -> usize {
        match self {
            Self::I8 | Self::U8 => 1,
            Self::I16 | Self::U16 => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }
    fn ascii(self, s: &str) -> Option<f64> {
        match self {
            Self::I8 | Self::I16 | Self::I32 => s.parse::<i64>().ok().map(|v| v as f64),
            Self::U8 | Self::U16 | Self::U32 => s.parse::<u64>().ok().map(|v| v as f64),
            Self::F32 | Self::F64 => s.parse::<f64>().ok(),
        }
    }
}

#[derive(Clone)]
struct Property {
    name: String,
    scalar: Scalar,
    list_count: Option<Scalar>,
}

#[derive(Clone)]
struct Element {
    name: String,
    count: usize,
    props: Vec<Property>,
}

#[derive(Clone, Copy, PartialEq)]
enum PlyFormat { Ascii, Little, Big }

struct BinReader<'a> {
    data: &'a [u8],
    pos: usize,
    little: bool,
}

impl<'a> BinReader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(n).ok_or("PLY 数据长度溢出")?;
        let slice = self.data.get(self.pos..end).ok_or("PLY 数据被截断")?;
        self.pos = end;
        Ok(slice)
    }
    fn scalar(&mut self, t: Scalar) -> Result<f64, String> {
        let bytes = self.take(t.size())?;
        let le = self.little;
        Ok(match t {
            Scalar::I8 => i8::from_le_bytes([bytes[0]]) as f64,
            Scalar::U8 => bytes[0] as f64,
            Scalar::I16 => {
                let a: [u8; 2] = bytes.try_into().unwrap();
                (if le { i16::from_le_bytes(a) } else { i16::from_be_bytes(a) }) as f64
            }
            Scalar::U16 => {
                let a: [u8; 2] = bytes.try_into().unwrap();
                (if le { u16::from_le_bytes(a) } else { u16::from_be_bytes(a) }) as f64
            }
            Scalar::I32 => {
                let a: [u8; 4] = bytes.try_into().unwrap();
                (if le { i32::from_le_bytes(a) } else { i32::from_be_bytes(a) }) as f64
            }
            Scalar::U32 => {
                let a: [u8; 4] = bytes.try_into().unwrap();
                (if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) }) as f64
            }
            Scalar::F32 => {
                let a: [u8; 4] = bytes.try_into().unwrap();
                (if le { f32::from_le_bytes(a) } else { f32::from_be_bytes(a) }) as f64
            }
            Scalar::F64 => {
                let a: [u8; 8] = bytes.try_into().unwrap();
                if le { f64::from_le_bytes(a) } else { f64::from_be_bytes(a) }
            }
        })
    }
}

fn ply_line(data: &[u8], pos: &mut usize) -> String {
    let start = *pos;
    while *pos < data.len() && data[*pos] != b'\n' { *pos += 1; }
    let end = (*pos).saturating_sub(if *pos > start && data[*pos - 1] == b'\r' { 1 } else { 0 });
    if *pos < data.len() { *pos += 1; }
    String::from_utf8_lossy(&data[start..end]).into_owned()
}

fn ply_header(data: &[u8]) -> Result<(PlyFormat, Vec<Element>, usize), String> {
    let mut pos = 0usize;
    let first = ply_line(data, &mut pos);
    if first.trim() != "ply" { return Err("不是 PLY 文件".into()); }
    let mut format = PlyFormat::Ascii;
    let mut elements = Vec::new();
    loop {
        if pos >= data.len() { return Err("PLY 缺少 end_header".into()); }
        let line = ply_line(data, &mut pos);
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts.as_slice() {
            ["format", "ascii", ..] => format = PlyFormat::Ascii,
            ["format", "binary_little_endian", ..] => format = PlyFormat::Little,
            ["format", "binary_big_endian", ..] => format = PlyFormat::Big,
            ["element", name, count] => elements.push(Element {
                name: (*name).to_string(),
                count: count.parse().map_err(|_| "PLY element 数量非法".to_string())?,
                props: Vec::new(),
            }),
            ["property", kind, name] => {
                let scalar = Scalar::parse(kind).ok_or_else(|| format!("PLY 不支持的属性类型 {kind}"))?;
                if let Some(last) = elements.last_mut() {
                    last.props.push(Property { name: (*name).to_string(), scalar, list_count: None });
                }
            }
            ["property", "list", count_kind, item_kind, name] => {
                let count = Scalar::parse(count_kind).ok_or_else(|| format!("PLY 列表长度类型 {count_kind} 不支持"))?;
                let item = Scalar::parse(item_kind).ok_or_else(|| format!("PLY 列表元素类型 {item_kind} 不支持"))?;
                if item.size() != 4 && !matches!(item, Scalar::I8 | Scalar::U8 | Scalar::I16 | Scalar::U16) {
                    return Err("PLY face 索引类型过大".into());
                }
                if let Some(last) = elements.last_mut() {
                    last.props.push(Property { name: (*name).to_string(), scalar: item, list_count: Some(count) });
                }
            }
            ["end_header", ..] => break,
            _ => {}
        }
    }
    Ok((format, elements, pos))
}

fn ply_apply(mesh: &mut Mesh, name: &str, props: &HashMap<String, Vec<f64>>, color: &mut [f64; 3], has_color: &mut bool) {
    match name {
        "vertex" => {
            let get = |k: &str| props.get(k).and_then(|v| v.first()).copied().unwrap_or(0.0);
            let (x, y, z) = (get("x"), get("y"), get("z"));
            if !x.is_finite() || !y.is_finite() || !z.is_finite() { return; }
            mesh.positions.push([x as f32, y as f32, z as f32]);
            if props.contains_key("nx") && props.contains_key("ny") && props.contains_key("nz") {
                mesh.normals.push([get("nx") as f32, get("ny") as f32, get("nz") as f32]);
            }
            let (u, v, has_uv) = if props.contains_key("u") && props.contains_key("v") {
                (get("u"), get("v"), true)
            } else if props.contains_key("s") && props.contains_key("t") {
                (get("s"), get("t"), true)
            } else { (0.0, 0.0, false) };
            if has_uv { mesh.uvs.push([u as f32, v as f32]); }
            if props.contains_key("red") && props.contains_key("green") && props.contains_key("blue") {
                color[0] += get("red");
                color[1] += get("green");
                color[2] += get("blue");
                *has_color = true;
            }
        }
        "face" => {
            let indices = props.get("vertex_indices").or_else(|| props.get("vertices"));
            let Some(indices) = indices else { return };
            if indices.len() < 3 { return; }
            let base = mesh.triangles.len();
            for k in 1..(indices.len() - 1) {
                let (a, b, c) = (indices[0] as u32, indices[k] as u32, indices[k + 1] as u32);
                if a >= mesh.positions.len() as u32 || b >= mesh.positions.len() as u32 || c >= mesh.positions.len() as u32 {
                    continue;
                }
                mesh.triangles.push([a, b, c]);
            }
            for _ in base..mesh.triangles.len() { mesh.tri_material.push(u32::MAX); }
        }
        _ => {}
    }
}

/// 读取 PLY（ascii / binary，几何 + 平均顶点色）。
pub fn load_ply(data: &[u8]) -> Result<Mesh, String> {
    let (format, elements, header_end) = ply_header(data)?;
    let mut mesh = Mesh::default();
    let mut color = [0.0f64; 3];
    let mut has_color = false;

    match format {
        PlyFormat::Ascii => {
            let text = String::from_utf8_lossy(&data[header_end..]);
            let mut lines = text.lines();
            for element in &elements {
                for _ in 0..element.count {
                    let line = lines.next().ok_or("PLY 数据行数不足")?;
                    let tokens: Vec<&str> = line.split_whitespace().collect();
                    let mut at = 0usize;
                    let mut props = HashMap::new();
                    for prop in &element.props {
                        if let Some(count_kind) = prop.list_count {
                            let n = count_kind.ascii(tokens.get(at).copied().unwrap_or("0")).unwrap_or(0.0) as usize;
                            at += 1;
                            if n > 1_000_000 { return Err("PLY 列表长度异常".into()); }
                            let values: Vec<f64> = (0..n)
                                .filter_map(|_| {
                                    let value = prop.scalar.ascii(tokens.get(at).copied().unwrap_or("0"));
                                    at += 1;
                                    value
                                })
                                .collect();
                            props.insert(prop.name.clone(), values);
                        } else {
                            let value = prop.scalar.ascii(tokens.get(at).copied().unwrap_or("0")).unwrap_or(0.0);
                            at += 1;
                            props.insert(prop.name.clone(), vec![value]);
                        }
                    }
                    ply_apply(&mut mesh, &element.name, &props, &mut color, &mut has_color);
                }
            }
        }
        PlyFormat::Little | PlyFormat::Big => {
            let mut reader = BinReader { data, pos: header_end, little: format == PlyFormat::Little };
            for element in &elements {
                for _ in 0..element.count {
                    let mut props = HashMap::new();
                    for prop in &element.props {
                        if let Some(count_kind) = prop.list_count {
                            let n = reader.scalar(count_kind)? as usize;
                            if n > 1_000_000 { return Err("PLY 列表长度异常".into()); }
                            let mut values = Vec::with_capacity(n.min(4096));
                            for _ in 0..n {
                                let value = reader.scalar(prop.scalar)?;
                                if value.is_finite() { values.push(value); }
                            }
                            props.insert(prop.name.clone(), values);
                        } else {
                            let value = reader.scalar(prop.scalar)?;
                            props.insert(prop.name.clone(), vec![value]);
                        }
                    }
                    ply_apply(&mut mesh, &element.name, &props, &mut color, &mut has_color);
                }
            }
        }
    }

    if mesh.normals.len() != mesh.positions.len() { mesh.normals.clear(); }
    if mesh.uvs.len() != mesh.positions.len() { mesh.uvs.clear(); }
    if has_color && mesh.positions.len() > 0 {
        let n = mesh.positions.len() as f64;
        mesh.materials.push(Material {
            name: "PLY 顶点色（已平均）".into(),
            base_color: [(color[0] / n) as f32, (color[1] / n) as f32, (color[2] / n) as f32, 1.0],
            roughness: 0.65,
            ..Material::default()
        });
        mesh.tri_material = vec![0; mesh.triangles.len()];
    }
    mesh.ensure_normals();
    Ok(mesh)
}

// ---------------------------------------------------------------- DAE / XML

#[derive(Clone, Debug, Default)]
struct Xml {
    name: String,
    attrs: HashMap<String, String>,
    text: String,
    children: Vec<Xml>,
}

impl Xml {
    fn all<'a>(&'a self, name: &str) -> Vec<&'a Xml> {
        let mut out = Vec::new();
        for child in &self.children {
            if child.name == name { out.push(child); }
            out.extend(child.all(name));
        }
        out
    }
    fn find<'a>(&'a self, name: &str) -> Option<&'a Xml> {
        for child in &self.children {
            if child.name == name { return Some(child); }
            if let Some(found) = child.find(name) { return Some(found); }
        }
        None
    }
    fn attr(&self, key: &str) -> Option<&str> { self.attrs.get(key).map(|s| s.as_str()) }
    fn flat_text(&self) -> String {
        let mut out = self.text.clone();
        for child in &self.children { out.push_str(&child.flat_text()); }
        out
    }
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';') else { out.push_str(rest); return out };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'), "lt" => Some('<'), "gt" => Some('>'),
            "quot" => Some('"'), "apos" => Some('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") =>
                u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32),
            _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        if let Some(c) = decoded { out.push(c); }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

fn skip_doctype(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = start;
    let mut depth = 0i32;
    let mut quote = 0u8;
    while i < bytes.len() {
        let c = bytes[i];
        if quote != 0 {
            if c == quote { quote = 0; }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'[' {
            depth += 1;
        } else if c == b']' {
            depth -= 1;
        } else if c == b'>' && depth <= 0 {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn parse_open_tag(s: &str, start: usize) -> Result<(Xml, bool, usize), String> {
    let bytes = s.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
    let name_start = i;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' { i += 1; }
    if i == name_start { return Err("XML 标签名缺失".into()); }
    let mut node = Xml { name: s[name_start..i].to_string(), ..Xml::default() };
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
        if i >= bytes.len() { return Err("XML 标签未闭合".into()); }
        if bytes[i] == b'>' { return Ok((node, false, i + 1)); }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'>') { return Ok((node, true, i + 2)); }
        let key_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'>' && bytes[i] != b'/' { i += 1; }
        let key = s[key_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
        let mut value = String::new();
        if bytes.get(i) == Some(&b'=') {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
            let quote = bytes.get(i).copied().unwrap_or(0);
            if quote == b'"' || quote == b'\'' {
                i += 1;
                let value_start = i;
                while i < bytes.len() && bytes[i] != quote { i += 1; }
                value = xml_unescape(&s[value_start..i]);
                if i < bytes.len() { i += 1; }
            } else {
                let value_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' { i += 1; }
                value = xml_unescape(&s[value_start..i]);
            }
        }
        if !key.is_empty() { node.attrs.insert(key, value); }
    }
}

fn parse_xml(s: &str) -> Result<Xml, String> {
    let root = Xml { name: "#document".into(), ..Xml::default() };
    let mut stack = vec![root];
    let mut i = 0usize;
    let mut text_start = 0usize;
    while i < s.len() {
        if s.as_bytes()[i] != b'<' { i += 1; continue; }
        if let Some(parent) = stack.last_mut() { parent.text.push_str(&s[text_start..i]); }
        if s[i..].starts_with("<!--") {
            i = s[i + 4..].find("-->").map(|at| i + 4 + at + 3).unwrap_or(s.len());
        } else if s[i..].starts_with("<![CDATA[") {
            let from = i + 9;
            let end = s[from..].find("]]>").map(|at| from + at).unwrap_or(s.len());
            if let Some(parent) = stack.last_mut() { parent.text.push_str(&s[from..end]); }
            i = (end + 3).min(s.len());
        } else if s[i..].starts_with("<?") {
            i = s[i + 2..].find("?>").map(|at| i + 2 + at + 2).unwrap_or(s.len());
        } else if s[i..].starts_with("<!") {
            i = skip_doctype(s, i);
        } else if s[i..].starts_with("</") {
            let end = s[i + 2..].find('>').map(|at| i + 2 + at).ok_or("XML 闭合标签缺少 >")?;
            let name = s[i + 2..end].trim();
            let found = stack.iter().rposition(|n| n.name == name).ok_or_else(|| format!("XML 闭合标签 </{name}> 没有对应起点"))?;
            while stack.len() > found {
                let node = stack.pop().unwrap();
                stack.last_mut().unwrap().children.push(node);
            }
            i = end + 1;
        } else {
            let (node, self_closing, next) = parse_open_tag(s, i)?;
            if self_closing {
                stack.last_mut().unwrap().children.push(node);
            } else {
                stack.push(node);
            }
            i = next;
        }
        text_start = i;
    }
    if let Some(parent) = stack.last_mut() { parent.text.push_str(&s[text_start..]); }
    while stack.len() > 1 {
        let node = stack.pop().unwrap();
        stack.last_mut().unwrap().children.push(node);
    }
    Ok(stack.pop().unwrap_or_default())
}

fn floats(text: &str) -> Vec<f32> {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .filter_map(|s| s.parse::<f32>().ok())
        .collect()
}

fn indices(text: &str) -> Vec<usize> {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .filter_map(|s| s.parse::<usize>().ok())
        .collect()
}

fn unhash(id: &str) -> &str { id.trim().trim_start_matches('#') }

fn source_get<'a>(sources: &'a HashMap<String, (Vec<f32>, usize)>, id: &str) -> Option<&'a Vec<f32>> {
    sources.get(unhash(id)).map(|(values, _)| values)
}

fn source_at(sources: &HashMap<String, (Vec<f32>, usize)>, id: &str, index: usize, count: usize) -> Option<Vec<f32>> {
    let values = source_get(sources, id)?;
    let start = index.checked_mul(count)?;
    let slice = values.get(start..start + count)?;
    if slice.iter().any(|v| !v.is_finite()) { return None; }
    Some(slice.to_vec())
}

/// 读取 COLLADA 1.4/1.5 的 ASCII XML：几何 + diffuse 颜色/贴图。
pub fn load_dae(data: &[u8], base: &Path) -> Result<Mesh, String> {
    let text = String::from_utf8_lossy(data);
    let root = parse_xml(&text)?;

    let mut sources: HashMap<String, (Vec<f32>, usize)> = HashMap::new();
    for source in root.all("source") {
        let Some(array) = source.find("float_array") else { continue };
        let values = floats(&array.flat_text());
        let stride = source.find("accessor")
            .and_then(|a| a.attr("stride"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(3usize)
            .max(1);
        if let Some(id) = source.attr("id") { sources.insert(id.to_string(), (values.clone(), stride)); }
        if let Some(id) = array.attr("id") { sources.insert(id.to_string(), (values.clone(), stride)); }
    }

    let mut vertices: HashMap<String, String> = HashMap::new();
    for node in root.all("vertices") {
        let Some(id) = node.attr("id") else { continue };
        for input in node.all("input") {
            if input.attr("semantic") == Some("POSITION") {
                if let Some(src) = input.attr("source") { vertices.insert(id.to_string(), src.to_string()); }
                break;
            }
        }
    }

    let mut images: HashMap<String, std::path::PathBuf> = HashMap::new();
    for image in root.all("image") {
        let Some(id) = image.attr("id") else { continue };
        let from = image.find("init_from").map(|n| n.flat_text()).unwrap_or_default();
        let from = from.trim();
        if !from.is_empty() { images.insert(id.to_string(), base.join(from)); }
    }

    // surface sid -> image id，effect 里的 <texture texture="surfaceSid"> 用这个回查。
    let mut surfaces: HashMap<String, String> = HashMap::new();
    for param in root.all("newparam") {
        let Some(sid) = param.attr("sid") else { continue };
        if let Some(from) = param.find("surface").and_then(|n| n.find("init_from")) {
            let id = from.flat_text();
            let id = id.trim();
            if !id.is_empty() { surfaces.insert(sid.to_string(), id.to_string()); }
        }
    }
    let mut texture_images: HashMap<String, String> = HashMap::new();
    for texture in root.all("texture") {
        if let Some(id) = texture.attr("id") {
            if let Some(surface) = texture.find("sampler2D").and_then(|n| n.attr("source")) {
                if let Some(image) = surfaces.get(unhash(surface)) {
                    texture_images.insert(id.to_string(), image.clone());
                }
            }
        }
    }

    let mut materials: Vec<Material> = Vec::new();
    let mut material_by_id: HashMap<String, usize> = HashMap::new();
    let mut effect_to_material: HashMap<String, usize> = HashMap::new();
    for material in root.all("material") {
        let id = material.attr("id").unwrap_or("").to_string();
        let index = materials.len();
        materials.push(Material {
            name: material.attr("name").or_else(|| material.attr("id")).unwrap_or("").to_string(),
            ..Material::default()
        });
        if !id.is_empty() { material_by_id.insert(id, index); }
        if let Some(effect) = material.find("instance_effect").and_then(|n| n.attr("url")) {
            effect_to_material.insert(unhash(effect).to_string(), index);
        }
    }
    for effect in root.all("effect") {
        let Some(id) = effect.attr("id") else { continue };
        let Some(&index) = effect_to_material.get(id) else { continue };
        let Some(diffuse) = effect.find("diffuse") else { continue };
        if let Some(color) = diffuse.find("color") {
            let values = floats(&color.flat_text());
            if values.len() >= 3 {
                let mat = &mut materials[index];
                mat.base_color = [values[0], values[1], values[2], values.get(3).copied().unwrap_or(1.0)];
            }
        }
        if let Some(texture) = diffuse.find("texture") {
            let surface = texture.attr("texture").unwrap_or("");
            let image_id = texture_images.get(surface)
                .cloned()
                .or_else(|| surfaces.get(surface).cloned())
                .unwrap_or_default();
            if let Some(path) = images.get(&image_id) {
                if let Ok(decoded) = image::open(path) {
                    let rgba = decoded.to_rgba8();
                    materials[index].texture = Some(Texture {
                        width: rgba.width(),
                        height: rgba.height(),
                        pixels: rgba.into_raw(),
                    });
                }
            }
        }
    }

    let mut bindings: HashMap<String, String> = HashMap::new();
    for instance in root.all("instance_material") {
        if let (Some(symbol), Some(target)) = (instance.attr("symbol"), instance.attr("target")) {
            bindings.insert(symbol.to_string(), unhash(target).to_string());
        }
    }
    let material_index = |symbol: &str| -> u32 {
        if materials.is_empty() { return u32::MAX; }
        let target = bindings.get(symbol).cloned().unwrap_or_else(|| symbol.to_string());
        material_by_id.get(&target)
            .or_else(|| material_by_id.get(symbol))
            .copied()
            .unwrap_or(0) as u32
    };

    let mut mesh = Mesh::default();
    for geometry in root.all("geometry") {
        for primitive in geometry.all("mesh") {
            let mut vert_map: HashMap<Vec<usize>, u32> = HashMap::new();
            let nodes: Vec<&Xml> = primitive.children.iter()
                .filter(|c| c.name == "triangles" || c.name == "polylist")
                .collect();
            for node in nodes {
                let mut inputs: Vec<(String, String, usize)> = Vec::new();
                let mut stride = 1usize;
                for input in node.all("input") {
                    let Some(semantic) = input.attr("semantic") else { continue };
                    let Some(src) = input.attr("source") else { continue };
                    let offset = input.attr("offset").and_then(|s| s.parse().ok()).unwrap_or(0usize);
                    stride = stride.max(offset + 1);
                    inputs.push((semantic.to_string(), src.to_string(), offset));
                }
                let values = indices(&node.find("p").map(|n| n.flat_text()).unwrap_or_default());
                if values.is_empty() || stride == 0 { continue; }
                let counts: Vec<usize> = if node.name == "polylist" {
                    indices(&node.find("vcount").map(|n| n.flat_text()).unwrap_or_default())
                } else {
                    vec![3; values.len() / (3 * stride)]
                };
                let mut cursor = 0usize;
                for count in counts {
                    if count < 3 { cursor = cursor.saturating_add(count * stride); continue; }
                    let mut corners = Vec::with_capacity(count);
                    let mut valid = true;
                    for _ in 0..count {
                        let key: Vec<usize> = (0..stride).map(|k| values.get(cursor + k).copied().unwrap_or(usize::MAX)).collect();
                        cursor += stride;
                        if let Some(&existing) = vert_map.get(&key) {
                            corners.push(existing);
                            continue;
                        }
                        let mut position: Option<Vec<f32>> = None;
                        let mut normal: Option<Vec<f32>> = None;
                        let mut uv: Option<Vec<f32>> = None;
                        for (semantic, src, offset) in &inputs {
                            let index = key.get(*offset).copied().unwrap_or(usize::MAX);
                            match semantic.as_str() {
                                "VERTEX" => {
                                    let resolved = vertices.get(unhash(src)).map(|s| s.as_str()).unwrap_or(src);
                                    position = source_at(&sources, resolved, index, 3);
                                }
                                "NORMAL" => normal = source_at(&sources, src, index, 3),
                                "TEXCOORD" => uv = source_at(&sources, src, index, 2),
                                _ => {}
                            }
                        }
                        let Some(position) = position else { valid = false; continue };
                        let vertex = mesh.positions.len() as u32;
                        mesh.positions.push([position[0], position[1], position[2]]);
                        if let Some(n) = normal { mesh.normals.push([n[0], n[1], n[2]]); }
                        if let Some(uv) = uv { mesh.uvs.push([uv[0], uv[1]]); }
                        vert_map.insert(key, vertex);
                        corners.push(vertex);
                    }
                    if !valid || corners.len() < 3 { continue; }
                    let mat = material_index(node.attr("material").unwrap_or(""));
                    for k in 1..(corners.len() - 1) {
                        mesh.triangles.push([corners[0], corners[k], corners[k + 1]]);
                        mesh.tri_material.push(mat);
                    }
                }
            }
        }
    }
    mesh.materials = materials;
    if mesh.normals.len() != mesh.positions.len() { mesh.normals.clear(); }
    if mesh.uvs.len() != mesh.positions.len() { mesh.uvs.clear(); }
    mesh.ensure_normals();
    Ok(mesh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ascii_ply_polygon() {
        let ply = b"ply\nformat ascii 1.0\nelement vertex 4\nproperty float x\nproperty float y\nproperty float z\nelement face 1\nproperty list uchar int vertex_indices\nend_header\n0 0 0\n1 0 0\n1 1 0\n0 1 0\n4 0 1 2 3\n";
        let mesh = load_ply(ply).unwrap();
        assert_eq!(mesh.positions.len(), 4);
        assert_eq!(mesh.triangles.len(), 2);
    }

    #[test]
    fn parses_binary_ply_color() {
        let mut data = b"ply\nformat binary_little_endian 1.0\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\nproperty uchar red\nproperty uchar green\nproperty uchar blue\nelement face 1\nproperty list uchar int vertex_indices\nend_header\n".to_vec();
        for (x, y, r, g, b) in [(0f32, 0f32, 255u8, 0u8, 0u8), (1., 0., 0, 255, 0), (0., 1., 0, 0, 255)] {
            data.extend_from_slice(&x.to_le_bytes());
            data.extend_from_slice(&y.to_le_bytes());
            data.extend_from_slice(&0f32.to_le_bytes());
            data.extend_from_slice(&[r, g, b]);
        }
        data.extend_from_slice(&[3, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0]);
        let mesh = load_ply(&data).unwrap();
        assert_eq!(mesh.triangles.len(), 1);
        assert_eq!(mesh.materials.len(), 1);
        assert_eq!(mesh.materials[0].base_color[0], 255.0 / 3.0);
    }

    #[test]
    fn parses_dae_triangle_with_material() {
        let dae = r##"<?xml version="1.0"?>
<COLLADA xmlns="http://www.collada.org/2005/11/COLLADASchema" version="1.4.1">
 <library_effects><effect id="eff"><profile_COMMON><technique sid="common"><lambert><diffuse><color>0.25 0.5 0.75 1</color></diffuse></lambert></technique></profile_COMMON></effect></library_effects>
 <library_materials><material id="mat" name="Blue"><instance_effect url="#eff"/></material></library_materials>
 <library_geometries><geometry id="geo"><mesh>
  <source id="pos"><float_array id="pos-array" count="9">0 0 0 1 0 0 0 1 0</float_array><technique_common><accessor source="#pos-array" count="3" stride="3"/></technique_common></source>
  <vertices id="verts"><input semantic="POSITION" source="#pos"/></vertices>
  <triangles count="1" material="sym"><input semantic="VERTEX" source="#verts" offset="0"/><p>0 1 2</p></triangles>
 </mesh></geometry></library_geometries>
 <library_visual_scenes><visual_scene id="scene"><node><instance_geometry url="#geo"><bind_material><technique_common><instance_material symbol="sym" target="#mat"/></technique_common></bind_material></instance_geometry></node></visual_scene></library_visual_scenes>
</COLLADA>"##;
        let mesh = load_dae(dae.as_bytes(), Path::new(".")).unwrap();
        assert_eq!(mesh.triangles.len(), 1);
        assert_eq!(mesh.positions.len(), 3);
        assert_eq!(mesh.materials.len(), 1);
        assert_eq!(mesh.materials[0].base_color[2], 0.75);
        assert_eq!(mesh.tri_material[0], 0);
    }
}
