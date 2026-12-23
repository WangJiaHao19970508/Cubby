//! CPU 软光栅渲染器。
//!
//! 透视投影 + Orbit 相机；顶点法线平滑着色；材质基色 / 贴图；可选 HDRI 环境光
//! （漫反射辐照度 + 粗糙镜面反射近似）；地面网格 + 接触阴影；多种显示模式。
//! 仍然不上 GPU —— 与 Cubby 现架构一致，几万面的模型在 release 下够快。

use image::{Rgba, RgbaImage};

use crate::camera::{reflect, Basis, Camera};
use crate::env::Environment;
use crate::mesh::{cross, dot, normalize, Bounds, Mesh};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DisplayMode {
    Pbr,
    PbrWireframe,
    Shaded,
    ShadedWireframe,
    Wireframe,
    BaseColor,
    Normals,
    TangentNormals,
    Roughness,
    Metallic,
    Occlusion,
    Emissive,
    Uv,
}

impl DisplayMode {
    pub const ALL: [DisplayMode; 13] = [
        DisplayMode::Pbr,
        DisplayMode::PbrWireframe,
        DisplayMode::Shaded,
        DisplayMode::ShadedWireframe,
        DisplayMode::Wireframe,
        DisplayMode::BaseColor,
        DisplayMode::Normals,
        DisplayMode::TangentNormals,
        DisplayMode::Roughness,
        DisplayMode::Metallic,
        DisplayMode::Occlusion,
        DisplayMode::Emissive,
        DisplayMode::Uv,
    ];

    /// Also used by the GPU shader. Diagnostic channels bypass lighting and tone mapping.
    pub fn channel(self) -> u8 {
        match self {
            Self::BaseColor => 1,
            Self::Normals => 2,
            Self::Roughness => 3,
            Self::Metallic => 4,
            Self::Occlusion => 5,
            Self::Emissive => 6,
            Self::Uv => 7,
            Self::TangentNormals => 8,
            _ => 0,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DisplayMode::Pbr => "PBR",
            DisplayMode::PbrWireframe => "PBR + 线框",
            DisplayMode::Shaded => "灰模",
            DisplayMode::ShadedWireframe => "灰模 + 线框",
            DisplayMode::Wireframe => "线框",
            Self::BaseColor => "基础颜色",
            Self::Normals => "对象空间法线",
            Self::TangentNormals => "切线空间法线",
            Self::Roughness => "粗糙度",
            Self::Metallic => "金属度",
            Self::Occlusion => "环境遮蔽",
            Self::Emissive => "自发光",
            Self::Uv => "UV",
        }
    }

    pub fn wireframe(self) -> bool {
        matches!(
            self,
            DisplayMode::PbrWireframe | DisplayMode::ShadedWireframe | DisplayMode::Wireframe
        )
    }

    pub fn only_wireframe(self) -> bool {
        matches!(self, DisplayMode::Wireframe)
    }

    pub fn shaded(self) -> bool {
        matches!(self, DisplayMode::Shaded | DisplayMode::ShadedWireframe)
    }
}

pub struct RenderOptions<'a> {
    pub width: u32,
    pub height: u32,
    pub camera: Camera,
    pub mode: DisplayMode,
    pub environment: Option<&'a Environment>,
    /// 是否把环境贴图**当背景**画出来。
    ///
    /// 关掉时环境贴图只参与光照/反射，背景保持 `background` 纯色 —— 查看器默认
    /// 就是这个状态（用户 2026-12-10：「默认没有背景」，那张模糊的摄影棚底片
    /// 不该出现在第一眼）。
    pub env_background: bool,
    pub background: [u8; 3],
    pub ground: bool,
    pub exposure: f32,
    /// 手动覆盖的材质标量（`None` = 用材质自带值）。
    ///
    /// 给「模型没有配套贴图」这种情况留一条路：贴图槽全是「未找到」时，用户
    /// 仍然能把粗糙度 / 金属度 / 基础颜色调出来看效果（用户 2026-12-10）。
    pub tuning: MaterialTuning,
}

/// 覆盖到所有材质上的标量参数。`None` 表示这一项不覆盖。
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct MaterialTuning {
    pub unlit: bool,
    pub roughness: Option<f32>,
    pub metallic: Option<f32>,
    pub normal_strength: Option<f32>,
    pub flip_normal_green: bool,
    pub reconstruct_normal_z: bool,
    pub ao_strength: Option<f32>,
    pub emission_strength: Option<f32>,
    pub base_color: Option<[f32; 3]>,
}

struct Projected {
    x: f32,
    y: f32,
    z: f32,
}

pub fn render(mesh: &Mesh, opts: &RenderOptions) -> RgbaImage {
    render_inner(mesh, opts, false)
}

