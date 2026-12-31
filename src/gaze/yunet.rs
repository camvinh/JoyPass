//! 只为 YuNet 写的推理：直接读内嵌的 .onnx，只支持它用到的几种运算。不依赖任何库。

use crate::gaze::nn::*;
use std::collections::HashMap;

enum Op {
    Conv { w: Vec<f32>, b: Vec<f32>, out: usize, k: usize, stride: usize, pad: usize, depthwise: bool },
    Relu,
    Sigmoid,
    Pool,
    Double,
    Add,
    /// 只改变排列方式，不改变数值
    Same,
}

struct Node {
    op: Op,
    inputs: Vec<usize>,
    out: usize,
}

pub struct Net {
    nodes: Vec<Node>,
    slots: usize,
    outputs: Vec<(String, usize)>,
}

impl Net {
    pub fn load(onnx: &[u8]) -> Option<Net> {
        let graph = Fields(onnx).find_map(|(f, v)| match v { Val::Bytes(b) if f == 7 => Some(b), _ => None })?;
        let mut init: HashMap<String, (Vec<usize>, Vec<f32>)> = HashMap::new();
        for (f, v) in Fields(graph) {
            let (5, Val::Bytes(t)) = (f, v) else { continue };
            let (mut dims, mut name, mut data, mut raw, mut typ) = (vec![], String::new(), vec![], None, 0usize);
            for (f, v) in Fields(t) {
                match (f, v) {
                    (1, v) => dims.extend(ints(v)),
                    (2, Val::Int(i)) => typ = i as usize,
                    (8, Val::Bytes(b)) => name = text(b),
                    (9, Val::Bytes(b)) => {
                        raw = Some(b.len());
                        data = b.chunks_exact(4).map(|x| f32::from_le_bytes(x.try_into().unwrap())).collect();
                    }
                    _ => {}
                }
            }
            check_tensor(&dims, raw, typ)?;
            if typ == 1 && data.iter().any(|x| !x.is_finite()) {
                return None;
            }
            init.insert(name, (dims, data));
        }
        let mut ids: HashMap<String, usize> = HashMap::from([("input".into(), 0)]);
        let mut nodes = vec![];
        let mut used = std::collections::HashSet::new();
        for (f, v) in Fields(graph) {
            let (1, Val::Bytes(n)) = (f, v) else { continue };
            let (mut ins, mut out, mut kind) = (vec![], String::new(), String::new());
            let mut attr: HashMap<String, Vec<usize>> = HashMap::new();
            for (f, v) in Fields(n) {
                match (f, v) {
                    (1, Val::Bytes(b)) => ins.push(text(b)),
                    (2, Val::Bytes(b)) => out = text(b),
                    (4, Val::Bytes(b)) => kind = text(b),
                    (5, Val::Bytes(b)) => {
                        let (mut name, mut val) = (String::new(), vec![]);
                        for (f, v) in Fields(b) {
                            match (f, v) {
                                (1, Val::Bytes(b)) => name = text(b),
                                (3 | 8, v) => val.extend(ints(v)),
                                _ => {}
                            }
                        }
                        attr.insert(name, val);
                    }
                    _ => {}
                }
            }
            let op = match kind.as_str() {
                "Conv" => {
                    let (dims, w) = init.get(ins.get(1)?)?.clone();
                    let b = init.get(ins.get(2)?)?.1.clone();
                    let one = |k: &str| attr.get(k).and_then(|v| v.first()).copied();
                    if dims.len() < 3 {
                        return None;
                    }
                    let (out_c, k) = (dims[0], dims[2]);
                    let stride = one("strides")?;
                    let pad = one("pads")?;
                    if out_c == 0 || out_c > 4096 || dims[1] == 0 || dims[1] > 4096 || k == 0 || k > 15 || stride == 0 || stride > 8 || pad > 8 {
                        return None;
                    }
                    let depthwise = dims[1] == 1 && one("group")? == out_c;
                    if b.len() != out_c {
                        return None;
                    }
                    // 卷积核数量必须和形状对得上
                    let per = if depthwise { 1 } else { dims[1] };
                    if out_c.checked_mul(per).and_then(|v| v.checked_mul(k)).and_then(|v| v.checked_mul(k)) != Some(w.len()) {
                        return None;
                    }
                    Op::Conv { w, b, out: out_c, k, stride, pad, depthwise }
                }
                "Relu" => Op::Relu,
                "Sigmoid" => Op::Sigmoid,
                "MaxPool" => Op::Pool,
                "Resize" => Op::Double,
                "Add" => Op::Add,
                "Transpose" | "Reshape" => Op::Same,
                _ => return None,
            };
            let inputs: Vec<usize> = ins
                .iter()
                .filter(|i| !init.contains_key(*i) && !i.is_empty())
                .map(|i| ids.get(i).copied())
                .collect::<Option<_>>()?;
            // Add 要两个输入，其余一个
            if inputs.len() != if matches!(op, Op::Add) { 2 } else { 1 } {
                return None;
            }
            used.extend(inputs.iter().copied());
            let id = nodes.len() + 1;
            ids.insert(out, id);
            nodes.push(Node { op, inputs, out: id });
        }
        let outputs = ids.iter().filter(|(_, i)| !used.contains(i)).map(|(n, i)| (n.clone(), *i)).collect();
        let slots = nodes.len() + 1;
        Some(Net { nodes, slots, outputs })
    }

