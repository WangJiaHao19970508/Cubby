//! 模型预览的 GPU 光栅化：WebGPU（wgpu）。
//!
//! 为什么是 WebGPU 而不是 D3D11/OpenGL：
//!
//! * D3D 绑死 Windows，将来要出 Linux / macOS 版就得整套重写；
//! * OpenGL 在 Windows 上驱动支持一贯稀烂，而且 macOS 已经弃用。
//!
//! wgpu 一套代码，Windows 走 DX12 后端，macOS 换 Metal，Linux 换 Vulkan，
//! 只改 `Cargo.toml` 的 target 特性，本文件一行不用动。
//!
//! 着色与外观严格对齐 `serpent_model::render`（CPU 版）：
//!
//! * 背景/地面/网格/投影阴影在片元里按同一条射线求交公式算，色调映射也是
//!   Reinhard + 1/2.2，先渲染到 `Rgba8Unorm` 再回读，出来的字节和 CPU 版同一套；
//! * 环境光不重新发明：把 `Environment::background / irradiance / specular`
//!   在 CPU 上按等距圆柱采样烘焙成三张小图（粗糙度分 6 层），GPU 端只做双线性取样，
//!   等价于 CPU 每像素直接求值；
//! * 线框走独立的 LineList 通道（不依赖 `POLYGON_MODE_LINE`，WebGPU 没有这个），
//!   这样以后搬到 WebAssembly/浏览器也不用改。
//!
//! 设备创建失败（没有 DX12、虚拟机软适配器、被 RDP 禁用等）时返回 `None`，
//! 调用方回退到 CPU 渲染，功能不消失。

use std::sync::{Mutex, OnceLock};

use image::{RgbaImage};
use serpent_model::{Environment, Mesh, RenderOptions};

use wgpu::util::DeviceExt as _;

// ---------------------------------------------------------------- 着色器

/// 帧常量 + 背景/地面。CPU 版 `render_background` 的逐像素表达式。
const SHADER_BG: &str = r#"
struct Frame {
    eye: vec4<f32>,
    right: vec4<f32>,
    up: vec4<f32>,
    forward: vec4<f32>,
    screen: vec4<f32>,        // 宽, 高, tan(fov/2), 宽高比
    ground: vec4<f32>,        // 地面 y, 中心 x, 中心 z, 范围
    grid: vec4<f32>,          // 网格步长, 阴影半径, 线宽, 是否画地面
    misc: vec4<f32>,          // 曝光, 是否用环境光, 是否仅线框, 高光层数
    bg: vec4<f32>,
    ground_color: vec4<f32>,
    grid_color: vec4<f32>,
    tint: vec4<f32>,
    factors: vec4<f32>,
    display: vec4<f32>,
};

@group(0) @binding(0) var<uniform> frame: Frame;

// Shared homogeneous projection. Perspective division happens once, in the rasterizer.
fn project(p: vec3<f32>) -> vec4<f32> {
    let rel = p - frame.eye.xyz;
    let cz = dot(rel, frame.forward.xyz);
    return vec4<f32>(dot(rel, frame.right.xyz) / (frame.screen.z * frame.screen.w),
                     dot(rel, frame.up.xyz) / frame.screen.z, cz - frame.eye.w, cz);
}

fn tone(c: vec3<f32>, exposure: f32) -> vec4<f32> {
    let x = max(c * exposure, vec3<f32>(0.0));
    let m = x / (vec3<f32>(1.0) + x);
    return vec4<f32>(pow(m, vec3<f32>(1.0 / 2.2)), 1.0);
}

fn env_uv(d: vec3<f32>) -> vec2<f32> {
    let n = normalize(d);
    let u = 0.5 + atan2(n.x, -n.z) / (2.0 * 3.14159265359);
    let v = 0.5 - asin(clamp(n.y, -1.0, 1.0)) / 3.14159265359;
    return vec2<f32>(u, v);
}
"#;

const SHADER_BG_BODY: &str = r#"
@group(0) @binding(1) var env_bg_tex: texture_2d<f32>;
@group(0) @binding(2) var env_irr_tex: texture_2d<f32>;
@group(0) @binding(3) var env_spec_tex: texture_2d_array<f32>;
@group(0) @binding(4) var env_samp: sampler;

@vertex
fn vs_bg(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    // 一个盖住整个视口的大三角形，比两个三角形少一条对角接缝。
    var p = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    return vec4<f32>(p[vi], 0.0, 1.0);
}

@fragment
fn fs_bg(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let sx = (2.0 * frag.x / frame.screen.x - 1.0) * frame.screen.w * frame.screen.z;
    let sy = (1.0 - 2.0 * frag.y / frame.screen.y) * frame.screen.z;
    let dir = normalize(frame.forward.xyz + frame.right.xyz * sx + frame.up.xyz * sy);

    var color = frame.bg.xyz;
    if (frame.misc.y > 0.5 && frame.bg.w > 0.5) {
        color = tone(textureSampleLevel(env_bg_tex, env_samp, env_uv(dir), 0.0).rgb, frame.misc.x).rgb;
    }

    // Estimate the grid footprint before branching to keep derivatives uniform.
    let dy = select(dir.y, 1e-5, abs(dir.y)<1e-5);
    let g = (frame.eye.xz + dir.xz * ((frame.ground.x - frame.eye.y) / dy) - frame.ground.yz) / frame.grid.x;
    let footprint = max(fwidth(g), vec2<f32>(1e-5));
    if (frame.grid.w > 0.5 && abs(dir.y) > 1e-5) {
        let t = (frame.ground.x - frame.eye.y) / dir.y;
        if (t > 0.0) {
            let hit = frame.eye.xyz + dir * t;
            let dx = hit.x - frame.ground.y;
            let dz = hit.z - frame.ground.z;
            if (abs(dx) <= frame.ground.w && abs(dz) <= frame.ground.w) {
                let edge = clamp(max(abs(dx), abs(dz)) / frame.ground.w, 0.0, 1.0);
                let fade = (1.0 - edge) * (1.0 - edge);
                let stroke = abs(g - round(g)) / footprint;
                let line = 1. - smoothstep(0.1, 0.9, min(stroke.x, stroke.y));
                let visibility = 1. - smoothstep(0.12, 0.5, max(footprint.x, footprint.y));
                var ground = mix(frame.ground_color.rgb, frame.grid_color.rgb, line * visibility);
                let dist = sqrt(dx * dx + dz * dz);
                if (dist < frame.grid.y) {
                    let k = clamp(dist / frame.grid.y, 0.0, 1.0);
                    let shadow = (1.0 - k) * (1.0 - k) * 0.85;
                    ground = ground * (1.0 - shadow);
                }
                color = mix(color, ground, fade);
            }
        }
    }

    return vec4<f32>(color, 1.0);
}
"#;

/// 实体面：PBR 近似，逐项对齐 `shade()`。
const SHADER_MESH_BODY: &str = r#"
struct Obj {
    base: vec4<f32>,      // rgb + metallic
    params: vec4<f32>,    // roughness, 各贴图是否存在, 遮蔽
    color: vec4<f32>,     // 线框/辅助色
};

@group(1) @binding(0) var<uniform> obj: Obj;
@group(1) @binding(1) var albedo_tex: texture_2d<f32>;
@group(1) @binding(2) var albedo_samp: sampler;
@group(1) @binding(3) var normal_tex: texture_2d<f32>;
@group(1) @binding(4) var roughness_tex: texture_2d<f32>;
@group(1) @binding(5) var metallic_tex: texture_2d<f32>;
@group(1) @binding(6) var occlusion_tex: texture_2d<f32>;
@group(1) @binding(7) var emissive_tex: texture_2d<f32>;

@group(0) @binding(1) var env_bg_tex: texture_2d<f32>;
@group(0) @binding(2) var env_irr_tex: texture_2d<f32>;
@group(0) @binding(3) var env_spec_tex: texture_2d_array<f32>;
@group(0) @binding(4) var env_samp: sampler;

