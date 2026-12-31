//! 角度 → 在看哪台；结论的多数平滑；记录方向。

use crate::gaze::{cap_dirs, Dir, Eye, MAX_DIRS};
use std::time::Duration;

/// 本机没记录过方向时的范围：左右、上下各 ±20°
const OWN: f32 = 20.0;
/// 记录过的方向：左右每 14°、上下每 12° 算偏差 1
const SIDE: f32 = 14.0;
const UP: f32 = 12.0;
/// 一轮至少这么多帧，看到脸的帧至少占七成
const FEW: usize = 8;
/// 左右或上下的标准差超过 6° 就算头动得太多
const STILL: f32 = 6.0;
/// 两轮的方向最多差两倍偏差：左右 28°、上下 24°。同一块屏实测差过 10°，再大就是看了别处
const APART: f32 = 2.0;
/// 从开始算的时间点：2 秒响一声，采 3 秒，看回 2 秒，再等 2 秒，再采 3 秒
const T1: Duration = Duration::from_millis(2000);
const T2: Duration = Duration::from_millis(5000);
const T3: Duration = Duration::from_millis(7000);
const T4: Duration = Duration::from_millis(9000);
const T5: Duration = Duration::from_millis(12000);
/// `Smooth` 只看最近这么久、最多这么多帧
const LAST: Duration = Duration::from_secs(1);
const VOTES: usize = 3;

/// 一次判断的结果。
#[derive(Clone, Debug, PartialEq)]
pub enum Seen {
    Nobody,
    Away,
    On { pc: String, off: f32 },
}

/// 现在该用的方向：本机的，和 `pcs`（布局里的电脑）的。已从布局里移除的电脑，方向仍存着，
/// 但不参与判断和记录检查。
pub fn in_use(dirs: &[Dir], me: &str, pcs: &[String]) -> Vec<Dir> {
    dirs.iter().filter(|d| d.pc == me || pcs.contains(&d.pc)).cloned().collect()
}

/// `me` 是本机编号；`dirs` 里 pc == me 的是本机方向；device 不同的方向忽略。
pub fn judge(face: Option<(f32, f32)>, me: &str, device: &str, dirs: &[Dir]) -> Seen {
    let Some((x, y)) = face.filter(|p| p.0.is_finite() && p.1.is_finite()) else {
        return Seen::Nobody;
    };
    // 本机：记录过方向就只按记录算，否则按 ±20°
    let own = recorded(x, y, me, device, dirs).unwrap_or(x.abs().max(y.abs()) / OWN);
    let mut pick: Option<(&str, f32)> = (own <= 1.0).then_some((me, own));
    // 别的电脑：同一台有多条时取最小，并列时 dirs 里靠前的优先
    let mut others: Vec<(&str, f32)> = Vec::new();
    for d in dirs {
        if d.pc == me || d.device != device {
            continue;
        }
        let Some(o) = dev(x, y, &d.at) else { continue };
        match others.iter_mut().find(|e| e.0 == d.pc) {
            Some(e) => e.1 = e.1.min(o),
            None => others.push((&d.pc, o)),
        }
    }
    for (pc, o) in others {
        if o <= 1.0 && pick.is_none_or(|(_, b)| o < b) {
            pick = Some((pc, o));
        }
    }
    match pick {
        Some((pc, o)) => Seen::On { pc: pc.to_string(), off: o },
        None => Seen::Away,
    }
}

/// 到一组记录点的最小偏差：左右每 14°、上下每 12° 算 1。没有可用的点返回 None。
fn dev(x: f32, y: f32, at: &[(f32, f32)]) -> Option<f32> {
    let mut best = f32::INFINITY;
    for p in at {
        if p.0.is_finite() && p.1.is_finite() {
            best = best.min(((x - p.0).abs() / SIDE).max((y - p.1).abs() / UP));
        }
    }
    best.is_finite().then_some(best)
}

/// 这台电脑在这个摄像头下记录过的方向里的最小偏差。
fn recorded(x: f32, y: f32, pc: &str, device: &str, dirs: &[Dir]) -> Option<f32> {
    let mut best: Option<f32> = None;
    for d in dirs {
        if d.pc == pc && d.device == device {
            if let Some(o) = dev(x, y, &d.at) {
                best = Some(best.map_or(o, |b| b.min(o)));
            }
        }
    }
    best
}

/// 判断结果 → 报告里的眼。
pub fn eye(s: &Seen, me: &str) -> Eye {
    match s {
        Seen::Nobody => Eye::Nobody,
        Seen::Away => Eye::Away,
        Seen::On { pc, off } if pc == me => Eye::Own { off: *off },
        Seen::On { pc, .. } => Eye::Other { pc: pc.clone() },
    }
}

/// 最近 1 秒内最多 3 帧的多数。
#[derive(Default)]
pub struct Smooth {
    frames: Vec<(Duration, Seen)>,
}

/// 比较结论只看种类和 pc，不看 off。
fn same(a: &Seen, b: &Seen) -> bool {
    match (a, b) {
        (Seen::On { pc: x, .. }, Seen::On { pc: y, .. }) => x == y,
        _ => std::mem::discriminant(a) == std::mem::discriminant(b),
    }
}

impl Smooth {
    pub fn push(&mut self, now: Duration, s: Seen) -> Seen {
        // 时间倒退时丢掉 now 之后的帧
        self.frames.retain(|(t, _)| *t <= now);
        self.frames.push((now, s));
        self.frames.retain(|(t, _)| now - *t <= LAST);
        if self.frames.len() > VOTES {
            let n = self.frames.len() - VOTES;
            self.frames.drain(..n);
        }
        // 从最新一帧往旧数；票数相同时留下的是更新的那帧
        let mut best = self.frames.len() - 1;
        let mut count = 0;
        for i in (0..self.frames.len()).rev() {
            let c = self.frames.iter().filter(|(_, x)| same(x, &self.frames[i].1)).count();
            if c > count {
                count = c;
                best = i;
            }
        }
        self.frames[best].1.clone()
    }
}

/// 一次记录失败的原因。
#[derive(Clone, Debug, PartialEq)]
pub enum Fail {
    /// 看到脸的帧不到七成
    FewFaces,
    /// 整段不到 8 帧：电脑太忙，没看够
    FewFrames,
    /// 左右或上下的标准差超过 6°
    Moving,
    /// 和这台已记录的方向太近
    Near(String),
    /// 本机没记录过方向，而新方向落在本机的 ±20° 内
    NearSelf,
    /// 两轮看的方向差得太多
    Apart,
}

