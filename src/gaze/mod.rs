//! 看屏幕切换：共用类型和配置。

pub mod arbiter;
pub mod eye;
pub mod judge;
pub mod link;
pub mod master;
pub mod mesh;
pub mod nn;
pub mod pose;
pub mod track;
pub mod yunet;

use crate::protocol::MAX_MACHINES;
use serde::{Deserialize, Serialize};
use std::time::Instant;

/// 一台电脑最多记这么多个方向。
pub const MAX_DIRS: usize = 8;

/// 摄像头为什么没在工作。
/// postcard 按序号编码：新成员只能加在末尾，不能调换顺序。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum Why {
    Missing,
    Disabled,
    Busy,
    Denied,
    Slow,
    Released,
    /// 主控现在不需要
    Idle,
}

/// 摄像头看到的。
/// postcard 按序号编码：新成员只能加在末尾，不能调换顺序。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Eye {
    Off(Why),
    Recording,
    Nobody,
    Away,
    /// 在看本机，off 是偏差，0–1
    Own { off: f32 },
    /// 在看另一台
    Other { pc: String },
}

/// 一台电脑的一份报告。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Report {
    pub eye: Eye,
    /// 距离上次有键鼠输入多久（毫秒）
    pub idle: u32,
}

impl Report {
    /// off 有限且在 0–1；pc 非空且不超过 64 字节。
    pub fn valid(&self) -> bool {
        match &self.eye {
            Eye::Own { off } => off.is_finite() && (0.0..=1.0).contains(off),
            Eye::Other { pc } => !pc.is_empty() && pc.len() <= 64,
            _ => true,
        }
    }
}

/// 当前电脑为什么变了。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cause {
    /// 看屏幕切换，参数是请求编号
    Gaze(u32),
    Manual,
    Forced,
}

/// 当前电脑。pc 为 None = 主控。
#[derive(Clone, Debug, PartialEq)]
pub struct Current {
    pub pc: Option<String>,
    pub seq: u64,
    pub cause: Cause,
}

impl Default for Current {
    fn default() -> Self {
        Current { pc: None, seq: 0, cause: Cause::Forced }
    }
}

/// 请钩子线程切到 `to` 的请求。
#[derive(Clone, Debug)]
pub struct Request {
    pub no: u32,
    pub to: String,
    pub at: Instant,
}

/// 一台电脑相对某个摄像头的方向。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Dir {
    pub pc: String,
    pub device: String,
    /// (左右, 上下) 度
    pub at: Vec<(f32, f32)>,
}

/// 看屏幕切换的设置。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Gaze {
    /// 看屏幕切换开关（只有主控用）
    pub switch: bool,
    /// 看多久才切（只有主控用）
    pub secs: f32,
    /// 用本机摄像头
    pub camera: bool,
    /// 选中的摄像头，空 = 第一个
    pub device: String,
    /// 记录的方向，最旧的在前
    pub dirs: Vec<Dir>,
}

impl Default for Gaze {
    fn default() -> Self {
        Gaze { switch: false, secs: 2.0, camera: false, device: String::new(), dirs: Vec::new() }
    }
}

impl Gaze {
    /// 文件可能被手工改过：修好秒数、方向点和电脑数。`layout` 是受保护的电脑编号（布局里的 + 本机）。
    pub fn checked(mut self, layout: &[String]) -> Gaze {
        self.secs = fix_secs(self.secs);
        for d in &mut self.dirs {
            d.at.retain(|p| p.0.is_finite() && p.1.is_finite());
            // 新的在后面，留最新的
            d.at.drain(..d.at.len().saturating_sub(MAX_DIRS));
        }
        self.dirs.retain(|d| !d.at.is_empty());
        cap_dirs(&mut self.dirs, layout);
        self
    }
}

/// 看多久后切换的范围。0 = 不等待：一认出在看哪台就切
pub const SECS: std::ops::RangeInclusive<f32> = 0.0..=5.0;

/// 最近的 0.5 秒，限制在 0–5 秒；非有限数当 2 秒。
pub fn fix_secs(secs: f32) -> f32 {
    if !secs.is_finite() {
        return 2.0;
    }
    // 加 0 去掉 −0，否则会显示成“-0.0”
    ((secs * 2.0).round() / 2.0).clamp(*SECS.start(), *SECS.end()) + 0.0
}