struct VIn {
    @location(0) pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) tangent: vec4<f32>,
};

struct VOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) normal: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) view: vec3<f32>,
    @location(3) tangent: vec4<f32>,
};

@vertex
fn vs_mesh(v: VIn) -> VOut {
    var out: VOut;
    out.clip = project(v.pos);
    out.normal = v.normal;
    out.uv = v.uv;
    out.view = normalize(-(v.pos - frame.eye.xyz));
    out.tangent = v.tangent;
    return out;
}

fn sample_spec(dir: vec3<f32>, roughness: f32) -> vec3<f32> {
    let layers = i32(frame.misc.w);
    let lod = clamp(roughness, 0., 1.) * f32(layers - 1);
    let idx = i32(lod);
    let a = textureSampleLevel(env_spec_tex, env_samp, env_uv(dir), idx, 0.0).rgb;
    let b = textureSampleLevel(env_spec_tex, env_samp, env_uv(dir), min(idx+1,layers-1), 0.0).rgb;
    return mix(a,b,fract(lod));
}

@fragment
fn fs_mesh(i: VOut) -> @location(0) vec4<f32> {
    let solid = frame.display.y > 0.5;
    let channel = i32(frame.display.x);
    var base = select(obj.base.rgb, frame.tint.rgb, frame.tint.w > 0.5);
    let albedo = textureSample(albedo_tex, albedo_samp, i.uv).rgb;
    if (u32(obj.params.y) % 2u == 1u) {
        base *= albedo;
    }
    var metallic = select(obj.base.a, frame.factors.x, frame.factors.x >= 0.);
    var rough = select(obj.params.x, frame.factors.y, frame.factors.y >= 0.);
    if (obj.params.z > 0.5) {
        metallic = textureSample(metallic_tex, albedo_samp, i.uv).r * select(1., metallic, frame.factors.x >= 0.);
    }
    if (obj.params.w > 0.5) {
        rough = textureSample(roughness_tex, albedo_samp, i.uv).r * select(1., rough, frame.factors.y >= 0.);
    }
    var ao = select(1., mix(1., textureSample(occlusion_tex, albedo_samp, i.uv).r, frame.factors.w), obj.color.r > 0.5);
    var emission = select(vec3<f32>(0.), textureSample(emissive_tex, albedo_samp, i.uv).rgb * frame.display.z, obj.color.g > 0.5);
    if (solid) {
        base = vec3<f32>(0.60, 0.62, 0.65);
        metallic = 0.; rough = 0.85; ao = 1.; emission = vec3<f32>(0.);
    }

    var n = normalize(i.normal);
    let v = normalize(i.view);
    // 不开启背面剔除，因此必须先把几何法线翻向观察者，再套切线空间法线。
    if (channel != 2 && dot(n, v) < 0.0) { n = -n; }
    // params.y 的低位是基础颜色、高位才是法线；不要误用奇偶位判断法线。
    let has_normal = floor(obj.params.y / 2.0) > 0.5;
    var local_normal = vec3<f32>(0., 0., 1.);
    if (has_normal && !solid) {
        let sampled = textureSample(normal_tex, albedo_samp, i.uv).rgb * 2.0 - 1.0;
        // Unused w lanes carry normal-map convention and two-channel decoding.
        let z = select(sampled.z, sqrt(max(0., 1. - dot(sampled.xy, sampled.xy))), frame.up.w > 0.5);
        let scaled = vec3<f32>(sampled.x * frame.factors.z, sampled.y * frame.right.w * frame.factors.z, z);
        if (dot(scaled, scaled) > 1e-6) { local_normal = normalize(scaled); }
        let axis = i.tangent.xyz - n * dot(n, i.tangent.xyz);
        if (dot(axis, axis) > 1e-8 && abs(i.tangent.w) > 0.0001) {
            let tangent = normalize(axis);
            let bitangent = cross(n, tangent) * sign(i.tangent.w);
            n = tangent * local_normal.x + bitangent * local_normal.y + n * local_normal.z;
        }
    }

    switch channel {
        case 1: { return vec4<f32>(base, 1.); }
        case 2: { return vec4<f32>(n * 0.5 + 0.5, 1.); }
        case 3: { return vec4<f32>(vec3<f32>(rough), 1.); }
        case 4: { return vec4<f32>(vec3<f32>(metallic), 1.); }
        case 5: { return vec4<f32>(vec3<f32>(ao), 1.); }
        case 6: { return vec4<f32>(emission, 1.); }
        case 7: { return vec4<f32>(fract(i.uv), 0., 1.); }
        case 8: { return vec4<f32>(local_normal * 0.5 + 0.5, 1.); }
        default: {}
    }
    if (frame.display.w > 0.5) { return vec4<f32>(base + emission, 1.); }
    // Only colour maps use the display transfer curve. Factors and data maps are linear.
    if (!solid && u32(obj.params.y) % 2u == 1u) {
        let tint = select(obj.base.rgb, frame.tint.rgb, frame.tint.w > 0.5);
        base = tint * pow(albedo,vec3<f32>(2.2));
    }
    let ndv = clamp(dot(n, v), 0.0, 1.0);
    let fresnel = 0.04 + 0.96 * pow(1.0 - ndv, 5.0);
    let spec_tint = mix(vec3<f32>(0.04), base, vec3<f32>(metallic));
    let kd = 1.0 - metallic;

    var color = vec3<f32>(0.0);
    if (frame.misc.y > 0.5) {
        let irr = textureSampleLevel(env_irr_tex, env_samp, env_uv(n), 0.0).rgb;
        let spec = sample_spec(reflect(-v, n), rough);
        let grazing = pow(1.0 - ndv, 5.0) * (1.0 - rough) * (1.0 - rough);
        let f = mix(spec_tint, vec3<f32>(1.), grazing);
        let diffuse = irr * base * kd * (vec3<f32>(1.) - f);
        color = (diffuse + spec * f * (1. - 0.72 * rough * rough)) * ao;
    } else {
        // 没有环境光时的三点光，常数与 CPU 版逐字一致。
        let key = normalize(vec3<f32>(0.4, 0.72, 0.55));
        let fill = normalize(vec3<f32>(-0.6, 0.2, 0.35));
        let lum = 0.18 + 0.75 * max(dot(n, key), 0.0) + 0.25 * max(dot(n, fill), 0.0);
        color = color + base * kd * lum * ao;
        let h = normalize(key + v);
        let spec = pow(max(dot(n, h), 0.0), pow(2.0 / max(rough, 0.05), 2.0));
        color = color + spec_tint * spec * fresnel * 2.0;
    }

    return tone(color + emission * max(ao, 0.35), frame.misc.x);
}
"#;

/// 线框：同一套投影，`LineList` 拓扑。
const SHADER_LINE_BODY: &str = r#"
struct Obj {
    base: vec4<f32>,
    params: vec4<f32>,
    color: vec4<f32>,
};

@group(1) @binding(0) var<uniform> obj: Obj;
@group(1) @binding(1) var albedo_tex: texture_2d<f32>;
@group(1) @binding(2) var albedo_samp: sampler;

@group(0) @binding(1) var env_bg_tex: texture_2d<f32>;
@group(0) @binding(2) var env_irr_tex: texture_2d<f32>;
@group(0) @binding(3) var env_spec_tex: texture_2d_array<f32>;
@group(0) @binding(4) var env_samp: sampler;

@vertex
fn vs_line(@location(0) pos: vec3<f32>) -> @builtin(position) vec4<f32> {
    var clip = project(pos);
    clip.z -= 0.000003 * clip.w;
    return clip;
}

@fragment
fn fs_line() -> @location(0) vec4<f32> {
    return vec4<f32>(select(vec3<f32>(0.11, 0.12, 0.14), vec3<f32>(0.78, 0.80, 0.84), frame.misc.z > 0.5), 1.0);
}
"#;

