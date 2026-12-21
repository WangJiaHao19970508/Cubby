//! BVH 动作格式（Biovision Hierarchy）的轻量解析。
//!
//! yw-look 支持拖入纯动作文件看骨架，这里照做：解析 `HIERARCHY` 的 ROOT/JOINT/
//! End Site 层级与 OFFSET，解析 `MOTION` 的 Frames / Frame Time / 通道值，转成
//! 与格式无关的 [`crate::anim::Armature`]。BVH 没有网格，所以生成一个「节点小方块」
//! 的可渲染网格并把每个方块绑到对应关节——于是播放时看到的就是会动的骨架。
//!
//! 只支持标准 ASCII 文本 BVH；通道名取 X/Y/Z 的 position / rotation。

use crate::anim::{Armature, Clip, Mat4, Node, Skin, SkinWeight, Track, Transform};
use crate::mesh::{Material, Mesh};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Channel {
    XPosition, YPosition, ZPosition,
    XRotation, YRotation, ZRotation,
    Unknown,
}

impl Channel {
    fn parse(word: &str) -> Self {
        match word {
            "Xposition" => Self::XPosition,
            "Yposition" => Self::YPosition,
            "Zposition" => Self::ZPosition,
            "Xrotation" => Self::XRotation,
            "Yrotation" => Self::YRotation,
            "Zrotation" => Self::ZRotation,
            _ => Self::Unknown,
        }
    }
    fn is_position(self) -> bool {
        matches!(self, Self::XPosition | Self::YPosition | Self::ZPosition)
    }
    fn axis(self) -> usize {
        match self {
            Self::XPosition | Self::XRotation => 0,
            Self::YPosition | Self::YRotation => 1,
            Self::ZPosition | Self::ZRotation => 2,
            Self::Unknown => 0,
        }
    }
}

/// 把 BVH 的 XYZ 欧拉角（角度）转成四元数 xyzw。
///
/// 通道顺序按 CHANNELS 里的书写顺序应用（右乘），这是 BVH 的约定；
/// 顺序不对会转出错误的姿态，所以这里按原始顺序依次右乘。
fn euler_to_quat(axes: &[usize], degrees: &[f32]) -> [f32; 4] {
    let mut q = [0f32, 0., 0., 1.];
    for (&axis, &deg) in axes.iter().zip(degrees.iter()) {
        let half = deg.to_radians() * 0.5;
        let (s, c) = half.sin_cos();
        let local = match axis {
            0 => [s, 0., 0., c],
            1 => [0., s, 0., c],
            _ => [0., 0., s, c],
        };
        q = quat_mul(q, local);
    }
    q
}

/// 四元数乘法（xyzw，Hamilton 约定，与 anim::Transform::matrix 一致）。
fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let (ax, ay, az, aw) = (a[0], a[1], a[2], a[3]);
    let (bx, by, bz, bw) = (b[0], b[1], b[2], b[3]);
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

struct Joint {
    node: Node,
    /// CHANNELS 列表（顺序有意义）。
    channels: Vec<Channel>,
}

/// 递归解析一个 `{ ... }` 块。`first` 是已经读到的 `ROOT` / `JOINT` / `End Site` 那一行。
fn parse_joint(
    lines: &[&str],
    cursor: &mut usize,
    first: &str,
    parent: Option<usize>,
    out: &mut Vec<Joint>,
) -> Result<usize, String> {
    let words: Vec<&str> = first.split_whitespace().collect();
    let name = if words.first() == Some(&"End") {
        "End Site".to_string()
    } else {
        words.get(1).copied().unwrap_or("unnamed").to_string()
    };
    let index = out.len();
    out.push(Joint {
        node: Node { name, parent, transform: Transform::default() },
        channels: Vec::new(),
    });

    // 下一个非空行必须是 `{`。
    let open = next_nonempty(lines, cursor).ok_or("JOINT 后缺少 {")?;
    if open.trim() != "{" { return Err(format!("JOINT 后期望 {{，实际 {open}")); }

    loop {
        let line = next_nonempty(lines, cursor).ok_or("JOINT 块没有结束 }")?;
        let line = line.trim();
        if line == "}" { break; }
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.first().copied() {
            Some("OFFSET") => {
                let v = parse_f3(&words[1..]).ok_or_else(|| format!("OFFSET 数值无效：{line}"))?;
                out[index].node.transform.translation = v;
            }
            Some("CHANNELS") => {
                let count = words.get(1).and_then(|s| s.parse::<usize>().ok())
                    .ok_or_else(|| format!("CHANNELS 数量无效：{line}"))?;
                let channels: Vec<Channel> = words.iter().skip(2).take(count)
                    .map(|w| Channel::parse(w)).collect();
                if channels.len() != count { return Err(format!("CHANNELS 缺少通道：{line}")); }
                out[index].channels = channels;
            }
            Some("JOINT") | Some("ROOT") => {
                parse_joint(lines, cursor, line, Some(index), out)?;
            }
            Some("End") => {
                parse_joint(lines, cursor, line, Some(index), out)?;
            }
            _ => return Err(format!("BVH 层级里出现未知语句：{line}")),
        }
    }
    Ok(index)
}

