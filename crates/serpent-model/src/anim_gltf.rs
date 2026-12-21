//! 从 glTF 文档提取与格式无关的动画数据（[`crate::anim::Armature`]）。
//!
//! 加载顺序很关键：`gltf::import` 返回的 `buffers/images` 只在本次调用里活着，
//! 所以所有关键帧 / 权重 / 绑定矩阵都在这里**拷贝成拥有所有权的值**，
//! 之后渲染线程不依赖任何 glTF 资源。

use crate::anim::{infer_fps, Armature, Clip, Mat4, Node, Skin, SkinWeight, Track, Transform};
use gltf::{animation::util::ReadOutputs, buffer, Document};

/// 把 glTF 节点的局部矩阵换成 anim 的行主序 Mat4（两者布局一致，直接按列展开）。
fn transposed_column_major(m: [[f32; 4]; 4]) -> Mat4 {
    let mut out = [0f32; 16];
    for col in 0..4 {
        for row in 0..4 {
            // anim::Mat4 用 m[col*4+row]；glTF 的 m[col][row] 已经是这个布局。
            out[col * 4 + row] = m[col][row];
        }
    }
    Mat4(out)
}

/// 从四元数（xyzw）+ 平移 + 缩放构造 TRS。
fn trs_of(matrix: [[f32; 4]; 4]) -> Transform {
    // glTF node.transform() 返回 matrix（列主序数组），这里直接取出 TRS 的近似：
    // 平移取第 3 列；缩放取前三列的长度；旋转由去缩放后的矩阵反解四元数。
    // 若节点本身就用 TRS 写的，gltf crate 已把它合成 matrix，反解仍然正确。
    let t = [matrix[3][0], matrix[3][1], matrix[3][2]];
    let columns: [[f32; 3]; 3] = [
        [matrix[0][0], matrix[0][1], matrix[0][2]],
        [matrix[1][0], matrix[1][1], matrix[1][2]],
        [matrix[2][0], matrix[2][1], matrix[2][2]],
    ];
    let scale = columns.map(|c| (c[0] * c[0] + c[1] * c[1] + c[2] * c[2]).sqrt());
    let rotation = matrix_to_quat(matrix, scale);
    Transform { translation: t, rotation, scale }
}

fn matrix_to_quat(m: [[f32; 4]; 4], scale: [f32; 3]) -> [f32; 4] {
    // 去掉缩放，得到纯旋转矩阵（按行取）。
    let (sx, sy, sz) = (scale[0].max(1e-8), scale[1].max(1e-8), scale[2].max(1e-8));
    let m00 = m[0][0] / sx; let m10 = m[0][1] / sx; let m20 = m[0][2] / sx;
    let m01 = m[1][0] / sy; let m11 = m[1][1] / sy; let m21 = m[1][2] / sy;
    let m02 = m[2][0] / sz; let m12 = m[2][1] / sz; let m22 = m[2][2] / sz;
    let trace = m00 + m11 + m22;
    if trace > 0. {
        let s = (trace + 1.).sqrt() * 2.;
        let w = 0.25 * s;
        return [(m21 - m12) / s, (m02 - m20) / s, (m10 - m01) / s, w];
    }
    if m00 > m11 && m00 > m22 {
        let s = (1. + m00 - m11 - m22).sqrt() * 2.;
        return [0.25 * s, (m01 + m10) / s, (m02 + m20) / s, (m21 - m12) / s];
    }
    if m11 > m22 {
        let s = (1. + m11 - m00 - m22).sqrt() * 2.;
        return [(m01 + m10) / s, 0.25 * s, (m12 + m21) / s, (m02 - m20) / s];
    }
    let s = (1. + m22 - m00 - m11).sqrt() * 2.;
    [(m02 + m20) / s, (m12 + m21) / s, 0.25 * s, (m10 - m01) / s]
}

