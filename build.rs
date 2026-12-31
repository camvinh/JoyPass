//! 把图标放进 exe。本项目不依赖资源编译器（windres / rc），所以直接写出一个只含资源段的目标文件。

#[path = "src/icon.rs"]
mod icon;

const SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("x86_64") {
        return;
    }
    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("icon.o");
    std::fs::write(&out, object()).unwrap();
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

fn p16(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&(x as u16).to_le_bytes());
}
fn p32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

/// 图标里的一幅：位图头 + 自下而上的 BGRA + 全 0 的遮罩。
fn image(n: u32) -> Vec<u8> {
    let mut v = Vec::new();
    [40, n, n * 2].iter().for_each(|x| p32(&mut v, *x));
    p16(&mut v, 1);
    p16(&mut v, 32);
    [0; 6].iter().for_each(|x| p32(&mut v, *x));
    let px = icon::rgba(n);
    for row in px.chunks(n as usize * 4).rev() {
        row.chunks(4).for_each(|p| v.extend_from_slice(&[p[2], p[1], p[0], p[3]]));
    }
    v.resize(v.len() + (n.div_ceil(32) * 4 * n) as usize, 0);
    v
}

/// 版本信息里的一节：长度、键名、值、子节，各部分按 4 字节对齐。
fn node(key: &str, text: bool, value: &[u8], kids: &[Vec<u8>]) -> Vec<u8> {
    let pad = |v: &mut Vec<u8>| v.resize(v.len().next_multiple_of(4), 0);
    let mut v = vec![0; 2];
    // 文字的长度按字符数算
    p16(&mut v, value.len() as u32 / if text { 2 } else { 1 });
    p16(&mut v, text as u32);
    v.extend(utf16(key));
    pad(&mut v);
    v.extend_from_slice(value);
    for k in kids {
        pad(&mut v);
        v.extend_from_slice(k);
    }
    let n = (v.len() as u16).to_le_bytes();
    v[..2].copy_from_slice(&n);
    v
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect()
}

/// 任务管理器、文件属性里显示的名称、公司和版本。
fn version() -> Vec<u8> {
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap();
    let n: Vec<u32> = ver.split('.').map(|x| x.parse().unwrap()).collect();
    let mut fixed = Vec::new();
    let (hi, lo) = (n[0] << 16 | n[1], n[2] << 16);
    for x in [0xFEEF_04BD, 0x1_0000, hi, lo, hi, lo, 0x3F, 0, 0x4_0004, 1, 0, 0, 0] {
        p32(&mut fixed, x);
    }
    let texts = [
        ("CompanyName", "欣荣创"),
        ("FileDescription", "欣越 JoyPass"),
        ("FileVersion", &ver),
        ("InternalName", "joypass"),
        ("OriginalFilename", "joypass.exe"),
        ("ProductName", "欣越 JoyPass"),
        ("ProductVersion", &ver),
    ];
    let texts: Vec<_> = texts.iter().map(|(k, s)| node(k, true, &utf16(s), &[])).collect();
    let table = node("080404B0", true, &[], &texts);
    let lang = node("Translation", false, &[0x04, 0x08, 0xB0, 0x04], &[]);
    node("VS_VERSION_INFO", false, &fixed, &[node("StringFileInfo", true, &[], &[table]), node("VarFileInfo", true, &[], &[lang])])
}

fn dir(v: &mut Vec<u8>, entries: &[(u32, u32)]) {
    [0; 3].iter().for_each(|x| p32(v, *x));
    p16(v, 0);
    p16(v, entries.len() as u32);
    for (id, to) in entries {
        p32(v, *id);
        p32(v, *to);
    }
}

fn object() -> Vec<u8> {
    let n = SIZES.len() as u32;
    let mut blobs: Vec<Vec<u8>> = SIZES.iter().map(|n| image(*n)).collect();
    // 图标组：列出各尺寸
    let mut group = Vec::new();
    [0, 1, n].iter().for_each(|x| p16(&mut group, *x));
    for (i, s) in SIZES.iter().enumerate() {
        group.extend_from_slice(&[*s as u8, *s as u8, 0, 0]);
        p16(&mut group, 1);
        p16(&mut group, 32);
        p32(&mut group, blobs[i].len() as u32);
        p16(&mut group, i as u32 + 1);
    }
    blobs.push(group);

    blobs.push(version());

    // 三层目录：类型 → 编号 → 语言，然后是数据项
    const SUB: u32 = 0x8000_0000;
    // (类型, 几个)，与 blobs 的次序一致：图标、图标组、版本信息
    let types = [(3, n), (14, 1), (16, 1)];
    let all = blobs.len() as u32;
    let ids = 16 + 8 * types.len() as u32;
    let langs = ids + types.iter().map(|t| 16 + 8 * t.1).sum::<u32>();
    let items = langs + 24 * all;
    let data = items + 16 * all;
    let mut v = Vec::new();
    let mut to = ids;
    let top: Vec<_> = types
        .iter()
        .map(|t| {
            let e = (t.0, SUB | to);
            to += 16 + 8 * t.1;
            e
        })
        .collect();
    dir(&mut v, &top);
    let mut k = 0;
    for (_, count) in types {
        dir(&mut v, &(0..count).map(|i| (i + 1, SUB | (langs + 24 * (k + i)))).collect::<Vec<_>>());
        k += count;
    }
    (0..all).for_each(|i| dir(&mut v, &[(0x409, items + 16 * i)]));
    let mut at = data;
    let mut relocs = Vec::new();
    for b in &blobs {
        relocs.push(v.len() as u32);
        [at, b.len() as u32, 0, 0].iter().for_each(|x| p32(&mut v, *x));
        at += (b.len() as u32).next_multiple_of(8);
    }
    assert_eq!(v.len() as u32, data);
    for b in &blobs {
        v.extend_from_slice(b);
        v.resize(v.len().next_multiple_of(8), 0);
    }

    // 目标文件：文件头、段头、数据、重定位、符号
    let raw = 20 + 40;
    let rel = raw + v.len() as u32;
    let sym = rel + 10 * relocs.len() as u32;
    let mut o = Vec::new();
    p16(&mut o, 0x8664);
    p16(&mut o, 1);
    [0, sym, 1].iter().for_each(|x| p32(&mut o, *x));
    p32(&mut o, 0);
    o.extend_from_slice(b".rsrc\0\0\0");
    [0, 0, v.len() as u32, raw, rel, 0].iter().for_each(|x| p32(&mut o, *x));
    p16(&mut o, relocs.len() as u32);
    p16(&mut o, 0);
    p32(&mut o, 0x4040_0040); // 只读数据，按 8 字节对齐
    o.extend_from_slice(&v);
    for r in relocs {
        p32(&mut o, r);
        p32(&mut o, 0);
        p16(&mut o, 3); // 相对映像基址
    }
    o.extend_from_slice(b".rsrc\0\0\0");
    p32(&mut o, 0);
    p16(&mut o, 1);
    p16(&mut o, 0);
    o.extend_from_slice(&[3, 0]);
    p32(&mut o, 4); // 空字符串表
    o
}
