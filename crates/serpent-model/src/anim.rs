//! 模型动画：节点层级 + 蒙皮 + 关键帧轨道。
//!
//! 加载时把 glTF 的节点树、骨骼（joints / inverse bind matrices / 顶点权重）
//! 和动画通道拷进这一套与格式无关的结构；渲染器只认它。
//!
//! 顶点权重按「角」存（和 `Mesh::positions` 一一对应）：一个顶点最多 4 根骨骼，
//! 权重已经归一化。CPU 侧按当前时间算出每根骨骼的世界矩阵，再做
//! `sum(w_i * joint_i * inverse_bind_i * p)` 得到变形后的顶点。

use crate::mesh::Mesh;

/// 一个节点的局部变换（TRS）。glTF 用四元数，FBX 后面转成四元数再填进来。
#[derive(Clone, Debug, PartialEq)]
pub struct Transform {
    pub translation: [f32; 3],
    /// xyzw。
    pub rotation: [f32; 4],
    pub scale: [f32; 3],
}

impl Default for Transform {
    fn default() -> Self {
        Self {
            translation: [0.; 3],
            rotation: [0., 0., 0., 1.],
            scale: [1.; 3],
        }
    }
}

impl Transform {
    pub fn matrix(&self) -> Mat4 {
        let [x, y, z, w] = self.rotation;
        let (xx, yy, zz) = (x * x, y * y, z * z);
        let (xy, xz, yz) = (x * y, x * z, y * z);
        let (wx, wy, wz) = (w * x, w * y, w * z);
        let mut m = Mat4::identity();
        m.0[0] = (1. - 2. * (yy + zz)) * self.scale[0];
        m.0[1] = (2. * (xy + wz)) * self.scale[0];
        m.0[2] = (2. * (xz - wy)) * self.scale[0];
        m.0[4] = (2. * (xy - wz)) * self.scale[1];
        m.0[5] = (1. - 2. * (xx + zz)) * self.scale[1];
        m.0[6] = (2. * (yz + wx)) * self.scale[1];
        m.0[8] = (2. * (xz + wy)) * self.scale[2];
        m.0[9] = (2. * (yz - wx)) * self.scale[2];
        m.0[10] = (1. - 2. * (xx + yy)) * self.scale[2];
        m.0[12] = self.translation[0];
        m.0[13] = self.translation[1];
        m.0[14] = self.translation[2];
        m
    }
}

/// 行主序 4×4，和 `load.rs` 里的 `Mat4` 同布局（列 3 是平移）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mat4(pub [f32; 16]);

impl Mat4 {
    pub fn identity() -> Self { Self([
        1., 0., 0., 0.,
        0., 1., 0., 0.,
        0., 0., 1., 0.,
        0., 0., 0., 1.,
    ]) }

    /// 行向量约定：`out = self * rhs`，`out[col*4+row] = Σ self[k*4+row] * rhs[col*4+k]`。
    pub fn mul(self, rhs: &Mat4) -> Mat4 {
        let mut out = [0f32; 16];
        for col in 0..4 {
            for row in 0..4 {
                let mut sum = 0f32;
                for k in 0..4 {
                    sum += self.0[k * 4 + row] * rhs.0[col * 4 + k];
                }
                out[col * 4 + row] = sum;
            }
        }
        Mat4(out)
    }

    pub fn transform_point(self, p: [f32; 3]) -> [f32; 3] {
        let m = &self.0;
        [
            m[0] * p[0] + m[4] * p[1] + m[8] * p[2] + m[12],
            m[1] * p[0] + m[5] * p[1] + m[9] * p[2] + m[13],
            m[2] * p[0] + m[6] * p[1] + m[10] * p[2] + m[14],
        ]
    }

    pub fn transform_dir(self, p: [f32; 3]) -> [f32; 3] {
        let m = &self.0;
        [
            m[0] * p[0] + m[4] * p[1] + m[8] * p[2],
            m[1] * p[0] + m[5] * p[1] + m[9] * p[2],
            m[2] * p[0] + m[6] * p[1] + m[10] * p[2],
        ]
    }

