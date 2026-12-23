//! 模型加载分派：OBJ / STL / glTF / GLB / FBX → 统一的 `Mesh`。

use std::collections::HashMap;
use std::path::Path;

use crate::mesh::{face_normal, normalize, Material, Mesh, Texture};

/// 本模块支持的三维格式。
pub const MODEL_FORMATS: &[&str] = &[
    "obj", "stl", "gltf", "glb", "fbx", "ply", "dae", "usd", "usda", "usdc", "usdz", "bvh",
];

pub fn ext_of(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// 读取模型文件为 `Mesh`；缺法线时自动补齐。
pub fn load(path: &Path) -> Result<Mesh, String> {
    let ext = ext_of(path);
    let mut mesh = match ext.as_str() {
        "obj" => load_obj(&std::fs::read(path).map_err(|e| e.to_string())?)?,
        "stl" => load_stl(&std::fs::read(path).map_err(|e| e.to_string())?)?,
        "gltf" | "glb" => load_gltf(path)?,
        "fbx" => {
            let data = std::fs::read(path).map_err(|e| e.to_string())?;
            crate::fbx::load_fbx(&data, path.parent())?
        }
        "ply" => crate::light::load_ply(&std::fs::read(path).map_err(|e| e.to_string())?)?,
        "dae" => crate::light::load_dae(
            &std::fs::read(path).map_err(|e| e.to_string())?,
            path.parent().unwrap_or(Path::new(".")),
        )?,
        "usd" | "usda" | "usdc" | "usdz" => crate::usd::load(path)?,
        "bvh" => crate::bvh::load(path)?,
        other => return Err(format!("不支持的模型格式 .{other}")),
    };
    if mesh.triangles.is_empty() {
        return Err("模型里没有三角面".to_string());
    }
    if ext == "obj" && mesh.has_uvs() {
        crate::pbr::match_obj_albedo(path, &mut mesh);
    }
    // 先补法线再分析，警告里才不会出现「缺法线」这种已经被修掉的假问题。
    mesh.ensure_normals();
    mesh.analyze();
    mesh.refresh_warnings();
    Ok(mesh)
}

// ---------------------------------------------------------------- OBJ

fn resolve_index(value: i64, len: usize) -> Option<u32> {
    let index = if value < 0 { len as i64 + value } else { value - 1 };
    (index >= 0 && (index as usize) < len).then_some(index as u32)
}

fn load_obj(data: &[u8]) -> Result<Mesh, String> {
    let text = String::from_utf8_lossy(data);
    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut normals: Vec<[f32; 3]> = Vec::new();
    let mut uvs: Vec<[f32; 2]> = Vec::new();

    let mut mesh = Mesh::default();
    let mut index_of: HashMap<(i64, i64, i64), u32> = HashMap::new();
    let mut material: u32 = u32::MAX;
    // 只有所有角都带 UV / 法线时才保留（否则整份当作无 UV / 无法线）。
    let mut all_uv = true;
    let mut all_normal = true;

    for line in text.lines() {
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("v") => {
                let v: Vec<f32> = parts.take(3).filter_map(|p| p.parse().ok()).collect();
                if v.len() == 3 {
                    positions.push([v[0], v[1], v[2]]);
                }
            }
            Some("vn") => {
                let v: Vec<f32> = parts.take(3).filter_map(|p| p.parse().ok()).collect();
                if v.len() == 3 {
                    normals.push(normalize([v[0], v[1], v[2]]));
                }
            }
            Some("vt") => {
                let v: Vec<f32> = parts.take(2).filter_map(|p| p.parse().ok()).collect();
                if v.len() == 2 {
                    uvs.push([v[0], v[1]]);
                }
            }
            Some("usemtl") => {
                let name = parts.next().unwrap_or("").to_string();
                let index = mesh
                    .materials
                    .iter()
                    .position(|m| m.name == name)
                    .unwrap_or_else(|| {
                        mesh.materials.push(Material {
                            name: name.clone(),
                            // OBJ usemtl only names the material, it does not specify a gloss finish.
                            roughness: 0.75,
                            ..Material::default()
                        });
                        mesh.materials.len() - 1
                    });
                material = index as u32;
            }
            Some("f") => {
                let mut corners = Vec::new();
                for token in parts {
                    let mut fields = token.split('/');
                    let vi = fields.next().and_then(|s| s.parse::<i64>().ok());
                    let ti = fields.next().and_then(|s| s.parse::<i64>().ok());
                    let ni = fields.next().and_then(|s| s.parse::<i64>().ok());
                    let Some(vi) = vi else { continue };
                    let key = (vi, ti.unwrap_or(0), ni.unwrap_or(0));
                    let index = *index_of.entry(key).or_insert_with(|| {
                        let p = resolve_index(vi, positions.len())
                            .and_then(|i| positions.get(i as usize).copied())
                            .unwrap_or([0.0; 3]);
                        mesh.positions.push(p);
                        match ti.and_then(|t| resolve_index(t, uvs.len())) {
                            Some(i) => {
                                // OBJ 的 v 从底部向上，图像采样的 v 从顶部向下。
                                let [u,v] = uvs[i as usize];
                                mesh.uvs.push([u,1.-v]);
                            },
                            None => {
                                all_uv = false;
                                mesh.uvs.push([0.0, 0.0]);
                            }
                        }
                        match ni.and_then(|n| resolve_index(n, normals.len())) {
                            Some(i) => mesh.normals.push(normals[i as usize]),
                            None => {
                                all_normal = false;
                                mesh.normals.push([0.0, 0.0, 0.0]);
                            }
                        }
                        (mesh.positions.len() - 1) as u32
                    });
                    corners.push(index);
                }
                for k in 1..corners.len().saturating_sub(1) {
                    mesh.triangles.push([corners[0], corners[k], corners[k + 1]]);
                    mesh.tri_material.push(material);
                }
            }
            _ => {}
        }
    }

    if !all_uv {
        mesh.uvs.clear();
    }
    if !all_normal {
        mesh.normals.clear();
    }
    if mesh.tri_material.is_empty() && !mesh.triangles.is_empty() {
        mesh.tri_material = vec![u32::MAX; mesh.triangles.len()];
    }
    Ok(mesh)
}

