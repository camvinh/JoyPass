//! 剪贴板图片的无损快速压缩。
//!
//! 剪贴板里的照片是没压缩的位图，1200 万像素就有 48 MB，通用压缩对它几乎没用。
//! 这里切成横条，用 QOI 多线程压缩。还原后与原来逐字节相同。

use crate::lang::tr;
use crate::clip::{cf, Format, Raw};
use std::io;

/// 比它小的不值得处理
const MIN: usize = 64 << 10;
const MAX_STRIPS: usize = 8;

/// 位图里像素的排列。
struct Shape {
    /// 像素数据的起点
    at: usize,
    w: usize,
    h: usize,
    /// 每像素字节数：3 或 4
    px: usize,
    /// 每行字节数，含补齐
    row: usize,
}

fn shape(b: &[u8]) -> Option<Shape> {
    let u = |i: usize| Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let head = u(0)? as usize;
    let (w, h) = (u(4)? as i32, u(8)? as i32);
    let (bpp, comp, used) = (u(12)? >> 16, u(16)?, u(32)? as usize);
    if !matches!(head, 40 | 52 | 56 | 108 | 124) || w <= 0 || h == 0 || !matches!(bpp, 24 | 32) || used > 256 || !matches!(comp, 0 | 3) {
        return None;
    }
    let at = head + if comp == 3 && head == 40 { 12 } else { 0 } + used * 4;
    let (w, h, px) = (w as usize, h.unsigned_abs() as usize, bpp as usize / 8);
    let row = w.checked_mul(px)?.checked_add(3)? & !3;
    (b.len() >= at.checked_add(row.checked_mul(h)?)?).then_some(Shape { at, w, h, px, row })
}

fn bad() -> io::Error {
    io::Error::other(tr("图片数据无效"))
}

/// 压缩位图。不是普通位图，或压不小时返回 None。
///
/// 格式：文件头长度、条数、每条长度（都是 u32），文件头，各条，像素之后的数据。
pub fn pack(b: &[u8]) -> Option<Vec<u8>> {
    let s = shape(b).filter(|_| b.len() >= MIN)?;
    let (pixels, tail) = b[s.at..].split_at(s.row * s.h);
    let used = s.w * s.px;
    // 补齐的字节还原时一律为 0，不是 0 的就不能用这个办法
    if used != s.row && pixels.chunks(s.row).any(|r| r[used..].iter().any(|x| *x != 0)) {
        return None;
    }
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, MAX_STRIPS);
    let rows = s.h.div_ceil(threads);
    let strip = |p: &[u8]| {
        let h = (p.len() / s.row) as u32;
        if used == s.row {
            return qoi::encode_to_vec(p, s.w as u32, h).ok();
        }
        let tight: Vec<u8> = p.chunks(s.row).flat_map(|r| &r[..used]).copied().collect();
        qoi::encode_to_vec(tight, s.w as u32, h).ok()
    };
    let strips: Vec<Vec<u8>> = std::thread::scope(|sc| {
        let run: Vec<_> = pixels.chunks(rows * s.row).map(|p| sc.spawn(move || strip(p))).collect();
        run.into_iter().map(|t| t.join().ok().flatten()).collect::<Option<_>>()
    })?;
    let total = 8 + strips.len() * 4 + s.at + strips.iter().map(Vec::len).sum::<usize>() + tail.len();
    if total >= b.len() {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(s.at as u32).to_le_bytes());
    out.extend_from_slice(&(strips.len() as u32).to_le_bytes());
    strips.iter().for_each(|x| out.extend_from_slice(&(x.len() as u32).to_le_bytes()));
    out.extend_from_slice(&b[..s.at]);
    strips.iter().for_each(|x| out.extend_from_slice(x));
    out.extend_from_slice(tail);
    Some(out)
}

