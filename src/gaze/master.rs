//! 裁决线程：收各台的报告，每 0.1 秒问一次 `Arbiter`，该切换时向钩子线程发请求。
//!
//! `Hands` 只在裁决线程里调用，调用时不持有锁，所以里面可以反过来调用 `Master`。

use super::arbiter::{Arbiter, Order, STALE};
use super::{Cause, Current, Eye, Report, Request};
use crate::protocol::MAX_MACHINES;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

/// 全部由 app 接好。要短：卡住会耽误裁决。
pub struct Hands {
    pub current: Box<dyn Fn() -> Current + Send>,
    pub idle: Box<dyn Fn() -> Duration + Send>,
    /// 主控的鼠标多久没动了
    pub mouse: Box<dyn Fn() -> Duration + Send>,
    /// 主控自己恒为 true
    pub online: Box<dyn Fn(&str) -> bool + Send>,
    pub ask: Box<dyn Fn(Request) + Send>,
    /// 不再请求了：撤掉“没能切换”的提示
    pub give_up: Box<dyn Fn() + Send>,
    /// 切成功了，让这台亮一下。参数：电脑编号，可以是主控
    pub cue: Box<dyn Fn(&str) + Send>,
}

const TICK: Duration = Duration::from_millis(100);
/// `drop` 最多等裁决线程这么久。
const DROP_WAIT: Duration = Duration::from_secs(1);
/// 记住最近这么多个发出的请求。
const SENT: usize = 16;

/// 一台电脑最近的报告。
struct Last {
    id: String,
    /// None = 断开
    report: Option<Report>,
    at: Instant,
    /// 裁决线程上次看过以后断开过
    gone: bool,
    /// 裁决线程还没看过
    new: bool,
}

struct State {
    on: bool,
    secs: f32,
    /// 关过一次，即使裁决线程还没来得及看到，又打开了
    was_off: bool,
    last: Vec<Last>,
    /// 太多而被挤掉的，等裁决线程忘记
    evicted: Vec<String>,
    closed: bool,
    /// `drop` 已经返回，什么都不能再调用
    left: bool,
    done: bool,
}

struct Inner {
    state: Mutex<State>,
    cv: Condvar,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Master {
    inner: Arc<Inner>,
    /// None = 线程没建成
    thread: Option<ThreadId>,
}

impl Master {
    /// 刚建好时是关着的。
    pub fn start(host: &str, hands: Hands) -> Master {
        let state = State { on: false, secs: 2.0, was_off: false, last: Vec::new(), evicted: Vec::new(), closed: false, left: false, done: false };
        let inner = Arc::new(Inner { state: Mutex::new(state), cv: Condvar::new() });
        let (i, host) = (inner.clone(), host.to_string());
        let made = thread::Builder::new().name("gaze-master".into()).spawn(move || {
            let mut w = Worker { inner: i.clone(), hands, host, bad: Vec::new() };
            if catch_unwind(AssertUnwindSafe(|| w.run())).is_err() {
                log::error!("看屏幕：裁决线程出错，已停用");
                w.call("give_up", |h| (h.give_up)());
            }
            // 先放掉 hands，再算退出：里面可能还拿着别的部件
            let _ = catch_unwind(AssertUnwindSafe(move || drop(w)));
            i.lock().done = true;
            i.cv.notify_all();
        });
        let thread = match made {
            Ok(h) => Some(h.thread().id()),
            Err(e) => {
                log::error!("看屏幕：建不了裁决线程：{e}");
                None
            }
        };
        Master { inner, thread }
    }

    /// on = 总开关开着且没有暂停。值没变时不影响计时。
    pub fn set(&self, on: bool, secs: f32) {
        let mut s = self.inner.lock();
        let was = s.on;
        s.was_off |= was && !on;
        s.on = on;
        s.secs = secs;
        if was != on {
            self.inner.cv.notify_all();
        }
    }

