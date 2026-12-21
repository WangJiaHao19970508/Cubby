//! egui 折角纸占位图与原版工程标记；不产生或修改磁盘缩略缓存。
use gpui::{prelude::*,*};
pub const HIP:&str=r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024"><path d="M852.053333 128H171.946667A43.989333 43.946667 90 0 0 128 171.946667v176.469333c66.048-50.773333 152.021333-83.541333 253.781333-83.541333 217.898667 0.170667 356.266667 152.533333 356.181334 344.832 0 133.546667-62.293333 234.026667-159.786667 286.293333h273.877333A43.989333 43.946667 90 0 0 896 851.925333V171.989333a43.989333 43.946667 90 0 0-43.946667-43.946666zM128 756.138667v95.872A43.989333 43.946667 90 0 0 171.946667 896h78.378666C190.890667 862.293333 148.906667 810.666667 128 756.138667z" fill="#FFFFFF"/><path d="M381.781333 351.146667C271.445333 347.392 185.6 387.84 128 447.829333v134.912c39.168-113.194667 147.072-165.12 237.44-164.224 112.938667 1.152 200.064 86.4 200.533333 182.784 0.512 92.074667-38.058667 159.914667-142.08 176.64-56.746667 9.088-145.493333-24.234667-141.568-109.994666 1.962667-44.245333 36.437333-69.205333 75.818667-67.413334-38.570667 51.754667 12.501333 89.685333 48.597333 81.92 44.714667-9.514667 62.933333-49.28 62.933334-80.085333 0-32.512-30.592-85.077333-106.581334-83.285333-94.037333 2.261333-153.173333 69.973333-155.221333 153.728-2.389333 105.301333 96.170667 174.549333 197.248 175.786666 148.394667 1.962667 236.458667-95.573333 236.288-238.293333-0.213333-129.28-103.850667-253.696-259.626667-259.072z" fill="#FFFFFF"/></svg>"##;
pub const UNITY:&str=r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024"><path d="M551.166 183.206l160.224 93.562c5.76 3.284 5.97 12.398 0 15.682l-190.384 111.258a17.494 17.494 0 0 1-17.908 0l-190.384-111.258c-5.864-3.178-5.968-12.504 0-15.682l160.12-93.562V0L64 238.834v477.67l156.768-91.55v-187.126c-0.104-6.676 7.646-11.444 13.406-7.842l190.384 111.258a18.184 18.184 0 0 1 9.006 15.684v222.41c0.104 6.676-7.646 11.444-13.406 7.84l-160.224-93.562-156.768 91.55L512 1024l408.834-238.834-156.768-91.55-160.224 93.562c-5.656 3.498-13.614-1.058-13.406-7.84V556.928c0-6.676 3.666-12.61 9.006-15.684l190.386-111.258c5.654-3.496 13.612 0.954 13.404 7.842v187.126L960 716.504V238.834L551.166 0v183.206z" fill="#FFFFFF"/></svg>"##;
pub fn special(name:&str)->bool{matches!(name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str(),"hip"|"hiplc"|"unitypackage")}

/// 两个 RGB 之间线性插值（`t=0` 取 `a`，`t=1` 取 `b`）。只吃 0xRRGGBB。
fn blend(a:u32,b:u32,t:f32)->u32{
 let ch=|sh:u32|{let x=((a>>sh)&0xff)as f32;let y=((b>>sh)&0xff)as f32;((x+(y-x)*t).round()as u32)<<sh};
 ch(16)|ch(8)|ch(0)
}

/// 按扩展名给一个语言色 —— 抄 VSCode（Seti 主题）的标注习惯：JS/JSON 黄、TS/PY/MD/CSS 蓝、
/// Rust 橙、HTML 橙红、Go 青、脚本/配置绿、Word 蓝、Excel 绿、PPT 橙红、PDF 红；
/// 纯文本（txt/log）跟 VSCode 一样**不着色**，保持中性灰。
fn language_color(ext:&str)->Option<u32>{Some(match ext{
 "JS"|"MJS"|"CJS"|"JSON"=>0xcbcb41,
 "TS"|"TSX"|"JSX"=>0x519aba,
 "MD"|"MARKDOWN"|"RST"=>0x519aba,
 "PY"=>0x519aba,
 "CSS"|"SCSS"|"LESS"=>0x519aba,
 "C"|"H"|"CPP"|"HPP"|"CS"|"JAVA"|"KT"|"SWIFT"|"LUA"|"R"|"PL"|"PHP"|"RB"=>0x519aba,
 "RS"=>0xdea584,
 "GO"=>0x22b8cf,
 "HTML"|"HTM"|"VUE"|"SVELTE"=>0xe37933,
 "XML"|"YAML"|"YML"|"TOML"|"CSV"|"TSV"|"SH"|"BAT"|"PS1"=>0x8dc149,
 "DOC"|"DOCX"|"DOCM"|"DOT"|"DOTX"|"RTF"|"WPS"|"ODT"=>0x2b6cb0,
 "XLS"|"XLSX"|"ET"=>0x1d9c5a,
 "PPT"|"PPTX"|"DPS"=>0xd2472f,
 "PDF"|"AI"=>0xcc3e44,
 _=>return None,
})}