/// 一次记录的状态。
#[derive(Clone, Debug, PartialEq)]
pub enum Rec {
    Wait,
    Hold,
    Back,
    Done(Vec<(f32, f32)>),
    Failed(Fail),
}

/// 录一台电脑的一个方向。
pub struct Recorder {
    pc: String,
    start: Duration,
    /// 已经验过几轮：0 或 1
    round: usize,
    /// 这一轮采到的帧，None = 没看到脸
    frames: Vec<Option<(f32, f32)>>,
    /// 第一轮的中位方向
    first: Option<(f32, f32)>,
    /// 结束（Done 或 Failed）后一直返回它
    done: Option<Rec>,
}

impl Recorder {
    pub fn new(pc: &str, now: Duration) -> Recorder {
        Recorder { pc: pc.to_string(), start: now, round: 0, frames: Vec::new(), first: None, done: None }
    }

    pub fn push(&mut self, now: Duration, face: Option<(f32, f32)>, me: &str, device: &str, dirs: &[Dir]) -> Rec {
        if let Some(r) = &self.done {
            return r.clone();
        }
        let face = face.filter(|p| p.0.is_finite() && p.1.is_finite());
        // 时间只看 now 和开始时的差，帧不均匀也一样
        let at = now.saturating_sub(self.start);
        if self.round == 0 && at >= T2 {
            match steady(&self.frames).and_then(|m| clear(m, &self.pc, me, device, dirs)) {
                Ok(m) => {
                    self.first = Some(m);
                    self.round = 1;
                    self.frames.clear();
                }
                Err(f) => return self.finish(Rec::Failed(f)),
            }
        }
        if self.round == 1 && at >= T5 {
            // 先比两轮，再看是不是太接近：第二轮忘了转头时，要说“差得太多”，不是叫人搬屏幕
            let r = steady(&self.frames).and_then(|m| {
                let first = self.first.unwrap_or(m);
                if dev(m.0, m.1, &[first]).is_none_or(|o| o > APART) {
                    return Err(Fail::Apart);
                }
                clear(m, &self.pc, me, device, dirs).map(|m| vec![first, m])
            });
            return self.finish(r.map_or_else(Rec::Failed, Rec::Done));
        }
        if self.round == 0 {
            if at < T1 {
                return Rec::Wait;
            }
            self.frames.push(face);
            return Rec::Hold;
        }
        if at < T3 {
            Rec::Back
        } else if at < T4 {
            Rec::Wait
        } else {
            self.frames.push(face);
            Rec::Hold
        }
    }

    fn finish(&mut self, r: Rec) -> Rec {
        self.done = Some(r.clone());
        r
    }
}

/// 一轮采集够不够清楚、头有没有动。返回中位方向。
fn steady(frames: &[Option<(f32, f32)>]) -> Result<(f32, f32), Fail> {
    if frames.len() < FEW {
        return Err(Fail::FewFrames);
    }
    let seen: Vec<(f32, f32)> = frames.iter().flatten().copied().collect();
    // 看到脸的帧至少 70%
    if seen.len() * 10 < frames.len() * 7 {
        return Err(Fail::FewFaces);
    }
    // 头动得太多：左右或上下的标准差超过 6°
    if spread(&seen, |p| p.0) > STILL || spread(&seen, |p| p.1) > STILL {
        return Err(Fail::Moving);
    }
    Ok(middle(&seen))
}

/// 和别的电脑、和本机分不分得开。
fn clear((x, y): (f32, f32), pc: &str, me: &str, device: &str, dirs: &[Dir]) -> Result<(f32, f32), Fail> {
    // 和别的电脑已记录的方向太近：说出最近的那台
    let others = dirs.iter().filter(|d| d.pc != pc && d.device == device);
    let nearest = others.filter_map(|d| Some((dev(x, y, &d.at)?, d))).min_by(|a, b| a.0.total_cmp(&b.0));
    if let Some((_, d)) = nearest.filter(|n| n.0 <= 1.0) {
        return Err(Fail::Near(d.pc.clone()));
    }
    // 本机没记录过方向，新方向又落在本机的 ±20° 里
    if pc != me && recorded(x, y, me, device, dirs).is_none() && x.abs().max(y.abs()) / OWN <= 1.0 {
        return Err(Fail::NearSelf);
    }
    Ok((x, y))
}

/// 标准差（只看看到脸的帧）。
fn spread(v: &[(f32, f32)], f: impl Fn(&(f32, f32)) -> f32) -> f32 {
    let n = v.len() as f32;
    let mean = v.iter().map(|p| f(p)).sum::<f32>() / n;
    (v.iter().map(|p| (f(p) - mean).powi(2)).sum::<f32>() / n).sqrt()
}

/// 中位数。
fn middle(v: &[(f32, f32)]) -> (f32, f32) {
    fn one(mut a: Vec<f32>) -> f32 {
        a.sort_by(f32::total_cmp);
        let n = a.len();
        if n % 2 == 1 {
            a[n / 2]
        } else {
            (a[n / 2 - 1] + a[n / 2]) / 2.0
        }
    }
    (one(v.iter().map(|p| p.0).collect()), one(v.iter().map(|p| p.1).collect()))
}

/// add = 再加一块屏；否则替换旧方向。换过摄像头的旧方向一并去掉。
/// 改过的 `Dir` 一律移到末尾。存完后不超过 `MAX_MACHINES` 条：先删不在 `keep`（布局里的电脑和本机）里的，
/// 再从最前面删；刚存的不会被删。不在 `keep` 里的电脑，与新方向分不开的旧方向一并删掉：
/// 记录时没有拿它们比过，以后那台电脑加回布局，就会把两台认混。
pub fn store(dirs: &mut Vec<Dir>, pc: &str, device: &str, add: bool, at: Vec<(f32, f32)>, keep: &[String]) {
    let mut at = at;
    trim(&mut at);
    if at.is_empty() {
        return;
    }
    for d in dirs.iter_mut().filter(|d| d.pc != pc && d.device == device && !keep.contains(&d.pc)) {
        d.at.retain(|p| dev(p.0, p.1, &at).is_none_or(|o| o > 1.0));
    }
    dirs.retain(|d| !d.at.is_empty());
    // 这台原有的都取出来：换过摄像头的不要，手改配置造成的重复条目合成一条
    let mut all = Vec::new();
    dirs.retain(|d| {
        if d.pc == pc && d.device == device && add {
            all.extend(&d.at);
        }
        d.pc != pc
    });
    all.extend(at);
    trim(&mut all);
    dirs.push(Dir { pc: pc.to_string(), device: device.to_string(), at: all });
    let mut keep = keep.to_vec();
    keep.push(pc.to_string());
    cap_dirs(dirs, &keep);
}

