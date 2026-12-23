//! PBR 材质球悬浮窗：共享贴图识别、GPU 球体渲染、输入槽编辑。

use std::{path::{Path, PathBuf}, sync::{Arc, mpsc}, time::{Duration, Instant}};
use gpui::{prelude::*, *};
use image::RgbaImage;
use serpent_model::{pbr::{TextureKind, TextureSet}, Camera, DisplayMode, Mesh, RenderOptions};
use crate::{Root, icon, model_gpu, win};

pub(crate) struct PbrPanel {
    pub(crate) source: PathBuf,
    pub(crate) maps: TextureSet,
    mesh: Arc<Mesh>,
    camera: Camera,
    environment: Option<Arc<serpent_model::Environment>>,
    env_index: Option<usize>,
    /// 曝光滑轨按下的 x 坐标与当时的曝光，拖动只看相对位移。
    exposure_drag: Option<(f32, f32)>,
    pub(crate) image: Option<Arc<RenderImage>>,
    rx: Option<mpsc::Receiver<Result<RgbaImage, String>>>,
    dirty: bool,
    pub(crate) dragging: bool,
    last_pointer: Option<Point<Pixels>>,
    pub(crate) error: Option<String>,
    tuning: serpent_model::MaterialTuning,
    ground: bool,
    exposure: f32,
    last_render: Instant,
}

impl PbrPanel {
    pub(crate) fn new(source: PathBuf) -> Self {
        let maps = TextureSet::for_image(&source);
        let mut mesh = sphere(64, 40);
        let error = maps.apply(&mut mesh, false).err().map(|error| format!("贴图读取失败：{error}"));
        let camera = Camera::fit(&mesh.bounds());
        let environment = serpent_model::env::preset_environment(serpent_model::env::DEFAULT_PRESET);
        let env_index = environment.as_ref().and_then(|_| serpent_model::env::PRESETS.iter().position(|preset| preset.id == serpent_model::env::DEFAULT_PRESET));
        Self { source, maps, mesh: Arc::new(mesh), camera, environment, env_index, exposure_drag: None, image: None, rx: None, dirty: true, dragging: false, last_pointer: None, error, tuning: Default::default(), ground: false, exposure: 1.0, last_render: Instant::now() - Duration::from_secs(1) }
    }
    fn rebuild(&mut self) {
        let mut mesh = sphere(64, 40);
        self.error = self.maps.apply(&mut mesh, true).err().map(|error| format!("贴图读取失败：{error}"));
        self.mesh = Arc::new(mesh);
        self.dirty = true;
    }
    pub(crate) fn clear(&mut self, kind: TextureKind) { self.maps.clear(kind); self.rebuild(); }
    pub(crate) fn set(&mut self, kind: TextureKind, path: PathBuf) {
        let decoded = if kind == TextureKind::Normal {
            serpent_model::pbr::decode_normal(&path)
        } else {
            serpent_model::pbr::decode(&path)
        };
        match decoded {
            Ok(_) => { self.maps.set(kind, path); self.rebuild(); }
            Err(error) => self.error = Some(format!("贴图读取失败：{error}")),
        }
    }
    pub(crate) fn refresh(&mut self) { self.maps = TextureSet::for_image(&self.source); self.rebuild(); }
    fn tick(&mut self) -> bool {
        let mut changed = false;
        if let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok(Ok(mut pixels)) => {
                    for p in pixels.pixels_mut() { p.0.swap(0, 2); }
                    self.image = Some(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(pixels)])));
                    self.rx = None; changed = true;
                }
                Ok(Err(error)) => { self.error = Some(error); self.rx = None; changed = true; }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => { self.error = Some("材质球渲染线程意外退出".into()); self.rx = None; changed = true; }
            }
        }
        if self.dirty && self.rx.is_none() && self.last_render.elapsed() >= Duration::from_millis(70) {
            self.dirty = false;
            self.last_render = Instant::now();
            let mesh = self.mesh.clone(); let camera = self.camera; let env = self.environment.clone();
            let ground = self.ground; let exposure = self.exposure; let tuning = self.tuning;
            let (tx, rx) = mpsc::channel(); self.rx = Some(rx);
            std::thread::spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let options = RenderOptions { width: 800, height: 640, camera, mode: DisplayMode::Pbr, environment: env.as_deref(), env_background: true, background: [28, 30, 34], ground, exposure, tuning };
                    model_gpu::render(&mesh, &options).unwrap_or_else(|| serpent_model::render(&mesh, &options))
                })).map_err(|_| "材质球渲染失败".to_string());
                let _ = tx.send(result);
            });
        }
        changed
    }
}

