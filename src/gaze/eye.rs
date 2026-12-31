//! 看的线程：取画面、找脸、得出“在看哪台”。

use super::judge::{self, Rec, Recorder, Smooth};
use super::{Dir, Eye, Why};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

/// 一张画面：RGB，每像素 3 字节，自上而下。
pub struct Image {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
}

pub trait Camera {
    /// 等到比上次新的一张画面，最多 1 秒。`None` = 这 1 秒没有新画面。
    fn next(&mut self) -> Result<Option<Image>, Why>;
}

/// 找脸：一帧画面 → 左右、上下角度。
pub trait Finder {
    fn see(&mut self, f: &Image, now: Duration) -> Option<(f32, f32)>;
}

impl Finder for super::track::Tracker {
    fn see(&mut self, f: &Image, now: Duration) -> Option<(f32, f32)> {
        let frame = super::track::Frame { w: f.w, h: f.h, rgb: &f.rgb };
        super::track::Tracker::see(self, &frame, now).map(|h| h.facing())
    }
}

/// 还要不要继续打开。
pub type Wanted<'a> = &'a dyn Fn() -> bool;

/// 打开摄像头：参数是选中的标识；返回实际的标识。等待期间要常问 `Wanted`，不要了就尽快放掉并返回任意错误。
pub type Open = Box<dyn Fn(&str, Wanted) -> Result<(Box<dyn Camera>, String), Why> + Send>;

/// 页面开着时不看主控要不要；用户放开摄像头时一律不开。
pub fn needed(camera: bool, released: bool, wanted: bool, page: bool) -> bool {
    camera && !released && (wanted || page)
}

/// 看的线程现在的输入。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Want {
    pub on: bool,
    pub off_why: Option<Why>,
    pub device: String,
    /// 变了就重新打开：选的没变，但插回来了
    pub again: u32,
    pub me: String,
    pub dirs: Vec<Dir>,
}

/// 看的线程报出去的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub eye: Eye,
    /// 实际打开的摄像头。没开着时是空串
    pub device: String,
    /// 当时要的摄像头。要的不在时，打开的会是另一个
    pub asked: String,
    pub rec: Option<(String, Rec)>,
}

/// 时间常数。测试里改小；真实值在 `Tune::default`，并由 `tune_values_are_fixed` 写死。
#[derive(Clone, Debug)]
struct Tune {
    /// 每这么久看一帧
    step: Duration,
    /// 连续没看到脸以后每这么久看一帧
    quiet_step: Duration,
    /// 多久没看到脸就放慢
    quiet_after: Duration,
    /// 没变也每这么久报一次（心跳）
    heartbeat: Duration,
    /// 这么久没有新画面，就当没看到脸
    stale: Duration,
    /// 这么久没有新画面，就按 Missing 关掉重开
    missing: Duration,
    /// 打开失败以后多久重试
    retry: Duration,
    /// 最近这么多次 see 算平均
    slow_n: usize,
    /// 平均超过这么久就停用
    slow_avg: Duration,
    /// 停用后多久自动再试。接着又太慢，下次等两倍，最多 `SLOW_MAX`
    slow_retry: Duration,
    /// 本线程到现在干了多少活。算处理器时间，不算墙上时间：别的程序占满处理器时，
    /// 这个线程只是排队，不能当成电脑太慢
    work: fn() -> Duration,
    /// 测试用：时钟快进倍数
    speed: u32,
    /// 测试用：手动时钟（毫秒）。None = 用 Instant
    clock: Option<Arc<std::sync::atomic::AtomicU64>>,
}

impl Default for Tune {
    fn default() -> Self {
        Tune {
            step: Duration::from_millis(200),
            quiet_step: Duration::from_millis(500),
            quiet_after: Duration::from_secs(10),
            heartbeat: Duration::from_millis(500),
            stale: Duration::from_secs(1),
            missing: Duration::from_secs(5),
            retry: Duration::from_secs(5),
            slow_n: 20,
            slow_avg: Duration::from_millis(100),
            slow_retry: Duration::from_secs(60),
            work: thread_work,
            speed: 1,
            clock: None,
        }
    }
}

/// 太慢停用后，最多隔这么久再试一次：每试一次摄像头灯会亮几秒，不能太勤
const SLOW_MAX: Duration = Duration::from_secs(3600);
/// 看一张实际花了这么久，画面就太旧了：处理器被别的软件占满时，不能凭它切换。
const TOO_OLD: Duration = Duration::from_millis(500);

/// 本线程用掉的处理器时间。查不到给 0：宁可不停用。
fn thread_work() -> Duration {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let mut t = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
    let [made, gone, kernel, user] = &mut t;
    // SAFETY: GetCurrentThread 返回当前线程的伪句柄；四个指针都指向本函数里的变量。
    if unsafe { GetThreadTimes(GetCurrentThread(), made, gone, kernel, user) } == 0 {
        return Duration::ZERO;
    }
    let n = |f: &FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
    // 单位是 100 纳秒
    Duration::from_nanos((n(kernel) + n(user)) * 100)
}

/// 取帧线程和看的线程之间共享的：要哪个摄像头、出了什么事、最新一张画面。
#[derive(Default)]
struct Hub {
    mu: Mutex<HubState>,
    cv: Condvar,
}

#[derive(Default)]
struct HubState {
    /// 看的线程要的摄像头；None = 不要
    ask: Option<Ask>,
    /// 上一个代号。代号从不重复，旧代号的事件和画面一律不认
    last_id: u64,
    events: Vec<Event>,
    /// 最新一张，看的线程取走后为 None
    latest: Option<(Image, Instant)>,
    closed: bool,
    /// 取帧线程已经放掉摄像头并退出
    done: bool,
}

#[derive(Clone)]
struct Ask {
    id: u64,
    device: String,
}

enum Event {
    Opened { id: u64, actual: String },
    /// 打开失败，或者打开后断开了
    Lost { id: u64, why: Why },
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.mu.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 要一个摄像头，或者不要了。返回新代号。旧画面、旧事件同时作废。
    fn ask(&self, device: Option<&str>) -> u64 {
        let mut s = self.lock();
        s.last_id += 1;
        let id = s.last_id;
        s.ask = device.map(|d| Ask { id, device: d.to_string() });
        s.latest = None;
        s.events.clear();
        self.cv.notify_all();
        id
    }

    fn wanted(&self, id: u64) -> bool {
        let s = self.lock();
        !s.closed && s.ask.as_ref().is_some_and(|a| a.id == id)
    }
}

/// 一张画面能不能用：不是空的，宽高在范围内，长度正好。
fn ok_image(f: &Image) -> bool {
    f.w > 0 && f.h > 0 && f.w <= 4096 && f.h <= 4096 && f.w * f.h * 3 == f.rgb.len()
}

/// 整个程序同一时刻只开一个摄像头。前一个 `Eyes` 卡住、还没放掉摄像头时，新的 `Eyes` 要等它。
static CAMERA: Mutex<()> = Mutex::new(());

/// 等到可以开摄像头；不要了就返回 None。
fn my_turn(hub: &Hub, id: u64) -> Option<MutexGuard<'static, ()>> {
    while hub.wanted(id) {
        match CAMERA.try_lock() {
            Ok(g) => return Some(g),
            Err(TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
        }
    }
    None
}

/// 取帧线程：打开、取帧、关闭、释放都在这里，一次只有一个摄像头。
/// 任何一步卡住都只卡这个线程；醒来后先看还要不要，不要就自己放掉。
fn frame_loop(hub: &Hub, open: &Open) {
    let mut tried = 0;
    loop {
        let ask = {
            let mut s = hub.lock();
            loop {
                if s.closed {
                    return;
                }
                match &s.ask {
                    Some(a) if a.id != tried => break a.clone(),
                    _ => s = hub.cv.wait(s).unwrap_or_else(|e| e.into_inner()),
                }
            }
        };
        let id = ask.id;
        tried = id;
        // 从打开之前一直拿到摄像头放掉之后
        let Some(_turn) = my_turn(hub, id) else { continue };
        let opened = catch_unwind(AssertUnwindSafe(|| open(&ask.device, &|| hub.wanted(id)))).unwrap_or(Err(Why::Missing));
        let why = match opened {
            Err(why) => why,
            Ok((mut cam, actual)) => {
                {
                    let mut s = hub.lock();
                    if s.ask.as_ref().is_some_and(|a| a.id == id) {
                        s.events.push(Event::Opened { id, actual });
                    }
                }
                let mut lost = None;
                while lost.is_none() && hub.wanted(id) {
                    match catch_unwind(AssertUnwindSafe(|| cam.next())).unwrap_or(Err(Why::Missing)) {
                        Ok(Some(img)) if ok_image(&img) => {
                            let mut s = hub.lock();
                            if s.ask.as_ref().is_some_and(|a| a.id == id) {
                                s.latest = Some((img, Instant::now()));
                            }
                        }
                        Ok(_) => {}
                        Err(why) => lost = Some(why),
                    }
                }
                // 先放掉摄像头，再报告：看的线程收到后可能马上要重开
                let _ = catch_unwind(AssertUnwindSafe(move || drop(cam)));
                match lost {
                    Some(why) => why,
                    None => continue,
                }
            }
        };
        let mut s = hub.lock();
        if s.ask.as_ref().is_some_and(|a| a.id == id) {
            s.events.push(Event::Lost { id, why });
        }
    }
}

enum Cmd {
    /// `me`、`device`：下命令时的。看的线程执行前它们变了，就不录
    Record { pc: String, me: String, device: String },
    Cancel,
}

struct State {
    want: Want,
    /// `set` 关过一次，即使看的线程还没来得及看到，又打开了
    was_off: bool,
    cmds: Vec<Cmd>,
    /// 有新的 want 或 cmds
    dirty: bool,
    view: View,
    can_record: bool,
    closed: bool,
    /// 看的线程已经退出
    done: bool,
}

