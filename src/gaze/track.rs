//! 一帧画面 → 头部位姿：YuNet 找脸，关键点模型定点；找到后按上一帧的位置继续，不必每帧重找。

use crate::gaze::mesh::Mesh;
use crate::gaze::nn::{Map, MAX_FLOATS};
use crate::gaze::pose::{Head, Pose};
use crate::gaze::yunet::{faces, Face, Net};
use std::time::Duration;

const YUNET: &[u8] = include_bytes!("../../assets/gaze/yunet.onnx");
const MESH: &[u8] = include_bytes!("../../assets/gaze/face_landmarks_detector.tflite");
const META: &[u8] = include_bytes!("../../assets/gaze/geometry_pipeline_metadata_landmarks.binarypb");

/// 找脸时宁可多找：是不是脸，由关键点模型确认
const FIND: f32 = 0.15;
/// 跟踪时重找，一次最多试几张。没在跟踪时每帧都要找，只试一张，否则背景里有几个
/// 像脸的东西时，每帧耗时会涨到几倍，被当成“电脑太慢”
const TRIES: usize = 3;
/// 估算的距离（厘米）比这远就不是用电脑的人：用户的脸看不到时，不能改认远处的人。
/// 按竖直视角 63° 估算；常见摄像头视角更小，真实距离比估算的远
const FAR: f64 = 150.0;
/// 跟踪时每隔这么久重新找一次，看有没有更大的脸
const REDO: Duration = Duration::from_secs(2);
/// 脸的面积超过正在跟的这张的这么多倍才换
const BIGGER: f32 = 1.3;
/// 关键点模型的输出点数
const POINTS: usize = 478;

/// 画面：RGB，每像素 3 字节
pub struct Frame<'a> {
    pub w: usize,
    pub h: usize,
    pub rgb: &'a [u8],
}

/// 斜着的正方形区域（像素）
#[derive(Clone, Copy)]
struct Roi {
    cx: f32,
    cy: f32,
    side: f32,
    angle: f32,
}

pub struct Tracker {
    net: Net,
    mesh: Mesh,
    pose: Pose,
    roi: Option<Roi>,
    /// 正在跟的脸的关键点外框占画面的比例
    area: f32,
    /// 上次在全画面里找脸的时刻
    since: Duration,
    /// 上一帧的宽高
    size: (usize, usize),
    /// 重找时从第几个候选开始
    turn: usize,
}

impl Frame<'_> {
    /// 缩放到 `w` 宽（窄的放大）并在下方补黑边，高是 32 的倍数。BGR 0–255。
    pub(crate) fn small(&self, w: usize) -> (Map, f32) {
        let k = self.w as f32 / w as f32;
        let (used, h) = ((self.h as f32 / k) as usize, (self.h as f32 / k / 32.0).ceil() as usize * 32);
        let Some(n) = w.checked_mul(h).and_then(|n| n.checked_mul(3)).filter(|n| *n <= MAX_FLOATS) else {
            return (Map { c: 3, h: 0, w: 0, d: Vec::new() }, k);
        };
        let mut d = vec![0f32; n];
        for y in 0..used {
            let (y0, y1) = ((y as f32 * k) as usize, (((y + 1) as f32 * k) as usize).min(self.h));
            let y1 = y1.max(y0 + 1).min(self.h);
            for x in 0..w {
                let (x0, x1) = ((x as f32 * k) as usize, (((x + 1) as f32 * k) as usize).min(self.w));
                let x1 = x1.max(x0 + 1).min(self.w);
                let mut sum = [0u32; 3];
                for yy in y0..y1 {
                    for p in self.rgb[(yy * self.w + x0) * 3..(yy * self.w + x1) * 3].chunks_exact(3) {
                        (0..3).for_each(|c| sum[c] += p[c] as u32);
                    }
                }
                let n = ((y1 - y0) * (x1 - x0)).max(1) as f32;
                (0..3).for_each(|c| d[(c * h + y) * w + x] = sum[2 - c] as f32 / n);
            }
        }
        (Map { c: 3, h, w, d }, k)
    }

    fn crop(&self, r: Roi) -> Map {
        const N: usize = 256;
        let (s, c) = r.angle.sin_cos();
        let mut d = vec![0f32; 3 * N * N];
        for y in 0..N {
            for x in 0..N {
                let (u, v) = (((x as f32 + 0.5) / N as f32 - 0.5) * r.side, ((y as f32 + 0.5) / N as f32 - 0.5) * r.side);
                let px = (r.cx + c * u - s * v - 0.5).clamp(0.0, (self.w - 1) as f32);
                let py = (r.cy + s * u + c * v - 0.5).clamp(0.0, (self.h - 1) as f32);
                let (x0, y0) = (px as usize, py as usize);
                let (x1, y1) = ((x0 + 1).min(self.w - 1), (y0 + 1).min(self.h - 1));
                let (fx, fy) = (px - x0 as f32, py - y0 as f32);
                for ch in 0..3 {
                    let g = |x: usize, y: usize| self.rgb[(y * self.w + x) * 3 + ch] as f32;
                    let a = g(x0, y0) * (1.0 - fx) + g(x1, y0) * fx;
                    let b = g(x0, y1) * (1.0 - fx) + g(x1, y1) * fx;
                    d[(ch * N + y) * N + x] = (a * (1.0 - fy) + b * fy) / 255.0;
                }
            }
        }
        Map { c: 3, h: N, w: N, d }
    }
}

