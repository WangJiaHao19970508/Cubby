//! `.sbsar`（Substance 3D 材质归档）实时预览。
//!
//! 不走「去 `.sbsar` 周边目录找同名 png/jpg」那套替身逻辑，而是直接用本机已安装的
//! Substance 引擎渲染包内图表：
//! - 首选本机 **Connecter** 自带的 CPU Substance 引擎（`substance_sse2_blend.dll` +
//!   `substance_linker.dll` + Connecter 封装好的 `Designconnected.FileFormats.Substance.Native.dll`），
//!   不需要 Adobe 账号或 Designer 授权，输出纯 RGBA8 像素缓冲。
//! - 若没装 Connecter 但装了 Substance Designer / Automation Toolkit，再回退它的 `sbsrender.exe`。
//!
//! 列表缩略图：用烘出的 PBR 通道算一颗光照材质球；主预览：挂到可旋转的 3D 球体上交互查看。

use image::{DynamicImage, RgbaImage};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn quiet(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    cmd
}

fn wait(child: &mut std::process::Child, timeout: Duration, cancel: &AtomicBool) -> bool {
    let now = Instant::now();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return status.success();
        }
        if cancel.load(Ordering::Relaxed) || now.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[derive(Clone)]
struct RenderedMap {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    output_type: String,
}

struct RenderedMaterial {
    label: String,
    maps: Vec<RenderedMap>,
}

/// 一张渲染图的名称 → 材质贴图槽类别（和 Connecter `OutputTypeMapper` 对齐）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Channel {
    Albedo,
    Normal,
    Roughness,
    Metallic,
    Occlusion,
    Emissive,
    Glossiness,
}

fn classify_output(type_name: &str) -> Option<Channel> {
    let t = type_name.trim().to_ascii_lowercase().replace([' ', '-'], "_");
    let compact = t.replace('_', "");
    if ["basecolor", "basecolour", "albedo", "basecolornode", "color"].contains(&compact.as_str()) {
        return Some(Channel::Albedo);
    }
    match compact.as_str() {
        "diffuse" | "diffusecolor" => Some(Channel::Albedo),
        "normal" | "normalgl" | "normaldx" | "normalmap" => Some(Channel::Normal),
        "roughness" => Some(Channel::Roughness),
        "metallic" | "metalness" => Some(Channel::Metallic),
        "ambientocclusion" | "occlusion" | "ao" => Some(Channel::Occlusion),
        "emissive" | "emission" | "glow" => Some(Channel::Emissive),
        "glossiness" | "gloss" | "smoothness" => Some(Channel::Glossiness),
        _ => None,
    }
}

/// 和 Connecter 的 `SBSPbrWorkflowTypeSelector` 一致：有 BaseColor → 金属粗糙度(1)；
/// 有 Diffuse → 高光光泽度(2)；都没有 → 0。
fn workflow_type(types: &[String]) -> i32 {
    if types.iter().any(|t| matches!(classify_output(t), Some(Channel::Albedo)) && {
        let c = t.trim().to_ascii_lowercase().replace([' ', '-', '_'], "");
        c.contains("basecol")
    }) {
        1
    } else if types.iter().any(|t| classify_output(t) == Some(Channel::Albedo)) {
        2
    } else {
        0
    }
}

// ============================================================================
//  路径与定位
// ============================================================================

