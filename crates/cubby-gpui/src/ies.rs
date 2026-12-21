//! IES 光域网（IESNA LM-63）预览。
//!
//! `.ies` 不是图片，是一盏灯的**配光数据**：一组垂直角 × 水平角上的光强（坎德拉）。
//! 用户要看的不是那堆数字，而是「这盏灯照出来是什么形状」——所以这里把它渲染成
//! **一盏灯洗一面墙**：灯装在画面顶端、离墙一小段距离，墙上每个像素按「灯 → 该点」
//! 的方向去查配光表，再乘上入射角余弦和距离平方反比，最后做色调映射。
//! 窄光束出来是一道尖锥，宽光束出来是一片洗墙，歪头灯（水平角不对称）出来是偏的，
//! 和灯具厂商目录里的光斑图是同一种读法。
//!
//! 渲染结果自带**圆角**（四角透明），卡片、详情栏、查看器里都是一块圆角矩形的光预览。

use std::path::Path;

use image::{DynamicImage, Rgba, RgbaImage};

/// 单个 `.ies` 最多读这么多字节。真实文件只有几 KB 到几百 KB，
/// 超过这个量只可能是选错了文件，不能让它把内存吃掉。
const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// 一份解析好的配光数据。
#[derive(Debug, Clone)]
pub struct Ies {
    /// 垂直角（度），升序。0 = 正下方，90 = 水平。
    pub vertical: Vec<f32>,
    /// 水平角（度），升序。
    pub horizontal: Vec<f32>,
    /// 光强表，行优先：`candela[水平角下标 * 垂直角个数 + 垂直角下标]`，已乘过文件里的乘数。
    candela: Vec<f32>,
    /// 表里的最大光强（cd），给说明文字用。
    pub max_candela: f32,
}

impl Ies {
    /// 任意方向上的光强（cd）。垂直角 / 水平角都是线性插值。
    pub fn candela_at(&self, vertical: f32, horizontal: f32) -> f32 {
        let (v0, v1, tv) = bracket(&self.vertical, vertical);
        let h = self.fold_horizontal(horizontal);
        let (h0, h1, th) = bracket(&self.horizontal, h);
        let nv = self.vertical.len();
        let at = |hi: usize, vi: usize| self.candela[hi * nv + vi];
        let a = lerp(at(h0, v0), at(h0, v1), tv);
        let b = lerp(at(h1, v0), at(h1, v1), tv);
        lerp(a, b, th).max(0.0)
    }

    /// 把任意水平角折回文件实际给出的范围。
    ///
    /// 文件只给 0–90 说明左右、前后都对称；给到 180 说明前后对称；给到 360 才是完整一圈。
    /// 不折的话，灯的另一半（文件里没有的那部分）会被当成没有光。
    fn fold_horizontal(&self, horizontal: f32) -> f32 {
        let (Some(first), Some(last)) = (self.horizontal.first(), self.horizontal.last()) else { return 0.0 };
        let (first, last) = (*first, *last);
        let mut h = horizontal.rem_euclid(360.0);
        if last < 359.5 {
            if h > 180.0 { h = 360.0 - h; }
            if last < 179.5 && h > 90.0 { h = 180.0 - h; }
        }
        h.clamp(first, last)
    }