// ---------------------------------------------------------------- STL

fn load_stl(data: &[u8]) -> Result<Mesh, String> {
    // 二进制 STL：80 字节头 + u32 面数 + 每面 50 字节。长度对得上就按二进制，
    // 否则按 ASCII（有的二进制文件头也以 "solid" 开头，不能只看开头）。
    if data.len() >= 84 {
        let count = u32::from_le_bytes([data[80], data[81], data[82], data[83]]) as usize;
        if 84 + count * 50 == data.len() {
            let mut mesh = Mesh::default();
            mesh.triangles = (0..count as u32).map(|i| [i * 3, i * 3 + 1, i * 3 + 2]).collect();
            mesh.tri_material = vec![u32::MAX; count];
            for face in 0..count {
                let base = 84 + face * 50 + 12;
                for corner in 0..3 {
                    let at = base + corner * 12;
                    let f = |o: usize| {
                        f32::from_le_bytes(data[at + o..at + o + 4].try_into().unwrap())
                    };
                    mesh.positions.push([f(0), f(4), f(8)]);
                }
            }
            return Ok(mesh);
        }
    }
    let text = String::from_utf8_lossy(data);
    let positions: Vec<[f32; 3]> = text
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("vertex")?;
            let v: Vec<f32> = rest.split_whitespace().filter_map(|p| p.parse().ok()).collect();
            (v.len() == 3).then(|| [v[0], v[1], v[2]])
        })
        .collect();
    let mut mesh = Mesh::default();
    mesh.triangles = (0..(positions.len() / 3) as u32)
        .map(|i| [i * 3, i * 3 + 1, i * 3 + 2])
        .collect();
    mesh.tri_material = vec![u32::MAX; mesh.triangles.len()];
    mesh.positions = positions;
    Ok(mesh)
}

// ---------------------------------------------------------------- glTF / GLB

type Mat4 = [[f32; 4]; 4];

const IDENTITY: Mat4 = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