struct Inner {
    state: Mutex<State>,
    cv: Condvar,
    hub: Hub,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 看的线程的把手。`set`、`record`、`cancel`、`view` 都可以从任何线程调，也可以在 `on_change` 里调。
pub struct Eyes {
    inner: Arc<Inner>,
    /// None = 没建成
    watch: Option<ThreadId>,
}

impl Eyes {
    /// `on_change` 只在看的线程里调用：变了马上调用，没变也每 0.5 秒调用一次（心跳）。
    pub fn start(
        open: Open,
        finder: fn() -> Option<Box<dyn Finder>>,
        on_change: impl Fn(&View) + Send + 'static,
    ) -> Eyes {
        start_with(open, finder, on_change, Tune::default())
    }

    pub fn set(&self, w: Want) {
        let mut s = self.inner.lock();
        s.was_off |= s.want.on && !w.on;
        s.want = w;
        s.dirty = true;
        self.inner.cv.notify_all();
    }

    /// 开始记录这台电脑的方向。还没有画面时不起作用。
    pub fn record(&self, pc: &str) {
        let mut s = self.inner.lock();
        if s.can_record {
            let (me, device) = (s.want.me.clone(), s.want.device.clone());
            s.cmds.push(Cmd::Record { pc: pc.to_string(), me, device });
            s.dirty = true;
            self.inner.cv.notify_all();
        }
    }

    pub fn cancel(&self) {
        let mut s = self.inner.lock();
        s.cmds.push(Cmd::Cancel);
        s.dirty = true;
        self.inner.cv.notify_all();
    }

    pub fn view(&self) -> View {
        self.inner.lock().view.clone()
    }
}

/// `drop(Eyes)` 最多等这么久。
const DROP_WAIT: Duration = Duration::from_millis(2500);

impl Drop for Eyes {
    /// 等两个线程退出，这样摄像头已经放掉。卡住的不等到底：它们醒来后自己放掉摄像头再退出。
    fn drop(&mut self) {
        // 从这里起不会再有新的 on_change：看的线程每次调用前都在锁里看 closed。
        // 例外：它刚看完、还没调用，就被系统晾了超过 DROP_WAIT。所以 on_change 晚到一次也不能出错
        self.inner.lock().closed = true;
        self.inner.cv.notify_all();
        self.inner.hub.lock().closed = true;
        self.inner.hub.cv.notify_all();
        if Some(thread::current().id()) == self.watch {
            return; // 在 on_change 里放掉自己：不能等自己
        }
        let end = Instant::now() + DROP_WAIT;
        let left = || end.saturating_duration_since(Instant::now());
        let s = self.inner.lock();
        drop(self.inner.cv.wait_timeout_while(s, left(), |s| !s.done));
        let s = self.inner.hub.lock();
        drop(self.inner.hub.cv.wait_timeout_while(s, left(), |s| !s.done));
    }
}

fn start_with(
    open: Open,
    finder: fn() -> Option<Box<dyn Finder>>,
    on_change: impl Fn(&View) + Send + 'static,
    tune: Tune,
) -> Eyes {
    let inner = Arc::new(Inner::new());
    let i = inner.clone();
    // 建不了线程时只停这个功能，不影响键鼠
    let frame = thread::Builder::new()
        .name("gaze-frame".into())
        .spawn(move || {
            low_priority();
            frame_loop(&i.hub, &open);
            i.hub.lock().done = true;
            i.hub.cv.notify_all();
        });
    if frame.is_err() {
        inner.hub.lock().done = true;
    }
    let i = inner.clone();
    let watch = thread::Builder::new()
        .name("gaze-eye".into())
        .spawn(move || {
            low_priority();
            let mut w = Watch::new(i.clone(), tune.clone(), finder);
            w.broken = frame.is_err();
            while catch_unwind(AssertUnwindSafe(|| w.run(&on_change))).is_err() {
                // 不能留着旧结论：关掉摄像头，停在 Off(Missing)，直到重新打开
                log::error!("看屏幕：看的线程出错，已停用");
                i.hub.ask(None);
                let mut new = Watch::new(i.clone(), tune.clone(), finder);
                new.want = w.want.clone();
                new.broken = w.broken;
                new.blocked = Some(Why::Missing);
                let old = std::mem::replace(&mut w, new);
                let _ = catch_unwind(AssertUnwindSafe(move || drop(old)));
            }
            // 模型在这里释放，之后才算退出
            let _ = catch_unwind(AssertUnwindSafe(move || drop(w)));
            i.lock().done = true;
            i.cv.notify_all();
        });
    let watch = match watch {
        Ok(h) => Some(h.thread().id()),
        Err(e) => {
            log::error!("看屏幕：建不了线程：{e}");
            let mut s = inner.lock();
            s.done = true;
            s.view.eye = Eye::Off(Why::Missing);
            None
        }
    };
    Eyes { inner, watch }
}

/// 把当前线程的优先级降到最低（整个程序是“高于正常”，为的是键鼠；这里不能抢它的时间）。
fn low_priority() {
    // 测试里不降：电脑忙时最低优先级抢不到时间，计时的测试会不稳
    #[cfg(test)]
    if !tests::LOW.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
    // SAFETY: GetCurrentThread 返回当前线程的伪句柄，SetThreadPriority 只改这个线程的优先级。
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
}

impl Inner {
    fn new() -> Inner {
        Inner {
            state: Mutex::new(State {
                want: Want::default(),
                was_off: false,
                cmds: Vec::new(),
                dirty: false,
                view: View { eye: Eye::Off(Why::Idle), device: String::new(), asked: String::new(), rec: None },
                can_record: false,
                closed: false,
                done: false,
            }),
            cv: Condvar::new(),
            hub: Hub::default(),
        }
    }
}

/// 看的线程自己的状态，只有它碰。
struct Watch {
    tune: Tune,
    start: Instant,
    inner: Arc<Inner>,
    make: fn() -> Option<Box<dyn Finder>>,
    want: Want,
    /// 没有取帧线程，一直不能用
    broken: bool,
    /// 出错或太慢，停用到重新打开为止。太慢时过一阵自动再试
    blocked: Option<Why>,
    /// 下一次太慢停用后等多久再试
    slow_wait: Duration,
    /// 这一次打开的代号；0 = 没有要摄像头
    id: u64,
    /// 要摄像头的时刻
    asked: Duration,
    /// 这次何时开始有画面
    live_at: Option<Duration>,
    opened: bool,
    /// 实际打开的摄像头
    actual: String,
    /// 已经收到画面
    live: bool,
    /// 上一次打不开或断开的原因
    why: Option<Why>,
    retry_at: Option<Duration>,
    finder: Option<Box<dyn Finder>>,
    /// 还没看过的画面
    img: Option<Image>,
    /// 上一张新画面到的时刻（刚打开时是打开的时刻）
    last_new: Duration,
    next_due: Duration,
    no_face_since: Option<Duration>,
    took: VecDeque<Duration>,
    smooth: Smooth,
    eye: Eye,
    /// 等下一次判断时开始录
    pending: Option<String>,
    rec: Option<Recorder>,
    shown: Option<(String, Rec)>,
}

impl Watch {
    fn new(inner: Arc<Inner>, tune: Tune, make: fn() -> Option<Box<dyn Finder>>) -> Watch {
        Watch {
            slow_wait: tune.slow_retry,
            tune,
            start: Instant::now(),
            inner,
            make,
            want: Want::default(),
            broken: false,
            blocked: None,
            id: 0,
            asked: Duration::ZERO,
            live_at: None,
            opened: false,
            actual: String::new(),
            live: false,
            why: None,
            retry_at: None,
            finder: None,
            img: None,
            last_new: Duration::ZERO,
            next_due: Duration::ZERO,
            no_face_since: None,
            took: VecDeque::new(),
            smooth: Smooth::default(),
            eye: Eye::Nobody,
            pending: None,
            rec: None,
            shown: None,
        }
    }

    fn clock(&self) -> Duration {
        match &self.tune.clock {
            Some(c) => Duration::from_millis(c.load(std::sync::atomic::Ordering::Relaxed)),
            None => self.start.elapsed().saturating_mul(self.tune.speed),
        }
    }

    fn run(&mut self, on_change: &dyn Fn(&View)) {
        let mut sent: Option<(View, Instant)> = None;
        // 开着时这么久看一次有没有新画面；关着时一直睡到下一次心跳
        let poll = (self.tune.step / 10 / self.tune.speed).max(Duration::from_millis(1));
        loop {
            let (want, was_off, cmds) = {
                let mut s = self.inner.lock();
                if s.closed {
                    return;
                }
                s.dirty = false;
                (s.want.clone(), std::mem::take(&mut s.was_off), std::mem::take(&mut s.cmds))
            };
            let now = self.clock();
            self.change(want, was_off, now);
            for c in cmds {
                self.stop_recording();
                match c {
                    Cmd::Record { pc, me, device } if self.live && me == self.want.me && device == self.want.device => {
                        self.pending = Some(pc);
                        self.no_face_since = None;
                        self.next_due = now;
                    }
                    _ => {}
                }
            }
            self.tick(now);

            let view = self.compose();
            let due = sent.as_ref().is_none_or(|(v, at)| *v != view || at.elapsed() >= self.tune.heartbeat);
            {
                let mut s = self.inner.lock();
                if s.closed {
                    return;
                }
                s.view = view.clone();
                s.can_record = self.live;
            }
            if due {
                // 锁里看过 closed 才调用；调用时不持有锁
                let _ = catch_unwind(AssertUnwindSafe(|| on_change(&view)));
                sent = Some((view, Instant::now()));
            }
            let nap = if self.want.on && self.blocked.is_none() {
                poll
            } else {
                sent.as_ref().map_or(poll, |(_, at)| self.tune.heartbeat.saturating_sub(at.elapsed()))
            };
            let s = self.inner.lock();
            drop(self.inner.cv.wait_timeout_while(s, nap, |s| !s.dirty && !s.closed));
        }
    }