    /// None = 断开。可以在任何线程调用，马上返回。
    pub fn report(&self, id: &str, r: Option<Report>) {
        // 不合格的整份忽略，和 Arbiter 一致
        if r.as_ref().is_some_and(|r| !r.valid() || matches!(&r.eye, Eye::Other { pc } if pc == id)) {
            return;
        }
        let mut s = self.inner.lock();
        let i = match s.last.iter().position(|l| l.id == id) {
            Some(i) => i,
            None if r.is_none() => return,
            None => {
                if s.last.len() >= MAX_MACHINES {
                    // 先让位的是断开的，再是最久没消息的
                    let i = (0..s.last.len()).min_by_key(|&i| (s.last[i].report.is_some(), s.last[i].at)).unwrap_or(0);
                    let old = s.last.remove(i).id;
                    s.evicted.retain(|e| *e != old);
                    if s.evicted.len() >= MAX_MACHINES {
                        s.evicted.remove(0);
                    }
                    s.evicted.push(old);
                }
                s.last.push(Last { id: id.to_string(), report: None, at: Instant::now(), gone: false, new: true });
                s.last.len() - 1
            }
        };
        let l = &mut s.last[i];
        l.gone |= r.is_none();
        l.report = r;
        l.at = Instant::now();
        l.new = true;
    }

    /// 这台最近的结论。关着时也能查；断开或太久没消息是 None。
    pub fn eye(&self, id: &str) -> Option<Eye> {
        let s = self.inner.lock();
        let l = s.last.iter().find(|l| l.id == id && l.at.elapsed() <= STALE)?;
        l.report.as_ref().map(|r| r.eye.clone())
    }
}

impl Drop for Master {
    /// 裁决线程先撤掉提示再退出。返回后不再调用 `Hands`；例外：它刚看完 `left`、还没调用，
    /// 就被系统晾了超过 1 秒。所以 `Hands` 晚到一次也不能出错。
    /// 在 `Hands` 里放掉自己时，不能等自己，提示也来不及撤。
    fn drop(&mut self) {
        let mut s = self.inner.lock();
        s.closed = true;
        self.inner.cv.notify_all();
        if self.thread.is_some() && self.thread != Some(thread::current().id()) {
            s = self.inner.cv.wait_timeout_while(s, DROP_WAIT, |s| !s.done).unwrap_or_else(|e| e.into_inner()).0;
        }
        s.left = true;
    }
}

/// 裁决线程自己的状态。
struct Worker {
    inner: Arc<Inner>,
    hands: Hands,
    host: String,
    /// 已经记过日志的出错闭包
    bad: Vec<&'static str>,
}

impl Worker {
    /// 调用一个闭包。`drop` 返回后不调用；出错时返回 None，同一个只记一次日志。
    fn call<T>(&mut self, what: &'static str, f: impl FnOnce(&Hands) -> T) -> Option<T> {
        if self.inner.lock().left {
            return None;
        }
        let r = catch_unwind(AssertUnwindSafe(|| f(&self.hands))).ok();
        if r.is_none() && !self.bad.contains(&what) {
            self.bad.push(what);
            log::error!("看屏幕：{what} 出错");
        }
        r
    }

