//! 程序化绘制的应用图标，供窗口、托盘图标与打包脚本生成 .ico / .icns / .png 使用。
//!
//! 图形是字母 D：竖笔画是一部手机（圆角矩形，中间一块品牌蓝屏幕），半圆是桥拱。
//! 应用图标为深藏青圆角方块 + 白色图形；托盘图标（macOS 菜单栏）只用图形剪影。

type Pt = (f32, f32);
type Rgb = (u8, u8, u8);

const NAVY: Rgb = (18, 26, 43);
const WHITE: Rgb = (255, 255, 255);
const BLUE: Rgb = (59, 111, 224);
const PAPER: Rgb = (242, 241, 236);

/// 圆角矩形（64×64 坐标系）
#[derive(Clone, Copy)]
struct Rect {
    cx: f32,
    cy: f32,
    hw: f32,
    hh: f32,
    r: f32,
}

/// 右半圆环（桥拱）
#[derive(Clone, Copy)]
struct Bowl {
    cx: f32,
    cy: f32,
    r_out: f32,
    r_in: f32,
}

/// 图形各部分：手机、屏幕、桥拱
#[derive(Clone, Copy)]
struct Mark {
    phone: Rect,
    screen: Rect,
    bowl: Bowl,
}

/// 以 (33, 32) 为中心整体缩放的图形
fn mark(scale: f32) -> Mark {
    let (px, py) = (33.0, 32.0);
    let at = |v: f32, p: f32| p + (v - p) * scale;
    let rect = |cx: f32, cy: f32, hw: f32, hh: f32, r: f32| Rect {
        cx: at(cx, px),
        cy: at(cy, py),
        hw: hw * scale,
        hh: hh * scale,
        r: r * scale,
    };
    Mark {
        phone: rect(20.0, 32.0, 8.5, 21.0, 4.5),
        screen: rect(20.0, 32.0, 4.0, 16.5, 2.0),
        bowl: Bowl { cx: at(33.5, px), cy: 32.0, r_out: 21.0 * scale, r_in: 13.0 * scale },
    }
}

/// 点到实心圆角矩形的带符号距离（内部为负）
fn rrect_sdf(p: Pt, r: Rect) -> f32 {
    let qx = (p.0 - r.cx).abs() - (r.hw - r.r);
    let qy = (p.1 - r.cy).abs() - (r.hh - r.r);
    let (ox, oy) = (qx.max(0.0), qy.max(0.0));
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r.r
}

/// 点到右半圆环的带符号距离
fn bowl_sdf(p: Pt, b: Bowl) -> f32 {
    let rho = ((p.0 - b.cx) * (p.0 - b.cx) + (p.1 - b.cy) * (p.1 - b.cy)).sqrt();
    (rho - b.r_out).max(b.r_in - rho).max(b.cx - p.0)
}

/// 各部分的覆盖率（手机, 屏幕, 桥拱），n×n；画面对应 64×64 坐标系中以 (ox, oy) 为左上角、边长 size 的区域
fn coverage(n: u32, ox: f32, oy: f32, size: f32, scale: f32) -> Vec<[f32; 3]> {
    let s = n as f32 / size;
    let m = mark(scale);
    (0..n * n)
        .map(|i| {
            let p = (((i % n) as f32 + 0.5) / s + ox, ((i / n) as f32 + 0.5) / s + oy);
            let c = |d: f32| (0.5 - d * s).clamp(0.0, 1.0);
            [c(rrect_sdf(p, m.phone)), c(rrect_sdf(p, m.screen)), c(bowl_sdf(p, m.bowl))]
        })
        .collect()
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let f = |x: u8, y: u8| (x as f32 * (1.0 - t) + y as f32 * t) as u8;
    (f(a.0, b.0), f(a.1, b.1), f(a.2, b.2))
}

/// 应用图标：深藏青圆角方块 + 白色图形 + 品牌蓝屏幕，返回 n×n 的 RGBA 像素
pub fn rgba(n: u32) -> (Vec<u8>, u32) {
    tile(n, NAVY, WHITE, BLUE)
}

/// 浅色方块版本（米色方块 + 藏青图形），用在深色的任务栏 / 面板上
pub fn rgba_inverted(n: u32) -> (Vec<u8>, u32) {
    tile(n, PAPER, NAVY, BLUE)
}