    /// 一般 4×4 逆矩阵（高斯-约当消元）。奇异矩阵返回 `None`。
    ///
    /// 给 BVH 这类只有节点偏移、没有 glTF inverse-bind 数据的数据源生成绑定矩阵。
    pub fn inverse(&self) -> Option<Mat4> {
        let n = 4usize;
        let mut a = [[0f32; 8]; 4];
        for r in 0..n {
            for c in 0..n { a[r][c] = self.0[c * 4 + r]; }
            a[r][n + r] = 1.0;
        }
        for col in 0..n {
            let mut pivot = col;
            for r in col + 1..n {
                if a[r][col].abs() > a[pivot][col].abs() { pivot = r; }
            }
            if a[pivot][col].abs() < 1e-9 { return None; }
            a.swap(col, pivot);
            let inv = 1.0 / a[col][col];
            for c in 0..2 * n { a[col][c] *= inv; }
            for r in 0..n {
                if r == col { continue; }
                let factor = a[r][col];
                if factor == 0.0 { continue; }
                for c in 0..2 * n { a[r][c] -= factor * a[col][c]; }
            }
        }
        let mut out = [0f32; 16];
        for r in 0..n {
            for c in 0..n { out[c * 4 + r] = a[r][n + c]; }
        }
        Some(Mat4(out))
    }
}

/// 场景节点。动画通道按 `index` 寻址（glTF 的 node index）。
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub name: String,
    pub parent: Option<usize>,
    pub transform: Transform,
}

/// 一个顶点绑定的骨骼与权重。索引是 `Skin::joints` 里的下标。
#[derive(Clone, Debug, PartialEq)]
pub struct SkinWeight {
    pub joints: [u32; 4],
    pub weights: [f32; 4],
}

impl Default for SkinWeight {
    fn default() -> Self {
        Self { joints: [0; 4], weights: [0.; 4] }
    }
}

/// 骨架：骨骼对应的节点索引 + 绑定矩阵。
#[derive(Clone, Debug, PartialEq)]
pub struct Skin {
    /// `joints[i]` 是 `Armature::nodes` 的下标。
    pub joints: Vec<usize>,
    /// 与 `joints` 一一对应，行主序 4×4。
    pub inverse_bind: Vec<Mat4>,
}

/// 一条关键帧轨道（目标节点 + 属性）。
#[derive(Clone, Debug, PartialEq)]
pub enum Track {
    Translation { node: usize, frames: Vec<(f32, [f32; 3])> },
    Rotation { node: usize, frames: Vec<(f32, [f32; 4])> },
    Scale { node: usize, frames: Vec<(f32, [f32; 3])> },
    /// 形态键权重动画。`node` 是携带 morph 的网格节点；`frames` 每个时间点
    /// 给出该节点所有形态键的权重（顺序与 `Mesh::morphs` 一致）。
    MorphWeights { node: usize, frames: Vec<(f32, Vec<f32>)> },
}

impl Track {
    pub fn node(&self) -> usize {
        match self {
            Track::Translation { node, .. } | Track::Rotation { node, .. }
            | Track::Scale { node, .. } | Track::MorphWeights { node, .. } => *node,
        }
    }
}

/// 一个动画片段。
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub name: String,
    /// 秒。
    pub duration: f32,
    pub tracks: Vec<Track>,
    /// 资产自带帧率；没有可靠帧率信息时为 `None`，查看器回退到 24fps。
    ///
    /// yw-look 0.5.1 起按文件自身帧率显示帧号/逐帧，这里保留推断结果，
    /// 让 UI 不用猜格式（USD/FBX/BVH 以后也能填同一个字段）。
    pub fps: Option<f32>,
}

/// 从关键帧时间推断帧率（秒 → fps）。
///
/// 取相邻关键帧间隔的中位数，再吸附到常见帧率；间隔全为 0 / 只有一帧时返回
/// `None`。glTF 没有帧率元数据，只能这样推断；有元数据的格式会直接填 `fps`。
pub fn infer_fps(times: &[f32]) -> Option<f32> {
    let mut sorted: Vec<f32> = times.iter().copied().filter(|t| t.is_finite()).collect();
    if sorted.len() < 2 { return None; }
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut deltas = Vec::new();
    for pair in sorted.windows(2) {
        let delta = pair[1] - pair[0];
        if delta > 1e-5 { deltas.push(delta); }
    }
    if deltas.is_empty() { return None; }
    deltas.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = deltas[deltas.len() / 2];
    let raw = 1.0 / median;
    const COMMON: [f32; 16] = [
        1.0, 2.0, 6.0, 10.0, 12.0, 15.0, 20.0, 24.0,
        25.0, 30.0, 48.0, 50.0, 60.0, 90.0, 100.0, 120.0,
    ];
    for candidate in COMMON {
        if (raw - candidate).abs() <= (candidate * 0.02).max(0.01) {
            return Some(candidate);
        }
    }
    Some(raw.round().clamp(1.0, 240.0))
}