fn next_nonempty<'a>(lines: &[&'a str], cursor: &mut usize) -> Option<&'a str> {
    while *cursor < lines.len() {
        let line = lines[*cursor];
        *cursor += 1;
        if !line.trim().is_empty() { return Some(line); }
    }
    None
}

fn parse_f3(words: &[&str]) -> Option<[f32; 3]> {
    if words.len() < 3 { return None; }
    let mut out = [0f32; 3];
    for i in 0..3 {
        out[i] = words[i].parse::<f32>().ok()?;
    }
    Some(out)
}

/// 解析 BVH 文本为「可渲染骨架 + 动作片段」。
pub fn parse(text: &str) -> Result<Mesh, String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut cursor = 0usize;

    let hierarchy = next_nonempty(&lines, &mut cursor).ok_or("BVH 为空")?;
    if hierarchy.trim() != "HIERARCHY" { return Err("BVH 首行必须是 HIERARCHY".into()); }
    let root = next_nonempty(&lines, &mut cursor).ok_or("BVH 缺少 ROOT")?;
    if !root.trim_start().starts_with("ROOT ") { return Err("BVH 缺少 ROOT 定义".into()); }

    let mut joints: Vec<Joint> = Vec::new();
    parse_joint(&lines, &mut cursor, root.trim(), None, &mut joints)?;

    let motion = next_nonempty(&lines, &mut cursor).ok_or("BVH 缺少 MOTION")?;
    if motion.trim() != "MOTION" { return Err("层级之后必须是 MOTION".into()); }
    let frames_line = next_nonempty(&lines, &mut cursor).ok_or("BVH 缺少 Frames")?;
    let frames = frames_line.trim().trim_start_matches("Frames:").trim()
        .parse::<usize>().map_err(|_| "BVH Frames 无效".to_string())?;
    let time_line = next_nonempty(&lines, &mut cursor).ok_or("BVH 缺少 Frame Time")?;
    let frame_time = time_line.trim().trim_start_matches("Frame Time:").trim()
        .parse::<f32>().map_err(|_| "BVH Frame Time 无效".to_string())?;
    if frames == 0 || frame_time <= 0. { return Err("BVH 帧数或 Frame Time 无效".into()); }

    let mut nodes = Vec::with_capacity(joints.len());
    let mut channels = Vec::with_capacity(joints.len());
    for joint in &joints {
        nodes.push(joint.node.clone());
        channels.push(joint.channels.clone());
    }

    // 每个节点攒自己的轨道帧。欧拉角按 CHANNELS 中出现顺序应用。
    let mut translations: Vec<Vec<(f32, [f32; 3])>> = vec![Vec::new(); nodes.len()];
    let mut rotations: Vec<Vec<(f32, [f32; 4])>> = vec![Vec::new(); nodes.len()];
    let mut rot_axes: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];

    for frame in 0..frames {
        let line = next_nonempty(&lines, &mut cursor)
            .ok_or_else(|| format!("BVH 第 {frame} 帧缺少数据"))?;
        let values: Vec<f32> = line.split_whitespace()
            .map(|w| w.parse::<f32>().map_err(|_| format!("BVH 第 {frame} 帧有无效数值：{w}")))
            .collect::<Result<_, _>>()?;
        let mut at = 0usize;
        let t = frame as f32 * frame_time;
        for (index, chans) in channels.iter().enumerate() {
            let mut pos = nodes[index].transform.translation;
            let mut euler_axes = Vec::new();
            let mut euler_values = Vec::new();
            for &ch in chans {
                let value = values.get(at).copied().unwrap_or(0.);
                at += 1;
                if ch == Channel::Unknown { continue; }
                if ch.is_position() {
                    pos[ch.axis()] = value;
                } else {
                    euler_axes.push(ch.axis());
                    euler_values.push(value);
                }
            }
            translations[index].push((t, pos));
            if !euler_axes.is_empty() {
                if rot_axes[index].is_empty() { rot_axes[index] = euler_axes; }
                rotations[index].push((t, euler_to_quat(&rot_axes[index], &euler_values)));
            }
        }
    }

    let mut tracks = Vec::new();
    for index in 0..nodes.len() {
        if channels[index].iter().any(|c| c.is_position()) {
            tracks.push(Track::Translation { node: index, frames: translations[index].clone() });
        }
        if !rotations[index].is_empty() {
            tracks.push(Track::Rotation { node: index, frames: rotations[index].clone() });
        }
    }
    let clip = Clip {
        name: "BVH Motion".to_string(),
        duration: frames as f32 * frame_time,
        tracks,
        fps: Some((1.0 / frame_time).round().max(1.0)),
    };
    let armature = Armature {
        nodes,
        skins: vec![Skin { joints: Vec::new(), inverse_bind: Vec::new() }],
        weights: Vec::new(),
        vertex_skin: Vec::new(),
        clips: vec![clip],
    };

    Ok(build_skeleton_mesh(armature))
}

