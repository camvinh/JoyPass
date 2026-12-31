//! 两个模型共用：张量、卷积等运算、protobuf 读取。不依赖任何库。

/// 一张特征图最多这么多 f32。坏文件不能让我们一次申请巨量内存。
pub const MAX_FLOATS: usize = 1 << 23;

#[derive(Clone, Default)]
pub struct Map {
    pub c: usize,
    pub h: usize,
    pub w: usize,
    /// 按 通道、行、列 排列
    pub d: Vec<f32>,
}

impl Map {
    fn empty(c: usize) -> Map {
        Map { c, h: 0, w: 0, d: Vec::new() }
    }

    /// d 的长度和 c、h、w 一致吗
    fn fits(&self) -> bool {
        self.c.checked_mul(self.h).and_then(|n| n.checked_mul(self.w)) == Some(self.d.len())
    }
}

/// ONNX 是 protobuf。只需要读出字段编号和内容。
pub struct Fields<'a>(pub &'a [u8]);

pub enum Val<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

fn varint(b: &mut &[u8]) -> Option<u64> {
    let mut v = 0;
    for s in (0..64).step_by(7) {
        let (x, rest) = b.split_first()?;
        *b = rest;
        v |= ((x & 127) as u64) << s;
        if x & 128 == 0 {
            return Some(v);
        }
    }
    None
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u64, Val<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        let k = varint(&mut self.0)?;
        let n = match k & 7 {
            0 => return Some((k >> 3, Val::Int(varint(&mut self.0)?))),
            1 => 8,
            2 => varint(&mut self.0)? as usize,
            5 => 4,
            _ => return None,
        };
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some((k >> 3, Val::Bytes(a)))
    }
}

pub fn ints(v: Val) -> Vec<usize> {
    match v {
        Val::Int(i) => vec![i as usize],
        Val::Bytes(mut b) => std::iter::from_fn(|| varint(&mut b)).map(|v| v as usize).collect(),
    }
}

pub fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

pub fn pool(m: &Map) -> Map {
    if !m.fits() {
        return Map::empty(m.c);
    }
    let (h, w) = (m.h / 2, m.w / 2);
    let mut d = Vec::with_capacity(m.c * h * w);
    for c in 0..m.c {
        for y in 0..h {
            let r = &m.d[(c * m.h + y * 2) * m.w..][..m.w];
            let s = &m.d[(c * m.h + y * 2 + 1) * m.w..][..m.w];
            d.extend((0..w).map(|x| r[x * 2].max(r[x * 2 + 1]).max(s[x * 2]).max(s[x * 2 + 1])));
        }
    }
    Map { c: m.c, h, w, d }
}

pub fn double(m: &Map) -> Map {
    if !m.fits() || m.w == 0 || m.d.len() > MAX_FLOATS / 4 {
        return Map::empty(m.c);
    }
    let mut d = Vec::with_capacity(m.d.len() * 4);
    for r in m.d.chunks_exact(m.w) {
        for _ in 0..2 {
            d.extend(r.iter().flat_map(|x| [*x, *x]));
        }
    }
    Map { c: m.c, h: m.h * 2, w: m.w * 2, d }
}