// ---------------------------------------------------------------- 常量

/// 每帧常量，布局与 WGSL 的 `Frame` 一一对应（14 个 vec4）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FrameUniform {
    eye: [f32; 4],
    right: [f32; 4],
    up: [f32; 4],
    forward: [f32; 4],
    screen: [f32; 4],
    ground: [f32; 4],
    grid: [f32; 4],
    misc: [f32; 4],
    bg: [f32; 4],
    ground_color: [f32; 4],
    grid_color: [f32; 4],
    tint: [f32; 4],
    factors: [f32; 4],
    display: [f32; 4],
}

/// 每个绘制对象（材质/线）的常量。
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ObjUniform {
    base: [f32; 4],
    params: [f32; 4],
    color: [f32; 4],
}

const FRAME_BYTES: usize = std::mem::size_of::<FrameUniform>();

const COLOR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
/// 环境贴图走半浮点：能表达 HDR 亮度，又是 WebGPU 保证可过滤的格式。
const ENV_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

const SPEC_LAYERS: u32 = 6;
const ENV_BG_SIZE: (u32, u32) = (192, 96);
const ENV_IRR_SIZE: (u32, u32) = (64, 32);
const ENV_SPEC_SIZE: (u32, u32) = (192, 96);

/// CPU 版的地面、网格、阴影常数。
const GROUND_COLOR: [f32; 3] = [0.16, 0.17, 0.19];
const GRID_COLOR: [f32; 3] = [0.36, 0.39, 0.43];

// ---------------------------------------------------------------- GPU 状态

static GPU: OnceLock<Mutex<Option<Gpu>>> = OnceLock::new();

/// GPU 渲染一帧；设备不可用时返回 `None`，由调用方回退 CPU。
pub fn render(mesh: &Mesh, opts: &RenderOptions) -> Option<RgbaImage> {
    let mutex = GPU.get_or_init(|| Mutex::new(Gpu::new()));
    let mut guard = mutex.lock().ok()?;
    let gpu = guard.as_mut()?;
    gpu.draw(mesh, opts)
}

/// 当前图形后端描述，给界面显示用（"WebGPU · NVIDIA ..."）；
/// 给设置页「关于」显示图形后端用，接线前保留。
#[allow(dead_code)]
pub fn status() -> String {
    let mutex = GPU.get_or_init(|| Mutex::new(Gpu::new()));
    let guard = match mutex.lock() {
        Ok(guard) => guard,
        Err(_) => return "GPU 线程不可用".into(),
    };
    match guard.as_ref() {
        Some(gpu) => format!("WebGPU · {}", gpu.adapter_name),
        None => "GPU 不可用，回退 CPU".into(),
    }
}

struct Target {
    width: u32,
    height: u32,
    color: wgpu::Texture,
    color_view: wgpu::TextureView,
    depth_view: wgpu::TextureView,
    readback: wgpu::Buffer,
    padded_row: u32,
}

struct Batch {
    indices: wgpu::Buffer,
    count: u32,
    group: wgpu::BindGroup,
    /// wgpu buffer 句柄显式保活，删除需实机验证。
    #[allow(dead_code)]
    uniforms: wgpu::Buffer,
}

struct MeshCache {
    id: u64,
    vertices: wgpu::Buffer,
    batches: Vec<Batch>,
    /// 线框索引（LineList，每个三角形 6 个下标）。
    edges: Option<(wgpu::Buffer, u32)>,
    line_group: wgpu::BindGroup,
    /// wgpu buffer 句柄显式保活，删除需实机验证。
    #[allow(dead_code)]
    line_uniforms: wgpu::Buffer,
}

struct Gpu {
    /// 给设置页「关于」显示图形后端用，接线前保留。
    #[allow(dead_code)]
    adapter_name: String,
    device: wgpu::Device,
    queue: wgpu::Queue,

    frame_layout: wgpu::BindGroupLayout,
    obj_layout: wgpu::BindGroupLayout,
    frame_uniforms: wgpu::Buffer,

    bg_pipeline: wgpu::RenderPipeline,
    mesh_pipeline: wgpu::RenderPipeline,
    line_pipeline: wgpu::RenderPipeline,

    albedo_sampler: wgpu::Sampler,
    env_sampler: wgpu::Sampler,
    white_view: wgpu::TextureView,
    /// 空环境时给 D2Array 槽位用的占位视图（1×1×1）。
    dummy_array_view: wgpu::TextureView,

    // 环境光三件套；换环境时重建，帧绑定组跟着换。
    env_group: wgpu::BindGroup,
    env_key: Option<usize>,
    env_spec_layers: u32,

    target: Option<Target>,
    mesh: Option<MeshCache>,
}