/// 资源卡片专用：未命中的背景保持全透明，模型像素仍正常着色。
/// 查看器和材质球走 [`render`]，原有深灰场景与地面不受影响。
pub fn render_transparent(mesh: &Mesh, opts: &RenderOptions) -> RgbaImage {
    render_inner(mesh, opts, true)
}

fn render_inner(mesh: &Mesh, opts: &RenderOptions, transparent: bool) -> RgbaImage {
    let width = opts.width.max(1);
    let height = opts.height.max(1);
    let mut image = RgbaImage::new(width, height);
    let mut depth = vec![f32::MAX; (width * height) as usize];

    let bounds = mesh.bounds();
    let basis = opts.camera.basis();
    let aspect = width as f32 / height as f32;
    let tan_half = (opts.camera.fov * 0.5).tan().max(1e-4);

    render_background(&mut image, &mut depth, opts, &basis, aspect, tan_half, &bounds);
    if transparent {
        // 深度以有限的 f32::MAX 作为「尚未命中几何」的哨兵，不是 INFINITY。
        // 资源卡片要求 ground=false；若未来带地面，地面写入深度后仍会保留。
        for (pixel, z) in image.pixels_mut().zip(depth.iter()) {
            if *z == f32::MAX {
                *pixel = Rgba([0, 0, 0, 0]);
            }
        }
    }

    if mesh.triangles.is_empty() || mesh.positions.is_empty() {
        return image;
    }

    // 预算投影。
    let project = |p: [f32; 3]| -> Option<Projected> {
        let rel = [p[0] - basis.eye[0], p[1] - basis.eye[1], p[2] - basis.eye[2]];
        let cz = dot(rel, basis.forward);
        if cz <= 1e-4 {
            return None;
        }
        let cx = dot(rel, basis.right);
        let cy = dot(rel, basis.up);
        let ndc_x = cx / (cz * tan_half * aspect);
        let ndc_y = cy / (cz * tan_half);
        Some(Projected {
            x: (ndc_x * 0.5 + 0.5) * width as f32,
            y: (0.5 - ndc_y * 0.5) * height as f32,
            z: cz,
        })
    };

    let projected: Vec<Option<Projected>> =
        mesh.positions.iter().map(|p| project(*p)).collect();

    let solid = !opts.mode.only_wireframe();
    if solid {
        for (index, tri) in mesh.triangles.iter().enumerate() {
            let (Some(a), Some(b), Some(c)) = (
                projected.get(tri[0] as usize).and_then(|p| p.as_ref()),
                projected.get(tri[1] as usize).and_then(|p| p.as_ref()),
                projected.get(tri[2] as usize).and_then(|p| p.as_ref()),
            ) else {
                continue;
            };
            raster_triangle(
                &mut image,
                &mut depth,
                mesh,
                index,
                (tri, a, b, c),
                opts,
                &basis,
            );
        }
    }

    if opts.mode.wireframe() {
        let wire = if opts.mode.only_wireframe() {
            [0.78, 0.80, 0.84]
        } else {
            [0.10, 0.11, 0.13]
        };
        for tri in &mesh.triangles {
            let pts: Vec<&Projected> = tri
                .iter()
                .filter_map(|i| projected.get(*i as usize).and_then(|p| p.as_ref()))
                .collect();
            if pts.len() != 3 {
                continue;
            }
            for k in 0..3 {
                let p = pts[k];
                let q = pts[(k + 1) % 3];
                draw_line(&mut image, &mut depth, width, p, q, wire);
            }
        }
    }

    image
}

// ---------------------------------------------------------------- 背景 + 地面

