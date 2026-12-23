use std::path::{Path, PathBuf};

use crate::{Material, Mesh, Texture};

/// 界面与自动识别共用的六个 PBR 输入槽。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextureKind {
    Albedo,
    Normal,
    Roughness,
    Metallic,
    Occlusion,
    Emissive,
}

impl TextureKind {
    pub const ALL: [Self; 6] = [Self::Albedo, Self::Normal, Self::Roughness, Self::Metallic, Self::Occlusion, Self::Emissive];
    pub const COUNT: usize = 6;
    pub fn index(self) -> usize { Self::ALL.iter().position(|k| *k == self).unwrap() }
    pub fn label(self) -> &'static str {
        match self { Self::Albedo => "基础颜色", Self::Normal => "法线", Self::Roughness => "粗糙度", Self::Metallic => "金属度", Self::Occlusion => "环境遮蔽", Self::Emissive => "自发光" }
    }
    fn aliases(self) -> &'static [&'static str] {
        match self {
            Self::Albedo => &["basecolor", "base_colour", "albedo", "diffuse", "diff", "color", "colour", "col", "bc", "basecolour", "diffusecolor", "albedomap", "底色", "颜色", "基本色", "基础色", "基本颜色", "基础颜色", "漫反射", "漫反射颜色", "固有色"],
            Self::Normal => &["normalgl", "normaldx", "normal", "norm", "nrm", "nor", "normalmap", "normalopengl", "normaldirectx", "法线", "法向", "法線", "法向量"],
            Self::Roughness => &["roughness", "rough", "rgh","roughnessmap","粗糙度","粗糙","粗糙性"],
            Self::Metallic => &["metallic", "metalness", "metal", "met","metallicmap","金属","金属度","金属性","金屬度"],
            Self::Occlusion => &["ambientocclusion", "occlusion", "ao", "环境遮蔽", "环境光遮蔽","环境光遮挡","环境遮挡","遮蔽","環境遮蔽"],
            Self::Emissive => &["emissive", "emission", "emit","emiss","glow","自发光","自發光","发光","发射"],
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct TextureSet {
    maps: [Option<PathBuf>; TextureKind::COUNT],
    /// glTF 风格 ORM：R=遮蔽、G=粗糙度、B=金属度。单通道图优先于它。
    pub packed_orm: Option<PathBuf>,
}

#[derive(Clone, Copy)]
struct Candidate { score: i32, packed: bool }

pub fn ensure_material(mesh: &mut Mesh) {
    if mesh.triangles.is_empty() { return; }
    if mesh.materials.is_empty() { mesh.materials.push(Material::default()); }
    mesh.tri_material.resize(mesh.triangles.len(), 0);
    for slot in &mut mesh.tri_material {
        if *slot as usize >= mesh.materials.len() { *slot = 0; }
    }
}
fn flip_normal_y(texture: &mut Texture) {
    for pixel in texture.pixels.chunks_exact_mut(4) { pixel[1] = 255 - pixel[1]; }
}
pub fn decode_normal(path: &Path) -> Result<Texture, String> {
    let mut texture = decode(path)?;
    if ["normaldx","normaldirectx","法线dx"].iter().any(|suffix| normalized_stem(path).ends_with(suffix)) { flip_normal_y(&mut texture); }
    Ok(texture)
}

impl TextureSet {
    pub fn get(&self, kind: TextureKind) -> Option<&Path> { self.maps[kind.index()].as_deref() }
    pub fn set(&mut self, kind: TextureKind, path: PathBuf) { self.maps[kind.index()] = Some(path); }
    pub fn clear(&mut self, kind: TextureKind) {
        self.maps[kind.index()] = None;
        if matches!(kind, TextureKind::Roughness | TextureKind::Metallic | TextureKind::Occlusion) { self.packed_orm = None; }
    }
    /// 只清掉这一槽的显式路径；ORM 打包图的来源仍保留（模型预览单独取消某一张贴图时用）。
    pub fn clear_one(&mut self, kind: TextureKind) { self.maps[kind.index()] = None; }
    pub fn count(&self) -> usize { TextureKind::ALL.iter().filter(|kind| self.display_path(**kind).is_some()).count() }
    pub fn display_path(&self, kind: TextureKind) -> Option<&Path> {
        self.get(kind).or_else(|| matches!(kind, TextureKind::Roughness | TextureKind::Metallic | TextureKind::Occlusion).then_some(self.packed_orm.as_deref()).flatten())
    }

    /// 图片材质球只扫描所在目录，不把兄弟目录里别的材质混进来。
    pub fn for_image(path: &Path) -> Self { scan(path, false) }
    /// 模型会找同目录和子目录（最多四层 / 4096 张图，避免误扫整棵资源库）。
    pub fn for_model(path: &Path) -> Self { scan(path, true) }

    pub fn load(&self, kind: TextureKind) -> Result<Option<Texture>, String> {
        if let Some(path) = self.get(kind) {
            let texture = if kind == TextureKind::Normal { decode_normal(path) } else { decode(path) };
            return texture.map(Some);
        }
        if let Some(path) = &self.packed_orm {
            let channel = match kind { TextureKind::Occlusion => Some(0), TextureKind::Roughness => Some(1), TextureKind::Metallic => Some(2), _ => None };
            if let Some(channel) = channel { return packed_channel(path, channel).map(Some); }
        }
        Ok(None)
    }

    /// 模型内嵌贴图优先；仅补齐空槽。`overwrite` 用于用户手动指定输入。
    pub fn apply(&self, mesh: &mut Mesh, overwrite: bool) -> Result<(), String> {
        if self.count() == 0 { return Ok(()); }
        ensure_material(mesh);
        for kind in TextureKind::ALL {
            let texture = match self.load(kind)? { Some(t) => t, None => continue };
            for material in &mut mesh.materials { assign(material, kind, Some(texture.clone()), overwrite); }
        }
        mesh.analyze();
        mesh.refresh_warnings();
        mesh.touch();
        Ok(())
    }
}

pub fn assign(material: &mut Material, kind: TextureKind, texture: Option<Texture>, overwrite: bool) {
    let slot = match kind {
        TextureKind::Albedo => &mut material.texture,
        TextureKind::Normal => &mut material.normal,
        TextureKind::Roughness => &mut material.roughness_texture,
        TextureKind::Metallic => &mut material.metallic_texture,
        TextureKind::Occlusion => &mut material.occlusion,
        TextureKind::Emissive => &mut material.emissive,
    };
    if overwrite || slot.is_none() { *slot = texture; }
}

pub fn decode(path: &Path) -> Result<Texture, String> {
    let decoder = image::ImageReader::open(path).map_err(|e| format!("{}：{e}", path.display()))?
        .with_guessed_format().map_err(|e| e.to_string())?
        .into_decoder().map_err(|e| format!("{}：{e}", path.display()))?;
    let (width, height) = image::ImageDecoder::dimensions(&decoder);
    // 解码前先按源图总像素设闸门；`decode()` 还会限制解码器实际分配的内存。
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 32_000_000 {
        return Err(format!("{}：贴图超过 3200 万像素，已跳过", path.display()));
    }
    let mut image = image::DynamicImage::from_decoder(decoder).map_err(|e| format!("{}：{e}", path.display()))?;
    // 8K 六通道会把内存和显存一起推高；预览只缩小、不把 1×1 法线图放大成 2048²。
    if image.width() > 2048 || image.height() > 2048 {
        image = image.resize(2048, 2048, image::imageops::FilterType::Triangle);
    }
    let image = image.into_rgba8();
    Ok(Texture { width: image.width(), height: image.height(), pixels: image.into_raw() })
}

fn packed_channel(path: &Path, channel: usize) -> Result<Texture, String> {
    let mut texture = decode(path)?;
    for pixel in texture.pixels.chunks_exact_mut(4) {
        let v = pixel[channel]; pixel[0] = v; pixel[1] = v; pixel[2] = v;
    }
    Ok(texture)
}

/// Some OBJ exports have usemtl names but no MTL. Only accept exact
/// material stems in the model directory or its conventional texture folders.
pub(crate) fn match_obj_albedo(path: &Path, mesh: &mut Mesh) {
    let Some(root) = path.parent() else {return};
    if mesh.materials.is_empty() {return;}
    let mut files = std::collections::HashMap::new();
    for dir in [root.to_owned(),root.join("tex"),root.join("textures"),root.join("maps")] {
        let Ok(entries) = std::fs::read_dir(dir) else {continue};
        for file in entries.flatten().map(|e|e.path()).filter(|p|is_image(p)) {
            let Some(name) = file.file_stem().and_then(|s|s.to_str()) else {continue};
            files.entry(name.to_lowercase()).and_modify(|old:&mut PathBuf| {
                if file.parent()==old.parent() && file<*old { *old=file.clone(); }
            }).or_insert(file);
        }
    }
    let mut bytes = 0;
    for m in &mut mesh.materials {
        if m.texture.is_some() || m.name.is_empty() {continue;}
        if let Some(file) = files.get(&m.name.to_lowercase()) {
            if let Ok(tex) = decode(file) {
                bytes += tex.pixels.len();
                if bytes>128*1024*1024 {break;}
                m.texture = Some(tex);
                m.base_color = [1.;4];
            }
        }
    }
}

fn scan(source: &Path, recurse: bool) -> TextureSet {
    let mut result = TextureSet::default();
    let Some(root) = source.parent() else { return result };
    let original = normalized_stem(source);
    let stem = if let Some((kind, _)) = classify(&original) { strip_suffix(&original, kind) } else { original.clone() };
    // 文件名与模型无关时，只允许同目录内唯一的一组贴图兜底。
    let mut local = std::collections::BTreeMap::<String, Vec<_>>::new();
    let mut candidates: Vec<(TextureKind, PathBuf, Candidate)> = Vec::new();
    visit(root, if recurse { 4 } else { 0 }, &mut |path| {
        let name = normalized_stem(path);
        let Some((kind, packed)) = classify(&name) else { return };
        let group = strip_suffix(&name, kind);
        let score = group_score(&stem, &group, recurse);
        if score >= 0 {
            let score = score + i32::from(path.parent() == Some(root));
            candidates.push((kind, path.to_owned(), Candidate { score, packed }));
        } else if recurse && path.parent() == Some(root) {
            local.entry(group).or_default().push((kind,path.to_owned(),Candidate{score:0,packed}));
        }
    });
    if candidates.is_empty() && local.len() == 1 {
        candidates = local.into_values().next().unwrap();
    }
    // 分数优先，再以路径字典序保证同一目录每次打开都一致。
    candidates.sort_by(|a, b| b.2.score.cmp(&a.2.score).then_with(|| a.1.cmp(&b.1)));
    let mut packed = Vec::new();
    for (kind, path, candidate) in candidates {
        if candidate.packed { packed.push((candidate.score, path)); }
        else if result.get(kind).is_none() { result.set(kind, path); }
    }
    result.packed_orm = packed.into_iter().max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1))).map(|(_, p)| p);
    // 右键一张普通图也能看材质球；已识别为数据贴图时则不能把它当颜色。
    if !recurse && result.get(TextureKind::Albedo).is_none() && classify(&original).is_none() && is_image(source) {
        result.set(TextureKind::Albedo, source.to_owned());
    }
    result
}