impl Gpu {
    fn new() -> Option<Self> {
        let mut instance_desc = wgpu::InstanceDescriptor::new_without_display_handle();
        instance_desc.backends = wgpu::Backends::from_env().unwrap_or(wgpu::Backends::all());
        let instance = wgpu::Instance::new(instance_desc);

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            ..Default::default()
        }))
        .ok()?;

        let info = adapter.get_info();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("cubby-model"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            ..Default::default()
        }))
        .ok()?;

        let albedo_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("cubby-albedo"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let env_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("cubby-env"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        // 帧绑定组：0 常量，1 背景，2 辐照度，3 粗糙度分层的镜面，4 采样器。
        let frame_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cubby-frame"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                texture_entry(1, wgpu::TextureViewDimension::D2),
                texture_entry(2, wgpu::TextureViewDimension::D2),
                texture_entry(3, wgpu::TextureViewDimension::D2Array),
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let obj_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cubby-material"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                texture_entry(1, wgpu::TextureViewDimension::D2),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                texture_entry(3, wgpu::TextureViewDimension::D2),
                texture_entry(4, wgpu::TextureViewDimension::D2),
                texture_entry(5, wgpu::TextureViewDimension::D2),
                texture_entry(6, wgpu::TextureViewDimension::D2),
                texture_entry(7, wgpu::TextureViewDimension::D2),
            ],
        });

        let frame_uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cubby-frame-uniforms"),
            size: FRAME_BYTES as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let white_view = make_white_texture(&device, &queue);
        let dummy_array_view = make_dummy_array(&device);

        let empty_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cubby-env-empty"),
            layout: &frame_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: frame_uniforms.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&white_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&white_view) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&dummy_array_view) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(&env_sampler) },
            ],
        });

        let shader = |label: &str, src: String| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            })
        };
        let bg_module = shader("cubby-bg", [SHADER_BG, SHADER_BG_BODY].concat());
        let mesh_module = shader("cubby-mesh", [SHADER_BG, SHADER_MESH_BODY].concat());
        let line_module = shader("cubby-line", [SHADER_BG, SHADER_LINE_BODY].concat());

        let bg_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cubby-bg-layout"),
            bind_group_layouts: &[Some(&frame_layout)],
            immediate_size: 0,
        });
        let model_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cubby-model-layout"),
            bind_group_layouts: &[Some(&frame_layout), Some(&obj_layout)],
            immediate_size: 0,
        });

        let vertex_layout = wgpu::VertexBufferLayout {
            array_stride: 48,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &[
                wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x3, offset: 0, shader_location: 0 },
                wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x3, offset: 12, shader_location: 1 },
                wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x2, offset: 24, shader_location: 2 },
                wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x4, offset: 32, shader_location: 3 },
            ],
        };

        let bg_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cubby-bg-pipeline"),
            layout: Some(&bg_layout),
            vertex: wgpu::VertexState {
                module: &bg_module,
                entry_point: Some("vs_bg"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            // 全屏背景铺满整个目标，和带深度的 pass 共用同一 attachment 时
            // 格式必须一致；这里不写深度、恒通过，等价于"先涂满底色"。
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &bg_module,
                entry_point: Some("fs_bg"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: COLOR_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let mesh_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cubby-mesh-pipeline"),
            layout: Some(&model_layout),
            vertex: wgpu::VertexState {
                module: &mesh_module,
                entry_point: Some("vs_mesh"),
                compilation_options: Default::default(),
                buffers: &[Some(vertex_layout.clone())],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                // Polygon offset keeps edges continuous on faces angled away from the camera.
                bias: wgpu::DepthBiasState { constant: 1, slope_scale: 0.75, clamp: 0. },
                ..depth_state()
            }),
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &mesh_module,
                entry_point: Some("fs_mesh"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: COLOR_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let line_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cubby-line-pipeline"),
            layout: Some(&model_layout),
            vertex: wgpu::VertexState {
                module: &line_module,
                entry_point: Some("vs_line"),
                compilation_options: Default::default(),
                buffers: &[Some(vertex_layout)],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::LineList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: Some(depth_state()),
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &line_module,
                entry_point: Some("fs_line"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: COLOR_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        Some(Self {
            adapter_name: format!("{} ({})", info.name, backend_name(info.backend)),
            device,
            queue,
            frame_layout,
            obj_layout,
            frame_uniforms,
            bg_pipeline,
            mesh_pipeline,
            line_pipeline,
            albedo_sampler,
            env_sampler,
            white_view,
            dummy_array_view,
            env_group: empty_group,
            env_key: None,
            env_spec_layers: SPEC_LAYERS,
            target: None,
            mesh: None,
        })
    }

    fn draw(&mut self, mesh: &Mesh, opts: &RenderOptions) -> Option<RgbaImage> {
        let width = opts.width.max(1);
        let height = opts.height.max(1);
        self.ensure_target(width, height);

        let basis = opts.camera.basis();
        let aspect = width as f32 / height as f32;
        let tan_half = (opts.camera.fov * 0.5).tan().max(1e-4);
        let bounds = mesh.bounds();
        let center = bounds.center();
        let size = bounds.size();
        let extent = (size[0].max(size[2]) * 1.8).max(size[1]).max(1e-3);
        let step = nice_step(extent / 8.0);
        let shadow_radius = (size[0].max(size[2]) * 0.55).max(1e-3);

        self.ensure_env(opts.environment);

        let t = opts.tuning;
        let tint = t.base_color.unwrap_or([0.; 3]);
        let frame = FrameUniform {
            tint: [tint[0], tint[1], tint[2], f32::from(t.base_color.is_some())],
            factors: [t.metallic.unwrap_or(-1.), t.roughness.unwrap_or(-1.), t.normal_strength.unwrap_or(1.), t.ao_strength.unwrap_or(1.)],
            display: [opts.mode.channel() as f32, f32::from(opts.mode.shaded()), t.emission_strength.unwrap_or(1.), f32::from(t.unlit)],
            eye: [basis.eye[0], basis.eye[1], basis.eye[2], (opts.camera.distance * 0.005).max(1e-6)],
            right: [basis.right[0], basis.right[1], basis.right[2], if t.flip_normal_green { -1. } else { 1. }],
            up: [basis.up[0], basis.up[1], basis.up[2], f32::from(t.reconstruct_normal_z)],
            forward: [basis.forward[0], basis.forward[1], basis.forward[2], 0.0],
            screen: [width as f32, height as f32, tan_half, aspect],
            ground: [bounds.min[1], center[0], center[2], extent],
            grid: [step, shadow_radius, (2.0 / width as f32).max(0.004), if opts.ground { 1.0 } else { 0.0 }],
            misc: [
                opts.exposure,
                if opts.environment.is_some() { 1.0 } else { 0.0 },
                if opts.mode.only_wireframe() { 1.0 } else { 0.0 },
                self.env_spec_layers as f32,
            ],
            bg: [
                opts.background[0] as f32 / 255.0,
                opts.background[1] as f32 / 255.0,
                opts.background[2] as f32 / 255.0,
                // w = 是否把环境贴图当背景画（关掉时环境只参与光照）。
                if opts.env_background { 1.0 } else { 0.0 },
            ],
            ground_color: [GROUND_COLOR[0], GROUND_COLOR[1], GROUND_COLOR[2], 1.0],
            grid_color: [GRID_COLOR[0], GRID_COLOR[1], GRID_COLOR[2], 1.0],
        };
        self.queue.write_buffer(&self.frame_uniforms, 0, bytemuck(&frame));

        self.ensure_mesh(mesh, opts);

        let target = self.target.as_ref()?;
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("cubby-model"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("cubby-model-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.color_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &target.depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            pass.set_pipeline(&self.bg_pipeline);
            pass.set_bind_group(0, &self.env_group, &[]);
            pass.draw(0..3, 0..1);

            if let Some(cache) = &self.mesh {
                if !opts.mode.only_wireframe() {
                    pass.set_pipeline(&self.mesh_pipeline);
                    pass.set_bind_group(0, &self.env_group, &[]);
                    pass.set_vertex_buffer(0, cache.vertices.slice(..));
                    for batch in &cache.batches {
                        pass.set_bind_group(1, &batch.group, &[]);
                        pass.set_index_buffer(batch.indices.slice(..), wgpu::IndexFormat::Uint32);
                        pass.draw_indexed(0..batch.count, 0, 0..1);
                    }
                }
                if opts.mode.wireframe() {
                    if let Some((edges, count)) = &cache.edges {
                        pass.set_pipeline(&self.line_pipeline);
                        pass.set_bind_group(0, &self.env_group, &[]);
                        pass.set_bind_group(1, &cache.line_group, &[]);
                        pass.set_vertex_buffer(0, cache.vertices.slice(..));
                        pass.set_index_buffer(edges.slice(..), wgpu::IndexFormat::Uint32);
                        pass.draw_indexed(0..*count, 0, 0..1);
                    }
                }
            }
        }

        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target.color,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &target.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target.padded_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
        self.queue.submit(Some(encoder.finish()));

        let slice = target.readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = self.device.poll(wgpu::PollType::Wait { submission_index: None, timeout: None });
        let mapped = slice.get_mapped_range().ok()?;
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for row in mapped.chunks_exact(target.padded_row as usize).take(height as usize) {
            pixels.extend_from_slice(&row[..(width as usize * 4)]);
        }
        drop(mapped);
        target.readback.unmap();

        for alpha in pixels.iter_mut().skip(3).step_by(4) {
            *alpha = 255;
        }
        RgbaImage::from_raw(width, height, pixels)
    }

    // ------------------------------------------------------------ 资源缓存

    fn ensure_target(&mut self, width: u32, height: u32) {
        if let Some(target) = &self.target {
            if target.width == width && target.height == height {
                return;
            }
        }
        let color = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cubby-model-color"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: COLOR_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&wgpu::TextureViewDescriptor::default());
        let depth = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cubby-model-depth"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let depth_view = depth.create_view(&wgpu::TextureViewDescriptor::default());
        let padded_row = ((width * 4 + 255) / 256) * 256;
        let readback = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cubby-model-readback"),
            size: (padded_row * height) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.target = Some(Target { width, height, color, color_view, depth_view, readback, padded_row });
    }

    fn ensure_env(&mut self, env: Option<&Environment>) {
        let key = env.map(Environment::id);
        if self.env_key == key {
            return;
        }
        self.env_key = key;
        let Some(env) = env else {
            self.env_spec_layers = SPEC_LAYERS;
            self.env_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("cubby-env-none"),
                layout: &self.frame_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: self.frame_uniforms.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&self.white_view) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&self.white_view) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&self.dummy_array_view) },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(&self.env_sampler) },
                ],
            });
            return;
        };

        let bg = self.make_env_texture(ENV_BG_SIZE, |dir| env.background(dir));
        let irr = self.make_env_texture(ENV_IRR_SIZE, |dir| env.irradiance(dir));
        let spec = self.make_env_array(ENV_SPEC_SIZE, SPEC_LAYERS, |dir, layer| {
            let roughness = layer as f32 / (SPEC_LAYERS - 1) as f32;
            env.specular(dir, roughness)
        });
        self.env_spec_layers = SPEC_LAYERS;
        self.env_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cubby-env"),
            layout: &self.frame_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: self.frame_uniforms.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&bg) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&irr) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&spec) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(&self.env_sampler) },
            ],
        });
    }

    fn make_env_texture(&self, size: (u32, u32), sample: impl Fn([f32; 3]) -> [f32; 3]) -> wgpu::TextureView {
        let mut data = Vec::with_capacity((size.0 * size.1 * 8) as usize);
        for y in 0..size.1 {
            for x in 0..size.0 {
                let dir = equirect_dir(x, y, size);
                let rgb = sample(dir);
                for c in 0..3 {
                    data.extend_from_slice(&f16(rgb[c]).to_le_bytes());
                }
                data.extend_from_slice(&f16(1.0).to_le_bytes());
            }
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cubby-env"),
            size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: ENV_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size.0 * 8),
                rows_per_image: Some(size.1),
            },
            wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        );
        texture.create_view(&wgpu::TextureViewDescriptor::default())
    }

    fn make_env_array(
        &self,
        size: (u32, u32),
        layers: u32,
        sample: impl Fn([f32; 3], u32) -> [f32; 3],
    ) -> wgpu::TextureView {
        let mut data = Vec::with_capacity((size.0 * size.1 * layers * 8) as usize);
        for layer in 0..layers {
            for y in 0..size.1 {
                for x in 0..size.0 {
                    let dir = equirect_dir(x, y, size);
                    let rgb = sample(dir, layer);
                    for c in 0..3 {
                        data.extend_from_slice(&f16(rgb[c]).to_le_bytes());
                    }
                    data.extend_from_slice(&f16(1.0).to_le_bytes());
                }
            }
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cubby-env-spec"),
            size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: layers },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: ENV_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size.0 * 8),
                rows_per_image: Some(size.1),
            },
            wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: layers },
        );
        texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("cubby-env-spec-view"),
            format: None,
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            usage: None,
            aspect: wgpu::TextureAspect::All,
            base_mip_level: 0,
            mip_level_count: None,
            base_array_layer: 0,
            array_layer_count: Some(layers),
        })
    }

    fn ensure_mesh(&mut self, mesh: &Mesh, opts: &RenderOptions) {
        let need_edges = opts.mode.wireframe();
        let reusable = self
            .mesh
            .as_ref()
            .map(|cache| cache.id == mesh.id && (cache.edges.is_some() || !need_edges))
            .unwrap_or(false);
        if reusable {
            return;
        }
        let Some(cache) = build_mesh(self, mesh, need_edges, opts) else {
            self.mesh = None;
            return;
        };
        self.mesh = Some(cache);
    }
}

