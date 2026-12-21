//! FBX 加载：调用 vendored ufbx 的 C 桥接（见 third_party/ufbx/fbx_bridge.c）。
//!
//! 桥接把所有内容拷进扁平数组，这里再转成 `Mesh`；贴图从内嵌字节或
//! 相对文件名解码（相对 `base_dir`，即 FBX 所在目录）。

use std::ffi::{c_char, c_void, CStr};
use std::path::{Path, PathBuf};

use crate::mesh::{Material, Mesh, Texture};

#[repr(C)]
struct RawMaterial {
    base_color: [f32; 4],
    metallic: f32,
    roughness: f32,
    base_color_texture: i32,
    name: *const c_char,
}

#[repr(C)]
struct RawTexture {
    data: *const u8,
    size: usize,
    relative_filename: *const c_char,
}

#[repr(C)]
struct RawResult {
    positions: *mut f32,
    normals: *mut f32,
    uvs: *mut f32,
    vertex_count: u32,
    has_normals: u8,
    has_uvs: u8,
    _pad: [u8; 2],
    triangles: *mut u32,
    tri_material: *mut u32,
    triangle_count: u32,
    materials: *mut RawMaterial,
    material_count: u32,
    textures: *mut RawTexture,
    texture_count: u32,
    owned_scene: *mut c_void,
}

extern "C" {
    fn serpent_fbx_load(
        data: *const u8,
        size: usize,
        out: *mut RawResult,
        err: *mut c_char,
        err_cap: usize,
    ) -> i32;
    fn serpent_fbx_free(out: *mut RawResult);
}

pub fn load_fbx(data: &[u8], base_dir: Option<&Path>) -> Result<Mesh, String> {
    unsafe {
        let mut raw: RawResult = std::mem::zeroed();
        let mut err = [0 as c_char; 512];
        let ok = serpent_fbx_load(
            data.as_ptr(),
            data.len(),
            &mut raw,
            err.as_mut_ptr(),
            err.len(),
        );
        if ok == 0 {
            let message = CStr::from_ptr(err.as_ptr()).to_string_lossy().into_owned();
            return Err(if message.is_empty() {
                "FBX 解析失败".to_string()
            } else {
                message
            });
        }
        let converted = convert(&raw, base_dir);
        // 无论成败都要释放 scene 与数组。
        serpent_fbx_free(&mut raw);
        converted
    }
}

/// 把桥接的原始结构转成 `Mesh`；必须在 `serpent_fbx_free` 之前调用。
unsafe fn convert(raw: &RawResult, base_dir: Option<&Path>) -> Result<Mesh, String> {
    let vn = raw.vertex_count as usize;
    let tn = raw.triangle_count as usize;
    if tn == 0 {
        return Err("模型里没有三角面".to_string());
    }
    // C 侧在分配前已经执行同样的限制；这里守住 FFI 边界，避免异常桥接结果
    // 触发 usize 乘法溢出或后续大规模克隆。
    if vn > 4_000_000 || tn > 8_000_000 {
        return Err("模型过大：预览最多支持 400 万展开顶点、800 万三角面；请先简化模型".to_string());
    }
    if vn == 0 || raw.positions.is_null() || raw.triangles.is_null() || raw.tri_material.is_null() {
        return Err("FBX 返回了无效的顶点或三角面数据".to_string());
    }
    if (raw.has_normals != 0 && raw.normals.is_null())
        || (raw.has_uvs != 0 && raw.uvs.is_null())
        || (raw.material_count > 0 && raw.materials.is_null())
        || (raw.texture_count > 0 && raw.textures.is_null())
    {
        return Err("FBX 数据指针与数量不一致".to_string());
    }

    let mut mesh = Mesh::default();

    let positions = std::slice::from_raw_parts(raw.positions, vn * 3);
    mesh.positions = positions
        .chunks_exact(3)
        .map(|c| [c[0], c[1], c[2]])
        .collect();
    if raw.has_normals != 0 && !raw.normals.is_null() {
        let normals = std::slice::from_raw_parts(raw.normals, vn * 3);
        mesh.normals = normals
            .chunks_exact(3)
            .map(|c| crate::mesh::normalize([c[0], c[1], c[2]]))
            .collect();
    }
    if raw.has_uvs != 0 && !raw.uvs.is_null() {
        let uvs = std::slice::from_raw_parts(raw.uvs, vn * 2);
        mesh.uvs = uvs.chunks_exact(2).map(|c| [c[0], c[1]]).collect();
    }

    let indices = std::slice::from_raw_parts(raw.triangles, tn * 3);
    if indices.iter().any(|index| *index as usize >= vn) {
        return Err("FBX 三角面引用了不存在的顶点".to_string());
    }
    mesh.triangles = indices
        .chunks_exact(3)
        .map(|c| [c[0], c[1], c[2]])
        .collect();
    let tri_material = std::slice::from_raw_parts(raw.tri_material, tn);
    mesh.tri_material = tri_material.to_vec();

    // 贴图：先解码成像素，这样 C 侧 scene 释放后仍可用。
    let texture_count = raw.texture_count as usize;
    let mut textures: Vec<Option<Texture>> = vec![None; texture_count];
    if texture_count > 0 && !raw.textures.is_null() {
        let raw_textures = std::slice::from_raw_parts(raw.textures, texture_count);
        for (i, tex) in raw_textures.iter().enumerate() {
            textures[i] = decode_texture(tex, base_dir);
        }
    }

    let material_count = raw.material_count as usize;
    if material_count > 0 && !raw.materials.is_null() {
        let raw_materials = std::slice::from_raw_parts(raw.materials, material_count);
        mesh.materials = raw_materials
            .iter()
            .map(|m| {
                let name = if m.name.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(m.name).to_string_lossy().into_owned()
                };
                let texture = if m.base_color_texture >= 0 {
                    textures.get(m.base_color_texture as usize).cloned().flatten()
                } else {
                    None
                };
                Material {
                    name,
                    base_color: m.base_color,
                    metallic: m.metallic,
                    roughness: m.roughness,
                    texture,
                    ..Material::default()
                }
            })
            .collect();
    }

    if mesh.positions.is_empty() {
        return Err("模型里没有顶点".to_string());
    }
    Ok(mesh)
}

