//! 软件图标：一个光标跨过两块屏幕的接缝。窗口、托盘和程序文件（build.rs）共用这一份画法。

type P = (f32, f32);
/// 光标外形，坐标以 64×64 为准
const ARROW: [P; 7] = [(16., 8.), (16., 52.), (27., 42.), (34., 57.), (43., 53.), (36., 38.5), (51., 38.5)];
const FACE: [f32; 3] = [26., 31., 39.];
const EDGE: [f32; 3] = [74., 84., 100.];
const LEFT: [f32; 3] = [220., 226., 236.];
const RIGHT: [f32; 3] = [91., 140., 255.];

fn inside(x: f32, y: f32) -> bool {
    let mut c = false;
    for i in 0..ARROW.len() {
        let (a, b) = (ARROW[i], ARROW[(i + 1) % ARROW.len()]);
        if (a.1 > y) != (b.1 > y) && x < (b.0 - a.0) * (y - a.1) / (b.1 - a.1) + a.0 {
            c = !c;
        }
    }
    c
}

/// 到圆角方块边缘的距离，里面为负。
fn block(x: f32, y: f32) -> f32 {
    let (dx, dy) = ((x - 32.).abs() - 20., (y - 32.).abs() - 20.);
    dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.) - 12.
}

fn color(x: f32, y: f32, line: f32) -> Option<[f32; 3]> {
    let d = block(x, y);
    if d > 0. {
        return None;
    }
    Some(match inside(x, y) {
        true if x < 27. => LEFT,
        true if x > 30.5 => RIGHT,
        _ if d > -line => EDGE,
        _ => FACE,
    })
}

/// n×n 的 RGBA 像素。
pub fn rgba(n: u32) -> Vec<u8> {
    const S: u32 = 8;
    let k = 64. / (n * S) as f32;
    // 很小时边线也保持约 1 像素
    let line = (64. / n as f32).clamp(2., 3.);
    let mut out = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            let (mut sum, mut hit) = ([0f32; 3], 0f32);
            for j in 0..S {
                for i in 0..S {
                    let at = |v: u32, d: u32| ((v * S + d) as f32 + 0.5) * k;
                    if let Some(c) = color(at(x, i), at(y, j), line) {
                        sum.iter_mut().zip(c).for_each(|(s, c)| *s += c);
                        hit += 1.;
                    }
                }
            }
            sum.iter().for_each(|s| out.push((s / hit.max(1.)).round() as u8));
            out.push((hit * 255. / (S * S) as f32).round() as u8);
        }
    }
    out
}