fn render_background(
    image: &mut RgbaImage,
    depth: &mut [f32],
    opts: &RenderOptions,
    basis: &Basis,
    aspect: f32,
    tan_half: f32,
    bounds: &Bounds,
) {
    let width = opts.width.max(1);
    let height = opts.height.max(1);
    let flat = [
        opts.background[0] as f32 / 255.0,
        opts.background[1] as f32 / 255.0,
        opts.background[2] as f32 / 255.0,
    ];
    let ground_y = bounds.min[1];
    let center = bounds.center();
    let size = bounds.size();
    let extent = (size[0].max(size[2]) * 1.8).max(size[1]).max(1e-3);
    let step = nice_step(extent / 8.0);
    let shadow_radius = (size[0].max(size[2]) * 0.55).max(1e-3);
    let ground_color = [0.16, 0.17, 0.19];

    for y in 0..height {
        for x in 0..width {
            let sx = (2.0 * x as f32 / width as f32 - 1.0) * aspect * tan_half;
            let sy = (1.0 - 2.0 * y as f32 / height as f32) * tan_half;
            let dir = normalize([
                basis.forward[0] + basis.right[0] * sx + basis.up[0] * sy,
                basis.forward[1] + basis.right[1] * sx + basis.up[1] * sy,
                basis.forward[2] + basis.right[2] * sx + basis.up[2] * sy,
            ]);
            let mut color = match opts.environment {
                Some(env) if opts.env_background => tonemap(env.background(dir), opts.exposure).map(|v| v as f32 / 255.),
                _ => flat,
            };
            if opts.ground && dir[1].abs() > 1e-5 {
                let t = (ground_y - basis.eye[1]) / dir[1];
                if t > 0.0 {
                    let hit = [
                        basis.eye[0] + dir[0] * t,
                        basis.eye[1] + dir[1] * t,
                        basis.eye[2] + dir[2] * t,
                    ];
                    let dx = hit[0] - center[0];
                    let dz = hit[2] - center[2];
                    if dx.abs() <= extent && dz.abs() <= extent {
                        let edge = (dx.abs().max(dz.abs()) / extent).clamp(0.0, 1.0);
                        let fade = (1.0 - edge) * (1.0 - edge);
                        let mut ground = ground_color;
                        let delta = |v:f32| (v - v.round()).abs();
                        let line = delta(dx / step).min(delta(dz / step));
                        let footprint = (2. * tan_half * t / height as f32 / step).max(1e-5);
                        let coverage = (1. - line / footprint).clamp(0., 1.) * (1. - 2.*footprint).clamp(0.,1.);
                        for (v,ink) in ground.iter_mut().zip([0.36,0.39,0.43]) {
                            *v += (ink-*v)*coverage;
                        }
                        let dist = (dx * dx + dz * dz).sqrt();
                        if dist < shadow_radius {
                            let k = (dist / shadow_radius).clamp(0.0, 1.0);
                            let shadow = (1.0 - k) * (1.0 - k) * 0.85;
                            ground[0] *= 1.0 - shadow;
                            ground[1] *= 1.0 - shadow;
                            ground[2] *= 1.0 - shadow;
                        }
                        for i in 0..3 {
                            color[i] = color[i] * (1.0 - fade) + ground[i] * fade;
                        }
                    }
                }
            }
            let rgb = color.map(|v| (v.clamp(0.,1.)*255.).round() as u8);
            image.put_pixel(x, y, Rgba([rgb[0], rgb[1], rgb[2], 255]));
            // 地面处写入深度 = 到相机距离；其余保持 +INF，模型一定盖在上面。
            if opts.ground && dir[1].abs() > 1e-5 {
                let t = (ground_y - basis.eye[1]) / dir[1];
                if t > 0.0 {
                    let hit = [
                        basis.eye[0] + dir[0] * t,
                        basis.eye[1] + dir[1] * t,
                        basis.eye[2] + dir[2] * t,
                    ];
                    if (hit[0] - center[0]).abs() <= extent && (hit[2] - center[2]).abs() <= extent {
                        let rel = [hit[0] - basis.eye[0], hit[1] - basis.eye[1], hit[2] - basis.eye[2]];
                        depth[(y * width + x) as usize] = dot(rel, basis.forward);
                    }
                }
            }
        }
    }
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

// ---------------------------------------------------------------- 三角面

fn edge(ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32) -> f32 {
    (bx - ax) * (py - ay) - (by - ay) * (px - ax)
}

#[allow(clippy::too_many_arguments)]
fn raster_triangle(
    image: &mut RgbaImage,
    depth: &mut [f32],
    mesh: &Mesh,
    index: usize,
    (tri, a, b, c): (&[u32; 3], &Projected, &Projected, &Projected),
    opts: &RenderOptions,
    basis: &Basis,
) {
    let width = opts.width.max(1);
    let height = opts.height.max(1);
    let area = edge(a.x, a.y, b.x, b.y, c.x, c.y);
    if area.abs() < 1e-7 || !area.is_finite() {
        return;
    }
    let min_x = a.x.min(b.x).min(c.x).floor().max(0.0) as i32;
    let max_x = a.x.max(b.x).max(c.x).ceil().min(width as f32 - 1.0) as i32;
    let min_y = a.y.min(b.y).min(c.y).floor().max(0.0) as i32;
    let max_y = a.y.max(b.y).max(c.y).ceil().min(height as f32 - 1.0) as i32;

    let (pa, pb, pc) = (
        mesh.positions[tri[0] as usize],
        mesh.positions[tri[1] as usize],
        mesh.positions[tri[2] as usize],
    );
    let na = mesh.normals.get(tri[0] as usize).copied();
    let nb = mesh.normals.get(tri[1] as usize).copied();
    let nc = mesh.normals.get(tri[2] as usize).copied();
    let uva = mesh.uvs.get(tri[0] as usize).copied();
    let uvb = mesh.uvs.get(tri[1] as usize).copied();
    let uvc = mesh.uvs.get(tri[2] as usize).copied();

    let (wa, wb, wc) = (1.0 / a.z, 1.0 / b.z, 1.0 / c.z);
    let inv_area = 1.0 / area;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let mut l0 = edge(b.x, b.y, c.x, c.y, px, py) * inv_area;
            let mut l1 = edge(c.x, c.y, a.x, a.y, px, py) * inv_area;
            let mut l2 = edge(a.x, a.y, b.x, b.y, px, py) * inv_area;
            if l0 < 0.0 || l1 < 0.0 || l2 < 0.0 {
                continue;
            }
            let inv_w = l0 * wa + l1 * wb + l2 * wc;
            if inv_w <= 0.0 || !inv_w.is_finite() {
                continue;
            }
            let z = 1.0 / inv_w;
            let slot = (y as u32 * width + x as u32) as usize;
            if z >= depth[slot] {
                continue;
            }
            l0 *= wa / inv_w;
            l1 *= wb / inv_w;
            l2 *= wc / inv_w;

            let world = [
                pa[0] * l0 + pb[0] * l1 + pc[0] * l2,
                pa[1] * l0 + pb[1] * l1 + pc[1] * l2,
                pa[2] * l0 + pb[2] * l1 + pc[2] * l2,
            ];
            let normal = match (na, nb, nc) {
                (Some(na), Some(nb), Some(nc)) => normalize([
                    na[0] * l0 + nb[0] * l1 + nc[0] * l2,
                    na[1] * l0 + nb[1] * l1 + nc[1] * l2,
                    na[2] * l0 + nb[2] * l1 + nc[2] * l2,
                ]),
                _ => crate::mesh::face_normal(&pa, &pb, &pc),
            };
            let uv = match (uva, uvb, uvc) {
                (Some(ua), Some(ub), Some(uc)) => [
                    ua[0] * l0 + ub[0] * l1 + uc[0] * l2,
                    ua[1] * l0 + ub[1] * l1 + uc[1] * l2,
                ],
                _ => [0.0, 0.0],
            };

            let view = normalize([
                basis.eye[0] - world[0],
                basis.eye[1] - world[1],
                basis.eye[2] - world[2],
            ]);
            let color = shade(mesh, index, normal, uv, view, opts);
            let rgb = if opts.mode.channel() > 0 || opts.tuning.unlit {
                color.map(|v| (v.clamp(0., 1.) * 255.).round() as u8)
            } else { tonemap(color, opts.exposure) };
            depth[slot] = z;
            image.put_pixel(x as u32, y as u32, Rgba([rgb[0], rgb[1], rgb[2], 255]));
        }
    }
}