#[cfg(windows)]
mod engine {
    use super::*;
    use std::ffi::{CStr, c_char, c_void};
    use std::sync::{Mutex, OnceLock};

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct SBSFileMetadataNative {
        pub materials_count: i32,
        pub materials: *mut SBSMaterialMetadataNative,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct SBSMaterialMetadataNative {
        pub label: *mut c_char,
        pub outputs_count: i32,
        pub outputs: *mut SBSOutputMetadataNative,
        pub package_url: *mut c_char,
        pub presets_count: i32,
        pub presets: *mut c_void,
        pub inputs_count: i32,
        pub inputs: *mut c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct SBSOutputMetadataNative {
        pub id: u32,
        pub type_ptr: *mut c_char,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct SBSOutputImageNative {
        pub output_id: u32,
        pub width: u32,
        pub height: u32,
        pub size: i32,
        pub data: *mut u8,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct GetSBSOutputImagesResult {
        pub images_count: i32,
        pub images: *mut SBSOutputImageNative,
        pub inputs_count: i32,
        pub inputs: *mut c_void,
    }

    type GetMaterialsFromBytesFn = unsafe extern "C" fn(*const u8, i32, i32) -> SBSFileMetadataNative;
    type ReleaseResultFn = unsafe extern "C" fn(SBSFileMetadataNative);
    type GetOutputImagesFromBytesFn = unsafe extern "C" fn(
        *const u8, i32, *const c_char, i32, i32, i32, i32, i32, *const c_char, i32, i32, *const c_void, i32,
    ) -> GetSBSOutputImagesResult;
    type ReleaseOutputImagesFn = unsafe extern "C" fn(GetSBSOutputImagesResult);

    struct NativeApi {
        // 库句柄必须一直活着，引擎内部会在运行中继续通过符号引用调用引擎函数。
        _engine_lib: libloading::os::windows::Library,
        _linker_lib: libloading::os::windows::Library,
        _wrapper_lib: libloading::os::windows::Library,
        get_materials: GetMaterialsFromBytesFn,
        release_result: ReleaseResultFn,
        get_images: GetOutputImagesFromBytesFn,
        release_images: ReleaseOutputImagesFn,
    }

    // `Library` 与函数指针本身可跨线程传递，实际渲染统一由全局互斥锁串行化。
    unsafe impl Send for NativeApi {}
    unsafe impl Sync for NativeApi {}

    static API: OnceLock<Option<NativeApi>> = OnceLock::new();
    static RENDER_LOCK: Mutex<()> = Mutex::new(());

    fn candidate_lib_dirs() -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(p) = std::env::var_os("CUBBY_SUBSTANCE_LIB") {
            dirs.push(PathBuf::from(p));
        }
        for base in [
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            std::env::var_os("ProgramFiles").map(PathBuf::from),
            std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
        ]
        .into_iter()
        .flatten()
        {
            dirs.push(base.join("Design Connected/Connecter/application/lib"));
        }
        for install in connecter_registry_locations() {
            dirs.push(install.join("application/lib"));
            dirs.push(install.join("lib"));
        }
        dirs
    }

    fn connecter_registry_locations() -> Vec<PathBuf> {
        use windows::Win32::System::Registry::*;
        fn read_value(key: HKEY, name: &str) -> Option<String> {
            let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
            unsafe {
                let mut len: u32 = 0;
                if RegQueryValueExW(key, windows::core::PCWSTR(wide.as_ptr()), None, None, None, Some(&mut len)).is_ok()
                    && len > 0
                {
                    let mut buf = vec![0u8; len as usize];
                    if RegQueryValueExW(key, windows::core::PCWSTR(wide.as_ptr()), None, None, Some(buf.as_mut_ptr()), Some(&mut len)).is_ok() {
                        let w: Vec<u16> = buf.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
                        let s = String::from_utf16_lossy(&w).trim_end_matches('\0').to_string();
                        return Some(s);
                    }
                }
            }
            None
        }
        let roots = [
            (HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall"),
            (HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall"),
            (HKEY_CURRENT_USER, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall"),
        ];
        let mut out = Vec::new();
        unsafe {
            for (root, path) in roots {
                let mut key = HKEY::default();
                let path_w: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
                if RegOpenKeyExW(root, windows::core::PCWSTR(path_w.as_ptr()), Some(0), KEY_READ, &mut key).is_err() {
                    continue;
                }
                for idx in 0..256u32 {
                    let mut name_buf = [0u16; 256];
                    let mut name_len = name_buf.len() as u32;
                    if RegEnumKeyExW(key, idx, Some(windows::core::PWSTR(name_buf.as_mut_ptr())), &mut name_len, None, None, None, None).is_err() {
                        break;
                    }
                    let name_w: Vec<u16> = name_buf[..name_len as usize].iter().copied().chain(Some(0)).collect();
                    let mut sub = HKEY::default();
                    if RegOpenKeyExW(key, windows::core::PCWSTR(name_w.as_ptr()), Some(0), KEY_READ, &mut sub).is_err() {
                        continue;
                    }
                    for field in ["InstallLocation", "DisplayIcon", "UninstallString"] {
                        if let Some(v) = read_value(sub, field) {
                            let lower = v.to_ascii_lowercase();
                            if lower.contains("connecter") {
                                let trimmed = v.trim_matches('"').replace('/', "\\");
                                if lower.contains("connecter\\application") {
                                    if let Some(pos) = lower.find("connecter\\application") {
                                        out.push(PathBuf::from(&trimmed[..pos + "connecter".len()]));
                                    }
                                } else {
                                    let p = PathBuf::from(&trimmed);
                                    if p.is_dir() {
                                        out.push(p);
                                    } else if let Some(parent) = p.parent() {
                                        if let Some(anc) = parent.ancestors().find(|a| a.file_name().map(|n| n.eq_ignore_ascii_case("Connecter")).unwrap_or(false)) {
                                            out.push(anc.to_path_buf());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let _ = RegCloseKey(sub);
                }
                let _ = RegCloseKey(key);
            }
        }
        out
    }

    unsafe fn load_api() -> Option<NativeApi> {
        use libloading::os::windows::LOAD_WITH_ALTERED_SEARCH_PATH;
        for dir in candidate_lib_dirs() {
            let wrapper_path = dir.join("Designconnected.FileFormats.Substance.Native.dll");
            let engine_path = dir.join("substance_sse2_blend.dll");
            let linker_path = dir.join("substance_linker.dll");
            if !(wrapper_path.is_file() && engine_path.is_file() && linker_path.is_file()) {
                continue;
            }
            unsafe {
                let Ok(engine_lib) = libloading::os::windows::Library::load_with_flags(&engine_path, LOAD_WITH_ALTERED_SEARCH_PATH) else { continue };
                let Ok(linker_lib) = libloading::os::windows::Library::load_with_flags(&linker_path, LOAD_WITH_ALTERED_SEARCH_PATH) else { continue };
                let Ok(wrapper_lib) = libloading::os::windows::Library::load_with_flags(&wrapper_path, LOAD_WITH_ALTERED_SEARCH_PATH) else { continue };
                let loaded: Result<NativeApi, libloading::Error> = (|| {
                    Ok(NativeApi {
                        get_materials: *wrapper_lib.get::<GetMaterialsFromBytesFn>(b"GetMaterialsFromBytes\0")?,
                        release_result: *wrapper_lib.get::<ReleaseResultFn>(b"ReleaseResult\0")?,
                        get_images: *wrapper_lib.get::<GetOutputImagesFromBytesFn>(b"GetOutputImagesFromBytes\0")?,
                        release_images: *wrapper_lib.get::<ReleaseOutputImagesFn>(b"ReleaseOutputImages\0")?,
                        _engine_lib: engine_lib,
                        _linker_lib: linker_lib,
                        _wrapper_lib: wrapper_lib,
                    })
                })();
                if let Ok(api) = loaded {
                    return Some(api);
                }
            }
        }
        None
    }

    fn ansi_string(ptr: *const c_char) -> String {
        if ptr.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
        }
    }

    pub fn render_native(path: &Path, edge: u32) -> Result<RenderedMaterial, String> {
        let api = API.get_or_init(|| unsafe { load_api() }).as_ref().ok_or_else(|| "未找到可用的 Substance 引擎（未检测到 Connecter 运行库）".to_string())?;
        let _guard = RENDER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = std::fs::read(path).map_err(|e| format!("读取 .sbsar 失败：{e}"))?;
        if bytes.is_empty() || bytes.len() > i32::MAX as usize {
            return Err(".sbsar 文件为空或过大".into());
        }
        unsafe {
            // SBSMaterialOptions: 0 = None（包含输出清单，连输入默认值也用图表自带的）。
            let meta: SBSFileMetadataNative = (api.get_materials)(bytes.as_ptr(), bytes.len() as i32, 0);
            let result: Result<RenderedMaterial, String> = (|| {
                if meta.materials_count <= 0 || meta.materials.is_null() {
                    return Err("引擎没有在这个 .sbsar 里解析到材质图表".into());
                }
                // 和 Connecter 一致取第一个图表材质。
                let m = &*meta.materials;
                let label = ansi_string(m.label);
                let mut types = Vec::new();
                let mut out_meta = Vec::new();
                for i in 0..m.outputs_count.max(0) as usize {
                    let o = *m.outputs.add(i);
                    let t = ansi_string(o.type_ptr);
                    types.push(t.clone());
                    out_meta.push((o.id, t));
                }
                let wf = workflow_type(&types);
                // SBSPixelFormat: RGBA8 = 1；ImageOptions 参数为 coresCount（0 = 全部核心）。
                let size = edge.clamp(64, 2048) as i32;
                let imgs: GetSBSOutputImagesResult = (api.get_images)(
                    bytes.as_ptr(),
                    bytes.len() as i32,
                    m.package_url,
                    1,
                    size,
                    size,
                    wf,
                    0,
                    std::ptr::null(),
                    0,
                    0,
                    std::ptr::null(),
                    0,
                );
                let images_result: Result<Vec<(u32, RenderedMap)>, String> = (|| {
                    if imgs.images_count < 0 || (imgs.images_count > 0 && imgs.images.is_null()) {
                        return Err("引擎返回了无效的贴图指针".into());
                    }
                    let mut maps = Vec::with_capacity(imgs.images_count as usize);
                    for i in 0..imgs.images_count as usize {
                        let im = *imgs.images.add(i);
                        let expected = (im.width as u64) * (im.height as u64) * 4;
                        if im.data.is_null() || im.size <= 0 || expected == 0 || expected > (im.size as u64) + 16 || (im.size as usize) % ((im.width.max(1)) as usize * 4) != 0 {
                            continue;
                        }
                        let pixels = std::slice::from_raw_parts(im.data as *const u8, im.size as usize).to_vec();
                        if im.width == 0 || im.height == 0 {
                            continue;
                        }
                        maps.push((im.output_id, RenderedMap {
                            width: im.width,
                            height: (pixels.len() as u32) / (im.width * 4),
                            pixels,
                            output_type: String::new(),
                        }));
                    }
                    Ok(maps)
                })();
                (api.release_images)(imgs);
                let mut images = images_result?;
                if images.is_empty() {
                    return Err("引擎没有烘出任何输出贴图".into());
                }
                let mut final_maps = Vec::with_capacity(images.len());
                for (id, mut rm) in images.drain(..) {
                    // 匹配输出元数据拿到类型名；找不到匹配 ID 时按顺序兜底。
                    let found = out_meta.iter().find(|(oid, _)| *oid == id).or_else(|| out_meta.get(final_maps.len()));
                    if let Some((_, t)) = found {
                        rm.output_type = t.clone();
                    }
                    final_maps.push(rm);
                }
                Ok(RenderedMaterial { label, maps: final_maps })
            })();
            (api.release_result)(meta);
            result
        }
    }

    #[test]
    fn native_struct_sizes_match_csharp_layout() {
        assert_eq!(std::mem::size_of::<SBSFileMetadataNative>(), 16);
        assert_eq!(std::mem::size_of::<SBSMaterialMetadataNative>(), 64);
        assert_eq!(std::mem::size_of::<SBSOutputMetadataNative>(), 16);
        assert_eq!(std::mem::size_of::<SBSOutputImageNative>(), 24);
        assert_eq!(std::mem::size_of::<GetSBSOutputImagesResult>(), 32);
        assert_eq!(std::mem::offset_of!(SBSMaterialMetadataNative, package_url), 24);
        assert_eq!(std::mem::offset_of!(SBSOutputImageNative, data), 16);
        assert_eq!(std::mem::offset_of!(GetSBSOutputImagesResult, images), 8);
        assert_eq!(std::mem::offset_of!(GetSBSOutputImagesResult, inputs), 24);
    }
}

#[cfg(not(windows))]
mod engine {
    use super::*;
    pub fn render_native(_path: &Path, _edge: u32) -> Result<RenderedMaterial, String> {
        Err("当前平台未接入 Substance 引擎".into())
    }
}

// ============================================================================
//  贴图槽组装 & 材质球
// ============================================================================

fn to_texture(map: &RenderedMap, invert_y_or_lum: bool) -> serpent_model::Texture {
    let mut pixels = map.pixels.clone();
    if invert_y_or_lum {
        for p in pixels.chunks_exact_mut(4) {
            p[0] = 255 - p[0];
            p[1] = 255 - p[1];
            p[2] = 255 - p[2];
        }
    }
    serpent_model::Texture { width: map.width, height: map.height, pixels }
}

fn material_from_rendered(rendered: &RenderedMaterial) -> serpent_model::Material {
    let mut mat = serpent_model::Material {
        name: rendered.label.clone(),
        base_color: [1., 1., 1., 1.],
        metallic: 0.,
        roughness: 0.6,
        ..Default::default()
    };
    let mut fallback_first = None;
    for m in &rendered.maps {
        match classify_output(&m.output_type) {
            Some(Channel::Albedo) => {
                if mat.texture.is_none() {
                    mat.texture = Some(to_texture(m, false));
                }
            }
            Some(Channel::Normal) => {
                if mat.normal.is_none() {
                    mat.normal = Some(to_texture(m, false));
                }
            }
            Some(Channel::Roughness) => {
                if mat.roughness_texture.is_none() {
                    mat.roughness_texture = Some(to_texture(m, false));
                }
            }
            Some(Channel::Metallic) => {
                if mat.metallic_texture.is_none() {
                    mat.metallic_texture = Some(to_texture(m, false));
                }
            }
            Some(Channel::Occlusion) => {
                if mat.occlusion.is_none() {
                    mat.occlusion = Some(to_texture(m, false));
                }
            }
            Some(Channel::Emissive) => {
                if mat.emissive.is_none() {
                    mat.emissive = Some(to_texture(m, false));
                }
            }
            Some(Channel::Glossiness) => {
                if mat.roughness_texture.is_none() {
                    mat.roughness_texture = Some(to_texture(m, true));
                }
            }
            None => {
                if fallback_first.is_none() && !m.pixels.is_empty() {
                    fallback_first = Some(to_texture(m, false));
                }
            }
        }
    }
    if mat.texture.is_none() {
        mat.texture = fallback_first;
    }
    if mat.metallic_texture.is_some() {
        mat.metallic = 1.;
    }
    mat
}

fn sphere_from_rendered(rendered: &RenderedMaterial) -> serpent_model::Mesh {
    let mut mesh = crate::pbr_panel::sphere(96, 60);
    mesh.materials[0] = material_from_rendered(rendered);
    mesh.analyze();
    mesh.touch();
    mesh
}

fn sample_nearest(map: &RenderedMap, u: f32, v: f32) -> [f32; 3] {
    if map.width == 0 || map.height == 0 || map.pixels.len() < 4 {
        return [0.5, 0.5, 0.5];
    }
    let u = u - u.floor();
    let v = (v - v.floor()).clamp(0., 1.);
    let x = ((u * map.width as f32) as u32).min(map.width - 1);
    let y = ((v * map.height as f32) as u32).min(map.height - 1);
    let i = ((y * map.width + x) * 4) as usize;
    if i + 2 < map.pixels.len() {
        [map.pixels[i] as f32 / 255., map.pixels[i + 1] as f32 / 255., map.pixels[i + 2] as f32 / 255.]
    } else {
        [0.5, 0.5, 0.5]
    }
}

/// 用烘出的 PBR 贴图做一颗带法线/粗糙度/金属度光照的材质球，作为列表缩略图。
fn ball_thumbnail(rendered: &RenderedMaterial, size: u32) -> RgbaImage {
    let mat = material_from_rendered(rendered);
    let to_map = |t: &Option<serpent_model::Texture>| {
        t.as_ref().map(|t| RenderedMap { width: t.width, height: t.height, pixels: t.pixels.clone(), output_type: String::new() })
    };
    let albedo = to_map(&mat.texture);
    let normal = to_map(&mat.normal);
    let rough = to_map(&mat.roughness_texture);
    let metal = to_map(&mat.metallic_texture);
    let ao = to_map(&mat.occlusion);
    let emissive = to_map(&mat.emissive);

    let norm = |v: [f32; 3]| -> [f32; 3] {
        let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-6);
        [v[0] / l, v[1] / l, v[2] / l]
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let l1 = norm([-0.42, 0.52, 0.74]);
    let l2 = norm([0.62, -0.25, 0.55]);
    let h1 = norm([l1[0], l1[1], l1[2] + 1.]);

    image::RgbaImage::from_fn(size, size, |x, y| {
        let nx = (x as f32 + 0.5) / size as f32 * 2. - 1.;
        let ny = 1. - (y as f32 + 0.5) / size as f32 * 2.;
        let r2 = nx * nx + ny * ny;
        let alpha = ((1. - r2.sqrt()) * (size as f32 * 0.5) + 0.5).clamp(0., 1.);
        if alpha <= 0. {
            return image::Rgba([0, 0, 0, 0]);
        }
        let nz = (1. - r2).max(0.).sqrt();
        let n_geo = [nx, ny, nz];
        let u = 0.5 + nx.atan2(nz) / (2. * std::f32::consts::PI);
        let v = 0.5 - ny.asin() / std::f32::consts::PI;

        let mut n = n_geo;
        if let Some(nm) = &normal {
            let ns = sample_nearest(nm, u, v);
            let (tx, ty, tz) = (ns[0] * 2. - 1., ns[1] * 2. - 1., ns[2] * 2. - 1.);
            // 正交相机下近似球面切空间。
            let sin_t = (1. - ny * ny).max(1e-4).sqrt();
            let tu = [nz / sin_t, 0., -nx / sin_t];
            let tv = [nx * ny / sin_t, -(nx * nx + nz * nz) / sin_t, ny * nz / sin_t];
            let nn = norm([
                tu[0] * tx + tv[0] * (-ty) + n_geo[0] * tz,
                tu[1] * tx + tv[1] * (-ty) + n_geo[1] * tz,
                tu[2] * tx + tv[2] * (-ty) + n_geo[2] * tz,
            ]);
            n = nn;
        }

        let base = albedo.as_ref().map(|m| sample_nearest(m, u, v)).unwrap_or([0.75, 0.75, 0.75]);
        let roughness = rough.as_ref().map(|m| sample_nearest(m, u, v)[0]).unwrap_or(mat.roughness).clamp(0.05, 1.);
        let metallic = metal.as_ref().map(|m| sample_nearest(m, u, v)[0]).unwrap_or(mat.metallic).clamp(0., 1.);
        let occlusion = ao.as_ref().map(|m| sample_nearest(m, u, v)[0]).unwrap_or(1.).clamp(0., 1.);
        let emit = emissive.as_ref().map(|m| sample_nearest(m, u, v)).unwrap_or([0., 0., 0.]);

        let ndl1 = dot(n, l1).max(0.);
        let ndl2 = dot(n, l2).max(0.);
        let shininess = (2. / (roughness * roughness).max(0.004)).min(400.);
        let spec_term = dot(n, h1).max(0.).powf(shininess) * (1.0 - roughness * 0.7);

        // 环境光漫反射（上冷下暖的半球光）+ 程序化柔光箱环境反射（让金属材质不发黑）。
        let sky_mix = (n[1] * 0.5 + 0.5).clamp(0., 1.);
        let ambient_rgb = [
            0.34 + 0.38 * sky_mix,
            0.34 + 0.41 * sky_mix,
            0.36 + 0.48 * sky_mix,
        ];
        let v_dot_n = n[2].max(0.);
        // 反射向量 R = -V + 2*(V·N)*N（V = (0,0,1)）。
        let refl = [2. * v_dot_n * n[0], 2. * v_dot_n * n[1], 2. * v_dot_n * n[2] - 1.];
        let env = |dir: [f32; 3]| -> f32 {
            let sky = 0.22 + 0.55 * ((dir[1] + 0.35) * 1.4).clamp(0., 1.);
            let soft = |ld: [f32; 3]| dot(dir, norm(ld)).max(0.).powf((16. / (1. + roughness * 24.)) as i32 as f32);
            sky + 1.6 * soft([-0.45, 0.62, 0.64]) + 1.0 * soft([0.68, 0.32, 0.66])
        };
        let env_spec = env(refl);
        let fresnel = (1. - v_dot_n).powi(5);

        let linear_base = base.map(|c| c.powf(2.2));
        let diff_scale = (1. - metallic) * occlusion;
        let mut out = [0u8; 3];
        for ch in 0..3 {
            let f0 = 0.04 * (1. - metallic) + linear_base[ch] * metallic;
            let spec_color = f0 * (1. - fresnel) + fresnel;
            let diffuse = linear_base[ch] * (ambient_rgb[ch] * 1.35 * occlusion + 0.85 * ndl1 + 0.22 * ndl2) * diff_scale;
            let specular = spec_color * (env_spec * (1. - roughness * 0.62) * occlusion + spec_term * 1.2 * ndl1);
            let lin = diffuse + specular + emit[ch] * 1.5;
            // 轻量色调映射 + sRGB 编码，避免高光过曝发白。
            let mapped = lin / (1. + lin * 0.32);
            out[ch] = (mapped.max(0.).powf(1. / 2.2) * 255.).round().clamp(0., 255.) as u8;
        }
        image::Rgba([out[0], out[1], out[2], (alpha * 255.) as u8])
    })
}

// ============================================================================
//  渲染入口（Connecter CPU 引擎优先，sbsrender 兜底）
// ============================================================================

fn sbsrender_exe() -> Option<PathBuf> {
    let configured = std::env::var_os("CUBBY_SBSRENDER").map(PathBuf::from);
    if let Some(p) = configured.filter(|p| p.is_absolute() && p.is_file()) {
        return Some(p);
    }
    let base = PathBuf::from(std::env::var_os("ProgramFiles")?);
    [
        "Adobe/Adobe Substance 3D Automation Toolkit/sbsrender.exe",
        "Allegorithmic/Substance Automation Toolkit/sbsrender.exe",
        "Adobe/Adobe Substance 3D Designer/sbsrender.exe",
    ]
    .iter()
    .map(|p| base.join(p))
    .find(|p| p.is_file())
}

/// 从 sbsrender 临时输出目录里按文件名通道前缀组装材质（仅在装了 Designer/SAT 但没 Connecter 时用到）。
fn rendered_from_sbsrender_dir(dir: &Path) -> Option<RenderedMaterial> {
    let mut maps = Vec::new();
    for file in std::fs::read_dir(dir).ok()?.flatten() {
        let path = file.path();
        if !file.file_type().ok()?.is_file() {
            continue;
        }
        let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if ext != "png" {
            continue;
        }
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase().replace(['_', '-', ' '], "")).unwrap_or_default();
        let kind_name = if stem.contains("basecolor") || stem.contains("albedo") || stem.contains("diffuse") {
            "basecolor"
        } else if stem.contains("normal") {
            "normal"
        } else if stem.contains("roughness") {
            "roughness"
        } else if stem.contains("metallic") || stem.contains("metalness") {
            "metallic"
        } else if stem.contains("ambientocclusion") || stem == "ao" {
            "ambientocclusion"
        } else if stem.contains("emissive") {
            "emissive"
        } else {
            "basecolor"
        };
        if let Ok(img) = image::open(&path) {
            let rgba = img.to_rgba8();
            maps.push(RenderedMap {
                width: rgba.width(),
                height: rgba.height(),
                pixels: rgba.into_raw(),
                output_type: kind_name.to_string(),
            });
        }
    }
    if maps.is_empty() {
        return None;
    }
    Some(RenderedMaterial { label: "Substance".into(), maps })
}

fn render_with_sbsrender(path: &Path, cancel: &AtomicBool, edge: u32) -> Option<RenderedMaterial> {
    let exe = sbsrender_exe()?;
    let dir = tempfile::tempdir().ok()?;
    let mut child = quiet(&exe)
        .current_dir(dir.path())
        .stdout(Stdio::null())
        .args(["render", "--inputs"])
        .arg(path)
        .arg("--output-path")
        .arg(dir.path())
        .args([
            "--output-name",
            "{outputNodeName}",
            "--output-format",
            "png",
            "--set-value",
            &format!("$outputsize@{},{}", edge.clamp(64, 1024).ilog2(), edge.clamp(64, 1024).ilog2()),
        ])
        .spawn()
        .ok()?;
    if !wait(&mut child, Duration::from_secs(30), cancel) {
        return None;
    }
    rendered_from_sbsrender_dir(dir.path())
}

/// 小型内存缓存：列表滚动与重复点开预览时不重复启动引擎烘焙同一张材质。
fn cached_render(path: &Path, edge: u32) -> Option<std::sync::Arc<RenderedMaterial>> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<RenderedMaterial>>>> = OnceLock::new();
    let key = (|| {
        let meta = std::fs::metadata(path).ok()?;
        let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        Some(format!("{:?}:{mtime}:{edge}", path))
    })();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(k) = &key {
        if let Some(hit) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(k) {
            return Some(hit.clone());
        }
    }
    let rendered = engine::render_native(path, edge).ok().map(Arc::new)?;
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= 12 {
        map.clear();
    }
    if let Some(k) = key {
        map.insert(k, rendered.clone());
    }
    Some(rendered)
}

pub fn thumbnail(req: &crate::formats::Request) -> Option<DynamicImage> {
    if req.path.extension().map(|e| !e.to_string_lossy().eq_ignore_ascii_case("sbsar")).unwrap_or(true) {
        return None;
    }
    let edge = req.edge.clamp(192, 768);
    if let Some(rendered) = cached_render(req.path, 512) {
        return Some(DynamicImage::ImageRgba8(ball_thumbnail(&rendered, edge as u32)));
    }
    let cancel = AtomicBool::new(false);
    if let Some(rendered) = render_with_sbsrender(req.path, &cancel, 512) {
        let ball_size = edge.clamp(192, 512);
        return Some(DynamicImage::ImageRgba8(ball_thumbnail(&rendered, ball_size)));
    }
    None
}

pub fn load(path: &Path, cancel: &AtomicBool) -> Result<crate::preview::Loaded, String> {
    use crate::preview::Loaded;
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".into());
    }
    if let Some(rendered) = cached_render(path, 1024) {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消".into());
        }
        return Ok(Loaded::Model { mesh: sphere_from_rendered(&rendered) });
    }
    if let Some(rendered) = render_with_sbsrender(path, cancel, 1024) {
        return Ok(Loaded::Model { mesh: sphere_from_rendered(&rendered) });
    }
    Err("无法直接渲染该 .sbsar：未检测到可用的 Substance 引擎（Connecter 运行库或 Substance Designer），或材质图表本身无法烘焙".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn classify_and_workflow_follow_connecter_rules() {
        assert_eq!(super::classify_output("basecolor"), Some(super::Channel::Albedo));
        assert_eq!(super::classify_output("base_color"), Some(super::Channel::Albedo));
        assert_eq!(super::classify_output("ambient_occlusion"), Some(super::Channel::Occlusion));
        assert_eq!(super::workflow_type(&["basecolor".into(), "roughness".into()]), 1);
        assert_eq!(super::workflow_type(&["diffuse".into(), "specular".into()]), 2);
        assert_eq!(super::workflow_type(&["roughness".into()]), 0);
    }

    #[test]
    fn material_from_rendered_attaches_pbr_slots() {
        let map = |t: &str| super::RenderedMap {
            width: 8, height: 8, pixels: vec![128; 8 * 8 * 4], output_type: t.to_string(),
        };
        let r = super::RenderedMaterial {
            label: "demo".into(),
            maps: vec![map("basecolor"), map("normal"), map("roughness"), map("metallic"), map("ambient_occlusion")],
        };
        let mesh = super::sphere_from_rendered(&r);
        let m = &mesh.materials[0];
        assert!(m.texture.is_some() && m.normal.is_some() && m.roughness_texture.is_some()
            && m.metallic_texture.is_some() && m.occlusion.is_some());
        assert!(!mesh.texture_slots.is_empty());
        let ball = super::ball_thumbnail(&r, 64);
        assert_eq!(ball.get_pixel(0, 0)[3], 0);
        assert_eq!(ball.get_pixel(32, 32)[3], 255);
    }

    #[test]
    fn live_engine_renders_official_sbsar_samples() {
        let sample = std::path::Path::new(r"C:\ProgramData\Autodesk\ApplicationPlugins\SubstanceIn3dsMax2027\sbsars\acid_washed_concrete_floor.sbsar");
        if !sample.is_file() {
            return; // 测试机上没有 3ds Max 示例包时跳过。
        }
        let hi = super::engine::render_native(sample, 1024).expect("1024 预览烘焙应成功");
        assert!(hi.maps.iter().any(|m| m.width == 1024));
        let rendered = super::engine::render_native(sample, 256).expect("引擎应能实时渲染 .sbsar");
        assert!(!rendered.maps.is_empty(), "应该烘出输出贴图");
        let out_dir = std::env::temp_dir().join("cubby_sbsar_probe");
        std::fs::create_dir_all(&out_dir).unwrap();
        let mesh = super::sphere_from_rendered(&rendered);
        assert!(mesh.materials[0].texture.is_some(), "应有基础色贴图");
        let ball = super::ball_thumbnail(&rendered, 512);
        image::DynamicImage::ImageRgba8(ball).save(out_dir.join("ball.png")).unwrap();
        for extra in ["calacatta_marble.sbsar", "antique_bronze_darkened.sbsar", "carbon_fiber_vtwill_weave.sbsar"] {
            let p = sample.with_file_name(extra);
            if !p.is_file() {
                continue;
            }
            let r = super::engine::render_native(&p, 256).unwrap();
            assert!(!r.maps.is_empty(), "{extra} 应烘出贴图");
            let ball = super::ball_thumbnail(&r, 128);
            assert_eq!(ball.get_pixel(64, 64)[3], 255);
        }
    }
}