impl Tracker {
    /// 用内嵌的三个文件建一个。文件坏了返回 None。
    pub fn load() -> Option<Tracker> {
        Tracker::from_bytes(YUNET, MESH, META)
    }

    fn from_bytes(yunet: &[u8], mesh: &[u8], meta: &[u8]) -> Option<Tracker> {
        Some(Tracker {
            net: Net::load(yunet)?,
            mesh: Mesh::load(mesh)?,
            pose: Pose::load(meta)?,
            roi: None,
            area: 0.0,
            since: Duration::ZERO,
            size: (0, 0),
            turn: 0,
        })
    }

    pub fn see(&mut self, f: &Frame, now: Duration) -> Option<Head> {
        if f.w == 0 || f.h == 0 || f.w.checked_mul(f.h).and_then(|n| n.checked_mul(3)) != Some(f.rgb.len()) {
            return None;
        }
        if (f.w, f.h) != self.size {
            self.size = (f.w, f.h);
            self.roi = None;
        }
        if now < self.since {
            self.since = now;
        }
        let redo = self.roi.is_some() && now.saturating_sub(self.since) >= REDO;
        if self.roi.is_none() || redo {
            self.since = now;
            if let Some((head, roi, area)) = self.search(f, redo) {
                self.roi = Some(roi);
                self.area = area;
                return Some(head);
            }
        }
        // 没找到更大的脸（或本来就在跟踪）：接着看上一帧的位置
        let roi = self.roi.take()?;
        let found = self.confirm(f, roi, 1).and_then(|(pts, next)| Some((self.head(f, &pts)?, pts, next)));
        let Some((head, pts, next)) = found else {
            // 跟丢了：下次从最大的开始找
            self.turn = 0;
            return None;
        };
        self.roi = Some(next);
        self.area = outline_area(&pts, f);
        Some(head)
    }

    /// 在全画面里找脸。跟踪时（`redo`）只换更大的脸。从最大的开始，这次没试到的下次接着试。
    fn search(&mut self, f: &Frame, redo: bool) -> Option<(Head, Roi, f32)> {
        let (m, k) = f.small(320);
        let out = self.net.run(m);
        let all = faces(&out, FIND);
        let n = all.len();
        if n == 0 {
            self.turn = 0;
            return None;
        }
        let start = self.turn % n;
        let (mut tried, tries) = (0, if redo { TRIES } else { 1 });
        for i in 0..n {
            if tried == tries {
                break;
            }
            let face = &all[(start + i) % n];
            // 先用检测框面积粗筛；粗筛只看一个大概，真正的比较在 confirm 之后按关键点外框算。
            if redo && face_area(face, k, f) < self.area {
                continue;
            }
            tried += 1;
            let Some((pts, roi)) = self.confirm(f, face_roi(face, k), 2) else { continue };
            let area = outline_area(&pts, f);
            if redo && area <= self.area * BIGGER {
                continue;
            }
            let Some(head) = self.head(f, &pts) else { continue };
            self.turn = 0;
            return Some((head, roi, area));
        }
        self.turn = (start + tried) % n;
        None
    }

    /// 关键点模型跑 `passes` 遍：第一遍原始分数 ≥ −6，最后一遍 ≥ 0 才算确认。
    fn confirm(&self, f: &Frame, roi: Roi, passes: usize) -> Option<(Vec<[f32; 3]>, Roi)> {
        let (mut roi, mut pts) = (roi, Vec::new());
        for left in (0..passes).rev() {
            let (p, score) = self.mesh.run(f.crop(roi));
            if !score.is_finite() || p.len() != POINTS * 3 || p.iter().any(|x| !x.is_finite()) {
                return None;
            }
            if score < if left > 0 { -6.0 } else { 0.0 } {
                return None;
            }
            let (np, next) = place(&p, roi)?;
            (pts, roi) = (np, next);
        }
        Some((pts, roi))
    }

