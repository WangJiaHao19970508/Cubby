//! 文件夹图标的**离屏光栅化**：用 tiny-skia 真画一遍（真高斯模糊 + 真渐变），
//! 输出 BGRA 位图交给 GPUI 贴图。这样才有参考图那种磨砂玻璃的柔边和高光，
//! 而不是用矢量路径叠半透明硬凑。
//!
//! 几何/配色沿用 2026-11-18 对 FileOS 参考图的像素测量：
//! 背板 #4d5563→#323946、圆角 0.108w；纸叠斜 11.5°、三张越后越暗；
//! 前片顶边 0.34body、圆角 0.098w、#c4cad1→#778089、左亮右暗。
use tiny_skia::{Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, Path, PathBuilder, Pixmap, Point, SpreadMode, Stroke, Transform};
type P = (f32, f32);

/// 把某个颜色按系数压暗/提亮（保持色相），用来从文件夹颜色派生背板色。
fn shade(color: u32, k: f32) -> u32 {
    let f = |v: u32| ((v as f32 * k).clamp(0.0, 255.0)) as u32;
    (f((color >> 16) & 0xff) << 16) | (f((color >> 8) & 0xff) << 8) | f(color & 0xff)
}
/// 两个颜色按比例混合（`t` = 后者占比）。
fn mix(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |c: u32, s: u32| ((c >> s) & 0xff) as f32;
    let f = |s: u32| ((ch(a, s) * (1.0 - t) + ch(b, s) * t).round().clamp(0.0, 255.0)) as u32;
    (f(16) << 16) | (f(8) << 8) | f(0)
}

/// 圆角矩形（可旋转），偏移到画布坐标。
///
/// **四条边必须是直线段**：每个角之前先 `line_to` 到该角的起点。
/// 早先的版本省掉了这些直线，四个 cubic 直接首尾相接，每条边都被拉成
/// 外凸的大弧 —— 圆角矩形看着「歪七扭八」，就是这里错了。
fn rr(cx: f32, cy: f32, w: f32, h: f32, r: f32, rot: f32, ox: f32, oy: f32) -> Path {
    let r = r.min(w / 2.0).min(h / 2.0);
    let (s, c) = rot.sin_cos();
    let map = |x: f32, y: f32| -> P { (ox + cx + x * c - y * s, oy + cy + x * s + y * c) };
    let k = r * 0.5523;
    let (hw, hh) = (w / 2.0, h / 2.0);
    let mut pb = PathBuilder::new();
    let p = map(-hw + r, -hh);
    pb.move_to(p.0, p.1);
    let p = map(hw - r, -hh);
    pb.line_to(p.0, p.1);
    let (a, b, e) = (map(hw - r + k, -hh), map(hw, -hh + r - k), map(hw, -hh + r));
    pb.cubic_to(a.0, a.1, b.0, b.1, e.0, e.1);
    let p = map(hw, hh - r);
    pb.line_to(p.0, p.1);
    let (a, b, e) = (map(hw, hh - r + k), map(hw - r + k, hh), map(hw - r, hh));
    pb.cubic_to(a.0, a.1, b.0, b.1, e.0, e.1);
    let p = map(-hw + r, hh);
    pb.line_to(p.0, p.1);
    let (a, b, e) = (map(-hw + r - k, hh), map(-hw, hh - r + k), map(-hw, hh - r));
    pb.cubic_to(a.0, a.1, b.0, b.1, e.0, e.1);
    let p = map(-hw, -hh + r);
    pb.line_to(p.0, p.1);
    let (a, b, e) = (map(-hw, -hh + r - k), map(-hw + r - k, -hh), map(-hw + r, -hh));
    pb.cubic_to(a.0, a.1, b.0, b.1, e.0, e.1);
    pb.close();
    pb.finish().unwrap()
}