fn mul(a: Mat4, b: Mat4) -> Mat4 {
    // glTF 矩阵列主序：m[列][行]。
    let mut out = [[0.0; 4]; 4];
    for c in 0..4 {
        for r in 0..4 {
            out[c][r] = (0..4).map(|k| a[k][r] * b[c][k]).sum();
        }
    }
    out
}

fn transform(m: &Mat4, p: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * p[0] + m[1][0] * p[1] + m[2][0] * p[2] + m[3][0],
        m[0][1] * p[0] + m[1][1] * p[1] + m[2][1] * p[2] + m[3][1],
        m[0][2] * p[0] + m[1][2] * p[1] + m[2][2] * p[2] + m[3][2],
    ]
}

fn transform_dir(m: &Mat4, v: [f32; 3]) -> [f32; 3] {
    normalize([
        m[0][0] * v[0] + m[1][0] * v[1] + m[2][0] * v[2],
        m[0][1] * v[0] + m[1][1] * v[1] + m[2][1] * v[2],
        m[0][2] * v[0] + m[1][2] * v[1] + m[2][2] * v[2],
    ])
}

fn load_gltf(path: &Path) -> Result<Mesh, String> {
    let (document, buffers, images) = gltf::import(path).map_err(|e| e.to_string())?;
    let mut mesh = Mesh::default();

    // 材质：保留模型内嵌的基色、法线、ORM 和自发光，外部扫描只补空槽。
    for material in document.materials() {
        let pbr = material.pbr_metallic_roughness();
        let factor = pbr.base_color_factor();
        let read_texture = |texture: gltf::Texture| -> Option<Texture> {
            let data = images.get(texture.source().index())?;
            Some(Texture { width: data.width, height: data.height, pixels: to_rgba8(data) })
        };
        let texture = pbr.base_color_texture().and_then(|info| read_texture(info.texture()));
        let normal = material.normal_texture().and_then(|info| read_texture(info.texture()));
        let emissive = material.emissive_texture().and_then(|info| read_texture(info.texture()));
        let (mut occlusion, roughness_texture, metallic_texture) = if let Some(info) = pbr.metallic_roughness_texture() {
            if let Some(packed) = read_texture(info.texture()) {
                let (mut occlusion, mut roughness, mut metallic) = (packed.clone(), packed.clone(), packed.clone());
                for index in 0..packed.width as usize * packed.height as usize {
                    let pixel = &packed.pixels[index * 4..index * 4 + 4];
                    let r = pixel[0]; let g = pixel[1]; let b = pixel[2];
                    occlusion.pixels[index * 4..index * 4 + 4].copy_from_slice(&[r, r, r, 255]);
                    roughness.pixels[index * 4..index * 4 + 4].copy_from_slice(&[g, g, g, 255]);
                    metallic.pixels[index * 4..index * 4 + 4].copy_from_slice(&[b, b, b, 255]);
                }
                (Some(occlusion), Some(roughness), Some(metallic))
            } else { (None, None, None) }
        } else { (None, None, None) };
        // AO 可以引用独立纹理；未指定时才复用金属度/粗糙度打包纹理的 R 通道。
        if let Some(info) = material.occlusion_texture() {
            if let Some(texture) = read_texture(info.texture()) {
                let mut red = texture.clone();
                for pixel in red.pixels.chunks_exact_mut(4) {
                    let value = pixel[0]; pixel[0] = value; pixel[1] = value; pixel[2] = value;
                }
                occlusion = Some(red);
            }
        }
        mesh.materials.push(Material {
            name: material.name().unwrap_or("").to_string(),
            base_color: factor,
            metallic: pbr.metallic_factor(),
            roughness: pbr.roughness_factor(),
            texture, normal, occlusion, roughness_texture, metallic_texture, emissive,
        });
    }

    // 形态键：先按与顶点相同的顺序收集每个 primitive 的目标位移，
    // 再核对数量；名称取节点/网格自带的 extras 或「形态 1..N」。
    collect_gltf_morphs(&document, &buffers, &mut mesh);

    let armature = crate::anim_gltf::extract(&document, &buffers);
    let skinned = armature.as_ref().is_some_and(|a| a.has_skin());
    let scene = document.default_scene().or_else(|| document.scenes().next());
    match scene {
        Some(scene) => {
            for node in scene.nodes() {
                if skinned {
                    // 蒙皮模型：顶点留在「绑定姿势的本地空间」，骨骼矩阵在渲染时
                    // 负责把它带到世界空间。若这里烘焙父变换，蒙皮时会二次变换。
                    visit_gltf_unskinned_node(&node, &buffers, &mut mesh);
                } else {
                    visit_gltf(&node, IDENTITY, &buffers, &mut mesh);
                }
            }
        }
        None => {
            for m in document.meshes() {
                append_gltf(&m, IDENTITY, &buffers, &mut mesh);
            }
        }
    }
    // 权重按顶点顺序收集，必须与网格顶点数一致；不一致时放弃蒙皮避免画错。
    if let Some(mut a) = armature {
        if a.has_skin() && a.weights.len() != mesh.positions.len() { a.weights.clear(); a.vertex_skin.clear(); }
        mesh.armature = Some(a);
    }
    Ok(mesh)
}