    fn change(&mut self, new: Want, was_off: bool, now: Duration) {
        let old = std::mem::replace(&mut self.want, new);
        let restart = was_off || !old.on;
        if !self.want.on || restart {
            if self.id != 0 || self.blocked.is_some() || self.retry_at.is_some() {
                self.stop();
            }
            self.blocked = None;
            self.slow_wait = self.tune.slow_retry;
            self.why = None;
            self.retry_at = None;
            if self.want.on && self.broken {
                self.blocked = Some(Why::Missing);
            } else if self.want.on {
                self.ask(now);
            }
        } else if (&old.device, old.again) != (&self.want.device, self.want.again) && !self.broken {
            // 换一个摄像头也算重新来过
            self.blocked = None;
            self.slow_wait = self.tune.slow_retry;
            self.why = None;
            self.ask(now);
        } else if old.me != self.want.me {
            self.stop_recording();
            self.fresh_eye();
            self.next_due = now;
        } else if old.dirs != self.want.dirs {
            // 旧结论可能指着刚移走的电脑
            self.fresh_eye();
            self.next_due = now;
        }
    }

    /// 要摄像头。取帧线程先放掉旧的，再开新的；它卡住时这里只是等，不会再要一次。
    fn ask(&mut self, now: Duration) {
        self.stop();
        self.retry_at = None;
        self.asked = now;
        self.id = self.inner.hub.ask(Some(&self.want.device));
    }

    /// 不要摄像头了，或者它断开了：放掉模型，结论作废。
    fn stop(&mut self) {
        self.inner.hub.ask(None);
        self.id = 0;
        if self.live {
            log::info!("看屏幕：不再用摄像头");
        }
        self.live = false;
        self.live_at = None;
        self.opened = false;
        self.actual.clear();
        self.finder = None;
        self.img = None;
        self.no_face_since = None;
        self.took.clear();
        self.stop_recording();
        self.fresh_eye();
    }

    fn block(&mut self, why: Why, now: Duration) {
        // 顺利用了好一阵才变慢：是一时的，从头算。等摄像头打开的时间不算
        if self.live_at.is_some_and(|t| now.saturating_sub(t) > self.slow_wait * 2) {
            self.slow_wait = self.tune.slow_retry;
        }
        self.stop();
        self.blocked = Some(why);
        self.retry_at = (why == Why::Slow).then(|| now + self.slow_wait);
        self.slow_wait = (self.slow_wait * 2).min(SLOW_MAX);
    }

    fn fresh_eye(&mut self) {
        self.smooth = Smooth::default();
        self.eye = Eye::Nobody;
    }

    fn stop_recording(&mut self) {
        self.pending = None;
        if self.rec.take().is_some() {
            // 录制前的结论早就过时了
            self.fresh_eye();
        }
        self.shown = None;
    }

    fn tick(&mut self, now: Duration) {
        if self.want.on && self.blocked == Some(Why::Slow) && self.retry_at.is_some_and(|t| now >= t) {
            self.blocked = None;
            self.why = Some(Why::Slow);
        }
        if !self.want.on || self.blocked.is_some() {
            return;
        }
        if self.retry_at.is_some_and(|t| now >= t) {
            self.ask(now);
        }
        self.take(now);
        if self.id == 0 {
            return;
        }
        if !self.opened {
            // 打开要多久由摄像头那边限定。太久就说打不开，但不作废重来，否则慢的永远打不开
            if now.saturating_sub(self.asked) >= self.tune.missing {
                self.why = Some(Why::Missing);
            }
            return;
        }
        let age = now.saturating_sub(self.last_new);
        if age >= self.tune.missing {
            self.ask(now);
            self.why = Some(Why::Missing);
            return;
        }
        if self.live && now >= self.next_due {
            self.look(now, age);
        }
    }

    /// 收取帧线程的事件和画面。
    fn take(&mut self, now: Duration) {
        let (events, img) = {
            let mut s = self.inner.hub.lock();
            (std::mem::take(&mut s.events), s.latest.take())
        };
        for e in events {
            match e {
                Event::Opened { id, actual } if id == self.id => {
                    self.opened = true;
                    self.actual = actual;
                    self.last_new = now;
                    self.why = None;
                }
                Event::Lost { id, why } if id == self.id => {
                    self.stop();
                    self.why = Some(why);
                    self.retry_at = Some(now + self.tune.retry);
                }
                _ => {}
            }
        }
        // 画面只会是当前这次打开的：换一次就清空，见 Hub::ask
        let Some((img, at)) = img.filter(|_| self.id != 0) else { return };
        self.img = Some(img);
        // 按画面到的时刻算，不按取走的时刻：看的线程可能刚卡了一阵
        let late = if self.tune.clock.is_some() { Duration::ZERO } else { at.elapsed() * self.tune.speed };
        self.last_new = now.saturating_sub(late);
        if !self.live {
            // 真有画面了才加载模型：摄像头一直打不开时不用反复加载
            match catch_unwind(self.make) {
                Ok(Some(f)) => {
                    self.finder = Some(f);
                    self.live = true;
                    self.live_at = Some(now);
                    log::info!("看屏幕：开始用摄像头");
                    self.next_due = now;
                    // 加载要一阵子，这张已经旧了，等下一张
                    self.img = None;
                }
                _ => {
                    log::warn!("看屏幕：找脸模型加载失败");
                    self.block(Why::Missing, now);
                }
            }
        }
    }

    /// 判断一次。`age`：最近一张新画面到了多久。
    fn look(&mut self, now: Duration, age: Duration) {
        let real = Instant::now();
        let face = match self.img.take().filter(|_| age < self.tune.stale) {
            Some(img) => match self.see(&img, now) {
                Ok(face) => face,
                Err(why) => return self.block(why, now),
            },
            // 还没有新画面：旧的看过了，不重复算
            None if age < self.tune.stale => return,
            None => None,
        };
        if let Some(pc) = self.pending.take() {
            self.rec = Some(Recorder::new(&pc, now));
            self.shown = Some((pc, Rec::Wait));
        }
        if let (Some(r), Some((_, shown))) = (&mut self.rec, &mut self.shown) {
            *shown = r.push(now, face, &self.want.me, &self.actual, &self.want.dirs);
            if matches!(shown, Rec::Done(_) | Rec::Failed(_)) {
                self.rec = None;
                self.fresh_eye();
            }
        }
        if self.rec.is_none() && real.elapsed() > TOO_OLD {
            self.fresh_eye();
        } else if self.rec.is_none() {
            let seen = judge::judge(face, &self.want.me, &self.actual, &self.want.dirs);
            let steady = self.smooth.push(now, seen);
            self.eye = judge::eye(&steady, &self.want.me);
        }
        if face.is_some() {
            self.no_face_since = None;
        } else {
            self.no_face_since.get_or_insert(now);
        }
        let quiet = self.no_face_since.is_some_and(|t| now.saturating_sub(t) >= self.tune.quiet_after);
        // 录制时一直按正常节奏
        self.next_due = now + if quiet && self.rec.is_none() { self.tune.quiet_step } else { self.tune.step };
    }

    /// 找脸。出错或一直太慢时返回停用的原因。
    fn see(&mut self, img: &Image, now: Duration) -> Result<Option<(f32, f32)>, Why> {
        let f = self.finder.as_mut().ok_or(Why::Missing)?;
        let t = (self.tune.work)();
        let face = catch_unwind(AssertUnwindSafe(|| f.see(img, now))).map_err(|_| {
            log::warn!("看屏幕：找脸出错，已停用");
            Why::Missing
        })?;
        self.took.push_back((self.tune.work)().saturating_sub(t));
        if self.took.len() > self.tune.slow_n {
            self.took.pop_front();
        }
        let n = self.tune.slow_n as u32;
        if self.took.len() == self.tune.slow_n && self.took.iter().sum::<Duration>() > self.tune.slow_avg * n {
            return Err(Why::Slow);
        }
        Ok(face)
    }

    fn compose(&self) -> View {
        let eye = if !self.want.on {
            Eye::Off(self.want.off_why.unwrap_or(Why::Idle))
        } else if let Some(w) = self.blocked {
            Eye::Off(w)
        } else if !self.live {
            Eye::Off(self.why.unwrap_or(Why::Idle))
        } else if self.rec.is_some() {
            Eye::Recording
        } else {
            self.eye.clone()
        };
        View { eye, device: self.actual.clone(), asked: self.want.device.clone(), rec: self.shown.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    /// 同一套测试并行跑会互相抢 CPU，计时类的断言会不稳；串行跑整个文件也不到 15 秒。
    static SERIAL: Mutex<()> = Mutex::new(());

    /// 只有测优先级的那个测试打开。
    pub static LOW: AtomicBool = AtomicBool::new(false);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[track_caller]
    fn wait_until<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(v) = f() {
                return v;
            }
            if Instant::now() >= end {
                panic!("等待超时");
            }
            std::thread::sleep(ms(1));
        }
    }

    fn wait_eye(e: &Eyes, want: &Eye) {
        wait_until(|| (e.view().eye == *want).then_some(()));
    }

    /// 短的、快的常数，给不关心具体时长的测试用。
    /// 测试里的假找脸只睡觉、不干活，所以按墙上时间算
    fn wall() -> Duration {
        static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        T0.get_or_init(Instant::now).elapsed()
    }
    fn quick() -> Tune {
        Tune {
            step: ms(15),
            quiet_step: ms(30),
            quiet_after: ms(200),
            heartbeat: ms(30),
            stale: ms(120),
            missing: ms(500),
            retry: ms(50),
            slow_n: 20,
            slow_avg: ms(100),
            slow_retry: Duration::from_secs(60),
            work: wall,
            speed: 1,
            clock: None,
        }
    }