    /// 给查看器说明文字用的一行摘要。
    pub fn summary(&self) -> String {
        let range = |angles: &[f32]| match (angles.first(), angles.last()) {
            (Some(a), Some(b)) => format!("{a:.0}°–{b:.0}°"),
            _ => "—".to_string(),
        };
        format!(
            "IES 光域网 · 最大光强 {:.0} cd · 垂直 {} · 水平 {}",
            self.max_candela,
            range(&self.vertical),
            range(&self.horizontal),
        )
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 { a + (b - a) * t }

/// 在升序角度表里找包住 `value` 的两个下标和插值系数（越界按端点钳制）。
fn bracket(angles: &[f32], value: f32) -> (usize, usize, f32) {
    if angles.is_empty() { return (0, 0, 0.0); }
    if angles.len() == 1 || value <= angles[0] { return (0, 0, 0.0); }
    let last = angles.len() - 1;
    if value >= angles[last] { return (last, last, 0.0); }
    let mut hi = 1;
    while hi < last && angles[hi] < value { hi += 1; }
    let lo = hi - 1;
    let span = angles[hi] - angles[lo];
    let t = if span.abs() < f32::EPSILON { 0.0 } else { (value - angles[lo]) / span };
    (lo, hi, t.clamp(0.0, 1.0))
}

/// 读文件（带大小上限）。
pub fn read(path: &Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("IES 文件读取失败：{e}"))?;
    if meta.len() > MAX_BYTES {
        return Err(format!("IES 文件超过 {} MiB 读取上限，多半不是光域网文件", MAX_BYTES / 1024 / 1024));
    }
    std::fs::read(path).map_err(|e| format!("IES 文件读取失败：{e}"))
}

/// 解析 LM-63-1995 / LM-63-2002 / IESNA91。
pub fn parse(text: &str) -> Result<Ies, String> {
    // 定位配光数据：优先 TILT 行；没有就找第一行「整行都是数字」的。
    let (tilt, data_start) = find_data(text)?;
    let tokens: Vec<&str> = tokenize(&text[data_start..]).collect();
    let mut reader = Reader { tokens: &tokens, cursor: 0 };

    // TILT：NONE 直接进数据；内联的倾斜数据要整块跳过。
    // 指向外部倾斜数据文件的那种读不到那份文件，但不该因此整份 IES 都出不来 ——
    // 多出来的那截数字会由下面的「按总数对齐」自动跳过去。
    if let Ok(pairs) = tilt.parse::<f32>() {
        let pairs = pairs.max(0.0) as usize;
        // 倾斜块：灯到灯具的几何 4 个数 + 每对（角度, 乘数）。
        for _ in 0..(4 + pairs * 2) {
            if reader.next_token().is_none() {
                return Err("IES 的倾斜数据不完整".into());
            }
        }
    }

    let _lamps = reader.next_f32("灯数")?;
    let _lumens = reader.next_f32("每盏灯流明")?;
    let multiplier = reader.next_f32("光强乘数")?;
    let vertical_count = reader.next_f32("垂直角个数")?.max(0.0) as usize;
    let horizontal_count = reader.next_f32("水平角个数")?.max(0.0) as usize;
    let _photometric_type = reader.next_f32("配光类型")?;
    let _units = reader.next_f32("单位类型")?;
    let _width = reader.next_f32("宽度")?;
    let _length = reader.next_f32("长度")?;
    let _height = reader.next_f32("高度")?;

    if vertical_count == 0 || horizontal_count == 0 {
        return Err("IES 没有给出任何角度".into());
    }
    if vertical_count > 2000 || horizontal_count > 2000 {
        return Err("IES 的角度个数异常（超过 2000），文件可能损坏".into());
    }

    // 10 个标准头字段之后，厂商常常还多写几个：3ds Max 与 ERCO 导出的文件都会再写
    // 3 个（镇流器系数 / 预留 / 输入瓦数）。不跳过去，角度表就整段错位 —— 读出来的
    // 「垂直角」是 1、1、250、0、5…这种垃圾，光斑形状全错。
    // 用「应该还剩多少个数」反推，把多出来的字段对齐掉。
    let expected = vertical_count + horizontal_count + vertical_count * horizontal_count;
    let available = tokens.len().saturating_sub(reader.cursor);
    if available < expected {
        return Err(format!("IES 数据不完整：应有 {expected} 个数，只剩 {available} 个"));
    }
    let mut start = None;
    let mut best_score = f32::INFINITY;
    for skip in 0..=(available - expected) {
        let Some(score) = layout_score(&tokens, reader.cursor + skip, vertical_count, horizontal_count) else { continue };
        if score < best_score {
            best_score = score;
            start = Some(reader.cursor + skip);
        }
    }
    let Some(start) = start else {
        return Err("IES 的角度表读不出来（数据错位或格式非标准）".into());
    };
    reader.cursor = start;

    let mut vertical = Vec::with_capacity(vertical_count);
    for _ in 0..vertical_count { vertical.push(reader.next_f32("垂直角")?); }
    let mut horizontal = Vec::with_capacity(horizontal_count);
    for _ in 0..horizontal_count { horizontal.push(reader.next_f32("水平角")?); }

    let total = vertical_count * horizontal_count;
    let mut candela = Vec::with_capacity(total);
    for _ in 0..total {
        let value = reader.next_f32("光强")?;
        candela.push(if value.is_finite() { value * multiplier } else { 0.0 });
    }
    let max_candela = candela.iter().copied().fold(0.0f32, f32::max);

    // 少数文件的角度是降序给的：整体翻过来，查找才能用线性扫描。
    if vertical.first() > vertical.last() {
        vertical.reverse();
        for h in 0..horizontal_count {
            candela[h * vertical_count..(h + 1) * vertical_count].reverse();
        }
    }
    if horizontal.first() > horizontal.last() {
        horizontal.reverse();
        let mut flipped = Vec::with_capacity(total);
        for h in (0..horizontal_count).rev() {
            flipped.extend_from_slice(&candela[h * vertical_count..(h + 1) * vertical_count]);
        }
        candela = flipped;
    }

    if max_candela <= 0.0 {
        return Err("IES 里的光强全为 0，没有可预览的配光".into());
    }
    Ok(Ies { vertical, horizontal, candela, max_candela })
}

/// 行内找 `TILT=`，返回等号之后的字节下标（相对该行）。
fn find_tilt(line: &str) -> Option<usize> {
    let upper = line.to_ascii_uppercase();
    let at = upper.find("TILT")?;
    let rest = &upper[at + 4..];
    let trimmed = rest.trim_start();
    if !trimmed.starts_with('=') { return None; }
    // 只认「整行就是 TILT=」或紧跟在关键字后面的写法，别把正文里的字符串当头部。
    let before = line[..at].trim();
    if !before.is_empty() && !before.ends_with(']') {
        return None;
    }
    Some(at + 4 + (rest.len() - trimmed.len()) + 1)
}

/// 找到配光数据的起点。返回 (TILT 的值, 数据起点字节下标)。
///
/// 现实里的 IES 有三种开头：
/// * 标准：`IESNA:LM-63-1995` + 若干 `[关键字]` 行 + `TILT=NONE`；
/// * 3ds Max 导出：直接从 `TILT=NONE` 开始，没有 IESNA 头；
/// * ERCO 导出：厂商自己的抬头（几行文字和 `-`）之后才是 `TILT=NONE`。
/// 所以**不能**拿 IESNA 头当门槛 —— 少了它，整份文件都被判成「不是 IES」。
/// 连 TILT 行都没有的，就找第一行「整行都是数字、至少 10 个」的（10 个标准头字段）。
fn find_data(text: &str) -> Result<(String, usize), String> {
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        if let Some(at) = find_tilt(line) {
            let (value, rest) = split_first_token(&line[at..]);
            return Ok((value.to_string(), offset + at + rest));
        }
        let trimmed = line.trim_start();
        let mut numeric = 0usize;
        let mut total = 0usize;
        for token in trimmed.split_whitespace() {
            total += 1;
            if token.parse::<f32>().is_ok() { numeric += 1; }
        }
        if total >= 10 && numeric == total {
            return Ok(("NONE".to_string(), offset + (line.len() - trimmed.len())));
        }
        offset += line.len();
    }
    Err("不是 IES 光域网文件：找不到 TILT 行，也找不到配光数据".into())
}

