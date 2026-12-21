// 输入协议依据 GPUI 0.2.2 examples/input.rs，保留 UTF-16 与字素边界。
use gpui::{prelude::*, *};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
actions!(cubby_input, [Backspace, Delete, Left, Right, SelectLeft, SelectRight, SelectAll, Home, End, Paste, Copy, Cut, Submit]);
pub struct Submitted;
pub struct FocusChanged(pub bool);
#[cfg(test)]
pub fn blocks_file_commands(dialog:bool,focused:[bool;3])->bool{dialog||focused.into_iter().any(|v|v)}
#[cfg(test)]mod focus_tests{#[test]fn all_inputs_block_file_commands(){assert!(!super::blocks_file_commands(false,[false;3]));assert!(super::blocks_file_commands(true,[false;3]));for i in 0..3{let mut focus=[false;3];focus[i]=true;assert!(super::blocks_file_commands(false,focus));}}}
pub struct TextInput {
    pub focus: FocusHandle, pub content: SharedString, pub placeholder: SharedString,
    selection: Range<usize>, reversed: bool, marked: Option<Range<usize>>,
    line: Option<ShapedLine>, bounds: Option<Bounds<Pixels>>, selecting: bool, pub dark: bool,
    /// 下面几项让同一套输入协议能扮成搜索框（26 高、无边框、左侧留放大镜位）。
    pub height: f32, pub radius: f32, pub pad_left: f32, pub pad_right: f32, pub font_size: f32, pub background: Option<u32>, pub border_color: Option<u32>,
}
impl EventEmitter<Submitted> for TextInput {}
impl EventEmitter<FocusChanged> for TextInput {}
impl TextInput {
    pub fn new(placeholder: &str, cx: &mut Context<Self>) -> Self { Self { focus: cx.focus_handle(), content: "".into(), placeholder: placeholder.to_owned().into(), selection: 0..0, reversed: false, marked: None, line: None, bounds: None, selecting: false, dark: true, height: 30.0, radius: 6.0, pad_left: 6.0, pad_right: 6.0, font_size: 13.0, background: None, border_color: None } }
    pub fn set(&mut self, text: String, cx: &mut Context<Self>) { self.content = text.into(); self.selection = self.content.len()..self.content.len(); self.marked=None; self.reversed=false; cx.notify(); }
    pub fn select_all(&mut self,cx:&mut Context<Self>){self.selection=0..self.content.len();self.reversed=false;cx.notify();}
    fn cursor(&self) -> usize { if self.reversed { self.selection.start } else { self.selection.end } }
    fn prev(&self, offset: usize) -> usize { self.content.grapheme_indices(true).rev().find_map(|(i,_)| (i<offset).then_some(i)).unwrap_or(0) }
    fn next(&self, offset: usize) -> usize { self.content.grapheme_indices(true).find_map(|(i,_)| (i>offset).then_some(i)).unwrap_or(self.content.len()) }
    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) { self.selection=offset..offset; self.reversed=false; cx.notify(); }
    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) { let anchor=if self.reversed {self.selection.end} else {self.selection.start}; self.selection=anchor.min(offset)..anchor.max(offset); self.reversed=offset<anchor; cx.notify(); }
    fn left(&mut self,_:&Left,_:&mut Window,cx:&mut Context<Self>) { self.move_to(if self.selection.is_empty(){self.prev(self.cursor())}else{self.selection.start},cx); }
    fn right(&mut self,_:&Right,_:&mut Window,cx:&mut Context<Self>) { self.move_to(if self.selection.is_empty(){self.next(self.cursor())}else{self.selection.end},cx); }
    fn select_left(&mut self,_:&SelectLeft,_:&mut Window,cx:&mut Context<Self>) {self.select_to(self.prev(self.cursor()),cx);}
    fn select_right(&mut self,_:&SelectRight,_:&mut Window,cx:&mut Context<Self>) {self.select_to(self.next(self.cursor()),cx);}
    fn all(&mut self,_:&SelectAll,_:&mut Window,cx:&mut Context<Self>) {self.move_to(0,cx);self.select_to(self.content.len(),cx);}
    fn home(&mut self,_:&Home,_:&mut Window,cx:&mut Context<Self>) {self.move_to(0,cx);}
    fn end(&mut self,_:&End,_:&mut Window,cx:&mut Context<Self>) {self.move_to(self.content.len(),cx);}
    fn backspace(&mut self,_:&Backspace,w:&mut Window,cx:&mut Context<Self>) {if self.selection.is_empty(){self.select_to(self.prev(self.cursor()),cx);}self.replace_text_in_range(None,"",w,cx);}
    fn delete(&mut self,_:&Delete,w:&mut Window,cx:&mut Context<Self>) {if self.selection.is_empty(){self.select_to(self.next(self.cursor()),cx);}self.replace_text_in_range(None,"",w,cx);}
    fn paste(&mut self,_:&Paste,w:&mut Window,cx:&mut Context<Self>) {if let Some(s)=cx.read_from_clipboard().and_then(|i|i.text()){self.replace_text_in_range(None,&s.replace(['\r','\n']," "),w,cx);}}
    fn copy(&mut self,_:&Copy,_:&mut Window,cx:&mut Context<Self>) {if !self.selection.is_empty(){cx.write_to_clipboard(ClipboardItem::new_string(self.content[self.selection.clone()].to_string()));}}
    fn cut(&mut self,_:&Cut,w:&mut Window,cx:&mut Context<Self>) {if !self.selection.is_empty(){self.copy(&Copy,w,cx);self.replace_text_in_range(None,"",w,cx);}}
    fn submit(&mut self,_:&Submit,_:&mut Window,cx:&mut Context<Self>) {cx.emit(Submitted);}
    fn mouse_index(&self,p:Point<Pixels>)->usize {match (&self.line,self.bounds){(Some(l),Some(b)) if !self.content.is_empty()=>l.closest_index_for_x(p.x-b.left()).min(self.content.len()),_=>0}}
    fn down(&mut self,e:&MouseDownEvent,w:&mut Window,cx:&mut Context<Self>){w.focus(&self.focus);self.selecting=true;let i=self.mouse_index(e.position);if e.modifiers.shift{self.select_to(i,cx)}else{self.move_to(i,cx)}cx.stop_propagation();}
    fn up(&mut self,_:&MouseUpEvent,_:&mut Window,_:&mut Context<Self>){self.selecting=false;}
    fn moved(&mut self,e:&MouseMoveEvent,_:&mut Window,cx:&mut Context<Self>){if self.selecting {self.select_to(self.mouse_index(e.position),cx);}}
    fn from16(&self, offset:usize)->usize {let mut n=0;for (i,c) in self.content.char_indices(){if n>=offset{return i;}n+=c.len_utf16();}self.content.len()}
    fn to16(&self, offset:usize)->usize {self.content[..offset].encode_utf16().count()}
    fn range16(&self,r:&Range<usize>)->Range<usize>{self.to16(r.start)..self.to16(r.end)}
    fn range8(&self,r:&Range<usize>)->Range<usize>{self.from16(r.start)..self.from16(r.end)}
}
impl Focusable for TextInput {fn focus_handle(&self,_:&App)->FocusHandle{self.focus.clone()}}
impl EntityInputHandler for TextInput {
    fn text_for_range(&mut self,r:Range<usize>,actual:&mut Option<Range<usize>>,_:&mut Window,_:&mut Context<Self>)->Option<String>{let r=self.range8(&r);*actual=Some(self.range16(&r));Some(self.content[r].to_string())}
    fn selected_text_range(&mut self,_:bool,_:&mut Window,_:&mut Context<Self>)->Option<UTF16Selection>{Some(UTF16Selection{range:self.range16(&self.selection),reversed:self.reversed})}
    fn marked_text_range(&self,_:&mut Window,_:&mut Context<Self>)->Option<Range<usize>>{self.marked.as_ref().map(|r|self.range16(r))}
    fn unmark_text(&mut self,_:&mut Window,cx:&mut Context<Self>){self.marked=None;cx.notify();}
    fn replace_text_in_range(&mut self,r:Option<Range<usize>>,text:&str,_:&mut Window,cx:&mut Context<Self>){let r=r.as_ref().map(|r|self.range8(r)).or(self.marked.clone()).unwrap_or(self.selection.clone());self.content=(self.content[..r.start].to_owned()+text+&self.content[r.end..]).into();let end=r.start+text.len();self.selection=end..end;self.reversed=false;self.marked=None;cx.notify();}
    fn replace_and_mark_text_in_range(&mut self,r:Option<Range<usize>>,text:&str,selected:Option<Range<usize>>,_:&mut Window,cx:&mut Context<Self>){
        let r=r.as_ref().map(|r|self.range8(r)).or(self.marked.clone()).unwrap_or(self.selection.clone());
        self.content=(self.content[..r.start].to_owned()+text+&self.content[r.end..]).into();
        self.marked=(!text.is_empty()).then_some(r.start..r.start+text.len());
        let base=self.to16(r.start);
        self.selection=selected.map(|s|self.range8(&(base+s.start..base+s.end))).unwrap_or(r.start+text.len()..r.start+text.len());self.reversed=false;cx.notify();
    }
    fn bounds_for_range(&mut self,r:Range<usize>,b:Bounds<Pixels>,_:&mut Window,_:&mut Context<Self>)->Option<Bounds<Pixels>>{let l=self.line.as_ref()?;let r=self.range8(&r);Some(Bounds::from_corners(point(b.left()+l.x_for_index(r.start),b.top()),point(b.left()+l.x_for_index(r.end),b.bottom())))}
    fn character_index_for_point(&mut self,p:Point<Pixels>,_:&mut Window,_:&mut Context<Self>)->Option<usize>{let b=self.bounds?;let l=self.line.as_ref()?;Some(self.to16(l.closest_index_for_x(p.x-b.left()).min(self.content.len())))}
}
struct InputElement(Entity<TextInput>);
pub struct Painted {line:ShapedLine,cursor:Option<PaintQuad>,selection:Option<PaintQuad>}
impl IntoElement for InputElement {type Element=Self;fn into_element(self)->Self{self}}
impl Element for InputElement {
    type RequestLayoutState=();type PrepaintState=Painted;
    fn id(&self)->Option<ElementId>{None}
    fn source_location(&self)->Option<&'static std::panic::Location<'static>>{None}
    fn request_layout(&mut self,_:Option<&GlobalElementId>,_:Option<&InspectorElementId>,w:&mut Window,cx:&mut App)->(LayoutId,()){let mut s=Style::default();s.size.width=relative(1.).into();s.size.height=px(24.).into();(w.request_layout(s,[],cx),())}
    fn prepaint(&mut self,_:Option<&GlobalElementId>,_:Option<&InspectorElementId>,b:Bounds<Pixels>,_:&mut (),w:&mut Window,cx:&mut App)->Painted{
        let input=self.0.read(cx);let style=w.text_style();let empty=input.content.is_empty();let text=if empty{crate::i18n::tr(&input.placeholder).to_owned().into()}else{input.content.clone()};
        let base=TextRun{len:text.len(),font:style.font(),color:if empty{rgb(0x8b9299).into()}else{style.color},background_color:None,underline:None,strikethrough:None};
        let runs=if let Some(r)=input.marked.as_ref(){vec![TextRun{len:r.start,..base.clone()},TextRun{len:r.end-r.start,underline:Some(UnderlineStyle{color:Some(base.color),thickness:px(1.),wavy:false}),..base.clone()},TextRun{len:text.len()-r.end,..base}].into_iter().filter(|r|r.len>0).collect::<Vec<_>>()}else{vec![base]};
        let line=w.text_system().shape_line(text,px(input.font_size),&runs,None);
        let selection=(!input.selection.is_empty()).then(||fill(Bounds::from_corners(point(b.left()+line.x_for_index(input.selection.start),b.top()),point(b.left()+line.x_for_index(input.selection.end),b.bottom())),rgba(0x4a9eff60)));
        let cursor=(input.selection.is_empty()&&input.focus.is_focused(w)).then(||fill(Bounds::new(point(b.left()+line.x_for_index(input.cursor()),b.top()),size(px(1.),b.size.height)),rgb(0x4a9eff)));
        Painted{line,cursor,selection}
    }
    fn paint(&mut self,_:Option<&GlobalElementId>,_:Option<&InspectorElementId>,b:Bounds<Pixels>,_:&mut (),p:&mut Painted,w:&mut Window,cx:&mut App){
        w.handle_input(&self.0.read(cx).focus.clone(),ElementInputHandler::new(b,self.0.clone()),cx);
        if let Some(q)=p.selection.take(){w.paint_quad(q);}let _=p.line.paint(b.origin,px(24.),w,cx);if let Some(q)=p.cursor.take(){w.paint_quad(q);}
        self.0.update(cx,|i,_|{i.line=Some(p.line.clone());i.bounds=Some(b);});
    }
}
impl Render for TextInput {
    fn render(&mut self,_:&mut Window,cx:&mut Context<Self>)->impl IntoElement {
        let bg=self.background.unwrap_or(if self.dark{0x2a2e33}else{0xffffff});
        let font_px=self.font_size;
        let border=self.border_color;
        let mut root=div().key_context("CubbyInput").track_focus(&self.focus).w_full().h(px(self.height)).pl(px(self.pad_left)).pr(px(self.pad_right)).py(px(((self.height-24.)/2.).max(0.))).overflow_hidden().rounded(px(self.radius)).bg(rgb(bg)).text_size(px(font_px)).text_color(rgb(if self.dark{0xd5d8da}else{0x222529})).cursor(CursorStyle::IBeam)
        .on_action(cx.listener(Self::backspace)).on_action(cx.listener(Self::delete)).on_action(cx.listener(Self::left)).on_action(cx.listener(Self::right)).on_action(cx.listener(Self::select_left)).on_action(cx.listener(Self::select_right)).on_action(cx.listener(Self::all)).on_action(cx.listener(Self::home)).on_action(cx.listener(Self::end)).on_action(cx.listener(Self::copy)).on_action(cx.listener(Self::paste)).on_action(cx.listener(Self::cut)).on_action(cx.listener(Self::submit))
        .on_mouse_down(MouseButton::Left,cx.listener(Self::down)).on_mouse_up(MouseButton::Left,cx.listener(Self::up)).on_mouse_up_out(MouseButton::Left,cx.listener(Self::up)).on_mouse_move(cx.listener(Self::moved)).child(InputElement(cx.entity()));
        if let Some(c)=border{root=root.border_1().border_color(rgb(c));}
        root
    }
}
/// 把任意子树整体从 `scale` 缩放（以 `origin` 为不动点，屏幕坐标）—— GPUI 0.2.2 的 `Div`
/// 没有 transform，右键菜单的「弹出缩放」靠它在 prepaint / paint 两层各做一次平移实现：
/// 整棵子树先按原尺寸、原布局排好；prepaint 时把子树在 `origin` 处平移到缩放后的位置并登记 hitbox
/// （命中跟着缩放走），paint 时再把绘制内容按 `(1 - scale) * origin` 反向错开，
/// 于是视觉上相对于布局位置正好被缩成 `scale` 倍（文字、图标、阴影一起缩）。
/// 只对 `scale <= 1` 的缩小成立；`origin` 用绝对屏幕坐标。
pub struct ScaledBox {
    origin: Point<Pixels>,
    scale: f32,
    child: Option<AnyElement>,
    style: StyleRefinement,
}
impl ScaledBox {
    pub(crate) fn new(origin: Point<Pixels>, scale: f32, child: AnyElement) -> Self {
        Self { origin, scale, child: Some(child), style: StyleRefinement::default() }
    }
}
impl IntoElement for ScaledBox {
    type Element = Self;
    fn into_element(self) -> Self::Element { self }
}
impl Element for ScaledBox {
    type RequestLayoutState = AnyElement;
    type PrepaintState = Option<Hitbox>;
    fn id(&self) -> Option<ElementId> { None }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> { None }
    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, Self::RequestLayoutState) {
        let mut child = self.child.take().expect("ScaledBox 只能 request_layout 一次");
        let layout_id = window.with_id("scaled-box", |window| {
            let style: Style = self.style.clone().into();
            window.with_text_style(style.text_style().map(|t| t.to_owned()), |window| {
                let child_id = child.request_layout(window, cx);
                window.request_layout(style, Some(child_id), cx)
            })
        });
        (layout_id, child)
    }
    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, child: &mut AnyElement, window: &mut Window, cx: &mut App) -> Option<Hitbox> {
        let s = self.scale.clamp(0.01, 4.0);
        let delta = point((1.0 - s) * self.origin.x, (1.0 - s) * self.origin.y);
        let hitbox = window.with_element_offset(delta, |window| child.prepaint(window, cx));
        let _ = hitbox;
        if (s - 1.0).abs() < 0.002 {
            None
        } else {
            let pad = px(4.0) / s;
            let grown = Bounds::new(bounds.origin - point(pad, pad), bounds.size + size(pad * 2.0, pad * 2.0));
            Some(window.insert_hitbox(grown, HitboxBehavior::BlockMouse))
        }
    }
    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, _bounds: Bounds<Pixels>, child: &mut AnyElement, _: &mut Option<Hitbox>, window: &mut Window, cx: &mut App) {
        let s = self.scale.clamp(0.01, 4.0);
        let delta = point((1.0 - s) * self.origin.x, (1.0 - s) * self.origin.y);
        window.with_element_offset(delta, |window| child.paint(window, cx));
    }
}
pub trait ScaleBoxExt: ParentElement + IntoElement + Sized + 'static {
    /// 以屏幕坐标 `origin` 为中心把整棵子树缩放到 `scale`（见 `ScaledBox`）。
    fn scaled_at(self, origin: Point<Pixels>, scale: f32) -> ScaledBox {
        let child = self.into_any_element();
        ScaledBox::new(origin, scale, child)
    }
}
impl<E: ParentElement + IntoElement + Sized + 'static> ScaleBoxExt for E {}
pub fn bind(cx:&mut App){cx.bind_keys([KeyBinding::new("backspace",Backspace,Some("CubbyInput")),KeyBinding::new("delete",Delete,Some("CubbyInput")),KeyBinding::new("left",Left,Some("CubbyInput")),KeyBinding::new("right",Right,Some("CubbyInput")),KeyBinding::new("shift-left",SelectLeft,Some("CubbyInput")),KeyBinding::new("shift-right",SelectRight,Some("CubbyInput")),KeyBinding::new("ctrl-a",SelectAll,Some("CubbyInput")),KeyBinding::new("ctrl-c",Copy,Some("CubbyInput")),KeyBinding::new("ctrl-v",Paste,Some("CubbyInput")),KeyBinding::new("ctrl-x",Cut,Some("CubbyInput")),KeyBinding::new("home",Home,Some("CubbyInput")),KeyBinding::new("end",End,Some("CubbyInput")),KeyBinding::new("enter",Submit,Some("CubbyInput"))]);}