    pub fn run(&self, input: Map) -> HashMap<String, Map> {
        let mut left = vec![0usize; self.slots];
        self.nodes.iter().flat_map(|n| &n.inputs).for_each(|i| left[*i] += 1);
        let mut v: Vec<Map> = vec![Map::default(); self.slots];
        v[0] = input;
        for n in &self.nodes {
            let i = n.inputs[0];
            left[i] -= 1;
            // 最后一次用到时直接拿走，免得复制
            let take = |v: &mut Vec<Map>| if left[i] == 0 { std::mem::take(&mut v[i]) } else { v[i].clone() };
            v[n.out] = match &n.op {
                Op::Conv { w, b, out, k, stride, pad, depthwise } => conv(&v[i], w, b, *out, *k, *stride, (*pad, *pad), *depthwise),
                Op::Relu => {
                    let mut m = take(&mut v);
                    m.d.iter_mut().for_each(|x| *x = x.max(0.0));
                    m
                }
                Op::Sigmoid => {
                    let mut m = take(&mut v);
                    m.d.iter_mut().for_each(|x| *x = 1.0 / (1.0 + (-*x).exp()));
                    m
                }
                Op::Same => take(&mut v),
                Op::Pool => pool(&v[i]),
                Op::Double => double(&v[i]),
                Op::Add => {
                    let mut m = take(&mut v);
                    m.d.iter_mut().zip(&v[n.inputs[1]].d).for_each(|(a, b)| *a += b);
                    left[n.inputs[1]] -= 1;
                    m
                }
            };
        }
        self.outputs.iter().map(|(n, i)| (n.clone(), std::mem::take(&mut v[*i]))).collect()
    }
}

/// 初始张量的维度、类型和字节数必须互相对得上。
fn check_tensor(dims: &[usize], raw: Option<usize>, typ: usize) -> Option<()> {
    if dims.is_empty() || dims.len() > 6 {
        return None;
    }
    let mut n = 1usize;
    for d in dims {
        if *d > 1 << 20 {
            return None;
        }
        n = n.checked_mul(*d)?;
    }
    // 1 = float32，7 = int64（本模型里只用来存 Reshape 的形状）
    let bytes = match typ {
        1 => n.checked_mul(4)?,
        7 => n.checked_mul(8)?,
        _ => return None,
    };
    (raw == Some(bytes)).then_some(())
}

#[derive(Clone, Copy, Debug)]
pub struct Face {
    pub score: f32,
    pub rect: [f32; 4],
    pub points: [(f32, f32); 5],
}

/// 重叠面积 / 较小框面积
fn overlap(a: [f32; 4], b: [f32; 4]) -> f32 {
    let (x0, y0) = (a[0].max(b[0]), a[1].max(b[1]));
    let (x1, y1) = ((a[0] + a[2]).min(b[0] + b[2]), (a[1] + a[3]).min(b[1] + b[3]));
    let inter = (x1 - x0).max(0.0) * (y1 - y0).max(0.0);
    let small = area(a).min(area(b));
    if small <= 0.0 { 0.0 } else { inter / small }
}

fn area(r: [f32; 4]) -> f32 {
    (r[2] * r[3]).max(0.0)
}

/// 两个框是不是同一张脸：重叠面积 / 较小框面积 > 0.5，且面积相差不到 3 倍。
/// 面积差得远的不算：小脸不能删掉后面的大脸。
fn same_face(a: [f32; 4], b: [f32; 4]) -> bool {
    let (x, y) = (area(a), area(b));
    let (lo, hi) = if x < y { (x, y) } else { (y, x) };
    overlap(a, b) > 0.5 && hi < 3.0 * lo
}

