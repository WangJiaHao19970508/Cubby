//! 三维网格的数据结构：位置 / 法线 / UV / 三角面 + 材质 + 贴图。
//!
//! 各加载器（OBJ/STL/glTF/GLB/FBX）都归一到这个结构；渲染器只认它。

/// 一张 RGBA8 贴图，行主序。
#[derive(Clone, Debug)]
pub struct Texture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Texture {
    /// UV 检查器棋盘格：明暗交错的方格 + 细网格线，用来看 UV 拉伸/重叠。
    /// 采样走 REPEAT，所以一张 512×512 的图铺在 [0,1] UV 上正好是 8×8 格。
    pub fn uv_checker(cells: u32) -> Texture {
        let size = 512u32;
        let cells = cells.max(1);
        let cell = size / cells;
        let mut pixels = vec![0u8; (size * size * 4) as usize];
        for y in 0..size {
            for x in 0..size {
                let cx = x / cell;
                let cy = y / cell;
                let dark = (cx + cy) % 2 == 0;
                let mut rgb = if dark { [48u8, 52, 58] } else { [214u8, 218, 224] };
                // 格子边缘画 2px 网格线。
                if x % cell < 2 || y % cell < 2 { rgb = [206, 74, 62]; }
                let i = ((y * size + x) * 4) as usize;
                pixels[i] = rgb[0];
                pixels[i + 1] = rgb[1];
                pixels[i + 2] = rgb[2];
                pixels[i + 3] = 255;
            }
        }
        Texture { width: size, height: size, pixels }
    }

    /// 双线性采样，`u`/`v` 为任意浮点（自动 REPEAT）。
    pub fn sample(&self, u: f32, v: f32) -> [f32; 3] {
        if self.width == 0 || self.height == 0 || self.pixels.is_empty() {
            return [1.0, 1.0, 1.0];
        }
        let wrap = |x: f32, n: u32| {
            let t = x - x.floor();
            let s = t * n as f32 - 0.5;
            (s, s.fract() + if s < 0.0 { 1.0 } else { 0.0 })
        };
        let (u, fu) = wrap(u, self.width);
        let (v, fv) = wrap(v, self.height);
        let x0 = u.floor() as u32;
        let y0 = v.floor() as u32;
        let x1 = (x0 + 1) % self.width;
        let y1 = (y0 + 1) % self.height;
        let texel = |x: u32, y: u32| -> [f32; 3] {
            let i = ((y * self.width + x) * 4) as usize;
            if i + 2 >= self.pixels.len() {
                return [1.0, 1.0, 1.0];
            }
            [
                self.pixels[i] as f32 / 255.0,
                self.pixels[i + 1] as f32 / 255.0,
                self.pixels[i + 2] as f32 / 255.0,
            ]
        };
        let c00 = texel(x0, y0);
        let c10 = texel(x1, y0);
        let c01 = texel(x0, y1);
        let c11 = texel(x1, y1);
        let mut out = [0.0f32; 3];
        for k in 0..3 {
            let top = c00[k] * (1.0 - fu) + c10[k] * fu;
            let bottom = c01[k] * (1.0 - fu) + c11[k] * fu;
            out[k] = top * (1.0 - fv) + bottom * fv;
        }
        out
    }
}

/// 一个材质（PBR 金属度-粗糙度的子集）。
#[derive(Clone, Debug)]
pub struct Material {
    pub name: String,
    pub base_color: [f32; 4],
    pub metallic: f32,
    pub roughness: f32,
    pub texture: Option<Texture>,
    pub normal: Option<Texture>,
    pub roughness_texture: Option<Texture>,
    pub metallic_texture: Option<Texture>,
    pub occlusion: Option<Texture>,
    pub emissive: Option<Texture>,
}

impl Default for Material {
    fn default() -> Self {
        Self {
            name: String::new(),
            base_color: [0.8, 0.8, 0.8, 1.0],
            metallic: 0.0,
            roughness: 0.6,
            texture: None,
            normal: None,
            roughness_texture: None,
            metallic_texture: None,
            occlusion: None,
            emissive: None,
        }
    }
}

/// 一个贴图槽的目录信息（给「贴图」检查面板用）。
///
/// 像素仍在 `Material` 里，这里只记名字 / 通道 / 尺寸，避免面板为了列一张表
/// 去翻遍所有材质的贴图指针。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextureSlot {
    /// 贴图来源名：内嵌 glTF 图用 `image.N` / URI，外部扫描图用文件名。
    pub name: String,
    /// 通道名：`Base Color` / `Normal` / `Roughness` / `Metallic` / `Occlusion` / `Emissive`。
    pub channel: &'static str,
    /// 使用它的材质名（可能多个材质共用一张，取第一个）。
    pub material: String,
    pub width: u32,
    pub height: u32,
}