/// 切开第一个词，返回 (这个词, 下一个词的起始字节下标)。
fn split_first_token(text: &str) -> (&str, usize) {
    let trimmed = text.trim_start();
    let lead = text.len() - trimmed.len();
    let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let token = &trimmed[..end];
    let bytes = text.as_bytes();
    let mut next = lead + end;
    while next < text.len() && (bytes[next] as char).is_whitespace() { next += 1; }
    (token, next)
}

/// 给某个候选起点打分：分越低越像真的角度表。返回 `None` 表示这儿根本不是角度表。
///
/// 为什么要打分而不是「合法就用」：厂商塞在头后面那几个杂项（1、1、250）**恰好也是升序的**，
/// 光看「升序」会把它们当成角度表，垂直角就变成 1°、1°、250°，光斑形状全错。
/// 真正的判据是：**垂直角一定从 0°（正下方）起**，而杂项不会。
fn layout_score(tokens: &[&str], start: usize, vertical_count: usize, horizontal_count: usize) -> Option<f32> {
    // 角度表后面还得放得下全部光强，否则这个起点是假的。
    let needed = vertical_count + horizontal_count + vertical_count * horizontal_count;
    if start + needed > tokens.len() { return None; }
    let mut score = 0.0f32;
    let mut previous = f32::NEG_INFINITY;
    let mut first = 0.0f32;
    for index in 0..vertical_count {
        let angle = tokens.get(start + index)?.parse::<f32>().ok()?;
        if !angle.is_finite() { return None; }
        if angle < previous - 0.001 { return None; } // 垂直角必须升序
        if index == 0 { first = angle; }
        previous = angle;
    }
    let mut horizontal_zero = false;
    for index in 0..horizontal_count {
        let angle = tokens.get(start + vertical_count + index)?.parse::<f32>().ok()?;
        if !angle.is_finite() || !(0.0..=360.0).contains(&angle) { return None; }
        if angle == 0.0 { horizontal_zero = true; }
    }
    if first.abs() > 0.5 { score += 100.0; }
    if first < 0.0 { score += 50.0; }
    if !horizontal_zero { score += 20.0; }
    Some(score)
}