pub(crate) struct PbrWindow {
    pub(crate) root: Entity<Root>,
    _watch: Subscription,
}

impl Render for PbrWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = self.root.read(cx).pal();
        win::sync_chrome(window, pal.bg);
        let scale = window.scale_factor();
        win::set_drag_zones(window, win::DragZones { title_h: 42.0 * scale, left_end: 0.0, tabs: (0.0, 0.0), right_start: (f32::from(window.viewport_size().width) - 38.0) * scale });
        let panel = self.root.clone().update(cx, |root, cx| {
            if let Some(pbr) = &mut root.pbr_state.pbr { pbr.tick(); }
            let mut panel = root.pbr_panel(window, cx);
            if root.pbr_state.pbr.as_ref().is_some_and(|p| p.exposure_drag.is_some() || p.dragging) {
                panel = panel
                    .on_mouse_move(cx.listener(|s, e: &MouseMoveEvent, _, cx| {
                        let Some(pbr) = &mut s.pbr_state.pbr else { return };
                        if let Some((start_x, start_value)) = pbr.exposure_drag {
                            if win::left_button_down() {
                                let value = start_value + (f32::from(e.position.x) - start_x) / 246.0 * 3.8;
                                pbr.exposure = value.clamp(0.2, 4.0);
                                pbr.dirty = true;
                            } else { pbr.exposure_drag = None; }
                        }
                        if !win::left_button_down() { pbr.dragging = false; }
                        cx.notify();
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(|s, _, _, cx| {
                        if let Some(pbr) = &mut s.pbr_state.pbr { pbr.exposure_drag = None; pbr.dragging = false; }
                        cx.notify();
                    }));
            }
            panel
        });
        // 只维持球体绘制，其他状态变化由 Root 的观察订阅触发。
        let busy = self.root.read(cx).pbr_state.pbr.as_ref().is_some_and(|p| p.dirty || p.rx.is_some() || p.dragging || p.exposure_drag.is_some());
        if busy { window.request_animation_frame(); }
        div().size_full().font_family("Microsoft YaHei UI").text_size(px(13.)).text_color(rgb(pal.text)).bg(rgb(pal.bg)).child(panel)
    }
}

impl Root {
    pub(crate) fn set_pbr_texture(&mut self, kind: TextureKind, path: PathBuf) {
        if let Some(pbr) = &mut self.pbr_state.pbr { pbr.set(kind, path); }
    }

