use crate::backend::Entry;
use std::collections::HashSet;
#[derive(Default,Clone)]
pub struct Filters {pub kinds:HashSet<u8>,pub exts:HashSet<String>,pub tags:HashSet<String>,pub all:bool,pub color:Option<[u8;3]>,pub min_mb:f64,pub max_mb:f64,pub min_edge:u32,pub days:u32}
pub const KINDS:[&str;8]=["图像","视频","音频","3D 模型","文档","字体","文本","其他"];
pub fn kind(e:&Entry)->u8 {use serpent_core::MediaKind::*;match e.kind {Image=>0,Video=>1,Audio=>2,Model=>3,Document=>4,Font=>5,Text=>6,_=>7}}
pub fn ext(e:&Entry)->String{e.path.extension().map(|s|s.to_string_lossy().to_lowercase()).unwrap_or_default()}
impl Filters{
 /// 高级（数值）条件里有没有生效的项。
 pub fn adv_any(&self)->bool{self.min_mb>0.||self.max_mb>0.||self.min_edge>0||self.days>0}
 pub fn active(&self)->bool{!self.kinds.is_empty()||!self.exts.is_empty()||!self.tags.is_empty()||self.color.is_some()||self.min_mb>0.||self.max_mb>0.||self.min_edge>0||self.days>0}
 pub fn matches(&self,e:&Entry,tags:&[String],dims:Option<(u32,u32)>,palette:&[[u8;3]],now:u64)->bool{
  if e.dir{return true;}
  if !self.kinds.is_empty()&&!self.kinds.contains(&kind(e)){return false;}
  if !self.exts.is_empty()&&!self.exts.contains(&ext(e)){return false;}
  if !self.tags.is_empty(){let matches=|t:&String|tags.contains(t);if self.all{if !self.tags.iter().all(matches){return false;}}else if !self.tags.iter().any(matches){return false;}}
  if let Some(c)=self.color{if !palette.iter().any(|p|color_close(*p,c)){return false;}}
  let mb=e.size as f64/(1024.*1024.);if self.min_mb>0.&&mb<self.min_mb{return false;}if self.max_mb>0.&&mb>self.max_mb{return false;}
  if self.min_edge>0&&dims.is_some_and(|(w,h)|w.max(h)<self.min_edge){return false;}
  if self.days>0&&e.modified>0&&now.saturating_sub(e.modified)/86400>self.days as u64{return false;}
  true
 }
}
fn hsv([r,g,b]:[u8;3])->(f32,f32,f32){let(r,g,b)=(r as f32/255.,g as f32/255.,b as f32/255.);let max=r.max(g).max(b);let min=r.min(g).min(b);let d=max-min;let h=if d<1e-6{0.}else if max==r{60.*((g-b)/d).rem_euclid(6.)}else if max==g{60.*((b-r)/d+2.)}else{60.*((r-g)/d+4.)};(h,if max==0.{0.}else{d/max},max)}
pub fn color_close(a:[u8;3],b:[u8;3])->bool{let(ha,sa,va)=hsv(a);let(hb,sb,vb)=hsv(b);if sa<0.16||sb<0.16{return(va-vb).abs()<=0.30&&(sa-sb).abs()<=0.35;}let d=(ha-hb).abs();d.min(360.-d)<=26.&&(sa-sb).abs()<=0.45&&(va-vb).abs()<=0.42}
#[cfg(test)]mod tests{use super::*;fn e(name:&str)->Entry{Entry{path:name.into(),name:name.into(),dir:false,size:2*1024*1024,modified:100000,kind:serpent_core::media::detect_media_type(name),sequence:None}}
#[test]fn combined_filters_and_directory_bypass(){let mut f=Filters::default();f.kinds.extend([0,1]);f.exts.insert("png".into());f.tags.insert("红".into());f.min_mb=1.;f.max_mb=3.;f.min_edge=1000;f.days=2;f.color=Some([255,0,0]);let tags=vec!["红".into()];assert!(f.matches(&e("a.png"),&tags,Some((1200,800)),&[[240,20,20]],100001));assert!(!f.matches(&e("a.mp4"),&tags,Some((1200,800)),&[[240,20,20]],100001));assert!(!f.matches(&e("a.png"),&tags,Some((900,800)),&[[240,20,20]],100001));let mut dir=e("dir");dir.dir=true;assert!(f.matches(&dir,&[],None,&[],999999));}
#[test]fn tags_any_all_and_zero_unlimited(){let mut f=Filters::default();assert!(f.matches(&e("a.txt"),&[],None,&[],u64::MAX));f.tags.extend(["a".into(),"b".into()]);assert!(f.matches(&e("a.txt"),&["a".into()],None,&[],0));f.all=true;assert!(!f.matches(&e("a.txt"),&["a".into()],None,&[],0));assert!(f.matches(&e("a.txt"),&["a".into(),"b".into()],None,&[],0));}
#[test]fn colors_and_missing_dimensions(){assert!(color_close([240,20,20],[255,0,0]));assert!(!color_close([0,0,255],[255,0,0]));assert!(!color_close([0,0,0],[255,255,255]));let mut f=Filters::default();f.min_edge=2000;assert!(f.matches(&e("a.png"),&[],None,&[],0));}
}