fn visit_gltf(
    node: &gltf::Node,
    parent: Mat4,
    buffers: &[gltf::buffer::Data],
    mesh: &mut Mesh,
) {
    let world = mul(parent, node.transform().matrix());
    if let Some(m) = node.mesh() {
        append_gltf(&m, world, buffers, mesh);
    }
    for child in node.children() {
        visit_gltf(&child, world, buffers, mesh);
    }
}

/// 蒙皮模型：按与 `visit_gltf` 完全相同的顺序读顶点，但不烘焙父级世界变换。
/// 顶点留在绑定姿势的本地空间，渲染时由骨骼矩阵带到世界空间。
fn visit_gltf_unskinned_node(
    node: &gltf::Node,
    buffers: &[gltf::buffer::Data],
    mesh: &mut Mesh,
) {
    if let Some(m) = node.mesh() {
        append_gltf(&m, IDENTITY, buffers, mesh);
    }
    for child in node.children() {
        visit_gltf_unskinned_node(&child, buffers, mesh);
    }
}

fn append_gltf(m: &gltf::Mesh, world: Mat4, buffers: &[gltf::buffer::Data], mesh: &mut Mesh) {
    for primitive in m.primitives() {
        if primitive.mode() != gltf::mesh::Mode::Triangles {
            continue;
        }
        let reader = primitive.reader(|b| buffers.get(b.index()).map(|d| &d.0[..]));
        let Some(positions) = reader.read_positions() else { continue };
        let base = mesh.positions.len() as u32;
        let material = primitive.material().index().map(|i| i as u32).unwrap_or(u32::MAX);
        for p in positions {
            mesh.positions.push(transform(&world, [p[0], p[1], p[2]]));
        }
        if let Some(normals) = reader.read_normals() {
            for n in normals {
                mesh.normals.push(transform_dir(&world, [n[0], n[1], n[2]]));
            }
        }
        if let Some(uvs) = reader.read_tex_coords(0) {
            for uv in uvs.into_f32() {
                mesh.uvs.push([uv[0], uv[1]]);
            }
        }
        let added = mesh.positions.len() as u32 - base;
        match reader.read_indices() {
            Some(indices) => {
                for tri in indices.into_u32().collect::<Vec<_>>().chunks_exact(3) {
                    mesh.triangles.push([base + tri[0], base + tri[1], base + tri[2]]);
                    mesh.tri_material.push(material);
                }
            }
            None => {
                for i in (0..added / 3).map(|i| i * 3) {
                    mesh.triangles.push([base + i, base + i + 1, base + i + 2]);
                    mesh.tri_material.push(material);
                }
            }
        }
    }
}