fn tile(n: u32, bg: Rgb, fg: Rgb, screen: Rgb) -> (Vec<u8>, u32) {
    let s = n as f32 / 64.0;
    let g = coverage(n, 0.0, 0.0, 64.0, 1.0);
    let mut out = vec![0u8; (n * n * 4) as usize];
    // 方块留 2 个单位边距（Windows / Linux 上与其他图标大小协调）；圆角约为边长的 22%
    let (half, rad) = (30.0f32, 13.5f32);
    for (i, &[phone, scr, bowl]) in g.iter().enumerate() {
        let (x, y) = ((i as u32 % n) as f32 + 0.5, (i as u32 / n) as f32 + 0.5);
        let (x, y) = (x / s, y / s);
        let qx = ((x - 32.0).abs() - (half - rad)).max(0.0);
        let qy = ((y - 32.0).abs() - (half - rad)).max(0.0);
        let d = (qx * qx + qy * qy).sqrt() - rad;
        let alpha = (0.5 - d * s).clamp(0.0, 1.0);
        let c = mix(mix(bg, screen, phone * scr), fg, (phone * (1.0 - scr)).max(bowl));
        out[i * 4..i * 4 + 4].copy_from_slice(&[c.0, c.1, c.2, (alpha * 255.0) as u8]);
    }
    (out, n)
}

/// 托盘图标（只有图形剪影，透明背景）：dark=true 为白色（深色任务栏），否则黑色。
/// macOS 菜单栏使用黑色版本作为模板图标，系统会按明暗模式自动着色。
pub fn tray_rgba(n: u32, dark: bool) -> (Vec<u8>, u32) {
    // 托盘里没有底板：放大图形，铺满图标区域
    let g = coverage(n, 0.0, 0.0, 64.0, 1.3);
    let c = if dark { 255 } else { 0 };
    let mut out = vec![0u8; (n * n * 4) as usize];
    for (i, &[phone, scr, bowl]) in g.iter().enumerate() {
        let a = (phone * (1.0 - scr)).max(bowl);
        out[i * 4..i * 4 + 4].copy_from_slice(&[c, c, c, (a * 255.0) as u8]);
    }
    (out, n)
}

/// 未压缩 PNG 编码（不依赖压缩库，体积较大但无妨）
pub fn png(n: u32) -> Vec<u8> {
    let (rgba, _) = rgba(n);
    let mut raw = Vec::with_capacity(rgba.len() + n as usize);
    for row in rgba.chunks((n * 4) as usize) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    // zlib 存储块（不压缩）
    let mut z = vec![0x78, 0x01];
    for (i, chunk) in raw.chunks(65535).enumerate() {
        let last = (i + 1) * 65535 >= raw.len();
        z.push(u8::from(last));
        let len = chunk.len() as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(chunk);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&n.to_be_bytes());
    ihdr.extend_from_slice(&n.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = 0xffff_ffffu32;
    for &x in kind.iter().chain(data) {
        crc ^= x as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

/// Windows .ico（内嵌 PNG，含 16–256 多种尺寸）
pub fn ico() -> Vec<u8> {
    let sizes = [16u32, 32, 48, 64, 128, 256];
    let pngs: Vec<Vec<u8>> = sizes.iter().map(|&s| png(s)).collect();
    let mut out = vec![0, 0, 1, 0];
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (s, p) in sizes.iter().zip(&pngs) {
        let d = if *s >= 256 { 0 } else { *s as u8 };
        out.extend_from_slice(&[d, d, 0, 0, 1, 0, 32, 0]);
        out.extend_from_slice(&(p.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += p.len() as u32;
    }
    for p in pngs {
        out.extend_from_slice(&p);
    }
    out
}

/// macOS .icns（内嵌 PNG：128、256、512）
pub fn icns() -> Vec<u8> {
    let entries: [(&[u8; 4], u32); 3] = [(b"ic07", 128), (b"ic08", 256), (b"ic09", 512)];
    let mut body = Vec::new();
    for (kind, size) in entries {
        let p = png(size);
        body.extend_from_slice(kind);
        body.extend_from_slice(&(p.len() as u32 + 8).to_be_bytes());
        body.extend_from_slice(&p);
    }
    let mut out = b"icns".to_vec();
    out.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn png_header() {
        let p = super::png(16);
        assert_eq!(&p[1..4], b"PNG");
        assert_eq!(&super::ico()[..4], &[0, 0, 1, 0]);
    }

    #[test]
    fn glyph_is_drawn() {
        // 白色的 D（手机 + 桥拱）和蓝色的屏幕都有足够的像素
        let (px, n) = super::rgba(64);
        let white = px.chunks(4).filter(|c| c[0] > 200 && c[1] > 200 && c[2] > 200 && c[3] > 200).count();
        assert!(white > 600 && white < 1300, "{white}");
        let blue = px.chunks(4).filter(|c| c[0] < 120 && c[2] > 180 && c[3] > 200).count();
        assert!(blue > 150 && blue < 400, "{blue}");
        // 四角透明（圆角方块）
        assert_eq!(px[3], 0);
        assert_eq!(px[((n * n - 1) * 4 + 3) as usize], 0);
        let (t, _) = super::tray_rgba(32, false);
        assert!(t.chunks(4).any(|c| c[3] > 200));
    }
}