/// 与格式无关的动画数据。挂在 `Mesh` 上，没有动画的模型为 `None`。
#[derive(Clone, Debug, PartialEq)]
pub struct Armature {
    pub nodes: Vec<Node>,
    pub skins: Vec<Skin>,
    /// `weights[i]` 对应 `Mesh::positions[i]`；空表示这份顶点没有蒙皮。
    pub weights: Vec<SkinWeight>,
    /// `vertex_skin[i]` 指向 `skins` 的下标；`u32::MAX` 表示无骨骼。
    pub vertex_skin: Vec<u32>,
    pub clips: Vec<Clip>,
}

impl Armature {
    pub fn has_skin(&self) -> bool {
        !self.weights.is_empty() && !self.skins.is_empty()
    }

    /// 采样第 `clip` 个片段在 `t` 秒时每个节点的局部变换。
    pub fn sample(&self, clip: usize, t: f32) -> Vec<Transform> {
        let mut out: Vec<Transform> = self.nodes.iter().map(|n| n.transform.clone()).collect();
        let Some(clip) = self.clips.get(clip) else { return out };
        for track in &clip.tracks {
            let node = track.node();
            if node >= out.len() { continue; }
            let target = &mut out[node];
            match track {
                Track::Translation { frames, .. } => {
                    if let Some(value) = sample_vec3(frames, t) { target.translation = value; }
                }
                Track::Rotation { frames, .. } => {
                    if let Some(value) = sample_quat(frames, t) { target.rotation = normalize_quat(value); }
                }
                Track::Scale { frames, .. } => {
                    if let Some(value) = sample_vec3(frames, t) { target.scale = value; }
                }
                // 形态键由 sample_morph_weights 单独处理，这里不改节点 TRS。
                Track::MorphWeights { .. } => {}
            }
        }
        out
    }

    /// 采样第 `clip` 个片段在 `t` 秒时的形态键权重。
    ///
    /// 返回 `None` 表示这条片段没有形态键轨道（调用方应保留手动权重）。
    /// 多个 morph 轨道（多网格）时对每个形态键下标取各轨道的权重，
    /// 下标越界的轨道忽略。
    pub fn sample_morph_weights(&self, clip: usize, t: f32) -> Option<Vec<f32>> {
        let clip = self.clips.get(clip)?;
        let mut result: Option<Vec<f32>> = None;
        for track in &clip.tracks {
            let Track::MorphWeights { frames, .. } = track else { continue };
            let Some(values) = sample_weights(frames, t) else { continue };
            let out = result.get_or_insert_with(|| vec![0.0; values.len()]);
            if out.len() < values.len() { out.resize(values.len(), 0.0); }
            for (slot, weight) in values.iter().enumerate() {
                out[slot] = *weight;
            }
        }
        result
    }

    /// 算出每根骨骼的世界矩阵（节点全局 = parent.global * local）。
    pub fn joint_matrices(&self, local: &[Transform]) -> Vec<Mat4> {
        let mut globals: Vec<Mat4> = vec![Mat4::identity(); self.nodes.len()];
        for (index, node) in self.nodes.iter().enumerate() {
            let own = local.get(index).unwrap_or(&node.transform).matrix();
            globals[index] = match node.parent {
                Some(parent) if parent < globals.len() => globals[parent].mul(&own),
                _ => own,
            };
        }
        // result 的下标是「skin 内序号」，要和 inverse_bind 对齐。
        // 只支持第一套 skin 做蒙皮（glTF 里同屏多 skin 极罕见）。
        let mut result = Vec::new();
        if let Some(skin) = self.skins.first() {
            for &joint in &skin.joints {
                result.push(globals.get(joint).copied().unwrap_or(Mat4::identity()));
            }
        }
        result
    }