    fn run(&mut self) {
        let start = Instant::now();
        let mut arb = Arbiter::new(&self.host);
        let mut on = false;
        let mut resume = false;
        // 打开以后第一次读到的序号不算切换：可能是上一个 Master 留下的，编号还会相同
        let mut seq = None;
        let mut sent: Vec<(u32, String)> = Vec::new();
        loop {
            let (want, news) = {
                let mut s = self.inner.lock();
                while !s.closed && !s.on && !on {
                    s = self.inner.cv.wait(s).unwrap_or_else(|e| e.into_inner());
                }
                if s.closed {
                    drop(s);
                    if on {
                        self.call("give_up", |h| (h.give_up)());
                    }
                    return;
                }
                let restart = std::mem::take(&mut s.was_off) || !s.on || !on;
                if restart && on {
                    drop(s);
                    on = false;
                    arb.reset();
                    self.call("give_up", |h| (h.give_up)());
                    continue;
                }
                arb.secs = s.secs;
                // 刚打开时全部报告都要交给裁决，时刻照旧
                let fresh = !on;
                let mut news: Vec<_> = std::mem::take(&mut s.evicted).into_iter().map(|id| (id, true, None, start)).collect();
                for l in s.last.iter_mut().filter(|l| l.new || fresh) {
                    news.push((l.id.clone(), l.gone, l.report.clone(), l.at));
                    (l.new, l.gone) = (false, false);
                }
                s.last.retain(|l| l.report.is_some());
                (s.on, news)
            };
            if want && !on {
                on = true;
                resume = true;
                seq = None;
                sent.clear();
            }
            for (id, gone, r, at) in news {
                if gone {
                    arb.forget(&id);
                }
                if let Some(r) = r {
                    arb.report(&id, r, at.saturating_duration_since(start));
                }
            }

            // 请求的时刻从这里算：后面的闭包若卡住，钩子线程要能看出它过期了
            let at = Instant::now();
            let cur = self.call("current", |h| (h.current)());
            let idle = self.call("idle", |h| (h.idle)()).unwrap_or_default();
            let mouse = self.call("mouse", |h| (h.mouse)()).unwrap_or_default();
            if let Some(cur) = cur {
                if std::mem::take(&mut resume) {
                    arb.resume(&cur);
                }
                if seq.replace(cur.seq).is_some_and(|old| old != cur.seq) {
                    let pc = cur.pc.as_deref().unwrap_or(&self.host);
                    // 只记电脑和原因（Gaze = 看屏幕，Manual = 手动，Forced = 断线、暂停、锁屏或管理员窗口）。
                    // 钩子线程不能写日志，所以记在这里
                    log::info!("切换到 {}（{:?}）", cur.pc.as_deref().map_or("主控", |id| id.get(..6).unwrap_or(id)), cur.cause);
                    if matches!(cur.cause, Cause::Gaze(no) if sent.iter().any(|(n, to)| *n == no && to == pc)) {
                        let pc = pc.to_string();
                        self.call("cue", |h| (h.cue)(&pc));
                    }
                }
                let now = start.elapsed();
                let order = {
                    let me = std::cell::RefCell::new(&mut *self);
                    arb.tick(now, &cur, idle, mouse, &|id| me.borrow_mut().call("online", |h| (h.online)(id)).unwrap_or(false))
                };
                match order {
                    Order::Rest => {}
                    Order::GiveUp => {
                        self.call("give_up", |h| (h.give_up)());
                    }
                    Order::Ask { no, to } => {
                        // 前面的闭包可能花了时间，期间关掉了就不再请求
                        let s = self.inner.lock();
                        let still = s.on && !s.was_off && !s.closed;
                        drop(s);
                        if still {
                            if sent.len() >= SENT {
                                sent.remove(0);
                            }
                            sent.push((no, to.clone()));
                            self.call("ask", |h| (h.ask)(Request { no, to, at }));
                        }
                    }
                }
            }
            // 晚了就从现在重新算起，不补
            let s = self.inner.lock();
            drop(self.inner.cv.wait_timeout_while(s, TICK, |s| !s.closed && s.on && !s.was_off));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gaze::Why;
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::thread::sleep;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn own() -> Report {
        Report { eye: Eye::Own { off: 0.1 }, idle: 60_000 }
    }

    #[derive(Default)]
    struct Seen {
        asks: Vec<(Instant, Request)>,
        cues: Vec<String>,
        give_ups: usize,
        /// 任何闭包被调用的次数
        calls: usize,
    }

    /// `f` 每 50 毫秒做一次；做到 `ok` 为真，或者过了 `limit`。
    fn until(limit: Duration, mut f: impl FnMut(), ok: impl Fn() -> bool) -> bool {
        let end = Instant::now() + limit;
        while !ok() {
            if Instant::now() > end {
                return false;
            }
            f();
            sleep(ms(50));
        }
        true
    }

    struct Rig {
        m: Arc<Master>,
        cur: Arc<Mutex<Current>>,
        seen: Arc<Mutex<Seen>>,
        /// 每次读 current 时先睡这么久，模仿线程被挂起
        stall: Arc<Mutex<Duration>>,
        /// 所有闭包都出错
        bad: Arc<AtomicBool>,
    }

    impl Rig {
        fn new(cur: Current) -> Rig {
            let cur = Arc::new(Mutex::new(cur));
            let seen: Arc<Mutex<Seen>> = Arc::default();
            let stall: Arc<Mutex<Duration>> = Arc::default();
            let bad = Arc::new(AtomicBool::new(false));
            let note = |seen: &Arc<Mutex<Seen>>| {
                let (s, bad) = (seen.clone(), bad.clone());
                move |f: &dyn Fn(&mut Seen)| {
                    {
                        let mut s = s.lock().unwrap();
                        s.calls += 1;
                        f(&mut s);
                    }
                    assert!(!bad.load(SeqCst), "故意出错");
                }
            };
            let (n1, n2, n3, n4, n5, n6) = (note(&seen), note(&seen), note(&seen), note(&seen), note(&seen), note(&seen));
            let (c, st) = (cur.clone(), stall.clone());
            let hands = Hands {
                current: Box::new(move || {
                    let t = *st.lock().unwrap();
                    sleep(t);
                    n1(&|_| {});
                    c.lock().unwrap().clone()
                }),
                mouse: Box::new(|| Duration::from_secs(600)),
                idle: Box::new(move || {
                    n2(&|_| {});
                    Duration::from_secs(600)
                }),
                online: Box::new(move |_| {
                    n3(&|_| {});
                    true
                }),
                ask: Box::new(move |r| n4(&|s| s.asks.push((Instant::now(), r.clone())))),
                give_up: Box::new(move || n5(&|s| s.give_ups += 1)),
                cue: Box::new(move |id| n6(&|s| s.cues.push(id.to_string()))),
            };
            Rig { m: Arc::new(Master::start("host", hands)), cur, seen, stall, bad }
        }
        fn switched(&self, pc: Option<&str>, cause: Cause) {
            let mut c = self.cur.lock().unwrap();
            *c = Current { pc: pc.map(String::from), seq: c.seq + 1, cause };
        }
        fn asks(&self) -> usize {
            self.seen.lock().unwrap().asks.len()
        }
        fn give_ups(&self) -> usize {
            self.seen.lock().unwrap().give_ups
        }
        fn cues(&self) -> Vec<String> {
            self.seen.lock().unwrap().cues.clone()
        }
        /// 一直报告在看 `id`，直到有新的请求；返回请求。
        fn look(&self, id: &str) -> Request {
            let n = self.asks();
            assert!(until(ms(8000), || self.m.report(id, Some(own())), || self.asks() > n), "没有请求");
            self.seen.lock().unwrap().asks[n].1.clone()
        }
        /// 报告在看 `id` 这么久，返回期间的请求数。
        fn look_for(&self, id: &str, t: Duration) -> usize {
            let n = self.asks();
            until(t, || self.m.report(id, Some(own())), || false);
            self.asks() - n
        }
    }

    fn at_home() -> Current {
        Current { pc: None, seq: 0, cause: Cause::Manual }
    }

    #[test]
    fn asks_and_cues_once() {
        let r = Rig::new(at_home());
        r.m.set(true, 1.0);
        let t = Instant::now();
        let q = r.look("a");
        assert_eq!(q.to, "a");
        assert!(t.elapsed() >= ms(900), "太早：{:?}", t.elapsed());
        r.switched(Some("a"), Cause::Gaze(q.no));
        assert!(until(ms(5000), || {}, || !r.cues().is_empty()));
        // 继续看着已经切到的那台：不再请求，也不再闪
        let n = r.look_for("a", ms(500));
        assert_eq!((n, r.cues()), (0, vec!["a".to_string()]));
    }

    #[test]
    fn going_home_cues_the_host() {
        let r = Rig::new(Current { pc: Some("a".into()), seq: 3, cause: Cause::Manual });
        r.m.set(true, 1.0);
        let q = r.look("host");
        assert_eq!(q.to, "host");
        r.switched(None, Cause::Gaze(q.no));
        assert!(until(ms(5000), || {}, || !r.cues().is_empty()));
        assert_eq!(r.cues(), ["host"]);
    }

    #[test]
    fn other_switches_have_no_cue() {
        let r = Rig::new(at_home());
        r.m.set(true, 1.0);
        let q = r.look("a");
        for (pc, cause) in [
            (Some("a"), Cause::Manual),
            (None, Cause::Forced),
            (Some("a"), Cause::Gaze(q.no + 100)), // 不是自己发的
            (Some("b"), Cause::Gaze(q.no)),       // 编号对，电脑不对
        ] {
            r.switched(pc, cause);
            sleep(ms(300));
        }
        assert!(r.cues().is_empty(), "{:?}", r.cues());
    }

    #[test]
    fn a_leftover_from_the_last_master_is_not_cued() {
        // 上一个 Master 的第 1 号请求刚切成功；新的第 1 号还没成功
        let r = Rig::new(Current { pc: Some("a".into()), seq: 7, cause: Cause::Gaze(1) });
        r.m.set(true, 1.0);
        let q = r.look("b");
        assert_eq!(q.no, 1, "编号会重复，这正是要测的");
        sleep(ms(300));
        assert!(r.cues().is_empty());
    }

    /// 读“当前电脑”时卡住：请求的时刻要算卡住之前，钩子线程才看得出它过期了
    #[test]
    fn a_request_is_dated_before_the_stall() {
        let r = Rig::new(at_home());
        *r.stall.lock().unwrap() = ms(200);
        r.m.set(true, 1.0);
        let q = r.look("a");
        let sent = r.seen.lock().unwrap().asks[0].0;
        assert!(sent.duration_since(q.at) >= ms(200), "{:?}", sent.duration_since(q.at));
    }

    #[test]
    fn off_means_silent_but_known() {
        let r = Rig::new(at_home());
        assert_eq!(r.look_for("a", ms(1500)), 0);
        assert_eq!(r.seen.lock().unwrap().calls, 0, "关着时什么都不调用");
        assert_eq!(r.m.eye("a"), Some(Eye::Own { off: 0.1 }));
        assert_eq!(r.m.eye("b"), None);
        // 太久没消息
        r.m.inner.lock().last[0].at -= STALE;
        assert_eq!(r.m.eye("a"), None);
        // 不合格的不改变已有的
        r.m.report("a", Some(own()));
        r.m.report("a", Some(Report { eye: Eye::Other { pc: "a".into() }, idle: 0 }));
        r.m.report("a", Some(Report { eye: Eye::Own { off: f32::NAN }, idle: 0 }));
        assert_eq!(r.m.eye("a"), Some(Eye::Own { off: 0.1 }));
        r.m.report("a", None);
        assert_eq!(r.m.eye("a"), None);
    }

    #[test]
    fn turning_on_starts_fresh() {
        let r = Rig::new(at_home());
        r.look_for("a", ms(1500));
        let t = Instant::now();
        r.m.set(true, 1.0);
        r.look("a");
        assert!(t.elapsed() >= ms(900), "关着时看的不算：{:?}", t.elapsed());
        // 关了马上又开，也要重新算
        let t = Instant::now();
        r.m.set(false, 1.0);
        r.m.set(true, 1.0);
        let n = r.asks();
        assert!(until(ms(8000), || r.m.report("a", Some(own())), || {
            r.seen.lock().unwrap().asks[n..].iter().any(|(at, _)| *at > t + ms(300))
        }));
        let first = r.seen.lock().unwrap().asks.iter().map(|a| a.0).find(|at| *at > t + ms(300)).unwrap();
        assert!(first - t >= ms(900), "{:?}", first - t);
    }

    #[test]
    fn setting_the_same_again_does_not_restart() {
        let r = Rig::new(at_home());
        // 中途只改秒数也要生效
        r.m.set(true, 60.0);
        let t = Instant::now();
        let asked = until(ms(8000), || {
            r.m.set(true, 1.0);
            r.m.report("a", Some(own()));
        }, || r.asks() > 0);
        assert!(asked && t.elapsed() < ms(4000));
    }

    #[test]
    fn turning_off_takes_the_hint_away_once() {
        let r = Rig::new(at_home());
        r.m.set(true, 1.0);
        r.look("a");
        r.m.set(false, 1.0);
        r.m.set(false, 1.0);
        assert!(until(ms(5000), || {}, || r.give_ups() == 1));
        let n = r.asks();
        r.look_for("a", ms(400));
        assert_eq!((r.asks(), r.give_ups()), (n, 1));
    }

    #[test]
    fn looking_away_gives_up() {
        let r = Rig::new(at_home());
        r.m.set(true, 1.0);
        r.look("a");
        assert!(until(ms(8000), || r.m.report("a", Some(Report { eye: Eye::Away, idle: 60_000 })), || r.give_ups() == 1));
    }

    #[test]
    fn a_disconnected_pc_is_forgotten() {
        // 看了一会儿以后断开又连上：要重新看满
        let r = Rig::new(at_home());
        r.m.set(true, 2.0);
        assert_eq!(r.look_for("a", ms(1200)), 0);
        r.m.report("a", None);
        let t = Instant::now();
        r.look("a");
        assert!(t.elapsed() >= ms(1800), "{:?}", t.elapsed());
    }

    #[test]
    fn stopping_is_quick_and_final() {
        let r = Rig::new(at_home());
        r.m.set(true, 1.0);
        r.look("a");
        let t = Instant::now();
        let Rig { m, seen, .. } = r;
        drop(m);
        assert!(t.elapsed() < ms(900), "{:?}", t.elapsed());
        let (g, n) = { let s = seen.lock().unwrap(); (s.give_ups, s.calls) };
        assert!(g >= 1, "停止时撤掉提示");
        sleep(ms(300));
        assert_eq!(seen.lock().unwrap().calls, n, "返回后不再调用");
    }

    #[test]
    fn a_stuck_hand_cannot_hold_or_come_back() {
        let r = Rig::new(at_home());
        *r.stall.lock().unwrap() = ms(2500);
        r.m.set(true, 1.0);
        sleep(ms(200));
        let t = Instant::now();
        let Rig { m, seen, .. } = r;
        drop(m);
        assert!(t.elapsed() < ms(2000), "{:?}", t.elapsed());
        sleep(ms(2600).saturating_sub(t.elapsed()));
        // 卡住的那一次自己会记 1；此后一次都没有
        assert!(until(ms(3000), || {}, || seen.lock().unwrap().calls == 1));
        sleep(ms(300));
        assert_eq!(seen.lock().unwrap().calls, 1);
    }

    #[test]
    fn dropping_inside_a_hand_does_not_hang() {
        let slot: Arc<Mutex<Option<Master>>> = Arc::default();
        let took: Arc<Mutex<Option<Duration>>> = Arc::default();
        let (s, k) = (slot.clone(), took.clone());
        let m = Master::start("host", Hands {
            current: Box::new(move || {
                let m = s.lock().unwrap().take();
                if let Some(m) = m {
                    let t = Instant::now();
                    drop(m);
                    *k.lock().unwrap() = Some(t.elapsed());
                }
                at_home()
            }),
            mouse: Box::new(|| Duration::from_secs(600)),
            idle: Box::new(|| panic!("放掉以后不该再调用")),
            online: Box::new(|_| true),
            ask: Box::new(|_| {}),
            give_up: Box::new(|| {}),
            cue: Box::new(|_| {}),
        });
        let mut g = slot.lock().unwrap();
        m.set(true, 1.0);
        *g = Some(m);
        drop(g);
        assert!(until(ms(5000), || {}, || took.lock().unwrap().is_some()));
        assert!(took.lock().unwrap().unwrap() < ms(900));
    }

    #[test]
    fn hands_may_call_back() {
        let slot: Arc<Mutex<Option<Arc<Master>>>> = Arc::default();
        let n = Arc::new(Mutex::new(0));
        let (s, k) = (slot.clone(), n.clone());
        let m = Arc::new(Master::start("host", Hands {
            current: Box::new(move || {
                let m = s.lock().unwrap().clone();
                if let Some(m) = m {
                    m.report("a", Some(own()));
                    m.eye("a");
                    m.set(true, 1.0);
                    *k.lock().unwrap() += 1;
                }
                at_home()
            }),
            mouse: Box::new(|| Duration::from_secs(600)),
            idle: Box::new(|| Duration::ZERO),
            online: Box::new(|_| true),
            ask: Box::new(|_| {}),
            give_up: Box::new(|| {}),
            cue: Box::new(|_| {}),
        }));
        *slot.lock().unwrap() = Some(m.clone());
        m.set(true, 1.0);
        assert!(until(ms(5000), || {}, || *n.lock().unwrap() >= 3));
        *slot.lock().unwrap() = None;
    }

    #[test]
    fn broken_hands_do_not_stop_it() {
        let r = Rig::new(at_home());
        r.bad.store(true, SeqCst);
        r.m.set(true, 1.0);
        assert_eq!(r.look_for("a", ms(1500)), 0);
        r.bad.store(false, SeqCst);
        r.look("a");
    }

    #[test]
    fn waking_up_does_not_switch() {
        // 看了一会儿，线程停住 3 秒（睡眠）；醒来后没有新报告，或只有一份，都不得马上切
        let r = Rig::new(at_home());
        r.m.set(true, 2.0);
        assert_eq!(r.look_for("a", ms(1000)), 0);
        *r.stall.lock().unwrap() = ms(3000);
        sleep(ms(300));
        *r.stall.lock().unwrap() = Duration::ZERO;
        sleep(ms(3000));
        assert_eq!(r.asks(), 0);
        let t = Instant::now();
        r.look("a");
        assert!(t.elapsed() >= ms(1800), "{:?}", t.elapsed());
    }

    #[test]
    fn switching_while_off_leaves_the_target_alone() {
        // 关着时用快捷键去了 a 又回来；打开后看 b，不该要求先看别处
        let r = Rig::new(at_home());
        r.m.set(true, 1.0);
        sleep(ms(300));
        r.m.set(false, 1.0);
        sleep(ms(300));
        r.switched(Some("a"), Cause::Manual);
        r.switched(None, Cause::Manual);
        r.m.set(true, 1.0);
        assert_eq!(r.look("b").to, "b");
    }

    #[test]
    fn pausing_on_a_pc_does_not_jump_back() {
        // 控制着 a 时暂停，钩子回到主控。不管哪个先到，恢复后仍看着 a 都不跳回去
        for hook_first in [true, false] {
            let r = Rig::new(Current { pc: Some("a".into()), seq: 5, cause: Cause::Manual });
            r.m.set(true, 1.0);
            r.look_for("a", ms(400));
            if hook_first {
                r.switched(None, Cause::Forced);
                r.look_for("a", ms(300));
                r.m.set(false, 1.0);
            } else {
                r.m.set(false, 1.0);
                sleep(ms(300));
                r.switched(None, Cause::Forced);
            }
            r.look_for("a", ms(300));
            r.m.set(true, 1.0);
            assert_eq!(r.look_for("a", ms(1800)), 0, "{hook_first}");
            // 看向别处再看回来就可以。电脑很忙时一次可能不算数，像用户一样多试几次
            let n = r.asks();
            let back = (0..4).any(|_| {
                until(ms(1000), || r.m.report("a", Some(Report { eye: Eye::Away, idle: 60_000 })), || false);
                until(ms(3000), || r.m.report("a", Some(own())), || r.asks() > n)
            });
            assert!(back, "没有请求");
            assert_eq!(r.seen.lock().unwrap().asks[n].1.to, "a");
        }
    }

    #[test]
    fn a_late_first_report_does_not_restart_the_wait() {
        // 主控一直说在看 a；a 自己的第一份报告半路才到
        let r = Rig::new(at_home());
        r.m.set(true, 2.0);
        let t = Instant::now();
        let other = Report { eye: Eye::Other { pc: "a".into() }, idle: 60_000 };
        assert!(until(ms(8000), || {
            r.m.report("host", Some(other.clone()));
            if t.elapsed() > ms(1300) {
                r.m.report("a", Some(own()));
            }
        }, || r.asks() > 0));
        let at = r.seen.lock().unwrap().asks[0].0;
        assert!(at - t < ms(3000), "{:?}", at - t);
    }

    #[test]
    fn turned_off_in_the_middle_of_a_tick() {
        // 同一次判断里，算出要请求以后才发现已经关了：不请求
        let slot: Arc<Mutex<Option<Arc<Master>>>> = Arc::default();
        let (s1, s2) = (slot.clone(), slot.clone());
        let armed = Arc::new(AtomicBool::new(false));
        let ar = armed.clone();
        let asks = Arc::new(Mutex::new(0));
        let k = asks.clone();
        let m = Arc::new(Master::start("host", Hands {
            current: Box::new(at_home),
            mouse: Box::new(|| Duration::from_secs(600)),
            idle: Box::new(move || {
                // 秒数已改成 1（上一轮看满了），这一轮一定会请求
                if ar.load(SeqCst) {
                    if let Some(m) = &*s1.lock().unwrap() {
                        if m.inner.lock().secs == 1.0 {
                            m.set(false, 1.0);
                        }
                    }
                }
                Duration::from_secs(600)
            }),
            online: Box::new(|_| true),
            ask: Box::new(move |_| *k.lock().unwrap() += 1),
            give_up: Box::new(|| {}),
            cue: Box::new(|_| {}),
        }));
        *s2.lock().unwrap() = Some(m.clone());
        m.set(true, 60.0);
        until(ms(1500), || m.report("a", Some(own())), || false);
        armed.store(true, SeqCst);
        m.set(true, 1.0);
        until(ms(500), || m.report("a", Some(own())), || false);
        assert_eq!(*asks.lock().unwrap(), 0);
        *slot.lock().unwrap() = None;
    }

    #[test]
    fn an_old_report_stays_old_when_turned_on() {
        // 关着时来过一份，1.5 秒后才打开：不能当成刚到的，凭它切换
        let r = Rig::new(at_home());
        r.m.report("a", Some(own()));
        sleep(ms(1500));
        r.m.set(true, 1.0);
        sleep(ms(2000));
        assert_eq!(r.asks(), 0);
    }

    #[test]
    fn a_crowd_is_bounded() {
        let r = Rig::new(at_home());
        for i in 0..MAX_MACHINES * 3 {
            r.m.report(&format!("p{i}"), Some(Report { eye: Eye::Off(Why::Idle), idle: 0 }));
        }
        assert_eq!(r.m.inner.lock().last.len(), MAX_MACHINES);
        assert_eq!(r.m.inner.lock().evicted.len(), MAX_MACHINES);
        // 断开的先让位
        r.m.report("p40", None);
        r.m.report("x", Some(own()));
        assert!(r.m.eye("p39").is_some() && r.m.eye("x").is_some());
        assert!(r.m.eye(&format!("p{}", MAX_MACHINES * 3 - 1)).is_some());
    }
}
