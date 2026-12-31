//! MediaPipe 的面部关键点模型：256×256 的脸 → 478 个点。直接读 .tflite，只支持它用到的运算。

use crate::gaze::nn::{conv, pool, Map, MAX_FLOATS};

/// tflite 是 flatbuffer：表里按编号查字段。
#[derive(Clone, Copy)]
struct Tab<'a>(&'a [u8], usize);

impl<'a> Tab<'a> {
    fn u32(b: &[u8], o: usize) -> Option<usize> {
        Some(u32::from_le_bytes(b.get(o..o.checked_add(4)?)?.try_into().ok()?) as usize)
    }
    fn at(b: &'a [u8], o: usize) -> Option<Self> {
        Some(Tab(b, o.checked_add(Self::u32(b, o)?)?))
    }
    fn field(self, i: usize) -> Option<usize> {
        let v = self.1.checked_add_signed(-(Self::u32(self.0, self.1)? as u32 as i32 as isize))?;
        let u16 = |o: usize| Some(u16::from_le_bytes(self.0.get(o..o.checked_add(2)?)?.try_into().ok()?) as usize);
        if 4usize.checked_add(2usize.checked_mul(i)?)? >= u16(v)? {
            return None;
        }
        let o = v.checked_add(4)?.checked_add(2usize.checked_mul(i)?)?;
        u16(o).filter(|x| *x > 0).and_then(|x| self.1.checked_add(x))
    }
    fn byte(self, i: usize) -> usize {
        self.field(i).and_then(|o| self.0.get(o)).map_or(0, |b| *b as usize)
    }
    fn int(self, i: usize) -> usize {
        self.field(i).and_then(|o| Self::u32(self.0, o)).unwrap_or(0)
    }
    fn sub(self, i: usize) -> Option<Tab<'a>> {
        Tab::at(self.0, self.field(i)?)
    }
    fn vec(self, i: usize) -> (usize, usize) {
        let get = || {
            let o = self.field(i)?;
            let s = o.checked_add(Self::u32(self.0, o)?)?;
            Some((s.checked_add(4)?, Self::u32(self.0, s)?))
        };
        get().unwrap_or((0, 0))
    }
    fn ints(self, i: usize) -> Vec<usize> {
        let (s, n) = self.vec(i);
        let max = self.0.len().saturating_sub(s) / 4;
        (0..n.min(max)).filter_map(|k| Self::u32(self.0, s + 4 * k)).collect()
    }
    fn tabs(self, i: usize) -> Vec<Tab<'a>> {
        let (s, n) = self.vec(i);
        let max = self.0.len().saturating_sub(s) / 4;
        (0..n.min(max)).filter_map(|k| k.checked_mul(4).and_then(|d| s.checked_add(d)).and_then(|o| Tab::at(self.0, o))).collect()
    }
    fn bytes(self, i: usize) -> &'a [u8] {
        let (s, n) = self.vec(i);
        let Some(e) = s.checked_add(n) else { return &[] };
        self.0.get(s..e).unwrap_or(&[])
    }
}

fn half(b: [u8; 2]) -> f32 {
    let v = u16::from_le_bytes(b) as u32;
    let (s, e, m) = (v >> 15, v >> 10 & 31, v & 1023);
    let x = match e {
        0 => m as f32 * 2f32.powi(-24),
        31 => f32::NAN,
        _ => (1.0 + m as f32 / 1024.0) * 2f32.powi(e as i32 - 15),
    };
    if s == 1 { -x } else { x }
}

enum Op {
    Conv { w: Vec<f32>, b: Vec<f32>, out: usize, k: usize, stride: usize, same: bool, depthwise: bool },
    Prelu(Vec<f32>),
    Add,
    Pool,
    /// 通道数补零到这么多
    Pad(usize),
    Sigmoid,
    Same,
}

struct Node {
    op: Op,
    inputs: Vec<usize>,
    out: usize,
}

pub struct Mesh {
    nodes: Vec<Node>,
    uses: Vec<usize>,
    input: usize,
    outputs: Vec<usize>,
}

