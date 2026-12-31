//! 界面语言。程序里直接写简体中文原文，译文集中在 lang.txt。日志始终是中文，方便排查。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::LazyLock;
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Lang {
    /// 跟随 Windows
    #[default]
    System,
    Hans,
    Hant,
    En,
    Ja,
    Ko,
    Vi,
}

impl Lang {
    /// 各语言用自己的文字写名字，看不懂当前语言也能找到。
    pub const ALL: [(Lang, &'static str); 6] = [
        (Lang::Hans, "简体中文"),
        (Lang::Hant, "繁體中文"),
        (Lang::En, "English"),
        (Lang::Ja, "日本語"),
        (Lang::Ko, "한국어"),
        (Lang::Vi, "Tiếng Việt"),
    ];

    /// “跟随系统”换成具体语言。没有对应译文时用英语。
    pub fn resolve(self) -> Lang {
        if self == Lang::System { from_id(unsafe { GetUserDefaultUILanguage() }) } else { self }
    }
}

fn from_id(id: u16) -> Lang {
    match (id & 0x3FF, id >> 10) {
        // 台湾、香港、澳门，以及不分地区的繁体
        (0x04, 1 | 3 | 5 | 31) => Lang::Hant,
        (0x04, _) => Lang::Hans,
        (0x11, _) => Lang::Ja,
        (0x12, _) => Lang::Ko,
        (0x2A, _) => Lang::Vi,
        _ => Lang::En,
    }
}

/// 当前用第几栏
static NOW: AtomicU8 = AtomicU8::new(0);
const COLS: usize = 6;

static TABLE: LazyLock<HashMap<&'static str, [&'static str; COLS]>> = LazyLock::new(|| {
    let lines = include_str!("lang.txt").lines().filter(|l| !l.is_empty() && !l.starts_with('#'));
    lines
        .filter_map(|l| {
            let v: Vec<&str> = l.split('|').map(str::trim).collect();
            Some((v[0], v.try_into().ok()?))
        })
        .collect()
});

pub fn set(l: Lang) {
    let l = l.resolve();
    NOW.store(Lang::ALL.iter().position(|x| x.0 == l).unwrap_or(0) as u8, Relaxed);
}

pub fn now() -> Lang {
    Lang::ALL[NOW.load(Relaxed) as usize].0
}

/// 译成当前语言。没有译文就返回原文。
pub fn tr(s: &'static str) -> &'static str {
    TABLE.get(s).map_or(s, |v| v[NOW.load(Relaxed) as usize])
}

/// 把 `{名字}` 换成内容。只扫一遍，内容里就算有花括号也不会被再次替换。
pub fn fill(mut s: &str, args: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(s.len() + 32);
    while let Some(i) = s.find('{') {
        out.push_str(&s[..i]);
        s = &s[i..];
        let hit = s.find('}').and_then(|j| Some((j, args.iter().find(|a| a.0 == &s[1..j])?)));
        match hit {
            Some((j, a)) => {
                out.push_str(&a.1);
                s = &s[j + 1..];
            }
            None => {
                out.push('{');
                s = &s[1..];
            }
        }
    }
    out + s
}

/// 与 `format!` 相似，先翻译再填内容：`tf!("无法读取 {rel}：{e}", rel, e)`，或 `tf!("屏 {n}", n = mo.name)`。
#[macro_export]
macro_rules! tf {
    (@v $k:ident) => { $k.to_string() };
    (@v $k:ident $v:expr) => { $v.to_string() };
    ($s:literal $(, $k:ident $(= $v:expr)?)* $(,)?) => {
        $crate::lang::fill($crate::lang::tr($s), &[$((stringify!($k), $crate::tf!(@v $k $($v)?))),*])
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holes(s: &str) -> Vec<&str> {
        let mut v: Vec<&str> = s.split('{').skip(1).map(|x| x.split('}').next().unwrap()).collect();
        v.sort();
        v
    }

    #[test]
    fn table_is_complete() {
        let lines: Vec<&str> = include_str!("lang.txt").lines().filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
        assert_eq!(lines.len(), TABLE.len(), "有重复的原文，或某一行的栏数不对");
        for (k, v) in TABLE.iter() {
            for t in v {
                assert!(!t.is_empty(), "{k} 缺译文");
                assert_eq!(holes(k), holes(t), "{k} → {t} 的花括号不一致");
            }
            // 英语、韩语、越南语里不应混进中文，公司名除外
            for i in [2, 4, 5] {
                let left = v[i].replace("欣荣创", "");
                assert!(!left.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)), "{}", v[i]);
            }
        }
    }

    /// 源码里要显示的中文都必须有译文，译文表里也不能有用不到的。
    #[test]
    fn every_text_is_translated() {
        fn walk(d: &std::path::Path, out: &mut Vec<(String, String)>) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("lang.rs") {
                    let s = std::fs::read_to_string(&p).unwrap();
                    out.push((p.display().to_string(), s.split("#[cfg(test)]").next().unwrap().to_string()));
                }
            }
        }
        let mut files = Vec::new();
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        let mut used = std::collections::HashSet::new();
        for (f, s) in &files {
            // 这两个文件里的出错原因只进日志
            if f.ends_with("host.rs") || f.ends_with("net.rs") {
                continue;
            }
            for l in s.lines().filter(|l| !l.trim_start().starts_with("//") && !l.contains("log::") && !l.contains("expect(") && !l.contains("// 只进日志")) {
                for (i, t) in l.split('"').enumerate().filter(|x| x.0 % 2 == 1) {
                    if t.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) {
                        let k = TABLE.get_key_value(t).unwrap_or_else(|| panic!("没有译文：{t}（{f}）"));
                        used.insert(*k.0);
                        let before = l.split('"').take(i).collect::<Vec<_>>().join("\"");
                        assert!(before.ends_with("tr(") || before.ends_with("tf!("), "没有调用翻译：{t}（{f}）");
                    }
                }
            }
        }
        let idle: Vec<_> = TABLE.keys().filter(|k| k.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) && !used.contains(*k)).collect();
        assert!(idle.is_empty(), "译文表里用不到的：{idle:?}");
    }

    #[test]
    fn picks_language_from_windows() {
        for (id, l) in [(0x0804, Lang::Hans), (0x1004, Lang::Hans), (0x0404, Lang::Hant), (0x0C04, Lang::Hant), (0x0409, Lang::En), (0x0411, Lang::Ja), (0x0412, Lang::Ko), (0x042A, Lang::Vi), (0x0407, Lang::En)] {
            assert_eq!(from_id(id), l, "{id:#x}");
        }
    }

    #[test]
    fn fills_once() {
        assert_eq!(fill("{a} 与 {b}{c}", &[("a", "{b}".into()), ("b", "2".into())]), "{b} 与 2{c}");
    }
}