/// 一个形态键（morph target / shape key / blend shape）：相对基础顶点的一组位移。
///
/// 与 yw-look 的形态键面板对应：`deltas[i]` 是基础 `positions[i]` 的增量，
/// `weight` 是 0..1 的当前强度。动画轨道可以按时间改权重，用户也可以手动覆盖。
#[derive(Clone, Debug)]
pub struct MorphTarget {
    pub name: String,
    /// 与基础网格顶点一一对应的位置位移。
    pub deltas: Vec<[f32; 3]>,
    /// 当前权重（0..=1）。默认 0（不变形）。
    pub weight: f32,
}

/// 三角形网格。
#[derive(Clone, Debug)]
pub struct Mesh {
    /// 进程内唯一编号。
    ///
    /// GPU 渲染器按它缓存顶点缓冲 —— **不能拿地址当键**：上一个模型释放之后，
    /// 新模型完全可能被分到同一块内存，缓存就会画成上一个模型的形状。
    pub id: u64,
    pub positions: Vec<[f32; 3]>,
    /// 与 `positions` 一一对应；为空表示没有法线（渲染时按面算法线）。
    pub normals: Vec<[f32; 3]>,
    /// 与 `positions` 一一对应；为空表示没有 UV。
    pub uvs: Vec<[f32; 2]>,
    pub triangles: Vec<[u32; 3]>,
    /// 每个三角面的材质下标；`u32::MAX` 表示无材质。
    pub tri_material: Vec<u32>,
    pub materials: Vec<Material>,
    /// 加载 / 检查阶段发现的问题（缺贴图、不支持的特性等）。
    ///
    /// 对标 yw-look 的 warnings：「进 DCC 之前先知道哪里不对」。只在加载时算一次，
    /// 不参与渲染。
    pub warnings: Vec<String>,
    /// 贴图清单，按材质槽展开（同一张图挂在多个材质上会重复列，带材质名区分）。
    pub texture_slots: Vec<TextureSlot>,
    /// 粗略 draw call：按材质分组，相邻同材质的面算一次。
    pub draw_calls: usize,
    /// 动画数据（节点层级 / 骨骼 / 片段），没有动画时为 None。
    pub armature: Option<crate::anim::Armature>,
    /// 形态键（glTF morph targets / USD blend shapes / FBX shape keys）。
    /// 每项长度与 `positions` 一致，权重可手动或由动画轨道驱动。
    pub morphs: Vec<MorphTarget>,
}

/// 下一个可用的网格编号。
static NEXT_MESH_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Default for Mesh {
    fn default() -> Self {
        Self {
            id: NEXT_MESH_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            positions: Vec::new(),
            normals: Vec::new(),
            uvs: Vec::new(),
            triangles: Vec::new(),
            tri_material: Vec::new(),
            materials: Vec::new(),
            warnings: Vec::new(),
            texture_slots: Vec::new(),
            draw_calls: 0,
            armature: None,
            morphs: Vec::new(),
        }
    }
}

impl Mesh {
    pub fn face_count(&self) -> usize {
        self.triangles.len()
    }

    pub fn vertex_count(&self) -> usize {
        self.positions.len()
    }

    pub fn has_normals(&self) -> bool {
        self.normals.len() == self.positions.len() && !self.normals.is_empty()
    }

    pub fn has_uvs(&self) -> bool {
        self.uvs.len() == self.positions.len() && !self.uvs.is_empty()
    }

    /// 外部 PBR 输入改变后，GPU 必须重建材质绑定（几何可复用，但不能沿用旧贴图）。
    pub fn touch(&mut self) { self.id = NEXT_MESH_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }

    pub fn material_of(&self, triangle: usize) -> Option<&Material> {
        let index = *self.tri_material.get(triangle)?;
        if index == u32::MAX {
            None
        } else {
            self.materials.get(index as usize)
        }
    }

    /// 包围盒；空网格返回全 0。
    pub fn bounds(&self) -> Bounds {
        let mut bounds = Bounds {
            min: [f32::MAX; 3],
            max: [f32::MIN; 3],
        };
        let mut any = false;
        for p in &self.positions {
            if !p.iter().all(|c| c.is_finite()) {
                continue;
            }
            any = true;
            for i in 0..3 {
                bounds.min[i] = bounds.min[i].min(p[i]);
                bounds.max[i] = bounds.max[i].max(p[i]);
            }
        }
        if !any {
            Bounds { min: [0.0; 3], max: [0.0; 3] }
        } else {
            bounds
        }
    }