/// 背板：左上大圆角 + 提手平顶 + 一条连续贝塞尔肩落到板顶。
fn plate(w: f32, body: f32, tab: f32, r: f32, rt: f32, ox: f32, oy: f32) -> Path {
    let kt = rt * 0.5523;
    let kr = r * 0.5523;
    let mut pb = PathBuilder::new();
    pb.move_to(ox + rt, oy);
    pb.line_to(ox + w * 0.34, oy);
    pb.cubic_to(ox + w * 0.42, oy, ox + w * 0.48, oy + tab, ox + w * 0.54, oy + tab);
    let _ = kt;
    pb.line_to(ox + w - r, oy + tab);
    pb.cubic_to(ox + w - r + kr, oy + tab, ox + w, oy + tab + r - kr, ox + w, oy + tab + r);
    pb.line_to(ox + w, oy + body - r);
    pb.cubic_to(ox + w, oy + body - r + kr, ox + w - r + kr, oy + body, ox + w - r, oy + body);
    pb.line_to(ox + r, oy + body);
    pb.cubic_to(ox + r - kr, oy + body, ox, oy + body - r + kr, ox, oy + body - r);
    pb.line_to(ox, oy + rt);
    pb.cubic_to(ox, oy + rt - kt, ox + rt - kt, oy, ox + rt, oy);
    pb.close();
    pb.finish().unwrap()
}

fn mask_of(path: &Path, pw: u32, ph: u32) -> Vec<u8> {
    let mut pix = Pixmap::new(pw, ph).unwrap();
    let mut paint = Paint::default();
    paint.set_color(Color::WHITE);
    paint.anti_alias = true;
    pix.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
    pix.pixels().iter().map(|p| p.alpha()).collect()
}

/// 描边版本的掩膜（圆头圆角）：玻璃上那枚对勾要拿来做投影 / 柔光。
fn stroke_mask(path: &Path, pw: u32, ph: u32, width: f32) -> Vec<u8> {
    let mut pix = Pixmap::new(pw, ph).unwrap();
    let mut paint = Paint::default();
    paint.set_color(Color::WHITE);
    paint.anti_alias = true;
    let st = Stroke { width, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Stroke::default() };
    pix.stroke_path(path, &paint, &st, Transform::identity(), None);
    pix.pixels().iter().map(|p| p.alpha()).collect()
}