impl Mesh {
    pub fn load(file: &[u8]) -> Option<Mesh> {
        let model = Tab::at(file, 0)?;
        let codes: Vec<usize> = model.tabs(1).iter().map(|c| c.byte(0).max(c.int(3))).collect();
        let buffers = model.tabs(4);
        let graph = *model.tabs(2).first()?;
        let tensors = graph.tabs(0);
        let raw = |i: usize| buffers.get(tensors.get(i)?.int(2)).map(|b| b.bytes(0));
        // DEQUANTIZE 只是把 16 位小数的权重展开，读取时直接做掉
        let mut from = std::collections::HashMap::new();
        let mut nodes = vec![];
        let floats = |i: usize, from: &std::collections::HashMap<usize, usize>| -> Option<Vec<f32>> {
            let src = from.get(&i).copied().unwrap_or(i);
            let b = raw(src)?;
            match tensors.get(src)?.byte(1) {
                1 => Some(b.chunks_exact(2).map(|x| half([x[0], x[1]])).collect()),
                0 => Some(b.chunks_exact(4).map(|x| f32::from_le_bytes(x.try_into().unwrap())).collect()),
                _ => None,
            }
        };
        for o in graph.tabs(3) {
            let (ins, out) = (o.ints(1), *o.ints(2).first()?);
            if ins.is_empty() || out >= tensors.len() {
                return None;
            }
            let opt = |i: usize| o.sub(4).map_or(0, |t| t.int(i));
            let same = o.sub(4).map_or(0, |t| t.byte(0)) == 0;
            let shape = |i: usize| -> Option<Vec<usize>> { tensors.get(*ins.get(i)?)?.ints(0).into() };
            let code = *codes.get(o.int(0))?;
            let (op, n) = match code {
                6 => {
                    if ins[0] >= tensors.len() {
                        return None;
                    }
                    from.insert(out, ins[0]);
                    continue;
                }
                3 | 4 => {
                    let s = shape(1)?;
                    let (w, b) = (floats(*ins.get(1)?, &from)?, floats(*ins.get(2)?, &from)?);
                    let (k, a, z) = (*s.get(1)?, *s.get(0)?, *s.get(3)?);
                    let stride = opt(1);
                    if k == 0 || k > 15 || stride == 0 || stride > 8 || a == 0 || a > 4096 || z == 0 || z > 4096 {
                        return None;
                    }
                    let depthwise = code == 4;
                    let out_c = if depthwise { z } else { a };
                    if b.len() != out_c || a.checked_mul(k)?.checked_mul(k)?.checked_mul(z)? != w.len() {
                        return None;
                    }
                    // 原排列：输出、行、列、输入（逐通道卷积是 1、行、列、通道）→ 输出、输入、行、列
                    let mut t = Vec::with_capacity(w.len());
                    for i in 0..a {
                        for c in 0..z {
                            t.extend((0..k * k).map(|p| w[(i * k * k + p) * z + c]));
                        }
                    }
                    (Op::Conv { w: t, b, out: out_c, k, stride, same, depthwise }, 1)
                }
                54 => {
                    let a = floats(*ins.get(1)?, &from)?;
                    if a.is_empty() {
                        return None;
                    }
                    (Op::Prelu(a), 1)
                }
                0 => (Op::Add, 2),
                17 => (Op::Pool, 1),
                34 => {
                    let c = *tensors.get(out)?.ints(0).last()?;
                    if c == 0 || c > 4096 {
                        return None;
                    }
                    (Op::Pad(c), 1)
                }
                14 => (Op::Sigmoid, 1),
                22 => (Op::Same, 1),
                _ => return None,
            };
            if ins.len() < n || ins[..n].iter().any(|i| *i >= tensors.len()) {
                return None;
            }
            nodes.push(Node { op, inputs: ins[..n].to_vec(), out });
        }
        let mut uses = vec![0; tensors.len()];
        nodes.iter().flat_map(|n| &n.inputs).for_each(|i| uses[*i] += 1);
        let input = *graph.ints(1).first()?;
        let outputs = graph.ints(2);
        if input >= tensors.len() || outputs.iter().any(|o| *o >= tensors.len()) {
            return None;
        }
        Some(Mesh { nodes, uses, input, outputs })
    }