    fn head(&self, f: &Frame, pts: &[[f32; 3]]) -> Option<Head> {
        let (w, h) = (f.w as f64, f.h as f64);
        let unit: Vec<[f64; 3]> = pts.iter().map(|p| [p[0] as f64 / w, p[1] as f64 / h, p[2] as f64 / w]).collect();
        let head = self.pose.solve(&unit, w / h);
        let finite = [head.yaw, head.pitch, head.roll, head.at[0], head.at[1], head.at[2]].iter().all(|x| x.is_finite());
        (finite && near(&head)).then_some(head)
    }
}

/// 检测框 → 关键点模型该看的区域
fn face_roi(face: &Face, k: f32) -> Roi {
    let [x, y, w, h] = face.rect.map(|v| v * k);
    let [(ax, ay), (bx, by), ..] = face.points;
    Roi { cx: x + w / 2.0, cy: y + h / 2.0, side: w.max(h) * 1.5, angle: (by - ay).atan2(bx - ax) }
}

/// 脸占画面的比例（检测框面积 / 画面面积）
fn face_area(face: &Face, k: f32, f: &Frame) -> f32 {
    let w = face.rect[2] as f64 * k as f64;
    let h = face.rect[3] as f64 * k as f64;
    (w * h / (f.w as f64 * f.h as f64)) as f32
}

/// 头在摄像头前面、又不太远吗：at.z 是深度，负的才在摄像头前面。
fn near(head: &Head) -> bool {
    head.at[2] < 0.0 && head.at[2] > -FAR
}

/// 关键点外框的面积占画面比例（找脸和跟踪都用它）。
fn outline_area(pts: &[[f32; 3]], f: &Frame) -> f32 {
    let (mut x0, mut x1) = (f32::MAX, f32::MIN);
    let (mut y0, mut y1) = (f32::MAX, f32::MIN);
    for p in pts {
        x0 = x0.min(p[0]);
        x1 = x1.max(p[0]);
        y0 = y0.min(p[1]);
        y1 = y1.max(p[1]);
    }
    ((x1 - x0).max(0.0) * (y1 - y0).max(0.0) / (f.w as f32 * f.h as f32)) as f32
}