/// 生成一个「每个关节一个小方块」的骨架网格：顶点绑到对应关节，播放时跟着动。
fn build_skeleton_mesh(mut armature: Armature) -> Mesh {
    let count = armature.nodes.len();
    // 绑定姿势全局矩阵（静止时只有 OFFSET 平移）。
    let mut globals = vec![Mat4::identity(); count];
    for (index, node) in armature.nodes.iter().enumerate() {
        let local = node.transform.matrix();
        globals[index] = match node.parent {
            Some(parent) if parent < count => globals[parent].mul(&local),
            _ => local,
        };
    }
    let joints: Vec<usize> = (0..count).collect();
    let inverse_bind: Vec<Mat4> = globals.iter()
        .map(|m| m.inverse().unwrap_or(Mat4::identity())).collect();
    armature.skins = vec![Skin { joints, inverse_bind }];

    let mut mesh = Mesh::default();
    mesh.materials.push(Material {
        name: "BVH Joint".to_string(),
        base_color: [0.30, 0.78, 1.0, 1.0],
        metallic: 0.1,
        roughness: 0.45,
        ..Material::default()
    });

    // 方块半径按骨架整体尺寸取，太小看不见、太大挡住骨骼线。
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for m in &globals {
        let p = [m.0[12], m.0[13], m.0[14]];
        for k in 0..3 { lo[k] = lo[k].min(p[k]); hi[k] = hi[k].max(p[k]); }
    }
    let span = (0..3).map(|k| hi[k] - lo[k]).fold(0f32, f32::max).max(1e-3);
    let r = span * 0.02;

    // 单位立方体 8 顶点 / 12 三角面。
    const CUBE_V: [[f32; 3]; 8] = [
        [-1., -1., -1.], [1., -1., -1.], [1., 1., -1.], [-1., 1., -1.],
        [-1., -1.,  1.], [1., -1.,  1.], [1., 1.,  1.], [-1., 1.,  1.],
    ];
    const CUBE_F: [[u32; 3]; 12] = [
        [0,1,2],[0,2,3], [4,6,5],[4,7,6], [0,4,5],[0,5,1],
        [3,2,6],[3,6,7], [0,3,7],[0,7,4], [1,5,6],[1,6,2],
    ];
    let mut weights = Vec::new();
    let mut vertex_skin = Vec::new();
    for (index, m) in globals.iter().enumerate() {
        let center = [m.0[12], m.0[13], m.0[14]];
        let base = mesh.positions.len() as u32;
        for v in CUBE_V {
            mesh.positions.push([center[0] + v[0] * r, center[1] + v[1] * r, center[2] + v[2] * r]);
            weights.push(SkinWeight {
                joints: [index as u32, 0, 0, 0],
                weights: [1.0, 0.0, 0.0, 0.0],
            });
            vertex_skin.push(0);
        }
        for face in CUBE_F {
            mesh.triangles.push([base + face[0], base + face[1], base + face[2]]);
            mesh.tri_material.push(0);
        }
    }
    armature.weights = weights;
    armature.vertex_skin = vertex_skin;
    mesh.armature = Some(armature);
    mesh.ensure_normals();
    mesh.analyze();
    mesh.warnings.push("BVH 只含动作数据，显示的是根据骨架生成的预览方块".to_string());
    mesh
}