    /// 骨骼辅助线：每根骨骼 = 父节点原点 → 子节点原点（当前帧姿态）。
    /// 没有节点层级时返回空，界面会跳过辅助绘制。
    pub fn bone_segments(&self, local: &[Transform]) -> Vec<([f32; 3], [f32; 3])> {
        let mut globals: Vec<Mat4> = vec![Mat4::identity(); self.nodes.len()];
        for (index, node) in self.nodes.iter().enumerate() {
            let own = local.get(index).unwrap_or(&node.transform).matrix();
            globals[index] = match node.parent {
                Some(parent) if parent < globals.len() => globals[parent].mul(&own),
                _ => own,
            };
        }
        let origin = |m: &Mat4| -> [f32; 3] {
            [m.0[12], m.0[13], m.0[14]]
        };
        let mut out = Vec::new();
        for (index, node) in self.nodes.iter().enumerate() {
            if let Some(parent) = node.parent {
                if let (Some(a), Some(b)) = (globals.get(parent), globals.get(index)) {
                    out.push((origin(a), origin(b)));
                }
            }
        }
        out
    }

    /// 当前帧姿态下每个节点的世界原点 + 名字 + 深度（父链长度）。
    ///
    /// 骨骼辅助标签和层级面板共用这一份结果，保证「画面上的字」和「侧栏的树」
    /// 指向同一个节点。深度用于界面缩进。
    pub fn node_positions(&self, local: &[Transform]) -> Vec<([f32; 3], String, usize)> {
        let mut globals: Vec<Mat4> = vec![Mat4::identity(); self.nodes.len()];
        let mut depths: Vec<usize> = vec![0; self.nodes.len()];
        for (index, node) in self.nodes.iter().enumerate() {
            let own = local.get(index).unwrap_or(&node.transform).matrix();
            if let Some(parent) = node.parent {
                if parent < globals.len() {
                    globals[index] = globals[parent].mul(&own);
                    depths[index] = depths[parent] + 1;
                    continue;
                }
            }
            globals[index] = own;
        }
        self.nodes.iter().enumerate().map(|(index, node)| {
            let m = globals[index];
            ([m.0[12], m.0[13], m.0[14]], node.name.clone(), depths[index])
        }).collect()
    }

    /// 对一份网格做蒙皮变形，返回新的顶点 / 法线。不会修改原网格。
    pub fn deform(&self, mesh: &Mesh, joint_matrices: &[Mat4]) -> (Vec<[f32; 3]>, Vec<[f32; 3]>) {
        let mut positions = mesh.positions.clone();
        let mut normals = mesh.normals.clone();
        let Some(skin) = self.skins.first() else { return (positions, normals) };
        for (index, position) in positions.iter_mut().enumerate() {
            let Some(weight) = self.weights.get(index) else { continue };
            if self.vertex_skin.get(index).copied().unwrap_or(u32::MAX) != 0 { continue; }
            let mut sum = [0f32; 3];
            let mut norm = [0f32; 3];
            let mut total = 0f32;
            for slot in 0..4 {
                let w = weight.weights[slot];
                if w <= 0. { continue; }
                let joint = weight.joints[slot] as usize;
                let Some(joint_mat) = joint_matrices.get(joint) else { continue };
                let Some(inv) = skin.inverse_bind.get(joint) else { continue };
                let matrix = joint_mat.mul(inv);
                let p = matrix.transform_point(*position);
                sum[0] += p[0] * w; sum[1] += p[1] * w; sum[2] += p[2] * w;
                if let Some(n) = normals.get(index) {
                    let nn = matrix.transform_dir(*n);
                    norm[0] += nn[0] * w; norm[1] += nn[1] * w; norm[2] += nn[2] * w;
                }
                total += w;
            }
            if total > 1e-6 {
                *position = [sum[0] / total, sum[1] / total, sum[2] / total];
                if let Some(n) = normals.get_mut(index) {
                    let len = (norm[0] * norm[0] + norm[1] * norm[1] + norm[2] * norm[2]).sqrt();
                    if len > 1e-6 { *n = [norm[0] / len, norm[1] / len, norm[2] / len]; }
                }
            }
        }
        (positions, normals)
    }
}