/// 从输出里找出所有脸：同一张脸只留分数高的，再按面积从大到小。
pub fn faces(out: &HashMap<String, Map>, min: f32) -> Vec<Face> {
    let mut all = vec![];
    for s in [8usize, 16, 32] {
        let get = |n: &str| out.get(&format!("{n}_{s}"));
        let (Some(cls), Some(obj), Some(bbox), Some(kps)) = (get("cls"), get("obj"), get("bbox"), get("kps")) else { continue };
        let n = cls.h.saturating_mul(cls.w);
        if n == 0 || cls.d.len() < n || obj.d.len() < n || bbox.d.len() < n.saturating_mul(4) || kps.d.len() < n.saturating_mul(10) {
            continue;
        }
        for i in 0..n {
            let score = (cls.d[i].clamp(0.0, 1.0) * obj.d[i].clamp(0.0, 1.0)).sqrt();
            if !score.is_finite() || score < min {
                continue;
            }
            let (col, row, f) = ((i % cls.w) as f32, (i / cls.w) as f32, s as f32);
            let (cx, cy) = ((col + bbox.d[i]) * f, (row + bbox.d[n + i]) * f);
            let (w, h) = (bbox.d[2 * n + i].exp() * f, bbox.d[3 * n + i].exp() * f);
            let points = std::array::from_fn(|p| ((kps.d[2 * p * n + i] + col) * f, (kps.d[(2 * p + 1) * n + i] + row) * f));
            let rect = [cx - w / 2.0, cy - h / 2.0, w, h];
            if !rect.iter().all(|x| x.is_finite()) || !points.iter().all(|p| p.0.is_finite() && p.1.is_finite()) {
                continue;
            }
            all.push(Face { score, rect, points });
        }
    }
    // 分数高的先留
    all.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut keep: Vec<Face> = vec![];
    for f in all {
        if keep.iter().any(|k| same_face(k.rect, f.rect)) {
            continue;
        }
        keep.push(f);
    }
    keep.sort_by(|a, b| area(b.rect).total_cmp(&area(a.rect)));
    keep
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCENE_PNG: &[u8] = include_bytes!("../../tests/gaze/scene.png");
    const YUNET_F32: &[u8] = include_bytes!("../../tests/gaze/yunet.f32");
    const YUNET_ORDER: [&str; 12] = [
        "bbox_16", "bbox_32", "bbox_8", "cls_16", "cls_32", "cls_8", "kps_16", "kps_32", "kps_8", "obj_16", "obj_32", "obj_8",
    ];

    fn map(c: usize, h: usize, w: usize, f: impl Fn(usize, usize, usize) -> f32) -> Map {
        let mut d = vec![0.0; c * h * w];
        for ch in 0..c {
            for y in 0..h {
                for x in 0..w {
                    d[(ch * h + y) * w + x] = f(ch, y, x);
                }
            }
        }
        Map { c, h, w, d }
    }

    /// 同一张脸在几个尺度上的框互相重叠、面积相近，只留分数最高的一个
    #[test]
    fn overlapping_boxes_are_one_face() {
        let mut out = HashMap::new();
        // 8 倍：4×4 格，格子 (1,1) 中心 (12,12)，框 20×20，分数 1
        out.insert("cls_8".into(), map(1, 4, 4, |_, y, x| if (y, x) == (1, 1) { 1.0 } else { 0.0 }));
        out.insert("obj_8".into(), map(1, 4, 4, |_, y, x| if (y, x) == (1, 1) { 1.0 } else { 0.0 }));
        out.insert("bbox_8".into(), map(4, 4, 4, |c, _, _| if c < 2 { 0.5 } else { 0.9162907 }));
        out.insert("kps_8".into(), map(10, 4, 4, |_, _, _| 0.5));
        // 16 倍：2×2 格，格子 (0,0) 中心 (12,12)，框 20×20，分数 0.6
        out.insert("cls_16".into(), map(1, 2, 2, |_, y, x| if (y, x) == (0, 0) { 0.6 } else { 0.0 }));
        out.insert("obj_16".into(), map(1, 2, 2, |_, y, x| if (y, x) == (0, 0) { 0.6 } else { 0.0 }));
        out.insert("bbox_16".into(), map(4, 2, 2, |c, _, _| if c < 2 { 0.75 } else { 0.22314355 }));
        out.insert("kps_16".into(), map(10, 2, 2, |_, _, _| 0.5));
        // 32 倍：1×1 格，中心 (12,12)，框 20×20，分数 0.8
        out.insert("cls_32".into(), map(1, 1, 1, |_, _, _| 0.8));
        out.insert("obj_32".into(), map(1, 1, 1, |_, _, _| 0.8));
        out.insert("bbox_32".into(), map(4, 1, 1, |c, _, _| if c < 2 { 0.375 } else { -0.47000363 }));
        out.insert("kps_32".into(), map(10, 1, 1, |_, _, _| 0.5));

        let f = faces(&out, 0.15);
        assert_eq!(f.len(), 1, "同一张脸只留一个：{f:?}");
        assert!((f[0].score - 1.0).abs() < 1e-6, "留分数最高的：{}", f[0].score);
        assert!((f[0].rect[2] - 20.0).abs() < 1e-3 && (f[0].rect[0] - 2.0).abs() < 1e-3, "{:?}", f[0].rect);
    }

    /// 大框里的高分小脸不能被当成同一张脸删掉；面积相近的重叠框只留一个
    #[test]
    fn small_face_does_not_delete_a_big_one() {
        let mut out = HashMap::new();
        // 8 倍格 (1,1)：中心 (12,12)，框 64×64，分数 0.6（大框）
        out.insert("cls_8".into(), map(1, 4, 4, |_, y, x| if (y, x) == (1, 1) { 0.6 } else { 0.0 }));
        out.insert("obj_8".into(), map(1, 4, 4, |_, y, x| if (y, x) == (1, 1) { 0.6 } else { 0.0 }));
        out.insert("bbox_8".into(), map(4, 4, 4, |c, _, _| if c < 2 { 0.5 } else { 2.0794415 }));
        out.insert("kps_8".into(), map(10, 4, 4, |_, _, _| 0.5));
        // 16 倍格 (0,0)：同一个中心，面积 1/5 的小框，分数 0.9
        out.insert("cls_16".into(), map(1, 2, 2, |_, y, x| if (y, x) == (0, 0) { 0.9 } else { 0.0 }));
        out.insert("obj_16".into(), map(1, 2, 2, |_, y, x| if (y, x) == (0, 0) { 0.9 } else { 0.0 }));
        out.insert("bbox_16".into(), map(4, 2, 2, |c, _, _| if c < 2 { 0.75 } else { 0.5815754 }));
        out.insert("kps_16".into(), map(10, 2, 2, |_, _, _| 0.5));

        let f = faces(&out, 0.15);
        assert_eq!(f.len(), 2, "大框和小框都要留下：{f:?}");
        let ratio = area(f[0].rect) / area(f[1].rect);
        assert!((ratio - 5.0).abs() < 0.2, "面积应相差 5 倍：{ratio}");

        // 面积相近的两个重叠框只留一个
        let mut near = HashMap::new();
        for (scale, w, score) in [(8usize, 20.0f32, 0.6f32), (16, 20.0, 0.9)] {
            near.insert(format!("cls_{scale}"), map(1, if scale == 8 { 4 } else { 2 }, if scale == 8 { 4 } else { 2 }, move |_, y, x| {
                if (y, x) == if scale == 8 { (1, 1) } else { (0, 0) } { score } else { 0.0 }
            }));
            near.insert(format!("obj_{scale}"), map(1, if scale == 8 { 4 } else { 2 }, if scale == 8 { 4 } else { 2 }, move |_, y, x| {
                if (y, x) == if scale == 8 { (1, 1) } else { (0, 0) } { score } else { 0.0 }
            }));
            let center = if scale == 8 { 0.5 } else { 0.75 };
            near.insert(format!("bbox_{scale}"), map(4, if scale == 8 { 4 } else { 2 }, if scale == 8 { 4 } else { 2 }, move |c, _, _| if c < 2 { center } else { w.ln() - (scale as f32).ln() }));
            near.insert(format!("kps_{scale}"), map(10, if scale == 8 { 4 } else { 2 }, if scale == 8 { 4 } else { 2 }, |_, _, _| 0.5));
        }
        let f = faces(&near, 0.15);
        assert_eq!(f.len(), 1, "面积相近的重叠框只留一个：{f:?}");
        assert!((f[0].score - 0.9).abs() < 1e-6, "留分数最高的：{}", f[0].score);
    }

    /// YuNet 在 Frame::small(320) 的输入上与 OpenCV 的输出一致（yunet.f32 的顺序见 YUNET_ORDER）
    #[test]
    fn yunet_matches_opencv() {
        let (w, h, rgb) = crate::gaze::nn::test_util::decode_png(SCENE_PNG);
        let frame = crate::gaze::track::Frame { w, h, rgb: &rgb };
        let (m, _) = frame.small(320);
        let out = Net::load(include_bytes!("../../assets/gaze/yunet.onnx")).expect("模型").run(m);
        let want: Vec<f32> = YUNET_F32.chunks_exact(4).map(|x| f32::from_le_bytes(x.try_into().unwrap())).collect();
        let mut at = 0;
        for name in YUNET_ORDER {
            let map = out.get(name).unwrap_or_else(|| panic!("没有输出 {name}"));
            let n = map.h * map.w;
            assert_eq!(map.c * n, map.d.len());
            let part = &want[at..at + map.d.len()];
            // map.d 是 通道、行、列；yunet.f32 是 numpy 的 C 顺序（行、列、通道）
            for c in 0..map.c {
                for i in 0..n {
                    let (a, b) = (map.d[c * n + i], part[i * map.c + c]);
                    assert!((a - b).abs() < 0.02, "{name}[{c},{i}]：{a} 对 {b}");
                }
            }
            at += map.d.len();
        }
        assert_eq!(at, YUNET_F32.len() / 4, "全部输出都要比到");
    }
}