/// 把 kubai 的一条 SVG path（画布 `viewBox="0 -3 31 31"`，31 单位见方）
/// 解析成 tiny-skia 的路径段，**每个点先过 `map`** 再追加进 `pb`。
///
/// 走 `resvg::usvg` 而不是自己写解析：弧线（`A`）会被它自动转成三次贝塞尔，
/// 曲线控制点做仿射映射是精确的，所以玻璃压扁时图标不会变形失真。
fn push_icon(pb: &mut PathBuilder, d: &str, map: &impl Fn(f32, f32) -> P) {
    fn walk(pb: &mut PathBuilder, nodes: &[resvg::usvg::Node], map: &impl Fn(f32, f32) -> P) {
        for node in nodes {
            match node {
                resvg::usvg::Node::Group(g) => walk(pb, g.children(), map),
                resvg::usvg::Node::Path(p) => {
                    use resvg::tiny_skia::PathSegment::*;
                    for seg in p.data().segments() {
                        match seg {
                            MoveTo(p) => {
                                let q = map(p.x, p.y);
                                pb.move_to(q.0, q.1);
                            }
                            LineTo(p) => {
                                let q = map(p.x, p.y);
                                pb.line_to(q.0, q.1);
                            }
                            QuadTo(c, p) => {
                                let (a, b) = (map(c.x, c.y), map(p.x, p.y));
                                pb.quad_to(a.0, a.1, b.0, b.1);
                            }
                            CubicTo(c1, c2, p) => {
                                let (a, b, c) = (map(c1.x, c1.y), map(c2.x, c2.y), map(p.x, p.y));
                                pb.cubic_to(a.0, a.1, b.0, b.1, c.0, c.1);
                            }
                            Close => pb.close(),
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let xml = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 -3 31 31"><path d="{d}"/></svg>"##
    );
    let Ok(tree) = resvg::usvg::Tree::from_str(&xml, &resvg::usvg::Options::default()) else {
        return;
    };
    walk(pb, tree.root().children(), map);
}

/// 玻璃上图标的线宽：kubai 原生是 `1.4/31` 边长，玻璃上要更实（用户 11-19：
/// 「描边变粗」），放大一档；压扁时竖向跟着收细，一体感才对。
fn lw_of(side: f32, sy: f32) -> f32 {
    (side * 1.4 / 31.0 * 1.75).max(1.0) * (0.62 + 0.38 * sy)
}

/// 三次盒式模糊近似高斯（对 alpha 掩膜做，逐行/逐列滑动窗口求和）。
fn blur(mask: &mut [u8], w: usize, h: usize, radius: usize) {
    if radius == 0 || w == 0 || h == 0 {
        return;
    }
    let mut tmp = vec![0u8; mask.len()];
    let mut prefix = vec![0u32; w.max(h) + 1];
    for _ in 0..3 {
        // 横向
        for y in 0..h {
            let row = &mask[y * w..(y + 1) * w];
            prefix[0] = 0;
            for x in 0..w {
                prefix[x + 1] = prefix[x] + row[x] as u32;
            }
            for x in 0..w {
                let lo = x.saturating_sub(radius);
                let hi = (x + radius + 1).min(w);
                tmp[y * w + x] = ((prefix[hi] - prefix[lo]) / (hi - lo) as u32) as u8;
            }
        }
        mask.copy_from_slice(&tmp);
        // 纵向
        for x in 0..w {
            prefix[0] = 0;
            for y in 0..h {
                prefix[y + 1] = prefix[y] + mask[y * w + x] as u32;
            }
            for y in 0..h {
                let lo = y.saturating_sub(radius);
                let hi = (y + radius + 1).min(h);
                tmp[y * w + x] = ((prefix[hi] - prefix[lo]) / (hi - lo) as u32) as u8;
            }
        }
        mask.copy_from_slice(&tmp);
    }
}

/// 把 mask 以某个颜色叠到画布上（预乘 alpha 的 over 合成）。
fn stamp(dst: &mut Pixmap, mask: &[u8], rgb: (u8, u8, u8), alpha: u8) {
    let data = dst.data_mut();
    for (i, &m) in mask.iter().enumerate() {
        let cov = (m as u32 * alpha as u32 / 255) as u32;
        if cov == 0 {
            continue;
        }
        let ia = 255 - cov;
        let off = i * 4;
        for c in 0..3 {
            let sc = match c {
                0 => rgb.0,
                1 => rgb.1,
                _ => rgb.2,
            } as u32;
            let s = sc * cov / 255;
            data[off + c] = (s + data[off + c] as u32 * ia / 255).min(255) as u8;
        }
        data[off + 3] = (cov + data[off + 3] as u32 * ia / 255).min(255) as u8;
    }
}

/// 把画布上一块矩形先模糊掉（只动 RGB）——磨砂玻璃的关键一步。
///
/// 前片如果只是「半透明色块」，后面那张纸的轮廓还是清清楚楚地透出来，
/// 看着像一块灰塑料；参考图里玻璃后面是**糊成一片**的纸影。所以先对
/// 前片覆盖的区域做三次盒式模糊，再盖半透明片。
fn frost_rect(pix: &mut Pixmap, mask: &[u8], radius: usize) {
    let w = pix.width() as usize;
    let h = pix.height() as usize;
    let (x0, y0, rw, rh) = (0usize, 0usize, w, h);
    if rw < 2 || rh < 2 || radius == 0 {
        return;
    }
    let mut buf: Vec<[u8; 4]> = Vec::with_capacity(rw * rh);
    {
        let data = pix.data();
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                buf.push([data[off], data[off + 1], data[off + 2], data[off + 3]]);
            }
        }
    }
    let mut src = buf.clone();
    for _ in 0..3 {
        // 横
        for y in 0..rh {
            for x in 0..rw {
                let lo = x.saturating_sub(radius);
                let hi = (x + radius + 1).min(rw);
                let n = (hi - lo) as u32;
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for xx in lo..hi {
                    let p = src[y * rw + xx];
                    r += p[0] as u32;
                    g += p[1] as u32;
                    b += p[2] as u32;
                }
                let q = &mut buf[y * rw + x];
                q[0] = (r / n) as u8;
                q[1] = (g / n) as u8;
                q[2] = (b / n) as u8;
            }
        }
        std::mem::swap(&mut buf, &mut src);
        // 纵
        for x in 0..rw {
            for y in 0..rh {
                let lo = y.saturating_sub(radius);
                let hi = (y + radius + 1).min(rh);
                let n = (hi - lo) as u32;
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for yy in lo..hi {
                    let p = src[yy * rw + x];
                    r += p[0] as u32;
                    g += p[1] as u32;
                    b += p[2] as u32;
                }
                let q = &mut buf[y * rw + x];
                q[0] = (r / n) as u8;
                q[1] = (g / n) as u8;
                q[2] = (b / n) as u8;
            }
        }
        std::mem::swap(&mut buf, &mut src);
    }
    let data = pix.data_mut();
    for y in 0..rh {
        for x in 0..rw {
            let off = ((y0 + y) * w + (x0 + x)) * 4;
            let p = src[y * rw + x];
            // 按玻璃的形状掩膜混合：矩形硬边模糊会在玻璃外面糊出一块方块，
            // 那块方角的痕迹就是「玻璃看着歪」的来源。
            let a = mask[off / 4] as u32;
            for c in 0..3 {
                let orig = data[off + c] as u32;
                data[off + c] = ((p[c] as u32 * a + orig * (255 - a)) / 255) as u8;
            }
        }
    }
}

fn fill_grad(pix: &mut Pixmap, path: &Path, from: P, to: P, stops: &[(f32, u32)]) {
    let mut paint = Paint::default();
    paint.anti_alias = true;
    let gs: Vec<GradientStop> = stops
        .iter()
        .map(|(o, c)| {
            GradientStop::new(
                *o,
                Color::from_rgba8((*c >> 24) as u8, (*c >> 16) as u8, (*c >> 8) as u8, (*c) as u8),
            )
        })
        .collect();
    paint.shader = LinearGradient::new(
        Point::from_xy(from.0, from.1),
        Point::from_xy(to.0, to.1),
        gs,
        SpreadMode::Pad,
        Transform::identity(),
    )
    .unwrap();
    pix.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
}

fn stroke(pix: &mut Pixmap, path: &Path, width: f32, color: u32) {
    let mut paint = Paint::default();
    paint.anti_alias = true;
    paint.set_color(Color::from_rgba8(
        (color >> 24) as u8,
        (color >> 16) as u8,
        (color >> 8) as u8,
        (color) as u8,
    ));
    let st = Stroke { width, ..Stroke::default() };
    pix.stroke_path(path, &paint, &st, Transform::identity(), None);
}

/// 画一整枚图标，输出预乘 RGBA（调用方再换序成 BGRA）。
///
/// `open`：0 = 静止、1 = 指针停住。**不是整体放大**（用户明确否掉了）：
/// 背板（后面那块灰的）微微撑开、前片玻璃 y 向压扁并左右张开（像翻开）、
/// 三张纸从玻璃里散出来 —— 后面的往左、前面的往右，同时各自回正一点。
/// `icon`：玻璃上那颗 logo 的 kubai 名字 —— 和左栏图标**同一个来源**，
/// 左栏换了这里就换（用户 2026-11-19：「一一对应，两边同步」）。
/// 位图里整只图标相对方框的**上下留白比例**。
///
/// 宽高取 `min(bw,bh)*0.84`，再按 `body = w*0.889`、`tab = body*0.105` 拼起来，
/// 整只实高只有边长的 ~82.5%，剩下的平均分给上下两边 —— 每边 ~8.7%。
/// 卡片排版要把名字贴到图标底边，得先减掉这段「空的」，否则文字离图标老远。
pub const INK_PAD_Y: f32 = 0.0874;

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub enum Tint { Color(u32), Paper }

pub fn image(cw: f32, ch: f32, scale: f32, dark: bool, tint: Tint, open: f32, icon: &str) -> (u32, u32, Vec<u8>) {
    let paper = tint == Tint::Paper;
    let tint = match tint { Tint::Color(color) => color, Tint::Paper => 0xe4d7b2 };
    // 名字不在库里的（旧配置、别的图标包）退回默认那颗 —— 跟左栏 `kubai::element` 同一条兜底。
    let icon = if crate::kubai::has(icon) { icon } else { "folder" };
    let o = open.clamp(0.0, 1.0);
    let pw = ((cw * scale).round() as u32).max(1);
    let ph = ((ch * scale).round() as u32).max(1);
    let mut pix = Pixmap::new(pw, ph).unwrap();
    let s = scale;
    let (bw, bh) = (cw * s, ch * s);
    let mut w = bw.min(bh) * 0.84;
    let mut body = w * 0.889;
    if body > bh * 0.97 {
        let k = bh * 0.97 / body;
        w *= k;
        body *= k;
    }
    let tab = body * 0.105;
    let ox = (bw - w) / 2.0;
    // 整只（tab + body）在方框里垂直居中；之前按 body 算 0.86 会整体偏下，
    // 卡片里看着像掉在底部。
    let oy = ((bh - (body + tab)) / 2.0).max(0.0);
    let r = w * 0.108;
    // 背板左上角（tab 端）的圆角：和主圆角一样大，参考图那个角很圆。
    let rt = r * 0.95;
    // 悬停时背板以**底边中点**为锚撑开 5%（往上、往左右长）——
    // 底边钉住，视觉上就是「里面被抽出来了」，而不是整只图标放大。
    let grow = 1.0 + 0.05 * o;
    let (pw2, body2, tab2) = (w * grow, body * grow, tab * grow);
    let ox2 = ox + (w - pw2) / 2.0;
    let oy2 = oy + (tab + body) - (tab2 + body2);
    let plate_path = plate(pw2, body2, tab2, r * grow, rt * grow, ox2, oy2);
    let (uw, uh) = (pw as usize, ph as usize);

    // ---- 背板落在卡片上的柔影：三层真模糊。
    // 阴影：浅色主题下压掉一半。原来那三档是按深色玻璃调的，
    // 落在白色卡片上会糊成一团灰（用户 2026-12-02「亮色下颜色太重」）。
    for (dy, rad, a) in [(3.0f32, 4.0f32, 0x38u8), (6.5, 7.0, 0x1e), (10.0, 9.0, 0x0f)] {
        let a = if dark { a } else { (a as f32 * 0.45) as u8 };
        let mut m = mask_of(&plate_path, pw, ph);
        blur(&mut m, uw, uh, (rad * s) as usize);
        // 偏移：直接按行移位
        let shift = ((dy * s) as usize).min(uh.saturating_sub(1));
        let mut sm = vec![0u8; m.len()];
        sm[shift * uw..].copy_from_slice(&m[..m.len() - shift * uw]);
        stamp(&mut pix, &sm, (0, 0, 0), a);
    }

    // ---- 背板本体。
    // 背板颜色跟着**文件夹颜色**走（用户：左右两边的颜色风格要同步）。
    // tint 是左栏图标那种颜色，压暗三档当渐变；没设颜色的文件夹给的是主题图标色，
    // 压出来正好就是原来的深灰蓝。
    // 先往中性灰里褪一半饱和度，再压暗：直接压暗会得到很艳的紫/绿，
    // 和左栏那种柔和图标色不是一个风格。玻璃也用这份柔化后的色。
    let soft = mix(tint, 0x9aa2ae, 0.55);
    if dark {
        let top = shade(soft, 0.72);
        let mid = shade(soft, 0.58);
        let bot = shade(soft, 0.48);
        fill_grad(
            &mut pix,
            &plate_path,
            (ox2, oy2),
            (ox2, oy2 + body2),
            &[(0.0, (top << 8) | 0xff), (0.55, (mid << 8) | 0xff), (1.0, (bot << 8) | 0xff)],
        );
        stroke(&mut pix, &plate_path, 1.0 * s, 0xffffff18);
    } else {
        // 浅色：几乎纯白的背板，只留一点点 tint 让不同颜色的文件夹还能分出来。
        // 原来 0.18 / 0.22 的混色比例会让没法染色的文件夹（主题墨色）显得灰。
        let top = if paper { 0xf6edd2 } else { mix(0xfdfeff, tint, 0.07) };
        let bot = if paper { 0xd6c8a4 } else { mix(0xeef2f6, tint, 0.10) };
        fill_grad(
            &mut pix,
            &plate_path,
            (ox2, oy2),
            (ox2, oy2 + body2),
            &[(0.0, (top << 8) | 0xff), (1.0, (bot << 8) | 0xff)],
        );
        stroke(&mut pix, &plate_path, 1.0 * s, 0xffffffaa);
    }

    // ---- 纸叠：一摞**斜着**放的纸（左高右低 ~9.5°，整张转，不是把角切掉）。
    // 参考图调高对比度后量：纸宽 0.75w、顶边距背板顶 17%、倾角 9.7°。
    let pw_paper = w * 0.680;
    let ph_paper = body * 0.540;
    let cx = ox + w * 0.465;
    let cy = oy + body * 0.610;
    // 后面的纸更暗、且沿法线方向错开半个纸边 —— 「三张纸」要能数得出来。
    // 错开＝绕**右下角**旋转（用户：右下角是锚点，上方像扇子张开）。
    // 不能各转各的中心 —— 那样是四张纸各自歪，不是一个纸叠。
    let ax = cx + pw_paper * 0.5;
    let ay = cy + ph_paper * 0.5;
    // 层间除了绕锚点转，还要再沿竖直方向错开一截 —— 只靠角度差，
    // 上方那摞纸看着「不厚」，数不出层。
    // 悬停时三张纸**绕同一个右下角锚点多转一点**散开（用户：以右下角为锚点旋转，
    // 位移保留但少点）：后面的纸转得最多（+9°）、前面的几乎不动，
    // 扇面从上排往下依次收拢；水平位移 ±7% 宽负责「左右错位」的那一下。
    // 整叠纸相对原来的量测值**整体左转 5°**（逆时针，角度取负；2026-11-19 用户）。
    // 正角在屏幕坐标里是右端往下，所以「往左转」= 减角度。
    const TILT: f32 = -5.0;
    // 浅色主题那一套纸也整体提亮：原来最暗的一张 0xc2cad5 在白底上像蒙了灰。
    let sheets: [(f32, f32, u32, u32, f32, f32, f32); 3] = if dark {
        [
            (12.6, -0.034, 0xc2cad5ff, 0x7e8ca3ff, -0.070, -0.045, 9.0),
            (10.4, -0.017, 0xe4e9f0ff, 0x8b99b0ff, 0.0, -0.026, 4.5),
            (8.2, 0.0, 0xffffffff, 0x9fadc4ff, 0.070, -0.006, 1.0),
        ]
    } else if paper {
        [
            (12.6, -0.034, 0xeee5cbff, 0xcabf9fff, -0.070, -0.045, 9.0),
            (10.4, -0.017, 0xfbf6e8ff, 0xe1d5b6ff, 0.0, -0.026, 4.5),
            (8.2, 0.0, 0xfffffbff, 0xf1ead5ff, 0.070, -0.006, 1.0),
        ]
    } else {
        [
            (12.6, -0.034, 0xdde5eeff, 0xa9b6c8ff, -0.070, -0.045, 9.0),
            (10.4, -0.017, 0xf1f5faff, 0xbcc8d8ff, 0.0, -0.026, 4.5),
            (8.2, 0.0, 0xffffffff, 0xc9d4e2ff, 0.070, -0.006, 1.0),
        ]
    };
    for (i, (deg, dy, top_c, bot_c, spread, rise, drot)) in sheets.iter().enumerate() {
        let rad = (*deg + TILT + drot * o).to_radians();
        let (sn, cs) = rad.sin_cos();
        let (vx, vy) = (-pw_paper / 2.0, -ph_paper / 2.0);
        let ccx = ax + vx * cs - vy * sn + w * spread * o;
        let ccy = ay + vx * sn + vy * cs + body * (dy + rise * o);
        let path = rr(ccx, ccy, pw_paper, ph_paper, pw_paper * 0.055, rad, 0.0, 0.0);
        for (sdy, rad_b, a) in [
            (2.4f32, 1.0f32, if i == 0 { 0x48 } else { 0x2a }),
            (4.2, 1.7, 0x14),
        ] {
            let mut m = mask_of(&path, pw, ph);
            blur(&mut m, uw, uh, (rad_b * s) as usize);
            let shift = ((sdy * s) as usize).min(uh.saturating_sub(1));
            let mut sm = vec![0u8; m.len()];
            sm[shift * uw..].copy_from_slice(&m[..m.len() - shift * uw]);
            stamp(&mut pix, &sm, (10, 12, 16), a);
        }
        // 纸自身的明暗：**右下暗、左上亮**（斜向渐变），像被玻璃压出来的一道影子。
        fill_grad(
            &mut pix,
            &path,
            (ccx + pw_paper * 0.42, ccy + ph_paper * 0.46),
            (ccx - pw_paper * 0.42, ccy - ph_paper * 0.46),
            &[(0.0, *bot_c), (1.0, *top_c)],
        );
        stroke(&mut pix, &path, 0.8 * s, if dark { 0xffffff9a } else { 0xffffffd4 });
    }

    // ---- 前片：**正的圆角矩形**挡在纸前面（用户要的那块玻璃）。
    let gy = oy + body * 0.420;
    let pbot = oy + body - body * 0.008;
    // 悬停：底边钉住、顶边往下压（y 向压扁 ~22%），左右各张开 3% ——
    // 像把文件夹前襟翻开，露出的纸更多。**不是**把整块放大。
    let gy = gy + (pbot - gy) * 0.22 * o;
    let pcx = ox + w / 2.0;
    let pwid = w * (1.0 + 0.06 * o);
    let pcy = (gy + pbot) / 2.0;
    let phh = pbot - gy;
    let pr = w * 0.090 * (1.0 + 0.06 * o);
    let panel_path = rr(pcx, pcy, pwid, phh, pr, 0.0, 0.0, 0.0);
    // 形状已经验过，这里开透明：先按玻璃形状把后面的画面模糊（磨砂），
    // 再盖一层半透明渐变 —— 纸只留一团柔影，不会透出硬边。
    let panel_mask = mask_of(&panel_path, pw, ph);
    frost_rect(&mut pix, &panel_mask, (3.0 * s) as usize);
    if dark {
        // 透明度从上往下递减（底部更实、顶部更透）：alpha 0x50 → 0xaa。
        // 底部几乎不透，往上很快放开 —— 不透明段集中在最下面三成。
        // 全程平滑，节点等距分布：任何两档之间的跳变都会在玻璃上留一条横线。
        fill_grad(&mut pix, &panel_path, (pcx, gy), (pcx, pbot), &[
            (0.0, (mix(0xd8e0ea, soft, 0.18) << 8) | 0x44),
            (0.30, 0xcbd4e05c),
            (0.62, (mix(0xb4bfcd, soft, 0.18) << 8) | 0x80),
            (0.85, 0x9da8b7a6),
            (1.0, (mix(0x8b96a4, soft, 0.18) << 8) | 0xc6),
        ]);
    } else if paper {
        fill_grad(&mut pix, &panel_path, (pcx, gy), (pcx, pbot), &[
            (0.0, 0xfffcf184), (0.30, 0xf7efd8ac), (0.62, 0xeee4c8bc),
            (0.85, 0xe6d9b9cd), (1.0, 0xddcfadda),
        ]);
    } else {
        // 浅色：磨砂玻璃整体抬到接近白色，底部也只留一点灰，
        // 否则和白卡片叠在一起是一块脏灰（用户 2026-12-02）。
        fill_grad(&mut pix, &panel_path, (pcx, gy), (pcx, pbot), &[
            (0.0, 0xfbfdff66),
            (0.30, 0xf4f8fca0),
            (0.62, 0xecf1f7b8),
            (0.85, 0xe4eaf2c8),
            (1.0, 0xdde4edd4),
        ]);
    }
    // 参考图那圈白边很明显，1.4px。
    // 描边也不再是纯白：参考图那圈边是磨砂玻璃的高光，比纸暗一档。
    stroke(&mut pix, &panel_path, 1.4 * s, if dark { 0xb9c3cf96 } else if paper { 0xf6eed8e0 } else { 0xeef3f8e0 });

    // ---- 玻璃上的 logo：**跟左栏那颗图标一一对应**。
    // 用户在左栏改了图标（`settings.folder_icons`），这里就跟着改；两边同一颗。
    // 唯一的差别是这里**去掉它的展开/悬停动画**，固定成静止帧。
    // 另外它和玻璃是**一体**的：画在玻璃未压扁的坐标系里，再套同一个压扁映射，
    // 悬停时图标跟着玻璃一起变矮 —— 不会浮在玻璃上。
    {
        // 未压扁时的玻璃几何（和上面 `gy` 之前那份一致）。
        let gy0 = oy + body * 0.420;
        let pbot0 = oy + body - body * 0.008;
        let phh0 = pbot0 - gy0;
        let pcy0 = (gy0 + pbot0) / 2.0;
        let sy = phh / phh0;
        let sx = pwid / w;
        // 与玻璃压扁同构的映射：底边钉住，顶边下压。
        let map = |x: f32, y: f32| -> P { (pcx + (x - pcx) * sx, pbot + (y - pbot) * sy) };

        let side = w * 0.235; // 图标边长（kubai 的 31 单位映射到这么多像素）
        let bcx = pcx;
        let bcy = pcy0 + phh0 * 0.045;
        // kubai 画布是 `0 -3 31 31`：中心 (15.5, 12.5)。
        let to_glass = |x: f32, y: f32| -> P {
            map(bcx + (x - 15.5) * side / 31.0, bcy + (y + 3.0 - 15.5) * side / 31.0)
        };

        let mut stroke_pb = PathBuilder::new();
        for d in crate::kubai::rest_strokes(icon) {
            push_icon(&mut stroke_pb, d, &to_glass);
        }
        let stroke_path = stroke_pb.finish();
        let mut fill_pb = PathBuilder::new();
        for d in crate::kubai::rest_fills(icon) {
            push_icon(&mut fill_pb, d, &to_glass);
        }
        let fill_path = fill_pb.finish();

        if let Some(path) = stroke_path.as_ref().or(fill_path.as_ref()) {
            // 投影：用户 11-19 追评「柔和一点」，但距离仍然要近 ——
            // 玻璃是凸的，图标像刻在它里面，不能飘。
            let mut shadow = stroke_mask(path, pw, ph, lw_of(side, sy) * 1.25);
            blur(&mut shadow, uw, uh, (2.0 * s) as usize);
            let sh = ((side * 0.05 * sy) as usize).min(uh.saturating_sub(1));
            let mut sm = vec![0u8; shadow.len()];
            sm[sh * uw..].copy_from_slice(&shadow[..shadow.len() - sh * uw]);
            stamp(&mut pix, &sm, (4, 6, 10), if dark { 0x62 } else { 0x38 });
            // 一圈很淡的柔光：磨砂玻璃上的高光，不是贴上去的矢量图。
            let mut glow = stroke_mask(path, pw, ph, lw_of(side, sy) * 2.4);
            blur(&mut glow, uw, uh, (1.4 * s) as usize);
            stamp(&mut pix, &glow, if dark { (236, 242, 248) } else { (84, 95, 110) }, 0x1c);
        }
        // 有填充层的图标（实心圆底之类）先铺底，再描边压在上面。
        // 玻璃上的 logo 也是「重色」的一部分：浅色下从深墨改成中灰、透明度再降一档。
        let ink: u32 = if dark { 0xe8eef6 } else if paper { 0x736449 } else { 0x66717f };
        if let Some(path) = fill_path.as_ref() {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            paint.set_color(Color::from_rgba8(
                (ink >> 16) as u8,
                (ink >> 8) as u8,
                (ink) as u8,
                if dark { 60 } else { 44 },
            ));
            pix.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
        }
        if let Some(path) = stroke_path.as_ref() {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            paint.set_color(Color::from_rgba8(
                (ink >> 16) as u8,
                (ink >> 8) as u8,
                (ink) as u8,
                if dark { 0xf0 } else { 0xc2 },
            ));
            let st = Stroke {
                width: lw_of(side, sy),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            pix.stroke_path(path, &paint, &st, Transform::identity(), None);
        }
    }
    #[cfg(test)]
    eprintln!("geom ox={ox:.1} oy={oy:.1} w={w:.1} body={body:.1} gy={gy:.1} pbot={pbot:.1} pr={pr:.1} ph={ph} bh={bh}");

    (pw, ph, pix.data().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yellow_folder_keeps_warm_front_at_rest_and_open() {
        for level in [0.,1.] {
            let (w,h,data) = image(120.,120.,1.,false,Tint::Paper,level,"folder");
            let i = ((h*7/10*w + w/3)*4) as usize;
            let warmth = data[i].saturating_sub(data[i+2]);
            assert!((16..=48).contains(&warmth), "paper folder R-B = {warmth}");
        }
    }

    /// 悬停动画逐帧导出 + 计时：卡片实际尺寸约 131 逻辑像素、2x 光栅化。
    #[test]
    fn dump_raster() {
        const ICON: &str = "circle-check";
        let dir = r"../../build-logs\folder-preview";
        std::fs::create_dir_all(dir).ok();
        // 顺便各导一张别的图标，肉眼确认「一一对应」搬的是同一颗。
        for name in ["folder", "camera", "box", "star"] {
            let (w, h, data) = image(131.0, 131.0, 2.0, true, Tint::Color(0x4a9eff), 0.0, name);
            image::RgbaImage::from_raw(w, h, data).unwrap().save(format!(r"{dir}\icon-{name}.png")).unwrap();
        }
        for i in 0..=8 {
            let o = i as f32 / 8.0;
            let (w, h, data) = image(131.0, 131.0, 2.0, true, Tint::Color(0x4a9eff), o, ICON);
            let img = image::RgbaImage::from_raw(w, h, data).unwrap();
            img.save(format!(r"{dir}\hover-{i}.png")).unwrap();
        }
        let start = std::time::Instant::now();
        for _ in 0..10 {
            let _ = image(131.0, 131.0, 2.0, true, Tint::Color(0x4a9eff), 0.5, ICON);
        }
        println!("单帧光栅化 {:.1} ms", start.elapsed().as_secs_f64() * 100.0);
    }
}