fn sample_vec3(frames: &[(f32, [f32; 3])], t: f32) -> Option<[f32; 3]> {
    if frames.is_empty() { return None; }
    if t <= frames[0].0 { return Some(frames[0].1); }
    let last = frames[frames.len() - 1];
    if t >= last.0 { return Some(last.1); }
    for pair in frames.windows(2) {
        let (t0, a) = pair[0];
        let (t1, b) = pair[1];
        if t >= t0 && t <= t1 {
            let f = if t1 > t0 { (t - t0) / (t1 - t0) } else { 0. };
            return Some([a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f, a[2] + (b[2] - a[2]) * f]);
        }
    }
    Some(last.1)
}

fn sample_quat(frames: &[(f32, [f32; 4])], t: f32) -> Option<[f32; 4]> {
    if frames.is_empty() { return None; }
    if t <= frames[0].0 { return Some(frames[0].1); }
    let last = frames[frames.len() - 1];
    if t >= last.0 { return Some(last.1); }
    for pair in frames.windows(2) {
        let (t0, a) = pair[0];
        let (t1, b) = pair[1];
        if t >= t0 && t <= t1 {
            let mut f = if t1 > t0 { (t - t0) / (t1 - t0) } else { 0. };
            // 走最短弧：四元数 q 和 -q 表示同一个旋转。
            let dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
            let (a, b) = if dot < 0. { (a, [-b[0], -b[1], -b[2], -b[3]]) } else { (a, b) };
            if f < 0. { f = 0.; } else if f > 1. { f = 1.; }
            return Some([
                a[0] + (b[0] - a[0]) * f,
                a[1] + (b[1] - a[1]) * f,
                a[2] + (b[2] - a[2]) * f,
                a[3] + (b[3] - a[3]) * f,
            ]);
        }
    }
    Some(last.1)
}

/// 形态键权重采样：逐通道线性插值（权重是标量，不需要最短弧）。
fn sample_weights(frames: &[(f32, Vec<f32>)], t: f32) -> Option<Vec<f32>> {
    if frames.is_empty() { return None; }
    if t <= frames[0].0 { return Some(frames[0].1.clone()); }
    let last = &frames[frames.len() - 1];
    if t >= last.0 { return Some(last.1.clone()); }
    for pair in frames.windows(2) {
        let (t0, a) = &pair[0];
        let (t1, b) = &pair[1];
        if t >= *t0 && t <= *t1 {
            let f = if *t1 > *t0 { (t - *t0) / (*t1 - *t0) } else { 0. };
            let n = a.len().min(b.len());
            return Some((0..n).map(|i| a[i] + (b[i] - a[i]) * f).collect());
        }
    }
    Some(last.1.clone())
}