    /// 返回 (478 个点的 x、y、z（256 尺度）, 是脸的原始分数，0 相当于一半把握)。
    pub fn run(&self, input: Map) -> (Vec<f32>, f32) {
        let mut left = self.uses.clone();
        let mut v: Vec<Map> = vec![Map::default(); left.len()];
        v[self.input] = input;
        for n in &self.nodes {
            let i = n.inputs[0];
            left[i] -= 1;
            let take = |v: &mut Vec<Map>| if left[i] == 0 { std::mem::take(&mut v[i]) } else { v[i].clone() };
            v[n.out] = match &n.op {
                Op::Conv { w, b, out, k, stride, same, depthwise } => {
                    let m = &v[i];
                    // SAME：总共补多少由尺寸决定，奇数时多的一格在后面
                    let total = if *same && m.w > 0 { ((m.w.div_ceil(*stride) - 1) * stride + k).saturating_sub(m.w) } else { 0 };
                    conv(m, w, b, *out, *k, *stride, (total / 2, total - total / 2), *depthwise)
                }
                Op::Prelu(a) => {
                    let mut m = take(&mut v);
                    let each = m.h * m.w;
                    if each > 0 {
                        for (r, a) in m.d.chunks_exact_mut(each).zip(a) {
                            r.iter_mut().for_each(|x| *x = x.max(0.0) + a * x.min(0.0));
                        }
                    }
                    m
                }
                Op::Add => {
                    let mut m = take(&mut v);
                    m.d.iter_mut().zip(&v[n.inputs[1]].d).for_each(|(a, b)| *a += b);
                    left[n.inputs[1]] -= 1;
                    m
                }
                Op::Pool => pool(&v[i]),
                Op::Pad(c) => {
                    let mut m = take(&mut v);
                    let Some(len) = c.checked_mul(m.h).and_then(|x| x.checked_mul(m.w)).filter(|x| *x <= MAX_FLOATS) else {
                        return (Vec::new(), 0.0);
                    };
                    m.c = *c;
                    m.d.resize(len, 0.0);
                    m
                }
                Op::Sigmoid => {
                    let mut m = take(&mut v);
                    m.d.iter_mut().for_each(|x| *x = 1.0 / (1.0 + (-*x).exp()));
                    m
                }
                Op::Same => take(&mut v),
            };
        }
        let mut pts = vec![];
        let mut score = 0.0;
        for (k, o) in self.outputs.iter().enumerate() {
            match k {
                0 => pts = std::mem::take(&mut v[*o].d),
                1 => score = v[*o].d.first().copied().unwrap_or(0.0),
                _ => {}
            }
        }
        (pts, score)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gaze::nn::test_util::decode_png;

    const TFLITE: &[u8] = include_bytes!("../../assets/gaze/face_landmarks_detector.tflite");
    const FACE_PNG: &[u8] = include_bytes!("../../tests/gaze/face.png");
    const MESH_F32: &[u8] = include_bytes!("../../tests/gaze/mesh.f32");

    /// 自己写的关键点推理与 OpenCV 对同一张图的结果一致
    #[test]
    fn mesh_matches_opencv() {
        let (w, h, rgb) = decode_png(FACE_PNG);
        assert_eq!((w, h), (256, 256));
        let mut d = vec![0f32; 3 * w * h];
        for i in 0..w * h {
            for c in 0..3 {
                d[(c * h + i / w) * w + i % w] = rgb[i * 3 + c] as f32 / 255.0;
            }
        }
        let mesh = Mesh::load(TFLITE).expect("模型");
        let (pts, score) = mesh.run(Map { c: 3, h, w, d });
        let want: Vec<f32> = MESH_F32.chunks_exact(4).map(|x| f32::from_le_bytes(x.try_into().unwrap())).collect();
        assert_eq!(want.len(), 1434);
        assert_eq!(pts.len(), want.len(), "478 个点");
        for (i, (a, b)) in pts.iter().zip(&want).enumerate() {
            assert!((a - b).abs() < 0.02, "第 {i} 个：{a} 对 {b}");
        }
        assert!(score > 0.0, "把握 {score}");
    }
}