// ---------------------------------------------------------------- 网格上传

fn build_mesh(gpu: &Gpu, mesh: &Mesh, need_edges: bool, opts: &RenderOptions) -> Option<MeshCache> {
    if mesh.positions.is_empty() || mesh.triangles.is_empty() {
        return None;
    }
    let mut normals = mesh.normals.clone();
    if normals.len() != mesh.positions.len() || normals.is_empty() {
        // 没有法线就按面法线累加，等价于 CPU 版 `ensure_normals`。
        normals = vec![[0.0f32; 3]; mesh.positions.len()];
        for tri in &mesh.triangles {
            let a = mesh.positions.get(tri[0] as usize)?;
            let b = mesh.positions.get(tri[1] as usize)?;
            let c = mesh.positions.get(tri[2] as usize)?;
            let n = face_normal(a, b, c);
            for i in tri {
                if let Some(slot) = normals.get_mut(*i as usize) {
                    slot[0] += n[0];
                    slot[1] += n[1];
                    slot[2] += n[2];
                }
            }
        }
        for n in &mut normals {
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            if len > 1e-6 {
                n[0] /= len;
                n[1] /= len;
                n[2] /= len;
            }
        }
    }
    let has_uvs = mesh.has_uvs();

    let mut vertices = Vec::with_capacity(mesh.positions.len() * 12);
    let mut tangents = vec![[0.0f32; 4]; mesh.positions.len()];
    for tri in &mesh.triangles {
        let (ia, ib, ic) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
        let (Some(a), Some(b), Some(c)) = (mesh.positions.get(ia), mesh.positions.get(ib), mesh.positions.get(ic)) else { continue };
        let (ua, ub, uc) = (mesh.uvs.get(ia).copied().unwrap_or([0.0; 2]), mesh.uvs.get(ib).copied().unwrap_or([0.0; 2]), mesh.uvs.get(ic).copied().unwrap_or([0.0; 2]));
        let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
        let (du, dv) = ([ub[0] - ua[0], ub[1] - ua[1]], [uc[0] - ua[0], uc[1] - ua[1]]);
        let det = du[0] * dv[1] - du[1] * dv[0];
        if det.abs() < 1e-9 { continue; }
        let face = face_normal(a, b, c);
        for id in [ia, ib, ic] {
            let n = normals[id];
            let orientation = n[0]*face[0] + n[1]*face[1] + n[2]*face[2];
            tangents[id][3] += (det * orientation).signum();
        }
        for k in 0..3 { let t = (e1[k] * dv[1] - e2[k] * du[1]) / det; tangents[ia][k] += t; tangents[ib][k] += t; tangents[ic][k] += t; }
    }
    for (i, p) in mesh.positions.iter().enumerate() {
        vertices.push(p[0]);
        vertices.push(p[1]);
        vertices.push(p[2]);
        let n = normals.get(i).copied().unwrap_or([0.0, 1.0, 0.0]);
        vertices.push(n[0]);
        vertices.push(n[1]);
        vertices.push(n[2]);
        let uv = if has_uvs { mesh.uvs[i] } else { [0.0, 0.0] };
        vertices.push(uv[0]);
        vertices.push(uv[1]);
        let mut t = tangents[i];
        let d = n[0] * t[0] + n[1] * t[1] + n[2] * t[2];
        let v = [t[0] - n[0] * d, t[1] - n[1] * d, t[2] - n[2] * d];
        let length = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        if length > 1e-6 { t[0] = v[0] / length; t[1] = v[1] / length; t[2] = v[2] / length; }
        else { t = [0.; 4]; }
        if length > 1e-6 { t[3] = if t[3] < 0. { -1. } else { 1. }; }
        vertices.extend_from_slice(&t);
    }
    let vertex_buffer = gpu.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("cubby-vertices"),
        contents: bytemuck_slice(&vertices),
        usage: wgpu::BufferUsages::VERTEX,
    });

    // 按材质分桶：同一个材质一次画完，省掉逐三角形切换绑定组。
    let material_count = mesh.materials.len();
    let mut buckets: Vec<Vec<u32>> = vec![Vec::new(); material_count + 1];
    for (triangle, tri) in mesh.triangles.iter().enumerate() {
        let slot = mesh
            .tri_material
            .get(triangle)
            .copied()
            .filter(|m| (*m as usize) < material_count)
            .map(|m| m as usize)
            .unwrap_or(material_count);
        let list = &mut buckets[slot];
        list.extend_from_slice(tri);
    }

    let mut batches = Vec::new();
    for (slot, indices) in buckets.into_iter().enumerate() {
        if indices.is_empty() {
            continue;
        }
        let index_buffer = gpu.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cubby-indices"),
            contents: bytemuck_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        let material = mesh.materials.get(slot);
        let mut obj = obj_uniform(material);
        // 六个通道一一对应绑定；缺失通道使用白色占位，不允许把后面的贴图挤到前面的槽位。
        let valid = |texture: &Option<serpent_model::Texture>| texture.as_ref().is_some_and(|t| has_uvs && t.width > 0 && t.height > 0 && t.pixels.len() >= t.width as usize * t.height as usize * 4);
        let textures = material.map(|m| [&m.texture, &m.normal, &m.roughness_texture, &m.metallic_texture, &m.occlusion, &m.emissive]);
        let enabled: [bool; 6] = textures.as_ref().map(|maps| maps.map(valid)).unwrap_or([false; 6]);
        let views: Vec<wgpu::TextureView> = if let Some(maps) = textures {
            maps.into_iter().map(|texture| if valid(texture) { upload_albedo(gpu, texture.as_ref().unwrap()) } else { gpu.white_view.clone() }).collect()
        } else { Vec::new() };
        let view = |index: usize| views.get(index).unwrap_or(&gpu.white_view);
        obj.params = [obj.params[0], f32::from(enabled[0]) + if enabled[1] { 2.0 } else { 0.0 }, f32::from(enabled[3]), f32::from(enabled[2])];
        obj.color = [f32::from(enabled[4]), f32::from(enabled[5]), 0.0, 1.0];
        let uniforms = gpu.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cubby-material"),
            contents: bytemuck(&obj),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cubby-material-group"),
            layout: &gpu.obj_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: uniforms.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(view(0)) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&gpu.albedo_sampler) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(view(1)) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(view(2)) },
                wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(view(3)) },
                wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::TextureView(view(4)) },
                wgpu::BindGroupEntry { binding: 7, resource: wgpu::BindingResource::TextureView(view(5)) },
            ],
        });
        batches.push(Batch {
            indices: index_buffer,
            count: indices.len() as u32,
            group,
            uniforms,
        });
    }

    // 线框图：每个三角形 3 条边，LineList 要 6 个下标。
    let edges = if need_edges {
        let mut list: Vec<u32> = Vec::with_capacity(mesh.triangles.len() * 6);
        for tri in &mesh.triangles {
            list.extend_from_slice(&[tri[0], tri[1], tri[1], tri[2], tri[2], tri[0]]);
        }
        let buffer = gpu.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cubby-edges"),
            contents: bytemuck_slice(&list),
            usage: wgpu::BufferUsages::INDEX,
        });
        Some((buffer, list.len() as u32))
    } else {
        None
    };
    let wire = if opts.mode.only_wireframe() { [0.78, 0.80, 0.84] } else { [0.10, 0.11, 0.13] };
    let line_uniform = ObjUniform {
        base: [0.0, 0.0, 0.0, 0.0],
        params: [0.0, 0.0, 0.0, 0.0],
        color: [wire[0], wire[1], wire[2], 1.0],
    };
    let line_uniforms = gpu.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("cubby-wire"),
        contents: bytemuck(&line_uniform),
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    });
    let line_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("cubby-wire-group"),
        layout: &gpu.obj_layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: line_uniforms.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&gpu.white_view) },
            wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&gpu.albedo_sampler) },
            wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&gpu.white_view) },
            wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&gpu.white_view) },
            wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(&gpu.white_view) },
            wgpu::BindGroupEntry { binding: 6, resource: wgpu::BindingResource::TextureView(&gpu.white_view) },
            wgpu::BindGroupEntry { binding: 7, resource: wgpu::BindingResource::TextureView(&gpu.white_view) },
        ],
    });

    Some(MeshCache {
        id: mesh.id,
        vertices: vertex_buffer,
        batches,
        edges,
        line_group,
        line_uniforms,
    })
}

