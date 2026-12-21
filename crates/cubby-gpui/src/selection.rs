use std::{collections::HashSet, path::PathBuf};

#[derive(Default)]
pub struct Selection { pub paths: HashSet<PathBuf>, anchor: Option<PathBuf> }
impl Selection {
    pub fn clear(&mut self) { self.paths.clear(); self.anchor=None; }
    pub fn click(&mut self, path: PathBuf, visible: &[PathBuf], ctrl: bool, shift: bool) {
        if shift {
            if let (Some(a),Some(b))=(self.anchor.as_ref().and_then(|p|visible.iter().position(|v|v==p)),visible.iter().position(|v|v==&path)) {
                if !ctrl { self.paths.clear(); }
                self.paths.extend(visible[a.min(b)..=a.max(b)].iter().cloned());
                return;
            }
        }
        if !ctrl { self.paths.clear(); }
        if !self.paths.insert(path.clone()) { self.paths.remove(&path); }
        self.anchor=Some(path);
    }
    pub fn all(&mut self, visible: &[PathBuf]) { self.paths=visible.iter().cloned().collect(); self.anchor=visible.first().cloned(); }

    /// 框选结果集。`paths` 必须按**屏幕顺序**（网格 hits 的顺序）传来：
    /// 这样详情栏取第一个才稳定，不会像 `HashSet::iter().next()` 那样每次
    /// 重算都跳到另一个文件、逼着详情栏反复 `stat` + 解缩略图（框选卡顿）。
    /// 集合没变就什么都不做，调用方据此省掉一次 `cx.notify()`。
    pub fn marquee(&mut self, paths: Vec<PathBuf>) -> bool {
        let same = self.paths.len() == paths.len()
            && paths.iter().all(|p| self.paths.contains(p));
        if same { return false; }
        self.anchor = paths.first().cloned();
        self.paths = paths.into_iter().collect();
        true
    }
}

/// 橡皮筋矩形（内容坐标）命中哪些卡片。返回按 `hits` 原顺序排列的路径，
/// 交给 `Selection::marquee` 用 —— 顺序稳定是框选流畅的关键。
pub fn marquee_hits(
    rect: (f32, f32, f32, f32), // left, right, top, bottom
    hits: &[(PathBuf, f32, f32, f32, f32)], // (path, x, y, w, h)
) -> Vec<PathBuf> {
    let (left, right, top, bottom) = rect;
    hits.iter()
        .filter(|(_, x, y, w, h)| *x < right && x + w > left && *y < bottom && y + h > top)
        .map(|(path, ..)| path.clone())
        .collect()
}
#[cfg(test)] mod tests {
    use super::*;
    #[test] fn ctrl_toggle_and_shift_anchor() {
        let v:Vec<PathBuf>=(0..6).map(|n|PathBuf::from(n.to_string())).collect();let mut s=Selection::default();
        s.click(v[1].clone(),&v,false,false);s.click(v[4].clone(),&v,true,false);assert_eq!(s.paths.len(),2);
        s.click(v[4].clone(),&v,true,false);assert_eq!(s.paths.len(),1);
        s.click(v[2].clone(),&v,false,true);assert_eq!(s.paths.len(),3);assert!(s.paths.contains(&v[4]));
        s.all(&v);assert_eq!(s.paths.len(),6);s.clear();assert!(s.paths.is_empty());
    }
    #[test] fn filtered_anchor_does_not_select_hidden_items() {
        let mut s=Selection::default();s.click("hidden".into(),&[],false,false);
        s.click("shown".into(),&["shown".into()],false,true);assert_eq!(s.paths.len(),1);assert!(s.paths.contains(&PathBuf::from("shown")));
    }

    #[test] fn marquee_hits_are_in_screen_order_and_intersect_correctly() {
        let hits = vec![
            ("a".into(), 0.0, 0.0, 10.0, 10.0),
            ("b".into(), 20.0, 0.0, 10.0, 10.0),
            ("c".into(), 0.0, 20.0, 10.0, 10.0),
        ];
        // 右上角那一块：a 的右边缘正好贴着 left，不算相交
        let got = marquee_hits((10.0, 35.0, -1.0, 15.0), &hits);
        assert_eq!(got, vec![PathBuf::from("b")]);
        // 竖着框过左列（a 的上半 + c 的下半）：按屏幕顺序返回 a、c，不能是 HashSet 的任意序
        let got = marquee_hits((-1.0, 11.0, 5.0, 25.0), &hits);
        assert_eq!(got, vec![PathBuf::from("a"), PathBuf::from("c")]);
    }

    #[test] fn marquee_reports_change_and_keeps_first_as_anchor() {
        let mut s = Selection::default();
        let paths = vec![PathBuf::from("a"), PathBuf::from("b")];
        assert!(s.marquee(paths.clone()));
        assert_eq!(s.paths.len(), 2);
        // 同一批再喂一次（框选时鼠标每动 1px 都会重算）必须无变化
        assert!(!s.marquee(paths.clone()));
        assert!(!s.marquee(vec![PathBuf::from("b"), PathBuf::from("a")]));
        assert!(s.marquee(vec![PathBuf::from("c")]));
        assert_eq!(s.paths.len(), 1);
        // shift 点击应接着框选的第一个（锚点 c）往后选，而不是旧锚点 a
        let visible = vec![PathBuf::from("a"), "b".into(), "c".into(), "d".into()];
        s.click(PathBuf::from("d"), &visible, false, true);
        assert!(s.paths.contains(&PathBuf::from("c")));
        assert!(s.paths.contains(&PathBuf::from("d")));
        assert!(!s.paths.contains(&PathBuf::from("a")));
    }
}