fn shade(
    mesh: &Mesh,
    triangle: usize,
    mut normal: [f32; 3],
    uv: [f32; 2],
    view: [f32; 3],
    opts: &RenderOptions,
) -> [f32; 3] {
    let material = if opts.mode.shaded() { None } else { mesh.material_of(triangle) };
    let mut base = material.map(|m| [m.base_color[0], m.base_color[1], m.base_color[2]]).unwrap_or([0.8, 0.8, 0.8]);
    let mut metallic = material.map(|m| m.metallic).unwrap_or(0.0);
    let mut roughness = material.map(|m| m.roughness).unwrap_or(0.6);
    let mut occlusion = 1.0f32;
    let mut emission = [0.0f32; 3];
    let mut tangent = [0.0f32; 3];
    if let Some(color) = opts.tuning.base_color { base = color; }
    roughness = opts.tuning.roughness.unwrap_or(roughness);
    metallic = opts.tuning.metallic.unwrap_or(metallic);
    if let (Some(m), true) = (material, mesh.has_uvs()) {
        if let Some(texture) = &m.texture {
            let mut tex = texture.sample(uv[0], uv[1]);
            if opts.mode.channel() == 0 && !opts.tuning.unlit {
                tex = tex.map(|c| c.powf(2.2));
            }
            base = [base[0] * tex[0], base[1] * tex[1], base[2] * tex[2]];
        }
        if let Some(texture) = &m.normal {
            let t = texture.sample(uv[0], uv[1]);
            let strength = opts.tuning.normal_strength.unwrap_or(1.);
            let x = t[0] * 2. - 1.;
            let y = (t[1] * 2. - 1.) * if opts.tuning.flip_normal_green { -1. } else { 1. };
            let z = if opts.tuning.reconstruct_normal_z {
                (1. - x*x - y*y).max(0.).sqrt()
            } else { t[2] * 2. - 1. };
            tangent = [x * strength, y * strength, z];
        }
        if let Some(texture) = &m.roughness_texture { roughness = texture.sample(uv[0], uv[1])[0] * opts.tuning.roughness.unwrap_or(1.); }
        if let Some(texture) = &m.metallic_texture { metallic = texture.sample(uv[0], uv[1])[0] * opts.tuning.metallic.unwrap_or(1.); }
        if let Some(texture) = &m.occlusion { occlusion = texture.sample(uv[0], uv[1])[0]; }
        if let Some(texture) = &m.emissive { emission = texture.sample(uv[0], uv[1]); }
    }
    // 双面：先把几何法线翻向观察者，再套用法线贴图的局部扰动。
    if opts.mode == DisplayMode::TangentNormals {
        let local = if dot(tangent, tangent) > 1e-6 { normalize(tangent) } else { [0., 0., 1.] };
        return local.map(|v| v * 0.5 + 0.5);
    }
    // 对象空间通道保留模型自身的法线方向，不随观察角度翻面。
    if opts.mode != DisplayMode::Normals && dot(normal, view) < 0.0 {
        normal = [-normal[0], -normal[1], -normal[2]];
    }

    if dot(tangent, tangent) > 1e-6 {
        let Some(tri) = mesh.triangles.get(triangle) else { return [0.0; 3] };
        let (ia, ib, ic) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
        let (a, b, c) = (mesh.positions[ia], mesh.positions[ib], mesh.positions[ic]);
        let (ua, ub, uc) = (mesh.uvs[ia], mesh.uvs[ib], mesh.uvs[ic]);
        let (e1, e2) = ([b[0] - a[0], b[1] - a[1], b[2] - a[2]], [c[0] - a[0], c[1] - a[1], c[2] - a[2]]);
        let (du, dv) = ([ub[0] - ua[0], ub[1] - ua[1]], [uc[0] - ua[0], uc[1] - ua[1]]);
        let det = du[0] * dv[1] - du[1] * dv[0];
        if det.abs() > 1e-8 {
            let t = normalize([(e1[0] * dv[1] - e2[0] * du[1]) / det, (e1[1] * dv[1] - e2[1] * du[1]) / det, (e1[2] * dv[1] - e2[2] * du[1]) / det]);
            let t = normalize([t[0] - normal[0] * dot(normal, t), t[1] - normal[1] * dot(normal, t), t[2] - normal[2] * dot(normal, t)]);
            let mut b = cross(normal, t);
            // 镜像 UV 岛的副切线方向由 UV 和几何三角形的朝向共同决定。
            if det * dot(cross(e1, e2), normal) < 0. {
                b = b.map(|x| -x);
            }
            normal = normalize([t[0] * tangent[0] + b[0] * tangent[1] + normal[0] * tangent[2], t[1] * tangent[0] + b[1] * tangent[1] + normal[1] * tangent[2], t[2] * tangent[0] + b[2] * tangent[1] + normal[2] * tangent[2]]);
        }
    }

    occlusion = 1. - (1. - occlusion) * opts.tuning.ao_strength.unwrap_or(1.);
    emission = emission.map(|v| v * opts.tuning.emission_strength.unwrap_or(1.));
    match opts.mode {
        DisplayMode::BaseColor => return base,
        DisplayMode::Normals => return normal.map(|v| v * 0.5 + 0.5),
        DisplayMode::Roughness => return [roughness; 3],
        DisplayMode::Metallic => return [metallic; 3],
        DisplayMode::Occlusion => return [occlusion; 3],
        DisplayMode::Emissive => return emission,
        DisplayMode::Uv => return [uv[0].rem_euclid(1.), uv[1].rem_euclid(1.), 0.],
        _ => {}
    }

    if opts.mode.shaded() {
        base = [0.60, 0.62, 0.65];
        metallic = 0.0;
        roughness = 0.85;
        occlusion = 1.;
        emission = [0.;3];
    }
    if opts.tuning.unlit { return std::array::from_fn(|i| base[i]+emission[i]); }

    // 双面：如果这里没有法线贴图，上面的几何法线已经翻过，无需再次翻转。

    let ndv = dot(normal, view).clamp(0.0, 1.0);
    let fresnel = 0.04 + 0.96 * (1.0 - ndv).powi(5);
    let spec_tint = [
        0.04 * (1.0 - metallic) + base[0] * metallic,
        0.04 * (1.0 - metallic) + base[1] * metallic,
        0.04 * (1.0 - metallic) + base[2] * metallic,
    ];
    let kd = 1.0 - metallic;

    let mut color = [0.0f32; 3];
    match opts.environment {
        Some(env) => {
            let irr = env.irradiance(normal);
            let r = reflect([-view[0], -view[1], -view[2]], normal);
            let spec = env.specular(r, roughness);
            let grazing = (1. - ndv).powi(5) * (1. - roughness).powi(2);
            for i in 0..3 {
                let f = spec_tint[i] + (1. - spec_tint[i])*grazing;
                let diffuse = irr[i]*base[i]*kd*(1.-f);
                color[i] = (diffuse + spec[i]*f*(1.-0.72*roughness*roughness))*occlusion;
            }
        }
        None => {
            // 简单三点光。
            let key = normalize([0.4, 0.72, 0.55]);
            let fill = normalize([-0.6, 0.2, 0.35]);
            let kd_key = dot(normal, key).max(0.0);
            let kd_fill = dot(normal, fill).max(0.0);
            let ambient = 0.18;
            let lum = ambient + 0.75 * kd_key + 0.25 * kd_fill;
            for i in 0..3 {
                color[i] += base[i] * kd * lum * occlusion;
            }
            let h = normalize([key[0] + view[0], key[1] + view[1], key[2] + view[2]]);
            let spec = dot(normal, h).max(0.0).powf((2.0 / roughness.max(0.05)).powi(2));
            for i in 0..3 {
                color[i] += spec_tint[i] * spec * fresnel * 2.0;
            }
        }
    }
    for i in 0..3 { color[i] += emission[i] * occlusion.max(0.35); }
    color
}