/// 超过 `MAX_MACHINES` 时先删不在布局里的，再从前往后删其余的。上限按条数算，不按电脑算。
pub(crate) fn cap_dirs(dirs: &mut Vec<Dir>, layout: &[String]) {
    let mut over = dirs.len().saturating_sub(MAX_MACHINES);
    if over == 0 {
        return;
    }
    let mut i = 0;
    while i < dirs.len() && over > 0 {
        if layout.contains(&dirs[i].pc) {
            i += 1;
        } else {
            dirs.remove(i);
            over -= 1;
        }
    }
    dirs.drain(..over);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_settings_are_repaired() {
        let d = |pc: &str, n| Dir { pc: pc.into(), device: "c".into(), at: vec![(30.0, 5.0); n] };
        let mut dirs: Vec<Dir> = (0..20).map(|i| d(&format!("old{i}"), 1)).collect();
        dirs.push(d("a", 12));
        dirs.push(Dir { at: vec![(f32::NAN, 0.0), (10.0, 1.0)], ..d("b", 0) });
        let g = Gaze { secs: 99.0, dirs, ..Default::default() }.checked(&["a".into(), "b".into()]);
        assert_eq!(g.secs, 5.0);
        assert_eq!(g.dirs.len(), 16); // MAX_MACHINES
        assert_eq!(g.dirs.iter().find(|x| x.pc == "a").unwrap().at.len(), 8);
        assert_eq!(g.dirs.iter().find(|x| x.pc == "b").unwrap().at, [(10.0, 1.0)]);
        assert_eq!(Gaze { secs: f32::NAN, ..Default::default() }.checked(&[]).secs, 2.0);
    }

    #[test]
    fn all_known_drops_the_oldest() {
        let ids: Vec<String> = (0..17).map(|i| format!("k{i}")).collect();
        let dirs: Vec<Dir> = ids
            .iter()
            .map(|pc| Dir { pc: pc.clone(), device: "c".into(), at: vec![(1.0, 2.0)] })
            .collect();
        let g = Gaze { dirs, ..Default::default() }.checked(&ids);
        let pcs: Vec<&str> = g.dirs.iter().map(|x| x.pc.as_str()).collect();
        assert_eq!(pcs, (1..17).map(|i| format!("k{i}")).collect::<Vec<_>>(), "超出的从最旧的第一条删起");
    }

    #[test]
    fn bad_points_go_before_cutting() {
        let mut at: Vec<(f32, f32)> = (0..8).map(|i| (f32::NAN, i as f32)).collect();
        at.extend((1..=10).map(|i| (i as f32, 0.0)));
        let g = Gaze { dirs: vec![Dir { pc: "x".into(), device: "c".into(), at }], ..Default::default() }.checked(&[]);
        let want: Vec<(f32, f32)> = (3..=10).map(|i| (i as f32, 0.0)).collect();
        assert_eq!(g.dirs[0].at, want, "先扔掉坏点，再留下最近 8 个");
    }

    #[test]
    fn empty_dirs_do_not_count() {
        let mut dirs = vec![Dir { pc: "empty".into(), device: "c".into(), at: vec![(f32::NAN, 0.0)] }];
        dirs.extend((0..16).map(|i| Dir {
            pc: format!("d{i}"),
            device: "c".into(),
            at: vec![(1.0, 2.0)],
        }));
        let g = Gaze { dirs, ..Default::default() }.checked(&[]);
        let pcs: Vec<&str> = g.dirs.iter().map(|x| x.pc.as_str()).collect();
        assert_eq!(pcs, (0..16).map(|i| format!("d{i}")).collect::<Vec<_>>(), "空记录先删掉，不占条数");
    }

    #[test]
    fn current_starts_forced() {
        assert_eq!(Current::default(), Current { pc: None, seq: 0, cause: Cause::Forced });
    }

    #[test]
    fn wire_numbers_are_fixed() {
        let first = |eye: &Eye| postcard::to_stdvec(eye).unwrap()[0];
        assert_eq!(first(&Eye::Off(Why::Missing)), 0);
        assert_eq!(first(&Eye::Recording), 1);
        assert_eq!(first(&Eye::Nobody), 2);
        assert_eq!(first(&Eye::Away), 3);
        assert_eq!(first(&Eye::Own { off: 0.5 }), 4);
        assert_eq!(first(&Eye::Other { pc: "a".into() }), 5);
        assert_eq!(postcard::to_stdvec(&Why::Missing).unwrap()[0], 0);
        assert_eq!(postcard::to_stdvec(&Why::Disabled).unwrap()[0], 1);
        assert_eq!(postcard::to_stdvec(&Why::Busy).unwrap()[0], 2);
        assert_eq!(postcard::to_stdvec(&Why::Denied).unwrap()[0], 3);
        assert_eq!(postcard::to_stdvec(&Why::Slow).unwrap()[0], 4);
        assert_eq!(postcard::to_stdvec(&Why::Released).unwrap()[0], 5);
        assert_eq!(postcard::to_stdvec(&Why::Idle).unwrap()[0], 6);
    }

    #[test]
    fn defaults_are_off() {
        let g = Gaze::default();
        assert!(!g.switch && !g.camera && g.secs == 2.0);
    }

    #[test]
    fn hostile_reports_rejected() {
        let own = |off| Report { eye: Eye::Own { off }, idle: 0 };
        let other = |pc: &str| Report { eye: Eye::Other { pc: pc.into() }, idle: 0 };
        for off in [f32::NAN, -0.1, 1.1, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(!own(off).valid(), "{off}");
        }
        assert!(own(0.0).valid() && own(1.0).valid(), "0 和 1 都算合法");
        for pc in [String::new(), "x".repeat(65), "看".repeat(22)] {
            assert!(!other(&pc).valid(), "{}", pc.len());
        }
        assert!(other(&"x".repeat(64)).valid(), "64 字节可以");
        assert!(other(&"看".repeat(21)).valid(), "21 个汉字是 63 字节，可以");
    }

    #[test]
    fn few_dirs_are_kept() {
        let dirs: Vec<Dir> = ["x", "y", "z"]
            .iter()
            .map(|pc| Dir { pc: pc.to_string(), device: "c".into(), at: vec![(1.0, 2.0)] })
            .collect();
        let g = Gaze { dirs: dirs.clone(), ..Default::default() }.checked(&["a".into()]);
        assert_eq!(g.dirs, dirs, "没到上限，不在布局里的也留着");
    }

    #[test]
    fn known_pcs_survive() {
        let d = |pc: String| Dir { pc, device: "c".into(), at: vec![(1.0, 2.0)] };
        let mut dirs = vec![d("a".into()), d("b".into())];
        dirs.extend((0..20).map(|i| d(format!("old{i}"))));
        let g = Gaze { dirs, ..Default::default() }.checked(&["a".into(), "b".into()]);
        assert_eq!(g.dirs.len(), 16);
        let pcs: Vec<&str> = g.dirs.iter().map(|x| x.pc.as_str()).collect();
        assert_eq!(&pcs[..2], ["a", "b"]);
        let old: Vec<String> = (6..20).map(|i| format!("old{i}")).collect();
        assert_eq!(pcs[2..], old.iter().map(String::as_str).collect::<Vec<_>>()[..]);
    }

    #[test]
    fn empty_dirs_dropped() {
        let dirs = vec![
            Dir { pc: "a".into(), device: "c".into(), at: vec![(f32::NAN, 0.0), (0.0, f32::INFINITY)] },
            Dir { pc: "b".into(), device: "c".into(), at: vec![(1.0, 2.0)] },
        ];
        let g = Gaze { dirs, ..Default::default() }.checked(&[]);
        assert_eq!(g.dirs.len(), 1);
        assert_eq!(g.dirs[0].pc, "b");
    }

    #[test]
    fn secs_rounds() {
        let fix = |s: f32| Gaze { secs: s, ..Default::default() }.checked(&[]).secs;
        for (from, to) in
            [(1.2, 1.0), (1.3, 1.5), (0.6, 0.5), (0.2, 0.0), (0.0, 0.0), (-3.0, 0.0), (7.0, 5.0), (f32::INFINITY, 2.0)]
        {
            assert_eq!(fix(from), to, "{from}");
        }
        assert!(fix(-0.1).is_sign_positive());
    }

    #[test]
    fn report_round_trip() {
        let whys = [Why::Missing, Why::Disabled, Why::Busy, Why::Denied, Why::Slow, Why::Released, Why::Idle];
        let mut eyes: Vec<Eye> = whys.into_iter().map(Eye::Off).collect();
        eyes.extend([
            Eye::Recording,
            Eye::Nobody,
            Eye::Away,
            Eye::Own { off: 0.5 },
            Eye::Other { pc: "abc".into() },
        ]);
        for eye in eyes {
            let r = Report { eye, idle: 123 };
            let bytes = postcard::to_stdvec(&r).unwrap();
            assert_eq!(postcard::from_bytes::<Report>(&bytes).unwrap(), r);
        }
    }
}