pub fn element(name:&str,side:f32)->AnyElement{
 let ext=name.rsplit_once('.').map(|(_,e)|e.to_uppercase()).unwrap_or_else(||"文件".into());
 // 画布文件（`*.cubby-canvas`）：不画折角纸，直接给一块深色圆角牌 + 画布图标
 //（用户 2026-12-17：「图标是画布」）。
 if ext=="CUBBY-CANVAS" {
  return div().w(px(side)).h(px(side)).flex_shrink_0().flex().items_center().justify_center()
   .rounded(px(side*0.18)).bg(rgb(0x2f343c))
   .child(crate::icon("canvas",side*0.66,0xd9dee5)).into_any_element();
 }
 // 语言色只往纸面里掺一半（整页纯色在深色壁纸上一大片太吵），标签用提亮后的同色。
 let (page,flap,label)=match language_color(&ext){
  Some(c)=>(blend(0x5c6d7e,c,0.5),blend(0x8a939b,c,0.5),blend(c,0xffffff,0.28)),
  None=>(0x5c6d7e,0x8a939b,0xcdd5dd),
 };
 let mut icon=div().relative().w(px(side)).h(px(side)).flex_shrink_0().child(canvas(|_,_,_|(),move|b,_,w,_|{
  let at=|x:f32,y:f32|point(b.left()+px(x*side/1024.),b.top()+px(y*side/1024.));
  let arc=|path:&mut PathBuilder,cx:f32,cy:f32,r:f32,a:f32,z:f32|{for i in 1..=8{let t=(a+(z-a)*i as f32/8.).to_radians();path.line_to(at(cx+r*t.cos(),cy+r*t.sin()));}};
  let mut paper=PathBuilder::fill();paper.move_to(at(125.,0.));paper.line_to(at(657.6,0.));paper.line_to(at(960.,324.8));paper.line_to(at(960.,963.));arc(&mut paper,899.,963.,61.,0.,90.);arc(&mut paper,125.,963.,61.,90.,180.);arc(&mut paper,125.,61.,61.,180.,270.);paper.close();if let Ok(p)=paper.build(){w.paint_path(p,rgb(page));}
  let mut fold=PathBuilder::fill();fold.move_to(at(657.6,0.));fold.line_to(at(657.6,256.4));arc(&mut fold,727.6,256.4,70.,180.,90.);fold.line_to(at(960.,326.4));fold.close();if let Ok(p)=fold.build(){w.paint_path(p,rgb(flap));}
 }).size_full());
 if matches!(ext.as_str(),"HIP"|"HIPLC"|"UNITYPACKAGE"){
  let(ico,s,y)=if ext=="UNITYPACKAGE"{("unity-mark",440.,660.)}else{("hip-mark",426.7,720.)};
  icon=icon.child(div().absolute().left(px((512.-s/2.)*side/1024.)).top(px((y-s/2.)*side/1024.)).child(crate::icon(ico,s*side/1024.,0xcdd5dd)));
 }else{
  let font=(side*0.256).min(side*0.6/(ext.chars().count().max(1)as f32*0.66));
  icon=icon.child(div().absolute().left(px(side*0.12)).top(px(side*0.62)).w(px(side*0.76)).h(px(side*0.26)).flex().items_center().justify_center().text_size(px(font)).text_color(rgb(label)).child(ext));
 }
 icon.into_any_element()
}
#[cfg(test)]mod tests{use super::*;#[::core::prelude::v1::test]fn exact_original_marks_and_routes(){for name in["a.hip","a.HIPLC","a.unitypackage"]{assert!(special(name));}for xml in[HIP,UNITY]{assert!(resvg::usvg::Tree::from_str(xml,&Default::default()).is_ok());}}
#[::core::prelude::v1::test]fn types_get_vscode_colours(){
 // 同一族同色：JS 与 JSON 都是黄，TS/PY/MD 都是蓝。
 assert_eq!(language_color("JS"),language_color("JSON"));
 assert_eq!(language_color("PY"),language_color("MD"));
 // 纯文本跟 VSCode 一样不着色（中性灰）。
 assert_eq!(language_color("TXT"),None);
 assert_eq!(language_color("LOG"),None);
 // 文档 / Office 有各自的主色。
 for ext in["DOCX","XLSX","PPTX","PDF"]{assert!(language_color(ext).is_some(),"{ext} 该有语言色");}
 // 混色：黑到白取中＝中灰；同色混色不变。
 assert_eq!(blend(0x000000,0xffffff,0.5),0x808080);
 assert_eq!(blend(0x123456,0x123456,0.9),0x123456);
}}
