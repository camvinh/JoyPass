//! 传看屏幕结论的连接。
//!
//! 和剪贴板一样另开一条连接，不碰键鼠那条：旧版本不认识新消息会断开。
//! 主控一侧是 `Desk`，把各台的报告交出去，把设置和边框提示发下去；
//! 被控一侧是 `Post`，记住本机的最新报告，连上后发出去。

use crate::gaze::{Eye, Report, Why};
use crate::protocol::MAX_MACHINES;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// 现在的协议版本。以后加消息时靠它判断对方认识什么。
pub const VER: u16 = 1;

/// 看屏幕连接这么久没收到消息就断开。
pub(crate) const LOOK_TIMEOUT: Duration = Duration::from_secs(4);
/// 报告没有变化也要每秒重发一次。
pub(crate) const LOOK_RESEND: Duration = Duration::from_secs(1);
/// 本机这么久没有新的 `Post::set`（正常每 0.5 秒一次），就当作没在看：看的线程卡住时，不能一直重发旧结论。
const STALE: Duration = Duration::from_millis(1500);
/// 主控空闲时每秒发一个 Ping。
pub(crate) const LOOK_PING: Duration = Duration::from_secs(1);
/// 一条看屏幕连接每秒最多收这么多条消息。
const LOOK_RATE: u32 = 50;

/// 被控 → 主控。
/// postcard 按序号编码：新成员只能加在末尾。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum LookUp {
    Report(Report),
}

/// 主控 → 被控。
/// postcard 按序号编码：新成员只能加在末尾。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum LookDown {
    /// 连上后先发一次，变化时再发。on = 主控需要你看
    Setup { ver: u16, on: bool, pcs: Vec<(String, String)> },
    /// 亮一下边框
    Cue,
    Ping,
}

/// 开一个通知线程。开不了时只停看屏幕切换，不能让程序崩溃。
fn start(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        log::error!("看屏幕：建不了通知线程：{e}");
    }
}

/// 一秒最多 `LOOK_RATE` 条。正常情况（每 0.1 秒变一次再加重发）远用不到。
pub(crate) struct Rate {
    start: Instant,
    n: u32,
}

impl Rate {
    pub(crate) fn new() -> Rate {
        Rate { start: Instant::now(), n: 0 }
    }

    /// 记下一条消息。超过上限返回 false。
    pub(crate) fn hit(&mut self) -> bool {
        if self.start.elapsed() >= Duration::from_secs(1) {
            self.start = Instant::now();
            self.n = 0;
        }
        self.n += 1;
        self.n <= LOOK_RATE
    }
}

/// 主控发来的 Setup 内容是否可信：名字、编号长度限制同 Hello，数量不超过电脑上限。
pub(crate) fn valid_setup(pcs: &[(String, String)]) -> bool {
    pcs.len() <= MAX_MACHINES
        && pcs.iter().all(|(id, name)| !id.is_empty() && id.len() <= 64 && name.len() <= 256)
}

/// `Desk::setup` 发出前整理：不合法的项丢掉，最多 `MAX_MACHINES` 项。
fn clean_setup(pcs: Vec<(String, String)>) -> Vec<(String, String)> {
    pcs.into_iter()
        .filter(|(id, name)| !id.is_empty() && id.len() <= 64 && name.len() <= 256)
        .take(MAX_MACHINES)
        .collect()
}

/// 主控一侧。`on_report` 只由自己的通知线程调用，回调卡住不影响任何连接。
pub struct Desk {
    inner: Arc<DeskInner>,
}

struct DeskInner {
    on_report: Box<dyn Fn(&str, Option<Report>) + Send + Sync>,
    state: Mutex<DeskState>,
    ready: Condvar,
    stop: AtomicBool,
}

impl DeskInner {
    fn lock(&self) -> MutexGuard<'_, DeskState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _g = self.inner.lock();
        self.inner.stop.store(true, SeqCst);
        self.inner.ready.notify_all();
    }
}

