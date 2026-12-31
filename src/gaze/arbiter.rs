//! 裁决：几台的报告 → 正在看哪台 → 要不要切。

use crate::gaze::{Cause, Current, Eye, Report};
use std::time::Duration;

/// 最近一次 tick 的结论。
#[derive(Clone, Debug, PartialEq)]
pub enum Goal {
    Pc(String),
    Away,
    Unsure,
    Nobody,
}

/// 给钩子线程的指示。
#[derive(Clone, Debug, PartialEq)]
pub enum Order {
    Rest,
    Ask { no: u32, to: String },
    /// 请求过、没成功、用户已不看了。只发一次
    GiveUp,
}

/// 报告多久没更新就当作没有。
pub(crate) const STALE: Duration = Duration::from_millis(2500);
/// 触发时，所依据的报告最多这么久以前。
const FRESH: Duration = Duration::from_millis(1200);
/// 结论不变时约 0.5 秒才报一次，正好卡在 `BLINK` 上。放宽一点，第二份就能算数
const BEAT_SLACK: Duration = Duration::from_millis(60);
/// 目标短暂消失不超过这么久，不重新计时。
const BLINK: Duration = Duration::from_millis(500);
/// “没看到人”连续这么久才解除作废。
const NOBODY_FREE: Duration = Duration::from_secs(3);
/// 被拒后每隔这么久再请示一次。
const RETRY: Duration = Duration::from_millis(200);
/// 最后一次操作后要先停手这么久。
const SETTLE: Duration = Duration::from_secs(1);
/// 两个“在看本机”的偏差差不到这个数，算说不准。
const CLOSE: f32 = 0.25;
/// 两次 tick 隔这么久以上，当作睡眠过。
const SLEEP: Duration = Duration::from_secs(1);

struct Got {
    id: String,
    report: Report,
    at: Duration,
}

struct Look {
    pc: String,
    start: Duration,
    seen: Duration,
}

/// 作废的一次“看”：解除之前，不再请求切到 `pc`。
struct Void {
    pc: String,
    /// 是哪几台看见用户在看它的
    by: Vec<String>,
    /// 正在累计的解除迹象，和它从何时开始
    since: Option<(Sign, Duration)>,
}

/// 说明用户真的不再看那台了的迹象。
#[derive(Clone, PartialEq)]
enum Sign {
    Away,
    Nobody,
    Other(String),
}

struct Pending {
    to: String,
    at: Duration,
}

/// 看着 `pc` 切过去的，之后还没动过鼠标：不看 `pc` 了就回 `home`。
struct Back {
    pc: String,
    home: String,
    /// 切过去之前那次 tick 的时刻，之后动鼠标都算“切过去后动过”
    since: Duration,
}

pub struct Arbiter {
    pub secs: f32,
    host: String,
    got: Vec<Got>,
    /// 这次在线期间报告过的电脑。旧版本从不报告
    known: Vec<String>,
    goal: Goal,
    last: Option<Duration>,
    /// 已经处理过的序号
    seq: u64,
    look: Option<Look>,
    last_target: Option<String>,
    /// 上次 tick 时的当前电脑
    was: Option<String>,
    /// 每个目标最近一次看它时，是哪几台看见的
    seen_by: Vec<(String, Vec<String>)>,
    /// 每台最多一条
    voids: Vec<Void>,
    back: Option<Back>,
    pending: Option<Pending>,
    /// 欠一次 GiveUp：请求过这台，没成功
    owe: Option<String>,
    next_no: u32,
}

impl Arbiter {
    pub fn new(host: &str) -> Arbiter {
        Arbiter {
            secs: 2.0,
            host: host.to_string(),
            got: Vec::new(),
            known: Vec::new(),
            goal: Goal::Nobody,
            last: None,
            seq: 0,
            look: None,
            last_target: None,
            was: None,
            seen_by: Vec::new(),
            voids: Vec::new(),
            back: None,
            pending: None,
            owe: None,
            next_no: 0,
        }
    }

    /// 打开时、第一次 `tick` 前调用。关着时的切换不算刚刚手动切过，正在看的那台不作废；
    /// 但关掉前在、现在已经离开的那台要作废，否则一打开就会跳回去。
    pub fn resume(&mut self, cur: &Current) {
        let pc = cur.pc.as_deref().unwrap_or(&self.host).to_string();
        self.seq = cur.seq;
        self.back = None;
        self.voids.retain(|v| v.pc != pc);
        match self.was.replace(pc.clone()) {
            Some(was) if was != pc => self.set_void(&was),
            _ => {}
        }
    }

    pub fn report(&mut self, id: &str, r: Report, now: Duration) {
        // 自己说自己在看“另一台”（指向自己）：不可能，整份忽略
        if !r.valid() || matches!(&r.eye, Eye::Other { pc } if pc == id) {
            return;
        }
        if !self.known.iter().any(|k| k == id) {
            if self.known.len() >= crate::protocol::MAX_MACHINES {
                self.known.remove(0);
            }
            self.known.push(id.to_string());
        }
        if let Some(g) = self.got.iter_mut().find(|g| g.id == id) {
            g.report = r;
            g.at = now;
        } else {
            if self.got.len() >= crate::protocol::MAX_MACHINES {
                self.got.remove(0);
            }
            self.got.push(Got { id: id.to_string(), report: r, at: now });
        }
    }

    pub fn forget(&mut self, id: &str) {
        self.got.retain(|g| g.id != id);
        if self.look.as_ref().is_some_and(|l| l.pc == id) {
            self.look = None;
        }
        if self.pending.as_ref().is_some_and(|p| p.to == id) {
            self.cancel();
        }
    }

    /// idle：主控距离上次操作多久。mouse：主控的鼠标多久没动了。online 包含主控自己。
    pub fn tick(&mut self, now: Duration, cur: &Current, idle: Duration, mouse: Duration, online: &dyn Fn(&str) -> bool) -> Order {
        // 已经在请求的那台上了（切成功，或手动切过去）：不欠 GiveUp。要在睡眠清理之前看。
        let cur_pc = cur.pc.as_deref().unwrap_or(&self.host).to_string();
        if self.pending.as_ref().is_some_and(|p| p.to == cur_pc) {
            self.pending = None;
        }
        if self.owe.as_ref() == Some(&cur_pc) {
            self.owe = None;
        }

        // 时间倒退或隔了超过 1 秒：当作睡眠过，清空计时和报告，保留作废标记。
        if let Some(last) = self.last {
            if now < last || now.saturating_sub(last) > SLEEP {
                self.sleep_reset();
            }
        }
        let before = self.last.replace(now).unwrap_or(now);

        self.known.retain(|id| online(id));
        self.got.retain(|g| online(&g.id) && now.saturating_sub(g.at) <= STALE);
        if self.pending.as_ref().is_some_and(|p| !online(&p.to)) {
            self.cancel();
        }

        let (goal, by, support, recording) = self.conclude(online);
        self.goal = goal;
        if recording {
            // 有人正在记录方向：不切换，看的计时和解除的计时都清零。
            self.look = None;
            self.cancel();
            self.clear_release();
        } else {
            self.update_look(now, &by);
        }

        // 先算出本次目标，再处理序号变化。只认序号，不比较 pc。
        if cur.seq != self.seq {
            self.seq = cur.seq;
            self.switched(cur.cause, &cur_pc, before);
        }
        self.check_back(now, mouse, online);
        self.was = Some(cur_pc.clone());
        if !recording {
            self.release(before, &by);
        }
        let home = if recording { None } else { self.go_back(idle) };

        // 请求过的那台不再看了（短暂消失不算）
        let gone = self.pending.as_ref().is_some_and(|p| {
            home.as_ref() != Some(&p.to) && !self.look.as_ref().is_some_and(|l| l.pc == p.to && now.saturating_sub(l.seen) <= BLINK)
        });
        if gone {
            self.cancel();
        }
        if self.owe.take().is_some() {
            return Order::GiveUp;
        }

        if home.is_none() && !self.can_ask(now, idle, support) {
            return Order::Rest;
        }
        if self.pending.as_ref().is_some_and(|p| now.saturating_sub(p.at) < RETRY) {
            return Order::Rest;
        }
        let to = match (home, &self.goal) {
            (Some(home), _) => home,
            (None, Goal::Pc(to)) if *to != cur_pc && !self.voids.iter().any(|v| v.pc == *to) => to.clone(),
            _ => return Order::Rest,
        };
        self.next_no = self.next_no.wrapping_add(1);
        self.pending = Some(Pending { to: to.clone(), at: now });
        Order::Ask { no: self.next_no, to }
    }

    /// 总开关关掉时用。编号、已知序号、`was` 和作废标记保留：恢复时才知道刚离开的是哪台。
    pub fn reset(&mut self) {
        self.got.clear();
        self.goal = Goal::Nobody;
        self.last = None;
        self.look = None;
        self.last_target = None;
        self.seen_by.clear();
        self.clear_release();
        self.back = None;
        self.pending = None;
        self.owe = None;
        // 关着时没人维护它：那台可能已换成从不报告的旧版。打开后会收到留着的报告，重新记
        self.known.clear();
    }

    pub fn goal(&self) -> &Goal {
        &self.goal
    }

    pub fn eye_of(&self, id: &str, now: Duration) -> Option<&Eye> {
        self.got
            .iter()
            .find(|g| g.id == id)
            .filter(|g| now.saturating_sub(g.at) <= STALE)
            .map(|g| &g.report.eye)
    }

    fn sleep_reset(&mut self) {
        self.got.clear();
        self.look = None;
        self.back = None;
        self.cancel();
        self.clear_release();
    }

    /// 放弃发出去还没成功的请求。
    fn cancel(&mut self) {
        if let Some(p) = self.pending.take() {
            self.owe = Some(p.to);
        }
    }

    fn clear_release(&mut self) {
        self.voids.iter_mut().for_each(|v| v.since = None);
    }

    /// 当前电脑变了。手动或强制切换时，正在看的和刚离开的都作废：那一刻的目标可能只是误判。
    /// `before` = 上一次 tick 的时刻。
    fn switched(&mut self, cause: Cause, cur_pc: &str, before: Duration) {
        self.cancel();
        // 连着看了几台都没动鼠标：回最初那台
        let home = self.back.take().map(|b| b.home).or_else(|| self.was.clone());
        if let (Cause::Gaze(_), Some(home)) = (cause, home) {
            if home != cur_pc {
                self.back = Some(Back { pc: cur_pc.to_string(), home, since: before });
            }
        }
        let targets = match cause {
            Cause::Gaze(_) => [Some(cur_pc.to_string()), None],
            Cause::Manual | Cause::Forced => [self.last_target.clone(), self.was.clone()],
        };
        targets.iter().flatten().for_each(|t| self.set_void(t));
    }