fn visit(root: &Path, depth: usize, each: &mut impl FnMut(&Path)) {
    let mut count = 0usize;
    let mut dirs = vec![(root.to_owned(), 0usize)];
    while let Some((dir, level)) = dirs.pop() {
        let Ok(read) = std::fs::read_dir(dir) else { continue };
        let mut children: Vec<_> = read.filter_map(Result::ok).map(|e| e.path()).collect();
        children.sort();
        for path in children {
            if path.is_dir() && level < depth && !path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                dirs.push((path, level + 1));
            } else if is_image(&path) {
                each(&path); count += 1;
                if count >= 4096 { return; }
            }
        }
    }
}

fn is_image(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref(), Some("png" | "jpg" | "jpeg" | "bmp" | "webp" | "tif" | "tiff" | "tga"))
}
fn normalized_stem(path: &Path) -> String {
    let raw = path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    let mut words: Vec<_> = raw.split(|c:char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    while words.last().is_some_and(|w| matches!(*w,"1k"|"2k"|"4k"|"8k"|"16k"|"512"|"1024"|"2048"|"4096"|"8192"|"1001")) {
        words.pop();
    }
    // 单字母缩写仅在分隔符之后或单独文件名中生效。
    if let Some(last) = words.last_mut() {
        *last = match *last {
            "n"|"nm"|"nrm" => "normal", "ndx" => "normaldx", "ngl" => "normalgl",
            "d"|"c"|"a"|"dif"|"bc"|"alb" => "basecolor",
            "r"|"rou" => "roughness", "m"|"mt" => "metallic", "e"|"em" => "emissive",
            "o" => "ao", "arm" => "orm", other => other,
        };
    }
    let name = words.concat();
    name.strip_suffix("贴图").or_else(||name.strip_suffix("貼圖")).unwrap_or(&name).to_owned()
}
fn classify(name: &str) -> Option<(TextureKind, bool)> {
    if ["orm", "occlusionroughnessmetallic", "occlusionroughnessmetalness"].contains(&name.rsplit(['_', '-', ' ']).next().unwrap_or(name)) || (name.ends_with("orm") && !name.ends_with("norm")) || name.ends_with("occlusionroughnessmetallic") {
        return Some((TextureKind::Occlusion, true));
    }
    // 文件名规范化后分隔符会被去掉，因此只把通道名当作后缀；不能从
    // chocolate 开头的 col、scooter 中间的 oo 等位置猜出贴图通道。
    TextureKind::ALL.iter().flat_map(|kind| kind.aliases().iter().map(move |alias| (*kind, alias))).filter_map(|(kind, alias)| {
        let alias: String = alias.chars().filter(|c| c.is_alphanumeric()).collect();
        (name == alias || name.ends_with(&alias)).then_some((kind, alias.len()))
    }).max_by_key(|(_, len)| *len).map(|(kind, _)| (kind, false))
}
fn strip_suffix(name: &str, kind: TextureKind) -> String {
    let extra: &[&str] = if kind == TextureKind::Occlusion { &["orm","occlusionroughnessmetallic","occlusionroughnessmetalness"] } else { &[] };
    if let Some(prefix) = kind.aliases().iter().chain(extra).filter_map(|alias| name.strip_suffix(*alias)).min_by_key(|p|p.len()) {
        return prefix.to_owned();
    }
    name.to_string()
}
fn group_score(stem: &str, group: &str, recurse: bool) -> i32 {
        if group.is_empty() { return 10; }
    if stem.is_empty() { return if recurse { 1 } else { 0 }; }
    if group == stem { 100 }
    else if stem.starts_with(group) { 80 }
    else if group.starts_with(stem) { 65 }
    else { -1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn image(path: &Path) { image::DynamicImage::ImageRgba8(image::RgbaImage::new(3, 2)).to_rgb8().save(path).unwrap(); }
    #[test]
    fn binds_unassigned_faces_and_matches_sibling_set() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("BING.fbx");
        for name in ["Substance_graph_2_basecolor.tga","Substance_graph_2_N.tga","Substance_graph_2_粗糙度贴图.png"] {
            image(&dir.path().join(name));
        }
        let set = TextureSet::for_model(&source);
        assert_eq!(set.count(),3);
        let mut mesh = Mesh::default();
        mesh.positions = vec![[0.;3];3];
        mesh.triangles = vec![[0,1,2]];
        mesh.tri_material = vec![u32::MAX];
        set.apply(&mut mesh,false).unwrap();
        let mat = mesh.material_of(0).unwrap();
        assert!(mat.texture.is_some() && mat.normal.is_some() && mat.roughness_texture.is_some());
        image(&dir.path().join("other_法线.png"));
        assert_eq!(TextureSet::for_model(&source).count(),0);
        assert_eq!(TextureSet::for_model(&dir.path().join("other.obj")).count(),1);
    }
    #[test]
    fn matches_a_named_set_without_mixing_the_neighbour_material() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["chair_basecolor.png", "chair_normal.png", "chair_roughness.png", "chair_metallic.png", "chair_ao.png", "chair_emissive.png", "table_basecolor.png"] { image(&dir.path().join(name)); }
        let set = TextureSet::for_model(&dir.path().join("chair.fbx"));
        assert_eq!(set.count(), 6);
        assert!(set.get(TextureKind::Albedo).unwrap().ends_with("chair_basecolor.png"));
        assert!(!set.get(TextureKind::Albedo).unwrap().ends_with("table_basecolor.png"));
    }
    #[test]
    fn model_scan_reaches_subfolders_and_prefers_its_own_stem() {
        let dir = tempfile::tempdir().unwrap(); let sub = dir.path().join("textures"); std::fs::create_dir(&sub).unwrap();
        image(&dir.path().join("other_basecolor.png")); image(&sub.join("robot_basecolor.png")); image(&sub.join("robot_normalgl.png"));
        let set = TextureSet::for_model(&dir.path().join("robot.glb"));
        assert_eq!(set.count(), 2);
        assert!(set.get(TextureKind::Normal).unwrap().ends_with("robot_normalgl.png"));
    }
    #[test]
    fn image_scan_does_not_recurse() {
        let dir = tempfile::tempdir().unwrap(); let sub = dir.path().join("nested"); std::fs::create_dir(&sub).unwrap();
        image(&sub.join("wood_normal.png")); let source = dir.path().join("wood_albedo.jpg"); image(&source);
        let set = TextureSet::for_image(&source); assert_eq!(set.count(), 1);
    }
    #[test]
    fn clearing_packed_channel_does_not_restore_it() {
        let dir = tempfile::tempdir().unwrap(); image(&dir.path().join("wood_orm.png"));
        let mut set = TextureSet::for_image(&dir.path().join("wood_albedo.png"));
        assert!(set.display_path(TextureKind::Roughness).is_some());
        set.clear(TextureKind::Roughness);
        assert!(set.packed_orm.is_none());
        assert!(set.display_path(TextureKind::Roughness).is_none());
        assert!(set.display_path(TextureKind::Occlusion).is_none());
    }
    #[test]
    fn embedded_material_is_preserved_and_manual_input_overwrites() {
        let dir = tempfile::tempdir().unwrap(); image(&dir.path().join("rock_albedo.png"));
        let set = TextureSet::for_model(&dir.path().join("rock.glb"));
        let embedded = Texture { width: 1, height: 1, pixels: vec![12, 20, 30, 255] };
        let mut mesh = Mesh::default();
        mesh.materials.push(Material { texture: Some(embedded), ..Default::default() });
        let id = mesh.id;
        set.apply(&mut mesh, false).unwrap();
        assert_eq!(mesh.materials[0].texture.as_ref().unwrap().pixels[..3], [12, 20, 30]);
        assert_ne!(mesh.id, id);
        set.apply(&mut mesh, true).unwrap();
        assert_ne!(mesh.materials[0].texture.as_ref().unwrap().pixels[..3], [12, 20, 30]);
    }
    #[test]
    fn short_suffixes_do_not_match_inside_unrelated_words() {
        for name in ["scooter", "chocolate", "comfort", "tableau"] {
            assert!(classify(&normalized_stem(std::path::Path::new(name))).is_none(), "{name}");
        }
        for (name, kind) in [("chair_ao", TextureKind::Occlusion), ("chair_nrm", TextureKind::Normal), ("chair_met", TextureKind::Metallic)] {
            assert_eq!(classify(name), Some((kind, false)));
        }
    }
    #[test]
    fn directx_normal_is_converted_and_empty_meshes_stay_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rock_normaldx.png");
        image::RgbaImage::from_pixel(1, 1, image::Rgba([128, 100, 200, 255])).save(&path).unwrap();
        let texture = decode_normal(&path).unwrap();
        assert_eq!((texture.width, texture.height, texture.pixels.len()), (1, 1, 4));
        assert!(texture.pixels.chunks_exact(4).all(|pixel| pixel == [128, 155, 200, 255]));
        let mut empty = Mesh::default();
        TextureSet::default().apply(&mut empty, true).unwrap();
        assert!(empty.materials.is_empty());
    }
}