/// 还原。内容来自网络，所有长度都核对；`size` 已由清单限制过大小。
pub fn unpack(p: &[u8], size: usize) -> io::Result<Vec<u8>> {
    fn take<'a>(p: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
        let (a, b) = p.split_at_checked(n).ok_or_else(bad)?;
        *p = b;
        Ok(a)
    }
    fn num(p: &mut &[u8]) -> io::Result<usize> {
        Ok(u32::from_le_bytes(take(p, 4)?.try_into().unwrap()) as usize)
    }
    let mut p = p;
    let (at, n) = (num(&mut p)?, num(&mut p)?);
    if n == 0 || n > MAX_STRIPS {
        return Err(bad());
    }
    let sizes = (0..n).map(|_| num(&mut p)).collect::<io::Result<Vec<_>>>()?;
    let head = take(&mut p, at)?;
    if at > size {
        return Err(bad());
    }
    let mut out = vec![0u8; size];
    out[..at].copy_from_slice(head);
    let s = shape(&out).filter(|s| s.at == at).ok_or_else(bad)?;
    let (pixels, tail) = out[at..].split_at_mut(s.row * s.h);
    let mut jobs = Vec::new();
    let mut rest = pixels;
    for len in sizes {
        let data = take(&mut p, len)?;
        let h = qoi::decode_header(data).map_err(|_| bad())?;
        let bytes = (h.height as usize).checked_mul(s.row).filter(|b| *b > 0 && *b <= rest.len()).ok_or_else(bad)?;
        if h.width as usize != s.w || h.channels.as_u8() as usize != s.px {
            return Err(bad());
        }
        let (a, b) = rest.split_at_mut(bytes);
        rest = b;
        jobs.push((data, a));
    }
    if !rest.is_empty() || p.len() != tail.len() {
        return Err(bad());
    }
    tail.copy_from_slice(p);
    let used = s.w * s.px;
    let one = |data: &[u8], to: &mut [u8]| -> bool {
        if used == s.row {
            return qoi::decode_to_buf(to, data).is_ok();
        }
        let Ok((_, v)) = qoi::decode_to_vec(data) else { return false };
        to.chunks_mut(s.row).zip(v.chunks(used)).for_each(|(a, b)| a[..used].copy_from_slice(b));
        true
    };
    let ok = std::thread::scope(|sc| {
        let one = &one;
        let run: Vec<_> = jobs.into_iter().map(|(d, t)| sc.spawn(move || one(d, t))).collect();
        run.into_iter().filter_map(|t| (!t.join().unwrap_or(false)).then_some(())).count() == 0
    });
    ok.then_some(out).ok_or_else(bad)
}

/// 同一张图的另一种写法（位图之外又放了一份 PNG 或 JPEG）。
pub fn is_copy(f: &Format) -> bool {
    matches!(f, Format::Named(n) if ["PNG", "image/png", "JFIF", "image/jpeg"].iter().any(|x| x.eq_ignore_ascii_case(n)))
}

/// 去掉与位图重复的 PNG、JPEG，它们很难再压缩，会让传输时间成倍增加。
/// 尺寸不同或带透明的保留，因为位图代替不了它们。
pub fn slim(raw: &mut Raw) {
    let dib = raw.blobs.iter().find(|(f, _)| matches!(f, Format::Std(cf::DIB | cf::DIBV5)));
    let Some((w, h)) = dib.and_then(|(_, b)| shape(b)).map(|s| (s.w as u32, s.h as u32)) else { return };
    raw.blobs.retain(|(f, b)| !(is_copy(f) && b.len() >= MIN && (opaque_png(b) == Some((w, h)) || jpeg_size(b) == Some((w, h)))));
}

/// 完全不透明的 PNG 的尺寸。
fn opaque_png(b: &[u8]) -> Option<(u32, u32)> {
    let mut r = png::Decoder::new(io::Cursor::new(b)).read_info().ok()?;
    let i = r.info();
    let size = (i.width, i.height);
    if i.trns.is_some() || i.is_animated() {
        return None;
    }
    let px = match (i.color_type, i.bit_depth) {
        (png::ColorType::Rgb | png::ColorType::Grayscale | png::ColorType::Indexed, _) => return Some(size),
        (png::ColorType::Rgba, png::BitDepth::Eight) if !i.interlaced => 4,
        _ => return None,
    };
    let mut rows = 0;
    while let Some(row) = r.next_row().ok()? {
        if row.data().chunks(px).any(|p| p[px - 1] != 255) {
            return None;
        }
        rows += 1;
    }
    (rows == size.1).then_some(size)
}