    struct NoFace;
    impl Finder for NoFace {
        fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
            None
        }
    }
    fn no_face_finder() -> Option<Box<dyn Finder>> {
        Some(Box::new(NoFace))
    }

    /// 什么也不给、被 drop 时计数的摄像头。
    struct NullCam {
        drops: Arc<AtomicUsize>,
    }
    impl Camera for NullCam {
        fn next(&mut self) -> Result<Option<Image>, Why> {
            std::thread::sleep(ms(1));
            Ok(None)
        }
    }
    impl Drop for NullCam {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// 一直给一张 1×1 的合法画面，被 drop 时计数。
    struct FrameCam {
        drops: Arc<AtomicUsize>,
    }
    impl Camera for FrameCam {
        fn next(&mut self) -> Result<Option<Image>, Why> {
            std::thread::sleep(ms(1));
            Ok(Some(Image { w: 1, h: 1, rgb: vec![0, 0, 0] }))
        }
    }
    impl Drop for FrameCam {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn needed_table() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for camera in [false, true] {
            for released in [false, true] {
                for wanted in [false, true] {
                    for page in [false, true] {
                        let want = camera && !released && (wanted || page);
                        assert_eq!(needed(camera, released, wanted, page), want, "{camera} {released} {wanted} {page}");
                    }
                }
            }
        }
        assert!(!needed(true, true, true, true));
        assert!(!needed(false, false, true, true));
    }

    #[test]
    fn opens_only_when_wanted() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let opens = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (o, d) = (opens.clone(), drops.clone());
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            o.fetch_add(1, Ordering::SeqCst);
            Ok((Box::new(NullCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let e = start_with(open, no_face_finder, |_| {}, quick());
        assert_eq!(e.view().eye, Eye::Off(Why::Idle));
        e.set(Want { on: false, off_why: Some(Why::Disabled), ..Default::default() });
        wait_eye(&e, &Eye::Off(Why::Disabled));
        assert_eq!(opens.load(Ordering::SeqCst), 0);
        e.set(Want { on: true, ..Default::default() });
        wait_until(|| (opens.load(Ordering::SeqCst) == 1).then_some(()));
        e.set(Want { on: false, off_why: Some(Why::Disabled), ..Default::default() });
        let t0 = Instant::now();
        wait_until(|| (drops.load(Ordering::SeqCst) == 1).then_some(()));
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        wait_eye(&e, &Eye::Off(Why::Disabled));
    }

    #[test]
    fn keeps_only_the_latest_frame() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        struct Cam {
            t0: Instant,
        }
        impl Camera for Cam {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                std::thread::sleep(ms(1));
                // 按时间算帧号：每 10 毫秒一帧，不受 sleep 精度影响
                let n = (self.t0.elapsed().as_millis() / 10) as usize + 1;
                let b = n as u32;
                Ok(Some(Image { w: 1, h: 1, rgb: vec![b as u8, (b >> 8) as u8, (b >> 16) as u8] }))
            }
        }
        static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        SEEN.lock().unwrap().clear();
        struct SlowFinder;
        impl Finder for SlowFinder {
            fn see(&mut self, f: &Image, _: Duration) -> Option<(f32, f32)> {
                std::thread::sleep(ms(60));
                let n = f.rgb[0] as usize | (f.rgb[1] as usize) << 8 | (f.rgb[2] as usize) << 16;
                SEEN.lock().unwrap().push(n);
                Some((0.0, 0.0))
            }
        }
        fn slow_finder() -> Option<Box<dyn Finder>> {
            Some(Box::new(SlowFinder))
        }
        let t0 = Instant::now();
        let open: Open = Box::new(move |_dev: &str, _: Wanted| {
            Ok((Box::new(Cam { t0 }) as Box<dyn Camera>, "cam".to_string()))
        });
        let mut tune = Tune::default();
        tune.slow_n = 10000;
        tune.slow_avg = Duration::from_secs(10);
        let e = start_with(open, slow_finder, |_| {}, tune);
        e.set(Want { on: true, ..Default::default() });
        std::thread::sleep(ms(300));
        wait_until(|| (SEEN.lock().unwrap().len() >= 4).then_some(()));
        let seen = SEEN.lock().unwrap().clone();
        for p in seen.windows(2) {
            assert!(p[1].saturating_sub(p[0]) >= 15, "{seen:?}");
        }
    }

    #[test]
    fn slow_pc_stops() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static CALLS: Mutex<Option<Arc<AtomicUsize>>> = Mutex::new(None);
        struct SlowFinder;
        impl Finder for SlowFinder {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                CALLS.lock().unwrap().as_ref().unwrap().fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(ms(120));
                Some((0.0, 0.0))
            }
        }
        fn make() -> Option<Box<dyn Finder>> {
            Some(Box::new(SlowFinder))
        }
        let calls = Arc::new(AtomicUsize::new(0));
        *CALLS.lock().unwrap() = Some(calls.clone());
        let opens = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (o, d) = (opens.clone(), drops.clone());
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            o.fetch_add(1, Ordering::SeqCst);
            Ok((Box::new(FrameCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let mut tune = quick();
        tune.step = ms(10);
        tune.slow_n = 5;
        tune.slow_avg = ms(100);
        let e = start_with(open, make, |_| {}, tune);
        e.set(Want { on: true, ..Default::default() });
        wait_eye(&e, &Eye::Off(Why::Slow));
        let n = calls.load(Ordering::SeqCst);
        assert!(n <= 25, "慢的 see 次数 {n}");
        wait_until(|| (drops.load(Ordering::SeqCst) == 1).then_some(()));
        std::thread::sleep(ms(150));
        assert_eq!(opens.load(Ordering::SeqCst), 1, "Slow 后不得自动重开");
        e.set(Want { on: false, ..Default::default() });
        wait_until(|| (e.view().eye == Eye::Off(Why::Idle)).then_some(()));
        e.set(Want { on: true, ..Default::default() });
        wait_until(|| (opens.load(Ordering::SeqCst) >= 2).then_some(()));
    }

    /// 太慢停用后自动再试，越等越久；换摄像头从头算
    #[test]
    fn slow_tries_again_later_and_later() {
        let mut tune = quick();
        tune.slow_retry = Duration::from_secs(60);
        let mut w = Watch::new(Arc::new(Inner::new()), tune, no_face_finder);
        let s = Duration::from_secs;
        w.change(Want { on: true, ..Default::default() }, false, s(0));
        let mut now = s(0);
        for wait in [60u64, 120, 240, 480, 960, 1920, 3600, 3600] {
            w.block(Why::Slow, now + s(4));
            assert_eq!(w.compose().eye, Eye::Off(Why::Slow));
            now += s(4 + wait);
            w.tick(now - ms(1));
            assert!(w.id == 0 && w.blocked.is_some(), "{wait} 秒前不该再试");
            w.tick(now);
            assert!(w.id != 0 && w.blocked.is_none(), "{wait} 秒后该再试");
            assert_eq!(w.compose().eye, Eye::Off(Why::Slow), "还没画面时仍说太慢");
        }
        // 换摄像头也从头算
        w.block(Why::Slow, now);
        w.change(Want { on: true, device: "x".into(), ..Default::default() }, false, now);
        assert_eq!(w.slow_wait, s(60));
        // 等了很久才打开，一有画面就太慢：不算顺利用过
        for want in [60, 120] {
            w.ask(now);
            now += s(8000);
            w.live_at = Some(now);
            w.block(Why::Slow, now + s(4));
            assert_eq!(w.retry_at, Some(now + s(4 + want)));
        }
        // 顺利用了很久才变慢：从 60 秒算
        w.ask(now);
        w.live_at = Some(now);
        now += s(8000);
        w.block(Why::Slow, now);
        assert_eq!(w.retry_at, Some(now + s(60)));
        // 出错停用的不自己重试
        w.block(Why::Missing, now);
        w.tick(now + s(99999));
        assert_eq!(w.blocked, Some(Why::Missing));
    }

    /// 别的软件占满处理器：看一张要等很久，但没花多少处理器时间。不停用，也不凭旧画面下结论
    #[test]
    fn waiting_is_not_being_slow() {
        struct Sleepy(Duration);
        impl Finder for Sleepy {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                std::thread::sleep(self.0);
                Some((0.0, 0.0))
            }
        }
        let mut tune = quick();
        tune.work = Tune::default().work;
        tune.slow_n = 2;
        let mut w = Watch::new(Arc::new(Inner::new()), tune, no_face_finder);
        w.want = Want { on: true, me: "me".into(), ..Default::default() };
        w.live = true;
        let mut now = ms(0);
        let mut see = |w: &mut Watch, nap| {
            w.finder = Some(Box::new(Sleepy(nap)));
            w.img = Some(Image { w: 1, h: 1, rgb: vec![0; 3] });
            now += ms(200);
            w.look(now, ms(0));
        };
        for _ in 0..3 {
            see(&mut w, ms(150));
        }
        assert_eq!((w.blocked, w.compose().eye), (None, Eye::Own { off: 0.0 }));
        see(&mut w, ms(600));
        assert_eq!((w.blocked, w.compose().eye), (None, Eye::Nobody));
    }

    struct Center;
    impl Finder for Center {
        fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
            Some((0.0, 0.0))
        }
    }
    fn center_finder() -> Option<Box<dyn Finder>> {
        Some(Box::new(Center))
    }