/// 按 `append_gltf` 的顶点顺序收集形态键位移。
///
/// glTF 的形态键挂在 primitive 上，每个目标是一组 POSITION 位移（SCALAR 分量
/// 数必须和该 primitive 的 POSITION 数一致）。遍历顺序必须与 `visit_gltf` /
/// `visit_gltf_unskinned_node` 一致（scene → node → children），且蒙皮模型不烘焙
/// 父变换（位移按方向矩阵变换）。收集完若有任一目标长度 ≠ 顶点数，整体丢弃，
/// 避免画出错位的表情。
fn collect_gltf_morphs(document: &gltf::Document, buffers: &[gltf::buffer::Data], mesh: &mut Mesh) {
    use crate::mesh::MorphTarget;
    if mesh.positions.is_empty() { return; }
    let skinned = document.skins().next().is_some();
    let mut targets: Vec<MorphTarget> = Vec::new();
    let mut ok = true;

    fn collect_node(
        node: &gltf::Node,
        world: Mat4,
        buffers: &[gltf::buffer::Data],
        skinned: bool,
        targets: &mut Vec<MorphTarget>,
        ok: &mut bool,
    ) {
        if let Some(m) = node.mesh() {
            collect_mesh(&m, world, buffers, skinned, targets, ok);
        }
        for child in node.children() {
            let child_world = mul(world, child.transform().matrix());
            collect_node(&child, child_world, buffers, skinned, targets, ok);
        }
    }
    fn collect_mesh(
        m: &gltf::Mesh,
        world: Mat4,
        buffers: &[gltf::buffer::Data],
        skinned: bool,
        targets: &mut Vec<MorphTarget>,
        ok: &mut bool,
    ) {
        for primitive in m.primitives() {
            if primitive.mode() != gltf::mesh::Mode::Triangles { continue; }
            let reader = primitive.reader(|b| buffers.get(b.index()).map(|d| &d.0[..]));
            let vertex_count = reader.read_positions().map(|p| p.count()).unwrap_or(0);
            if vertex_count == 0 { continue; }
            let morphs: Vec<_> = reader.read_morph_targets().collect();
            if morphs.is_empty() { continue; }
            for (target_index, target) in morphs.iter().enumerate() {
                let displacement = match &target.0 {
                    Some(accessor) => accessor.clone().collect::<Vec<[f32; 3]>>(),
                    None => { *ok = false; continue; }
                };
                if displacement.len() != vertex_count { *ok = false; continue; }
                if targets.len() <= target_index {
                    targets.push(MorphTarget {
                        name: format!("形态 {}", target_index + 1),
                        deltas: Vec::new(),
                        weight: 0.0,
                    });
                }
                for d in displacement {
                    let transformed = if skinned { d } else { transform_dir(&world, d) };
                    targets[target_index].deltas.push(transformed);
                }
            }
        }
    }

    let scene = document.default_scene().or_else(|| document.scenes().next());
    match scene {
        Some(scene) => {
            for node in scene.nodes() {
                let world = if skinned { IDENTITY } else { node.transform().matrix() };
                collect_node(&node, world, buffers, skinned, &mut targets, &mut ok);
            }
        }
        None => {
            for m in document.meshes() { collect_mesh(&m, IDENTITY, buffers, skinned, &mut targets, &mut ok); }
        }
    }

    if ok && !targets.is_empty() {
        let valid = targets.into_iter().filter(|t| t.deltas.len() == mesh.positions.len()).collect::<Vec<_>>();
        if !valid.is_empty() && valid.iter().all(|t| t.deltas.len() == mesh.positions.len()) {
            mesh.morphs = valid;
        }
    }
}