/// 去掉坏点，只留最新的 `MAX_DIRS` 个。
fn trim(v: &mut Vec<(f32, f32)>) {
    v.retain(|p| p.0.is_finite() && p.1.is_finite());
    if v.len() > MAX_DIRS {
        v.drain(..v.len() - MAX_DIRS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::MAX_MACHINES;
    use crate::gaze::Dir;
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn d(pc: &str, device: &str, at: &[(f32, f32)]) -> Dir {
        Dir { pc: pc.into(), device: device.into(), at: at.to_vec() }
    }

    fn on(pc: &str, off: f32) -> Seen {
        Seen::On { pc: pc.into(), off }
    }

    /// 断言正在看 `pc`，偏差约等于 `off`
    fn near(got: &Seen, pc: &str, off: f32) {
        match got {
            Seen::On { pc: p, off: o } if p == pc && (o - off).abs() < 1e-4 => {}
            _ => panic!("期望看 {pc}（偏差 {off}），实际 {got:?}"),
        }
    }

    /// 从 `from` 毫秒起、每 200 毫秒一帧，把 `frames` 全推完，返回最后一次结果
    fn feed(r: &mut Recorder, from: u64, frames: &[Option<(f32, f32)>], dirs: &[Dir]) -> Rec {
        let mut last = Rec::Wait;
        for (i, f) in frames.iter().enumerate() {
            last = r.push(ms(from + i as u64 * 200), *f, "me", "cam", dirs);
        }
        last
    }

    /// 两轮都每 200 毫秒给一帧，全合格，返回录完的结果
    fn both_rounds(pc: &str, dirs: &[Dir], f: (f32, f32)) -> Rec {
        let mut r = Recorder::new(pc, ms(0));
        let frames = vec![Some(f); 15];
        feed(&mut r, 2000, &frames, dirs);
        feed(&mut r, 9000, &frames, dirs);
        r.push(ms(12000), None, "me", "cam", dirs)
    }

    #[test]
    fn own_screen_needs_no_recording() {
        let j = |f| judge(f, "me", "cam", &[]);
        assert_eq!(j(Some((0.0, 0.0))), on("me", 0.0));
        assert_eq!(j(Some((-20.0, 0.0))), on("me", 1.0));
        assert_eq!(j(Some((0.0, 20.0))), on("me", 1.0));
        assert_eq!(j(Some((20.0, 20.0))), on("me", 1.0));
        assert_eq!(j(Some((20.1, 0.0))), Seen::Away);
        assert_eq!(j(Some((0.0, -20.1))), Seen::Away);
        assert_eq!(j(None), Seen::Nobody);
        near(&j(Some((10.0, -5.0))), "me", 0.5);
        assert_eq!(eye(&on("me", 0.5), "me"), Eye::Own { off: 0.5 });
        assert_eq!(eye(&on("b", 0.5), "me"), Eye::Other { pc: "b".into() });
        assert_eq!(eye(&Seen::Away, "me"), Eye::Away);
        assert_eq!(eye(&Seen::Nobody, "me"), Eye::Nobody);
    }

    #[test]
    fn recorded_direction_matches_nearest() {
        let b = [d("b", "cam", &[(-44.0, -8.0), (-34.0, -7.0)])];
        let j = |f| judge(Some(f), "me", "cam", &b);
        near(&j((-39.0, -8.0)), "b", 5.0 / 14.0);
        near(&j((-58.0, -8.0)), "b", 1.0);
        assert_eq!(j((-58.1, -8.0)), Seen::Away);
        assert_eq!(j((-36.0, 19.0)), Seen::Away);
        // 两个方向里取最近的：到 (-44,-8) 是 6/14，到 (-34,-7) 是 16/14
        near(&j((-50.0, -8.0)), "b", 6.0 / 14.0);
        // 加上 c 以后 (-54,-8) 离 c 更近：6/14 < 10/14
        let bc = [d("b", "cam", &[(-44.0, -8.0), (-34.0, -7.0)]), d("c", "cam", &[(-60.0, -8.0)])];
        near(&judge(Some((-54.0, -8.0)), "me", "cam", &bc), "c", 6.0 / 14.0);
    }

    #[test]
    fn own_recording_replaces_the_default_rule() {
        let dirs = [d("me", "cam", &[(30.0, 0.0)])];
        assert_eq!(judge(Some((0.0, 0.0)), "me", "cam", &dirs), Seen::Away);
        near(&judge(Some((30.0, 0.0)), "me", "cam", &dirs), "me", 0.0);
        near(&judge(Some((16.0, 0.0)), "me", "cam", &dirs), "me", 1.0);
        assert_eq!(judge(Some((15.9, 0.0)), "me", "cam", &dirs), Seen::Away);
    }

    #[test]
    fn overlapping_own_and_recorded_takes_smaller() {
        let dirs = [d("b", "cam", &[(25.0, 0.0)])];
        near(&judge(Some((14.0, 0.0)), "me", "cam", &dirs), "me", 0.7);
        near(&judge(Some((16.0, 0.0)), "me", "cam", &dirs), "b", 9.0 / 14.0);
    }

    #[test]
    fn other_camera_is_ignored() {
        let dirs = [d("b", "old", &[(-44.0, -8.0)])];
        assert_eq!(judge(Some((-44.0, -8.0)), "me", "cam", &dirs), Seen::Away);
        // 本机 device 不同的方向当没记录过，仍按 ±20°
        let own_old = [d("me", "old", &[(30.0, 0.0)])];
        near(&judge(Some((0.0, 0.0)), "me", "cam", &own_old), "me", 0.0);
        // at 为空的条目忽略
        let empty = [d("b", "cam", &[]), d("me", "cam", &[])];
        assert_eq!(judge(Some((-44.0, -8.0)), "me", "cam", &empty), Seen::Away);
        near(&judge(Some((0.0, 0.0)), "me", "cam", &empty), "me", 0.0);
    }

    #[test]
    fn smoothing_uses_last_second() {
        // A、A、Away → A；返回最近一帧同类结论的 off
        let mut s = Smooth::default();
        s.push(ms(0), on("a", 0.1));
        s.push(ms(200), on("a", 0.2));
        assert_eq!(s.push(ms(400), Seen::Away), on("a", 0.2));
        // A、Away、Away → Away
        let mut s = Smooth::default();
        s.push(ms(0), on("a", 0.1));
        s.push(ms(200), Seen::Away);
        assert_eq!(s.push(ms(400), Seen::Away), Seen::Away);
        // A、B、Away 各一帧，没有多数，取最新
        let mut s = Smooth::default();
        s.push(ms(0), on("a", 0.1));
        s.push(ms(200), on("b", 0.2));
        assert_eq!(s.push(ms(400), Seen::Away), Seen::Away);
        // 正好 1 秒的旧帧还算在内
        let mut s = Smooth::default();
        s.push(ms(0), on("a", 0.1));
        s.push(ms(200), on("a", 0.2));
        assert_eq!(s.push(ms(1000), on("b", 0.3)), on("a", 0.2));
        // 1.1 秒前的旧帧不参与
        let mut s = Smooth::default();
        s.push(ms(0), on("a", 0.1));
        s.push(ms(200), on("a", 0.2));
        assert_eq!(s.push(ms(1100), on("b", 0.3)), on("b", 0.3));
        // 只看最近 3 帧
        let mut s = Smooth::default();
        s.push(ms(0), on("a", 0.1));
        s.push(ms(200), Seen::Away);
        s.push(ms(400), Seen::Away);
        assert_eq!(s.push(ms(600), on("a", 0.2)), Seen::Away);
    }

    #[test]
    fn recording_takes_two_rounds() {
        let mut r = Recorder::new("b", ms(0));
        for i in 0..=60u64 {
            let at = i * 200;
            let face = if at < 6000 { (-44.0, -8.0) } else { (-34.0, -7.0) };
            let got = r.push(ms(at), Some(face), "me", "cam", &[]);
            let want = if at < 2000 {
                Rec::Wait
            } else if at < 5000 {
                Rec::Hold
            } else if at < 7000 {
                Rec::Back
            } else if at < 9000 {
                Rec::Wait
            } else if at < 12000 {
                Rec::Hold
            } else {
                Rec::Done(vec![(-44.0, -8.0), (-34.0, -7.0)])
            };
            assert_eq!(got, want, "{at} 毫秒");
        }
    }

    #[test]
    fn bad_recordings() {
        // Hold 期间 40% 的帧没看到脸 → FewFaces
        let frames: Vec<_> = (0..15).map(|i| (i % 5 < 3).then_some((-44.0, -8.0))).collect();
        let mut r = Recorder::new("b", ms(0));
        assert_eq!(feed(&mut r, 2000, &frames, &[]), Rec::Hold, "采集期间一直是 Hold");
        assert_eq!(r.push(ms(5000), Some((-44.0, -8.0)), "me", "cam", &[]), Rec::Failed(Fail::FewFaces));

        // 整段少于 8 帧 → FewFrames
        let mut r = Recorder::new("b", ms(0));
        assert_eq!(feed(&mut r, 2000, &vec![Some((-44.0, -8.0)); 7], &[]), Rec::Hold);
        assert_eq!(r.push(ms(5000), None, "me", "cam", &[]), Rec::Failed(Fail::FewFrames));

        // 左右在 -44±10 之间交替 → Moving；一次不合格就立即失败，不等第二轮
        let frames: Vec<_> = (0..15).map(|i| Some(if i % 2 == 0 { (-54.0, -8.0) } else { (-34.0, -8.0) })).collect();
        let mut r = Recorder::new("b", ms(0));
        assert_eq!(feed(&mut r, 2000, &frames, &[]), Rec::Hold);
        let end = r.push(ms(5000), None, "me", "cam", &[]);
        assert_eq!(end, Rec::Failed(Fail::Moving));
        assert_eq!(r.push(ms(9000), Some((-34.0, -7.0)), "me", "cam", &[]), end, "失败后结果不变");

        // 上下在 -8±10 之间交替也是 Moving
        let frames: Vec<_> = (0..15).map(|i| Some(if i % 2 == 0 { (-44.0, -18.0) } else { (-44.0, 2.0) })).collect();
        let mut r = Recorder::new("b", ms(0));
        feed(&mut r, 2000, &frames, &[]);
        assert_eq!(r.push(ms(5000), None, "me", "cam", &[]), Rec::Failed(Fail::Moving));

        // 离已记录的 c 偏差 ≤ 1 → Near("c")
        let dirs = [d("c", "cam", &[(10.0, 0.0)])];
        assert_eq!(both_rounds("b", &dirs, (24.0, 0.0)), Rec::Failed(Fail::Near("c".into())));
        // 偏差 14.1/14 > 1 就不算 Near
        assert_eq!(both_rounds("b", &dirs, (24.1, 0.0)), Rec::Done(vec![(24.1, 0.0); 2]));
        // 别的摄像头下 c 的旧方向不算
        let dirs = [d("c", "old", &[(10.0, 0.0)])];
        assert_eq!(both_rounds("b", &dirs, (24.0, 0.0)), Rec::Done(vec![(24.0, 0.0); 2]));

        // 目标不是 me、me 没记录过、方向在 ±20° 里 → NearSelf
        assert_eq!(both_rounds("b", &[], (10.0, 0.0)), Rec::Failed(Fail::NearSelf));
        // 目标是 me 时 (10,0) 可以
        assert_eq!(both_rounds("me", &[], (10.0, 0.0)), Rec::Done(vec![(10.0, 0.0); 2]));
        // me 记录过方向，就不再按 ±20° 拦
        let dirs = [d("me", "cam", &[(30.0, 0.0)])];
        assert_eq!(both_rounds("b", &dirs, (10.0, 0.0)), Rec::Done(vec![(10.0, 0.0); 2]));
        // 与目标自己的旧方向接近不算失败
        let dirs = [d("b", "cam", &[(-44.0, -8.0)])];
        assert_eq!(both_rounds("b", &dirs, (-44.0, -8.0)), Rec::Done(vec![(-44.0, -8.0); 2]));
    }

    #[test]
    fn failed_rerecord_keeps_old() {
        let mut dirs = vec![d("b", "cam", &[(-44.0, -8.0)])];
        let old = dirs.clone();
        // 这次重录没看到脸
        let mut r = Recorder::new("b", ms(0));
        feed(&mut r, 2000, &vec![None; 15], &dirs);
        assert_eq!(r.push(ms(12000), None, "me", "cam", &dirs), Rec::Failed(Fail::FewFaces));
        // 失败不调用 store，旧方向不变
        assert_eq!(dirs, old);
        // store(add = false) 才替换
        store(&mut dirs, "b", "cam", false, vec![(-34.0, -7.0)], &[]);
        assert_eq!(dirs[0].at, [(-34.0, -7.0)]);
        // 成功时 Done 里的两个点交给 store，替换旧方向
        let done = both_rounds("b", &dirs, (-30.0, -5.0));
        match done {
            Rec::Done(at) => store(&mut dirs, "b", "cam", false, at, &[]),
            other => panic!("应录成：{other:?}"),
        }
        assert_eq!(dirs[0].at, [(-30.0, -5.0), (-30.0, -5.0)]);
    }

    #[test]
    fn store_limits() {
        // 都在布局里，方向近也不删
        let keep = ["a", "b", "c"].map(String::from);
        // add 五次后仍 ≤ 8 个，丢最早的
        let mut dirs = vec![];
        store(&mut dirs, "a", "cam", false, vec![(0.0, 0.0), (1.0, 0.0), (2.0, 0.0), (3.0, 0.0)], &keep);
        for i in 4..9 {
            store(&mut dirs, "a", "cam", true, vec![(i as f32, 0.0)], &keep);
        }
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].at.len(), 8);
        assert_eq!(dirs[0].at.first(), Some(&(1.0, 0.0)));
        assert_eq!(dirs[0].at.last(), Some(&(8.0, 0.0)));

        // 换 device 后只剩新的
        let mut dirs = vec![d("a", "old", &[(1.0, 1.0)]), d("b", "old", &[(2.0, 2.0)])];
        store(&mut dirs, "a", "cam", true, vec![(5.0, 5.0)], &keep);
        let got: Vec<(&str, &str)> = dirs.iter().map(|x| (x.pc.as_str(), x.device.as_str())).collect();
        assert_eq!(got, [("b", "old"), ("a", "cam")]);

        // 重录的排到最后
        let mut dirs = vec![d("a", "cam", &[(1.0, 0.0)]), d("b", "cam", &[(2.0, 0.0)]), d("c", "cam", &[(3.0, 0.0)])];
        store(&mut dirs, "a", "cam", false, vec![(4.0, 0.0)], &keep);
        let got: Vec<&str> = dirs.iter().map(|x| x.pc.as_str()).collect();
        assert_eq!(got, ["b", "c", "a"]);

        // 第 17 台存入后仍是 16 条，丢最前面的，刚存的在最后
        let mut dirs: Vec<Dir> = (0..16).map(|i| d(&format!("k{i}"), "cam", &[(i as f32, 0.0)])).collect();
        store(&mut dirs, "new", "cam", false, vec![(99.0, 0.0)], &keep);
        assert_eq!(dirs.len(), MAX_MACHINES);
        assert_eq!(dirs.first().map(|x| x.pc.as_str()), Some("k1"));
        assert_eq!(dirs.last().map(|x| x.pc.as_str()), Some("new"));

        // at 为空时不做任何事
        let before = dirs.clone();
        store(&mut dirs, "new", "cam", false, vec![], &keep);
        store(&mut dirs, "zz", "cam", true, vec![], &keep);
        assert_eq!(dirs, before);
    }

    #[test]
    fn bad_angles_are_nobody() {
        for f in [(f32::NAN, 0.0), (0.0, f32::NAN), (f32::INFINITY, 0.0), (0.0, f32::NEG_INFINITY)] {
            assert_eq!(judge(Some(f), "me", "cam", &[]), Seen::Nobody, "{f:?}");
        }
        let dirs = [d("b", "cam", &[(-44.0, -8.0)])];
        assert_eq!(judge(Some((f32::NAN, f32::NAN)), "me", "cam", &dirs), Seen::Nobody);
        // 记录时非有限的角度当没看到脸
        let mut r = Recorder::new("b", ms(0));
        assert_eq!(feed(&mut r, 2000, &vec![Some((f32::NAN, 0.0)); 15], &[]), Rec::Hold);
        assert_eq!(r.push(ms(5000), None, "me", "cam", &[]), Rec::Failed(Fail::FewFaces));
    }

    #[test]
    fn clock_going_back_is_fine() {
        // Smooth：时间倒退时丢掉 now 之后的旧帧
        let mut s = Smooth::default();
        s.push(ms(1000), on("a", 0.1));
        s.push(ms(800), on("a", 0.1));
        assert_eq!(s.push(ms(600), Seen::Away), Seen::Away);
        // 之后照常
        assert_eq!(s.push(ms(1600), on("b", 0.2)), on("b", 0.2));
        // 大幅倒退也不崩
        let mut s = Smooth::default();
        s.push(ms(5000), on("a", 0.1));
        let _ = s.push(ms(0), on("b", 0.2));
        let _ = s.push(ms(0), Seen::Nobody);
        // Recorder：now 早于开始时按 0 算，不崩
        let mut r = Recorder::new("b", ms(1000));
        assert_eq!(r.push(ms(0), Some((-44.0, -8.0)), "me", "cam", &[]), Rec::Wait);
        assert_eq!(r.push(ms(3000), Some((-44.0, -8.0)), "me", "cam", &[]), Rec::Hold);
        assert_eq!(r.push(ms(1500), Some((-44.0, -8.0)), "me", "cam", &[]), Rec::Wait);
        assert_eq!(r.push(ms(3100), Some((-34.0, -7.0)), "me", "cam", &[]), Rec::Hold);
    }

    #[test]
    fn tie_goes_to_own_screen() {
        // 本机 10/20 = 0.5 与 b 的 7/14 = 0.5 相等 → 本机
        let dirs = [d("b", "cam", &[(17.0, 0.0)])];
        assert_eq!(judge(Some((10.0, 0.0)), "me", "cam", &dirs), on("me", 0.5));
        // 本机记录过方向时，与别的电脑相等仍本机优先
        let dirs = [d("b", "cam", &[(24.0, 0.0)]), d("me", "cam", &[(10.0, 0.0)])];
        assert_eq!(judge(Some((17.0, 0.0)), "me", "cam", &dirs), on("me", 0.5));
        // 两台别的电脑相等 → dirs 里靠前的
        let dirs = [d("b", "cam", &[(31.0, 0.0)]), d("c", "cam", &[(31.0, 0.0)])];
        assert_eq!(judge(Some((45.0, 0.0)), "me", "cam", &dirs), on("b", 1.0));
    }

    #[test]
    fn store_moves_updated_to_the_end() {
        // 都在布局里，方向近也不删
        let keep = ["a", "b", "c"].map(String::from);
        // 再加一块屏，改过的也排到最后
        let mut dirs = vec![d("a", "cam", &[(1.0, 0.0)]), d("b", "cam", &[(2.0, 0.0)])];
        store(&mut dirs, "a", "cam", true, vec![(3.0, 0.0)], &keep);
        let got: Vec<&str> = dirs.iter().map(|x| x.pc.as_str()).collect();
        assert_eq!(got, ["b", "a"]);
        assert_eq!(dirs[1].at, [(1.0, 0.0), (3.0, 0.0)]);
        // 重录（替换）也一样
        let mut dirs = vec![d("a", "cam", &[(1.0, 0.0)]), d("b", "cam", &[(2.0, 0.0)])];
        store(&mut dirs, "a", "cam", false, vec![(4.0, 0.0)], &keep);
        let got: Vec<&str> = dirs.iter().map(|x| x.pc.as_str()).collect();
        assert_eq!(got, ["b", "a"]);
        assert_eq!(dirs[1].at, [(4.0, 0.0)]);
    }

    #[test]
    fn recorder_keeps_its_result() {
        let mut r = Recorder::new("b", ms(0));
        let frames = vec![Some((-44.0, -8.0)); 15];
        feed(&mut r, 2000, &frames, &[]);
        feed(&mut r, 9000, &vec![Some((-34.0, -7.0)); 15], &[]);
        let end = r.push(ms(12000), None, "me", "cam", &[]);
        assert_eq!(end, Rec::Done(vec![(-44.0, -8.0), (-34.0, -7.0)]));
        // 结束后再 push，继续返回同样的结果
        assert_eq!(r.push(ms(12100), Some((0.0, 0.0)), "me", "cam", &[]), end);
        assert_eq!(r.push(ms(20000), None, "me", "cam", &[]), end);
        // 失败后也一样
        let mut r = Recorder::new("b", ms(0));
        feed(&mut r, 2000, &vec![None; 15], &[]);
        let end = r.push(ms(5000), None, "me", "cam", &[]);
        assert_eq!(end, Rec::Failed(Fail::FewFaces));
        assert_eq!(r.push(ms(6000), Some((-44.0, -8.0)), "me", "cam", &[]), end);
        assert_eq!(r.push(ms(13000), Some((-44.0, -8.0)), "me", "cam", &[]), end);
    }

    #[test]
    fn uneven_frames_follow_the_clock() {
        let mut r = Recorder::new("b", ms(0));
        // 2 秒前一帧：还在等
        assert_eq!(r.push(ms(1900), Some((-44.0, -8.0)), "me", "cam", &[]), Rec::Wait);
        // 第一轮：间隔不均匀，但都在 2–5 秒内
        for at in [2000u64, 2200, 2700, 3100, 3500, 3900, 4400, 4700, 4999] {
            assert_eq!(r.push(ms(at), Some((-44.0, -8.0)), "me", "cam", &[]), Rec::Hold, "{at}");
        }
        // 5 秒后按时间进 Back
        assert_eq!(r.push(ms(5100), None, "me", "cam", &[]), Rec::Back);
        // 中间停了 4 秒：没推帧的 Back 和 Wait 也照样过去
        assert_eq!(r.push(ms(9100), Some((-34.0, -7.0)), "me", "cam", &[]), Rec::Hold);
        for at in [9300u64, 9800, 10200, 10600, 11000, 11400, 11700, 11999] {
            assert_eq!(r.push(ms(at), Some((-34.0, -7.0)), "me", "cam", &[]), Rec::Hold, "{at}");
        }
        assert_eq!(r.push(ms(12100), None, "me", "cam", &[]), Rec::Done(vec![(-44.0, -8.0), (-34.0, -7.0)]));

        // 中间停了几秒、第二轮一帧没收到 → 按时间判为 FewFrames
        let mut r = Recorder::new("b", ms(0));
        feed(&mut r, 2000, &vec![Some((-44.0, -8.0)); 15], &[]);
        assert_eq!(r.push(ms(13000), Some((-34.0, -7.0)), "me", "cam", &[]), Rec::Failed(Fail::FewFrames));
    }

    #[test]
    fn nearest_point_wins() {
        // 到 (-44,-8) 是 6/14，到 (-34,-7) 是 16/14：取小的
        let dirs = [d("b", "cam", &[(-44.0, -8.0), (-34.0, -7.0)])];
        near(&judge(Some((-50.0, -8.0)), "me", "cam", &dirs), "b", 6.0 / 14.0);
        // 横向差和纵向差取大的那个
        let dirs = [d("b", "cam", &[(20.0, 0.0)])];
        near(&judge(Some((20.0, 6.0)), "me", "cam", &dirs), "b", 0.5);
        near(&judge(Some((20.0, -6.0)), "me", "cam", &dirs), "b", 0.5);
    }

    #[test]
    fn recorded_direction_boundaries() {
        let v = [d("v", "cam", &[(30.0, 0.0)])];
        let w = [d("w", "cam", &[(-30.0, 0.0)])];
        // 左右 ±14 度正好算在内，再多一点就不算
        near(&judge(Some((44.0, 0.0)), "me", "cam", &v), "v", 1.0);
        assert_eq!(judge(Some((44.1, 0.0)), "me", "cam", &v), Seen::Away);
        near(&judge(Some((-44.0, 0.0)), "me", "cam", &w), "w", 1.0);
        assert_eq!(judge(Some((-44.1, 0.0)), "me", "cam", &w), Seen::Away);
        // 上下 ±12 度
        near(&judge(Some((30.0, 12.0)), "me", "cam", &v), "v", 1.0);
        assert_eq!(judge(Some((30.0, 12.1)), "me", "cam", &v), Seen::Away);
        near(&judge(Some((30.0, -12.0)), "me", "cam", &v), "v", 1.0);
        assert_eq!(judge(Some((30.0, -12.1)), "me", "cam", &v), Seen::Away);
    }

    #[test]
    fn median_ignores_outliers() {
        let mut r = Recorder::new("b", ms(0));
        // 第一轮 9 帧：7 帧在 (-44,-8)，2 帧偏到 (-50,-8)；标准差约 2.5，合格
        let mut frames: Vec<Option<(f32, f32)>> = vec![Some((-50.0, -8.0)); 2];
        frames.extend(vec![Some((-44.0, -8.0)); 7]);
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(r.push(ms(2000 + i as u64 * 300), *f, "me", "cam", &[]), Rec::Hold);
        }
        // 第二轮 9 帧：7 帧在 (-34,-7)，2 帧偏到 (-40,-7)
        let mut frames: Vec<Option<(f32, f32)>> = vec![Some((-40.0, -7.0)); 2];
        frames.extend(vec![Some((-34.0, -7.0)); 7]);
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(r.push(ms(9000 + i as u64 * 300), *f, "me", "cam", &[]), Rec::Hold);
        }
        assert_eq!(
            r.push(ms(12000), None, "me", "cam", &[]),
            Rec::Done(vec![(-44.0, -8.0), (-34.0, -7.0)]),
            "每轮取中位数，不取平均数"
        );
    }

    #[test]
    fn seventy_percent_is_enough() {
        // 10 帧里 3 帧没脸 → 70%，正好合格
        let mut r = Recorder::new("b", ms(0));
        let frames: Vec<_> = (0..10).map(|i| (i >= 3).then_some((-44.0, -8.0))).collect();
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(r.push(ms(2000 + i as u64 * 300), *f, "me", "cam", &[]), Rec::Hold);
        }
        let frames: Vec<_> = (0..10).map(|i| (i >= 3).then_some((-34.0, -7.0))).collect();
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(r.push(ms(9000 + i as u64 * 300), *f, "me", "cam", &[]), Rec::Hold);
        }
        assert_eq!(r.push(ms(12000), None, "me", "cam", &[]), Rec::Done(vec![(-44.0, -8.0), (-34.0, -7.0)]));

        // 10 帧里 4 帧没脸 → 60%，不够
        let mut r = Recorder::new("b", ms(0));
        let frames: Vec<_> = (0..10).map(|i| (i >= 4).then_some((-44.0, -8.0))).collect();
        for (i, f) in frames.iter().enumerate() {
            r.push(ms(2000 + i as u64 * 300), *f, "me", "cam", &[]);
        }
        assert_eq!(r.push(ms(5000), None, "me", "cam", &[]), Rec::Failed(Fail::FewFaces));

        // 正好 8 帧可以
        let mut r = Recorder::new("b", ms(0));
        for i in 0..8u64 {
            r.push(ms(2000 + i * 300), Some((-44.0, -8.0)), "me", "cam", &[]);
        }
        for i in 0..8u64 {
            r.push(ms(9000 + i * 300), Some((-34.0, -7.0)), "me", "cam", &[]);
        }
        assert_eq!(r.push(ms(12000), None, "me", "cam", &[]), Rec::Done(vec![(-44.0, -8.0), (-34.0, -7.0)]));
    }

    #[test]
    fn six_degrees_is_the_limit() {
        // 交替 ±5 度：标准差约 5，合格；±7 度：约 7，不合格
        let swing = |x: f32, y: f32| {
            let mut r = Recorder::new("b", ms(0));
            let frames: Vec<_> = (0..15).map(|i| if i % 2 == 0 { 1.0 } else { -1.0 }).map(|k| Some((-44.0 + k * x, -8.0 + k * y))).collect();
            feed(&mut r, 2000, &frames, &[]);
            r.push(ms(5000), None, "me", "cam", &[])
        };
        assert_eq!((swing(5.0, 0.0), swing(0.0, 5.0)), (Rec::Back, Rec::Back));
        assert_eq!((swing(7.0, 0.0), swing(0.0, 7.0)), (Rec::Failed(Fail::Moving), Rec::Failed(Fail::Moving)));
    }

    #[test]
    fn even_number_of_frames_takes_the_middle() {
        assert_eq!(middle(&[(4.0, 9.0), (1.0, 3.0), (2.0, 5.0), (30.0, -1.0)]), (3.0, 4.0));
    }

    #[test]
    fn too_near_names_the_nearest() {
        let dirs = [d("c1", "cam", &[(-31.0, 0.0)]), d("c2", "cam", &[(-44.0, 0.0)])];
        assert_eq!(both_rounds("b", &dirs, (-44.0, 0.0)), Rec::Failed(Fail::Near("c2".into())));
        // 既离 c 近，又在本机 ±20° 里：先说 c
        let dirs = [d("c", "cam", &[(10.0, 0.0)])];
        assert_eq!(both_rounds("b", &dirs, (15.0, 0.0)), Rec::Failed(Fail::Near("c".into())));
        // 本机记录过，离本机近也不行
        let dirs = [d("me", "cam", &[(0.0, 0.0)])];
        assert_eq!(both_rounds("b", &dirs, (10.0, 0.0)), Rec::Failed(Fail::Near("me".into())));
    }

    #[test]
    fn duplicate_entries_act_as_one() {
        // 都在布局里，方向近也不删
        let keep = ["a", "b", "c"].map(String::from);
        for me in ["me", "b"] {
            let dirs = [d("b", "cam", &[(40.0, 0.0)]), d("b", "cam", &[(33.0, 0.0)])];
            near(&judge(Some((33.0, 0.0)), me, "cam", &dirs), "b", 0.0);
            let dirs = [d("b", "cam", &[(33.0, 0.0)]), d("b", "cam", &[(40.0, 0.0)])];
            near(&judge(Some((33.0, 0.0)), me, "cam", &dirs), "b", 0.0);
        }
        let two = vec![d("b", "cam", &[(1.0, 0.0)]), d("c", "cam", &[(2.0, 0.0)]), d("b", "cam", &[(3.0, 0.0)])];
        let mut dirs = two.clone();
        store(&mut dirs, "b", "cam", false, vec![(4.0, 0.0)], &keep);
        assert_eq!(dirs, [d("c", "cam", &[(2.0, 0.0)]), d("b", "cam", &[(4.0, 0.0)])]);
        let mut dirs = two;
        store(&mut dirs, "b", "cam", true, vec![(4.0, 0.0)], &keep);
        assert_eq!(dirs[1], d("b", "cam", &[(1.0, 0.0), (3.0, 0.0), (4.0, 0.0)]));
    }

    #[test]
    fn bad_points_are_never_stored() {
        let mut dirs = vec![];
        store(&mut dirs, "b", "cam", false, vec![(f32::NAN, 0.0), (0.0, f32::INFINITY)], &[]);
        assert!(dirs.is_empty());
        store(&mut dirs, "b", "cam", false, vec![(f32::NAN, 0.0), (5.0, 1.0)], &[]);
        assert_eq!(dirs, [d("b", "cam", &[(5.0, 1.0)])]);
    }

    /// 两轮分别看着 a、b，返回结果
    fn two_rounds(a: (f32, f32), b: (f32, f32)) -> Rec {
        let mut r = Recorder::new("b", ms(0));
        let mut last = Rec::Wait;
        for i in 0..=60 {
            let t = i * 200;
            last = r.push(ms(t), Some(if t < 7000 { a } else { b }), "me", "cam", &[]);
        }
        last
    }

    #[test]
    fn two_rounds_must_agree() {
        let a = (-60.0, -8.0);
        for ok in [(-50.0, -8.0), (-32.0, -8.0), (-60.0, 16.0), (-60.0, -32.0), (-88.0, -8.0)] {
            assert_eq!(two_rounds(a, ok), Rec::Done(vec![a, ok]), "{ok:?}");
        }
        for bad in [(-31.9, -8.0), (-60.0, 16.1), (60.0, -8.0), (-88.1, -8.0)] {
            assert_eq!(two_rounds(a, bad), Rec::Failed(Fail::Apart), "{bad:?}");
        }
    }

    #[test]
    fn forgetting_to_turn_back_says_apart() {
        // 第一轮看 b，第二轮忘了转头，看着本机：本机录没录过都要说两次差得太多
        let me = vec![Dir { pc: "me".into(), device: "cam".into(), at: vec![(0.0, 0.0)] }];
        for dirs in [vec![], me] {
            let mut r = Recorder::new("b", ms(0));
            let mut last = Rec::Wait;
            for i in 0..=60 {
                let t = i * 200;
                last = r.push(ms(t), Some(if t < 7000 { (-45.0, -8.0) } else { (0.0, 0.0) }), "me", "cam", &dirs);
            }
            assert_eq!(last, Rec::Failed(Fail::Apart));
        }
        // 第二轮离第一轮不远，但进了本机的范围：还是说太接近
        assert_eq!(two_rounds((-30.0, 0.0), (-10.0, 0.0)), Rec::Failed(Fail::NearSelf));
    }

    #[test]
    fn storing_removes_clashing_directions_of_removed_pcs() {
        let d = |pc: &str, device: &str, at: &[(f32, f32)]| Dir { pc: pc.into(), device: device.into(), at: at.to_vec() };
        let mut dirs = vec![
            d("gone", "cam", &[(-45.0, 0.0), (60.0, 0.0)]),
            d("gone2", "cam", &[(-40.0, 0.0)]),
            d("gone3", "other", &[(-45.0, 0.0)]),
            d("c", "cam", &[(-45.0, 0.0)]),
        ];
        store(&mut dirs, "b", "cam", false, vec![(-44.0, 0.0), (-46.0, 0.0)], &["b".into(), "c".into()]);
        // 分不开的旧方向删掉；别的摄像头的、布局里的不动
        assert_eq!(dirs, [
            d("gone", "cam", &[(60.0, 0.0)]),
            d("gone3", "other", &[(-45.0, 0.0)]),
            d("c", "cam", &[(-45.0, 0.0)]),
            d("b", "cam", &[(-44.0, 0.0), (-46.0, 0.0)]),
        ]);
    }

    #[test]
    fn a_just_stored_pc_is_never_dropped() {
        let mut dirs: Vec<Dir> = (0..16).map(|i| Dir { pc: format!("p{i}"), device: "cam".into(), at: vec![(i as f32 * 20.0, 0.0)] }).collect();
        let keep: Vec<String> = (0..16).map(|i| format!("p{i}")).collect();
        store(&mut dirs, "new", "cam", false, vec![(-99.0, 0.0)], &keep);
        assert_eq!(dirs.len(), 16);
        assert!(dirs[0].pc == "p1" && dirs[15].pc == "new");
    }

    #[test]
    fn removed_pcs_are_not_judged_but_kept() {
        let d = |pc: &str, x: f32| Dir { pc: pc.into(), device: "cam".into(), at: vec![(x, 0.0)] };
        let dirs = vec![d("gone", -45.0), d("b", 45.0), d("me", 0.0)];
        let used = in_use(&dirs, "me", &["b".into()]);
        assert_eq!(used.iter().map(|d| d.pc.as_str()).collect::<Vec<_>>(), ["b", "me"]);
        assert_eq!(judge(Some((-45.0, 0.0)), "me", "cam", &used), Seen::Away);
        assert_eq!(judge(Some((-45.0, 0.0)), "me", "cam", &dirs), Seen::On { pc: "gone".into(), off: 0.0 });
        assert_eq!(in_use(&dirs, "me", &[]).len(), 1, "没连上主控时只留本机的");
    }

    #[test]
    fn full_store_drops_removed_pcs_first() {
        let mut dirs: Vec<Dir> = (0..16).map(|i| Dir { pc: format!("p{i}"), device: "cam".into(), at: vec![(i as f32, 0.0)] }).collect();
        // 只有 p5 不在布局里：它先走，最旧的 p0 留下
        let keep: Vec<String> = (0..16).filter(|i| *i != 5).map(|i| format!("p{i}")).collect();
        store(&mut dirs, "new", "cam", false, vec![(99.0, 0.0)], &keep);
        assert_eq!(dirs.len(), 16);
        assert!(dirs.iter().all(|d| d.pc != "p5") && dirs[0].pc == "p0" && dirs[15].pc == "new");
        // 都在布局里就删最旧的，刚存的不删
        store(&mut dirs, "new2", "cam", false, vec![(98.0, 0.0)], &["p0".into(), "p1".into()]);
        assert!(dirs[0].pc == "p0" && dirs[1].pc == "p1" && dirs[15].pc == "new2" && dirs.len() == 16);
    }
}