/// 按空白和逗号切数字（LM-63 允许两种分隔符混用）。
fn tokenize(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || c == ',').filter(|token| !token.is_empty())
}

/// 数字流读取器。LM-63 的数据就是一长串空白分隔的数，顺着读下去就行。
struct Reader<'a> {
    tokens: &'a [&'a str],
    cursor: usize,
}

impl<'a> Reader<'a> {
    fn next_token(&mut self) -> Option<&'a str> {
        let token = self.tokens.get(self.cursor).copied();
        if token.is_some() { self.cursor += 1; }
        token
    }

    fn next_f32(&mut self, what: &str) -> Result<f32, String> {
        let token = self.next_token().ok_or_else(|| format!("IES 数据不完整：缺少{what}"))?;
        token.parse::<f32>().map_err(|_| format!("IES 数据非法：{what} 不是数字（{token}）"))
    }
}

/// 读文件 → 解析 → 渲染。
pub fn preview(path: &Path, edge: u32) -> Result<DynamicImage, String> {
    let bytes = read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let ies = parse(&text)?;
    Ok(render(&ies, edge.max(32)))
}

/// 把配光数据画成「一盏灯洗一面墙」的圆角矩形预览。
pub fn render(ies: &Ies, edge: u32) -> DynamicImage {
    let width = edge.max(16);
    let height = (width * 3 / 4).max(16);

    // 灯装在顶端、离墙很近，墙上自然形成「顶端最亮、往下摊开」的光锥
    //（和灯具目录里的洗墙图同一种读法）。
    let (mut field, mut peak) = wall_field(ies, width, height);
    // 墙面图的亮核要压住（洗墙图就该有个灼亮的锥心），配光图不用 —— 那张图要看的是形状。
    let mut shoulder = 2.6f32;
    if peak <= 0.0 {
        // 这盏灯的光压根打不到墙上（朝上打 / 朝侧打）：墙面那张会是全黑。
        // 与其给一张黑图，不如画标准的**径向配光图**：半径 = 垂直角，角度 = 水平角。
        let (polar, polar_peak) = polar_field(ies, width, height);
        if polar_peak > 0.0 {
            field = polar;
            peak = polar_peak;
            shoulder = 1.1;
        }
    }
    if peak <= 0.0 { peak = 1.0; }

    // 墙面底色：接近黑的暖灰，灯没照到的地方也不是死黑（和灯具目录里的光斑图一致）。
    const WALL: [f32; 3] = [15.0, 15.0, 16.0];
    // 灯的颜色：略偏暖的白。
    const LAMP: [f32; 3] = [255.0, 246.0, 230.0];

    let radius = (height as f32 * 0.07).max(4.0);
    let mut image = RgbaImage::new(width, height);
    for py in 0..height {
        for px in 0..width {
            let alpha = rounded_alpha(px, py, width, height, radius);
            if alpha <= 0.0 { continue; }
            let energy = field[(py * width + px) as usize] / peak;
            // 指数肩部：亮核不过曝，边缘的余光也留得住。
            let lit = 1.0 - (-shoulder * energy).exp();
            // 墙面颗粒：极轻的噪点，让它读成「墙」而不是一块渐变。
            let grain = 0.93 + 0.07 * hash(px, py);
            let channel = |wall: f32, lamp: f32| ((wall + (lamp - wall) * lit) * grain).clamp(0.0, 255.0) as u8;
            image.put_pixel(
                px,
                py,
                Rgba([
                    channel(WALL[0], LAMP[0]),
                    channel(WALL[1], LAMP[1]),
                    channel(WALL[2], LAMP[2]),
                    (alpha * 255.0).round() as u8,
                ]),
            );
        }
    }
    DynamicImage::ImageRgba8(image)
}