fn draw_line(
    image: &mut RgbaImage,
    depth: &mut [f32],
    width: u32,
    a: &Projected,
    b: &Projected,
    color: [f32; 3],
) {
    let height = image.height();
    let steps = (a.x - b.x).abs().max((a.y - b.y).abs()).ceil() as i32;
    let steps = steps.clamp(1, 4096);
    for s in 0..=steps {
        let t = s as f32 / steps as f32;
        let x = a.x + (b.x - a.x) * t;
        let y = a.y + (b.y - a.y) * t;
        let z = a.z + (b.z - a.z) * t;
        if x < 0.0 || y < 0.0 || x >= width as f32 || y >= height as f32 {
            continue;
        }
        let slot = (y as u32 * width + x as u32) as usize;
        // 线框略微前移，避免与实体面深度打架。
        if z <= depth[slot] + 1e-3 {
            let rgb = tonemap(color, 1.0);
            image.put_pixel(x as u32, y as u32, Rgba([rgb[0], rgb[1], rgb[2], 255]));
            depth[slot] = z;
        }
    }
}

// ---------------------------------------------------------------- 色调映射

fn tonemap(color: [f32; 3], exposure: f32) -> [u8; 3] {
    let mut out = [0u8; 3];
    for i in 0..3 {
        let x = (color[i] * exposure).max(0.0);
        // Reinhard + 线性→sRGB 近似。
        let mapped = x / (1.0 + x);
        out[i] = (mapped.powf(1.0 / 2.2) * 255.0).clamp(0.0, 255.0) as u8;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::Camera;

    /// 生成一个球体，三角形数可控。性能测量和往返校验都用它。
    fn sphere(seg: u32, ring: u32) -> Mesh {
        let mut mesh = Mesh::default();
        for j in 0..=ring {
            let theta = std::f32::consts::PI * j as f32 / ring as f32;
            for i in 0..=seg {
                let phi = std::f32::consts::TAU * i as f32 / seg as f32;
                let (st, ct) = theta.sin_cos();
                let (sp, cp) = phi.sin_cos();
                let p = [st * cp, ct + 1.0, st * sp];
                mesh.positions.push(p);
                mesh.normals.push([p[0], p[1] - 1.0, p[2]]);
                mesh.uvs.push([i as f32 / seg as f32, j as f32 / ring as f32]);
            }
        }
        let at = |i: u32, j: u32| j * (seg + 1) + i;
        for j in 0..ring {
            for i in 0..seg {
                let (a, b, c, d) = (
                    at(i, j),
                    at(i + 1, j),
                    at(i + 1, j + 1),
                    at(i, j + 1),
                );
                mesh.triangles.push([a, b, c]);
                mesh.triangles.push([a, c, d]);
            }
        }
        mesh
    }

    /// 用户 2026-12-10：「默认没有背景」—— 环境贴图只做光照时，背景必须和
    /// 「完全没有环境」一模一样（那层模糊的摄影棚底片不能漏出来）。
    #[test]
    fn environment_background_can_be_switched_off() {
        fn options<'a>(mesh: &Mesh, environment: Option<&'a Environment>, env_background: bool) -> RenderOptions<'a> {
            RenderOptions {
                width: 64, height: 64, camera: Camera::fit(&mesh.bounds()),
                mode: DisplayMode::Pbr, environment, env_background,
                background: [28, 30, 34], ground: false, exposure: 1.0,
                tuning: Default::default(),
            }
        }
        let mesh = sphere(16, 8);
        let Some(env) = crate::env::preset_environment(crate::env::PRESETS[0].id) else { return };
        let flat = render(&mesh, &options(&mesh, None, false));
        let lit_only = render(&mesh, &options(&mesh, Some(env.as_ref()), false));
        let with_bg = render(&mesh, &options(&mesh, Some(env.as_ref()), true));
        // 左上角是纯背景：关掉环境背景时必须等于「没有环境」的那张。
        assert_eq!(lit_only.get_pixel(0, 0).0, flat.get_pixel(0, 0).0,
            "关闭环境背景后不该再画出环境贴图");
        assert_ne!(with_bg.get_pixel(0, 0).0, flat.get_pixel(0, 0).0,
            "打开环境背景时背景应当来自环境贴图");
        // 光照本身必须还在（关掉背景不等于关掉环境）。
        let painted = |image: &RgbaImage| image.pixels().filter(|p| p.0[3] == 255).count();
        assert!(painted(&lit_only) > 0 && painted(&with_bg) > 0);
    }

    /// 没有贴图时的材质参数覆盖：粗糙度 / 金属度 / 基础颜色要真的改变像素。
    #[test]
    fn material_tuning_overrides_scalars() {
        let mut mesh = sphere(16, 8);
        mesh.tri_material = vec![0; mesh.triangles.len()];
        mesh.materials.push(crate::Material { base_color: [0.5, 0.5, 0.5, 1.0], metallic: 0.0, roughness: 0.6, ..Default::default() });
        let base = RenderOptions {
            width: 96, height: 96, camera: Camera::fit(&mesh.bounds()),
            mode: DisplayMode::Pbr, environment: None, env_background: false,
            background: [0, 0, 0], ground: false, exposure: 1.0,
            tuning: Default::default(),
        };
        let plain = render(&mesh, &base);
        let difference = |other: &RgbaImage| -> u64 {
            other.pixels().zip(plain.pixels())
                .map(|(a, b)| (0..3).map(|c| a.0[c].abs_diff(b.0[c]) as u64).sum::<u64>()).sum()
        };
        let shiny = render(&mesh, &RenderOptions {
            tuning: MaterialTuning { roughness: Some(0.05), metallic: Some(1.0), ..Default::default() }, ..base
        });
        assert!(difference(&shiny) > 500, "金属度 / 粗糙度覆盖没有生效");
        let white = render(&mesh, &RenderOptions {
            tuning: MaterialTuning { base_color: Some([0.95, 0.95, 0.95]), ..Default::default() }, ..base
        });
        assert!(difference(&white) > 500, "基础颜色覆盖没有生效");
    }

    #[test]
    fn transparent_thumbnail_keeps_model_and_clears_background() {
        let mut mesh = Mesh::default();
        mesh.positions = vec![[-0.5, 0.0, 0.0], [0.5, 0.0, 0.0], [0.0, 0.5, 0.0]];
        mesh.triangles = vec![[0, 1, 2]];
        mesh.ensure_normals();
        let options = RenderOptions {
            width: 96, height: 96, camera: Camera::fit(&mesh.bounds()),
            mode: DisplayMode::Pbr, environment: None, env_background: false,
            background: [236, 238, 241], ground: false, exposure: 1.0, tuning: Default::default()
        };
        let image = render_transparent(&mesh, &options);
        let opaque = image.pixels().filter(|pixel| pixel[3] == 255).count();
        assert!(opaque > 100, "模型本体不应被擦掉：{opaque}");
        assert_eq!(image.get_pixel(0, 0).0, [0, 0, 0, 0]);
        assert!(image.pixels().filter(|pixel| pixel[3] == 0).count() > 1000);
        let mut roundtrip = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image).write_to(&mut roundtrip, image::ImageFormat::Png).unwrap();
        let cached = image::load_from_memory(roundtrip.get_ref()).unwrap().into_rgba8();
        assert_eq!(cached.get_pixel(0, 0)[3], 0);
        assert_eq!(cached.pixels().filter(|pixel| pixel[3] == 255).count(), opaque);
    }

    #[test]
    fn pbr_channels_change_actual_pixels() {
        let mut mesh = sphere(24, 12);
        mesh.tri_material = vec![0; mesh.triangles.len()];
        mesh.materials.push(crate::Material {
            base_color: [1.0, 1.0, 1.0, 1.0],
            metallic: 0.0,
            roughness: 0.6,
            ..Default::default()
        });
        let options = RenderOptions {
            width: 96, height: 96, camera: Camera::fit(&mesh.bounds()),
            mode: DisplayMode::Pbr, environment: None, env_background: false,
            background: [0, 0, 0], ground: false, exposure: 1.0, tuning: Default::default()
        };
        let plain = render(&mesh, &options);
        mesh.materials[0].texture = Some(crate::Texture { width: 1, height: 1, pixels: vec![20, 180, 240, 255] });
        let albedo = render(&mesh, &options);
        let difference: u64 = albedo.pixels().zip(plain.pixels()).map(|(a, b)| (0..3).map(|c| a.0[c].abs_diff(b.0[c]) as u64).sum::<u64>()).sum();
        assert!(difference > 1000, "基础颜色贴图没有改变渲染：{difference}");
        mesh.materials[0].texture = None;
        mesh.materials[0].emissive = Some(crate::Texture { width: 1, height: 1, pixels: vec![0, 255, 0, 255] });
        let emissive = render(&mesh, &options);
        let difference: u64 = emissive.pixels().zip(plain.pixels()).map(|(a, b)| (0..3).map(|c| a.0[c].abs_diff(b.0[c]) as u64).sum::<u64>()).sum();
        assert!(difference > 1000, "自发光贴图没有改变渲染：{difference}");
    }

    #[test]
    fn scalar_maps_override_zero_default_metalness() {
        let mut mesh = sphere(2, 2);
        mesh.uvs = mesh.uvs.iter().map(|uv| [uv[0], 1.0 - uv[1]]).collect();
        mesh.triangles.push([0, 1, 2]);
        mesh.tri_material.push(0);
        mesh.materials.push(crate::Material {
            // 非黑基础色才能观察金属反射；纯黑金属的正确结果本来就是无反射。
            base_color: [0.8, 0.8, 0.8, 1.0],
            metallic: 0.0,
            roughness: 0.6,
            metallic_texture: Some(crate::Texture { width: 1, height: 1, pixels: vec![255, 255, 255, 255] }),
            occlusion: Some(crate::Texture { width: 1, height: 1, pixels: vec![0, 0, 0, 255] }),
            ..Default::default()
        });
        let options = RenderOptions {
            width: 16, height: 16, camera: Camera::fit(&mesh.bounds()),
            mode: DisplayMode::Pbr, environment: None, env_background: false,
            background: [0, 0, 0], ground: false, exposure: 1.0, tuning: Default::default()
        };
        // 正对主光观察，确保有可见高光；这个测试不是猜测任意采样点的颜色。
        let view = normalize([0.4, 0.72, 0.55]);
        let normal = view;
        let with_map = shade(&mesh, 0, normal, [0.5, 0.5], view, &options);
        mesh.materials[0].metallic_texture = None;
        let without_map = shade(&mesh, 0, normal, [0.5, 0.5], view, &options);
        // 默认金属度为 0 时，金属度贴图也不能被默认系数乘没。
        assert!(with_map[0] > without_map[0] + 0.01, "金属度贴图没有覆盖默认值：{with_map:?} vs {without_map:?}");
    }

    #[test]
    fn renders_something_for_a_closed_mesh() {
        let mesh = sphere(24, 12);
        let bounds = mesh.bounds();
        let options = RenderOptions {
            width: 96,
            height: 96,
            camera: Camera::fit(&bounds),
            mode: DisplayMode::Pbr,
            environment: None,
            env_background: false,
            background: [22, 23, 26],
            ground: true,
            exposure: 1.0,
            tuning: Default::default(),
        };
        let image = render(&mesh, &options);
        assert_eq!(image.dimensions(), (96, 96));
        // 画面里得有和背景不同的像素，否则就是什么都没画上去。
        let background = [22u8, 23, 26];
        let painted = image
            .pixels()
            .filter(|p| p.0[0..3] != background)
            .count();
        assert!(painted > 500, "只画了 {painted} 个像素？");
    }

    /// 量一下 CPU 软光栅的单帧开销 —— GPU 路径（`cubby::model_gl`）是用来替它的。
    /// 手动跑：`cargo test --release -p serpent-model -- --ignored --nocapture`
    #[test]
    #[ignore = "性能测量，不进常规测试"]
    fn cpu_render_cost() {
        let mesh = sphere(220, 120);
        let bounds = mesh.bounds();
        let options = RenderOptions {
            width: 1024,
            height: 700,
            camera: Camera::fit(&bounds),
            mode: DisplayMode::Pbr,
            environment: None,
            env_background: false,
            background: [22, 23, 26],
            ground: true,
            exposure: 1.0,
            tuning: Default::default(),
        };
        let _ = render(&mesh, &options); // 预热
        let rounds = 5;
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            let _ = render(&mesh, &options);
        }
        let per = start.elapsed().as_secs_f64() / rounds as f64;
        println!(
            "CPU 软光栅：{} 三角形 · 1024×700 → {:.1} ms/帧（{:.1} fps）",
            mesh.triangles.len(),
            per * 1000.0,
            1.0 / per
        );
    }
}