    #[test]
    fn slows_down_when_nobody_is_there() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static TIMES: Mutex<Vec<Instant>> = Mutex::new(Vec::new());
        static FACE: AtomicBool = AtomicBool::new(false);
        struct F;
        impl Finder for F {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                TIMES.lock().unwrap().push(Instant::now());
                FACE.load(Ordering::SeqCst).then_some((0.0, 0.0))
            }
        }
        fn make() -> Option<Box<dyn Finder>> {
            Some(Box::new(F))
        }
        TIMES.lock().unwrap().clear();
        FACE.store(false, Ordering::SeqCst);
        let drops = Arc::new(AtomicUsize::new(0));
        let d = drops.clone();
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            Ok((Box::new(FrameCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let mut tune = quick();
        tune.step = ms(20);
        tune.quiet_step = ms(70);
        tune.quiet_after = ms(200);
        tune.heartbeat = ms(1000);
        tune.stale = ms(2000);
        tune.missing = ms(5000);
        tune.slow_n = 1000;
        tune.slow_avg = ms(1000);
        let e = start_with(open, make, |_| {}, tune);
        e.set(Want { on: true, ..Default::default() });
        wait_until(|| (TIMES.lock().unwrap().len() >= 16).then_some(()));
        let before = TIMES.lock().unwrap().clone();
        let gaps: Vec<Duration> = before.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.iter().any(|g| *g >= ms(45)), "没有放慢：{gaps:?}");
        let mark = TIMES.lock().unwrap().len();
        FACE.store(true, Ordering::SeqCst);
        wait_until(|| (TIMES.lock().unwrap().len() >= mark + 5).then_some(()));
        let after = TIMES.lock().unwrap().clone();
        let tail: Vec<Duration> = after[mark..].windows(2).map(|w| w[1] - w[0]).collect();
        assert!(tail.iter().any(|g| *g <= ms(50)), "见到脸没有恢复：{tail:?}");
    }

    #[test]
    fn busy_camera_is_retried() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = attempts.clone();
        let drops = Arc::new(AtomicUsize::new(0));
        let d = drops.clone();
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            let n = a.fetch_add(1, Ordering::SeqCst) + 1;
            if n <= 2 {
                Err(Why::Busy)
            } else {
                Ok((Box::new(FrameCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
            }
        });
        let mut tune = quick();
        tune.step = ms(10);
        tune.retry = ms(100);
        let e = start_with(open, no_face_finder, |_| {}, tune);
        e.set(Want { on: true, ..Default::default() });
        wait_eye(&e, &Eye::Off(Why::Busy));
        wait_until(|| (attempts.load(Ordering::SeqCst) >= 3).then_some(()));
        wait_eye(&e, &Eye::Nobody);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn unplugged_camera_recovers() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        struct FiniteCam {
            left: usize,
            drops: Arc<AtomicUsize>,
        }
        impl Camera for FiniteCam {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                if self.left == 0 {
                    return Err(Why::Missing);
                }
                self.left -= 1;
                std::thread::sleep(ms(1));
                Ok(Some(Image { w: 1, h: 1, rgb: vec![0, 0, 0] }))
            }
        }
        impl Drop for FiniteCam {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        let attempts = Arc::new(AtomicUsize::new(0));
        let a = attempts.clone();
        let drops = Arc::new(AtomicUsize::new(0));
        let d = drops.clone();
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            let n = a.fetch_add(1, Ordering::SeqCst) + 1;
            let left = if n == 1 { 3 } else { usize::MAX };
            Ok((Box::new(FiniteCam { left, drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let mut tune = quick();
        tune.step = ms(10);
        tune.retry = ms(80);
        let e = start_with(open, no_face_finder, |_| {}, tune);
        e.set(Want { on: true, ..Default::default() });
        wait_until(|| (attempts.load(Ordering::SeqCst) >= 2).then_some(()));
        wait_eye(&e, &Eye::Nobody);
    }

    #[test]
    fn a_panic_does_not_kill_the_app() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static PANIC: AtomicBool = AtomicBool::new(true);
        struct Boom;
        impl Finder for Boom {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                if PANIC.load(Ordering::SeqCst) {
                    panic!("boom");
                }
                Some((0.0, 0.0))
            }
        }
        fn make() -> Option<Box<dyn Finder>> {
            Some(Box::new(Boom))
        }
        PANIC.store(true, Ordering::SeqCst);
        let opens = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (o, d) = (opens.clone(), drops.clone());
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            o.fetch_add(1, Ordering::SeqCst);
            Ok((Box::new(FrameCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let e = start_with(open, make, |_| {}, quick());
        e.set(Want { on: true, ..Default::default() });
        wait_eye(&e, &Eye::Off(Why::Missing));
        wait_until(|| (drops.load(Ordering::SeqCst) == 1).then_some(()));
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        PANIC.store(false, Ordering::SeqCst);
        e.set(Want { on: false, ..Default::default() });
        wait_eye(&e, &Eye::Off(Why::Idle));
        e.set(Want { on: true, ..Default::default() });
        wait_eye(&e, &Eye::Own { off: 0.0 });
        assert!(opens.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn finder_none_is_missing() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        fn none_finder() -> Option<Box<dyn Finder>> {
            None
        }
        let opens = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (o, d) = (opens.clone(), drops.clone());
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            o.fetch_add(1, Ordering::SeqCst);
            Ok((Box::new(FrameCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let e = start_with(open, none_finder, |_| {}, quick());
        e.set(Want { on: true, ..Default::default() });
        wait_eye(&e, &Eye::Off(Why::Missing));
        // 有画面才加载模型；加载不了就放掉摄像头，不再重开
        wait_until(|| (drops.load(Ordering::SeqCst) == 1).then_some(()));
        std::thread::sleep(ms(200));
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn tune_values_are_fixed() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let t = Tune::default();
        assert_eq!(t.step, ms(200));
        assert_eq!(t.quiet_step, ms(500));
        assert_eq!(t.heartbeat, ms(500));
        assert_eq!(t.quiet_after, Duration::from_secs(10));
        assert_eq!(t.missing, Duration::from_secs(5));
        assert_eq!(t.retry, Duration::from_secs(5));
        assert_eq!(t.stale, Duration::from_secs(1));
        assert_eq!(t.slow_n, 20);
        assert_eq!(t.slow_avg, ms(100));
        assert_eq!((t.slow_retry, SLOW_MAX), (Duration::from_secs(60), Duration::from_secs(3600)));
        // 睡觉不算干活，算东西才算
        let a = (t.work)();
        std::thread::sleep(ms(200));
        let b = (t.work)();
        assert!(b - a < ms(100), "睡觉不算：{:?}", b - a);
        let end = Instant::now() + Duration::from_secs(5);
        while (t.work)() - b < ms(100) {
            assert!(Instant::now() < end, "干了活却没算上");
        }
        assert_eq!(t.speed, 1);
    }

    struct Sixty;
    impl Finder for Sixty {
        fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
            Some((60.0, 0.0))
        }
    }
    fn sixty_finder() -> Option<Box<dyn Finder>> {
        Some(Box::new(Sixty))
    }

    fn rec_tune() -> Tune {
        let mut t = Tune::default();
        t.speed = 10;
        t.step = ms(25);
        t
    }

    fn rec_want() -> Want {
        Want { on: true, device: "cam".into(), me: "me".into(), ..Default::default() }
    }

    fn rec_eyes_with(t: Tune) -> (Eyes, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let opens = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (o, d) = (opens.clone(), drops.clone());
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            o.fetch_add(1, Ordering::SeqCst);
            Ok((Box::new(FrameCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        (start_with(open, sixty_finder, |_| {}, t), opens, drops)
    }

    fn rec_eyes() -> (Eyes, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        rec_eyes_with(rec_tune())
    }

    static REC_SEEN: AtomicUsize = AtomicUsize::new(0);

    fn drive(e: &Eyes, clock: &Arc<AtomicU64>, ok: impl Fn(&View) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if ok(&e.view()) {
                return;
            }
            let before = REC_SEEN.load(Ordering::SeqCst);
            clock.fetch_add(200, Ordering::Relaxed);
            let t = Instant::now();
            loop {
                if ok(&e.view()) || REC_SEEN.load(Ordering::SeqCst) != before {
                    break;
                }
                if t.elapsed() > Duration::from_secs(5) {
                    panic!("drive 等不到一帧");
                }
                std::thread::sleep(ms(1));
            }
            if Instant::now() >= end {
                panic!("等时钟超时");
            }
        }
    }

    #[test]
    fn recording_reports_recording() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        struct CS;
        impl Finder for CS {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                REC_SEEN.fetch_add(1, Ordering::SeqCst);
                Some((60.0, 0.0))
            }
        }
        fn counting() -> Option<Box<dyn Finder>> {
            Some(Box::new(CS))
        }
        REC_SEEN.store(0, Ordering::SeqCst);
        let clock = Arc::new(AtomicU64::new(5000));
        let mut t = Tune::default();
        t.clock = Some(clock.clone());
        let opens = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (o, d) = (opens.clone(), drops.clone());
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            o.fetch_add(1, Ordering::SeqCst);
            Ok((Box::new(FrameCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let e = start_with(open, counting, |_| {}, t);
        e.set(rec_want());
        drive(&e, &clock, |v| v.eye == Eye::Away);
        assert_eq!(e.view().rec, None);
        e.record("b");
        drive(&e, &clock, |v| v.eye == Eye::Recording);
        drive(&e, &clock, |v| matches!(v.rec, Some((ref p, Rec::Done(_))) if p == "b"));
        let (pc, r) = e.view().rec.clone().unwrap();
        assert_eq!(pc, "b");
        assert_eq!(r, Rec::Done(vec![(60.0, 0.0), (60.0, 0.0)]));
        assert_ne!(e.view().eye, Eye::Recording);
        e.cancel();
        wait_until(|| (e.view().rec == None).then_some(()));
    }

    #[test]
    fn record_ignored_before_first_frame() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let drops = Arc::new(AtomicUsize::new(0));
        let d = drops.clone();
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            Ok((Box::new(NullCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let e = start_with(open, no_face_finder, |_| {}, quick());
        e.set(Want { on: true, ..Default::default() });
        wait_eye(&e, &Eye::Off(Why::Idle));
        e.record("b");
        std::thread::sleep(ms(50));
        assert_eq!(e.view().rec, None);
        assert_eq!(e.view().eye, Eye::Off(Why::Idle));
    }

    #[test]
    fn recording_cancelled_on_me_change() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (e, _, _) = rec_eyes();
        e.set(rec_want());
        wait_eye(&e, &Eye::Away);
        e.record("b");
        wait_eye(&e, &Eye::Recording);
        e.set(Want { me: "other".into(), ..rec_want() });
        wait_until(|| (e.view().rec == None).then_some(()));
        assert_ne!(e.view().eye, Eye::Recording);
    }

    #[test]
    fn recording_cancelled_on_close() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (e, _, _) = rec_eyes();
        e.set(rec_want());
        wait_eye(&e, &Eye::Away);
        e.record("b");
        wait_eye(&e, &Eye::Recording);
        e.set(Want { on: false, ..Default::default() });
        wait_until(|| (e.view().rec == None).then_some(()));
        assert_eq!(e.view().eye, Eye::Off(Why::Idle));
    }

    #[test]
    fn recording_cancelled_on_unplug() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        struct CountdownCam {
            left: Arc<AtomicUsize>,
            drops: Arc<AtomicUsize>,
        }
        impl Camera for CountdownCam {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                if self.left.load(Ordering::SeqCst) == 0 {
                    return Err(Why::Missing);
                }
                std::thread::sleep(ms(1));
                Ok(Some(Image { w: 1, h: 1, rgb: vec![0, 0, 0] }))
            }
        }
        impl Drop for CountdownCam {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        let left = Arc::new(AtomicUsize::new(100000));
        let drops = Arc::new(AtomicUsize::new(0));
        let (l, d) = (left.clone(), drops.clone());
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            Ok((Box::new(CountdownCam { left: l.clone(), drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let e = start_with(open, sixty_finder, |_| {}, rec_tune());
        e.set(rec_want());
        wait_eye(&e, &Eye::Away);
        e.record("b");
        wait_eye(&e, &Eye::Recording);
        left.store(0, Ordering::SeqCst);
        wait_until(|| (e.view().rec == None).then_some(()));
        wait_until(|| (e.view().eye == Eye::Off(Why::Missing)).then_some(()));
    }

    #[test]
    fn drop_is_quick() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let started = Arc::new(AtomicBool::new(false));
        let s = started.clone();
        let drops = Arc::new(AtomicUsize::new(0));
        let d = drops.clone();
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            s.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(2));
            Ok((Box::new(FrameCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let e = start_with(open, no_face_finder, move |_| {
            c.fetch_add(1, Ordering::SeqCst);
        }, quick());
        e.set(Want { on: true, ..Default::default() });
        wait_until(|| started.load(Ordering::SeqCst).then_some(()));
        let t0 = Instant::now();
        drop(e);
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        let after = calls.load(Ordering::SeqCst);
        std::thread::sleep(ms(200));
        assert_eq!(calls.load(Ordering::SeqCst), after, "drop 之后还调了 on_change");
        wait_until(|| (drops.load(Ordering::SeqCst) == 1).then_some(()));
    }

    #[test]
    fn stale_frames_become_none() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static STOP: AtomicBool = AtomicBool::new(false);
        struct StopCam {
            calls: Arc<AtomicUsize>,
            drops: Arc<AtomicUsize>,
        }
        impl Camera for StopCam {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                std::thread::sleep(ms(1));
                if STOP.load(Ordering::SeqCst) {
                    return Ok(None);
                }
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(Image { w: 1, h: 1, rgb: vec![0, 0, 0] }))
            }
        }
        impl Drop for StopCam {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        STOP.store(false, Ordering::SeqCst);
        let calls = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (c, d) = (calls.clone(), drops.clone());
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            Ok((Box::new(StopCam { calls: c.clone(), drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let mut tune = quick();
        tune.step = ms(10);
        tune.stale = ms(80);
        tune.missing = Duration::from_secs(100);
        tune.quiet_after = Duration::from_secs(100);
        tune.slow_n = 10000;
        tune.slow_avg = Duration::from_secs(10);
        let e = start_with(open, center_finder, |_| {}, tune);
        e.set(Want { on: true, ..Default::default() });
        wait_eye(&e, &Eye::Own { off: 0.0 });
        STOP.store(true, Ordering::SeqCst);
        let before = calls.load(Ordering::SeqCst);
        wait_eye(&e, &Eye::Nobody);
        let n = calls.load(Ordering::SeqCst);
        assert!(n >= before);
        std::thread::sleep(ms(100));
        assert_eq!(calls.load(Ordering::SeqCst), n, "过期的画面还在用");
    }

    #[test]
    fn five_seconds_without_frame_reopens() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        struct LeftCam {
            left: Arc<AtomicUsize>,
            drops: Arc<AtomicUsize>,
        }
        impl Camera for LeftCam {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                std::thread::sleep(ms(1));
                if self.left.load(Ordering::SeqCst) == 0 {
                    return Ok(None);
                }
                self.left.fetch_sub(1, Ordering::SeqCst);
                Ok(Some(Image { w: 1, h: 1, rgb: vec![0, 0, 0] }))
            }
        }
        impl Drop for LeftCam {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        let left = Arc::new(AtomicUsize::new(5));
        let opens = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (l, o, d) = (left.clone(), opens.clone(), drops.clone());
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            o.fetch_add(1, Ordering::SeqCst);
            Ok((Box::new(LeftCam { left: l.clone(), drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let mut tune = quick();
        tune.step = ms(10);
        tune.stale = ms(30);
        tune.missing = ms(200);
        tune.retry = ms(50);
        tune.quiet_after = Duration::from_secs(100);
        tune.slow_n = 10000;
        tune.slow_avg = Duration::from_secs(10);
        let e = start_with(open, center_finder, |_| {}, tune);
        e.set(Want { on: true, ..Default::default() });
        wait_until(|| (opens.load(Ordering::SeqCst) >= 2).then_some(()));
    }

    #[test]
    fn bad_images_are_dropped() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert!(ok_image(&Image { w: 1, h: 1, rgb: vec![0, 0, 0] }));
        assert!(!ok_image(&Image { w: 0, h: 0, rgb: vec![] }));
        assert!(!ok_image(&Image { w: 1, h: 1, rgb: vec![0, 0] }));
        assert!(!ok_image(&Image { w: 2, h: 2, rgb: vec![0; 5] }));
        assert!(!ok_image(&Image { w: 4097, h: 1, rgb: vec![0; 4097 * 3] }));
        assert!(!ok_image(&Image { w: usize::MAX, h: 2, rgb: vec![] }));
        static VALID_SEEN: AtomicUsize = AtomicUsize::new(0);
        struct JunkCam {
            i: usize,
        }
        impl Camera for JunkCam {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                self.i += 1;
                std::thread::sleep(ms(1));
                match self.i {
                    1 => Ok(Some(Image { w: 0, h: 0, rgb: vec![] })),
                    2 => Ok(Some(Image { w: 1, h: 1, rgb: vec![0, 0] })),
                    3 => Ok(Some(Image { w: 4097, h: 1, rgb: vec![0; 4097 * 3] })),
                    _ => Ok(Some(Image { w: 1, h: 1, rgb: vec![0, 0, 0] })),
                }
            }
        }
        struct CountFinder;
        impl Finder for CountFinder {
            fn see(&mut self, f: &Image, _: Duration) -> Option<(f32, f32)> {
                assert!(ok_image(f));
                VALID_SEEN.fetch_add(1, Ordering::SeqCst);
                Some((0.0, 0.0))
            }
        }
        fn count_finder() -> Option<Box<dyn Finder>> {
            Some(Box::new(CountFinder))
        }
        VALID_SEEN.store(0, Ordering::SeqCst);
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            Ok((Box::new(JunkCam { i: 0 }) as Box<dyn Camera>, dev.to_string()))
        });
        let e = start_with(open, count_finder, |_| {}, quick());
        e.set(Want { on: true, ..Default::default() });
        wait_eye(&e, &Eye::Own { off: 0.0 });
        assert!(VALID_SEEN.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn heartbeat_is_emitted_by_watch_thread() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let calls: Arc<Mutex<Vec<(Instant, View, std::thread::ThreadId)>>> = Arc::new(Mutex::new(Vec::new()));
        let holder: Arc<Mutex<Option<Arc<Eyes>>>> = Arc::new(Mutex::new(None));
        let c2 = calls.clone();
        let h2 = holder.clone();
        let did = Arc::new(AtomicBool::new(false));
        let d2 = did.clone();
        let main = std::thread::current().id();
        let e = Arc::new(start_with(
            Box::new(|dev: &str, _: Wanted| Ok((Box::new(FrameCam { drops: Arc::new(AtomicUsize::new(0)) }) as Box<dyn Camera>, dev.to_string()))),
            no_face_finder,
            move |v: &View| {
                c2.lock().unwrap().push((Instant::now(), v.clone(), std::thread::current().id()));
                if let Some(e) = h2.lock().unwrap().clone() {
                    let _ = e.view();
                    if !d2.swap(true, Ordering::SeqCst) {
                        e.set(Want::default());
                    }
                }
            },
            quick(),
        ));
        *holder.lock().unwrap() = Some(e.clone());
        wait_until(|| (calls.lock().unwrap().len() >= 4).then_some(()));
        let got = calls.lock().unwrap().clone();
        for w in got.windows(2) {
            // 常数是 30 毫秒；放宽是因为电脑忙时会晚
            assert!(w[1].0 - w[0].0 < Duration::from_secs(3), "心跳太慢");
        }
        assert!(got.iter().all(|x| x.1 == got[0].1), "没变的时候 View 应该一样");
        assert!(got.iter().all(|x| x.2 != main), "on_change 不在看的线程");
    }

    #[test]
    fn callback_panic_is_caught() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let e = start_with(no_face_finder_open(), no_face_finder, move |_| {
            n2.fetch_add(1, Ordering::SeqCst);
            panic!("callback boom");
        }, quick());
        wait_until(|| (n.load(Ordering::SeqCst) >= 3).then_some(()));
        let _ = e.view();
        e.set(Want { on: true, ..Default::default() });
        wait_eye(&e, &Eye::Nobody);
    }

    fn no_face_finder_open() -> Open {
        Box::new(|dev: &str, _: Wanted| Ok((Box::new(FrameCam { drops: Arc::new(AtomicUsize::new(0)) }) as Box<dyn Camera>, dev.to_string())))
    }


    #[test]
    fn no_first_frame_turns_missing_and_reopens() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let opens = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (o, d) = (opens.clone(), drops.clone());
        let open: Open = Box::new(move |dev: &str, _: Wanted| {
            o.fetch_add(1, Ordering::SeqCst);
            Ok((Box::new(NullCam { drops: d.clone() }) as Box<dyn Camera>, dev.to_string()))
        });
        let mut tune = quick();
        tune.step = ms(10);
        tune.missing = ms(200);
        tune.retry = ms(1000);
        tune.quiet_after = Duration::from_secs(100);
        tune.slow_n = 10000;
        tune.slow_avg = Duration::from_secs(10);
        let e = start_with(open, no_face_finder, |_| {}, tune);
        e.set(Want { on: true, ..Default::default() });
        wait_until(|| (opens.load(Ordering::SeqCst) >= 2).then_some(()));
    }

    #[test]
    fn recording_cancelled_on_device_change() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (e, _, _) = rec_eyes();
        e.set(rec_want());
        wait_eye(&e, &Eye::Away);
        e.record("b");
        wait_eye(&e, &Eye::Recording);
        e.set(Want { device: "other".into(), ..rec_want() });
        wait_until(|| (e.view().rec == None).then_some(()));
        assert_ne!(e.view().eye, Eye::Recording);
    }

    fn on() -> Want {
        Want { on: true, me: "me".into(), ..Default::default() }
    }

    /// 每个测试一份的计数：同时开着几个、最多同时几个、开过几次。
    #[derive(Default)]
    struct Count {
        now: AtomicUsize,
        most: AtomicUsize,
        opens: AtomicUsize,
    }
    struct Counted(Arc<Count>, u64);
    impl Counted {
        fn open(c: &Arc<Count>, gap: u64) -> Box<dyn Camera> {
            c.opens.fetch_add(1, Ordering::SeqCst);
            let n = c.now.fetch_add(1, Ordering::SeqCst) + 1;
            c.most.fetch_max(n, Ordering::SeqCst);
            Box::new(Counted(c.clone(), gap))
        }
    }
    impl Camera for Counted {
        fn next(&mut self) -> Result<Option<Image>, Why> {
            std::thread::sleep(ms(self.1));
            Ok(Some(Image { w: 1, h: 1, rgb: vec![0; 3] }))
        }
    }
    impl Drop for Counted {
        fn drop(&mut self) {
            std::thread::sleep(ms(30)); // 关闭要一会儿
            self.0.now.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_slow_camera_still_opens() {
        // 打开的时间比“没画面就重开”的时限长得多：先报打不开，但不作废重来
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let c = Arc::new(Count::default());
        let c2 = c.clone();
        let open: Open = Box::new(move |d, _| {
            std::thread::sleep(ms(600));
            Ok((Counted::open(&c2, 1), d.to_string()))
        });
        let e = start_with(open, no_face_finder, |_| {}, Tune { missing: ms(100), ..quick() });
        e.set(on());
        wait_eye(&e, &Eye::Off(Why::Missing));
        wait_until(|| (!matches!(e.view().eye, Eye::Off(_))).then_some(()));
        assert_eq!(c.opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn never_two_cameras_at_once() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let c = Arc::new(Count::default());
        let c2 = c.clone();
        let open: Open = Box::new(move |d, _| {
            let cam = Counted::open(&c2, 1);
            std::thread::sleep(ms(5));
            Ok((cam, d.to_string()))
        });
        let e = start_with(open, no_face_finder, |_| {}, quick());
        for i in 0..20 {
            e.set(Want { device: format!("cam{i}"), on: i % 3 != 2, ..on() });
            std::thread::sleep(ms(i * 2));
        }
        e.set(Want { device: "last".into(), ..on() });
        wait_until(|| (e.view().device == "last").then_some(()));
        assert_eq!(c.most.load(Ordering::SeqCst), 1);
        drop(e);
        assert_eq!(c.now.load(Ordering::SeqCst), 0, "drop 返回时摄像头已经放掉");
    }

    #[test]
    fn each_frame_is_looked_at_once() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static SEES: AtomicUsize = AtomicUsize::new(0);
        struct F;
        impl Finder for F {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                SEES.fetch_add(1, Ordering::SeqCst);
                Some((0.0, 0.0))
            }
        }
        let c = Arc::new(Count::default());
        let c2 = c.clone();
        // 每 100 毫秒一张，判断的节奏是 5 毫秒
        let open: Open = Box::new(move |d, _| Ok((Counted::open(&c2, 100), d.to_string())));
        let e = start_with(open, || Some(Box::new(F)), |_| {}, Tune { step: ms(5), stale: ms(5000), missing: ms(9000), ..quick() });
        e.set(on());
        wait_until(|| (SEES.load(Ordering::SeqCst) >= 1).then_some(()));
        let (t, n) = (Instant::now(), SEES.load(Ordering::SeqCst));
        std::thread::sleep(ms(600));
        let (most, n) = (t.elapsed().as_millis() as usize / 100 + 1, SEES.load(Ordering::SeqCst) - n);
        assert!(n >= 1 && n <= most, "{n} 次，最多应有 {most} 张新画面");
    }

    #[test]
    fn quick_commands_are_not_lost() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (e, ..) = rec_eyes();
        e.set(rec_want());
        wait_until(|| (!matches!(e.view().eye, Eye::Off(_))).then_some(()));
        for _ in 0..20 {
            e.record("a");
            e.cancel();
            e.record("b");
        }
        wait_until(|| (e.view().rec.is_some_and(|(pc, _)| pc == "b")).then_some(()));
        e.record("c");
        e.cancel();
        wait_until(|| e.view().rec.is_none().then_some(()));
        std::thread::sleep(ms(50));
        assert_eq!(e.view().rec, None);
    }

    #[test]
    fn off_and_on_at_once_starts_over() {
        // 停用后很快关了又开：看的线程可能只看到最后的“开”，也要重来
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static BAD: AtomicBool = AtomicBool::new(true);
        struct F;
        impl Finder for F {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                assert!(!BAD.load(Ordering::SeqCst), "故意出错");
                None
            }
        }
        BAD.store(true, Ordering::SeqCst);
        let c = Arc::new(Count::default());
        let c2 = c.clone();
        let open: Open = Box::new(move |d, _| Ok((Counted::open(&c2, 1), d.to_string())));
        let e = start_with(open, || Some(Box::new(F)), |_| {}, quick());
        e.set(on());
        wait_eye(&e, &Eye::Off(Why::Missing));
        BAD.store(false, Ordering::SeqCst);
        e.set(Want { on: false, ..on() });
        e.set(on());
        wait_eye(&e, &Eye::Nobody);
    }

    #[test]
    fn panicking_camera_is_tried_again() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        struct Bad;
        impl Camera for Bad {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                panic!("故意出错")
            }
        }
        impl Drop for Bad {
            fn drop(&mut self) {
                panic!("关闭时也出错")
            }
        }
        let c = Arc::new(Count::default());
        let c2 = c.clone();
        let n = AtomicUsize::new(0);
        let open: Open = Box::new(move |d, _| match n.fetch_add(1, Ordering::SeqCst) {
            0 => panic!("故意出错"),
            1 => Ok((Box::new(Bad), d.to_string())),
            _ => Ok((Counted::open(&c2, 1), d.to_string())),
        });
        let e = start_with(open, no_face_finder, |_| {}, quick());
        e.set(on());
        wait_eye(&e, &Eye::Nobody);
    }

    #[test]
    fn dropping_inside_the_callback_does_not_hang() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let slot: Arc<Mutex<Option<Eyes>>> = Arc::default();
        let (s, done) = (slot.clone(), Arc::new(AtomicUsize::new(0)));
        let d = done.clone();
        let e = start_with(Box::new(|_, _| Err(Why::Busy)), no_face_finder, move |_| {
            // 先取出来再放掉，不在锁里放
            let e = s.lock().unwrap().take();
            if let Some(e) = e {
                let t = Instant::now();
                drop(e);
                d.store(t.elapsed().as_millis() as usize + 1, Ordering::SeqCst);
            }
        }, quick());
        *slot.lock().unwrap() = Some(e);
        let took = wait_until(|| Some(done.load(Ordering::SeqCst)).filter(|n| *n > 0));
        assert!(took < 1000, "{took}");
    }

    /// 看哪台由这个数定：角度。
    fn facing(deg: &'static AtomicUsize) -> Option<(f32, f32)> {
        Some((deg.load(Ordering::SeqCst) as f32, 0.0))
    }

    #[test]
    fn a_frame_that_waited_too_long_is_not_used() {
        // 回调卡住期间摄像头也停了：卡住前到的画面已经旧了，不能当新的判断
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static SEES: AtomicUsize = AtomicUsize::new(0);
        struct F;
        impl Finder for F {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                SEES.fetch_add(1, Ordering::SeqCst);
                None
            }
        }
        /// 给两张画面就停：第一张用来加载模型，第二张在回调卡住时到
        struct Two(usize);
        impl Camera for Two {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                std::thread::sleep(ms(if self.0 == 1 { 100 } else { 1 }));
                self.0 += 1;
                Ok((self.0 <= 2).then(|| Image { w: 1, h: 1, rgb: vec![0; 3] }))
            }
        }
        let open: Open = Box::new(|d, _| Ok((Box::new(Two(0)), d.to_string())));
        let e = start_with(open, || Some(Box::new(F)), |v| {
            if v.eye == Eye::Nobody {
                std::thread::sleep(ms(800));
            }
        }, Tune { stale: ms(300), missing: ms(60_000), ..quick() });
        e.set(on());
        wait_eye(&e, &Eye::Nobody);
        std::thread::sleep(ms(1200));
        assert_eq!(SEES.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancelling_does_not_bring_back_the_old_answer() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static DEG: AtomicUsize = AtomicUsize::new(0);
        struct F;
        impl Finder for F {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                facing(&DEG)
            }
        }
        DEG.store(0, Ordering::SeqCst);
        let c = Arc::new(Count::default());
        let views: Arc<Mutex<Vec<Eye>>> = Arc::default();
        let v2 = views.clone();
        let open: Open = Box::new(move |d, _| Ok((Counted::open(&c, 1), d.to_string())));
        let e = start_with(open, || Some(Box::new(F)), move |v| v2.lock().unwrap().push(v.eye.clone()), Tune { step: ms(60), ..quick() });
        e.set(on());
        let own = |e: &Eye| matches!(e, Eye::Own { .. });
        wait_until(|| own(&e.view().eye).then_some(()));
        for again in [false, true] {
            e.record("b");
            wait_eye(&e, &Eye::Recording);
            DEG.store(80, Ordering::SeqCst);
            std::thread::sleep(ms(200));
            let from = views.lock().unwrap().len();
            if again { e.record("c") } else { e.cancel() }
            std::thread::sleep(ms(300));
            assert!(!views.lock().unwrap()[from..].iter().any(own), "{again}");
            if !again {
                DEG.store(0, Ordering::SeqCst);
                wait_until(|| own(&e.view().eye).then_some(()));
            }
        }
    }

    #[test]
    fn a_new_eyes_waits_for_the_old_camera() {
        // 旧的卡在打开里，drop 等不到它；新的要等它放掉才能开
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let c = Arc::new(Count::default());
        let make = |stuck: u64| -> Open {
            let c = c.clone();
            Box::new(move |d, _| {
                let cam = Counted::open(&c, 1);
                std::thread::sleep(ms(stuck));
                Ok((cam, d.to_string()))
            })
        };
        let old = start_with(make(3500), no_face_finder, |_| {}, quick());
        old.set(on());
        wait_until(|| (c.opens.load(Ordering::SeqCst) == 1).then_some(()));
        drop(old);
        assert_eq!(c.now.load(Ordering::SeqCst), 1, "旧的还没放掉");
        let new = start_with(make(0), no_face_finder, |_| {}, quick());
        new.set(on());
        wait_eye(&new, &Eye::Nobody);
        assert_eq!((c.most.load(Ordering::SeqCst), c.opens.load(Ordering::SeqCst)), (1, 2));
    }

    #[test]
    fn opening_can_be_called_off() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let state = Arc::new(AtomicUsize::new(0));
        let s = state.clone();
        let open: Open = Box::new(move |_, wanted| {
            s.store(1, Ordering::SeqCst);
            while wanted() {
                std::thread::sleep(ms(1));
            }
            s.store(2, Ordering::SeqCst);
            Err(Why::Missing)
        });
        let e = start_with(open, no_face_finder, |_| {}, quick());
        e.set(on());
        wait_until(|| (state.load(Ordering::SeqCst) == 1).then_some(()));
        e.set(Want { on: false, off_why: Some(Why::Released), ..on() });
        wait_until(|| (state.load(Ordering::SeqCst) == 2).then_some(()));
        wait_eye(&e, &Eye::Off(Why::Released));
    }

    #[test]
    fn the_real_device_and_the_changed_me_count() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static DEG: AtomicUsize = AtomicUsize::new(60);
        struct F;
        impl Finder for F {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                facing(&DEG)
            }
        }
        let c = Arc::new(Count::default());
        let open: Open = Box::new(move |_, _| Ok((Counted::open(&c, 1), "real".to_string())));
        let e = start_with(open, || Some(Box::new(F)), |_| {}, quick());
        let dir = |pc: &str, device: &str| Dir { pc: pc.into(), device: device.into(), at: vec![(60.0, 0.0)] };
        // 选的是 "gone"，实际打开的是 "real"：只认 "real" 的方向
        let w = Want { device: "gone".into(), dirs: vec![dir("x", "gone"), dir("b", "real")], ..on() };
        e.set(w.clone());
        wait_eye(&e, &Eye::Other { pc: "b".into() });
        assert_eq!(e.view().device, "real");
        // 记录命令之后本机编号马上变了：不录
        e.record("c");
        e.set(Want { me: "b".into(), ..w.clone() });
        wait_until(|| matches!(e.view().eye, Eye::Own { .. }).then_some(()));
        assert_eq!(e.view().rec, None);
        // 方向删掉以后，不再说在看它
        e.set(w);
        wait_eye(&e, &Eye::Other { pc: "b".into() });
        e.set(Want { device: "gone".into(), ..on() });
        wait_eye(&e, &Eye::Away);
    }

    #[test]
    fn changes_take_the_old_answer_away_at_once() {
        // 判断很慢（0.8 秒一次）：方向或设备一变，等不到下一次判断就不能再报旧结论
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        struct F;
        impl Finder for F {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                Some((60.0, 0.0))
            }
        }
        let c = Arc::new(Count::default());
        let views: Arc<Mutex<Vec<View>>> = Arc::default();
        let v2 = views.clone();
        let open: Open = Box::new(move |d, _| Ok((Counted::open(&c, 1), d.to_string())));
        let e = start_with(open, || Some(Box::new(F)), move |v| v2.lock().unwrap().push(v.clone()), Tune { step: ms(300), ..quick() });
        let b = Eye::Other { pc: "b".into() };
        let w = Want { dirs: vec![Dir { pc: "b".into(), device: "".into(), at: vec![(60.0, 0.0)] }], ..on() };
        e.set(w.clone());
        wait_eye(&e, &b);
        // 记录命令之后设备马上变了：不录
        e.record("b");
        e.set(Want { device: "two".into(), ..w.clone() });
        wait_until(|| (e.view().device == "two").then_some(()));
        std::thread::sleep(ms(400));
        assert_eq!(e.view().rec, None);
        e.set(w);
        wait_eye(&e, &b);
        let from = views.lock().unwrap().len();
        e.set(on());
        std::thread::sleep(ms(700));
        // 正在发的那一条除外
        assert!(!views.lock().unwrap()[from + 1..].iter().any(|v| v.eye == b));
    }

    #[test]
    fn another_camera_starts_over_after_a_failure() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        static LOADS: AtomicUsize = AtomicUsize::new(0);
        LOADS.store(0, Ordering::SeqCst);
        let c = Arc::new(Count::default());
        let open: Open = Box::new(move |d, _| Ok((Counted::open(&c, 1), d.to_string())));
        // 第一次加载失败
        let e = start_with(open, || (LOADS.fetch_add(1, Ordering::SeqCst) > 0).then(|| Box::new(NoFace) as Box<dyn Finder>), |_| {}, quick());
        e.set(on());
        wait_eye(&e, &Eye::Off(Why::Missing));
        e.set(Want { device: "two".into(), ..on() });
        wait_eye(&e, &Eye::Nobody);
    }

    #[test]
    fn both_threads_give_way_to_the_keyboard() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_LOWEST};
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        fn low() -> bool {
            // SAFETY: 只读当前线程自己的优先级
            unsafe { GetThreadPriority(GetCurrentThread()) == THREAD_PRIORITY_LOWEST }
        }
        LOW.store(true, Ordering::SeqCst);
        let seen: Arc<Mutex<Vec<bool>>> = Arc::default();
        let (a, b) = (seen.clone(), seen.clone());
        let e = start_with(Box::new(move |_, _| {
            a.lock().unwrap().push(low());
            Err(Why::Busy)
        }), no_face_finder, move |_| b.lock().unwrap().push(low()), quick());
        e.set(on());
        wait_eye(&e, &Eye::Off(Why::Busy));
        LOW.store(false, Ordering::SeqCst);
        assert!(seen.lock().unwrap().iter().all(|l| *l));
    }

    #[test]
    fn the_camera_is_released_before_it_is_reported_lost() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        struct Dying(Arc<Count>, usize);
        impl Camera for Dying {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                self.1 += 1;
                std::thread::sleep(ms(1));
                if self.1 > 200 { Err(Why::Busy) } else { Ok(Some(Image { w: 1, h: 1, rgb: vec![0; 3] })) }
            }
        }
        impl Drop for Dying {
            fn drop(&mut self) {
                std::thread::sleep(ms(200));
                self.0.now.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let c = Arc::new(Count::default());
        let (c1, c2) = (c.clone(), c.clone());
        let open: Open = Box::new(move |d, _| {
            c1.now.fetch_add(1, Ordering::SeqCst);
            Ok((Box::new(Dying(c1.clone(), 0)), d.to_string()))
        });
        let left = Arc::new(Mutex::new(None));
        let l = left.clone();
        let e = start_with(open, no_face_finder, move |v| {
            if v.eye == Eye::Off(Why::Busy) {
                l.lock().unwrap().get_or_insert(c2.now.load(Ordering::SeqCst));
            }
        }, Tune { retry: ms(60_000), ..quick() });
        e.set(on());
        assert_eq!(wait_until(|| *left.lock().unwrap()), 0);
    }
}