struct DeskState {
    setup: (bool, Vec<(String, String)>),
    links: HashMap<String, Link>,
    next: u64,
    /// 待送出的通知。同一台最多两项：None，随后一份报告。
    queue: VecDeque<(String, Option<Report>)>,
}

impl DeskState {
    /// 同一台连续的报告只留最新一份；None 会清掉这台之前没送出的报告。
    fn push(&mut self, id: &str, r: Option<Report>) {
        match r {
            None => self.queue.retain(|x| x.0 != id),
            Some(_) => {
                if let Some(e) = self.queue.iter_mut().rev().find(|x| x.0 == id && x.1.is_some()) {
                    e.1 = r;
                    return;
                }
            }
        }
        self.queue.push_back((id.to_string(), r));
    }
}

struct Link {
    token: u64,
    /// 对应的键鼠连接编号
    main_no: usize,
    q: Sender<LookDown>,
    /// 键鼠连接暂时没响应：先不交这台的报告
    quiet: bool,
}

impl Desk {
    /// `on_report` 每收到一份报告都调用；`None` = 这台断开了，或键鼠暂时没响应。
    pub fn new(on_report: impl Fn(&str, Option<Report>) + Send + Sync + 'static) -> Arc<Desk> {
        let inner = Arc::new(DeskInner {
            on_report: Box::new(on_report),
            state: Mutex::new(DeskState { setup: (false, Vec::new()), links: HashMap::new(), next: 0, queue: VecDeque::new() }),
            ready: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let worker = inner.clone();
        start("gaze-desk", move || desk_notify(worker));
        Arc::new(Desk { inner })
    }

    /// 有变化才发给各台。
    pub fn setup(&self, on: bool, pcs: Vec<(String, String)>) {
        let pcs = clean_setup(pcs);
        let mut st = self.inner.lock();
        if st.setup.0 == on && st.setup.1 == pcs {
            return;
        }
        for l in st.links.values() {
            let _ = l.q.send(LookDown::Setup { ver: VER, on, pcs: pcs.clone() });
        }
        st.setup = (on, pcs);
    }

    /// 亮一下这台电脑的边框。
    pub fn cue(&self, id: &str) {
        let st = self.inner.lock();
        if let Some(l) = st.links.get(id) {
            let _ = l.q.send(LookDown::Cue);
        }
    }

    /// 一台被控的看屏幕连接上来了，替换掉旧的。返回这次连接的编号。
    pub(crate) fn attach(&self, id: &str, main_no: usize, q: Sender<LookDown>, quiet: bool) -> u64 {
        let mut st = self.inner.lock();
        st.next += 1;
        let token = st.next;
        let setup = st.setup.clone();
        // 先放进表里再发，新连接先收到当前的设置
        drop(st.links.insert(id.to_string(), Link { token, main_no, q: q.clone(), quiet }));
        // 持锁发送，保证这份设置不会排在后面变化之后
        let _ = q.send(LookDown::Setup { ver: VER, on: setup.0, pcs: setup.1 });
        token
    }

    /// 一条连接送来的报告。不是当前连接、或这台正 quiet 时忽略。
    pub(crate) fn report(&self, id: &str, token: u64, r: Report) {
        let mut st = self.inner.lock();
        if !st.links.get(id).is_some_and(|l| l.token == token && !l.quiet) {
            return;
        }
        st.push(id, Some(r));
        self.inner.ready.notify_one();
    }

    /// 一条连接结束了。只有它还是当前连接时才通知 None。
    pub(crate) fn detach(&self, id: &str, token: u64) {
        let mut st = self.inner.lock();
        if !st.links.get(id).is_some_and(|l| l.token == token) {
            return;
        }
        st.links.remove(id);
        st.push(id, None);
        self.inner.ready.notify_one();
    }

    /// 键鼠连接断开或被顶替：随它一起的看屏幕连接马上作废。
    pub(crate) fn drop_main(&self, id: &str, main_no: usize) {
        let mut st = self.inner.lock();
        if st.links.get(id).is_some_and(|l| l.main_no == main_no) {
            st.links.remove(id);
            st.push(id, None);
            self.inner.ready.notify_one();
        }
    }

    /// 键鼠连接暂时没响应时，先当作这台不在了；恢复后靠下一次重发补上。
    /// `main_no` 对不上的是旧键鼠连接，忽略。
    pub(crate) fn set_quiet(&self, id: &str, main_no: usize, quiet: bool) {
        let mut st = self.inner.lock();
        let hit = match st.links.get_mut(id) {
            Some(l) if l.main_no == main_no && l.quiet != quiet => {
                l.quiet = quiet;
                true
            }
            _ => false,
        };
        if hit && quiet {
            st.push(id, None);
            self.inner.ready.notify_one();
        }
    }
}

/// 只有这个线程调用 `on_report`；回调卡住或 panic 都不影响其他线程。
fn desk_notify(inner: Arc<DeskInner>) {
    let mut logged = false;
    loop {
        let next = {
            let mut st = inner.lock();
            while st.queue.is_empty() && !inner.stop.load(SeqCst) {
                st = inner.ready.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if inner.stop.load(SeqCst) {
                return;
            }
            st.queue.pop_front()
        };
        let Some((id, r)) = next else { continue };
        if catch_unwind(AssertUnwindSafe(|| (inner.on_report)(&id, r))).is_err() && !std::mem::replace(&mut logged, true) {
            // 只记第一次，免得每份报告一行
            log::warn!("看屏幕回调出错，已继续处理后面的");
        }
    }
}

/// 被控和主控的看屏幕连接连上了没有。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Peer {
    Offline,
    /// 主控版本较旧，不认识这条连接
    Old,
    /// 连上了，收到了 Setup
    Ready,
}

/// 被控一侧。`on_change`、`on_cue` 只由自己的通知线程调用。
pub struct Post {
    inner: Arc<PostInner>,
}

struct PostInner {
    on_change: Box<dyn Fn() + Send + Sync>,
    on_cue: Box<dyn Fn() + Send + Sync>,
    state: Mutex<PostState>,
    ready: Condvar,
    stop: AtomicBool,
}

impl PostInner {
    fn lock(&self) -> MutexGuard<'_, PostState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for Post {
    fn drop(&mut self) {
        let _g = self.inner.lock();
        self.inner.stop.store(true, SeqCst);
        self.inner.ready.notify_all();
    }
}

struct PostState {
    latest: Report,
    /// 最近一次 `set` 的时间，值没变也更新。None = 还没 set 过
    at: Option<Instant>,
    setup: Option<(bool, Vec<(String, String)>)>,
    /// 主控的版本，以后加新的 Eye、Why 时决定能不能发
    ver: u16,
    peer: Peer,
    /// 每次新建看屏幕连接加一，丢掉旧连接的迟到消息
    conn: u64,
    /// 每次新建键鼠会话加一，旧会话的迟到消息一律作废
    session: u64,
    /// 当前连接上报告有变化时叫醒发送线程
    wake: Option<Sender<()>>,
    /// 待送出的通知：变化合并成一次，边框提示不合并但最多积压 8 次
    change: bool,
    cues: u32,
}

impl Post {
    /// `on_change` 在连上、断开或设置变化时调用；`on_cue` 在收到边框提示时调用。
    pub fn new(on_change: impl Fn() + Send + Sync + 'static, on_cue: impl Fn() + Send + Sync + 'static) -> Arc<Post> {
        let inner = Arc::new(PostInner {
            on_change: Box::new(on_change),
            on_cue: Box::new(on_cue),
            state: Mutex::new(PostState {
                latest: Report { eye: Eye::Off(Why::Missing), idle: 0 },
                at: None,
                setup: None,
                ver: 0,
                peer: Peer::Offline,
                conn: 0,
                session: 0,
                wake: None,
                change: false,
                cues: 0,
            }),
            ready: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let worker = inner.clone();
        start("gaze-post", move || post_notify(worker));
        Arc::new(Post { inner })
    }

    /// 记下最新报告。没连上时先存着，连上后马上发。值没变不急着重发。
    /// 值没变也要至少每 0.5 秒调用一次，否则 1.5 秒后改发 `Off`。无效的报告忽略。
    pub fn set(&self, r: Report) {
        if !r.valid() {
            return;
        }
        let mut st = self.inner.lock();
        st.at = Some(Instant::now());
        if st.latest == r {
            return;
        }
        st.latest = r;
        if let Some(w) = &st.wake {
            let _ = w.send(());
        }
    }

    /// 主控发来的设置。没连上时是 (false, 空)。
    pub fn setup(&self) -> (bool, Vec<(String, String)>) {
        self.inner.lock().setup.clone().unwrap_or((false, Vec::new()))
    }

    pub fn peer(&self) -> Peer {
        self.inner.lock().peer
    }

    /// 键鼠会话开始时取一个编号。
    pub(crate) fn new_session(&self) -> u64 {
        let mut st = self.inner.lock();
        st.session += 1;
        st.conn += 1;
        st.setup = None;
        st.wake = None;
        st.cues = 0;
        if std::mem::replace(&mut st.peer, Peer::Offline) != Peer::Offline {
            st.change = true;
            self.inner.ready.notify_one();
        }
        st.session
    }

    /// 新的看屏幕连接开始了。键鼠会话已经作废时返回 None。
    pub(crate) fn new_conn(&self, session: u64) -> Option<u64> {
        let mut st = self.inner.lock();
        if st.session != session {
            return None;
        }
        st.conn += 1;
        Some(st.conn)
    }

    /// 收到了 Setup。连接已经作废时返回 false。
    pub(crate) fn got_setup(&self, gen: u64, ver: u16, on: bool, pcs: Vec<(String, String)>) -> bool {
        let mut st = self.inner.lock();
        if st.conn != gen {
            return false;
        }
        let changed = st.peer != Peer::Ready || st.ver != ver || st.setup.as_ref() != Some(&(on, pcs.clone()));
        st.ver = ver;
        st.setup = Some((on, pcs));
        st.peer = Peer::Ready;
        if changed {
            st.change = true;
            self.inner.ready.notify_one();
        }
        true
    }

    pub(crate) fn set_wake(&self, gen: u64, tx: Sender<()>) {
        let mut st = self.inner.lock();
        if st.conn == gen {
            st.wake = Some(tx);
        }
    }

    pub(crate) fn alive(&self, gen: u64) -> bool {
        self.inner.lock().conn == gen
    }

    /// 当前连接的最新报告，太久没更新时是 `Off`。连接已作废时返回 None。
    pub(crate) fn latest(&self, gen: u64) -> Option<Report> {
        let st = self.inner.lock();
        if st.conn != gen {
            return None;
        }
        if st.at.is_some_and(|t| t.elapsed() > STALE) {
            return Some(Report { eye: Eye::Off(Why::Missing), idle: 0 });
        }
        Some(st.latest.clone())
    }

    pub(crate) fn cue(&self, gen: u64) {
        let mut st = self.inner.lock();
        if st.conn != gen {
            return;
        }
        st.cues = (st.cues + 1).min(8);
        self.inner.ready.notify_one();
    }

    /// 这条看屏幕连接断了。
    pub(crate) fn disconnected(&self, gen: u64) {
        let mut st = self.inner.lock();
        if st.conn != gen {
            return;
        }
        st.wake = None;
        st.cues = 0;
        let changed = st.setup.take().is_some() || st.peer != Peer::Offline;
        st.peer = Peer::Offline;
        if changed {
            st.change = true;
            self.inner.ready.notify_one();
        }
    }

    /// 连续两次被主控关掉：主控不认识这条连接。
    pub(crate) fn old(&self, gen: u64) {
        let mut st = self.inner.lock();
        if st.conn != gen || st.peer == Peer::Old {
            return;
        }
        st.peer = Peer::Old;
        st.change = true;
        self.inner.ready.notify_one();
    }

    /// 键鼠会话断了：看屏幕连接也结束了，旧主控的判断从头再来。
    pub(crate) fn offline(&self, session: u64) {
        let mut st = self.inner.lock();
        if st.session != session {
            return;
        }
        st.conn += 1;
        st.wake = None;
        st.cues = 0;
        let changed = st.setup.take().is_some() || st.peer != Peer::Offline;
        st.peer = Peer::Offline;
        if changed {
            st.change = true;
            self.inner.ready.notify_one();
        }
    }
}

/// 只有这个线程调用 `on_change`、`on_cue`。
fn post_notify(inner: Arc<PostInner>) {
    let mut logged = false;
    loop {
        let change = {
            let mut st = inner.lock();
            while !st.change && st.cues == 0 && !inner.stop.load(SeqCst) {
                st = inner.ready.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if inner.stop.load(SeqCst) {
                return;
            }
            if st.change {
                st.change = false;
                true
            } else {
                st.cues -= 1;
                false
            }
        };
        let done = if change {
            catch_unwind(AssertUnwindSafe(|| (inner.on_change)()))
        } else {
            catch_unwind(AssertUnwindSafe(|| (inner.on_cue)()))
        };
        if done.is_err() && !std::mem::replace(&mut logged, true) {
            log::warn!("看屏幕回调出错，已继续处理后面的");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::thread::sleep;

    #[test]
    fn setup_limits_match_hello() {
        let ok = vec![("host".to_string(), "主控".to_string())];
        assert!(valid_setup(&ok));
        assert!(valid_setup(&[]));
        assert!(valid_setup(&vec![("a".to_string(), String::new()); MAX_MACHINES]));
        assert!(!valid_setup(&vec![("a".to_string(), "A".to_string()); MAX_MACHINES + 1]));
        assert!(!valid_setup(&[("".to_string(), "A".to_string())]));
        assert!(!valid_setup(&[("x".repeat(65), "A".to_string())]));
        assert!(valid_setup(&[("x".repeat(64), "A".to_string())]));
        assert!(!valid_setup(&[("a".to_string(), "x".repeat(257))]));
        assert!(valid_setup(&[("a".to_string(), "x".repeat(256))]));
    }

    #[test]
    fn rate_allows_fifty_and_resets_every_second() {
        let mut r = Rate { start: Instant::now(), n: 0 };
        for _ in 0..50 {
            assert!(r.hit());
        }
        assert!(!r.hit(), "第 51 条应拒绝");
        let mut r = Rate { start: Instant::now() - Duration::from_secs(2), n: 50 };
        assert!(r.hit(), "过了一秒重新计数");
    }

    #[test]
    fn setup_and_cue_reach_the_link() {
        let desk = Desk::new(|_, _| {});
        let (q, rx) = channel();
        desk.attach("a", 1, q, false);
        assert_eq!(rx.try_recv().unwrap(), LookDown::Setup { ver: VER, on: false, pcs: vec![] });
        desk.setup(false, Vec::new());
        assert!(rx.try_recv().is_err(), "没变化不应重发");
        let pcs = vec![("host".to_string(), "主控".to_string())];
        desk.setup(true, pcs.clone());
        assert_eq!(rx.try_recv().unwrap(), LookDown::Setup { ver: VER, on: true, pcs });
        desk.cue("a");
        assert_eq!(rx.try_recv().unwrap(), LookDown::Cue);
    }

    fn seen() -> (Arc<Mutex<Vec<(String, Option<Report>)>>>, Arc<Desk>) {
        let log: Arc<Mutex<Vec<(String, Option<Report>)>>> = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        let desk = Desk::new(move |id, r| l.lock().unwrap().push((id.to_string(), r)));
        (log, desk)
    }

    fn own(off: f32) -> Report {
        Report { eye: Eye::Own { off }, idle: 0 }
    }

    #[test]
    fn setup_is_cleaned() {
        let desk = Desk::new(|_, _| {});
        let (q, rx) = channel();
        desk.attach("a", 1, q, false);
        assert_eq!(rx.try_recv().unwrap(), LookDown::Setup { ver: VER, on: false, pcs: vec![] });
        let ok = ("a".to_string(), "A".to_string());
        let mut pcs = vec![
            ok.clone(),
            (String::new(), "bad".to_string()),
            ("x".repeat(65), "bad".to_string()),
            ("a".to_string(), "x".repeat(257)),
        ];
        pcs.extend((0..MAX_MACHINES + 5).map(|i| (format!("m{i}"), "n".to_string())));
        desk.setup(true, pcs);
        let LookDown::Setup { pcs, .. } = rx.try_recv().unwrap() else { panic!("应收到 Setup") };
        assert_eq!(pcs.len(), MAX_MACHINES);
        assert!(pcs.iter().all(|(id, name)| !id.is_empty() && id.len() <= 64 && name.len() <= 256));
        assert_eq!(pcs[0], ok);
    }

    #[test]
    fn attach_quiet_holds_reports() {
        let (log, desk) = seen();
        let (q, _rx) = channel();
        desk.attach("a", 1, q, true);
        for i in 0..3 {
            desk.report("a", 1, own(0.1 * i as f32));
        }
        sleep(Duration::from_millis(100));
        assert!(log.lock().unwrap().is_empty(), "quiet 时不应交出报告: {:?}", log.lock().unwrap());
        desk.set_quiet("a", 1, false);
        desk.report("a", 1, own(0.4));
        sleep(Duration::from_millis(100));
        let s = log.lock().unwrap();
        assert_eq!(s.len(), 1, "恢复后只交出新报告: {s:?}");
        assert_eq!(s[0].1, Some(own(0.4)));
    }

    #[test]
    fn late_quiet_of_an_old_link_is_ignored() {
        let (log, desk) = seen();
        let (q, _rx) = channel();
        desk.attach("a", 2, q, false);
        desk.set_quiet("a", 1, true); // 旧键鼠连接迟到的 quiet
        desk.report("a", 1, own(0.3));
        sleep(Duration::from_millis(100));
        let s = log.lock().unwrap();
        assert_eq!(s.len(), 1, "main_no 对不上应忽略: {s:?}");
        assert_eq!(s[0].1, Some(own(0.3)), "不应被当成 quiet: {s:?}");
    }

    #[test]
    fn queue_keeps_only_the_latest() {
        let log: Arc<Mutex<Vec<(String, Option<Report>)>>> = Arc::new(Mutex::new(Vec::new()));
        let (gate_tx, gate_rx) = channel::<()>();
        let gate = Arc::new(Mutex::new(gate_rx));
        let l = log.clone();
        let g = gate.clone();
        let desk = Desk::new(move |id, r| {
            l.lock().unwrap().push((id.to_string(), r));
            if id == "x" {
                // 卡住通知线程，让后面的事件排队
                let _ = g.lock().unwrap().recv();
            }
        });
        let (qx, _rx) = channel();
        let (qa, _ra) = channel();
        let (qb, _rb) = channel();
        let tx = desk.attach("x", 1, qx, false);
        let ta = desk.attach("a", 2, qa, false);
        let tb = desk.attach("b", 3, qb, false);
        desk.report("x", tx, own(0.9));
        sleep(Duration::from_millis(50));
        // 同一台连续的报告只留最新一份
        desk.report("a", ta, own(0.1));
        desk.report("a", ta, own(0.2));
        desk.report("a", ta, own(0.3));
        // None 会清掉这台之前没送出的报告；随后一份报告可以排在 None 后面
        desk.report("b", tb, own(0.5));
        desk.detach("b", tb);
        let tb2 = desk.attach("b", 4, channel().0, false);
        desk.report("b", tb2, own(0.6));
        gate_tx.send(()).unwrap();
        sleep(Duration::from_millis(100));
        let s = log.lock().unwrap();
        let a: Vec<_> = s.iter().filter(|x| x.0 == "a").collect();
        assert_eq!(a.len(), 1, "a 只应收到最新一份: {s:?}");
        assert_eq!(a[0].1, Some(own(0.3)));
        let b: Vec<_> = s.iter().filter(|x| x.0 == "b").collect();
        assert_eq!(b.len(), 2, "b 应是 None 后一份报告: {s:?}");
        assert_eq!(b[0].1, None);
        assert_eq!(b[1].1, Some(own(0.6)));
    }

    #[test]
    fn old_session_cannot_touch_the_new_one() {
        let post = Post::new(|| {}, || {});
        let s1 = post.new_session();
        let g1 = post.new_conn(s1).unwrap();
        assert!(post.got_setup(g1, VER, false, vec![]));
        assert_eq!(post.latest(g1), Some(Report { eye: Eye::Off(Why::Missing), idle: 0 }));

        // 新会话开始后，旧会话不能再建连接，也不能动状态
        let s2 = post.new_session();
        assert_eq!(post.new_conn(s1), None);
        assert!(!post.got_setup(g1, VER, true, vec![("host".into(), "主控".into())]));
        assert_eq!(post.latest(g1), None);
        let g2 = post.new_conn(s2).unwrap();
        assert!(post.got_setup(g2, VER, true, vec![("host".into(), "主控".into())]));
        post.offline(s1);
        assert_eq!(post.peer(), Peer::Ready, "旧会话离线不影响新会话");
        post.old(g1);
        assert_eq!(post.peer(), Peer::Ready, "旧连接号不能把新会话说成 Old");
        assert_eq!(post.latest(g2), Some(Report { eye: Eye::Off(Why::Missing), idle: 0 }));

        // offline 使旧连接作废
        post.offline(s2);
        assert_eq!(post.peer(), Peer::Offline);
        assert_eq!(post.latest(g2), None);
        assert!(!post.got_setup(g2, VER, true, vec![]));
    }

    #[test]
    fn detach_of_a_replaced_link_is_ignored() {
        let (log, desk) = seen();
        let (q1, _r1) = channel();
        let (q2, _r2) = channel();
        let t1 = desk.attach("a", 1, q1, false);
        let t2 = desk.attach("a", 1, q2, false);
        desk.report("a", t1, own(0.9));
        desk.detach("a", t1);
        desk.report("a", t2, own(0.3));
        // 编号对不上的键鼠连接断开，也不影响
        desk.drop_main("a", 7);
        desk.report("a", t2, own(0.3));
        sleep(Duration::from_millis(100));
        let s = log.lock().unwrap();
        assert!(!s.is_empty() && s.iter().all(|x| x.1 == Some(own(0.3))), "{s:?}");
    }

    #[test]
    fn stale_or_invalid_reports_are_not_repeated() {
        let post = Post::new(|| {}, || {});
        let s = post.new_session();
        let g = post.new_conn(s).unwrap();
        post.set(own(0.2));
        assert_eq!(post.latest(g), Some(own(0.2)));
        post.set(own(f32::NAN));
        post.set(own(1.5));
        assert_eq!(post.latest(g), Some(own(0.2)), "无效的忽略");
        let age = |ms| post.inner.lock().at = Some(Instant::now() - Duration::from_millis(ms));
        age(1300);
        assert_eq!(post.latest(g), Some(own(0.2)));
        age(1600);
        assert_eq!(post.latest(g).unwrap().eye, Eye::Off(Why::Missing));
        // 无效的报告不算更新
        post.set(own(f32::NAN));
        assert_eq!(post.latest(g).unwrap().eye, Eye::Off(Why::Missing));
        // 值没变，再 set 一次也算更新
        post.set(own(0.2));
        assert_eq!(post.latest(g), Some(own(0.2)));
    }

    #[test]
    fn late_cues_are_dropped() {
        let n = Arc::new(Mutex::new(0u32));
        let n2 = n.clone();
        let post = Post::new(|| {}, move || *n2.lock().unwrap() += 1);
        let s = post.new_session();
        let g1 = post.new_conn(s).unwrap();
        let g2 = post.new_conn(s).unwrap();
        post.cue(g1);
        sleep(Duration::from_millis(80));
        assert_eq!(*n.lock().unwrap(), 0, "旧连接的边框提示不算");
        post.cue(g2);
        sleep(Duration::from_millis(80));
        assert_eq!(*n.lock().unwrap(), 1);
    }

    #[test]
    fn pending_cues_die_with_the_link() {
        let (tx, rx) = channel::<()>();
        let rx = Mutex::new(rx);
        // 卡住通知线程，让边框提示排队
        let post = Post::new(move || { let _ = rx.lock().unwrap().recv(); }, || {});
        for how in 0..3 {
            let s = post.new_session();
            let g = post.new_conn(s).unwrap();
            post.got_setup(g, VER, how % 2 == 0, vec![]);
            sleep(Duration::from_millis(30));
            post.cue(g);
            assert_eq!(post.inner.lock().cues, 1);
            match how {
                0 => post.disconnected(g),
                1 => post.offline(s),
                _ => { post.new_session(); }
            }
            assert_eq!(post.inner.lock().cues, 0, "{how}");
        }
        drop(tx);
    }

    #[test]
    fn post_survives_a_panic_and_stops_when_dropped() {
        let n = Arc::new(Mutex::new(0u32));
        let n2 = n.clone();
        let post = Post::new(move || {
            let k = { let mut g = n2.lock().unwrap(); *g += 1; *g };
            if k == 1 {
                panic!("故意出错");
            }
        }, || {});
        let s = post.new_session();
        let g = post.new_conn(s).unwrap();
        post.got_setup(g, VER, true, vec![]);
        sleep(Duration::from_millis(80));
        post.got_setup(g, VER, false, vec![]);
        sleep(Duration::from_millis(80));
        assert_eq!(*n.lock().unwrap(), 2, "出错后还要继续通知");
        drop(post);
        sleep(Duration::from_millis(80));
        assert_eq!(Arc::strong_count(&n), 1, "通知线程应退出并释放回调");
    }

    #[test]
    fn change_is_coalesced_and_cues_are_capped() {
        let changes = Arc::new(Mutex::new(0u32));
        let cues = Arc::new(Mutex::new(0u32));
        let (gate_tx, gate_rx) = channel::<()>();
        let gate = Arc::new(Mutex::new(gate_rx));
        let (c1, c2) = (changes.clone(), cues.clone());
        let g = gate.clone();
        let post = Post::new(
            move || {
                let mut n = c1.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    let _ = g.lock().unwrap().recv();
                }
            },
            move || {
                *c2.lock().unwrap() += 1;
            },
        );
        let s = post.new_session();
        let g = post.new_conn(s).unwrap();
        // 第一次 on_change 卡在通知线程里
        post.got_setup(g, VER, true, vec![("host".into(), "主控".into())]);
        let end = Instant::now() + Duration::from_secs(10);
        // 它开始以后一直占着这把锁，所以拿不到就是开始了
        while changes.try_lock().is_ok_and(|n| *n == 0) {
            assert!(Instant::now() < end, "通知线程没有开始");
            sleep(Duration::from_millis(5));
        }
        // 卡住期间的多次变化合并成一次
        post.got_setup(g, VER, false, vec![]);
        post.got_setup(g, VER, true, vec![]);
        post.disconnected(g);
        assert_eq!(post.inner.lock().cues, 0);
        // 边框提示不合并，但积压最多 8 次
        for _ in 0..20 {
            post.cue(g);
        }
        gate_tx.send(()).unwrap();
        sleep(Duration::from_millis(300));
        assert_eq!(*changes.lock().unwrap(), 2, "变化应合并成一次");
        assert_eq!(*cues.lock().unwrap(), 8, "边框提示最多积压 8 次");
    }
}