    /// 切过去后动过鼠标、或原来那台不在线了：留在这台。只按键盘不算。
    /// 又看回这台：重新等用户不看它。
    fn check_back(&mut self, now: Duration, mouse: Duration, online: &dyn Fn(&str) -> bool) {
        let Some(b) = &self.back else { return };
        let used = now.saturating_sub(mouse) > b.since;
        if used || !online(&b.home) {
            self.back = None;
            return;
        }
        let pc = b.pc.clone();
        if self.goal == Goal::Pc(pc.clone()) && !self.voids.iter().any(|v| v.pc == pc) {
            self.set_void(&pc);
        }
    }

    /// 该回哪台。切过去时作废了那次“看”，作废解除就说明用户真的不看了：
    /// 眨眼、手挡住脸、断网都不算。
    /// 正在打字时不切，停手 1 秒后才切。
    fn go_back(&self, idle: Duration) -> Option<String> {
        let b = self.back.as_ref()?;
        if idle < SETTLE || self.voids.iter().any(|v| v.pc == b.pc) {
            return None;
        }
        // 有人正在用原来那台自己的键鼠，不去移动它的光标
        let busy = b.home != self.host && self.got.iter().any(|g| g.id == b.home && g.report.idle < 1000);
        (!busy).then(|| b.home.clone())
    }

    fn set_void(&mut self, pc: &str) {
        self.voids.retain(|v| v.pc != pc);
        if self.voids.len() >= crate::protocol::MAX_MACHINES {
            self.voids.remove(0);
        }
        let by = self.seen_by.iter().find(|x| x.0 == pc).map(|x| x.1.clone()).unwrap_or_default();
        self.voids.push(Void { pc: pc.to_string(), by, since: None });
    }

    fn fresh(&self, id: &str, now: Duration) -> Option<&Report> {
        self.got
            .iter()
            .find(|g| g.id == id && now.saturating_sub(g.at) <= FRESH)
            .map(|g| &g.report)
    }

    /// 从报告里算出目标。后面依次是：支持它的电脑、所依据报告的时间（最旧的一份）、是否有人在记录。
    fn conclude(&self, online: &dyn Fn(&str) -> bool) -> (Goal, Vec<String>, Option<Duration>, bool) {
        let none = |goal| (goal, Vec::new(), None, false);
        if self.got.iter().any(|g| matches!(&g.report.eye, Eye::Recording)) {
            return (Goal::Nobody, Vec::new(), None, true);
        }
        let mut owns: Vec<(&str, f32, Duration)> = Vec::new();
        for g in &self.got {
            if let Eye::Own { off } = &g.report.eye {
                owns.push((g.id.as_str(), *off, g.at));
            }
        }
        if !owns.is_empty() {
            owns.sort_by(|a, b| a.1.total_cmp(&b.1));
            if owns.len() > 1 && owns[1].1 - owns[0].1 < CLOSE {
                return none(Goal::Unsure);
            }
            let (id, _, at) = owns[0];
            return (Goal::Pc(id.to_string()), vec![id.to_string()], Some(at), false);
        }
        // (看的是谁, 谁说的, 何时)
        let mut hits: Vec<(&str, &str, Duration)> = Vec::new();
        for g in &self.got {
            if let Eye::Other { pc } = &g.report.eye {
                if !online(pc) {
                    continue;
                }
                if self.got.iter().any(|x| x.id == *pc && matches!(&x.report.eye, Eye::Away)) {
                    continue;
                }
                hits.push((pc.as_str(), g.id.as_str(), g.at));
            }
        }
        if let Some(&(pc, _, first)) = hits.first() {
            if hits.iter().any(|x| x.0 != pc) {
                return none(Goal::Unsure);
            }
            let at = hits.iter().map(|x| x.2).fold(first, Duration::min);
            let by = hits.iter().map(|x| x.1.to_string()).collect();
            return (Goal::Pc(pc.to_string()), by, Some(at), false);
        }
        if self.got.iter().any(|g| matches!(&g.report.eye, Eye::Away)) {
            return none(Goal::Away);
        }
        none(Goal::Nobody)
    }

    fn update_look(&mut self, now: Duration, by: &[String]) {
        let Goal::Pc(p) = &self.goal else { return };
        let pc = p.clone();
        self.last_target = Some(pc.clone());
        let keep = self.look.as_ref().is_some_and(|l| l.pc == pc && now.saturating_sub(l.seen) <= BLINK);
        if keep {
            if let Some(l) = self.look.as_mut() {
                l.seen = now;
            }
        } else {
            self.look = Some(Look { pc: pc.clone(), start: now, seen: now });
        }
        self.seen_by.retain(|x| x.0 != pc);
        if self.seen_by.len() >= crate::protocol::MAX_MACHINES {
            self.seen_by.remove(0);
        }
        self.seen_by.push((pc, by.to_vec()));
    }

    /// 用户真的不看那台了，才解除它的作废。只听当初看见用户在看它的电脑：
    /// 它断线、摄像头停了、被手挡住，别台说“看向别处”都不算数。
    /// 时长按报告到达的时刻算：网络卡住时最后一份报告一直留着，不能算用户一直没看。
    /// `before` = 上一次 tick 的时刻。
    fn release(&mut self, before: Duration, by: &[String]) {
        let (got, goal) = (&self.got, &self.goal);
        self.voids.retain_mut(|v| {
            let says = |eye: Eye, id: &str| got.iter().any(|g| g.id == id && g.report.eye == eye);
            let any = |eye: Eye| match v.by.is_empty() {
                true => got.iter().any(|g| g.report.eye == eye),
                false => v.by.iter().any(|id| says(eye.clone(), id)),
            };
            let sign = match goal {
                Goal::Pc(p) if *p == v.pc => {
                    v.by = by.to_vec();
                    None
                }
                Goal::Pc(p) => Some(Sign::Other(p.clone())),
                Goal::Unsure => None,
                // 那台自己说“没正对着我”也算
                Goal::Away | Goal::Nobody if any(Eye::Away) || says(Eye::Away, &v.pc) => Some(Sign::Away),
                Goal::Away | Goal::Nobody => any(Eye::Nobody).then_some(Sign::Nobody),
            };
            let Some(sign) = sign else {
                v.since = None;
                return true;
            };
            // 最近一份说明这个迹象的报告何时到的
            let shows = |g: &Got| match &sign {
                // 那台自己的报告只有说“在看我”才算：它可能一直在报“没开摄像头”
                Sign::Other(p) => g.id == *p && matches!(&g.report.eye, Eye::Own { .. }) || matches!(&g.report.eye, Eye::Other { pc } if pc == p),
                Sign::Away => g.report.eye == Eye::Away && (v.by.is_empty() || v.by.contains(&g.id) || g.id == v.pc),
                Sign::Nobody => g.report.eye == Eye::Nobody && (v.by.is_empty() || v.by.contains(&g.id)),
            };
            let Some(at) = got.iter().filter(|g| shows(g)).map(|g| g.at).max() else { return true };
            let need = if sign == Sign::Nobody { NOBODY_FREE } else { BLINK };
            let start = match &v.since {
                Some((s, t)) if *s == sign => *t,
                _ => at.max(before),
            };
            v.since = Some((sign, start));
            at.saturating_sub(start) + BEAT_SLACK <= need
        });
    }

    fn can_ask(&self, now: Duration, idle: Duration, support: Option<Duration>) -> bool {
        let Goal::Pc(t) = &self.goal else { return false };
        let Some(look) = &self.look else { return false };
        // `secs` 可以是 0，停手 1 秒要单独查
        if &look.pc != t || idle < SETTLE {
            return false;
        }
        let need = Duration::from_secs_f32(crate::gaze::fix_secs(self.secs));
        if now.saturating_sub(look.start).min(idle.saturating_sub(SETTLE)) < need {
            return false;
        }
        if support.is_none_or(|at| now.saturating_sub(at) > FRESH) {
            return false;
        }
        // 报告过的被控，要求它空闲且报告够新：报告停了就不知道那边有没有人在用。
        // 旧版本的被控从不报告，也要能切过去
        if t != &self.host && self.known.contains(t) {
            return self.fresh(t, now).is_some_and(|r| r.idle >= 1000);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gaze::{Cause, Current, Eye, Report, Why};
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn own(off: f32) -> Report {
        Report { eye: Eye::Own { off }, idle: 999_999 }
    }

    fn own_i(off: f32, idle: u32) -> Report {
        Report { eye: Eye::Own { off }, idle }
    }

    fn other(pc: &str) -> Report {
        Report { eye: Eye::Other { pc: pc.into() }, idle: 999_999 }
    }

    fn away() -> Report {
        Report { eye: Eye::Away, idle: 999_999 }
    }

    fn nobody() -> Report {
        Report { eye: Eye::Nobody, idle: 999_999 }
    }

    fn off() -> Report {
        Report { eye: Eye::Off(Why::Missing), idle: 999_999 }
    }

    /// 小工具：每 100 毫秒 tick 一次，时间在 `t` 里。默认 idle 很大，当前是主控 h，在线 h/a/b。
    struct Sim {
        a: Arbiter,
        t: Duration,
        cur: Current,
        idle: Duration,
        mouse: Duration,
        online: Vec<String>,
    }

    impl Sim {
        fn new() -> Sim {
            Sim {
                a: Arbiter::new("h"),
                t: Duration::ZERO,
                cur: Current::default(),
                idle: Duration::from_secs(999),
                mouse: Duration::from_secs(999),
                online: vec!["h".into(), "a".into(), "b".into(), "c".into()],
            }
        }

        fn tick(&mut self) -> Order {
            let online = self.online.clone();
            self.a.tick(self.t, &self.cur, self.idle, self.mouse, &|id| online.iter().any(|x| x == id))
        }

        fn at(&mut self, n: u64) -> Order {
            self.t = ms(n);
            self.tick()
        }

        fn say(&mut self, id: &str, r: Report) {
            self.a.report(id, r, self.t);
        }
    }

    fn set_cur(pc: Option<&str>, seq: u64, cause: Cause) -> Current {
        Current { pc: pc.map(str::to_string), seq, cause }
    }

    #[test]
    fn looks_two_seconds_then_asks() {
        let mut s = Sim::new();
        let mut first = None;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            let o = s.tick();
            if t == 1900 {
                assert_eq!(o, Order::Rest, "1.9 秒时还不能 Ask");
            }
            if let Order::Ask { to, .. } = &o {
                assert_eq!(to, "a");
                first = Some(t);
                break;
            }
        }
        let t = first.expect("2 秒时应 Ask");
        assert!((2000..=2100).contains(&t), "第一次 Ask 在 2.0–2.1 秒，实际 {t}");
    }

    #[test]
    fn typing_restarts_the_wait() {
        let mut s = Sim::new();
        let mut input_at: Option<u64> = None;
        let mut first = None;
        for i in 0..=50u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if t == 1500 {
                input_at = Some(t);
            }
            s.idle = match input_at {
                Some(x) => ms(t - x),
                None => ms(999_999),
            };
            let o = s.tick();
            if t < 4400 {
                assert!(!matches!(o, Order::Ask { .. }), "{t} 毫秒时还不该 Ask");
            }
            if let Order::Ask { .. } = &o {
                first = Some(t);
                break;
            }
        }
        let t = first.expect("应该 Ask");
        assert!((4500..=4600).contains(&t), "停手 1 秒 + 2 秒后 Ask，实际 {t}");
    }