/// 从 glTF `document` 提取动画骨架。没动画 / 没 skin 时返回 None。
///
/// 顶点数由遍历 scene 的所有三角面 primitive 累加得到（只数 POSITION 的数量），
/// 这样调用方不需要先把网格读出来。
pub fn extract(document: &Document, buffers: &[buffer::Data]) -> Option<Armature> {
    let has_anim = document.animations().next().is_some();
    let has_skin = document.skins().next().is_some();
    if !has_anim && !has_skin { return None; }

    let mut vertex_count = 0usize;
    fn count_vertices(node: &gltf::Node<'_>, buffers: &[buffer::Data], count: &mut usize) {
        if let Some(m) = node.mesh() {
            for p in m.primitives() {
                if p.mode() != gltf::mesh::Mode::Triangles { continue; }
                let reader = p.reader(|b| buffers.get(b.index()).map(|d| &d.0[..]));
                *count += reader.read_positions().map(|p| p.count()).unwrap_or(0);
            }
        }
        for child in node.children() { count_vertices(&child, buffers, count); }
    }
    for scene in document.scenes() {
        for root in scene.nodes() { count_vertices(&root, buffers, &mut vertex_count); }
    }
    if vertex_count == 0 {
        for m in document.meshes() {
            for p in m.primitives() {
                if p.mode() != gltf::mesh::Mode::Triangles { continue; }
                let reader = p.reader(|b| buffers.get(b.index()).map(|d| &d.0[..]));
                vertex_count += reader.read_positions().map(|p| p.count()).unwrap_or(0);
            }
        }
    }

    // --- 节点树 ---
    // gltf 1.4 的 `Node` 没有 parent()（上游故意只给 children()），
    // 所以自己从所有 scene 根遍历一遍，反推出 parent。
    let mut node_index = std::collections::HashMap::new();
    for (index, node) in document.nodes().enumerate() {
        node_index.insert(node.index(), index);
    }
    let mut parent_of = vec![None; document.nodes().count()];
    fn walk_parents(node: &gltf::Node<'_>, parent: Option<usize>, index: &std::collections::HashMap<usize, usize>, out: &mut [Option<usize>]) {
        let Some(&self_index) = index.get(&node.index()) else { return };
        out[self_index] = parent;
        for child in node.children() { walk_parents(&child, Some(self_index), index, out); }
    }
    for scene in document.scenes() {
        for root in scene.nodes() { walk_parents(&root, None, &node_index, &mut parent_of); }
    }
    let nodes: Vec<Node> = document.nodes().enumerate().map(|(index, node)| Node {
        name: node.name().unwrap_or("").to_string(),
        parent: parent_of[index],
        transform: trs_of(node.transform().matrix()),
    }).collect();

    // --- 骨骼 ---
    let mut skins = Vec::new();
    for skin in document.skins() {
        let joints: Vec<usize> = skin.joints()
            .filter_map(|node| node_index.get(&node.index()).copied())
            .collect();
        let reader = skin.reader(|b| buffers.get(b.index()).map(|d| &d.0[..]));
        let bind = reader.read_inverse_bind_matrices()
            .map(|matrices| matrices.map(|m| transposed_column_major(m)).collect::<Vec<_>>())
            .unwrap_or_else(|| joints.iter().map(|_| Mat4::identity()).collect());
        if !joints.is_empty() {
            skins.push(Skin { joints, inverse_bind: bind });
        }
    }

    // --- 顶点权重：按 mesh.positions 的顺序追加 ---
    //
    // 当前 `append_gltf` 是按 mesh / primitive / node 顺序把顶点写进 Mesh 的，
    // 这里按同样顺序读 JOINTS_0 / WEIGHTS_0；没有权重的节点填全 0。
    let mut weights = vec![SkinWeight::default(); vertex_count];
    let mut vertex_skin = vec![u32::MAX; vertex_count];
    let mut target = 0usize;
    for scene in document.scenes() {
        for node in scene.nodes() {
            append_weights(&node, &node_index, buffers, &mut target, &mut weights, &mut vertex_skin);
        }
    }
    if target < vertex_count {
        // 没走到所有节点：用 document.meshes 的顺序兜底。
        target = 0;
        for gltf_mesh in document.meshes() {
            append_mesh_weights(&gltf_mesh, buffers, &mut target, &mut weights, &mut vertex_skin);
        }
    }

    // --- 动画轨道 ---
    let get_buffer = |b: gltf::Buffer<'_>| buffers.get(b.index()).map(|d| &d.0[..]);
    let mut clips = Vec::new();
    for anim in document.animations() {
        let mut duration = 0f32;
        let mut tracks = Vec::new();
        let mut all_times = Vec::new();
        for channel in anim.channels() {
            let Some(node) = node_index.get(&channel.target().node().index()).copied() else { continue };
            let reader = channel.reader(get_buffer.clone());
            let Some(inputs) = reader.read_inputs() else { continue };
            let times: Vec<f32> = inputs.collect();
            all_times.extend(times.iter().copied());
            if let Some(&last) = times.last() { duration = duration.max(last); }
            let Some(outputs) = reader.read_outputs() else { continue };
            match outputs {
                ReadOutputs::Translations(values) => {
                    let values: Vec<[f32; 3]> = values.collect();
                    let frames = times.iter().copied().zip(values).collect();
                    tracks.push(Track::Translation { node, frames });
                }
                ReadOutputs::Scales(values) => {
                    let values: Vec<[f32; 3]> = values.collect();
                    let frames = times.iter().copied().zip(values).collect();
                    tracks.push(Track::Scale { node, frames });
                }
                ReadOutputs::Rotations(values) => {
                    let values: Vec<[f32; 4]> = values.into_f32().collect();
                    let frames = times.iter().copied().zip(values).collect();
                    tracks.push(Track::Rotation { node, frames });
                }
                ReadOutputs::MorphTargetWeights(values) => {
                    // glTF 把形态键权重编码成 SCALAR：每个关键帧连续放 ``morph_count``
                    // 个权重。input 有 N 个时间点，output 有 N*morph_count 个标量。
                    // gltf crate 只吐扁平 f32 序列，这里按时间数平均分回每个关键帧。
                    let weights: Vec<f32> = values.into_f32().collect();
                    if !times.is_empty() && weights.len() >= times.len() {
                        let per_frame = (weights.len() / times.len()).max(1);
                        let frames: Vec<(f32, Vec<f32>)> = times.iter().enumerate()
                            .map(|(i, &t)| {
                                let start = i * per_frame;
                                let slice = weights.get(start..start + per_frame)
                                    .unwrap_or(&[])
                                    .to_vec();
                                (t, slice)
                            })
                            .collect();
                        tracks.push(Track::MorphWeights { node, frames });
                    }
                }
            }
        }
        if !tracks.is_empty() {
            clips.push(Clip {
                name: anim.name().unwrap_or("").to_string(),
                duration,
                tracks,
                fps: infer_fps(&all_times),
            });
        }
    }

    if clips.is_empty() && skins.is_empty() { return None; }
    Some(Armature { nodes, skins, weights, vertex_skin, clips })
}

