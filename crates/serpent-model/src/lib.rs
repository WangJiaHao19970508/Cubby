//! serpent-model：Cubby 的三维模型层。
//!
//! 加载（OBJ / STL / glTF / GLB / FBX）→ 统一 `Mesh` → CPU 软光栅渲染，
//! 可选 HDRI 环境光。不依赖 GUI，可单独测试。

pub mod anim;
pub mod anim_gltf;
pub mod bvh;
pub mod camera;
pub mod env;
mod fbx;
pub mod light;
pub mod load;
pub mod mesh;
/// 动画时间 → 同步音频时间的映射（yw-look 0.5.0 的音频 drop 功能）。
/// 放在 model crate 里是为了能对映射规则做纯单测，不依赖播放器。
pub mod sync;
pub mod pbr;
pub mod pick;
pub mod render;
pub mod usd;

pub use anim::Armature;
pub use camera::Camera;
pub use env::Environment;
pub use load::{ext_of, load, MODEL_FORMATS};
pub use mesh::{Bounds, Material, Mesh, Stats, Texture, TextureSlot};
pub use render::{render, render_transparent, DisplayMode, MaterialTuning, RenderOptions};