    pub(crate) fn open_pbr_window(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !crate::tile::is_image(&path) { return; }
        self.menu.menu_at = None;
        if let Some(handle) = self.pbr_state.pbr_window {
            if handle.update(cx, |_, window, _| window.activate_window()).is_ok() {
                if let Some(pbr) = &mut self.pbr_state.pbr { pbr.source = path; pbr.refresh(); }
                cx.notify(); return;
            }
            self.pbr_state.pbr_window = None;
        }
        self.pbr_state.pbr = Some(PbrPanel::new(path));
        self.pbr_state.pbr_window = None;
        let root = cx.entity(); let owner = self.main_hwnd;
        cx.defer(move |app| {
            let bounds = Bounds::centered(None, size(px(940.), px(720.)), app);
            let build = root.clone();
            let opened = app.open_window(WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions { title: Some("PBR 材质预览".into()), appears_transparent: true, traffic_light_position: None }),
                kind: WindowKind::Floating,
                window_min_size: Some(size(px(720.), px(520.))),
                is_resizable: true,
                ..Default::default()
            }, move |window, cx| {
                if let Some(hwnd) = win::hwnd(window) { win::set_owned(hwnd, owner); }
                let closing = build.clone();
                window.on_window_should_close(cx, move |_, app| {
                    let _ = closing.update(app, |root, cx| {
                        root.pbr_state.pbr = None;
                        root.pbr_state.pbr_window = None;
                        *root.pbr_state.pbr_slot_hits.borrow_mut() = [None; 6];
                        cx.notify();
                    });
                    true
                });
                cx.new(|cx| { let watch = cx.observe(&build, |_, _, cx| cx.notify()); PbrWindow { root: build.clone(), _watch: watch } })
            });
            if let Ok(handle) = opened { let _ = root.update(app, |s, _| s.pbr_state.pbr_window = Some(handle)); }
        });
        cx.notify();
    }

    fn close_pbr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pbr) = &mut self.pbr_state.pbr { pbr.rx = None; }
        self.pbr_state.pbr = None; self.pbr_state.pbr_window = None;
        if let Some(hwnd) = win::hwnd(window) { win::close(hwnd); }
        cx.notify();
    }

    fn pbr_slot(&mut self, kind: TextureKind, cx: &mut Context<Self>) -> Stateful<Div> {
        let pal = self.pal();
        let Some(pbr) = &self.pbr_state.pbr else { return div().id("pbr-slot-empty") };
        let tuning = pbr.tuning;
        let path = pbr.maps.display_path(kind).map(Path::to_owned);
        let packed = pbr.maps.get(kind).is_none() && path.is_some();
        let name = path.as_ref().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "未找到匹配贴图".into());
        let thumbnail = if let Some(path) = &path {
            let image = self.thumb.thumbs.get(path).cloned();
            if image.is_none() { self.request_thumb(path.clone()); }
            image
        } else { None };
        let measured = self.pbr_state.pbr_slot_hits.clone();
        let hovered = self.drag.drag_target == crate::DropTarget::Pbr(kind.index());
        let mut row = div().w_full().p(px(5.)).rounded(px(6.)).bg(rgb(pal.card)).border_1().border_color(rgb(if hovered { pal.accent } else { pal.line })).flex().flex_col().gap(px(4.))
            .on_children_prepainted(move |children, window, _| {
                // 槽位的第一个子元素是顶行；补上祖先滚动偏移才是实际落点。
                if let Some(bounds) = children.first() {
                    if let Ok(mut slots) = measured.try_borrow_mut() {
                        slots[kind.index()] = Some(Bounds::new(bounds.origin + window.element_offset(), bounds.size));
                    }
                }
            })
            .id(("pbr-slot", kind.index()))
            .on_drop(cx.listener(move |s, paths: &ExternalPaths, _, cx| {
                if let Some(path) = paths.paths().iter().find(|path| crate::tile::is_image(path)).cloned() { s.set_pbr_texture(kind, path); }
                cx.stop_propagation();
                cx.notify();
            }));
        let mut head = div().flex().items_center().gap(px(6.))
            .child(div().w(px(58.)).flex_shrink_0().text_size(px(11.5)).text_color(rgb(pal.text)).child(kind.label()));
        if let Some(image) = thumbnail { head = head.child(img(image).w(px(32.)).h(px(32.)).object_fit(ObjectFit::Contain).rounded(px(3.))); }
        else { head = head.child(div().w(px(32.)).h(px(32.)).rounded(px(3.)).bg(rgb(pal.well)).flex().items_center().justify_center().text_size(px(10.)).text_color(rgb(pal.weak)).child("—")); }
        head = head.child(div().flex_1().min_w_0().text_size(px(10.)).text_color(rgb(if path.is_some() { pal.text } else { pal.weak })).child(if packed { format!("{name}（打包通道）") } else { name }));
        if path.is_some() {
            head = head.child(div().id(("pbr-clear", kind.index())).w(px(22.)).h(px(22.)).flex().items_center().justify_center().rounded(px(4.)).cursor_pointer().text_color(rgb(pal.weak)).hover(move |s| s.bg(rgb(pal.hover)).text_color(rgb(pal.danger))).on_click(cx.listener(move |s, _, _, cx| { if let Some(pbr) = &mut s.pbr_state.pbr { pbr.clear(kind); } cx.notify(); })).child("×"));
        }
        if kind == TextureKind::Normal {
            let mut buttons = div().flex().gap(px(4.));
            for (id,label,active,green) in [
                ("pbr-flip-g","反转 G",tuning.flip_normal_green,true),
                ("pbr-build-z","重建蓝通道",tuning.reconstruct_normal_z,false)
            ] {
                buttons = buttons.child(self.button(id,crate::i18n::tr(label))
                    .bg(rgb(if active {pal.active} else {pal.widget}))
                    .text_color(rgb(if active {pal.accent} else {pal.weak}))
                    .on_click(cx.listener(move |s,_,_,cx| {
                        if let Some(p) = &mut s.pbr_state.pbr {
                            if green { p.tuning.flip_normal_green = !active; }
                            else { p.tuning.reconstruct_normal_z = !active; }
                            p.dirty = true;
                        }
                        cx.notify();
                    })));
            }
            return row.child(head).child(buttons);
        }
        row = row.child(head).child(div().text_size(px(9.5)).text_color(rgb(pal.weak)).child(if hovered { "松开替换此通道" } else { "拖入图片替换此通道" })); row
    }

    fn pbr_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let pal = self.pal(); let viewport = window.viewport_size();
        let width = f32::from(viewport.width).max(720.); let height = f32::from(viewport.height).max(520.);
        let side = 270.0; let top = 42.0;
        let Some(pbr) = &self.pbr_state.pbr else { return div().size_full().child("材质预览已关闭") };
        let found = pbr.maps.count();
        let image = pbr.image.clone(); let loading = pbr.dirty || pbr.rx.is_some(); let error = pbr.error.clone();
        let ground = pbr.ground; let exposure = pbr.exposure; let env_index = pbr.env_index;
        let title = pbr.source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let slots: Vec<_> = TextureKind::ALL.iter().map(|kind| self.pbr_slot(*kind, cx)).collect();
        let mut preview = div().id("pbr-ball-viewport").w(px(width - side)).h(px(height - top)).relative().overflow_hidden().bg(rgb(pal.well))
            .on_mouse_down(MouseButton::Left, cx.listener(|s, e: &MouseDownEvent, _, cx| { if let Some(pbr) = &mut s.pbr_state.pbr { pbr.dragging = true; pbr.last_pointer = Some(e.position); } cx.notify(); }))
            .on_mouse_move(cx.listener(|s, e: &MouseMoveEvent, _, cx| {
                if !e.dragging() { if let Some(pbr) = &mut s.pbr_state.pbr { pbr.dragging = false; } return; }
                if let Some(pbr) = &mut s.pbr_state.pbr {
                    if pbr.dragging {
                        if let Some(last) = pbr.last_pointer.replace(e.position) { pbr.camera.orbit(f32::from(e.position.x - last.x) * 0.012, f32::from(e.position.y - last.y) * 0.012); }
                        pbr.dirty = true;
                    }
                }
                cx.notify();
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|s, _, _, cx| { if let Some(pbr) = &mut s.pbr_state.pbr { pbr.dragging = false; } cx.notify(); }))
            .on_scroll_wheel(cx.listener(|s, e: &ScrollWheelEvent, _, cx| { if let Some(pbr) = &mut s.pbr_state.pbr { pbr.camera.distance = (pbr.camera.distance * if f32::from(e.delta.pixel_delta(px(20.)).y) > 0.0 { 0.9 } else { 1.1 }).clamp(0.05, 10000.0); pbr.dirty = true; } cx.notify(); }));
        if let Some(image) = image { preview = preview.child(img(image).size_full().object_fit(ObjectFit::Contain)); }
        else { preview = preview.child(div().absolute().inset_0().flex().items_center().justify_center().text_color(rgb(pal.weak)).child(crate::spinner::medium("正在生成材质球…"))); }
        preview = preview.child(div().absolute().left(px(14.)).bottom(px(12.)).px(px(9.)).py(px(5.)).rounded(px(5.)).bg(rgba(0x000000a6)).text_size(px(11.)).text_color(rgb(0xd7dbdf)).child(if loading { "拖动旋转 · 滚轮缩放 · 正在渲染" } else { "拖动旋转 · 滚轮缩放" }));
        if let Some(error) = error { preview = preview.child(div().absolute().top(px(12.)).left(px(12.)).right(px(12.)).p(px(8.)).bg(rgb(pal.widget)).text_color(rgb(pal.danger)).text_size(px(11.)).child(error)); }
        let panel = div().size_full().flex().flex_col()
            .child(div().h(px(top)).flex_shrink_0().px(px(14.)).flex().items_center().gap(px(8.)).border_b_1().border_color(rgb(pal.line))
                .child(icon("palette", 16., pal.accent)).child(div().text_size(px(14.)).child("PBR 材质预览"))
                .child(div().flex_1()).child(div().max_w(px(300.)).text_size(px(11.)).text_color(rgb(pal.weak)).child(title))
                .child(div().id("pbr-close").occlude().w(px(26.)).h(px(26.)).rounded(px(5.)).flex().items_center().justify_center().cursor_pointer().text_color(rgb(pal.weak)).hover(move |s| s.bg(rgb(pal.hover))).on_click(cx.listener(|s, _, window, cx| s.close_pbr(window, cx))).child("×")))
            .child(div().w(px(width)).h(px(height - top)).flex().flex_row().child(preview)
                .child({
                    let choice = |id: &'static str, label: &'static str, active: bool| {
                        self.button(id, label).h(px(24.)).text_size(px(11.)).flex_1().justify_center()
                            .bg(rgb(if active { pal.active } else { pal.widget }))
                            .text_color(rgb(if active { pal.text } else { pal.weak }))
                    };
                    let mut environments = div().flex().gap(px(4.)).child(choice("pbr-env-off", "关闭", env_index.is_none()).on_click(cx.listener(|s, _, _, cx| {
                        if let Some(pbr) = &mut s.pbr_state.pbr { pbr.environment = None; pbr.env_index = None; pbr.dirty = true; } cx.notify();
                    })));
                    for (index, preset) in serpent_model::env::PRESETS.iter().enumerate() {
                        environments = environments.child(choice(if index == 0 { "pbr-env-studio" } else { "pbr-env-outdoor" }, preset.name, env_index == Some(index)).on_click(cx.listener(move |s, _, _, cx| {
                            if let Some(pbr) = &mut s.pbr_state.pbr { pbr.environment = serpent_model::env::preset_environment(preset.id); pbr.env_index = Some(index); pbr.dirty = true; } cx.notify();
                        })));
                    }
                    let rail = (exposure - 0.2) / 3.8;
                    div().w(px(side)).h_full().flex_shrink_0().border_l_1().border_color(rgb(pal.line)).bg(rgb(pal.bg)).flex().flex_col()
                        .child(div().px(px(12.)).pt(px(12.)).pb(px(8.)).flex().items_center().justify_between().child(div().text_size(px(12.)).child("贴图通道")).child(div().text_size(px(11.)).text_color(rgb(pal.weak)).child(format!("已识别 {found} 项"))))
                        .child(div().id("pbr-slots").flex_1().min_h_0().overflow_y_scroll().px(px(10.)).pb(px(8.)).flex().flex_col().gap(px(6.))
                            .children(slots)
                            .child(div().pt(px(8.)).pb(px(3.)).text_size(px(12.)).child("预览设置"))
                            .child(div().flex().items_center().justify_between().child(div().text_size(px(11.)).text_color(rgb(pal.weak)).child("地面与阴影"))
                                .child(choice("pbr-ground", if ground { "已开启" } else { "已关闭" }, ground).on_click(cx.listener(|s, _, _, cx| {
                                    if let Some(pbr) = &mut s.pbr_state.pbr { pbr.ground = !pbr.ground; pbr.dirty = true; } cx.notify();
                                }))))
                            .child(div().pt(px(6.)).text_size(px(11.)).text_color(rgb(pal.weak)).child("环境光"))
                            .child(environments)
                            .child(div().pt(px(8.)).flex().items_center().justify_between().child(div().text_size(px(11.)).text_color(rgb(pal.weak)).child("曝光"))
                                .child(div().text_size(px(11.)).child(format!("{exposure:.2}"))))
                            .child(div().id("pbr-exposure").h(px(20.)).w_full().flex().items_center().cursor_pointer()
                                .on_mouse_down(MouseButton::Left, cx.listener(|s, e: &MouseDownEvent, window, cx| {
                                        let left = (f32::from(window.viewport_size().width) - 258.0).max(0.0);
                                    if let Some(pbr) = &mut s.pbr_state.pbr {
                                        let value = 0.2 + ((f32::from(e.position.x) - left) / 246.0).clamp(0.0, 1.0) * 3.8;
                                        pbr.exposure = value;
                                        pbr.exposure_drag = Some((f32::from(e.position.x), value)); pbr.dirty = true;
                                    }
                                    cx.stop_propagation(); cx.notify();
                                }))
                                .child(div().relative().w_full().h(px(4.)).rounded(px(2.)).bg(rgb(pal.widget))
                                    .child(div().absolute().left(px(0.)).top(px(0.)).h(px(4.)).w(px(246.0 * rail)).rounded(px(2.)).bg(rgb(pal.text)))
                                    .child(div().absolute().left(px((246.0 * rail - 6.0).max(-6.0))).top(px(-4.)).w(px(12.)).h(px(12.)).rounded(px(6.)).bg(rgb(pal.text)))))
                        )
                        .child(div().p(px(10.)).border_t_1().border_color(rgb(pal.line)).flex().gap(px(6.))
                            .child(self.button("pbr-refresh", "重新识别").on_click(cx.listener(|s, _, _, cx| { if let Some(pbr) = &mut s.pbr_state.pbr { pbr.refresh(); } cx.notify(); })))
                            .child(self.button("pbr-ball-reset", "重置视角").on_click(cx.listener(|s, _, _, cx| { if let Some(pbr) = &mut s.pbr_state.pbr { pbr.camera = Camera::fit(&pbr.mesh.bounds()); pbr.dirty = true; } cx.notify(); }))))
                }));
        panel
    }
}

/// 有 UV 的球体；绕缝不共用顶点，法线贴图在接缝两侧不会互相拉扯。
pub(crate) fn sphere(segments: u32, rings: u32) -> Mesh {
    let mut mesh = Mesh::default();
    for j in 0..=rings {
        let theta = std::f32::consts::PI * j as f32 / rings as f32;
        for i in 0..=segments {
            let phi = std::f32::consts::TAU * i as f32 / segments as f32;
            let (st, ct) = theta.sin_cos(); let (sp, cp) = phi.sin_cos();
            mesh.positions.push([st * cp, ct, st * sp]); mesh.normals.push([st * cp, ct, st * sp]); mesh.uvs.push([i as f32 / segments as f32, j as f32 / rings as f32]);
        }
    }
    for j in 0..rings { for i in 0..segments { let a = j * (segments + 1) + i; let b = a + segments + 1; mesh.triangles.push([a, b, a + 1]); mesh.triangles.push([a + 1, b, b + 1]); } }
    mesh.tri_material = vec![0; mesh.triangles.len()];
    mesh.materials.push(serpent_model::Material { name: "材质球".into(), base_color: [0.82, 0.82, 0.82, 1.0], roughness: 0.55, ..Default::default() });
    mesh
}
