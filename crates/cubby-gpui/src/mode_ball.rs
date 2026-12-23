//! Shared display-mode swatches. Generate once at high DPI, independently of model loading.
use gpui::RenderImage;
use image::{Rgba, RgbaImage};
use serpent_model::DisplayMode as M;
use std::sync::Arc;

fn to_render_image(mut img: RgbaImage) -> Arc<RenderImage> {
    // GPUI uploads BGRA.
    for p in img.pixels_mut() { p.0.swap(0, 2); }
    let frames = smallvec::smallvec![image::Frame::new(img)];
    Arc::new(RenderImage::new(frames))
}

pub fn swatch(mode: M) -> Arc<RenderImage> {
    thread_local! {
        static BALLS: Vec<(M, Arc<RenderImage>)> = M::ALL.into_iter()
            .map(|mode| (mode, to_render_image(sphere(mode)))).collect();
    }
    BALLS.with(|balls| balls.iter().find(|(m,_)| *m == mode).unwrap().1.clone())
}

/// 「UV 棋盘格」开关球的材质球：和 `inspection_view` 的棋盘格贴图同配色。
pub fn uv_checker_swatch() -> Arc<RenderImage> {
    thread_local! {
        static BALL: Arc<RenderImage> = to_render_image(checker_ball());
    }
    BALL.with(|b| b.clone())
}



fn sphere(mode: M) -> RgbaImage {
    const SIZE: u32 = 80;
    let radius = SIZE as f32 / 2. - 1.;
    RgbaImage::from_fn(SIZE, SIZE, |i, j| {
        let x = (i as f32 + 0.5 - SIZE as f32 / 2.) / radius;
        let y = (SIZE as f32 / 2. - j as f32 - 0.5) / radius;
        let r = x.hypot(y);
        let alpha = ((1. - r) * radius + 0.5).clamp(0., 1.);
        if alpha == 0. { return Rgba([0; 4]); }
        let z = (1. - r*r).max(0.).sqrt();
        let u = x.atan2(z) * 1.8 + 0.75;
        let v = (y - 0.19*z).clamp(-1., 1.).asin() * 1.8 + 0.4;
        let key = (-0.43*x + 0.71*y + 0.55*z).max(0.);
        let rim = (1. - z).powi(3);
        let diffuse = 0.23 + 0.68*key + 0.17*rim;
        let glint = (-0.32*x + 0.51*y + 0.799*z).max(0.).powi(32);
        let band = (-((y - 0.35*z)*7.).powi(2)).exp();
        let metal = 0.14 + 0.28*z + 0.25*y + 0.42*rim + 0.46*band + 0.42*glint;
        let mut c = match mode {
            M::Shaded | M::ShadedWireframe => [0.95, 0.97, 1.].map(|k| k*diffuse),
            M::Pbr | M::PbrWireframe => [0.99, 0.46, 0.27].map(|k| k*diffuse + 0.65*glint + 0.16*band + 0.22*rim),
            M::Wireframe => [0.12, 0.14, 0.18].map(|k| k + 0.12*diffuse),
            M::Normals => [0.5 + 0.5*x, 0.5 + 0.5*y, 0.5 + 0.5*z],
            M::TangentNormals => [0.5 + 0.16*(u*4.).sin(), 0.5 + 0.16*(v*4.).cos(), 0.99],
            M::Uv => if (u.floor() as i32 + v.floor() as i32) & 1 == 0 {
                [0.87, 0.93, 1.]
            } else { [0.16, 0.35, 0.53] },
            M::BaseColor => [0.95, 0.50, 0.25],
            M::Roughness => [0.25 + 0.57*key + 0.09*glint; 3],
            M::Metallic => [metal, metal*1.02, metal*1.09],
            M::Occlusion => [0.12 + 0.84*z.sqrt() * (0.86 + 0.14*y); 3],
            M::Emissive => [1., 0.33 + 0.61*z*z, 0.04 + 0.58*z.powi(5)],
        };
        if mode.wireframe() {
            let dist = (u-u.round()).abs().min((v-v.round()).abs());
            let mix = ((0.105 - dist)*18.).clamp(0., 1.);
            let line = if mode == M::Wireframe { 0.96 } else { 0.075 };
            c = c.map(|k| k*(1.-mix) + line*mix);
        }
        let [r,g,b] = c.map(|k| (k.clamp(0., 1.) * 255.).round() as u8);
        Rgba([r, g, b, (alpha*255.) as u8])
    })
}

fn checker_ball() -> RgbaImage {
    const SIZE: u32 = 80;
    let radius = SIZE as f32 / 2. - 1.;
    RgbaImage::from_fn(SIZE, SIZE, |i, j| {
        let x = (i as f32 + 0.5 - SIZE as f32 / 2.) / radius;
        let y = (SIZE as f32 / 2. - j as f32 - 0.5) / radius;
        let r = x.hypot(y);
        let alpha = ((1. - r) * radius + 0.5).clamp(0., 1.);
        if alpha == 0. { return Rgba([0; 4]); }
        let z = (1. - r*r).max(0.).sqrt();
        let u = x.atan2(z) * 2.6 + 0.4;
        let v = (y - 0.19*z).clamp(-1., 1.).asin() * 2.6;
        let fu = u.fract();
        let fv = v.fract();
        let key = (-0.43*x + 0.71*y + 0.55*z).max(0.);
        let shade = 0.45 + 0.65*key;
        let mut c = if (u.floor() as i32 + v.floor() as i32) & 1 == 0 { [0.22, 0.24, 0.27] } else { [0.88, 0.90, 0.93] };
        // 棋盘格红线与贴图纹理呼应。
        if fu < 0.05 || fv < 0.05 { c = [0.80, 0.30, 0.25]; }
        let [r,g,b] = c.map(|k| (k * shade).clamp(0., 1.) * 255.).map(|k| k.round() as u8);
        Rgba([r, g, b, (alpha*255.) as u8])
    })
}

#[test]
fn checker_swatch_ball_is_cached() {
    assert_eq!(checker_ball().get_pixel(40,40)[3], 255);
    assert_eq!(checker_ball().get_pixel(0,0)[3], 0);
    assert!(Arc::ptr_eq(&uv_checker_swatch(), &uv_checker_swatch()));
}

#[test]
fn all_modes_have_distinct_cached_spheres() {
    let mut images = Vec::new();
    for mode in M::ALL {
        let img = sphere(mode);
        assert_eq!(img.get_pixel(0,0)[3], 0);
        assert_eq!(img.get_pixel(40,40)[3], 255);
        assert!(!images.contains(&img));
        assert!(Arc::ptr_eq(&swatch(mode), &swatch(mode)));
        images.push(img);
    }
}