fn jpeg_size(b: &[u8]) -> Option<(u32, u32)> {
    let u = |i: usize| Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?));
    if u(0)? != 0xFFD8 {
        return None;
    }
    let mut at = 2;
    loop {
        let m = u(at)?;
        if m == 0xFFFF {
            at += 1;
            continue;
        }
        // 帧头：C0–CF，除去 C4、C8、CC
        if matches!(m, 0xFFC0..=0xFFCF) && !matches!(m, 0xFFC4 | 0xFFC8 | 0xFFCC) {
            return Some((u(at + 7)? as u32, u(at + 5)? as u32));
        }
        if m < 0xFFC0 || m == 0xFFDA {
            return None;
        }
        at += 2 + u(at + 2)?.max(2) as usize;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 有渐变也有噪点，近似照片。
    fn photo(w: usize, h: i32, bpp: usize, head: usize, comp: u32) -> Vec<u8> {
        let mut b = vec![0u8; head];
        b[0..4].copy_from_slice(&(head as u32).to_le_bytes());
        b[4..8].copy_from_slice(&(w as u32).to_le_bytes());
        b[8..12].copy_from_slice(&h.to_le_bytes());
        b[12] = 1;
        b[14] = bpp as u8;
        b[16..20].copy_from_slice(&comp.to_le_bytes());
        if comp == 3 && head == 40 {
            b.extend_from_slice(&[0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0]);
        }
        let mut x = 1u32;
        for y in 0..h.unsigned_abs() as usize {
            for i in 0..w {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                let n = (x >> 30) as usize;
                let c = [(i / 9 + n) as u8, (y / 7 + n) as u8, ((i + y) / 11 + n) as u8, 255];
                b.extend_from_slice(&c[..bpp / 8]);
            }
            b.resize(b.len().next_multiple_of(4), 0);
        }
        b
    }

    #[test]
    fn every_shape_comes_back_exactly() {
        for (w, h, bpp, head, comp) in [(400, 300, 32, 40, 0), (401, -301, 24, 40, 0), (402, 3, 24, 124, 0), (333, 257, 32, 40, 3), (9000, 5, 32, 124, 3), (20000, 1, 32, 108, 0)] {
            let mut b = photo(w, h, bpp, head, comp);
            for tail in [0, 5] {
                b.resize(b.len() + tail, 7);
                let Some(p) = pack(&b) else {
                    assert!(b.len() < MIN, "{w}x{h} 没有压缩");
                    continue;
                };
                assert!(p.len() < b.len());
                assert!(unpack(&p, b.len()).unwrap() == b, "{w}x{h}x{bpp}");
            }
        }
    }

    #[test]
    fn unusual_padding_is_left_to_the_general_method() {
        let mut b = photo(401, 300, 24, 40, 0);
        assert!(pack(&b).is_some());
        *b.last_mut().unwrap() = 1;
        assert!(pack(&b).is_none());
        assert!(pack(&[1; 100]).is_none() && pack(&vec![9; 200_000]).is_none());
    }

    #[test]
    fn hostile_data_is_rejected() {
        let b = photo(200, 120, 32, 40, 0);
        let p = pack(&b).unwrap();
        for n in (0..p.len()).step_by(97) {
            assert!(unpack(&p[..n], b.len()).is_err());
        }
        for size in [0, 1, 39, b.len() - 1, b.len() + 1, b.len() * 2] {
            assert!(unpack(&p, size).is_err());
        }
        // 随意改动任何字节都不能崩溃
        let mut x = 7u32;
        for _ in 0..3000 {
            let mut q = p.clone();
            for _ in 0..3 {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                let near = if x & 1 == 0 { 120 } else { q.len() };
                q[(x >> 8) as usize % near] = (x >> 3) as u8;
            }
            let _ = unpack(&q, b.len());
        }
    }

    fn png(w: u32, h: u32, alpha: u8, noise: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(png::ColorType::Rgba);
        let mut x = 1u32;
        let mut v: Vec<u8> = (0..w * h * 4)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                if noise { (x >> 24) as u8 } else { 0 }
            })
            .collect();
        v.chunks_mut(4).for_each(|p| p[3] = 255);
        *v.last_mut().unwrap() = alpha;
        e.write_header().unwrap().write_image_data(&v).unwrap();
        out
    }

    #[test]
    fn only_true_duplicates_are_dropped() {
        let left = |blobs: Vec<(&str, Vec<u8>)>, dib: bool| {
            let mut raw = Raw::default();
            if dib {
                raw.blobs.push((Format::Std(cf::DIB), photo(200, 200, 32, 40, 0)));
            }
            raw.blobs.extend(blobs.into_iter().map(|(n, b)| (Format::Named(n.into()), b)));
            slim(&mut raw);
            raw.blobs.len()
        };
        assert_eq!(left(vec![("PNG", png(200, 200, 255, true))], true), 1);
        assert_eq!(left(vec![("PNG", png(200, 200, 254, true))], true), 2, "带透明");
        assert_eq!(left(vec![("PNG", png(200, 201, 255, true))], true), 2, "尺寸不同");
        assert_eq!(left(vec![("PNG", png(200, 200, 255, true))], false), 1, "没有位图");
        assert_eq!(left(vec![("Other", png(200, 200, 255, true))], true), 2, "不认识的格式");
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xC0, 0, 17, 8, 0, 200, 0, 200];
        jpg.resize(MIN, 0);
        assert_eq!(left(vec![("JFIF", jpg.clone())], true), 1);
        jpg[14] = 100;
        assert_eq!(left(vec![("JFIF", jpg)], true), 2);
    }
}