fn obj_uniform(material: Option<&serpent_model::Material>) -> ObjUniform {
    let base = material.map(|m| m.base_color).unwrap_or([0.8, 0.8, 0.8, 1.0]);
    let metallic = material.map(|m| m.metallic).unwrap_or(0.0);
    let roughness = material.map(|m| m.roughness).unwrap_or(0.6);
    ObjUniform {
        base: [base[0], base[1], base[2], metallic],
        params: [roughness, 0.0, 0.0, 0.0],
        color: [0.0, 0.0, 0.0, 1.0],
    }
}

fn upload_albedo(gpu: &Gpu, texture: &serpent_model::Texture) -> wgpu::TextureView {
    let texture_gpu = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("cubby-albedo"),
        size: wgpu::Extent3d {
            width: texture.width,
            height: texture.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture_gpu,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &texture.pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(texture.width * 4),
            rows_per_image: Some(texture.height),
        },
        wgpu::Extent3d {
            width: texture.width,
            height: texture.height,
            depth_or_array_layers: 1,
        },
    );
    texture_gpu.create_view(&wgpu::TextureViewDescriptor::default())
}

fn make_white_texture(device: &wgpu::Device, queue: &wgpu::Queue) -> wgpu::TextureView {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("cubby-white"),
        size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &[255u8, 255, 255, 255],
        wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(4), rows_per_image: Some(1) },
        wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
    );
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

fn make_dummy_array(device: &wgpu::Device) -> wgpu::TextureView {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("cubby-env-dummy"),
        size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: ENV_FORMAT,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    texture.create_view(&wgpu::TextureViewDescriptor {
        label: Some("cubby-env-dummy-view"),
        format: None,
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        usage: None,
        aspect: wgpu::TextureAspect::All,
        base_mip_level: 0,
        mip_level_count: None,
        base_array_layer: 0,
        array_layer_count: Some(1),
    })
}

fn texture_entry(binding: u32, dimension: wgpu::TextureViewDimension) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: dimension,
            multisampled: false,
        },
        count: None,
    }
}

fn depth_state() -> wgpu::DepthStencilState {
    wgpu::DepthStencilState {
        format: DEPTH_FORMAT,
        depth_write_enabled: Some(true),
        depth_compare: Some(wgpu::CompareFunction::LessEqual),
        stencil: wgpu::StencilState::default(),
        bias: wgpu::DepthBiasState::default(),
    }
}

// ---------------------------------------------------------------- 小工具

fn backend_name(backend: wgpu::Backend) -> &'static str {
    match backend {
        wgpu::Backend::Dx12 => "DX12",
        wgpu::Backend::Metal => "Metal",
        wgpu::Backend::Vulkan => "Vulkan",
        wgpu::Backend::Gl => "GLES",
        wgpu::Backend::BrowserWebGpu => "WebGPU",
        _ => "GPU",
    }
}

/// 等距圆柱反投影：像素中心 → 方向。与 `Environment::equirect` 互逆。
fn equirect_dir(x: u32, y: u32, size: (u32, u32)) -> [f32; 3] {
    let u = (x as f32 + 0.5) / size.0 as f32;
    let v = (y as f32 + 0.5) / size.1 as f32;
    let theta = (u - 0.5) * std::f32::consts::TAU;
    let phi = (0.5 - v) * std::f32::consts::PI;
    let ny = phi.sin();
    let r = phi.cos().max(0.0);
    [r * theta.sin(), ny, -r * theta.cos()]
}

/// f32 → IEEE 半精度，带就近舍入。手写是为了不给一个渲染模块引入额外依赖。
fn f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x7f_ffff;
    if exp == 0xff {
        // Inf / NaN
        return sign | 0x7c00 | if frac != 0 { 0x200 } else { 0 };
    }
    let exp16 = exp - 127 + 15;
    if exp16 >= 0x1f {
        return sign | 0x7c00; // 溢出成 Inf
    }
    if exp16 <= 0 {
        if exp16 < -10 {
            return sign;
        }
        // 次正规数：补上隐含位再右移
        let mant = frac | 0x80_0000;
        let shift = 14 - exp16;
        let mut half = (mant >> shift) as u16;
        if (mant >> (shift - 1)) & 1 == 1 {
            half += 1;
        }
        return sign | half;
    }
    let mut half = sign | ((exp16 as u16) << 10) | ((frac >> 13) as u16);
    if (frac >> 12) & 1 == 1 {
        half += 1;
    }
    half
}

