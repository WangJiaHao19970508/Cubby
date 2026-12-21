//! Kubai 两帧几何与保存名称直接复用 egui 数据；GPUI 原生路径绘制。
use gpui::{prelude::*, *};
use std::{collections::{HashMap, HashSet}, sync::LazyLock, cell::RefCell};

mod data;
const SAMPLES: usize = 36;
pub type Line = Vec<(f32, f32)>;
#[derive(Clone)]
pub struct Geometry { pub strokes: Vec<(Line, Line)>, pub fills: Vec<(Line, Line)> }
static GEOMETRY: LazyLock<HashMap<&'static str, Geometry>> = LazyLock::new(|| {
    data::ICONS.iter().map(|i| {
        let pair = |a: &[&str], b: &[&str]| a.iter().zip(b).map(|(a,b)| (sample(a), sample(b))).collect();
        let mut geom = Geometry { strokes: pair(i.rest_stroke,i.hover_stroke), fills: pair(i.rest_fill,i.hover_fill) };
        normalize(&mut geom);
        (i.name, geom)
    }).collect()
});

/// 画布在数据坐标里是 x∈[0,31]、y∈[-3,28]（`viewBox="0 -3 31 31"`）。
///
/// 生成物里有两类毛病（用户 2026-11-21 截图指出「这三个图片显示不正确」）：
/// 1. 整颗图标的坐标不在画布内（`syringe` 是从 (-9.8,-5.8) 画的）→ 被裁掉一半。
///    这里按包围盒把它平移回画布中心。
/// 2. 个别图标带一个和主体完全不挨着的小方块（`watch` 左上角 3×4.4 那个）→ 看着像坏点。
///    把「很小 + 和其余部分毫无重叠」的路径删掉。
fn normalize(geom: &mut Geometry) {
    let mut all: Vec<(f32, f32)> = Vec::new();
    for (rest, _) in geom.strokes.iter().chain(&geom.fills) { all.extend(rest.iter().copied()); }
    if all.is_empty() { return; }
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for (x, y) in &all {
        x0 = x0.min(*x); x1 = x1.max(*x); y0 = y0.min(*y); y1 = y1.max(*y);
    }
    // 1) 出画布就整体平移（两帧一起动，动画照样对得上）。
    if x0 < 0.0 || y0 < -3.0 || x1 > 31.0 || y1 > 28.0 {
        let dx = 15.5 - (x0 + x1) / 2.0;
        let dy = 12.5 - (y0 + y1) / 2.0;
        for (rest, hover) in geom.strokes.iter_mut().chain(geom.fills.iter_mut()) {
            for p in rest.iter_mut().chain(hover.iter_mut()) { p.0 += dx; p.1 += dy; }
        }
        for (rest, _) in geom.strokes.iter().chain(&geom.fills) {
            for (x, y) in rest { x0 = x0.min(*x); x1 = x1.max(*x); y0 = y0.min(*y); y1 = y1.max(*y); }
        }
    }
    // 2) 删掉「孤立的小方块」——注意先按 rest 帧算，两帧同进同出。
    let drop_at = |paths: &Vec<(Line, Line)>, index: usize, others: &[(f32, f32, f32, f32)]| {
        let (rest, _) = &paths[index];
        let (mut ax, mut ay, mut bx, mut by) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (x, y) in rest { ax = ax.min(*x); bx = bx.max(*x); ay = ay.min(*y); by = by.max(*y); }
        if (bx - ax) * (by - ay) > 30.0 { return false; }
        !others.iter().any(|(ox0, oy0, ox1, oy1)| ax <= *ox1 && bx >= *ox0 && ay <= *oy1 && by >= *oy0)
    };
    for slots in [0, 1] {
        let paths = if slots == 0 { &mut geom.strokes } else { &mut geom.fills };
        if paths.len() < 2 { continue; }
        let boxes: Vec<(f32, f32, f32, f32)> = paths.iter().map(|(rest, _)| {
            let (mut ax, mut ay, mut bx, mut by) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            for (x, y) in rest { ax = ax.min(*x); bx = bx.max(*x); ay = ay.min(*y); by = by.max(*y); }
            (ax, ay, bx, by)
        }).collect();
        let mut keep = vec![true; paths.len()];
        for i in 0..paths.len() {
            let others: Vec<_> = boxes.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, b)| *b).collect();
            if drop_at(paths, i, &others) { keep[i] = false; }
        }
        let mut i = 0;
        paths.retain(|_| { let k = keep[i]; i += 1; k });
        let _ = (x0, y0, x1, y1);
    }
}
/// 只读地取一颗图标的（已归一化的）几何：给诊断用的图标大图辨认。
pub fn geometry(name: &str) -> Option<&'static Geometry> { GEOMETRY.get(name) }