/// 从文件路径读取 BVH。
pub fn load(path: &std::path::Path) -> Result<Mesh, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&bytes);
    parse(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "HIERARCHY\n\
ROOT Hips\n\
{\n\
  OFFSET 0 10 0\n\
  CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation\n\
  JOINT LeftUpLeg\n\
  {\n\
    OFFSET 2 -5 0\n\
    CHANNELS 3 Zrotation Xrotation Yrotation\n\
    End Site\n\
    {\n\
      OFFSET 0 -5 0\n\
    }\n\
  }\n\
}\n\
MOTION\n\
Frames: 2\n\
Frame Time: 0.5\n\
0 10 0 0 0 0 0 0 0\n\
1 12 0 0 90 0 0 0 0\n";

    #[test]
    fn parses_hierarchy_motion_and_generates_rig() {
        let mesh = parse(SAMPLE).unwrap();
        let arm = mesh.armature.as_ref().unwrap();
        // Hips + LeftUpLeg + End Site = 3 节点。
        assert_eq!(arm.nodes.len(), 3);
        assert_eq!(arm.nodes[0].name, "Hips");
        assert_eq!(arm.nodes[1].name, "LeftUpLeg");
        assert_eq!(arm.nodes[1].parent, Some(0));
        assert_eq!(arm.nodes[0].transform.translation, [0., 10., 0.]);
        assert_eq!(arm.clips.len(), 1);
        assert_eq!(arm.clips[0].fps, Some(2.0));
        assert_eq!(arm.clips[0].duration, 1.0);
        // 三个节点每个都有平移/旋转轨道。
        assert!(!arm.clips[0].tracks.is_empty());
        assert_eq!(mesh.triangles.len(), 3 * 12);
        assert_eq!(arm.weights.len(), mesh.positions.len());
        assert_eq!(arm.skins[0].joints.len(), 3);
        assert_eq!(arm.skins[0].inverse_bind.len(), 3);
    }

    #[test]
    fn euler_rotation_moves_child_joint() {
        let mesh = parse(SAMPLE).unwrap();
        let arm = mesh.armature.as_ref().unwrap();
        let at0 = arm.sample(0, 0.0);
        let at1 = arm.sample(0, 0.5);
        // 第二帧 Hips 平移从 [0,10,0] 变到 [1,12,0]，Xrotation=90°。
        assert_eq!(at0[0].translation, [0., 10., 0.]);
        assert_eq!(at1[0].translation, [1., 12., 0.]);
        assert_ne!(at0[0].rotation, at1[0].rotation);
    }

    #[test]
    fn inverse_round_trips() {
        let m = Mat4::identity().mul(&Transform {
            translation: [3., -4., 5.], ..Transform::default()
        }.matrix());
        let back = m.inverse().unwrap().mul(&m);
        for (a, b) in back.0.iter().zip(Mat4::identity().0.iter()) {
            assert!((a - b).abs() < 1e-5);
        }
    }

    #[test]
    fn rejects_non_bvh_text() {
        assert!(parse("not a bvh").is_err());
    }
}
