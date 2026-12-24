//! 端到端：各格式加载 + 软光栅渲染 + HDRI 环境光。

use std::path::{Path, PathBuf};

use serpent_model::{
    env, load, Camera, DisplayMode, Environment, RenderOptions,
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn render_smoke(mesh: &serpent_model::Mesh, mode: DisplayMode) -> image::RgbaImage {
    let env = Environment::from_hdr(env::PRESETS[0].bytes).expect("HDRI 应能解码");
    let options = RenderOptions {
        width: 128,
        height: 128,
        camera: Camera::fit(&mesh.bounds()),
        mode,
        environment: Some(&env),
        env_background: false,
        background: [22, 23, 26],
        ground: true,
        exposure: 1.0,
        tuning: Default::default(),
    };
    serpent_model::render(mesh, &options)
}

#[test]
fn loads_obj_with_normals() {
    let mesh = load(&fixture("cube.obj")).expect("OBJ 应能加载");
    assert!(mesh.face_count() > 0);
    assert!(mesh.has_normals(), "OBJ 应带法线（缺失也会补齐）");
}

#[test]
fn loads_stl() {
    let mesh = load(&fixture("triangle.stl")).expect("STL 应能加载");
    assert!(mesh.face_count() > 0);
    assert!(mesh.has_normals());
}

#[test]
fn loads_gltf() {
    let mesh = load(&fixture("triangle_embedded.gltf")).expect("glTF 应能加载");
    assert!(mesh.face_count() > 0);
}

#[test]
#[ignore = "Requires optional Blender FBX fixtures"]
fn loads_fbx_cube() {
    let mesh = load(&fixture("blender_272_cube_7400_binary.fbx")).expect("FBX 立方体应能加载");
    assert!(mesh.face_count() >= 12, "立方体至少 12 个三角面，实得 {}", mesh.face_count());
    assert!(mesh.vertex_count() > 0);
    assert!(mesh.has_normals(), "FBX 应带（或补齐）法线");
    let size = mesh.bounds().size();
    assert!(size.iter().all(|s| s.is_finite() && *s > 0.0), "包围盒应有正的有限尺寸: {size:?}");
}

#[test]
#[ignore = "Requires optional Blender FBX fixtures"]
fn loads_fbx_suzanne() {
    let mesh = load(&fixture("blender_282_suzanne_7400_binary.fbx")).expect("FBX 猴头应能加载");
    assert!(mesh.face_count() > 100, "猴头应有较多三角面，实得 {}", mesh.face_count());
    assert!(mesh.vertex_count() > 0);
}

#[test]
#[ignore = "Requires optional Blender FBX fixtures"]
fn repeated_fbx_loading_and_corrupt_files_fail_without_panicking() {
    for name in ["blender_272_cube_7400_binary.fbx", "blender_282_suzanne_7400_binary.fbx"] {
        let mesh = load(&fixture(name)).unwrap();
        for mode in DisplayMode::ALL {
            assert_eq!(render_smoke(&mesh, mode).dimensions(), (128, 128));
        }
        for _ in 0..8 {
            assert!(load(&fixture(name)).unwrap().face_count() > 0);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in [
        ("empty.fbx", Vec::new()),
        ("broken.fbx", b"Kaydara FBX Binary  \x00\x1a\x00broken".to_vec()),
        ("text.fbx", b"; FBX ASCII\ninvalid: [".to_vec()),
        ("truncated.fbx", {
            let bytes = std::fs::read(fixture("blender_282_suzanne_7400_binary.fbx")).unwrap();
            bytes[..bytes.len() / 3].to_vec()
        }),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        assert!(load(&path).is_err(), "{name} 应返回错误");
    }
}

#[test]
#[ignore = "Requires optional Blender FBX fixtures"]
fn renders_every_display_mode() {
    let mesh = load(&fixture("blender_282_suzanne_7400_binary.fbx")).expect("FBX 应能加载");
    let background = [22u8, 23, 26];
    for mode in DisplayMode::ALL {
        let image = render_smoke(&mesh, mode);
        assert_eq!(image.width(), 128);
        assert_eq!(image.height(), 128);
        let painted = image
            .pixels()
            .filter(|p| p.0[0] != background[0] || p.0[1] != background[1] || p.0[2] != background[2])
            .count();
        assert!(painted > 0, "模式 {mode:?} 下应有像素被绘制");
    }
}

#[test]
fn loads_bvh_motion_by_extension() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("walk.bvh");
    std::fs::write(&path, "HIERARCHY\nROOT Hips\n{\n  OFFSET 0 0 0\n  CHANNELS 3 Xposition Yposition Zposition\n}\nMOTION\nFrames: 2\nFrame Time: 0.1\n0 0 0\n1 0 0\n").unwrap();
    let mesh = load(&path).expect("BVH 应能按扩展名分派加载");
    let arm = mesh.armature.as_ref().expect("BVH 应带骨架");
    assert_eq!(arm.clips[0].fps, Some(10.0));
    assert!(mesh.face_count() > 0, "BVH 应生成可渲染的骨架方块");
}

#[test]
fn environment_decodes_and_samples() {
    let env = Environment::from_hdr(env::PRESETS[0].bytes).expect("HDRI 应能解码");
    let up = env.irradiance([0.0, 1.0, 0.0]);
    assert!(up.iter().all(|c| c.is_finite()), "辐照度应有限: {up:?}");
    assert!(env.average() > 0.0);
}

#[test]
fn gltf_animation_clip_drives_node_transform() {
    let mesh = load(&fixture("animated_triangle.gltf")).expect("带动画的 glTF 应能加载");
    let armature = mesh.armature.as_ref().expect("应提取到动画骨架");
    assert_eq!(armature.clips.len(), 1, "应读到一个动画片段");
    let clip = &armature.clips[0];
    assert_eq!(clip.duration, 1.0);
    assert_eq!(clip.name, "slide");
    assert_eq!(clip.fps, Some(1.0), "关键帧间隔 1s 应推断为 1fps");

    // t=0 与 t=1 的采样必须不同：translation 通道从 (0,0,0) 走到 (5,0,0)。
    let at0 = armature.sample(0, 0.0);
    let at1 = armature.sample(0, 1.0);
    assert_ne!(at0[0].translation, at1[0].translation);
    assert_eq!(at1[0].translation, [5.0, 0.0, 0.0]);
}

#[test]
fn loads_ply_and_dae_by_extension() {
    let dir = tempfile::tempdir().unwrap();

    let ply = dir.path().join("triangle.ply");
    std::fs::write(&ply, b"ply\nformat ascii 1.0\nelement vertex 3\nproperty float x\nproperty float y\nproperty float z\nelement face 1\nproperty list uchar int vertex_indices\nend_header\n0 0 0\n1 0 0\n0 1 0\n3 0 1 2\n").unwrap();
    let mesh = load(&ply).expect("PLY 应能按扩展名分派加载");
    assert_eq!(mesh.face_count(), 1);
    assert_eq!(mesh.vertex_count(), 3);

    let dae = dir.path().join("triangle.dae");
    std::fs::write(&dae, r##"<?xml version="1.0"?>
<COLLADA version="1.4.1">
 <library_geometries><geometry id="geo"><mesh>
  <source id="pos"><float_array id="pos-array" count="9">0 0 0 1 0 0 0 1 0</float_array><technique_common><accessor source="#pos-array" count="3" stride="3"/></technique_common></source>
  <vertices id="verts"><input semantic="POSITION" source="#pos"/></vertices>
  <triangles count="1"><input semantic="VERTEX" source="#verts" offset="0"/><p>0 1 2</p></triangles>
 </mesh></geometry></library_geometries>
</COLLADA>"##).unwrap();
    let mesh = load(&dae).expect("DAE 应能按扩展名分派加载");
    assert_eq!(mesh.face_count(), 1);
    assert_eq!(mesh.vertex_count(), 3);
}

#[test]
#[ignore = "Requires optional Blender FBX fixtures"]
fn loads_animated_fbx_skeleton_and_clip() {
    let mesh = load(&fixture("cubby_animated_stick.fbx")).expect("带动画的 FBX 应能加载");
    let armature = mesh.armature.as_ref().expect("带动画的 FBX 应带骨架");
    assert_eq!(armature.nodes.len(), 2, "应提取到两根骨骼");
    assert_eq!(armature.nodes[0].name, "RootBone");
    assert_eq!(armature.nodes[0].parent, None);
    assert_eq!(armature.nodes[1].name, "ArmBone");
    assert_eq!(armature.nodes[1].parent, Some(0));
    assert_eq!(armature.nodes[1].transform.translation, [0.0, 1.0, 0.0]);

    assert!(armature.has_skin(), "蒙皮簇应合并为一套 Skin");
    assert_eq!(armature.skins.len(), 1);
    assert_eq!(armature.skins[0].joints, vec![0, 1]);
    assert_eq!(armature.weights.len(), mesh.positions.len());
    assert!(armature.vertex_skin.iter().all(|skin| *skin == 0), "所有顶点都应有权重");

    assert_eq!(armature.clips.len(), 1, "只保留有实际变化的片段");
    let clip = &armature.clips[0];
    assert_eq!(clip.name, "CubbyWave");
    assert!((clip.duration - 1.0).abs() < 1e-4, "片段时长应约为 1 秒：{}", clip.duration);
    assert_eq!(clip.fps, Some(30.0));

    // 骨骼辅助线：静止姿态下从根骨骼指向子骨骼。
    let rest = armature.sample(0, 0.0);
    assert_eq!(armature.bone_segments(&rest), vec![([0.0, 0.0, 0.0], [0.0, 1.0, 0.0])]);

    // t=0.5 时 ArmBone 绕 Z 轴旋转 60°，带动蒙皮顶点弯曲。
    let mid = armature.sample(0, 0.5);
    let joints = armature.joint_matrices(&mid);
    let (positions, _) = armature.deform(&mesh, &joints);
    let top = mesh
        .positions
        .iter()
        .position(|p| (p[0] - 0.25).abs() < 1e-5 && (p[1] - 2.0).abs() < 1e-5)
        .expect("应有顶部顶点");
    let moved = positions[top];
    let expected = [-0.741_025, 1.716_506, 0.0];
    for axis in 0..3 {
        assert!(
            (moved[axis] - expected[axis]).abs() < 1e-3,
            "变形结果 {moved:?} 应接近 {expected:?}"
        );
    }
    // 根骨骼一侧的顶点保持不动。
    let bottom = mesh
        .positions
        .iter()
        .position(|p| (p[0] + 0.25).abs() < 1e-5 && p[1].abs() < 1e-5)
        .unwrap();
    for axis in 0..3 {
        assert!((positions[bottom][axis] - mesh.positions[bottom][axis]).abs() < 1e-5);
    }
}