pub fn names() -> impl Iterator<Item=&'static str> {
    // 用户在 icons.json 里停用的那几颗不出现在「更换图标」网格里。
    data::ICONS.iter().enumerate()
        .filter(|(index, _)| !crate::iconcfg::library_off(index + 1))
        .map(|(_, icon)| icon.name)
}

/// 把用户给的 SVG 变成和内置图标同一套「采样后的几何」：描边类画 1.4px，填充类铺 46/255。
fn geometry_from_svg(svg: &str) -> Geometry {
    let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default()).expect("自定义图标 SVG 解析失败");
    let size = tree.size();
    // 统一缩放到内置库那张 31 的画布（`viewBox="0 -3 31 31"`，绘制时还会 +3）。
    let scale = 31.0 / size.width().max(size.height()).max(1.0);
    let mut strokes = Vec::new();
    let mut fills = Vec::new();
    let mut nodes: Vec<_> = tree.root().children().iter().collect();
    while let Some(node) = nodes.pop() {
        if let resvg::usvg::Node::Group(group) = node { nodes.extend(group.children().iter().rev()); }
        if let resvg::usvg::Node::Path(path) = node {
            let mut points = Vec::new();
            sample_path(path, &mut points);
            let mut line = resample(points, "M0 0");
            for p in line.iter_mut() { p.0 *= scale; p.1 = p.1 * scale - 3.0; }
            let pair = (line.clone(), line);
            if path.fill().is_some() { fills.push(pair) } else { strokes.push(pair) }
        }
    }
    Geometry { strokes, fills }
}

/// 编号（1 起）→ 图标名。
pub fn name_at(index: usize) -> Option<&'static str> {
    data::ICONS.get(index.checked_sub(1)?).map(|icon| icon.name)
}