/// 墙上每个像素的照度。
fn wall_field(ies: &Ies, width: u32, height: u32) -> (Vec<f32>, f32) {
    // 单位统一成「画面高度 = 1」。
    let unit = height as f32;
    let half_width = width as f32 / 2.0;
    // 灯离墙的距离：越近，墙上的光斑越尖、顶端越亮（像贴着墙的洗墙灯）。
    let standoff = 0.14;
    // 灯位：刚好在画面外一点点，光斑从顶边开始往下铺。
    let lamp_y = -0.06;

    let mut field = vec![0.0f32; (width * height) as usize];
    let mut peak = 0.0f32;
    for py in 0..height {
        for px in 0..width {
            let x = (px as f32 + 0.5 - half_width) / unit;
            let y = (py as f32 + 0.5) / unit;
            let dx = x;
            let dy = y - lamp_y;
            let distance = (dx * dx + dy * dy + standoff * standoff).sqrt();
            // 垂直角：0 = 正下方（顺着灯轴），90 = 水平。
            let vertical = (dy / distance).clamp(-1.0, 1.0).acos().to_degrees();
            // 水平角：以「正对墙」为 0°，往两侧张开。
            let horizontal = dx.atan2(standoff).to_degrees();
            let intensity = ies.candela_at(vertical, horizontal);
            // 照度 = 光强 × 入射角余弦 / 距离²；墙面法线朝向灯，余弦 = standoff / distance。
            let energy = intensity * standoff / (distance * distance * distance);
            field[(py * width + px) as usize] = energy;
            if energy > peak { peak = energy; }
        }
    }
    (field, peak)
}

/// 径向配光图（photometric web）兜底：半径 = 垂直角，角度 = 水平角。
///
/// 墙上完全打不到光时用这个：中心是灯轴（γ=0），圆周是水平面（γ=90°），
/// 每个方向上的亮度就是那个方向的光强。
fn polar_field(ies: &Ies, width: u32, height: u32) -> (Vec<f32>, f32) {
    let cx = width as f32 / 2.0;
    let cy = height as f32 / 2.0;
    let radius = width.min(height) as f32 * 0.46;
    let mut field = vec![0.0f32; (width * height) as usize];
    let mut peak = 0.0f32;
    for py in 0..height {
        for px in 0..width {
            let dx = px as f32 + 0.5 - cx;
            let dy = py as f32 + 0.5 - cy;
            let r = (dx * dx + dy * dy).sqrt();
            if r > radius { continue; }
            // 半径方向铺满这盏灯**真正发光的那段垂直角**：标准配光图只画 0–90°，
            // 碰上朝上打的灯（能量全在 90° 以上）就还是一片黑。
            let (lo, hi) = vertical_band(ies);
            let vertical = if hi - lo < 0.01 { lo } else { lo + (hi - lo) * (r / radius) };
            let horizontal = dx.atan2(dy).to_degrees();
            let energy = ies.candela_at(vertical, horizontal);
            field[(py * width + px) as usize] = energy;
            if energy > peak { peak = energy; }
        }
    }
    (field, peak)
}

/// 配光能量集中的那段垂直角（该角度上的光强 >= 峰值的 5%）。
fn vertical_band(ies: &Ies) -> (f32, f32) {
    let nv = ies.vertical.len();
    let nh = ies.horizontal.len();
    let mut low = f32::MAX;
    let mut high = f32::MIN;
    for (vi, &angle) in ies.vertical.iter().enumerate() {
        let row_peak = (0..nh).map(|hi| ies.candela[hi * nv + vi]).fold(0.0f32, f32::max);
        if row_peak >= ies.max_candela * 0.05 {
            low = low.min(angle);
            high = high.max(angle);
        }
    }
    if low > high { (0.0, 90.0) } else { (low, high) }
}