fn to_rgba8(data: &gltf::image::Data) -> Vec<u8> {
    use gltf::image::Format;
    let count = (data.width * data.height) as usize;
    let mut out = Vec::with_capacity(count * 4);
    match data.format {
        Format::R8 => {
            for &r in &data.pixels {
                out.extend_from_slice(&[r, r, r, 255]);
            }
        }
        Format::R8G8 => {
            for px in data.pixels.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
        }
        Format::R8G8B8 => {
            for px in data.pixels.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        Format::R8G8B8A8 => out.extend_from_slice(&data.pixels),
        _ => {
            // 其余（16 位等）退化成白。
            out.resize(count * 4, 255);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gltf_independent_occlusion_wins_over_packed_red_channel() {
        let mut positions = Vec::new();
        for point in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for value in point { positions.extend_from_slice(&value.to_le_bytes()); }
        }
        let mut uvs = Vec::new();
        for uv in [[0.0f32, 0.0], [1.0, 0.0], [0.0, 1.0]] {
            for value in uv { uvs.extend_from_slice(&value.to_le_bytes()); }
        }
        fn base64(bytes: &[u8]) -> String {
            const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let n = (chunk[0] as u32) << 16 | (chunk.get(1).copied().unwrap_or(0) as u32) << 8 | chunk.get(2).copied().unwrap_or(0) as u32;
                for (shift, index) in [(18, 0), (12, 1), (6, 2), (0, 3)] {
                    out.push(if index > chunk.len() { '=' } else { TABLE[((n >> shift) & 63) as usize] as char });
                }
            }
            out
        }
        let dir = tempfile::tempdir().unwrap();
        let packed = dir.path().join("orm.png");
        let ao = dir.path().join("ao.png");
        image::RgbImage::from_pixel(1, 1, image::Rgb([10, 100, 200])).save(&packed).unwrap();
        image::RgbImage::from_pixel(1, 1, image::Rgb([230, 0, 0])).save(&ao).unwrap();
        let json = format!(r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],"nodes":[{{"mesh":0}}],"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0,"TEXCOORD_0":1}},"material":0}}]}}],"materials":[{{"pbrMetallicRoughness":{{"metallicRoughnessTexture":{{"index":0}}}},"occlusionTexture":{{"index":1}}}}],"textures":[{{"source":0}},{{"source":1}}],"images":[{{"uri":"orm.png"}},{{"uri":"ao.png"}}],"buffers":[{{"byteLength":36,"uri":"data:application/octet-stream;base64,{}"}},{{"byteLength":24,"uri":"data:application/octet-stream;base64,{}"}}],"bufferViews":[{{"buffer":0,"byteLength":36}},{{"buffer":1,"byteLength":24}}],"accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0.0,0.0,0.0],"max":[1.0,1.0,0.0]}},{{"bufferView":1,"componentType":5126,"count":3,"type":"VEC2"}}]}}"#, base64(&positions), base64(&uvs));
        let path = dir.path().join("material.gltf");
        std::fs::write(&path, json).unwrap();
        let mesh = load_gltf(&path).unwrap();
        let material = &mesh.materials[0];
        assert_eq!(material.occlusion.as_ref().unwrap().pixels[..3], [230, 230, 230]);
        assert_eq!(material.roughness_texture.as_ref().unwrap().pixels[..3], [100, 100, 100]);
        assert_eq!(material.metallic_texture.as_ref().unwrap().pixels[..3], [200, 200, 200]);
    }
}


pub fn triangle_normal(mesh: &Mesh, triangle: usize) -> [f32; 3] {
    let Some(tri) = mesh.triangles.get(triangle) else {
        return [0.0, 1.0, 0.0];
    };
    let (Some(a), Some(b), Some(c)) = (
        mesh.positions.get(tri[0] as usize),
        mesh.positions.get(tri[1] as usize),
        mesh.positions.get(tri[2] as usize),
    ) else {
        return [0.0, 1.0, 0.0];
    };
    normalize(face_normal(a, b, c))
}

#[test]
fn obj_maps_follow_material_and_image_origin() {
    let tmp = tempfile::tempdir().unwrap();
    let tex = tmp.path().join("tex");
    std::fs::create_dir(&tex).unwrap();
    let path = tmp.path().join("test.obj");
    std::fs::write(&path,"v 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0.2 0.25\nusemtl A\nf 1/1 2/1 3/1\nusemtl B\nf 3/1 2/1 1/1").unwrap();
    for (name,value) in [("a.png",10),("b.png",80)] {
        image::RgbImage::from_pixel(2,2,image::Rgb([value,0,0])).save(tex.join(name)).unwrap();
    }
    let mesh=load(&path).unwrap();
    assert_eq!(mesh.uvs[0],[0.2,0.75]);
    for (i,value) in [10,80].into_iter().enumerate() {
        assert_eq!(mesh.material_of(i).unwrap().texture.as_ref().unwrap().pixels[0],value);
    }
}