/// 模型坐标 → 画面像素；并算出下一帧该看的区域。
fn place(p: &[f32], r: Roi) -> Option<(Vec<[f32; 3]>, Roi)> {
    let (s, c) = r.angle.sin_cos();
    let pts: Vec<[f32; 3]> = p
        .chunks_exact(3)
        .map(|p| {
            let (u, v) = ((p[0] / 256.0 - 0.5) * r.side, (p[1] / 256.0 - 0.5) * r.side);
            [r.cx + c * u - s * v, r.cy + s * u + c * v, p[2] / 256.0 * r.side]
        })
        .collect();
    if pts.len() < POINTS || !pts.iter().all(|p| p.iter().all(|x| x.is_finite())) {
        return None;
    }
    let range = |i: usize| pts.iter().fold((f32::MAX, f32::MIN), |a, p| (a.0.min(p[i]), a.1.max(p[i])));
    let ((x0, x1), (y0, y1)) = (range(0), range(1));
    // 33、263 是两眼的外眼角
    let (a, b) = (pts[33], pts[263]);
    let next = Roi { cx: (x0 + x1) / 2.0, cy: (y0 + y1) / 2.0, side: (x1 - x0).max(y1 - y0) * 1.5, angle: (b[1] - a[1]).atan2(b[0] - a[0]) };
    [next.cx, next.cy, next.side, next.angle].iter().all(|x| x.is_finite()).then_some((pts, next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gaze::nn::test_util::decode_png;

    const SCENE_PNG: &[u8] = include_bytes!("../../tests/gaze/scene.png");
    const SCENE_JSON: &str = include_str!("../../tests/gaze/scene.json");
    const FACE_PNG: &[u8] = include_bytes!("../../tests/gaze/face.png");
    const SIDE: [&[u8]; 5] = [
        include_bytes!("../../tests/gaze/side_-20.png"),
        include_bytes!("../../tests/gaze/side_-10.png"),
        include_bytes!("../../tests/gaze/side_0.png"),
        include_bytes!("../../tests/gaze/side_10.png"),
        include_bytes!("../../tests/gaze/side_20.png"),
    ];
    const TILT: [&[u8]; 2] = [include_bytes!("../../tests/gaze/tilt_-25.png"), include_bytes!("../../tests/gaze/tilt_25.png")];
    const FALSE_FACE: &[u8] = include_bytes!("../../tests/gaze/false_face.png");

    /// 整张 scene.png 交给 see()，三个角度与 MediaPipe 的差都小于 3.5°
    #[test]
    fn whole_scene_matches_mediapipe() {
        let (w, h, rgb) = decode_png(SCENE_PNG);
        assert_eq!((w, h), (1280, 720));
        let mut t = Tracker::load().expect("模型");
        let head = t.see(&Frame { w, h, rgb: &rgb }, Duration::from_secs(1)).expect("应认出场景里的脸");
        let want: serde_json::Value = serde_json::from_str(SCENE_JSON).expect("scene.json");
        for (name, got) in [("yaw", head.yaw), ("pitch", head.pitch), ("roll", head.roll)] {
            let wv = want[name].as_f64().expect("数字");
            assert!((got - wv).abs() < 3.5, "{name}：{got:.2} 与 MediaPipe 的 {wv:.2} 相差超过 3.5 度");
        }
    }

    /// 三个文件各截到一半、各取空，load 返回 None 或 Some 都不 panic
    #[test]
    fn broken_files_do_not_panic() {
        for cut in [0, YUNET.len() / 2] {
            let _ = Net::load(&YUNET[..cut]);
        }
        for cut in [0, MESH.len() / 2] {
            let _ = Mesh::load(&MESH[..cut]);
        }
        for cut in [0, META.len() / 2] {
            let _ = Pose::load(&META[..cut]);
        }
        let _ = Tracker::from_bytes(&YUNET[..YUNET.len() / 2], MESH, META);
        let _ = Tracker::from_bytes(YUNET, &MESH[..MESH.len() / 2], META);
        let _ = Tracker::from_bytes(YUNET, MESH, &META[..META.len() / 2]);
        let _ = Tracker::from_bytes(&[], &[], &[]);
    }

    /// 全 0 的画面没有脸；特别小、特别窄、竖着的画面也不能崩
    #[test]
    fn black_and_tiny_frames_are_nobody() {
        let mut t = Tracker::load().expect("模型");
        for (w, h) in [(640, 480), (1, 1), (160, 120), (333, 777)] {
            let rgb = vec![0u8; w * h * 3];
            assert!(t.see(&Frame { w, h, rgb: &rgb }, Duration::from_secs(1)).is_none(), "{w}×{h}");
        }
    }

    fn scale_nearest(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
        let mut out = vec![0u8; dw * dh * 3];
        for y in 0..dh {
            let sy = (y * sh / dh).min(sh - 1);
            for x in 0..dw {
                let sx = (x * sw / dw).min(sw - 1);
                out[(y * dw + x) * 3..][..3].copy_from_slice(&src[(sy * sw + sx) * 3..][..3]);
            }
        }
        out
    }

    fn paste(dst: &mut [u8], dw: usize, dh: usize, src: &[u8], sw: usize, sh: usize, cx: usize, cy: usize) {
        let (x0, y0) = (cx as isize - sw as isize / 2, cy as isize - sh as isize / 2);
        for y in 0..sh {
            let dy = y0 + y as isize;
            if dy < 0 || dy >= dh as isize {
                continue;
            }
            for x in 0..sw {
                let dx = x0 + x as isize;
                if dx < 0 || dx >= dw as isize {
                    continue;
                }
                let d = ((dy as usize) * dw + dx as usize) * 3;
                dst[d..][..3].copy_from_slice(&src[(y * sw + x) * 3..][..3]);
            }
        }
    }

    /// 640×480：左边一张宽 80 的脸，2 秒后右边加入宽 160 的脸，应换过去
    #[test]
    fn switches_to_a_bigger_face() {
        let (fw, fh, face) = decode_png(FACE_PNG);
        assert_eq!((fw, fh), (256, 256));
        let mut small_only = vec![170u8; 640 * 480 * 3];
        let small = scale_nearest(&face, fw, fh, 146, 146);
        paste(&mut small_only, 640, 480, &small, 146, 146, 200, 250);
        let mut both = small_only.clone();
        let big = scale_nearest(&face, fw, fh, 289, 289);
        paste(&mut both, 640, 480, &big, 289, 289, 440, 250);
        let mut t = Tracker::load().expect("模型");
        let f_small = Frame { w: 640, h: 480, rgb: &small_only };
        let f_both = Frame { w: 640, h: 480, rgb: &both };
        // 跟着左边的小脸 2 秒
        for ms in [0u64, 500, 1000, 1500] {
            let h = t.see(&f_small, Duration::from_millis(ms)).expect("小脸");
            assert!(h.at[0] < 0.0, "小脸在左边，at[0] 应小于 0：{}", h.at[0]);
        }
        // 2 秒到了，加入大脸：下一次 see 应换到右边
        let h = t.see(&f_both, Duration::from_millis(2000)).expect("大脸");
        assert!(h.at[0] > 0.0, "大脸在右边，at[0] 应大于 0：{}", h.at[0]);
        // 时间倒退也不崩
        let h = t.see(&f_both, Duration::from_millis(1000)).expect("大脸");
        assert!(h.at[0] > 0.0, "{}", h.at[0]);
    }

    /// 尺寸为 0 或 rgb 长度不对的画面直接返回 None
    #[test]
    fn wrong_sized_frames_are_not_faces() {
        let mut t = Tracker::load().expect("模型");
        for (w, h, n) in [(0usize, 10usize, 0usize), (10, 0, 0), (2, 2, 5), (3, 3, 30)] {
            let rgb = vec![0u8; n];
            assert!(t.see(&Frame { w, h, rgb: &rgb }, Duration::ZERO).is_none(), "{w}×{h} 长度 {n}");
        }
    }

    /// 三个文件各挑 200 个固定位置改成 0xFF：载入成功的再对小图跑一次 see，都不能崩
    #[test]
    fn bad_model_bytes_do_not_panic() {
        // 调试版解析模型很慢，分几个线程并行跑；线程里 panic 会让整个测试失败
        let n = std::thread::available_parallelism().map_or(1, |x| x.get()).min(8);
        std::thread::scope(|sc| {
            for k in 0..n {
                sc.spawn(move || {
                    // 每次 see 的 small(320) 在调试版很贵；坏模型要试的是推理本身，用同一张小输入直接跑。
                    let probe = Map { c: 3, h: 32, w: 32, d: vec![0f32; 3 * 32 * 32] };
                    let crop = Map { c: 3, h: 16, w: 16, d: vec![0f32; 3 * 16 * 16] };
                    let pts = vec![[0.5f64, 0.5, 0.0]; 478];
                    for which in 0..3 {
                        // 好的那两个模型每个线程只读一次，免得每个位置重新解析
                        let mut t = Tracker::load().expect("模型");
                        let base: &[u8] = [YUNET, MESH, META][which];
                        for i in (k..200).step_by(n) {
                            let at = i * (base.len() - 1) / 199;
                            let mut bad = base.to_vec();
                            bad[at] = 0xFF;
                            let ok = match which {
                                0 => Net::load(&bad).map(|x| t.net = x).is_some(),
                                1 => Mesh::load(&bad).map(|x| t.mesh = x).is_some(),
                                _ => Pose::load(&bad).map(|x| t.pose = x).is_some(),
                            };
                            if ok {
                                match which {
                                    0 => {
                                        let _ = t.net.run(probe.clone());
                                    }
                                    1 => {
                                        let _ = t.mesh.run(crop.clone());
                                    }
                                    _ => {
                                        let _ = t.pose.solve(&pts, 4.0 / 3.0);
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });
    }

    fn face_frame(w: usize, h: usize, size: usize, cx: usize, cy: usize) -> Vec<u8> {
        let (fw, fh, face) = decode_png(FACE_PNG);
        let mut img = vec![170u8; w * h * 3];
        let f = scale_nearest(&face, fw, fh, size, size);
        paste(&mut img, w, h, &f, size, size, cx, cy);
        img
    }

    /// 五张 side 图：摄像头原地转，正看摄像头的 facing().0 都应接近 0
    #[test]
    fn looking_at_the_camera_from_anywhere_is_near_zero() {
        let mut all = vec![];
        let mut t = Tracker::load().expect("模型");
        for (i, bytes) in SIDE.iter().enumerate() {
            let (w, h, rgb) = decode_png(bytes);
            t.roi = None;
            let head = t.see(&Frame { w, h, rgb: &rgb }, Duration::from_secs(1)).expect("side 图应找到脸");
            let facing = head.facing().0;
            let bearing = head.at[0].atan2(-head.at[2]).to_degrees();
            println!("side{i}: facing={facing:.3} yaw={:.3} bearing={bearing:.3}", head.yaw);
            assert!(facing.abs() < 6.0, "{i}: {facing}");
            all.push(facing);
        }
        let max = all.iter().cloned().fold(f32::MIN, f32::max);
        let min = all.iter().cloned().fold(f32::MAX, f32::min);
        assert!(max - min < 7.0, "{max} - {min} = {}", max - min);
    }

    /// 同一张脸从大变小，面积要跟着变；旁边出现 1.6 倍面积的脸，2 秒内换过去
    #[test]
    fn area_follows_the_face() {
        let mut t = Tracker::load().expect("模型");
        let big_frame = face_frame(640, 480, 400, 210, 240);
        t.see(&Frame { w: 640, h: 480, rgb: &big_frame }, Duration::from_millis(0)).expect("大脸");
        let big = t.area;
        for (ms, size) in [(500u64, 320usize), (1000, 256)] {
            let f = face_frame(640, 480, size, 210, 240);
            t.see(&Frame { w: 640, h: 480, rgb: &f }, Duration::from_millis(ms)).expect("变小");
        }
        let small = t.area;
        assert!(small < big * 0.6, "面积应跟着脸变小：{big} -> {small}");
        let mut both = face_frame(640, 480, 256, 210, 240);
        let extra = scale_nearest(&decode_png(FACE_PNG).2, 256, 256, 370, 370);
        paste(&mut both, 640, 480, &extra, 370, 370, 500, 240);
        let mut switched = None;
        for ms in (2000..=4000).step_by(250) {
            let h = t.see(&Frame { w: 640, h: 480, rgb: &both }, Duration::from_millis(ms)).expect("脸");
            if t.area > small * 1.3 {
                switched = Some((ms, h.at[0]));
                break;
            }
        }
        let (ms, x) = switched.expect("2 秒内应换到更大的脸");
        assert!(x > 0.0, "新脸在右边：{x}");
        assert!(ms <= 4000, "应在 2 秒内换过去：{ms}");
    }

    /// 两张面积只差 1.15 倍的脸，跟 6 秒也不应换
    #[test]
    fn similar_faces_do_not_flip() {
        let one = face_frame(640, 480, 160, 200, 240);
        let mut both = one.clone();
        let other = scale_nearest(&decode_png(FACE_PNG).2, 256, 256, 172, 172);
        paste(&mut both, 640, 480, &other, 172, 172, 440, 240);
        let mut t = Tracker::load().expect("模型");
        t.see(&Frame { w: 640, h: 480, rgb: &one }, Duration::from_secs(0)).expect("小脸");
        let small = t.area;
        let mut v = Tracker::load().expect("模型");
        v.see(&Frame { w: 640, h: 480, rgb: &both }, Duration::from_secs(0)).expect("小脸");
        let ratio = v.area / small;
        assert!(ratio > 1.1 && ratio < 1.2, "面积应差 1.15 倍：{ratio}");
        for ms in [2000u64, 4000, 6000] {
            let h = t.see(&Frame { w: 640, h: 480, rgb: &both }, Duration::from_millis(ms)).expect("脸");
            assert!(h.at[0] < 0.0, "{ms}ms 不应换：{}", h.at[0]);
        }
    }

    #[test]
    fn crop_follows_a_tilted_head() {
        // 两眼连线歪 0.4 弧度：检测框和关键点都要算出同样的角度
        let (dy, dx) = 0.4f32.sin_cos();
        let mut points = [(50.0, 50.0); 5];
        points[1] = (50.0 + 30.0 * dx, 50.0 + 30.0 * dy);
        let face = Face { score: 1.0, rect: [30.0, 30.0, 60.0, 60.0], points };
        assert!((face_roi(&face, 2.0).angle - 0.4).abs() < 1e-4);
        let mut p = vec![128.0f32; POINTS * 3];
        (p[33 * 3], p[263 * 3]) = (90.0, 166.0);
        let (_, next) = place(&p, Roi { cx: 300.0, cy: 200.0, side: 100.0, angle: 0.4 }).unwrap();
        assert!((next.angle - 0.4).abs() < 1e-4);
    }

    /// YuNet 给 >=0.15 分但不是脸的图案，see 应返回 None
    #[test]
    fn false_faces_are_rejected() {
        let (w, h, rgb) = decode_png(FALSE_FACE);
        assert_eq!((w, h), (640, 480));
        let (m, _) = Frame { w, h, rgb: &rgb }.small(320);
        let out = Net::load(YUNET).expect("模型").run(m);
        let hit = faces(&out, 0.15);
        assert!(hit.iter().any(|x| x.score >= 0.15), "图案应先被 YuNet 当候选：{:?}", hit.iter().map(|x| x.score).collect::<Vec<_>>());
        let mut t = Tracker::load().expect("模型");
        assert!(t.see(&Frame { w, h, rgb: &rgb }, Duration::from_secs(1)).is_none(), "不是脸不能确认");
    }

    /// 有脸 → 空白 3 帧 → 另一侧出现脸，2 帧内找到
    #[test]
    fn lost_face_is_found_again() {
        let left = face_frame(640, 480, 146, 200, 250);
        let right = face_frame(640, 480, 146, 440, 250);
        let blank = vec![170u8; 640 * 480 * 3];
        let mut t = Tracker::load().expect("模型");
        let h = t.see(&Frame { w: 640, h: 480, rgb: &left }, Duration::from_millis(0)).expect("左脸");
        assert!(h.at[0] < 0.0);
        for ms in [100u64, 200, 300] {
            assert!(t.see(&Frame { w: 640, h: 480, rgb: &blank }, Duration::from_millis(ms)).is_none(), "{ms}");
        }
        let mut got = None;
        for ms in [400u64, 500] {
            if let Some(h) = t.see(&Frame { w: 640, h: 480, rgb: &right }, Duration::from_millis(ms)) {
                got = Some(h);
                break;
            }
        }
        let h = got.expect("2 帧内应重新找到");
        assert!(h.at[0] > 0.0, "应在新的一侧：{}", h.at[0]);
    }

    /// 1280×720 换成 640×360，同一相对位置，换后第一帧就找到
    #[test]
    fn size_change_starts_over() {
        let (w, h, rgb) = decode_png(SCENE_PNG);
        let small = scale_nearest(&rgb, w, h, 640, 360);
        let mut t = Tracker::load().expect("模型");
        t.see(&Frame { w, h, rgb: &rgb }, Duration::from_secs(1)).expect("大画面");
        let got = t.see(&Frame { w: 640, h: 360, rgb: &small }, Duration::from_secs(2));
        assert!(got.is_some(), "换尺寸后第一帧就应找到");
    }

    /// 缩到 280×158 的 scene 仍能找到，角度差 <6°
    #[test]
    fn narrow_frames_work() {
        let (w, h, rgb) = decode_png(SCENE_PNG);
        let small = scale_nearest(&rgb, w, h, 280, 158);
        let mut t = Tracker::load().expect("模型");
        let head = t.see(&Frame { w: 280, h: 158, rgb: &small }, Duration::from_secs(1)).expect("窄画面应找到");
        let want: serde_json::Value = serde_json::from_str(SCENE_JSON).expect("scene.json");
        for (name, got) in [("yaw", head.yaw), ("pitch", head.pitch), ("roll", head.roll)] {
            let wv = want[name].as_f64().expect("数字");
            assert!((got - wv).abs() < 6.0, "{name}：{got:.2} 与 {wv:.2} 相差超过 6 度");
        }
    }

    /// 脸旋转 ±25°：找到就要求 roll 误差 <4°
    #[test]
    fn tilted_head() {
        let want = [-25.0f64, 25.0];
        for (i, bytes) in TILT.iter().enumerate() {
            let (w, h, rgb) = decode_png(bytes);
            let mut t = Tracker::load().expect("模型");
            if let Some(head) = t.see(&Frame { w, h, rgb: &rgb }, Duration::from_secs(1)) {
                println!("tilt {}: roll={:.2}", want[i], head.roll);
                assert!((head.roll - want[i]).abs() < 4.0, "tilt {}: roll {:.2}", want[i], head.roll);
            } else {
                println!("tilt {}: 没找到", want[i]);
            }
        }
    }

    /// 时间倒退不崩：now < since 时把 since 设为 now
    #[test]
    fn clock_going_back_is_fine() {
        let (w, h, rgb) = decode_png(SCENE_PNG);
        let mut t = Tracker::load().expect("模型");
        t.see(&Frame { w, h, rgb: &rgb }, Duration::from_secs(5)).expect("先找到");
        t.see(&Frame { w, h, rgb: &rgb }, Duration::from_secs(1)).expect("倒退也能看");
        assert_eq!(t.since, Duration::from_secs(1), "since 应设为 now");
    }

    /// 头在摄像头后面（at.z >= 0）时不算看到人
    #[test]
    fn behind_the_camera_is_nobody() {
        let at = |z: f64| Head { yaw: 0.0, pitch: 0.0, roll: 0.0, at: [0.0, 0.0, z] };
        assert!(!near(&at(0.0)));
        assert!(!near(&at(1.0)));
        assert!(near(&at(-1.0)) && near(&at(-149.0)) && !near(&at(-151.0)));
    }

    /// 各种宽高的画面里，脸偏在一侧：方位要和它在画面里的位置对得上
    #[test]
    fn bearing_matches_the_place_in_any_shape() {
        for (w, h) in [(1280usize, 720usize), (640, 480), (480, 640)] {
            for side in [-1.0f64, 1.0] {
                let cx = (w as f64 * (0.5 + 0.22 * side)) as usize;
                let img = face_frame(w, h, 200, cx, h / 2);
                let mut t = Tracker::load().expect("模型");
                let head = t.see(&Frame { w, h, rgb: &img }, Duration::from_secs(1)).expect("脸");
                let got = head.at[0].atan2(-head.at[2]).to_degrees();
                // 竖直视角 63° → 每像素对应的正切值
                let want = ((cx as f64 - w as f64 / 2.0) * 2.0 * 0.612_800_788 / h as f64).atan().to_degrees();
                assert!((got - want).abs() < 2.5, "{w}×{h} {side}：方位 {got:.1}，应为 {want:.1}");
            }
        }
    }

    /// 画面里有更大的假脸：轮着试，很快要认到真的
    #[test]
    fn a_real_face_behind_a_false_one_is_found() {
        let (w, h, only_fake) = decode_png(FALSE_FACE);
        // 右边加宽一块放真脸，假脸的大小不变（找脸时按宽度缩小，所以两张一起放大）
        let mut img = vec![170u8; 1280 * 960 * 3];
        let fake = scale_nearest(&only_fake, w, h, 1280, 960);
        paste(&mut img, 1280, 960, &fake, 1280, 960, 640, 480);
        let real = scale_nearest(&decode_png(FACE_PNG).2, 256, 256, 230, 230);
        paste(&mut img, 1280, 960, &real, 230, 230, 150, 150);
        let f = Frame { w: 1280, h: 960, rgb: &img };
        let mut t = Tracker::load().expect("模型");
        let (m, k) = f.small(320);
        let all = faces(&t.net.run(m), FIND);
        for x in &all {
            println!("候选 {:.2} {:?}", x.score, x.rect.map(|v| (v * k) as i32));
        }
        let at = all.iter().position(|x| x.rect[0] * k < 265.0 && x.rect[1] * k < 265.0).expect("真脸也是候选");
        assert!(at > 0, "假脸要排在前面，这个测试才有意义");
        // 每帧只试一个：第 at + 1 帧认到
        for i in 0..at {
            assert!(t.see(&f, Duration::from_millis(200 * i as u64)).is_none(), "第 {i} 帧");
            assert_eq!(t.turn, (i + 1) % all.len(), "一帧只能试一个");
        }
        assert!(t.see(&f, Duration::from_millis(200 * at as u64)).is_some());
        assert_eq!(t.turn, 0, "认到以后，下次从最大的开始");
    }

    /// 用户的脸看不到时，远处的人不能顶替；近处的才算
    #[test]
    fn someone_far_away_is_not_the_user() {
        let mut t = Tracker::load().expect("模型");
        // 竖着的画面：同样大小的脸，估算的距离更远
        let near = face_frame(480, 640, 200, 240, 320);
        let near = Frame { w: 480, h: 640, rgb: &near };
        let cm = -t.see(&near, Duration::ZERO).expect("近处").at[2];
        // 同一张脸缩小：估算的距离按比例变远
        let away = cm * 200.0 / 85.0;
        println!("近处 {cm:.0} 厘米，远处约 {away:.0} 厘米");
        assert!(away > FAR * 1.1 && cm < FAR);
        let far = face_frame(480, 640, 85, 240, 320);
        let far = Frame { w: 480, h: 640, rgb: &far };
        let (m, k) = far.small(320);
        let all = faces(&t.net.run(m), FIND);
        let face = all.first().expect("远处的脸要先被找到，这个测试才有意义");
        assert!(t.confirm(&far, face_roi(face, k), 2).is_some(), "关键点模型也认它是脸");
        for i in 1..6 {
            assert!(t.see(&far, Duration::from_millis(200 * i)).is_none());
        }
        assert!(t.see(&near, Duration::from_secs(2)).is_some(), "用户回来马上认到");
    }

    /// 正式版下 1280×720 的耗时（毫秒）：cargo test --release --lib gaze:: -- --ignored --nocapture
    #[test]
    #[ignore]
    fn timings_1280_720() {
        use std::time::Instant;
        let (w, h, rgb) = decode_png(SCENE_PNG);
        let blank = vec![170u8; w * h * 3];
        let mut t = Tracker::load().expect("模型");
        let t0 = Instant::now();
        let r = t.see(&Frame { w, h, rgb: &blank }, Duration::from_secs(0));
        println!("没有脸: {:.3} ms (found={})", t0.elapsed().as_secs_f64() * 1000.0, r.is_some());
        let mut t = Tracker::load().expect("模型");
        let t0 = Instant::now();
        let r = t.see(&Frame { w, h, rgb: &rgb }, Duration::from_secs(1));
        println!("首次找到: {:.3} ms (found={})", t0.elapsed().as_secs_f64() * 1000.0, r.is_some());
        let t0 = Instant::now();
        let r = t.see(&Frame { w, h, rgb: &rgb }, Duration::from_millis(1200));
        println!("跟踪中: {:.3} ms (found={})", t0.elapsed().as_secs_f64() * 1000.0, r.is_some());
        let t0 = Instant::now();
        let r = t.see(&Frame { w, h, rgb: &rgb }, Duration::from_secs(3));
        println!("重找: {:.3} ms (found={})", t0.elapsed().as_secs_f64() * 1000.0, r.is_some());
    }
}