    #[test]
    fn own_beats_other() {
        let mut s = Sim::new();
        s.t = Duration::ZERO;
        s.say("h", other("b"));
        s.say("a", own(0.4));
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Pc("a".into()));
    }

    #[test]
    fn two_owns() {
        let mut s = Sim::new();
        s.say("a", own(0.2));
        s.say("b", own(0.5));
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Pc("a".into()));

        let mut s = Sim::new();
        s.say("a", own(0.3));
        s.say("b", own(0.5));
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Unsure);

        // 正好差 0.25 不算“不到 0.25”
        let mut s = Sim::new();
        s.say("a", own(0.25));
        s.say("b", own(0.5));
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Pc("a".into()));
    }

    #[test]
    fn other_is_ignored_only_if_target_says_away() {
        let cases: Vec<(Option<Report>, Goal)> = vec![
            (Some(off()), Goal::Pc("b".into())),
            (Some(nobody()), Goal::Pc("b".into())),
            (None, Goal::Pc("b".into())),
            (Some(away()), Goal::Away),
        ];
        for (br, want) in cases {
            let mut s = Sim::new();
            s.say("h", other("b"));
            if let Some(r) = br {
                s.say("b", r);
            }
            let _ = s.tick();
            assert_eq!(s.a.goal(), &want);
        }
    }

    #[test]
    fn conflicting_others_are_unsure() {
        let mut s = Sim::new();
        s.say("h", other("a"));
        s.say("b", other("c"));
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Unsure);
    }

    #[test]
    fn recording_stops_everything() {
        let mut s = Sim::new();
        let mut first = None;
        for i in 0..=40u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 && t < 1200 {
                s.say("a", own(0.1));
            }
            if t == 800 {
                s.say("b", Report { eye: Eye::Recording, idle: 999_999 });
            }
            if t == 1200 {
                s.say("b", nobody());
            }
            if t >= 1200 && i % 2 == 0 {
                s.say("a", own(0.1));
            }
            let o = s.tick();
            if let Order::Ask { .. } = &o {
                first = Some(t);
                break;
            }
        }
        let t = first.expect("结束后要从 0 计时再 Ask");
        assert!((3200..=3400).contains(&t), "实际 {t}");
    }

    #[test]
    fn blink_is_tolerated_gap_is_not() {
        // 消失 0.4 秒：仍在 2.0–2.2 秒 Ask
        let mut s = Sim::new();
        let mut first = None;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i <= 10 && i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if (11..=14).contains(&i) {
                s.say("a", nobody());
            }
            if i >= 15 && i % 2 == 1 {
                s.say("a", own(0.1));
            }
            if i >= 15 && i % 2 == 0 {
                s.say("a", own(0.1));
            }
            let o = s.tick();
            if let Order::Ask { .. } = &o {
                assert_eq!(s.a.goal(), &Goal::Pc("a".into()), "Ask 那刻目标可见");
                first = Some(t);
                break;
            }
        }
        let t = first.expect("0.4 秒消失应被容忍");
        assert!((2000..=2200).contains(&t), "实际 {t}");

        // 消失 0.7 秒：重新计时，从回到 a 起 2 秒
        let mut s = Sim::new();
        let mut first = None;
        for i in 0..=45u64 {
            let t = i * 100;
            s.t = ms(t);
            if i <= 10 && i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if (11..=17).contains(&i) {
                s.say("a", nobody());
            }
            if i >= 18 {
                s.say("a", own(0.1));
            }
            let o = s.tick();
            if t < 3800 {
                assert!(!matches!(o, Order::Ask { .. }), "{t} 不该 Ask");
            }
            if let Order::Ask { .. } = &o {
                first = Some(t);
                break;
            }
        }
        let t = first.expect("0.7 秒要重新计时");
        assert!((3800..=4000).contains(&t), "实际 {t}");
    }

    #[test]
    fn stale_report_never_triggers() {
        let mut s = Sim::new();
        for i in 0..=7u64 {
            s.t = ms(i * 100);
            s.say("a", own(0.1));
            let _ = s.tick();
        }
        // 最后一次报告在 0.7 秒；2.0 秒时已过 1.3 秒，不 Ask
        let mut asked = false;
        for i in 8..=35u64 {
            s.t = ms(i * 100);
            let o = s.tick();
            if matches!(o, Order::Ask { .. }) {
                asked = true;
            }
        }
        assert!(!asked, "报告超过 1.2 秒不能作为依据");
        assert!(s.a.eye_of("a", ms(3300)).is_none(), "2.5 秒后 eye_of 为 None");
    }

    #[test]
    fn one_switch_per_look() {
        let mut s = Sim::new();
        let mut ans = None;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { no, .. } = s.tick() {
                ans = Some(no);
                break;
            }
        }
        let no = ans.expect("先要 Ask");
        s.cur = set_cur(Some("a"), 1, Cause::Gaze(no));
        let mut asks = 0;
        for i in 31..=130u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if matches!(s.tick(), Order::Ask { .. }) {
                asks += 1;
            }
        }
        assert_eq!(asks, 0, "切过去后继续看 10 秒不再 Ask");
    }

    #[test]
    fn manual_switch_wins() {
        let mut s = Sim::new();
        let mut ans = None;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { no, .. } = s.tick() {
                ans = Some(no);
                break;
            }
        }
        let no = ans.expect("先要 Ask");
        s.cur = set_cur(Some("a"), 1, Cause::Gaze(no));
        let _ = s.at(2100);
        s.cur = set_cur(None, 2, Cause::Manual);
        let _ = s.at(2200);

        let mut asks = 0;
        // 2200 到 12200 共 10 秒，其间 Nobody 1 秒、Unsure 5 秒、断报 1 秒
        for i in 22..=122u64 {
            let t = i * 100;
            s.t = ms(t);
            if t < 3000 || t >= 10000 {
                s.say("a", own(0.1));
            } else if t < 4000 {
                s.say("a", nobody());
            } else if t < 9000 {
                s.say("a", own(0.4));
                s.say("b", own(0.4));
            } else if t == 9000 {
                s.say("b", off());
                s.a.forget("a");
            }
            if matches!(s.tick(), Order::Ask { .. }) {
                asks += 1;
            }
        }
        assert_eq!(asks, 0, "手动切换后 10 秒没有 Ask");

        // Away 0.6 秒再看 a：2 秒后 Ask
        for t in (12200..=12800).step_by(100) {
            s.t = ms(t);
            s.say("a", away());
            let _ = s.tick();
        }
        let mut first = None;
        for t in (12900..=15200).step_by(100) {
            s.t = ms(t);
            s.say("a", own(0.1));
            if matches!(s.tick(), Order::Ask { .. }) {
                first = Some(t);
                break;
            }
        }
        let t = first.expect("Away 0.6 秒后应重新能 Ask");
        assert!(t >= 14900 && t <= 15100, "{t}");

        // Nobody 3.1 秒再看 a：2 秒后 Ask（新开一局，先作废）
        let mut q = Sim::new();
        let mut ans = None;
        for i in 0..=30u64 {
            let t = i * 100;
            q.t = ms(t);
            if i % 2 == 0 {
                q.say("a", own(0.1));
            }
            if let Order::Ask { no, .. } = q.tick() {
                ans = Some(no);
                break;
            }
        }
        let no = ans.unwrap();
        q.cur = set_cur(Some("a"), 1, Cause::Gaze(no));
        let _ = q.at(2100);
        q.cur = set_cur(None, 2, Cause::Manual);
        for t in (2200..=5300).step_by(100) {
            q.t = ms(t);
            q.say("a", nobody());
            let _ = q.tick();
        }
        let mut first = None;
        for t in (5400..=8000).step_by(100) {
            q.t = ms(t);
            q.say("a", own(0.1));
            if let Order::Ask { .. } = q.tick() {
                first = Some(t);
                break;
            }
        }
        let t = first.expect("Nobody 3.1 秒后应重新能 Ask");
        assert!(t >= 7400 && t <= 7600, "{t}");
    }

    #[test]
    fn quick_double_switch_is_noticed() {
        let mut s = Sim::new();
        let mut ans = None;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { no, .. } = s.tick() {
                ans = Some(no);
                break;
            }
        }
        assert!(ans.is_some());
        // 两次 tick 之间 seq +2、pc 不变 → 按手动处理
        s.cur.seq += 2;
        let mut asks = 0;
        for i in 31..=130u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if matches!(s.tick(), Order::Ask { .. }) {
                asks += 1;
            }
        }
        assert_eq!(asks, 0, "seq +2 也算当前变了");
    }

    #[test]
    fn manual_landing_on_the_target() {
        let mut s = Sim::new();
        let mut ans = None;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { .. } = s.tick() {
                ans = Some(());
                break;
            }
        }
        assert!(ans.is_some());
        s.cur = set_cur(Some("a"), 1, Cause::Manual);
        let mut asks = 0;
        let mut giveups = 0;
        for i in 31..=130u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            match s.tick() {
                Order::Ask { .. } => asks += 1,
                Order::GiveUp => giveups += 1,
                Order::Rest => {}
            }
        }
        assert_eq!(asks, 0);
        assert_eq!(giveups, 0, "手动落在目标上不 GiveUp");
    }

    #[test]
    fn forced_return_does_not_jump_back() {
        let mut s = Sim::new();
        let mut ans = None;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { no, .. } = s.tick() {
                ans = Some(no);
                break;
            }
        }
        let no = ans.unwrap();
        s.cur = set_cur(Some("a"), 1, Cause::Gaze(no));
        let _ = s.at(2100);
        // 在 a 时断线
        s.cur = set_cur(None, 2, Cause::Forced);
        let _ = s.at(2200);
        // 重连后仍是 a，仍看 a
        s.cur = set_cur(Some("a"), 3, Cause::Forced);
        let mut asks = 0;
        for i in 23..=130u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if matches!(s.tick(), Order::Ask { .. }) {
                asks += 1;
            }
        }
        assert_eq!(asks, 0, "强制回来不自动跳回去");
    }

    #[test]
    fn looking_at_another_pc_frees_the_look() {
        let mut s = Sim::new();
        let mut ans = None;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { no, .. } = s.tick() {
                ans = Some(no);
                break;
            }
        }
        let no = ans.unwrap();
        s.cur = set_cur(Some("a"), 1, Cause::Gaze(no));
        // 在 a 上动过鼠标，所以不看 a 也不切回主控
        s.mouse = ms(50);
        let _ = s.at(2100);
        s.mouse = ms(999_999);
        // 对 a 作废后看 b：从开始看 b 算 2 秒 Ask{b}
        let start = 3000;
        let mut first = None;
        for i in 30..=70u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", off());
                s.say("b", own(0.1));
            }
            if let Order::Ask { to, .. } = s.tick() {
                assert_eq!(to, "b");
                first = Some(t);
                break;
            }
        }
        let t = first.expect("看 b 2 秒应 Ask b");
        assert!((start + 2000..=start + 2200).contains(&t), "实际 {t}");

        // 闪到 b 两帧再回 a 不解除
        let mut q = Sim::new();
        let mut ans = None;
        for i in 0..=30u64 {
            let t = i * 100;
            q.t = ms(t);
            if i % 2 == 0 {
                q.say("a", own(0.1));
            }
            if let Order::Ask { no, .. } = q.tick() {
                ans = Some(no);
                break;
            }
        }
        let no = ans.unwrap();
        q.cur = set_cur(Some("a"), 1, Cause::Gaze(no));
        let _ = q.at(2100);
        for i in 30..=32u64 {
            q.t = ms(i * 100);
            q.say("a", off());
            q.say("b", own(0.1));
            let _ = q.tick();
        }
        let mut asks = 0;
        for i in 33..=100u64 {
            q.t = ms(i * 100);
            q.say("a", own(0.1));
            if matches!(q.tick(), Order::Ask { .. }) {
                asks += 1;
            }
        }
        assert_eq!(asks, 0, "闪到 b 两帧不解除");
    }

    #[test]
    fn refused_requests_repeat_then_give_up() {
        let mut s = Sim::new();
        let mut asks: Vec<(u64, u32)> = Vec::new();
        let mut giveups = 0u32;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            match s.tick() {
                Order::Ask { no, to } => {
                    assert_eq!(to, "a");
                    asks.push((t, no));
                }
                Order::GiveUp => giveups += 1,
                Order::Rest => {}
            }
        }
        assert!(asks.len() >= 2, "被拒后要重复");
        assert_eq!(asks[0].0, 2000);
        for w in asks.windows(2) {
            assert_eq!(w[1].0 - w[0].0, 200, "每 0.2 秒一次");
            assert_eq!(w[1].1, w[0].1 + 1, "no 递增");
        }
        // 转为 Away 后恰好一次 GiveUp
        for i in 31..=50u64 {
            let t = i * 100;
            s.t = ms(t);
            s.say("a", away());
            match s.tick() {
                Order::GiveUp => giveups += 1,
                Order::Ask { .. } => panic!("Away 后不该 Ask"),
                Order::Rest => {}
            }
        }
        assert_eq!(giveups, 1, "Away 后恰好一次 GiveUp");
    }

    #[test]
    fn busy_target_is_not_disturbed() {
        let mut s = Sim::new();
        let mut asked = false;
        for i in 0..=40u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own_i(0.1, 300));
            }
            if matches!(s.tick(), Order::Ask { .. }) {
                asked = true;
            }
        }
        assert!(!asked, "a 的 idle 300 不能 Ask");
        s.t = ms(4100);
        s.say("a", own_i(0.1, 1500));
        let o = s.tick();
        assert!(matches!(o, Order::Ask { .. }), "idle 1500 应该 Ask");
    }

    #[test]
    fn target_leaves_layout() {
        // online(a) 变 false：不 Ask
        let mut s = Sim::new();
        for i in 0..=20u64 {
            s.t = ms(i * 100);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            let _ = s.tick();
        }
        s.online.retain(|x| x != "a");
        let mut asks = 0;
        for i in 21..=60u64 {
            s.t = ms(i * 100);
            if matches!(s.tick(), Order::Ask { .. }) {
                asks += 1;
            }
        }
        assert_eq!(asks, 0);

        // a 被 forget：不 Ask，不 panic
        let mut q = Sim::new();
        q.t = ms(0);
        q.say("a", own(0.1));
        q.a.forget("a");
        let _ = q.tick();
        for i in 1..=30u64 {
            q.t = ms(i * 100);
            if matches!(q.tick(), Order::Ask { .. }) {
                panic!("forget 后不该 Ask");
            }
        }

        // Other{不存在} 当没有
        let mut r = Sim::new();
        r.t = ms(0);
        r.say("h", other("ghost"));
        let _ = r.tick();
        assert_ne!(r.a.goal(), &Goal::Pc("ghost".into()));
    }

    #[test]
    fn wake_from_sleep_does_not_switch() {
        let mut s = Sim::new();
        for i in 0..=15u64 {
            s.t = ms(i * 100);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            let o = s.tick();
            assert!(!matches!(o, Order::Ask { .. }));
        }
        // now 跳过 1 小时
        s.t = ms(3_600_000 + 1500);
        let _ = s.tick();
        let mut first = None;
        for i in 0..=30u64 {
            let t = 3_600_000 + 1500 + i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { .. } = s.tick() {
                first = Some(t);
                break;
            }
        }
        let t = first.expect("醒来看满 2 秒要 Ask");
        assert!(t >= 3_601_500 + 2000 && t <= 3_601_500 + 2200, "实际 {t}");
    }

    #[test]
    fn going_home_by_looking() {
        let mut s = Sim::new();
        s.cur = set_cur(Some("a"), 0, Cause::Forced);
        let mut first = None;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("h", own(0.2));
            }
            if let Order::Ask { to, .. } = s.tick() {
                first = Some(t);
                assert_eq!(to, "h");
                break;
            }
        }
        assert!(first.is_some(), "看主控应 Ask{{to: h}}");
    }

    #[test]
    fn off_reports_do_not_block() {
        let mut s = Sim::new();
        s.say("a", off());
        s.say("b", off());
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Nobody);

        let mut s = Sim::new();
        s.say("a", off());
        s.say("b", own(0.4));
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Pc("b".into()));
    }

    #[test]
    fn clock_going_back_is_safe() {
        let mut s = Sim::new();
        for i in 0..=15u64 {
            s.t = ms(i * 100);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            let _ = s.tick();
        }
        // 时间倒退：不 panic，按睡眠处理
        s.t = ms(500);
        let _ = s.tick();
        s.say("a", own(0.1));
        let mut first = None;
        for i in 0..=30u64 {
            let t = 500 + i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { .. } = s.tick() {
                first = Some(t);
                break;
            }
        }
        let t = first.expect("应重新计时后 Ask");
        assert!(t >= 2500 && t <= 2700, "实际 {t}");
    }

    #[test]
    fn secs_change_applies_at_once() {
        let mut s = Sim::new();
        for i in 0..=10u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            let _ = s.tick();
        }
        s.a.secs = 1.0;
        let o = s.at(1000);
        assert!(matches!(o, Order::Ask { .. }), "改小后下一次 tick 就生效");

        // 非有限数按 2
        let mut q = Sim::new();
        q.a.secs = f32::NAN;
        let mut first = None;
        for i in 0..=20u64 {
            let t = i * 100;
            q.t = ms(t);
            if i % 2 == 0 {
                q.say("a", own(0.1));
            }
            if let Order::Ask { .. } = q.tick() {
                first = Some(t);
                break;
            }
        }
        assert!(first.is_some_and(|t| (2000..=2100).contains(&t)), "{first:?}");
    }

    #[test]
    fn two_pcs_away_and_own() {
        let mut s = Sim::new();
        s.say("a", away());
        s.say("b", away());
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Away);

        let mut s = Sim::new();
        s.say("a", away());
        s.say("b", away());
        s.say("c", own(0.3));
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Pc("c".into()));
    }

    #[test]
    fn exact_deadline() {
        // 依据的报告正好 1.2 秒：算有效 → 2.0 秒时 Ask
        let mut s = Sim::new();
        s.t = Duration::ZERO;
        s.say("a", own(0.1));
        let _ = s.tick();
        let mut first = None;
        for i in 1..=30u64 {
            s.t = ms(i * 100);
            if i == 8 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { .. } = s.tick() {
                first = Some(i * 100);
                break;
            }
        }
        assert_eq!(first, Some(2000), "1.2 秒边界应算有效");

        // eye_of 的 2.5 秒边界：正好等于时仍有效
        let mut q = Sim::new();
        q.t = Duration::ZERO;
        q.say("a", own(0.1));
        assert!(q.a.eye_of("a", ms(2500)).is_some(), "2.5 秒正好仍有效");
        assert!(q.a.eye_of("a", ms(2501)).is_none(), "超过 2.5 秒过期");
    }

    #[test]
    fn invalid_reports_are_ignored() {
        let mut s = Sim::new();
        s.say("a", Report { eye: Eye::Own { off: f32::NAN }, idle: 0 });
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Nobody);
        assert!(s.a.eye_of("a", Duration::ZERO).is_none());

        let mut q = Sim::new();
        q.say("a", own(0.2));
        q.say("a", Report { eye: Eye::Own { off: f32::NAN }, idle: 0 });
        let _ = q.tick();
        assert_eq!(q.a.goal(), &Goal::Pc("a".into()), "坏报告不能顶掉旧报告");
    }

    #[test]
    fn new_report_replaces_old() {
        let mut s = Sim::new();
        s.say("a", own(0.2));
        let _ = s.tick();
        assert_eq!(s.a.eye_of("a", Duration::ZERO), Some(&Eye::Own { off: 0.2 }));
        s.t = ms(100);
        s.say("a", away());
        assert_eq!(s.a.eye_of("a", ms(100)), Some(&Eye::Away));
    }

    #[test]
    fn void_needs_three_seconds_of_nobody() {
        let mut s = Sim::new();
        let mut ans = None;
        for i in 0..=30u64 {
            let t = i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { no, .. } = s.tick() {
                ans = Some(no);
                break;
            }
        }
        let no = ans.unwrap();
        s.cur = set_cur(Some("a"), 1, Cause::Gaze(no));
        let _ = s.at(2100);
        s.cur = set_cur(None, 2, Cause::Manual);
        let mut asks = 0;
        for t in (2200..=4400).step_by(100) {
            s.t = ms(t);
            s.say("a", nobody());
            if matches!(s.tick(), Order::Ask { .. }) {
                asks += 1;
            }
        }
        for t in (4500..=8000).step_by(100) {
            s.t = ms(t);
            s.say("a", own(0.1));
            if matches!(s.tick(), Order::Ask { .. }) {
                asks += 1;
            }
        }
        assert_eq!(asks, 0, "Nobody 只有 2.2 秒，不能解除作废");
    }

    #[test]
    fn one_second_gap_is_a_sleep() {
        let mut s = Sim::new();
        for i in 0..=10u64 {
            s.t = ms(i * 100);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            let _ = s.tick();
        }
        // 隔 1.5 秒：按睡眠处理，要重新看满 2 秒
        s.t = ms(2500);
        let _ = s.tick();
        assert_eq!(s.a.goal(), &Goal::Nobody, "睡眠后的旧报告要清掉");
        let mut first = None;
        for i in 0..=40u64 {
            let t = 2500 + i * 100;
            s.t = ms(t);
            if i % 2 == 0 {
                s.say("a", own(0.1));
            }
            if let Order::Ask { .. } = s.tick() {
                first = Some(t);
                break;
            }
        }
        let t = first.expect("睡眠后要重新计时");
        assert!(t >= 4500 && t <= 4700, "实际 {t}");
    }

    // ---- 审核意见 ----

    impl Sim {
        /// 从 `from` 到 `to` 毫秒每 100 毫秒 tick 一次，每次都按 `says` 重报。返回非 Rest 的结果。
        fn run(&mut self, from: u64, to: u64, says: &[(&str, Report)]) -> Vec<(u64, Order)> {
            let mut out = Vec::new();
            for t in (from..=to).step_by(100) {
                self.t = ms(t);
                for (id, r) in says {
                    self.say(id, r.clone());
                }
                let o = self.tick();
                if o != Order::Rest {
                    out.push((t, o));
                }
            }
            out
        }

        fn switch(&mut self, pc: Option<&str>, cause: Cause) {
            self.cur = set_cur(pc, self.cur.seq + 1, cause);
        }
    }

    fn first_ask(orders: &[(u64, Order)]) -> Option<(u64, &str)> {
        orders.iter().find_map(|(t, o)| match o {
            Order::Ask { to, .. } => Some((*t, to.as_str())),
            _ => None,
        })
    }

    fn give_ups(orders: &[(u64, Order)]) -> Vec<u64> {
        orders.iter().filter(|x| x.1 == Order::GiveUp).map(|x| x.0).collect()
    }

    /// 看 a 切过去，2.2 秒手动回 h：对 a 作废。
    fn voided_a() -> Sim {
        let mut s = Sim::new();
        assert_eq!(first_ask(&s.run(0, 2000, &[("a", own(0.1))])), Some((2000, "a")));
        s.switch(Some("a"), Cause::Gaze(1));
        s.run(2100, 2100, &[("a", own(0.1))]);
        s.switch(None, Cause::Manual);
        s.run(2200, 2200, &[("a", own(0.1))]);
        s
    }

    /// 2.0 秒发了 Ask{a}，还没成功。
    fn asked_a() -> Sim {
        let mut s = Sim::new();
        assert_eq!(first_ask(&s.run(0, 2000, &[("a", own(0.1))])), Some((2000, "a")));
        s
    }

    #[test]
    fn glance_at_current_does_not_free() {
        let mut s = Sim::new();
        s.cur = set_cur(Some("a"), 0, Cause::Forced);
        assert_eq!(s.run(0, 900, &[("a", own(0.1))]), []);
        s.switch(None, Cause::Manual);
        assert_eq!(s.run(1000, 4900, &[("a", own(0.1))]), []);
        assert_eq!(s.run(5000, 5100, &[("h", own(0.1)), ("a", off())]), []);
        assert_eq!(s.run(5200, 15000, &[("h", off()), ("a", own(0.1))]), []);
        // 看当前电脑超过 0.5 秒：解除
        assert_eq!(s.run(15100, 15800, &[("h", own(0.1)), ("a", off())]), []);
        let o = s.run(15900, 17900, &[("h", off()), ("a", own(0.1))]);
        assert_eq!(first_ask(&o), Some((17900, "a")));
    }

    #[test]
    fn no_news_is_not_nobody() {
        for case in 0..3 {
            let mut s = voided_a();
            let says: Vec<(&str, Report)> = match case {
                0 => vec![],
                1 => vec![("h", off()), ("a", off())],
                _ => vec![("h", other("ghost"))],
            };
            if case != 1 {
                s.a.forget("a");
            }
            assert_eq!(s.run(2300, 10300, &says), [], "情况 {case}");
            assert_eq!(s.a.goal(), &Goal::Nobody);
            assert_eq!(s.run(10400, 15400, &[("h", off()), ("a", own(0.1))]), [], "情况 {case}");
        }
        let mut s = voided_a();
        assert_eq!(s.run(2300, 5400, &[("a", nobody())]), []);
        assert_eq!(first_ask(&s.run(5500, 7500, &[("a", own(0.1))])), Some((7500, "a")));
    }

    #[test]
    fn reconnect_does_not_jump_back() {
        let drop_a = |s: &mut Sim| {
            s.online.retain(|x| x != "a");
            s.a.forget("a");
            s.switch(None, Cause::Forced);
        };
        let gone = || {
            let mut s = asked_a();
            s.switch(Some("a"), Cause::Gaze(1));
            assert_eq!(s.run(2100, 2900, &[("a", own(0.1))]), []);
            s
        };

        let mut s = gone();
        drop_a(&mut s);
        assert_eq!(s.run(3000, 7900, &[("h", away())]), []);
        s.online.push("a".into());
        assert_eq!(s.run(8000, 8900, &[("h", away())]), []);
        assert_eq!(s.run(9000, 19000, &[("a", own(0.1))]), []);
        assert_eq!(s.run(19100, 19700, &[("a", away())]), []);
        assert_eq!(first_ask(&s.run(19800, 21800, &[("a", own(0.1))])), Some((21800, "a")));

        // 看另一台超过 0.5 秒仍能解除
        let mut s = gone();
        drop_a(&mut s);
        assert_eq!(s.run(3000, 3600, &[("b", own(0.1))]), []);
        s.online.push("a".into());
        let o = s.run(3700, 5700, &[("b", off()), ("a", own(0.1))]);
        assert_eq!(first_ask(&o), Some((5700, "a")));

        // 主控的摄像头本来就看不到人：断线再久也不算离开过。a 自己说没人满 3 秒才算
        let mut s = gone();
        drop_a(&mut s);
        assert_eq!(s.run(3000, 7900, &[("h", nobody())]), []);
        s.online.push("a".into());
        assert_eq!(s.run(8000, 14000, &[("a", own(0.1)), ("h", nobody())]), []);
        assert_eq!(s.run(14100, 17200, &[("a", nobody())]), []);
        assert_eq!(first_ask(&s.run(17300, 19300, &[("a", own(0.1))])), Some((19300, "a")));

        // 重连后摄像头先没开好
        let mut s = gone();
        drop_a(&mut s);
        assert_eq!(s.run(3000, 7900, &[("h", away())]), []);
        s.online.push("a".into());
        assert_eq!(s.run(8000, 8900, &[("a", off()), ("h", away())]), []);
        assert_eq!(s.run(9000, 19000, &[("a", own(0.1)), ("h", away())]), []);
    }

    /// 从 a 手动回到主控，眼睛一直看着 a。
    fn left_a() -> Sim {
        let mut s = asked_a();
        s.switch(Some("a"), Cause::Gaze(1));
        assert_eq!(s.run(2100, 2900, &[("a", own(0.1)), ("h", away())]), []);
        s.switch(None, Cause::Manual);
        assert_eq!(s.run(3000, 4900, &[("a", own(0.1)), ("h", away())]), []);
        s
    }

    #[test]
    fn covered_face_does_not_pull_back() {
        // 手挡住 a 的摄像头 0.7 秒，主控的摄像头看见的是侧脸
        let mut s = left_a();
        assert_eq!(s.run(5000, 5700, &[("a", nobody()), ("h", away())]), []);
        assert_eq!(s.run(5800, 12000, &[("a", own(0.1)), ("h", away())]), []);
        // a 的摄像头停了也一样
        assert_eq!(s.run(12100, 17000, &[("a", off()), ("h", away())]), []);
        assert_eq!(s.run(17100, 22000, &[("a", own(0.1)), ("h", away())]), []);
        // a 看不到人满 3 秒，就是真的走开过
        assert_eq!(s.run(22100, 25200, &[("a", nobody()), ("h", away())]), []);
        assert_eq!(first_ask(&s.run(25300, 27300, &[("a", own(0.1)), ("h", away())])), Some((27300, "a")));
    }

    #[test]
    fn who_saw_the_look_is_kept_up_to_date() {
        // 主控只说过一帧“在看 a”，不能代替 a 作证
        let mut s = left_a();
        assert_eq!(s.run(5000, 5000, &[("a", nobody()), ("h", other("a"))]), []);
        assert_eq!(s.run(5100, 6000, &[("a", own(0.1)), ("h", away())]), []);
        assert_eq!(s.run(6100, 7000, &[("a", off()), ("h", away())]), []);
        assert_eq!(s.run(7100, 12000, &[("a", own(0.1)), ("h", away())]), []);
        // a 重连成旧版本、不再报告，改由主控看见：主控说看向别处就算数
        s.a.forget("a");
        s.online.retain(|x| x != "a");
        assert_eq!(s.run(12100, 12100, &[("h", away())]), []);
        s.online.push("a".into());
        assert_eq!(s.run(12200, 14000, &[("h", other("a"))]), []);
        assert_eq!(s.run(14100, 14700, &[("h", away())]), []);
        assert_eq!(first_ask(&s.run(14800, 16800, &[("h", other("a"))])), Some((16800, "a")));
    }

    #[test]
    fn the_pc_just_left_is_void_too() {
        // 手动离开 a 的那一刻，恰好闪成 b
        let mut s = asked_a();
        s.switch(Some("a"), Cause::Gaze(1));
        assert_eq!(s.run(2100, 4900, &[("a", own(0.1))]), []);
        s.switch(None, Cause::Manual);
        assert_eq!(s.run(5000, 5000, &[("a", off()), ("b", own(0.1))]), []);
        assert_eq!(s.run(5100, 12000, &[("a", own(0.1)), ("b", off())]), []);

        // 正在记录时手动离开 b
        let rec = Report { eye: Eye::Recording, idle: 999_999 };
        let mut s = asked_a();
        s.switch(Some("b"), Cause::Manual);
        assert_eq!(s.run(2100, 3000, &[("a", rec.clone()), ("b", own(0.1))]), [(2100, Order::GiveUp)]);
        s.switch(None, Cause::Manual);
        assert_eq!(s.run(3100, 4000, &[("a", rec.clone()), ("b", own(0.1))]), []);
        assert_eq!(s.run(4100, 9000, &[("a", off()), ("b", own(0.1))]), []);
    }

    #[test]
    fn unsure_restarts_the_release() {
        let mut s = left_a();
        assert_eq!(s.run(5000, 5400, &[("a", away())]), []);
        assert_eq!(s.run(5500, 5700, &[("a", own(0.1)), ("b", own(0.2))]), []);
        assert_eq!(s.run(5800, 6200, &[("a", away()), ("b", off())]), []);
        assert_eq!(s.run(6300, 12000, &[("a", own(0.1))]), []);
    }

    #[test]
    fn the_target_itself_may_say_away() {
        // 一直是主控看见用户在看 a；a 的摄像头后来说“没正对着我”
        let mut s = Sim::new();
        s.switch(Some("a"), Cause::Manual);
        assert_eq!(s.run(0, 900, &[("h", other("a"))]), []);
        s.switch(None, Cause::Manual);
        assert_eq!(s.run(1000, 4900, &[("h", other("a"))]), []);
        assert_eq!(s.run(5000, 5600, &[("h", other("a")), ("a", away())]), []);
        assert_eq!(first_ask(&s.run(5700, 7700, &[("h", other("a")), ("a", nobody())])), Some((7700, "a")));
    }

    #[test]
    fn reset_remembers_the_pc_just_left() {
        let mut s = asked_a();
        s.switch(Some("a"), Cause::Gaze(1));
        assert_eq!(s.run(2100, 2900, &[("a", own(0.1))]), []);
        s.a.reset();
        s.switch(None, Cause::Forced);
        assert_eq!(s.run(5000, 5300, &[("a", off())]), []);
        assert_eq!(s.run(5400, 12000, &[("a", own(0.1))]), []);
    }

    #[test]
    fn a_pc_never_looked_at_is_freed_by_anyone() {
        let mut s = Sim::new();
        s.switch(Some("a"), Cause::Manual);
        assert_eq!(s.run(0, 900, &[("a", off()), ("h", away())]), []);
        s.switch(None, Cause::Manual);
        assert_eq!(s.run(1000, 1600, &[("a", off()), ("h", away())]), []);
        assert_eq!(first_ask(&s.run(1700, 3700, &[("a", own(0.1))])), Some((3700, "a")));
    }

    #[test]
    fn the_last_witness_counts() {
        // 先是主控看见，后来是 a 自己看见；离开那一刻 a 的摄像头停了
        let mut s = Sim::new();
        s.switch(Some("a"), Cause::Manual);
        assert_eq!(s.run(0, 900, &[("h", other("a"))]), []);
        assert_eq!(s.run(1000, 1900, &[("h", away()), ("a", own(0.1))]), []);
        s.switch(None, Cause::Manual);
        assert_eq!(s.run(2000, 4000, &[("h", away()), ("a", off())]), []);
        assert_eq!(s.run(4100, 10000, &[("h", away()), ("a", own(0.1))]), []);
    }

    #[test]
    fn forget_then_success_owes_nothing() {
        let mut s = asked_a();
        s.a.forget("a");
        s.switch(Some("a"), Cause::Gaze(1));
        assert_eq!(s.run(2100, 3000, &[]), []);
    }

    /// 短暂看向别处以后网络卡住：最后那份报告一直留着，不能算用户一直没看
    #[test]
    fn a_glance_then_a_stuck_network_does_not_free() {
        for (glance, stuck) in [(200u64, 0u64), (200, 400), (200, 800), (200, 1500), (200, 2300), (400, 800)] {
            for eye in [away(), other("b")] {
                let mut s = voided_a();
                let start = s.t.as_millis() as u64;
                s.run(start + 100, start + 600, &[("a", own(0.1))]);
                s.run(start + 700, start + 600 + glance, &[("a", eye.clone())]);
                s.run(start + 700 + glance, start + 600 + glance + stuck, &[]);
                let from = start + 700 + glance + stuck;
                let orders = s.run(from, from + 5000, &[("a", own(0.1))]);
                assert_eq!(first_ask(&orders), None, "看向别处 {glance} 毫秒，卡住 {stuck} 毫秒，{eye:?}");
            }
        }
        // 真的看向别处 0.7 秒：再看回来就能切
        let mut s = voided_a();
        let start = s.t.as_millis() as u64;
        s.run(start + 100, start + 800, &[("a", away())]);
        assert!(first_ask(&s.run(start + 900, start + 5000, &[("a", own(0.1))])).is_some());
    }

    /// 同上，但被瞥了一眼的那台一直在报“没开摄像头”：它的报告不能证明用户在看它
    #[test]
    fn the_glanced_pc_reporting_off_is_no_proof() {
        for stuck in [400u64, 800, 1500, 2300] {
            let mut s = voided_a();
            let start = s.t.as_millis() as u64;
            s.run(start + 100, start + 600, &[("a", own(0.1)), ("b", off())]);
            s.run(start + 700, start + 800, &[("a", other("b")), ("b", off())]);
            s.run(start + 900, start + 800 + stuck, &[("b", off())]);
            let from = start + 900 + stuck;
            let orders = s.run(from, from + 5000, &[("a", own(0.1)), ("b", off())]);
            assert_eq!(first_ask(&orders), None, "卡住 {stuck} 毫秒");
        }
    }

    /// 结论不变时每 0.5 秒报一次：看向别处 0.7 秒就该解除
    #[test]
    fn two_beats_are_enough() {
        for beat in [500u64, 520] {
            let mut s = voided_a();
            let start = s.t.as_millis() as u64;
            for t in (20..=700).step_by(20) {
                s.t = ms(start + t);
                if (t - 20) % beat == 0 {
                    s.say("a", away());
                }
                if t % 100 == 0 {
                    s.tick();
                }
            }
            assert!(first_ask(&s.run(start + 800, start + 5000, &[("a", own(0.1))])).is_some(), "{beat}");
        }
    }

    /// 关着时换回了从不报告的旧版：打开后照样能切过去
    #[test]
    fn an_old_version_installed_while_off_can_be_switched_to() {
        let mut s = Sim::new();
        s.run(0, 500, &[("a", off()), ("h", away())]);
        s.a.reset();
        assert!(first_ask(&s.run(60_000, 65_000, &[("h", other("a"))])).is_some());
    }

    /// 被控不变的结论每秒才重发一次：看向别处够久，照样解除
    #[test]
    fn reports_once_a_second_still_free() {
        for (eye, last) in [(away(), 1000u64), (nobody(), 4000)] {
            let mut s = voided_a();
            let start = s.t.as_millis() as u64 + 100;
            for t in (0..=last).step_by(100) {
                s.t = ms(start + t);
                if t % 1000 == 0 {
                    s.say("a", eye.clone());
                }
                s.tick();
            }
            assert!(s.a.voids.is_empty(), "{eye:?}");
        }
    }

    /// 目标报告过、现在没消息了：不知道那边有没有人在用，不切。断线重连后重新算
    #[test]
    fn a_target_that_went_quiet_is_not_disturbed() {
        let mut s = Sim::new();
        s.say("a", Report { eye: Eye::Off(Why::Missing), idle: 100 });
        assert_eq!(first_ask(&s.run(0, 9000, &[("h", other("a"))])), None);
        // 又有新报告，而且空闲：可以切
        assert!(first_ask(&s.run(9100, 9300, &[("h", other("a")), ("a", off())])).is_some());
        // 离线过（可能换回了旧版本）：不再要求报告
        let mut s = Sim::new();
        s.say("a", Report { eye: Eye::Off(Why::Missing), idle: 100 });
        s.online.retain(|x| x != "a");
        s.run(0, 200, &[("h", other("a"))]);
        s.online.push("a".into());
        assert!(first_ask(&s.run(300, 5000, &[("h", other("a"))])).is_some());
    }

    /// 别的电脑代看时，触发那一刻它的报告也要够新
    #[test]
    fn an_old_word_about_another_pc_does_not_trigger() {
        for (gap, asks) in [(1200u64, true), (1300, false)] {
            let mut s = Sim::new();
            s.a.secs = 1.0;
            s.at(0);
            s.say("h", other("b"));
            let orders = s.run(0, gap, &[]);
            // 只有一份报告，看的计时靠它撑着；停手刚好在 gap 时才够
            assert_eq!(first_ask(&orders), Some((1000, "b")));
            let mut s = Sim::new();
            s.a.secs = 1.0;
            s.say("h", other("b"));
            s.idle = Duration::ZERO;
            s.run(0, gap - 100, &[]);
            s.idle = Duration::from_secs(9);
            assert_eq!(matches!(s.at(gap), Order::Ask { .. }), asks, "报告在 {gap} 毫秒前");
        }
    }

    #[test]
    fn old_client_without_reports_can_be_reached() {
        let mut s = Sim::new();
        assert_eq!(first_ask(&s.run(0, 2000, &[("h", other("a"))])), Some((2000, "a")));

        // a 有报告：idle 不够不切
        let mut s = Sim::new();
        let busy = Report { eye: Eye::Off(Why::Missing), idle: 999 };
        assert_eq!(s.run(0, 4000, &[("h", other("a")), ("a", busy)]), []);

        // a 有报告但超过 1.2 秒：不切
        let mut s = Sim::new();
        s.run(0, 700, &[("h", other("a")), ("a", off())]);
        assert_eq!(s.run(800, 3200, &[("h", other("a"))]), []);
    }

    #[test]
    fn give_up_on_every_path() {
        // 名字、发之前做什么、报告、GiveUp 应在哪一刻（None = 只要恰好一次）
        type Case = (&'static str, fn(&mut Sim), Vec<(&'static str, Report)>, Option<u64>);
        let keep = || vec![("a", own(0.1))];
        let rec = Report { eye: Eye::Recording, idle: 999_999 };
        let cases: Vec<Case> = vec![
            ("看回当前电脑", |_| {}, vec![("h", own(0.1)), ("a", off())], Some(2100)),
            ("Away", |_| {}, vec![("a", away())], None),
            ("Unsure", |_| {}, vec![("a", own(0.4)), ("b", own(0.4))], None),
            ("另一台", |_| {}, vec![("b", own(0.1)), ("a", off())], Some(2100)),
            ("Recording", |_| {}, vec![("a", own(0.1)), ("b", rec)], Some(2100)),
            ("forget", |s| s.a.forget("a"), vec![], Some(2100)),
            ("离线", |s| s.online.retain(|x| x != "a"), keep(), Some(2100)),
            ("手动切到第三台", |s| s.switch(Some("b"), Cause::Manual), keep(), Some(2100)),
        ];
        for (name, act, says, at) in cases {
            let mut s = asked_a();
            act(&mut s);
            let got = give_ups(&s.run(2100, 3900, &says));
            assert_eq!(got.len(), 1, "{name}: {got:?}");
            if let Some(at) = at {
                assert_eq!(got[0], at, "{name}");
            }
        }

        // 睡眠
        let mut s = asked_a();
        assert_eq!(give_ups(&s.run(60_000, 62_000, &[])), [60_000]);

        // 成功、手动切到目标本身：不发
        for cause in [Cause::Gaze(1), Cause::Manual] {
            let mut s = asked_a();
            s.switch(Some("a"), cause);
            assert_eq!(s.run(2100, 6000, &[("a", own(0.1))]), [], "{cause:?}");
        }
    }

    #[test]
    fn blink_does_not_give_up() {
        let mut s = asked_a();
        let mut o = s.run(2100, 2400, &[("a", nobody())]);
        o.extend(s.run(2500, 3000, &[("a", own(0.1))]));
        assert!(give_ups(&o).is_empty());
        assert_eq!(first_ask(&o), Some((2500, "a")));
    }

    #[test]
    fn void_uses_this_tick() {
        let mut s = Sim::new();
        s.cur = set_cur(Some("b"), 0, Cause::Forced);
        assert_eq!(s.run(0, 1400, &[("a", own(0.1))]), []);
        s.switch(None, Cause::Manual);
        assert_eq!(s.run(1500, 10000, &[("a", off()), ("b", own(0.1))]), []);

        let mut s = asked_a();
        s.run(2100, 2100, &[("a", off()), ("b", own(0.1))]);
        s.switch(Some("a"), Cause::Gaze(1));
        // 在 a 上动过鼠标，所以不切回主控
        s.mouse = ms(50);
        s.run(2200, 2200, &[("a", off()), ("b", own(0.1))]);
        s.mouse = ms(999_999);
        let o = s.run(2300, 4100, &[("a", off()), ("b", own(0.1))]);
        assert_eq!(first_ask(&o), Some((4100, "b")));
    }

    #[test]
    fn recording_clears_release_timers() {
        let mut s = voided_a();
        let rec = Report { eye: Eye::Recording, idle: 999_999 };
        assert_eq!(s.run(2300, 2400, &[("a", away())]), []);
        assert_eq!(s.run(2500, 7500, &[("b", rec)]), []);
        assert_eq!(s.run(7600, 7600, &[("b", off()), ("a", away())]), []);
        assert_eq!(s.run(7700, 12700, &[("a", own(0.1))]), []);
    }

    #[test]
    fn secs_is_clamped() {
        for (secs, want) in [
            (1e30, 5000),
            (f32::NAN, 2000),
            (-1.0, 0),
            (0.1, 0),
            (0.5, 500),
            (f32::INFINITY, 2000),
            (f32::NEG_INFINITY, 2000),
        ] {
            let mut s = Sim::new();
            s.a.secs = secs;
            assert_eq!(first_ask(&s.run(0, 6000, &[("a", own(0.1))])), Some((want, "a")), "{secs}");
        }
    }

    #[test]
    fn zero_seconds_does_not_wait() {
        let mut s = Sim::new();
        s.a.secs = 0.0;
        // 刚操作过：仍要停手 1 秒
        s.idle = ms(900);
        assert_eq!(s.run(0, 0, &[("a", own(0.1))]), []);
        s.idle = ms(1000);
        assert_eq!(first_ask(&s.run(100, 100, &[("a", own(0.1))])), Some((100, "a")));
        // 切过去后不会马上弹回：要真的不看了才回
        s.switch(Some("a"), Cause::Gaze(1));
        assert_eq!(s.run(200, 3000, &[("a", own(0.1))]), []);
    }

    #[test]
    fn number_wraps() {
        let mut s = Sim::new();
        s.a.next_no = u32::MAX;
        let nos: Vec<u32> = s
            .run(0, 2400, &[("a", own(0.1))])
            .iter()
            .filter_map(|x| match x.1 {
                Order::Ask { no, .. } => Some(no),
                _ => None,
            })
            .collect();
        assert_eq!(nos, [0, 1, 2]);
    }

    #[test]
    fn self_report_as_other_is_ignored() {
        let mut s = Sim::new();
        assert_eq!(s.run(0, 3000, &[("a", other("a"))]), []);
        assert!(s.a.eye_of("a", ms(3000)).is_none());
        s.say("a", away());
        s.say("a", other("a"));
        assert_eq!(s.a.eye_of("a", ms(3000)), Some(&Eye::Away), "旧报告不被顶掉");
    }

    #[test]
    fn switch_before_first_tick() {
        let mut s = Sim::new();
        s.cur = set_cur(None, 3, Cause::Manual);
        assert_eq!(s.run(0, 10000, &[("a", own(0.1))]), []);
    }

    #[test]
    fn resume_voids_only_the_pc_that_was_left() {
        let at = |pc: Option<&str>, seq| Current { pc: pc.map(String::from), seq, cause: Cause::Manual };
        let voids = |a: &Arbiter| a.voids.iter().map(|v| v.pc.clone()).collect::<Vec<_>>();
        let mut a = Arbiter::new("h");
        a.resume(&at(Some("a"), 5));
        assert!(voids(&a).is_empty(), "刚建好，没有离开过谁");
        a.resume(&at(Some("a"), 9));
        assert!(voids(&a).is_empty(), "转一圈又回来");
        a.resume(&at(None, 10));
        assert_eq!(voids(&a), ["a"]);
        a.resume(&at(Some("a"), 11));
        assert_eq!(voids(&a), ["h"], "正在控制的那台不留作废");
    }

    #[test]
    fn reset_starts_over() {
        // 作废保留：暂停时钩子先回主控、裁决后关，恢复后不能跳回去。看向别处才解除
        let mut s = voided_a();
        s.a.reset();
        assert_eq!(s.a.goal(), &Goal::Nobody);
        assert!(s.a.eye_of("a", s.t).is_none());
        assert_eq!(s.run(2300, 5300, &[("a", own(0.1))]), []);
        s.run(5400, 6200, &[("a", Report { eye: Eye::Away, idle: 60_000 })]);
        assert_eq!(first_ask(&s.run(6300, 8300, &[("a", own(0.1))])), Some((8300, "a")));

        // 欠的和会欠的 GiveUp 都清掉
        let mut s = asked_a();
        s.a.reset();
        assert_eq!(s.run(2100, 3000, &[]), []);
        let mut s = asked_a();
        s.a.forget("a");
        s.a.reset();
        assert_eq!(s.run(2100, 3000, &[]), []);

        // 计时清掉
        let mut s = Sim::new();
        s.run(0, 1500, &[("a", own(0.1))]);
        s.a.reset();
        assert_eq!(first_ask(&s.run(1600, 3600, &[("a", own(0.1))])), Some((3600, "a")));
    }

    // ---- 边界 ----

    #[test]
    fn sleep_keeps_the_void() {
        let mut s = voided_a();
        assert_eq!(s.run(3_600_000, 3_610_000, &[("a", own(0.1))]), []);

        // 睡眠清掉解除计时
        let mut s = voided_a();
        assert_eq!(s.run(2300, 2400, &[("a", away())]), []);
        // 醒来那次 tick 会丢掉报告，所以下一帧才报 Away
        assert_eq!(s.run(5000, 5000, &[]), []);
        assert_eq!(s.run(5100, 5100, &[("a", away())]), []);
        assert_eq!(s.run(5200, 10000, &[("a", own(0.1))]), []);
    }

    #[test]
    fn new_target_restarts_the_wait() {
        let mut s = Sim::new();
        assert_eq!(s.run(0, 1900, &[("a", own(0.1))]), []);
        let o = s.run(2000, 4000, &[("a", off()), ("b", own(0.1))]);
        assert_eq!(first_ask(&o), Some((4000, "b")));
    }

    #[test]
    fn release_boundaries() {
        let looked_back = |s: &mut Sim, from: u64| {
            let says = [("a", own(0.1)), ("b", off()), ("c", off())];
            first_ask(&s.run(from, from + 5000, &says)).map(|x| x.0 - from)
        };
        for (len, want) in [(400, None), (600, Some(2000))] {
            let mut s = voided_a();
            s.run(2300, 2300 + len, &[("a", away())]);
            assert_eq!(looked_back(&mut s, 2400 + len), want, "Away {len}");

            let mut s = voided_a();
            s.run(2300, 2300 + len, &[("a", off()), ("b", own(0.1))]);
            assert_eq!(looked_back(&mut s, 2400 + len), want, "另一台 {len}");
        }
        let mut s = voided_a();
        s.run(2300, 2600, &[("a", off()), ("b", own(0.1))]);
        s.run(2700, 3000, &[("b", off()), ("c", own(0.1))]);
        assert_eq!(looked_back(&mut s, 3100), None, "b 接 c 各 0.3 秒");
    }

    #[test]
    fn away_and_nobody_do_not_add_up() {
        let mut s = voided_a();
        for i in 0..3 {
            let t = 2300 + i * 2600;
            assert_eq!(s.run(t, t + 400, &[("a", away())]), []);
            assert_eq!(s.run(t + 500, t + 2500, &[("a", nobody())]), []);
        }
        assert_eq!(s.run(10100, 15000, &[("a", own(0.1))]), []);
    }

    #[test]
    fn target_idle_boundary() {
        let mut s = Sim::new();
        assert_eq!(s.run(0, 4000, &[("a", own_i(0.1, 999))]), []);
        assert_eq!(first_ask(&s.run(4100, 4100, &[("a", own_i(0.1, 1000))])), Some((4100, "a")));
    }

    #[test]
    fn reports_are_bounded() {
        let max = crate::protocol::MAX_MACHINES;
        let mut s = Sim::new();
        s.online = (0..max + 4).map(|i| format!("p{i}")).collect();
        for id in s.online.clone() {
            s.say(&id, off());
        }
        assert_eq!(s.a.got.len(), max);
        s.run(0, 2500, &[]);
        assert_eq!(s.a.got.len(), max);
        s.run(2600, 2600, &[]);
        assert_eq!(s.a.got.len(), 0, "过期的删掉");
        s.say("gone", off());
        s.run(2700, 2700, &[]);
        assert_eq!(s.a.got.len(), 0, "不在线的删掉");
    }

    // ---- 不看了就切回 ----

    /// 从主控看着 a 切过去，看到 2.9 秒。
    fn peek_a() -> Sim {
        let mut s = asked_a();
        s.switch(Some("a"), Cause::Gaze(1));
        assert_eq!(s.run(2100, 2900, &[("a", own(0.1))]), []);
        s
    }

    #[test]
    fn looking_off_goes_back() {
        // 主控没有摄像头：只有 a 的报告
        for (r, max) in [(away(), 3700), (other("h"), 3700), (nobody(), 6200)] {
            let mut s = peek_a();
            let (t, to) = first_ask(&s.run(3000, 7000, &[("a", r)])).map(|(t, to)| (t, to.to_string())).expect("应切回");
            assert_eq!(to, "h");
            assert!(t >= 3400 && t <= max, "{t}");
            // 切回以后不再动；再看 a 又能切过去
            s.switch(None, Cause::Gaze(2));
            assert_eq!(s.run(7100, 9000, &[("a", away())]), []);
            assert_eq!(first_ask(&s.run(9100, 11200, &[("a", own(0.1))])), Some((11100, "a")));
        }
    }

    #[test]
    fn looking_off_the_host_goes_back_to_the_client() {
        // 有摄像头的是主控，原来在 a；a 只报告没有摄像头
        let mut s = Sim::new();
        s.cur = set_cur(Some("a"), 0, Cause::Manual);
        assert_eq!(first_ask(&s.run(0, 2000, &[("h", own(0.1)), ("a", off())])), Some((2000, "h")));
        s.switch(None, Cause::Gaze(1));
        assert_eq!(s.run(2100, 2900, &[("h", own(0.1)), ("a", off())]), []);
        // 有人正在用 a 自己的键鼠：先不切
        let busy = Report { idle: 500, ..off() };
        assert_eq!(s.run(3000, 4500, &[("h", away()), ("a", busy)]), []);
        assert_eq!(first_ask(&s.run(4600, 4700, &[("h", away()), ("a", off())])), Some((4600, "a")));
    }

    #[test]
    fn using_the_mouse_stays() {
        let mut s = peek_a();
        // 3.0 秒动了一下鼠标
        for t in (3000..=20_000).step_by(100) {
            (s.idle, s.mouse) = (ms(t - 3000), ms(t - 3000));
            assert_eq!(s.run(t, t, &[("a", if t < 5000 { own(0.1) } else { away() })]), [], "{t}");
        }
        // 刚切过去、裁决还没看到时就动了，也算
        let mut s = asked_a();
        s.switch(Some("a"), Cause::Gaze(1));
        for t in (2100..=20_000).step_by(100) {
            (s.idle, s.mouse) = (ms(t - 2050), ms(t - 2050));
            assert_eq!(s.run(t, t, &[("a", away())]), [], "{t}");
        }
    }

    #[test]
    fn typing_does_not_make_it_stay() {
        let mut s = peek_a();
        // 3.0 到 5.0 秒一直在打字，没动鼠标；3.0 秒起就不看 a 了
        let mut first = None;
        for t in (3000..=8000).step_by(100) {
            s.idle = ms(t - t.min(5000));
            first = first.or(first_ask(&s.run(t, t, &[("a", away())])).map(|(t, to)| (t, to.to_string())));
        }
        assert_eq!(first, Some((6000, "h".to_string())), "打字时不切，停手 1 秒后切回");
    }

    #[test]
    fn blink_or_silence_does_not_go_back() {
        let mut s = peek_a();
        assert_eq!(s.run(3000, 3300, &[("a", away())]), []);
        assert_eq!(s.run(3400, 4000, &[("a", own(0.1))]), []);
        assert_eq!(s.run(4100, 6000, &[("a", nobody())]), [], "手挡住脸");
        assert_eq!(s.run(6100, 7000, &[("a", own(0.1))]), []);
        assert_eq!(s.run(7100, 20_000, &[]), [], "没有报告");
        assert_eq!(s.run(20_100, 30_000, &[("a", off())]), [], "摄像头停了");
    }

    #[test]
    fn manual_switch_never_goes_back() {
        let mut s = Sim::new();
        assert_eq!(s.run(0, 900, &[("a", own(0.1))]), []);
        s.switch(Some("a"), Cause::Manual);
        assert_eq!(s.run(1000, 20_000, &[("a", away())]), []);
        // 看着切过去后又手动去了别处
        let mut s = peek_a();
        s.switch(Some("b"), Cause::Manual);
        assert_eq!(s.run(3000, 20_000, &[("a", away())]), []);
    }

    #[test]
    fn a_refused_return_repeats_until_looking_again() {
        let mut s = peek_a();
        let o = s.run(3000, 5000, &[("a", away())]);
        assert!(o.len() > 5 && o.iter().all(|x| matches!(&x.1, Order::Ask { to, .. } if to == "h")), "{o:?}");
        assert_eq!(give_ups(&s.run(5100, 6000, &[("a", own(0.1))])), [5100]);
        assert!(first_ask(&s.run(6100, 7000, &[("a", away())])).is_some(), "再次不看，还是切回");
    }

    #[test]
    fn two_peeks_go_back_to_the_first() {
        let mut s = peek_a();
        s.switch(Some("b"), Cause::Gaze(2));
        assert_eq!(s.run(3000, 3900, &[("a", off()), ("b", own(0.1))]), []);
        assert_eq!(first_ask(&s.run(4000, 5000, &[("a", off()), ("b", away())])).map(|x| x.1), Some("h"));
    }

    #[test]
    fn looking_at_a_third_pc_goes_home_first() {
        let mut s = peek_a();
        let says = [("a", off()), ("b", own(0.1))];
        let t = first_ask(&s.run(3000, 3700, &says)).map(|(t, to)| (t, to.to_string())).expect("应切回");
        assert_eq!(t.1, "h");
        s.switch(None, Cause::Gaze(2));
        assert_eq!(first_ask(&s.run(3800, 6000, &says)), Some((5000, "b")), "看 b 的计时不重来");
    }

    #[test]
    fn home_offline_or_turned_off_stays() {
        let mut s = Sim::new();
        s.cur = set_cur(Some("b"), 0, Cause::Manual);
        assert_eq!(first_ask(&s.run(0, 2000, &[("a", own(0.1))])), Some((2000, "a")));
        s.switch(Some("a"), Cause::Gaze(1));
        s.run(2100, 2900, &[("a", own(0.1))]);
        s.online.retain(|x| x != "b");
        assert_eq!(s.run(3000, 5000, &[("a", away())]), []);
        s.online.push("b".into());
        assert_eq!(s.run(5100, 9000, &[("a", away())]), [], "重连后不跳");

        let mut s = peek_a();
        s.a.reset();
        let cur = s.cur.clone();
        s.a.resume(&cur);
        assert_eq!(s.run(3000, 9000, &[("a", away())]), []);
    }

    // ---- 随机 ----

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
        fn hit(&mut self, percent: u64) -> bool {
            self.below(100) < percent
        }
    }

    const IDS: [&str; 4] = ["h", "a", "b", "c"];

    /// 一个场景：每台要报什么（None = 不报）。多半有人在看某一台。
    fn scene(r: &mut Rng) -> [Option<Eye>; 4] {
        let target = r.below(4) as usize;
        let kind = r.below(10);
        std::array::from_fn(|i| match (kind, r.below(6)) {
            (0..=5, _) if i == target && kind != 5 => Some(Eye::Own { off: 0.1 }),
            (5, 0..=2) if i != target => Some(Eye::Other { pc: IDS[target].into() }),
            (6, 0..=3) => Some(Eye::Away),
            (7, 0..=3) => Some(Eye::Nobody),
            (8, 0) => Some(Eye::Recording),
            (9, 0) => Some(Eye::Own { off: 0.2 }),
            (_, 1) => None,
            (_, 2) if kind > 5 => Some(Eye::Other { pc: IDS[r.below(4) as usize].into() }),
            _ => Some(Eye::Off(Why::Missing)),
        })
    }

    #[test]
    fn random_runs_keep_the_rules() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut asks, mut gives, mut successes, mut held) = (0u32, 0u32, 0u32, 0u32);
        for game in 0..2000 {
            let mut a = Arbiter::new("h");
            a.secs = [1.0, 1.5, 2.0][r.below(3) as usize];
            let need = ms(1000 + (a.secs * 1000.0) as u64);
            let mut t = 0u64;
            let mut input = None;
            let mut cur = Current::default();
            let mut online = [true; 4];
            let mut says = scene(&mut r);
            let mut last_pc: Option<String> = None;
            // 手动离开后不许再 Ask 的那台
            let mut banned: Option<String> = None;
            // 发过 Ask、还没结束的目标
            let mut open: Option<String> = None;
            let mut gaze: Option<(u32, String)> = None;
            // 连着看着切换时离开过的电脑：不看了可以回去
            let mut homes: Vec<String> = Vec::new();
            for step in 0..300 {
                t += 100;
                if gaze.is_none() && r.below(200) == 0 {
                    t += 200 + r.below(2800);
                }
                let mut changed = None;
                if r.hit(3) {
                    says = scene(&mut r);
                }
                if r.hit(1) {
                    input = Some(t);
                }
                if r.hit(1) {
                    let i = 1 + r.below(3) as usize;
                    online[i] = !online[i];
                    if !online[i] {
                        a.forget(IDS[i]);
                        if cur.pc.as_deref() == Some(IDS[i]) {
                            changed = Some((None, Cause::Forced));
                        }
                    }
                }
                if r.hit(1) {
                    let i = r.below(4) as usize;
                    if online[i] {
                        let cause = if r.hit(50) { Cause::Manual } else { Cause::Forced };
                        changed = Some(((i > 0).then(|| IDS[i].to_string()), cause));
                    }
                }
                if changed.is_none() && r.hit(10) {
                    if let Some((no, to)) = gaze.take() {
                        if to == "h" || online[IDS.iter().position(|x| *x == to).unwrap()] {
                            changed = Some(((to != "h").then_some(to), Cause::Gaze(no)));
                        }
                    }
                }
                let changed = changed.map(|(pc, cause)| {
                    let was = cur.pc.clone().unwrap_or_else(|| "h".into());
                    match cause {
                        Cause::Gaze(_) => homes.push(was),
                        _ => homes.clear(),
                    }
                    cur = Current { pc, seq: cur.seq + 1, cause };
                    cause
                });
                let cur_pc = cur.pc.clone().unwrap_or_else(|| "h".into());
                if changed.is_some() {
                    gaze = None;
                    if open.as_ref() == Some(&cur_pc) {
                        open = None;
                        successes += 1;
                    }
                }
                if step % 2 == 0 {
                    for i in 0..4 {
                        if let (true, Some(eye)) = (online[i], &says[i]) {
                            let idle = if r.hit(10) { 500 } else { 5000 };
                            a.report(IDS[i], Report { eye: eye.clone(), idle }, ms(t));
                        }
                    }
                }
                let idle = input.map_or(ms(999_999), |x| ms(t - x));
                let order = a.tick(ms(t), &cur, idle, idle, &|id| {
                    IDS.iter().position(|x| *x == id).is_some_and(|i| online[i])
                });
                let at = format!("局 {game} 步 {step}");

                if let Goal::Pc(p) = a.goal() {
                    last_pc = Some(p.clone());
                }
                match changed {
                    Some(Cause::Gaze(_)) => banned = None,
                    Some(_) => banned = last_pc.clone(),
                    None => {}
                }
                let real_nobody = *a.goal() == Goal::Nobody
                    && IDS.iter().any(|id| a.eye_of(id, ms(t)) == Some(&Eye::Nobody));
                let freed = match a.goal() {
                    Goal::Away => true,
                    Goal::Pc(p) => banned.as_ref() != Some(p),
                    _ => real_nobody,
                };
                if freed {
                    banned = None;
                }
                held += u32::from(banned.is_some());

                match order {
                    Order::Ask { no, to } => {
                        asks += 1;
                        assert_ne!(to, cur_pc, "{at}: Ask 当前电脑");
                        assert!(online[IDS.iter().position(|x| *x == to).unwrap()], "{at}: Ask 离线电脑");
                        let need = if homes.contains(&to) { ms(1000) } else { need };
                        assert!(idle >= need, "{at}: idle {idle:?}");
                        assert_ne!(banned.as_ref(), Some(&to), "{at}: 手动离开后跳回去");
                        open = Some(to.clone());
                        gaze = Some((no, to));
                    }
                    Order::GiveUp => {
                        gives += 1;
                        assert!(open.take().is_some(), "{at}: 多余的 GiveUp");
                    }
                    Order::Rest => {}
                }
            }
        }
        // 各种情形都确实跑到了
        assert!(
            asks > 2000 && gives > 500 && successes > 500 && held > 5000,
            "{asks} {gives} {successes} {held}"
        );
    }
}