#[allow(clippy::too_many_arguments)]
pub fn conv(m: &Map, w: &[f32], b: &[f32], out: usize, k: usize, stride: usize, pad: (usize, usize), depthwise: bool) -> Map {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        #[target_feature(enable = "avx2")]
        #[allow(clippy::too_many_arguments)]
        unsafe fn fast(m: &Map, w: &[f32], b: &[f32], out: usize, k: usize, stride: usize, pad: (usize, usize), dw: bool) -> Map {
            conv_any(m, w, b, out, k, stride, pad, dw)
        }
        // 已确认 CPU 支持
        return unsafe { fast(m, w, b, out, k, stride, pad, depthwise) };
    }
    conv_any(m, w, b, out, k, stride, pad, depthwise)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn conv_any(m: &Map, w: &[f32], b: &[f32], out: usize, k: usize, stride: usize, pad: (usize, usize), depthwise: bool) -> Map {
    let Some(kk) = k.checked_mul(k).filter(|_| k > 0) else { return Map::empty(out) };
    if stride == 0 || out == 0 || !m.fits() {
        return Map::empty(out);
    }
    let Some(pad_all) = pad.0.checked_add(pad.1) else { return Map::empty(out) };
    let Some(sh) = m.h.checked_add(pad_all).and_then(|v| v.checked_sub(k)) else { return Map::empty(out) };
    let Some(sw) = m.w.checked_add(pad_all).and_then(|v| v.checked_sub(k)) else { return Map::empty(out) };
    let (oh, ow) = (sh / stride + 1, sw / stride + 1);
    let Some(n) = oh.checked_mul(ow) else { return Map::empty(out) };
    let Some(total) = out.checked_mul(n) else { return Map::empty(out) };
    if total > MAX_FLOATS {
        return Map::empty(out);
    }
    let mut d = vec![0f32; total];
    if k == 1 && stride == 1 && pad == (0, 0) {
        // 一小段一小段算，数据留在缓存里
        const CHUNK: usize = 512;
        for at in (0..n).step_by(CHUNK) {
            let len = CHUNK.min(n - at);
            for o in 0..out {
                let dst = &mut d[o * n + at..][..len];
                dst.fill(b.get(o).copied().unwrap_or(0.0));
                let Some(ws) = w.get(o * m.c..(o + 1) * m.c) else { continue };
                let mut c = 0;
                while c + 4 <= m.c {
                    let s = |i: usize| &m.d[(c + i) * n + at..][..len];
                    let (s0, s1, s2, s3) = (s(0), s(1), s(2), s(3));
                    let (w0, w1, w2, w3) = (ws[c], ws[c + 1], ws[c + 2], ws[c + 3]);
                    for i in 0..len {
                        dst[i] += w0 * s0[i] + w1 * s1[i] + w2 * s2[i] + w3 * s3[i];
                    }
                    c += 4;
                }
                for c in c..m.c {
                    let s = &m.d[c * n + at..][..len];
                    for i in 0..len {
                        dst[i] += ws[c] * s[i];
                    }
                }
            }
        }
        return Map { c: out, h: oh, w: ow, d };
    }
    // 四周补零后逐行累加
    let (ph, pw) = (m.h + pad.0 + pad.1, m.w + pad.0 + pad.1);
    let Some(buf) = m.c.checked_mul(ph).and_then(|v| v.checked_mul(pw)) else { return Map::empty(out) };
    if buf > MAX_FLOATS {
        return Map::empty(out);
    }
    let mut padded = vec![0f32; buf];
    for c in 0..m.c {
        for y in 0..m.h {
            padded[(c * ph + y + pad.0) * pw + pad.0..][..m.w].copy_from_slice(&m.d[(c * m.h + y) * m.w..][..m.w]);
        }
    }
    for o in 0..out {
        let from = if depthwise { o..o + 1 } else { 0..m.c };
        d[o * n..][..n].fill(b.get(o).copied().unwrap_or(0.0));
        for (idx, c) in from.enumerate() {
            if c >= m.c {
                continue;
            }
            let per = if depthwise { 1 } else { m.c };
            let base = o * per + idx;
            let Some(ker) = base.checked_mul(kk).and_then(|s| w.get(s..s.checked_add(kk)?)) else { continue };
            for y in 0..oh {
                let dst = &mut d[(o * oh + y) * ow..][..ow];
                for ky in 0..k {
                    let row = &padded[(c * ph + y * stride + ky) * pw..][..pw];
                    for kx in 0..k {
                        let v = ker[ky * k + kx];
                        if stride == 1 {
                            let r = &row[kx..][..ow];
                            for x in 0..ow {
                                dst[x] += v * r[x];
                            }
                        } else {
                            for x in 0..ow {
                                dst[x] += v * row[x * stride + kx];
                            }
                        }
                    }
                }
            }
        }
    }
    Map { c: out, h: oh, w: ow, d }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(x: &mut u32) -> f32 {
        *x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        (*x >> 8) as f32 / 16777216.0 - 0.5
    }

    /// 普通代码与 AVX2 代码对同一份随机输入的结果应一致
    #[test]
    fn plain_code_matches_avx2() {
        let mut seed = 7u32;
        let mut run = |k: usize, stride: usize, pad: (usize, usize), depthwise: bool, c: usize, out: usize| {
            let (h, w) = (7, 9);
            let m = Map { c, h, w, d: (0..c * h * w).map(|_| next(&mut seed)).collect() };
            let n = if depthwise { out * k * k } else { out * c * k * k };
            let wts: Vec<f32> = (0..n).map(|_| next(&mut seed)).collect();
            let b: Vec<f32> = (0..out).map(|_| next(&mut seed)).collect();
            let a = conv(&m, &wts, &b, out, k, stride, pad, depthwise);
            let p = conv_any(&m, &wts, &b, out, k, stride, pad, depthwise);
            assert_eq!((a.c, a.h, a.w), (p.c, p.h, p.w), "k={k} stride={stride}");
            assert_eq!(a.d.len(), p.d.len());
            for (i, (x, y)) in a.d.iter().zip(&p.d).enumerate() {
                assert!((x - y).abs() < 1e-3, "k={k} stride={stride} i={i}: {x} 对 {y}");
            }
        };
        run(1, 1, (0, 0), false, 5, 4);
        run(3, 1, (1, 1), false, 5, 4);
        run(3, 2, (1, 1), false, 5, 4);
        run(3, 1, (1, 1), true, 5, 5);
    }
}

/// 测试共用：解 PNG 成 RGB。只在测试里有。
#[cfg(test)]
pub(crate) mod test_util {
    pub fn decode_png(bytes: &[u8]) -> (usize, usize, Vec<u8>) {
        let d = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut r = d.read_info().expect("PNG 头");
        let mut buf = vec![0u8; r.output_buffer_size().expect("PNG 太大")];
        let info = r.next_frame(&mut buf).expect("PNG 数据");
        let (w, h) = (info.width as usize, info.height as usize);
        let rgb = match info.color_type {
            png::ColorType::Rgb => buf[..info.buffer_size()].to_vec(),
            png::ColorType::Rgba => buf[..info.buffer_size()].chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect(),
            c => panic!("测试图应为 RGB，不是 {c:?}"),
        };
        (w, h, rgb)
    }
}