fn normalize_quat(q: [f32; 4]) -> [f32; 4] {
    let len = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if len <= 1e-8 { return [0., 0., 0., 1.]; }
    [q[0] / len, q[1] / len, q[2] / len, q[3] / len]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mat4_mul_matches_column_major_translation_convention() {
        // T(1,2,3) * p(4,5,6) = (5,7,9)。
        let mut t = Mat4::identity();
        t.0[12] = 1.; t.0[13] = 2.; t.0[14] = 3.;
        assert_eq!(t.transform_point([4., 5., 6.]), [5., 7., 9.]);
        let combined = t.mul(&t);
        assert_eq!(combined.transform_point([0., 0., 0.]), [2., 4., 6.]);
    }

    #[test]
    fn translation_track_interpolates_and_clamps() {
        let frames = vec![(0., [0., 0., 0.]), (2., [10., 20., 30.])];
        assert_eq!(sample_vec3(&frames, -1.), Some([0., 0., 0.]));
        assert_eq!(sample_vec3(&frames, 1.), Some([5., 10., 15.]));
        assert_eq!(sample_vec3(&frames, 9.), Some([10., 20., 30.]));
    }

    #[test]
    fn quaternion_takes_shortest_arc() {
        let frames = vec![(0., [0., 0., 0., 1.]), (1., [0., 0., 0., -1.])];
        let mid = sample_quat(&frames, 0.5).unwrap();
        // 最短弧下中间仍是 ±identity，而不是零向量。
        assert!(mid[3].abs() > 0.9, "{mid:?}");
    }

    #[test]
    fn morph_weights_interpolate_per_channel() {
        let frames = vec![
            (0., vec![0.0, 0.5]),
            (2., vec![1.0, 0.0]),
        ];
        assert_eq!(sample_weights(&frames, -1.), Some(vec![0.0, 0.5]));
        assert_eq!(sample_weights(&frames, 1.), Some(vec![0.5, 0.25]));
        assert_eq!(sample_weights(&frames, 9.), Some(vec![1.0, 0.0]));
    }

    #[test]
    fn sample_morph_weights_reads_track_and_ignores_trs() {
        use crate::mesh::Mesh;
        let armature = Armature {
            nodes: vec![Node { name: "root".into(), parent: None, transform: Transform::default() }],
            skins: vec![],
            weights: vec![],
            vertex_skin: vec![],
            clips: vec![Clip {
                name: "smile".into(), duration: 2., fps: Some(24.),
                tracks: vec![
                    Track::Translation { node: 0, frames: vec![(0., [0., 0., 0.])] },
                    Track::MorphWeights { node: 0, frames: vec![(0., vec![0., 0.]), (2., vec![1., 0.5])] },
                ],
            }],
        };
        assert_eq!(armature.sample_morph_weights(0, 1.), Some(vec![0.5, 0.25]));
        let _ = Mesh::default();
    }

    #[test]
    fn morph_displacement_scales_with_weight() {
        use crate::mesh::MorphTarget;
        let mesh = Mesh {
            positions: vec![[0., 0., 0.], [1., 0., 0.]],
            morphs: vec![MorphTarget {
                name: "smile".into(),
                deltas: vec![[0., 1., 0.], [0., 2., 0.]],
                weight: 0.5,
            }],
            ..Mesh::default()
        };
        let moved = mesh.morphed_positions();
        assert_eq!(moved[0], [0., 0.5, 0.]);
        assert_eq!(moved[1], [1., 1.0, 0.]);
        assert_eq!(mesh.positions[0], [0., 0., 0.]); // 原网格不变
    }

    #[test]
    fn deform_moves_vertex_by_joint_matrix() {
        let mesh = Mesh {
            positions: vec![[1., 0., 0.]],
            normals: vec![[1., 0., 0.]],
            ..Mesh::default()
        };
        let mut t = Mat4::identity();
        t.0[12] = 5.;
        let armature = Armature {
            nodes: vec![Node { name: "root".into(), parent: None, transform: Transform::default() }],
            skins: vec![Skin { joints: vec![0], inverse_bind: vec![Mat4::identity()] }],
            weights: vec![SkinWeight { joints: [0, 0, 0, 0], weights: [1., 0., 0., 0.] }],
            vertex_skin: vec![0],
            clips: vec![],
        };
        let (positions, _) = armature.deform(&mesh, &[t]);
        assert_eq!(positions[0], [6., 0., 0.]);
    }

    #[test]
    fn bone_segments_follow_parent_world_positions() {
        let armature = Armature {
            nodes: vec![
                Node {
                    name: "root".into(), parent: None,
                    transform: Transform { translation: [1., 0., 0.], ..Transform::default() },
                },
                Node {
                    name: "child".into(), parent: Some(0),
                    transform: Transform { translation: [0., 2., 0.], ..Transform::default() },
                },
            ],
            skins: vec![], weights: vec![], vertex_skin: vec![], clips: vec![],
        };
        let local = armature.sample(0, 0.0);
        assert_eq!(armature.bone_segments(&local), vec![([1., 0., 0.], [1., 2., 0.])]);
    }

    #[test]
    fn infer_fps_snaps_common_keyframe_intervals() {
        let times: Vec<f32> = (0..24).map(|i| i as f32 / 24.0).collect();
        assert_eq!(infer_fps(&times), Some(24.0));
        let times: Vec<f32> = (0..30).map(|i| i as f32 / 30.0).collect();
        assert_eq!(infer_fps(&times), Some(30.0));
        assert_eq!(infer_fps(&[0.0]), None);
        assert_eq!(infer_fps(&[0.0, 0.0, 0.0]), None);
    }
}