unsafe fn decode_texture(raw: &RawTexture, base_dir: Option<&Path>) -> Option<Texture> {
    // 优先用内嵌字节；否则按相对文件名找文件。
    if !raw.data.is_null() && raw.size > 0 {
        let bytes = std::slice::from_raw_parts(raw.data, raw.size);
        if let Some(texture) = decode_image(bytes) {
            return Some(texture);
        }
    }
    if raw.relative_filename.is_null() {
        return None;
    }
    let name = CStr::from_ptr(raw.relative_filename).to_string_lossy().into_owned();
    if name.is_empty() {
        return None;
    }
    let base = base_dir?;
    let mut candidates: Vec<PathBuf> = Vec::new();
    let normalized = name.replace('\\', "/");
    candidates.push(base.join(&normalized));
    if let Some(file) = Path::new(&normalized).file_name() {
        candidates.push(base.join(file));
    }
    for candidate in candidates {
        if let Ok(bytes) = std::fs::read(&candidate) {
            if let Some(texture) = decode_image(&bytes) {
                return Some(texture);
            }
        }
    }
    None
}

fn decode_image(bytes: &[u8]) -> Option<Texture> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let decoder = reader.into_decoder().ok()?;
    let (width, height) = image::ImageDecoder::dimensions(&decoder);
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 32_000_000 {
        return None;
    }
    let mut image = image::DynamicImage::from_decoder(decoder).ok()?;
    if image.width() > 2048 || image.height() > 2048 {
        image = image.resize(2048, 2048, image::imageops::FilterType::Triangle);
    }
    let image = image.into_rgba8();
    Some(Texture {
        width: image.width(),
        height: image.height(),
        pixels: image.into_raw(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_null_bridge_data_before_forming_slices() {
        let raw: RawResult = unsafe { std::mem::zeroed() };
        let error = unsafe { convert(&raw, None) }.unwrap_err();
        assert!(error.contains("三角面"));
        let mut positions = [0.0f32; 3];
        let mut indices = [0u32; 3];
        let mut materials = [u32::MAX];
        let raw = RawResult {
            positions: positions.as_mut_ptr(), vertex_count: 1,
            triangles: indices.as_mut_ptr(), tri_material: materials.as_mut_ptr(),
            triangle_count: 1, ..unsafe { std::mem::zeroed() }
        };
        assert!(unsafe { convert(&raw, None) }.is_ok());
        let mut indices = [0u32, 1, 2];
        let raw = RawResult {
            positions: positions.as_mut_ptr(), vertex_count: 1,
            triangles: indices.as_mut_ptr(), tri_material: materials.as_mut_ptr(),
            triangle_count: 1, ..unsafe { std::mem::zeroed() }
        };
        assert!(unsafe { convert(&raw, None) }.unwrap_err().contains("不存在的顶点"));

        let mut raw: RawResult = unsafe { std::mem::zeroed() };
        raw.vertex_count = 4_000_001;
        raw.triangle_count = 1;
        assert!(unsafe { convert(&raw, None) }.unwrap_err().contains("模型过大"));
        let mut raw: RawResult = unsafe { std::mem::zeroed() };
        raw.triangle_count = 8_000_001;
        assert!(unsafe { convert(&raw, None) }.unwrap_err().contains("模型过大"));
    }

    #[test]
    fn embedded_images_downscale_before_allocation() {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(3000, 1000, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut bytes, image::ImageFormat::Png).unwrap();
        let texture = decode_image(bytes.get_ref()).unwrap();
        assert_eq!((texture.width, texture.height), (2048, 683));

        // 尺寸虽大但不是 PNG；无效贴图必须降级，不能影响模型本体加载。
        assert!(decode_image(b"not an image").is_none());
    }
}