    pub fn stats(&self) -> Stats {
        let textures = self
            .materials
            .iter()
            .filter(|m| m.texture.is_some() || m.normal.is_some() || m.roughness_texture.is_some() || m.metallic_texture.is_some() || m.occlusion.is_some() || m.emissive.is_some())
            .count();
        Stats {
            triangles: self.triangles.len(),
            vertices: self.positions.len(),
            materials: self.materials.len(),
            textures,
        }
    }

    /// 填充贴图清单与 draw call 估算。加载完成后调一次；外部贴图后补时也要重算。
    pub fn analyze(&mut self) {
        self.texture_slots.clear();
        let channels: [(&'static str, fn(&Material) -> Option<&Texture>); 6] = [
            ("Base Color", |m| m.texture.as_ref()),
            ("Normal", |m| m.normal.as_ref()),
            ("Roughness", |m| m.roughness_texture.as_ref()),
            ("Metallic", |m| m.metallic_texture.as_ref()),
            ("Occlusion", |m| m.occlusion.as_ref()),
            ("Emissive", |m| m.emissive.as_ref()),
        ];
        for (index, material) in self.materials.iter().enumerate() {
            for (channel, pick) in channels {
                if let Some(texture) = pick(material) {
                    self.texture_slots.push(TextureSlot {
                        // 没有独立文件名时退化为「材质 N · 通道」，面板里仍可点开看像素。
                        name: if material.name.is_empty() { format!("材质 {index}") } else { material.name.clone() },
                        channel,
                        material: material.name.clone(),
                        width: texture.width,
                        height: texture.height,
                    });
                }
            }
        }
        let mut calls = 0usize;
        let mut last = u32::MAX;
        for (index, material) in self.tri_material.iter().enumerate() {
            if index == 0 || *material != last { calls += 1; }
            last = *material;
        }
        self.draw_calls = calls;
    }

    /// 重新收集警告（贴图后补 / 外部贴图加载后调用）。
    pub fn refresh_warnings(&mut self) {
        self.warnings.clear();
        if self.triangles.is_empty() { self.warnings.push("模型里没有三角面".into()); }
        if !self.has_normals() { self.warnings.push("模型未提供法线，已按面法线补齐".into()); }
        if !self.has_uvs() {
            self.warnings.push("没有 UV：贴图不会显示，材质参数仍可调".into());
        }
        let missing = self.materials.iter().filter(|m| {
            m.texture.is_none() && m.normal.is_none() && m.roughness_texture.is_none()
                && m.metallic_texture.is_none() && m.occlusion.is_none() && m.emissive.is_none()
        }).count();
        if missing > 0 && self.materials.len() > 0 {
            self.warnings.push(format!("{missing} 个材质没有贴图（可用同目录图片补齐）"));
        }
        if self.materials.is_empty() && !self.triangles.is_empty() {
            self.warnings.push("没有材质，使用默认外观".into());
        }
    }

    /// 生成一份「按材质显隐过滤 + 可选 UV 棋盘格覆盖」的渲染副本。
    ///
    /// `hidden` 是要隐藏的材质下标集合（被隐藏材质的三角面从副本里剔除）；
    /// `uv_checker=true` 时把每个材质的基色贴图换成棋盘格，方便看 UV 拉伸/重叠。
    /// 原网格不变；仅用于查看器渲染，不影响资源数据。
    pub fn inspection_view(&self, hidden: &[u32], uv_checker: bool) -> Mesh {
        let mut out = self.clone();
        if !hidden.is_empty() {
            let keep: Vec<usize> = (0..self.triangles.len())
                .filter(|&i| {
                    let mat = self.tri_material.get(i).copied().unwrap_or(u32::MAX);
                    !hidden.contains(&mat)
                })
                .collect();
            out.triangles = keep.iter().map(|&i| self.triangles[i]).collect();
            out.tri_material = keep.iter().map(|&i| self.tri_material[i]).collect();
        }
        if uv_checker {
            let checker = Texture::uv_checker(8);
            for material in &mut out.materials {
                material.texture = Some(checker.clone());
                // 棋盘格不该被法线/粗糙贴图干扰，清掉它们的采样。
                material.normal = None;
                material.roughness_texture = None;
                material.metallic_texture = None;
                material.occlusion = None;
                material.emissive = None;
                material.base_color = [1.0, 1.0, 1.0, 1.0];
            }
        }
        out.touch();
        out
    }

    /// 按当前形态键权重算出变形后的顶点位置（不动原网格）。
    /// 只叠加位移，法线随后由调用方按需要重算；动画姿态与形态键可叠加。
    pub fn morphed_positions(&self) -> Vec<[f32; 3]> {
        let mut out = self.positions.clone();
        for morph in &self.morphs {
            let w = morph.weight;
            if w.abs() < 1e-6 { continue; }
            for (pos, delta) in out.iter_mut().zip(morph.deltas.iter()) {
                pos[0] += delta[0] * w;
                pos[1] += delta[1] * w;
                pos[2] += delta[2] * w;
            }
        }
        out
    }

    /// 缺法线时按面积加权补齐（平滑法线）。
    pub fn ensure_normals(&mut self) {
        if self.has_normals() || self.positions.is_empty() {
            return;
        }
        let mut normals = vec![[0.0f32; 3]; self.positions.len()];
        for tri in &self.triangles {
            let (Some(a), Some(b), Some(c)) = (
                self.positions.get(tri[0] as usize),
                self.positions.get(tri[1] as usize),
                self.positions.get(tri[2] as usize),
            ) else {
                continue;
            };
            let n = face_normal(a, b, c);
            for &idx in tri {
                if let Some(slot) = normals.get_mut(idx as usize) {
                    slot[0] += n[0];
                    slot[1] += n[1];
                    slot[2] += n[2];
                }
            }
        }
        for n in &mut normals {
            *n = normalize(*n);
        }
        self.normals = normals;
    }
}

/// 面法线（未归一化的叉积）。
pub fn face_normal(a: &[f32; 3], b: &[f32; 3], c: &[f32; 3]) -> [f32; 3] {
    let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
    [
        u[1] * v[2] - u[2] * v[1],
        u[2] * v[0] - u[0] * v[2],
        u[0] * v[1] - u[1] * v[0],
    ]
}

pub fn normalize(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len <= 1e-12 {
        [0.0, 1.0, 0.0]
    } else {
        [v[0] / len, v[1] / len, v[2] / len]
    }
}

pub fn dot(a: [f32; 3], b: [f32; 3]) -> f32 { a[0] * b[0] + a[1] * b[1] + a[2] * b[2] }
pub fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl Bounds {
    pub fn center(&self) -> [f32; 3] {
        [
            (self.min[0] + self.max[0]) * 0.5,
            (self.min[1] + self.max[1]) * 0.5,
            (self.min[2] + self.max[2]) * 0.5,
        ]
    }

    pub fn size(&self) -> [f32; 3] {
        [
            self.max[0] - self.min[0],
            self.max[1] - self.min[1],
            self.max[2] - self.min[2],
        ]
    }

    /// 包围球半径。
    pub fn radius(&self) -> f32 {
        let s = self.size();
        (s[0] * s[0] + s[1] * s[1] + s[2] * s[2]).sqrt() * 0.5
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub triangles: usize,
    pub vertices: usize,
    pub materials: usize,
    pub textures: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_mesh() -> Mesh {
        let mut mesh = Mesh::default();
        mesh.positions = vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [1., 1., 0.]];
        mesh.triangles = vec![[0, 1, 2], [1, 3, 2]];
        mesh.tri_material = vec![0, 1];
        mesh.materials = vec![Material::default(), Material::default()];
        mesh
    }

    #[test]
    fn inspection_view_hides_selected_material() {
        let mesh = sample_mesh();
        let view = mesh.inspection_view(&[1], false);
        assert_eq!(view.triangles.len(), 1);
        assert_eq!(view.tri_material, vec![0]);
        assert_eq!(mesh.triangles.len(), 2, "原网格不变");
    }

    #[test]
    fn inspection_view_applies_uv_checker_to_all_materials() {
        let mesh = sample_mesh();
        let view = mesh.inspection_view(&[], true);
        assert!(view.materials.iter().all(|m| m.texture.is_some()));
        assert!(view.materials.iter().all(|m| m.normal.is_none()));
        assert!(mesh.materials[0].texture.is_none(), "原材质贴图不变");
    }

    #[test]
    fn uv_checker_has_alternating_cells() {
        let tex = Texture::uv_checker(8);
        assert_eq!(tex.width, 512);
        // 8 格 → 每格 64px。(0,0) 是暗格，(64,0) 是亮格。
        let at = |x, y| {
            let i = ((y * tex.width + x) * 4) as usize;
            tex.pixels[i]
        };
        assert!(at(10, 10) < 100, "暗格");
        assert!(at(74, 10) > 150, "亮格");
    }
}