/// 按用户配置把名字解析成「实际要画的那一颗」：停用 → 退回 folder；换了 → 换成目标那颗。
fn resolved(name: &str) -> String {
    let Some(index) = data::ICONS.iter().position(|icon| icon.name == name) else { return name.to_string() };
    if crate::iconcfg::library_off(index + 1) { return "folder".to_string(); }
    if let Some(target) = crate::iconcfg::library_to(index + 1) {
        if let Some(found) = name_at(target) { return found.to_string(); }
    }
    name.to_string()
}
pub fn has(name: &str) -> bool { data::ICONS.iter().any(|i| i.name == name) }
/// 静止帧的几何（`viewBox="0 -3 31 31"`）：给别处光栅化复用同一颗图标
/// —— 子文件夹玻璃上的 logo 就靠它跟左栏图标**一一对应**。
pub fn rest_strokes(name: &str) -> &'static [&'static str] {
    data::ICONS.iter().find(|i| i.name == name).map(|i| i.rest_stroke).unwrap_or(&[])
}
pub fn rest_fills(name: &str) -> &'static [&'static str] {
    data::ICONS.iter().find(|i| i.name == name).map(|i| i.rest_fill).unwrap_or(&[])
}
fn sample(d: &str) -> Line {
    let xml = format!(r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 -3 31 31"><path fill="none" stroke="#fff" d="{d}"/></svg>"##);
    let tree = resvg::usvg::Tree::from_str(&xml, &resvg::usvg::Options::default()).expect("内置 Kubai 路径");
    let mut points = Vec::new();
    let mut nodes: Vec<_> = tree.root().children().iter().collect();
    while let Some(node) = nodes.pop() {
        if let resvg::usvg::Node::Group(group) = node {nodes.extend(group.children().iter().rev());}
        if let resvg::usvg::Node::Path(path) = node {
            sample_path(path, &mut points);
        }
    }
    resample(points, d)
}

/// 把一条 usvg 路径按固定点数重采样，追加进 `points`。
fn sample_path(path: &resvg::usvg::Path, points: &mut Vec<(f32, f32)>) {
    {
        let mut current = (0.,0.);
            let mut start = current;
            for s in path.data().segments() {
                use resvg::tiny_skia::PathSegment::*;
                match s {
                    MoveTo(p) => { current=(p.x,p.y); start=current; points.push(current); }
                    LineTo(p) => { current=(p.x,p.y); points.push(current); }
                    QuadTo(c,p) => {
                        for n in 1..=10 { let t=n as f32/10.; let u=1.-t; points.push((u*u*current.0+2.*u*t*c.x+t*t*p.x,u*u*current.1+2.*u*t*c.y+t*t*p.y)); }
                        current=(p.x,p.y);
                    }
                    CubicTo(a,b,p) => {
                        for n in 1..=10 { let t=n as f32/10.; let u=1.-t; points.push((u*u*u*current.0+3.*u*u*t*a.x+3.*u*t*t*b.x+t*t*t*p.x,u*u*u*current.1+3.*u*u*t*a.y+3.*u*t*t*b.y+t*t*t*p.y)); }
                        current=(p.x,p.y);
                    }
                Close => { points.push(start); current=start; }
            }
        }
    }
}

/// 按弧长把点列重采样成 `SAMPLES` 个点。
fn resample(points: Vec<(f32, f32)>, d: &str) -> Line {
    if points.is_empty() {
        // SVG 会剔除只有 MoveTo 的点路径；原库保留这个动画控制点。
        let coords:Vec<f32>=d.trim_start_matches(['M','m']).split(|c:char|c.is_whitespace()||c==',').filter_map(|n|n.parse().ok()).collect();
        assert_eq!(coords.len(),2,"未解析的 Kubai 路径：{d}");
        return vec![(coords[0],coords[1]);SAMPLES];
    }
    let mut lengths=vec![0.];
    for p in points.windows(2) { lengths.push(lengths.last().unwrap()+(p[1].0-p[0].0).hypot(p[1].1-p[0].1)); }
    let total=*lengths.last().unwrap();
    if total <= f32::EPSILON { return vec![points[0];SAMPLES]; }
    let mut j=0;
    (0..SAMPLES).map(|n| {
        let target=total*n as f32/(SAMPLES-1) as f32;
        while j+1<lengths.len()-1 && lengths[j+1]<target { j+=1; }
        let t=(target-lengths[j])/(lengths[j+1]-lengths[j]).max(f32::EPSILON);
        (points[j].0+(points[j+1].0-points[j].0)*t,points[j].1+(points[j+1].1-points[j].1)*t)
    }).collect()
}
#[derive(Clone, Copy)]
struct Motion { value: f32, target: f32 }
thread_local! {
    /// 图标库某颗被用户换成自己的 SVG 时，按编号缓存现算的几何。
    static CUSTOM: RefCell<HashMap<usize, Geometry>> = RefCell::new(HashMap::new());
    static MOTION: RefCell<HashMap<String, Motion>> = RefCell::new(HashMap::new());
    /// 由外层元素的 `on_hover` 写入。canvas paint 里读 `mouse_position()`
    /// 在 GPUI 下并不可靠，用它做动画会「完全不动」。
    static HOVER: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

/// 由 `Root::pump`（16ms 心跳）每帧推进一次插值。
/// `request_animation_frame()` 在 canvas 里取不到当前 View，通知不到 Root，
/// 所以不能靠它驱动 —— 这也是之前图标「看着没动画」的原因。
/// 返回是否还有图标在过渡，调用方据此 `cx.notify()`。
pub fn tick() -> bool {
    const STEP: f32 = 16.0 / 180.0; // 0.18s，和 egui 的 animate_bool_with_time 一致
    MOTION.with(|states| {
        let mut states = states.borrow_mut();
        let mut animating = false;
        for state in states.values_mut() {
            let diff = state.target - state.value;
            if diff.abs() <= STEP {
                state.value = state.target;
            } else {
                state.value += diff.signum() * STEP;
                animating = true;
            }
        }
        animating
    })
}
/// `open` = 文件夹当前**是展开的**：展开就停在第二帧（开口朝下），收起回第一帧。
/// 其余按悬停做 0.18s 插值 —— 用户 2026-11-15：「正常应该是展开和关闭之间切换」。
pub fn element(id: String, name: &str, side: f32, color: u32, open: bool, cx: &mut Context<crate::Root>) -> AnyElement {
    let name = resolved(name);
    let name = if has(&name) { name } else { "folder".to_owned() };
    // 图标库里被换成用户 SVG 的那一颗：几何现算一次、按编号缓存。
    let custom: Option<std::rc::Rc<Geometry>> = data::ICONS.iter().position(|icon| icon.name == name)
        .and_then(|index| crate::iconcfg::library_svg(index + 1).map(|svg| (index, svg)))
        .map(|(index, svg)| CUSTOM.with(|cache| {
            std::rc::Rc::new(cache.borrow_mut().entry(index).or_insert_with(|| geometry_from_svg(svg)).clone())
        }));
    let hover_id = id.clone();
    let icon = canvas(|_,_,_| (), move |bounds,_,window,_| {
        let hovered = HOVER.with(|h| h.borrow().contains(&id))
            || bounds.contains(&window.mouse_position());
        // 只把目标帧记下来，插值交给 `tick()`（pump 心跳）。
        let t=MOTION.with(|states| {
            let mut states=states.borrow_mut();
            let state=states.entry(id.clone()).or_insert(Motion {value:0.,target:0.});
            state.target=if open || hovered {1.} else {0.};
            state.value
        });
        let geom: &Geometry = custom.as_deref().unwrap_or(&GEOMETRY[name.as_str()]);
        let scale=f32::from(bounds.size.width).min(f32::from(bounds.size.height))/31.;
        let map=|p:(f32,f32)| point(bounds.origin.x+px(p.0*scale),bounds.origin.y+px((p.1+3.)*scale));
        for (fill, paths) in [(true,&geom.fills),(false,&geom.strokes)] {
            for (a,b) in paths {
                let mut path=if fill {PathBuilder::fill()} else {PathBuilder::stroke(px(1.4))};
                for (n,(a,b)) in a.iter().zip(b).enumerate() { let p=map((a.0+(b.0-a.0)*t,a.1+(b.1-a.1)*t)); if n==0 {path.move_to(p)} else {path.line_to(p)} }
                if fill {path.close();}
                if let Ok(path)=path.build() { window.paint_path(path,rgba((color<<8)|if fill {46} else {255})); }
            }
        }
    }).w(px(side)).h(px(side)).flex_shrink_0();
    // 用 GPUI 自己的 hover 命中，不依赖 canvas paint 里读鼠标坐标。
    div()
        .id(SharedString::from(format!("{hover_id}-hover")))
        .on_hover(cx.listener(move |_, on: &bool, _, _| {
            HOVER.with(|h| {
                let mut h = h.borrow_mut();
                if *on { h.insert(hover_id.clone()); } else { h.remove(&hover_id); }
            });
        }))
        .child(icon)
        .into_any_element()
}
#[cfg(test)] mod tests {
    use super::*;
    #[::core::prelude::v1::test] fn every_kept_key_has_both_drawable_frames() {
        // 用户 2026-11-21 停用 198 颗（剩 133），随后又删掉显示异常的 `virus`（剩 132）；
        // `library` 里的编号按这份清单重排。
        assert_eq!(names().count(), 132);
        for name in names() { let g=&GEOMETRY[name]; assert!(!g.strokes.is_empty(),"{name}"); for (a,b) in g.strokes.iter().chain(&g.fills) { assert_eq!(a.len(),SAMPLES); assert_eq!(b.len(),SAMPLES); assert!(a.iter().chain(b).all(|p|p.0.is_finite()&&p.1.is_finite())); assert!(a.iter().chain(b).any(|p|p.0!=0.||p.1!=0.),"{name} 路径不可为空"); } }
    }
    /// 每颗（修过之后的）几何都得落在画布里，否则画出来就是被裁掉半颗（`syringe` 原来那样）。
    #[::core::prelude::v1::test] fn every_icon_fits_the_canvas() {
        for name in names() {
            let g = &GEOMETRY[name];
            for (rest, _) in g.strokes.iter().chain(&g.fills) {
                for (x, y) in rest {
                    assert!(*x > -1.5 && *x < 32.5, "{name} 横向出画布：{x}");
                    assert!(*y > -4.5 && *y < 29.5, "{name} 纵向出画布：{y}");
                }
            }
        }
    }
    /// `watch` 左上角那个和表盘不挨着的 3×4.4 小方块要被清掉（用户 2026-11-21 截图指出）。
    #[::core::prelude::v1::test] fn stray_corner_square_is_dropped() {
        let g = &GEOMETRY["watch"];
        assert!(g.strokes.iter().all(|(rest, _)| !rest.iter().all(|(x, y)| *x < 4.0 && *y < 5.0)));
    }
    /// `syringe` 原来整颗画在 (-9.8,-5.8) 一带，必须被平移回画布内。
    #[::core::prelude::v1::test] fn off_canvas_icon_is_recentered() {
        let g = &GEOMETRY["syringe"];
        let min_x = g.strokes.iter().flat_map(|(rest, _)| rest.iter().map(|p| p.0)).fold(f32::MAX, f32::min);
        assert!(min_x >= 0.0, "syringe 左边还在画布外：{min_x}");
    }
    #[::core::prelude::v1::test] fn every_icon_animates_and_keys_are_unique() {
        let mut keys=std::collections::HashSet::new();
        for i in data::ICONS {assert!(keys.insert(i.name)); assert!(i.rest_stroke!=i.hover_stroke || i.rest_fill!=i.hover_fill);assert!(has(i.name));}
    }
}