fn face_normal(a: &[f32; 3], b: &[f32; 3], c: &[f32; 3]) -> [f32; 3] {
    let ab = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let ac = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
    [
        ab[1] * ac[2] - ab[2] * ac[1],
        ab[2] * ac[0] - ab[0] * ac[2],
        ab[0] * ac[1] - ab[1] * ac[0],
    ]
}

fn nice_step(value: f32) -> f32 {
    let value = value.max(1e-4);
    let power = 10f32.powf(value.log10().floor());
    let norm = value / power;
    let snapped = if norm < 1.5 {
        1.0
    } else if norm < 3.5 {
        2.0
    } else if norm < 7.5 {
        5.0
    } else {
        10.0
    };
    snapped * power
}

/// 把 `#[repr(C)]` 的结构体当成字节切片，避免引入 bytemuck 依赖。
fn bytemuck<T>(value: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>()) }
}

fn bytemuck_slice<T>(values: &[T]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(values.as_ptr() as *const u8, std::mem::size_of_val(values)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serpent_model::{Bounds, Camera, DisplayMode};

    fn sphere(seg: u32, ring: u32) -> Mesh {
        let mut mesh = Mesh::default();
        for j in 0..=ring {
            let theta = std::f32::consts::PI * j as f32 / ring as f32;
            for i in 0..=seg {
                let phi = std::f32::consts::TAU * i as f32 / seg as f32;
                let (st, ct) = theta.sin_cos();
                let (sp, cp) = phi.sin_cos();
                mesh.positions.push([st * cp, ct, st * sp]);
                mesh.normals.push([st * cp, ct, st * sp]);
                mesh.uvs.push([i as f32 / seg as f32, j as f32 / ring as f32]);
            }
        }
        for j in 0..ring {
            for i in 0..seg {
                let a = j * (seg + 1) + i;
                let b = a + seg + 1;
                mesh.triangles.push([a, b, a + 1]);
                mesh.triangles.push([a + 1, b, b + 1]);
            }
        }
        mesh.tri_material = vec![u32::MAX; mesh.triangles.len()];
        mesh
    }

    #[test]
    fn projected_wire_tracks_solid_and_cached_channels_update() {
        let mesh = sphere(20, 14);
        for (width, height, zoom) in [(160, 110, 1.), (124, 176, 0.84)] {
            let mut opts = options(DisplayMode::Shaded);
            opts.width = width;
            opts.height = height;
            opts.camera.distance *= zoom;
            opts.ground = false;
            let Some(solid) = render(&mesh, &opts) else { return };
            let bg = *solid.get_pixel(0, 0);
            opts.mode = DisplayMode::ShadedWireframe;
            let overlay = render(&mesh, &opts).unwrap();
            let mut count = 0;
            for (x, y, p) in overlay.enumerate_pixels() {
                if p == solid.get_pixel(x, y) { continue; }
                count += 1;
                assert!((x.saturating_sub(1)..=(x+1).min(width-1)).any(|a|
                    (y.saturating_sub(1)..=(y+1).min(height-1)).any(|b| *solid.get_pixel(a,b) != bg)));
            }
            assert!(count > 150);
            opts.mode = DisplayMode::Roughness;
            opts.tuning.roughness = Some(0.25);
            let a = render(&mesh, &opts).unwrap();
            assert!(a.get_pixel(width/2, height/2)[0].abs_diff(64) <= 1);
            opts.tuning.roughness = Some(0.75);
            let b = render(&mesh, &opts).unwrap();
            assert!(b.get_pixel(width/2, height/2)[0].abs_diff(191) <= 1);
            opts.mode = DisplayMode::Shaded;
            assert_eq!(solid, render(&mesh, &opts).unwrap());
        }
    }

    fn options(mode: DisplayMode) -> RenderOptions<'static> {
        let camera = Camera::fit(&Bounds { min: [-1.0, -1.0, -1.0], max: [1.0, 1.0, 1.0] });
        RenderOptions {
            width: 96,
            height: 72,
            camera,
            mode,
            environment: None,
            env_background: false,
            background: [28, 30, 34],
            ground: true,
            exposure: 1.0,
            tuning: Default::default(),
        }
    }

    #[test]
    fn half_floats_round_trip_common_values() {
        assert_eq!(f16(0.0), 0x0000);
        assert_eq!(f16(1.0), 0x3c00);
        assert_eq!(f16(0.5), 0x3800);
        assert_eq!(f16(-2.0), 0xc000);
        assert_eq!(f16(65504.0), 0x7bff);
    }

    #[test]
    fn equirect_direction_is_inverse_of_projection() {
        for (u, v) in [(0.5f32, 0.5f32), (0.25, 0.5), (0.75, 0.32)] {
            let dir = equirect_dir(
                (u * 64.0) as u32,
                (v * 32.0) as u32,
                (64, 32),
            );
            let nu = 0.5 + dir[0].atan2(-dir[2]) / std::f32::consts::TAU;
            let nv = 0.5 - dir[1].clamp(-1.0, 1.0).asin() / std::f32::consts::PI;
            assert!((nu - (u + 0.5 / 64.0)).abs() < 0.02, "u {nu} vs {u}");
            assert!((nv - (v + 0.5 / 32.0)).abs() < 0.02, "v {nv} vs {v}");
        }
    }

    #[test]
    fn renders_a_sphere_on_the_gpu() {
        let mesh = sphere(24, 16);
        let opts = options(DisplayMode::Pbr);
        let Some(image) = render(&mesh, &opts) else {
            // 没有可用 GPU 时这条用例跳过（CI/虚拟机）。
            eprintln!("GPU 不可用，跳过");
            return;
        };
        assert_eq!(image.width(), 96);
        assert_eq!(image.height(), 72);
        let background = [28u8, 30, 34];
        let painted = image
            .pixels()
            .filter(|p| p.0[0..3] != background)
            .count();
        assert!(painted > 400, "球体只画出了 {painted} 个像素");
    }

    #[test]
    fn six_texture_slots_drive_actual_gpu_pixels() {
        let mut mesh = sphere(24, 16);
        mesh.tri_material = vec![0; mesh.triangles.len()];
        mesh.materials.push(serpent_model::Material {
            base_color: [0.8, 0.8, 0.8, 1.0],
            metallic: 0.0,
            roughness: 0.6,
            ..Default::default()
        });
        let mut opts = options(DisplayMode::Pbr);
        opts.ground = false;
        // 环境镜面反射对粗糙度的差异更敏感；三点光的单点高光会漏掉有效贴图。
        let environment = serpent_model::env::preset_environment(serpent_model::env::DEFAULT_PRESET);
        opts.environment = environment.as_deref();
        let Some(plain) = render(&mesh, &opts) else {
            eprintln!("GPU 不可用，六通道像素测试未执行");
            return;
        };
        eprintln!("六通道测试：{}", status());
        let map = |rgb: [u8; 3]| serpent_model::Texture { width: 1, height: 1, pixels: vec![rgb[0], rgb[1], rgb[2], 255] };
        for (channel, pixel) in [
            (serpent_model::pbr::TextureKind::Albedo, [20, 180, 240]),
            (serpent_model::pbr::TextureKind::Roughness, [0, 0, 0]),
            (serpent_model::pbr::TextureKind::Metallic, [255, 255, 255]),
            (serpent_model::pbr::TextureKind::Occlusion, [0, 0, 0]),
            (serpent_model::pbr::TextureKind::Emissive, [255, 0, 0]),
        ] {
            let mut changed = mesh.clone();
            serpent_model::pbr::assign(&mut changed.materials[0], channel, Some(map(pixel)), true);
            changed.touch();
            let image = render(&changed, &opts).expect("已创建的 GPU 不应中途失效");
            let difference: u64 = image.pixels().zip(plain.pixels()).map(|(a, b)| (0..3).map(|c| a.0[c].abs_diff(b.0[c]) as u64).sum::<u64>()).sum();
            eprintln!("{} 像素差值：{difference}", channel.label());
            assert!(difference > 100, "{} 没有进入实际渲染：{difference}", channel.label());
        }
        mesh.materials[0].normal = Some(map([128, 128, 255]));
        mesh.touch();
        let neutral = render(&mesh, &opts).expect("法线通道应可渲染");
        let neutral_delta: u64 = neutral.pixels().zip(plain.pixels()).map(|(a, b)| (0..3).map(|c| a.0[c].abs_diff(b.0[c]) as u64).sum::<u64>()).sum();
        // 128/255 不恰好是 0.5，量化误差允许存在；真正的法线扰动必须显著大于它。
        assert!(neutral_delta < 3000, "中性法线不应明显改变球体外观：{neutral_delta}");
        mesh.materials[0].normal = Some(map([0, 0, 128]));
        mesh.touch();
        let tilted = render(&mesh, &opts).expect("法线扰动应可渲染");
        let tilted_delta: u64 = tilted.pixels().zip(neutral.pixels()).map(|(a, b)| (0..3).map(|c| a.0[c].abs_diff(b.0[c]) as u64).sum::<u64>()).sum();
        assert!(tilted_delta > 100, "法线贴图没有改变实际像素：{tilted_delta}");
    }

    #[test]
    fn automatic_tga_maps_reach_unassigned_faces() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("BING.fbx");
        let base = dir.path().join("Substance_graph_2_basecolor.tga");
        image::RgbImage::from_pixel(16,16,image::Rgb([245,80,20])).save(&base).unwrap();
        image::RgbImage::from_pixel(16,16,image::Rgb([128,128,255]))
            .save(dir.path().join("Substance_graph_2_normal.tga")).unwrap();
        let mut mesh=sphere(32,20);
        let maps=serpent_model::pbr::TextureSet::for_model(&src);
        assert_eq!(maps.count(),2);
        maps.apply(&mut mesh,false).unwrap();
        let mut opts=options(DisplayMode::BaseColor);
        opts.ground=false;
        let cpu=serpent_model::render(&mesh,&opts);
        let gpu=render(&mesh,&opts);
        for frame in std::iter::once(&cpu).chain(gpu.iter()) {
            let [r,g,b,_]=frame.get_pixel(48,36).0;
            assert!(r>150 && g>35 && b<35,"unexpected base color {r} {g} {b}");
        }
        opts.mode=DisplayMode::Pbr;
        let frame=render(&mesh,&opts).unwrap_or_else(||serpent_model::render(&mesh,&opts));
        let [r,_,b,_]=frame.get_pixel(48,36).0;
        assert!(r>b+20,"PBR texture should be visible, got {r} vs {b}");
    }

    #[test]
    fn normal_spaces_use_distinct_directions() {
        let mut mesh = sphere(32, 20);
        mesh.tri_material.fill(0);
        mesh.materials.push(serpent_model::Material::default());
        let mut opts = options(DisplayMode::TangentNormals);
        opts.ground = false;
        let center = |im: &image::RgbaImage| im.get_pixel(48,36).0;
        let check = |mesh: &Mesh, opts: &RenderOptions, expected: [u8;3]| {
            let cpu = serpent_model::render(mesh, opts);
            let gpu = render(mesh, opts);
            for image in std::iter::once(&cpu).chain(gpu.iter()) {
                let p = center(image);
                assert!((0..3).all(|i| p[i].abs_diff(expected[i]) <= 2), "{p:?} vs {expected:?}");
            }
            eprintln!("Tangent normals: CPU {:?}, GPU {:?}", center(&cpu), gpu.as_ref().map(center));
        };
        check(&mesh, &opts, [128,128,255]);
        mesh.materials[0].normal = Some(serpent_model::Texture {
            width:1, height:1, pixels:vec![204,128,230,255],
        });
        mesh.touch();
        check(&mesh, &opts, [204,128,230]);
        opts.tuning.normal_strength = Some(0.);
        check(&mesh, &opts, [128,128,255]);
        opts.tuning.normal_strength = None;
        mesh.materials[0].normal.as_mut().unwrap().pixels = vec![128,204,0,255];
        mesh.touch();
        opts.tuning.reconstruct_normal_z = true;
        check(&mesh, &opts, [128,204,230]);
        opts.tuning.flip_normal_green = true;
        check(&mesh, &opts, [128,51,230]);
        mesh.uvs.clear();
        mesh.touch();
        check(&mesh, &opts, [128,128,255]);
        opts.mode = DisplayMode::Normals;
        let cpu = serpent_model::render(&mesh, &opts);
        let gpu = render(&mesh, &opts);
        for image in std::iter::once(&cpu).chain(gpu.iter()) {
            assert_ne!(center(image), image.get_pixel(39,36).0);
        }
    }

    #[test]
    fn wireframe_mode_still_draws() {
        let mesh = sphere(16, 12);
        let opts = options(DisplayMode::Wireframe);
        let Some(image) = render(&mesh, &opts) else {
            return;
        };
        let painted = image.pixels().filter(|p| p.0[0..3] != [28, 30, 34]).count();
        assert!(painted > 100, "线框只画出了 {painted} 个像素");
    }

    /// 人工校验用：同一模型 CPU / GPU 各画一张落盘，肉眼对比渲染是否一致。
    #[test]
    #[ignore]
    fn dump_sphere() {
        let out = std::path::PathBuf::from("../../build-logs/gpu-compare");
        std::fs::create_dir_all(&out).expect("建输出目录");
        let mesh = sphere(32, 20);
        let mut opts = options(DisplayMode::Pbr);
        opts.width = 640;
        opts.height = 480;
        serpent_model::render(&mesh, &opts)
            .save(out.join("sphere-cpu.png"))
            .expect("存 CPU 图");
        if let Some(image) = render(&mesh, &opts) {
            image.save(out.join("sphere-gpu.png")).expect("存 GPU 图");
            println!("球体对比图已落盘");
        }
    }

    /// 人工校验用：同一模型 CPU / GPU 各画一张落盘，肉眼对比渲染是否一致。    ///
    /// `cargo test -p cubby-gpui dump_cpu_vs_gpu -- --ignored`
    #[test]
    #[ignore]
    fn dump_cpu_vs_gpu() {
        let out = std::path::PathBuf::from("../../build-logs/gpu-compare");
        std::fs::create_dir_all(&out).expect("建输出目录");
        for (name, file) in [
            ("cube", "../serpent-model/tests/fixtures/cube.obj"),
            ("suzanne", "../serpent-model/tests/fixtures/blender_282_suzanne_7400_binary.fbx"),
        ] {
            let path = match std::fs::canonicalize(file) {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("跳过 {name}：{error}");
                    continue;
                }
            };
            let mesh = match serpent_model::load(&path) {
                Ok(mesh) => mesh,
                Err(error) => {
                    eprintln!("跳过 {name}：{error}");
                    continue;
                }
            };
            for mode in [
                DisplayMode::Pbr,
                DisplayMode::Shaded,
                DisplayMode::Normals,
                DisplayMode::TangentNormals,
                DisplayMode::Wireframe,
                DisplayMode::PbrWireframe,
            ] {
                let opts = RenderOptions {
                    width: 640,
                    height: 480,
                    camera: Camera::fit(&mesh.bounds()),
                    mode,
                    environment: None,
                    env_background: false,
                    background: [28, 30, 34],
                    ground: true,
                    exposure: 1.0,
                    tuning: Default::default(),
                };
                let tag = format!("{name}-{}", mode.label().replace(' ', "_"));
                serpent_model::render(&mesh, &opts)
                    .save(out.join(format!("{tag}-cpu.png")))
                    .expect("存 CPU 图");
                match render(&mesh, &opts) {
                    Some(image) => {
                        image.save(out.join(format!("{tag}-gpu.png"))).expect("存 GPU 图");
                        println!("{tag}：CPU 与 GPU 都已落盘");
                    }
                    None => println!("{tag}：GPU 不可用，跳过"),
                }
            }
        }
    }
}