/// 圆角矩形的覆盖率（1px 抗锯齿）。四角之外返回 0。
fn rounded_alpha(px: u32, py: u32, width: u32, height: u32, radius: f32) -> f32 {
    let x = (px as f32 + 0.5 - width as f32 / 2.0).abs() - (width as f32 / 2.0 - radius);
    let y = (py as f32 + 0.5 - height as f32 / 2.0).abs() - (height as f32 / 2.0 - radius);
    let outside = x.max(0.0).hypot(y.max(0.0)) + x.min(0.0).max(y.min(0.0)) - radius;
    (0.5 - outside).clamp(0.0, 1.0)
}

/// 固定的伪随机噪点（同一张图每次渲染都一样，缩略图缓存才不会闪）。
fn hash(x: u32, y: u32) -> f32 {
    let mut n = x.wrapping_mul(374_761_393).wrapping_add(y.wrapping_mul(668_265_263));
    n = (n ^ (n >> 13)).wrapping_mul(1_274_126_177);
    ((n ^ (n >> 16)) & 0xffff) as f32 / 65_535.0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一份最小的 LM-63-1995：单灯、绝对光强、5 个垂直角 × 3 个水平角。
    const SAMPLE: &str = "IESNA:LM-63-1995
[TEST] CUBBY-UNIT
TILT=NONE
1 1000 1.0 5 3 1 2 0.1 0.1 0.05
0 22.5 45 67.5 90
0 45 90
100 90 60 20 0
100 90 60 20 0
100 90 60 20 0
";

    #[test]
    fn parses_the_header_and_the_table() {
        let ies = parse(SAMPLE).expect("样本应当能解析");
        assert_eq!(ies.vertical, vec![0.0, 22.5, 45.0, 67.5, 90.0]);
        assert_eq!(ies.horizontal, vec![0.0, 45.0, 90.0]);
        assert_eq!(ies.max_candela, 100.0);
    }

    #[test]
    fn interpolates_between_angles() {
        let ies = parse(SAMPLE).unwrap();
        // 表里 0° 是 100 cd、22.5° 是 90 cd：正中间就该是 95。
        assert!((ies.candela_at(11.25, 0.0) - 95.0).abs() < 1e-3);
        // 越界按端点钳制，不该插值出负数或乱跳。
        assert_eq!(ies.candela_at(-10.0, 0.0), 100.0);
        assert_eq!(ies.candela_at(120.0, 0.0), 0.0);
    }

    #[test]
    fn folds_horizontal_angles_by_the_symmetry_the_file_declares() {
        let ies = parse(SAMPLE).unwrap();
        // 文件只给到 90°：左右、前后都对称，-45° 与 135° 都该落回 45° 那一档。
        let at = |h: f32| ies.candela_at(0.0, h);
        assert!((at(45.0) - at(-45.0)).abs() < 1e-3);
        assert!((at(45.0) - at(135.0)).abs() < 1e-3);
        assert!((at(45.0) - at(315.0)).abs() < 1e-3);
    }

    /// 3ds Max 与 ERCO 导出的文件没有 IESNA 头，而且 10 个标准头字段之后还多 3 个
    /// （镇流器系数 / 预留 / 输入瓦数）。这两点跳不过去，整份文件都出不来图。
    #[test]
    fn parses_3ds_max_and_erco_variants() {
        // 3ds Max：第一行就是 TILT=NONE，没有 IESNA 头。
        let max = "TILT=NONE\n1 4800 4.8 3 1 1 2 -.17 0 0\n1.00 1.00 116\n0 45 90\n0\n100 50 0\n";
        let ies = parse(max).expect("3ds Max 导出的应当能解析");
        // 垂直角必须是 0/45/90 —— 不能把厂商塞的那三个杂项（1、1、116）当成角度。
        assert_eq!(ies.vertical, vec![0.0, 45.0, 90.0]);
        assert_eq!(ies.horizontal, vec![0.0]);
        // 光强要乘上文件里的乘数（4.8）。
        assert!((ies.candela_at(0.0, 0.0) - 480.0).abs() < 1e-3);

        // ERCO：厂商抬头 + 若干 "-" 行之后才是 TILT=NONE。
        let erco = "ERCO Leuchten GmbH  BY: ERCO/LUM650/8701\n73011023+CHM70/U/PAR38/12.IES\n-\n-\nTILT=NONE\n1 4100 4.1 2 2 1 2 -.12 0 0\n1.00 1.00 92\n0 90\n0 90\n100 0\n100 0\n";
        let ies = parse(erco).expect("ERCO 导出的应当能解析");
        assert_eq!(ies.vertical, vec![0.0, 90.0]);
        assert_eq!(ies.horizontal, vec![0.0, 90.0]);
        assert!((ies.candela_at(0.0, 0.0) - 410.0).abs() < 1e-3);
    }

    #[test]
    fn rejects_files_that_are_not_ies() {
        assert!(parse("just some text").is_err());
        assert!(parse("IESNA:LM-63-1995\n[TEST] x\n").is_err(), "没有 TILT 行");
        assert!(parse("IESNA:LM-63-1995\nTILT=NONE\n1 1 1 1 1 1 1 1 1 1\n0\n0\n0\n").is_err());
    }

    #[test]
    fn skips_inline_tilt_data() {
        // TILT=2 = 两对倾斜数据（角度, 乘数），前面还有 4 个「灯到灯具」的几何值。
        let text = "IESNA:LM-63-1995\nTILT=2\n2 0 0 0\n0 1.0\n30 1.0\n1 1000 1.0 2 1 1 2 0.1 0.1 0.05\n0 90\n0\n100 0\n";
        let ies = parse(text).expect("内联倾斜数据应当被跳过");
        assert_eq!(ies.vertical, vec![0.0, 90.0]);
        assert_eq!(ies.candela_at(0.0, 0.0), 100.0);
    }

    #[test]
    fn preview_is_a_rounded_panel_with_the_hot_spot_under_the_lamp() {
        let ies = parse(SAMPLE).unwrap();
        let image = render(&ies, 160).to_rgba8();
        assert_eq!((image.width(), image.height()), (160, 120));
        // 四角必须透明：这是一块圆角矩形。
        for (x, y) in [(0, 0), (159, 0), (0, 119), (159, 119)] {
            assert_eq!(image.get_pixel(x, y).0[3], 0, "({x},{y}) 该在圆角之外");
        }
        // 正中偏上（灯的正下方）必须比两侧亮。
        let lum = |x: u32, y: u32| {
            let p = image.get_pixel(x, y).0;
            p[0] as u32 + p[1] as u32 + p[2] as u32
        };
        assert!(lum(80, 20) > lum(8, 20), "灯下方应比左边缘亮");
        assert!(lum(80, 20) > 60, "灯下方不该是一片黑：{}", lum(80, 20));
    }

    #[test]
    fn a_beam_that_misses_the_wall_falls_back_to_the_photometric_web() {
        // 光全在 90° 以上（往上打）：墙上打不到一点，墙那张图会是全黑。
        // 这时改画径向配光图：中心是灯轴，不能给用户一块黑板。
        let text = "IESNA:LM-63-1995\nTILT=NONE\n1 1000 1.0 3 1 1 2 0.1 0.1 0.05\n90 120 150\n0\n0 0 100\n";
        let ies = parse(text).unwrap();
        let image = render(&ies, 120).to_rgba8();
        let bright = image.pixels().filter(|p| p.0[0] > 60).count();
        assert!(bright > 20, "朝上打的灯也该有一片亮区，实际亮像素 {bright}");
        // 中心是灯轴：那里最亮。
        let center = image.get_pixel(60, 60).0[0];
        assert!(center > 60, "配光图中心（灯轴）该最亮，实际 {center}");
    }

    #[test]
    fn the_distribution_decides_where_the_light_lands() {
        // 窄光束（光全在 0–10°）：墙上最亮的地方靠近画面下方（垂直角小的地方）。
        let text = "IESNA:LM-63-1995\nTILT=NONE\n1 1000 1.0 3 1 1 2 0.1 0.1 0.05\n0 5 10\n0\n100 50 0\n";
        let ies = parse(text).unwrap();
        let image = render(&ies, 160).to_rgba8();
        let lum = |x: u32, y: u32| {
            let p = image.get_pixel(x, y).0;
            p[0] as u32 + p[1] as u32 + p[2] as u32
        };
        assert!(
            lum(80, 100) > lum(80, 6),
            "窄光束应当照亮画面下方：下 {} 上 {}",
            lum(80, 100),
            lum(80, 6)
        );
    }

    /// 手动验收：`CUBBY_IES_DIR=<目录> cargo test -p cubby-gpui ies_batch -- --ignored --nocapture`
    ///
    /// 把目录里（递归）每个 .ies 都解析并渲染，拼成一张图：出图的贴上去，
    /// 没出图的位置画成红块 —— 一眼看出哪几个没认出来。
    #[test]
    #[ignore]
    fn ies_batch() {
        let Ok(dir) = std::env::var("CUBBY_IES_DIR") else { return };
        let mut files: Vec<std::path::PathBuf> = Vec::new();
        let mut stack = vec![std::path::PathBuf::from(&dir)];
        while let Some(current) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&current) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() { stack.push(path); }
                else if path.extension().map(|ext| ext.eq_ignore_ascii_case("ies")).unwrap_or(false) {
                    files.push(path);
                }
            }
        }
        files.sort();
        let cell_w = 160u32;
        let cell_h = 120u32;
        let columns = 5usize;
        let rows = files.len().div_ceil(columns).max(1);
        let mut sheet = image::RgbaImage::new(columns as u32 * cell_w, rows as u32 * cell_h);
        let mut failed: Vec<String> = Vec::new();
        for (index, path) in files.iter().enumerate() {
            let x = (index % columns) as u32 * cell_w;
            let y = (index / columns) as u32 * cell_h;
            match preview(path, cell_w) {
                Ok(image) => {
                    let picture = image.to_rgba8();
                    image::imageops::replace(&mut sheet, &picture, i64::from(x), i64::from(y));
                }
                Err(error) => {
                    failed.push(format!("{}：{error}", path.file_name().unwrap_or_default().to_string_lossy()));
                    for dy in 0..cell_h {
                        for dx in 0..cell_w {
                            sheet.put_pixel(x + dx, y + dy, image::Rgba([120, 30, 30, 255]));
                        }
                    }
                }
            }
        }
        let output = std::path::PathBuf::from("../../build-logs/ies-preview");
        std::fs::create_dir_all(&output).unwrap();
        let file = output.join("batch.png");
        sheet.save(&file).unwrap();
        println!("共 {} 个，出图失败 {} 个", files.len(), failed.len());
        for line in &failed { println!("  {line}"); }
        println!("拼版输出：{}", file.display());
    }

    /// 手动验收：`cargo test -p cubby-gpui ies_probe -- --ignored --nocapture`
    ///
    /// 造一份典型的下照灯 IES（窄光束、左右对称），把光预览渲染成 PNG 出来肉眼看。
    #[test]
    #[ignore]
    fn ies_probe() {
        let mut text = String::from("IESNA:LM-63-1995\n[TEST] CUBBY PROBE\nTILT=NONE\n1 4200 1.0 19 10 1 2 0.12 0.30 0.09\n");
        let vertical: Vec<f32> = (0..19).map(|i| i as f32 * 5.0).collect();
        let horizontal: Vec<f32> = (0..10).map(|i| i as f32 * 10.0).collect();
        text.push_str(&vertical.iter().map(|v| format!("{v} ")).collect::<String>());
        text.push('\n');
        text.push_str(&horizontal.iter().map(|h| format!("{h} ")).collect::<String>());
        text.push('\n');
        for h in &horizontal {
            for v in &vertical {
                // 典型的下照灯：轴上最强，随垂直角快速衰减；水平方向再收一点。
                let falloff = (-(v * v) / (2.0 * 26.0 * 26.0)).exp();
                let sideways = 1.0 - 0.35 * (h / 90.0);
                text.push_str(&format!("{:.1} ", 5200.0 * falloff * sideways));
            }
            text.push('\n');
        }
        let ies = parse(&text).expect("样本应当能解析");
        println!("{}", ies.summary());
        let output = std::path::PathBuf::from("../../build-logs/ies-preview");
        std::fs::create_dir_all(&output).unwrap();
        let file = output.join("downlight.png");
        render(&ies, 640).save(&file).unwrap();
        println!("预览输出：{}", file.display());

        // 朝上打的灯：墙上没有光，改画径向配光图。
        let up = "IESNA:LM-63-1995\nTILT=NONE\n1 1000 1.0 5 5 1 2 0.1 0.1 0.05\n0 30 60 90 120\n0 45 90 135 180\n0 0 0 0 100\n0 0 0 0 90\n0 0 0 0 60\n0 0 0 0 20\n0 0 0 0 0\n";
        let up = parse(up).expect("朝上打的样本也该能解析");
        let file = output.join("uplight.png");
        render(&up, 640).save(&file).unwrap();
        println!("预览输出：{}", file.display());
    }
}