fn append_weights(
    node: &gltf::Node<'_>,
    node_index: &std::collections::HashMap<usize, usize>,
    buffers: &[buffer::Data],
    target: &mut usize,
    weights: &mut [SkinWeight],
    vertex_skin: &mut [u32],
) {
    if let Some(gltf_mesh) = node.mesh() {
        let skin_index = node.skin()
            .and_then(|skin| crate::anim_gltf::skin_position(skin, node_index))
            .unwrap_or(u32::MAX);
        append_mesh_weights_with_skin(&gltf_mesh, buffers, target, weights, vertex_skin, skin_index);
    }
    for child in node.children() {
        append_weights(&child, node_index, buffers, target, weights, vertex_skin);
    }
}

/// 文档里第几个 skin（与 `skins` 顺序一致）。
fn skin_position(skin: gltf::Skin<'_>, node_index: &std::collections::HashMap<usize, usize>) -> Option<u32> {
    skin.joints()
        .find_map(|node| node_index.get(&node.index()).copied())
        .and_then(|_| skin.index().checked_add(0).map(|i| i as u32))
}

fn append_mesh_weights(
    gltf_mesh: &gltf::Mesh<'_>,
    buffers: &[buffer::Data],
    target: &mut usize,
    weights: &mut [SkinWeight],
    vertex_skin: &mut [u32],
) {
    append_mesh_weights_with_skin(gltf_mesh, buffers, target, weights, vertex_skin, u32::MAX);
}

fn append_mesh_weights_with_skin(
    gltf_mesh: &gltf::Mesh<'_>,
    buffers: &[buffer::Data],
    target: &mut usize,
    weights: &mut [SkinWeight],
    vertex_skin: &mut [u32],
    skin_index: u32,
) {
    for primitive in gltf_mesh.primitives() {
        if primitive.mode() != gltf::mesh::Mode::Triangles { continue; }
        let reader = primitive.reader(|b| buffers.get(b.index()).map(|d| &d.0[..]));
        let Some(joints) = reader.read_joints(0) else {
            *target += reader.read_positions().map(|p| p.count()).unwrap_or(0);
            continue;
        };
        let Some(w) = reader.read_weights(0) else { continue };
        for (joint, weight) in joints.into_u16().zip(w.into_f32()) {
            if *target >= weights.len() { break; }
            weights[*target] = SkinWeight {
                joints: [joint[0] as u32, joint[1] as u32, joint[2] as u32, joint[3] as u32],
                weights: [
                    weight[0], weight[1], weight[2], weight[3],
                ],
            };
            vertex_skin[*target] = skin_index;
            *target += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_to_quat_handles_identity() {
        let q = matrix_to_quat(IDENTITY_MAT, [1., 1., 1.]);
        assert!((q[3] - 1.).abs() < 1e-5, "{q:?}");
    }

    const IDENTITY_MAT: [[f32; 4]; 4] = [
        [1., 0., 0., 0.],
        [0., 1., 0., 0.],
        [0., 0., 1., 0.],
        [0., 0., 0., 1.],
    ];
}
