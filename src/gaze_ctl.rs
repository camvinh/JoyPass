//! 看屏幕切换的控制线程和接线。
//!
//! 窗口收进托盘时界面代码不运行，所以要不要开摄像头、延时关闭、记录的声音和保存，
//! 都由一个控制线程做，不在界面里。界面和托盘只调用 `Ctl` 的方法，读 `model()`。

use crate::gaze_view::{GazeAct, GazeModel, How, Note, Row};
use joypass::config::Config;
use joypass::gaze::eye::{needed, Eyes, Finder, Open, View, Want};
use joypass::gaze::judge::{self, Fail, Rec};
use joypass::gaze::link::{Desk, Peer, Post};
use joypass::gaze::master::{Hands, Master};
use joypass::gaze::{fix_secs, Current, Dir, Eye, Gaze, Report, Request, Why};
use joypass::host::Snapshot;
use joypass::win;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread;
use std::time::Duration;

/// 页面画过的租约：超过 2 秒没画就当关闭
const PAGE_MS: u64 = 2000;
/// 被控断线后摄像头再保持这么久
const HOLD_MS: u64 = 5000;
/// `Eyes::record` 后这么久还没进入记录，就当断了
const REC_WAIT_MS: u64 = 2000;
/// 没查到摄像头列表时，过这么久再查
const LIST_AGAIN_MS: u64 = 5000;
/// `Ctl::drop` 最多等控制线程这么久
const DROP_WAIT: Duration = Duration::from_secs(3);
/// 强调色初始值（浅色主题的），界面上色后由 App 更新
const ACCENT0: u32 = 0x224CE0;
/// 提示音的音高和长短
const BEEP_HZ: u32 = 880;
const BEEP_MS: u32 = 120;
const BEEP_GAP: u64 = 80;

/// 看的线程的把手。真实实现是 `Eyes`；测试里用手动的假货。
trait EyesLike: Send {
    fn set(&self, w: Want);
    fn record(&self, pc: &str);
    fn cancel(&self);
}

impl EyesLike for Eyes {
    fn set(&self, w: Want) {
        Eyes::set(self, w);
    }
    fn record(&self, pc: &str) {
        Eyes::record(self, pc);
    }
    fn cancel(&self) {
        Eyes::cancel(self);
    }
}

/// 造看的线程。参数是 `on_change`。
type MakeEyes = Box<dyn FnOnce(Box<dyn Fn(&View) + Send>) -> Box<dyn EyesLike> + Send>;

/// 外部动作，测试里全部换成假的。
pub struct Io {
    pub open: Open,                                  // 真实：win::camera::open
    pub finder: fn() -> Option<Box<dyn Finder>>,      // 真实：Tracker
    pub list: Arc<dyn Fn() -> Option<Vec<(String, String)>> + Send + Sync>, // 真实：win::camera::list；None = 没查到，留着旧的
    /// 响几声；真实：新线程里 Beep(880, 120)，两声之间隔 80 毫秒
    pub beep: Arc<dyn Fn(u32) + Send + Sync>,
    pub idle: fn() -> u32,                            // 真实：win::idle::system_idle
    pub save: Arc<dyn Fn(&mut Config) + Send + Sync>, // 真实：Config::save
    pub repaint: Arc<dyn Fn() + Send + Sync>,         // 真实：ctx.request_repaint()
    pub flash: Arc<dyn Fn([u8; 3]) + Send + Sync>,    // 真实：win::cue::flash
    /// 写 LICENSES.txt 并用记事本打开；测试里不得真的打开
    pub licenses: Arc<dyn Fn() + Send + Sync>,
    /// 毫秒时钟；测试里可控
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// 测试用：替换真的 Eyes
    #[cfg(test)]
    eyes: Option<MakeEyes>,
}

/// 只放可以跨线程共享的部分；`open`、`finder`、`eyes` 只被控制线程拿一次。
struct Ext {
    list: Arc<dyn Fn() -> Option<Vec<(String, String)>> + Send + Sync>,
    beep: Arc<dyn Fn(u32) + Send + Sync>,
    idle: fn() -> u32,
    save: Arc<dyn Fn(&mut Config) + Send + Sync>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    flash: Arc<dyn Fn([u8; 3]) + Send + Sync>,
    licenses: Arc<dyn Fn() + Send + Sync>,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl Io {
    fn split(self) -> (Ext, MakeEyes) {
        #[cfg(test)]
        let test = self.eyes;
        #[cfg(not(test))]
        let test: Option<MakeEyes> = None;
        let make: MakeEyes = match test {
            Some(f) => f,
            None => {
                let (open, finder) = (self.open, self.finder);
                Box::new(move |cb| Box::new(Eyes::start(open, finder, cb)) as Box<dyn EyesLike>)
            }
        };
        let ext = Ext {
            list: self.list,
            beep: self.beep,
            idle: self.idle,
            save: self.save,
            repaint: self.repaint,
            flash: self.flash,
            licenses: self.licenses,
            now: self.now,
        };
        (ext, make)
    }
}

/// 正式软件用的 `Io`。
pub fn real_io(ctx: &eframe::egui::Context) -> Io {
    let c = ctx.clone();
    Io {
        open: Box::new(win::camera::open),
        finder: || joypass::gaze::track::Tracker::load().map(|t| Box::new(t) as Box<dyn Finder>),
        list: Arc::new(win::camera::list),
        beep: Arc::new(|n| {
            // 不要卡当前线程：两声之间有间隔
            let made = thread::Builder::new().name("gaze-beep".into()).spawn(move || {
                for i in 0..n {
                    if i > 0 {
                        thread::sleep(Duration::from_millis(BEEP_GAP));
                    }
                    unsafe { windows_sys::Win32::System::Diagnostics::Debug::Beep(BEEP_HZ, BEEP_MS) };
                }
            });
            if let Err(e) = made {
                log::warn!("看屏幕：建不了响声线程：{e}");
            }
        }),
        idle: win::idle::system_idle,
        save: Arc::new(|c| c.save()),
        repaint: Arc::new(move || c.request_repaint()),
        flash: Arc::new(win::cue::flash),
        licenses: Arc::new(show_licenses),
        now: Arc::new(|| {
            static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
            EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
        }),
        #[cfg(test)]
        eyes: None,
    }
}

/// 把内嵌的许可证写到配置文件夹，用记事本打开。
fn show_licenses() {
    if let Some(p) = joypass::config::put_text("LICENSES.txt", include_str!("../assets/gaze/LICENSES.txt")) {
        joypass::win::notepad(&p);
    }
}

// ---------- 纯函数 ----------

/// 摄像头没开、放开了、或只是不需要，各自的原因。
fn off_why(camera: bool, released: bool) -> Why {
    if !camera {
        Why::Disabled
    } else if released {
        Why::Released
    } else {
        Why::Idle
    }
}

/// 页面租约：最近 2 秒画过就算开着。
fn page_alive(last_drawn: u64, now: u64) -> bool {
    now.saturating_sub(last_drawn) <= PAGE_MS
}

/// 这台在当前摄像头下已有几个方向。
fn points(dirs: &[Dir], pc: &str, device: &str) -> usize {
    dirs.iter().filter(|d| d.pc == pc && d.device == device).map(|d| d.at.len()).sum()
}

/// `layout` 是布局里的电脑（编号, 名字）；`dirs` 已经过滤过；
/// `own_cam`：本机摄像头开着且没有放开；`eye_of`：每台电脑最近的结论（主控才有）。
/// 第一行是本机；其余按布局次序，跳过本机。
fn rows(
    layout: &[(String, String)],
    me: &str,
    me_name: &str,
    dirs: &[Dir],
    device: &str,
    own_cam: bool,
    eye_of: &dyn Fn(&str) -> Option<Eye>,
) -> Vec<Row> {
    let make = |id: &str, name: &str, cam: bool| Row {
        id: id.to_string(),
        name: name.to_string(),
        how: if cam {
            How::Camera
        } else if points(dirs, id, device) > 0 {
            How::Recorded
        } else {
            How::Missing
        },
        recorded: points(dirs, id, device) > 0,
        full: points(dirs, id, device) > 6,
    };
    let mut v = Vec::with_capacity(layout.len() + 1);
    v.push(make(me, me_name, own_cam));
    for (id, name) in layout {
        if id == me {
            continue;
        }
        v.push(make(id, name, eye_of(id).is_some_and(|e| has_cam(&e))));
    }
    v
}

/// 那台自己的摄像头能用吗。`Idle` 是开着开关、现在不需要（总开关关着）；`Busy` 是暂时被占用：
/// 都算有，不能叫用户再给它录方向。
fn has_cam(e: &Eye) -> bool {
    !matches!(e, Eye::Off(Why::Missing | Why::Disabled | Why::Denied | Why::Slow | Why::Released))
}

/// 换了摄像头：布局里的电脑有别的摄像头的方向，但当前摄像头一个都没有，且当前摄像头编号已知。
fn moved(dirs: &[Dir], ids: &[String], device: &str) -> bool {
    if device.is_empty() {
        return false;
    }
    let have_cur = dirs.iter().any(|d| d.device == device);
    let have_other = ids.iter().any(|pc| dirs.iter().any(|d| d.pc == *pc && d.device != device));
    have_other && !have_cur
}

// ---------- 共享状态 ----------

/// 当前角色。`Master`、`Desk` 在 HostLook 手里，这里只留 Weak；
/// `Post` 由 Ctl 和 Client 都拿着。
enum Actor {
    Idle,
    Host { master: Weak<Master>, desk: Weak<Desk> },
    Client(Arc<dyn PostLike>),
}

/// 主控最近一次快照里和看屏幕有关的部分。
#[derive(Default)]
struct HostSnap {
    /// 布局里的 (编号, 名字)，含本机
    layout: Vec<(String, String)>,
    /// 布局的完整特征，变了就算布局变了
    sig: String,
    /// 在线电脑的编号
    online: HashSet<String>,
    paused: bool,
}

/// 正在记录或等它开始。
struct RecMeta {
    id: String,
    /// 开始时的电脑名：换角色后就查不到了
    name: String,
    add: bool,
    keep: Vec<String>,
    /// 开始时的角色序号和布局特征
    role_gen: u64,
    layout_sig: String,
    /// 进入现在这一步的时刻（毫秒）
    at: u64,
    step: Step,
}

/// 一次记录走到哪一步。先等上一次的结果从 `View.rec` 里消失，再开始，
/// 这样之后看到的都是这一次的。
#[derive(Clone, Copy, PartialEq)]
enum Step {
    /// 等 `View.rec` 清空
    Clear,
    /// 已经叫看的线程开始
    Asked,
    Running,
}

struct State {
    actor: Actor,
    /// 每次换角色加一
    role_gen: u64,
    /// Eyes 最新报的内容；None = 还没报过
    view: Option<View>,
    released: bool,
    /// 最近一次画页面的时刻（毫秒）；None = 页面关着
    drawn: Option<u64>,
    /// 被控 cached 的结果
    peer: Peer,
    host_on: bool,
    /// 断线时用的最后一份 (编号, 名字)
    client_pcs: Vec<(String, String)>,
    host: HostSnap,
    /// cfg.gaze 的副本，model() 不用碰 cfg 锁
    gaze: Gaze,
    /// 正在记录。开始下一次时换人
    rec_meta: Option<RecMeta>,
    /// 要控制线程执行的眼睛动作：取消在录的、开始新的
    pending_cancel: bool,
    /// 给界面看的记录状态和提示
    rec_show: Option<(String, Rec)>,
    stopped: Option<String>,
    note: Option<Note>,
    /// 记录失败时用的摄像头：“清除方向”清的是它的，不是后来换的
    rec_dev: String,
    /// 见 `Want::again`
    again: u32,
    /// 已经响过“保持不动”的一声，还欠两声
    holding: bool,
    /// 最近一次（选的, 实际打开的）摄像头。选的是空时，没打开也要知道用的是哪个
    actual: (String, String),
    /// 摄像头列表
    devices: Vec<(String, String)>,
    listing: bool,
    /// 查成功过。没查到不能说成“没有摄像头”
    listed: bool,
    /// 页面开着时，到这一刻再查一次
    list_at: Option<u64>,
    /// 被控的 wanted 上次是真，现在因为断线要保持到这一刻
    hold_until: Option<u64>,
    eff_wanted: bool,
    /// 当前给看的线程的 Want
    want: Option<Want>,
    /// 让控制线程醒来看一眼
    wake: bool,
    stop: bool,
    done: bool,
}

pub(crate) struct Inner {
    cfg: Arc<Mutex<Config>>,
    me_id: String,
    me_name: String,
    accent: AtomicU32,
    io: Ext,
    /// 给 Master、Desk 发设置时拿着：算好再发，两个线程的先后不能颠倒
    sending: Mutex<()>,
    st: Mutex<State>,
    cv: Condvar,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self, s: &mut State) {
        s.wake = true;
        self.cv.notify_all();
    }

    /// 编号换名字：布局里、本机，找不到用编号本身。
    fn name_of(&self, pcs: &[(String, String)], id: &str) -> String {
        if id == self.me_id {
            return self.me_name.clone();
        }
        pcs.iter().find(|p| p.0 == id).map(|p| p.1.clone()).unwrap_or_else(|| id.to_string())
    }
}

/// 主控一侧。drop 时先停 Master。
pub struct HostLook {
    master: Arc<Master>,
    desk: Arc<Desk>,
    inner: Arc<Inner>,
    /// 建好时的角色序号
    gen: u64,
}

impl Drop for HostLook {
    /// 主控停了或没启动成（端口被占用）：不再需要摄像头，也不再裁决。
    fn drop(&mut self) {
        self.master.set(false, 2.0);
        let mut s = self.inner.lock();
        if s.role_gen == self.gen {
            let old = s.leave();
            self.inner.wake(&mut s);
            drop(s);
            drop(old);
        }
    }
}

impl State {
    /// 用的是哪个摄像头。要的就是现在选的这个时，看实际打开的：选的可能已经拔掉，换成了别的。
    /// 刚选了新的、还没打开时算新的；都没有就是第一个（和 `camera::open` 一样）。
    fn device(&self) -> String {
        let chosen = &self.gaze.device;
        if self.actual.0 == *chosen && !self.actual.1.is_empty() {
            return self.actual.1.clone();
        }
        if self.devices.iter().any(|d| d.0 == *chosen) {
            return chosen.clone();
        }
        self.devices.first().map_or_else(|| chosen.clone(), |d| d.0.clone())
    }

    /// 现在没有角色。返回旧的，放锁以后再放掉它。
    #[must_use]
    fn leave(&mut self) -> Actor {
        let old = std::mem::replace(&mut self.actor, Actor::Idle);
        self.role_gen += 1;
        self.peer = Peer::Offline;
        self.host_on = false;
        self.host = HostSnap::default();
        self.client_pcs.clear();
        // 上一个角色的 5 秒保持不带到下一个
        self.eff_wanted = false;
        self.hold_until = None;
        old
    }
}

impl HostLook {
    pub fn desk(&self) -> Arc<Desk> {
        self.desk.clone()
    }

    fn snapshot(&self, s: &Snapshot) {
        {
            let mut st = self.inner.lock();
            st.host.layout = s.layout.machines.iter().map(|m| (m.id.clone(), m.name.clone())).collect();
            st.host.sig = format!("{:?}", s.layout);
            st.host.online = s.links.keys().cloned().collect();
            st.host.paused = s.paused;
            st.wake = true;
        }
        apply_host(&self.inner);
        self.inner.cv.notify_all();
    }
}

/// Host 的 on_change：先更新看屏幕的布局和暂停（会马上关掉 Master），再通知钩子。
pub fn pass(look: &Weak<HostLook>, s: Snapshot, hook: impl FnOnce(Snapshot)) {
    if let Some(l) = look.upgrade() {
        l.snapshot(&s);
    }
    hook(s);
}

/// 用记下的布局和 paused，给 Master 和 Desk 发同一份设置。不是主控时什么也不做。
fn apply_host(inner: &Inner) {
    let _g = inner.sending.lock().unwrap_or_else(|e| e.into_inner());
    let (m, d, on, secs, pcs) = {
        let st = inner.lock();
        let Actor::Host { master, desk } = &st.actor else { return };
        let (Some(m), Some(d)) = (master.upgrade(), desk.upgrade()) else { return };
        (m, d, st.gaze.switch && !st.host.paused, st.gaze.secs, st.host.layout.clone())
    };
    m.set(on, secs);
    d.setup(on, pcs);
}

/// 控制线程的把手。`App` 只建一个，运行期间一直在。
pub struct Ctl {
    inner: Arc<Inner>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Ctl {
    pub fn start(cfg: Arc<Mutex<Config>>, me_name: String, io: Io) -> Ctl {
        let (ext, make) = io.split();
        let me_id = cfg.lock().unwrap().id.clone();
        let gaze = cfg.lock().unwrap().gaze.clone();
        let inner = Arc::new(Inner {
            cfg,
            me_id,
            me_name,
            accent: AtomicU32::new(ACCENT0),
            io: ext,
            sending: Mutex::new(()),
            st: Mutex::new(State {
                actor: Actor::Idle,
                role_gen: 0,
                view: None,
                released: false,
                drawn: None,
                peer: Peer::Offline,
                host_on: false,
                client_pcs: Vec::new(),
                host: HostSnap::default(),
                gaze,
                rec_meta: None,
                pending_cancel: false,
                rec_show: None,
                stopped: None,
                note: None,
                rec_dev: String::new(),
                again: 0,
                holding: false,
                actual: Default::default(),
                devices: Vec::new(),
                listing: false,
                listed: false,
                list_at: None,
                hold_until: None,
                eff_wanted: false,
                want: None,
                wake: false,
                stop: false,
                done: false,
            }),
            cv: Condvar::new(),
        });
        let i = Arc::clone(&inner);
        let thread = thread::Builder::new().name("gaze-ctl".into()).spawn(move || ctl_thread(i, make)).ok();
        if thread.is_none() {
            // 建不了线程：功能停掉，但 `drop` 不能等一个不会来的信号
            log::error!("看屏幕：建不了控制线程，已停用");
            failed(&inner);
            inner.lock().done = true;
        }
        Ctl { inner, thread }
    }

    /// 界面的强调色，闪边框用。
    pub fn set_accent(&self, rgb: u32) {
        self.inner.accent.store(rgb, SeqCst);
    }

    /// 换角色时调用。旧的 Post/Desk 随之放掉。
    pub fn idle(&self) {
        let mut s = self.inner.lock();
        let old = s.leave();
        self.inner.wake(&mut s);
        drop(s);
        drop(old);
    }

    /// 被控一侧。建好并记住；交给 `ClientCfg.look`。
    pub fn client(&self) -> Arc<Post> {
        let post = Post::new(on_post(&self.inner), on_cue(&self.inner));
        self.set_client(post.clone());
        post
    }

    fn set_client(&self, post: Arc<dyn PostLike>) {
        let peer = post.peer();
        let mut s = self.inner.lock();
        let old = s.leave();
        s.actor = Actor::Client(post);
        s.peer = peer;
        self.inner.wake(&mut s);
        drop(s);
        drop(old);
    }

    /// 主控一侧。建好 Desk、Master。
    pub fn host(&self, hands: HostHands) -> HostLook {
        // Desk 先建，里面用 OnceLock 等 Master 建好
        let slot = Arc::new(OnceLock::new());
        let s2 = slot.clone();
        let desk = Desk::new(move |id, r| {
            if let Some(m) = s2.get().and_then(|w: &Weak<Master>| w.upgrade()) {
                m.report(id, r);
            }
        });
        let weak_inner = Arc::downgrade(&self.inner);
        let desk_w = Arc::downgrade(&desk);
        let hands = Hands {
            current: hands.current,
            idle: hands.idle,
            mouse: hands.mouse,
            online: {
                let w = weak_inner.clone();
                Box::new(move |id| {
                    let Some(i) = w.upgrade() else { return false };
                    let s = i.lock();
                    id == i.me_id || s.host.online.contains(id)
                })
            },
            ask: hands.ask,
            give_up: hands.give_up,
            cue: {
                let w = weak_inner;
                Box::new(move |id| {
                    let Some(i) = w.upgrade() else { return };
                    let (me, desk, rgb) = {
                        let s = i.lock();
                        (i.me_id.clone(), match &s.actor { Actor::Host { desk, .. } => desk.clone(), _ => return }, i.accent.load(SeqCst))
                    };
                    if id == me {
                        (i.io.flash)(rgb_bytes(rgb));
                    } else if let Some(d) = desk.upgrade() {
                        d.cue(id);
                    }
                })
            },
        };
        let master = Arc::new(Master::start(&self.inner.me_id, hands));
        let _ = slot.set(Arc::downgrade(&master));
        let gen = {
            let mut s = self.inner.lock();
            let old = s.leave();
            s.actor = Actor::Host { master: Arc::downgrade(&master), desk: desk_w };
            s.peer = Peer::Ready;
            s.host_on = s.gaze.switch;
            self.inner.wake(&mut s);
            let gen = s.role_gen;
            drop(s);
            drop(old);
            gen
        };
        let look = HostLook { master, desk, inner: Arc::clone(&self.inner), gen };
        apply_host(&self.inner);
        look
    }

    /// 页面每次画的时候调用（租约）。
    pub fn drawn(&self) {
        let now = (self.inner.io.now)();
        let mut s = self.inner.lock();
        if s.drawn.is_none() || !page_alive(s.drawn.unwrap_or(0), now) {
            self.inner.wake(&mut s);
        }
        s.drawn = Some(now);
    }

    /// 页面关了：马上结束租约，清掉 rec 和 stopped；正在记录就取消。
    pub fn closed(&self) {
        let mut s = self.inner.lock();
        s.drawn = None;
        let holding = s.holding;
        user_cancel(&mut s);
        self.inner.wake(&mut s);
        drop(s);
        if holding {
            // 页面可能是因为主控断了自己关的，用户正看着别的屏幕等声音
            (self.inner.io.beep)(2);
        }
    }

    /// 托盘菜单的回调拿这个；弱引用，掉了就是出错也不影响
    pub(crate) fn inner_weak(&self) -> Weak<Inner> {
        Arc::downgrade(&self.inner)
    }

    pub fn released(&self) -> bool {
        self.inner.lock().released
    }

    pub fn camera_on(&self) -> bool {
        self.inner.lock().gaze.camera
    }

    /// 只读共享状态，不等任何东西。
    pub fn model(&self) -> GazeModel {
        self.inner.model()
    }

    /// 界面和托盘的操作；马上返回。
    pub fn act(&self, a: GazeAct) {
        let inner = &self.inner;
        match a {
            GazeAct::Switch(on) => {
                self.set_gaze(|g| g.switch = on);
                apply_host(inner);
            }
            GazeAct::Secs(v) => {
                self.set_gaze(|g| g.secs = fix_secs(v));
                apply_host(inner);
            }
            GazeAct::Camera(on) => {
                if !on {
                    inner.user_cancel();
                }
                self.set_gaze(|g| g.camera = on);
            }
            GazeAct::Device(d) => {
                {
                    let mut s = inner.lock();
                    // 设置里本来就是它，只是拔掉后换成了别的：要叫看的线程重新打开
                    if s.gaze.device == d && s.device() != d {
                        s.again = s.again.wrapping_add(1);
                    }
                }
                self.set_gaze(|g| g.device = d)
            }
            GazeAct::Record { id, add } => inner.start_recording(id, add),
            GazeAct::Cancel => inner.user_cancel(),
            GazeAct::Clear(id) => {
                let device = {
                    let mut s = inner.lock();
                    user_cancel(&mut s);
                    let name = inner.name_of(&Inner::pcs(&s), &id);
                    s.note.get_or_insert(Note::Cleared(name));
                    s.rec_dev.clone()
                };
                self.set_gaze(|g| g.dirs.retain(|d| d.pc != id || d.device != device));
            }
            GazeAct::Hold(b) => {
                let mut s = inner.lock();
                if b {
                    user_cancel(&mut s);
                }
                s.released = b;
                inner.wake(&mut s);
            }
            GazeAct::Licenses => (inner.io.licenses)(),
        }
    }

    /// 改 `cfg.gaze` 并存盘，副本同步到共享状态，再让控制线程马上生效。
    fn set_gaze(&self, f: impl FnOnce(&mut Gaze)) {
        let mut cfg = self.inner.cfg.lock().unwrap();
        f(&mut cfg.gaze);
        (self.inner.io.save)(&mut cfg);
        // 副本在 cfg 锁里更新，和控制线程存方向时的先后才不会颠倒
        let mut s = self.inner.lock();
        s.gaze = cfg.gaze.clone();
        if matches!(s.actor, Actor::Host { .. }) {
            s.host_on = s.gaze.switch;
        }
        self.inner.wake(&mut s);
    }
}

impl Drop for Ctl {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Ctl {
    /// 通知控制线程退出，不等。退出时先叫它放摄像头，再去停别的。
    pub fn stop_soon(&self) {
        let mut s = self.inner.lock();
        s.stop = true;
        self.inner.wake(&mut s);
    }

    /// 通知控制线程退出并最多等 3 秒，让摄像头在程序退出前放掉。可以重复调用。
    pub fn stop(&mut self) {
        let Some(t) = self.thread.take() else { return };
        self.stop_soon();
        let end = std::time::Instant::now() + DROP_WAIT;
        let mut s = self.inner.lock();
        while !s.done {
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            let r = self.inner.cv.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner());
            s = r.0;
        }
        let done = s.done;
        drop(s);
        // 没等到就不管它：join 会一直等下去
        if done {
            let _ = t.join();
        }
    }
}

/// `Hands` 里来自钩子部分。cue 和 online 由 `Ctl::host` 接。
pub struct HostHands {
    pub current: Box<dyn Fn() -> Current + Send>,
    pub idle: Box<dyn Fn() -> Duration + Send>,
    /// 主控的鼠标多久没动了
    pub mouse: Box<dyn Fn() -> Duration + Send>,
    pub ask: Box<dyn Fn(Request) + Send>,
    pub give_up: Box<dyn Fn() + Send>,
}

/// 0xRRGGBB → [r, g, b]
fn rgb_bytes(v: u32) -> [u8; 3] {
    [(v >> 16) as u8, (v >> 8) as u8, v as u8]
}

/// 主控那边有变化：叫醒控制线程去读。
fn on_post(i: &Arc<Inner>) -> impl Fn() + Send + Sync + 'static {
    let w = Arc::downgrade(i);
    move || {
        if let Some(i) = w.upgrade() {
            i.wake(&mut i.lock());
        }
    }
}

/// 主控说键鼠切到这台了：亮一下边框。
fn on_cue(i: &Arc<Inner>) -> impl Fn() + Send + Sync + 'static {
    let w = Arc::downgrade(i);
    move || {
        if let Some(i) = w.upgrade() {
            (i.io.flash)(rgb_bytes(i.accent.load(SeqCst)));
        }
    }
}

/// 用户主动结束一次记录：取消、关摄像头、放开、离开页面、新一次记录。
/// 不发 `stopped`。
fn user_cancel(s: &mut State) {
    s.rec_meta = None;
    s.rec_show = None;
    s.stopped = None;
    s.note = s.note.take().filter(|n| *n == Note::Dead);
    s.holding = false;
    s.pending_cancel = true;
}

impl Inner {
    pub(crate) fn toggle(self: &Arc<Self>) {
        let mut s = self.lock();
        s.released = !s.released;
        if s.released {
            user_cancel(&mut s);
        }
        self.wake(&mut s);
    }

    fn user_cancel(self: &Arc<Self>) {
        let mut s = self.lock();
        user_cancel(&mut s);
        self.wake(&mut s);
    }

    /// 开始记录：清掉 rec、stopped，记下 add、当时的角色和 keep，交给控制线程。
    fn start_recording(self: &Arc<Self>, id: String, add: bool) {
        let mut s = self.lock();
        if s.rec_meta.as_ref().is_some_and(|m| m.id == id && m.add == add && m.step != Step::Running) {
            return; // 连点两下：第一下还没开始，不用重来
        }
        let (gen, sig, keep) = (s.role_gen, layout_sig(&s), layout_ids(self, &s));
        user_cancel(&mut s);
        let name = self.name_of(&Self::pcs(&s), &id);
        s.rec_meta = Some(RecMeta { id, name, add, keep, role_gen: gen, layout_sig: sig, at: (self.io.now)(), step: Step::Clear });
        self.wake(&mut s);
    }

    /// 当前布局里的 (编号, 名字)：主控来自快照，被控来自最后一次 Setup。
    fn pcs(s: &State) -> Vec<(String, String)> {
        match &s.actor {
            Actor::Host { .. } => s.host.layout.clone(),
            Actor::Client(_) => s.client_pcs.clone(),
            Actor::Idle => Vec::new(),
        }
    }

    fn model(&self) -> GazeModel {
        let (master, pcs) = {
            let s = self.lock();
            let m = match &s.actor {
                Actor::Host { master, .. } => master.upgrade(),
                _ => None,
            };
            (m, Self::pcs(&s))
        };
        // 直接问 Master，别的电脑的状态才是新的；不和自己的锁叠着拿
        let eyes: Vec<(String, Option<Eye>)> = match &master {
            Some(m) => pcs.iter().map(|(id, _)| (id.clone(), m.eye(id))).collect(),
            None => Vec::new(),
        };
        let eye_of = |id: &str| eyes.iter().find(|e| e.0 == id).and_then(|e| e.1.clone());
        let s = self.lock();
        let device = s.device();
        let used = judge::in_use(&s.gaze.dirs, &self.me_id, &ids(&pcs));
        // 刚打开开关、看的线程还没报新的时，先算有
        let bad = |e: &Eye| matches!(e, Eye::Off(Why::Missing | Why::Denied | Why::Slow));
        let own_cam = s.gaze.camera && !s.released && !s.view.as_ref().is_some_and(|v| bad(&v.eye));
        let looking = match s.view.as_ref().map(|v| &v.eye) {
            Some(Eye::Other { pc }) => self.name_of(&pcs, pc),
            _ => String::new(),
        };
        let near = match &s.rec_show {
            Some((_, Rec::Failed(Fail::Near(id)))) => Some(id.clone()),
            _ => None,
        };
        let rec = s.rec_show.as_ref().map(|(n, r)| {
            let r = match r {
                Rec::Failed(Fail::Near(id)) => Rec::Failed(Fail::Near(self.name_of(&pcs, id))),
                other => other.clone(),
            };
            (n.clone(), r)
        });
        GazeModel {
            switch: s.gaze.switch,
            secs: s.gaze.secs,
            camera: s.gaze.camera,
            released: s.released,
            devices: s.devices.clone(),
            listing: s.listing || !s.listed,
            eye: s.view.as_ref().map(|v| v.eye.clone()).unwrap_or(Eye::Off(Why::Idle)),
            looking,
            rec,
            near,
            stopped: s.stopped.clone(),
            note: s.note.clone(),
            rows: rows(&pcs, &self.me_id, &self.me_name, &used, &device, own_cam, &eye_of),
            peer: s.peer,
            host_on: s.host_on,
            moved: moved(&used, &ids(&pcs), &device),
            device,
        }
    }
}

/// 布局里的编号。
fn ids(pcs: &[(String, String)]) -> Vec<String> {
    pcs.iter().map(|p| p.0.clone()).collect()
}

/// 布局特征，变了就算布局变了。
fn layout_sig(s: &State) -> String {
    match &s.actor {
        Actor::Host { .. } => s.host.sig.clone(),
        Actor::Client(_) => format!("{:?}", s.client_pcs),
        Actor::Idle => String::new(),
    }
}

/// 布局编号 + 本机（布局里没有就补上）。`judge::store` 的 keep 漏掉本机会删掉本机的方向。
fn layout_ids(inner: &Inner, s: &State) -> Vec<String> {
    let pcs = Inner::pcs(s);
    let mut v = ids(&pcs);
    if !v.contains(&inner.me_id) {
        v.push(inner.me_id.clone());
    }
    v
}

// ---------- 控制线程 ----------

/// 控制线程没了：界面上不能还留着最后一次的“在看…”。
fn failed(inner: &Inner) {
    let mut s = inner.lock();
    s.view = Some(View { eye: Eye::Off(Why::Missing), device: String::new(), asked: String::new(), rec: None });
    user_cancel(&mut s);
    s.note = Some(Note::Dead);
    // 不会再查了，不能一直说“正在查找”
    (s.listing, s.listed) = (false, true);
    drop(s);
    (inner.io.repaint)();
}

fn ctl_thread(inner: Arc<Inner>, make: MakeEyes) {
    // 出错也要置 done：不能让 Ctl::drop 等一个不会来的信号，也不能影响键鼠
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ctl_loop(&inner, make))).is_err() {
        log::error!("看屏幕：控制线程出错，已停用");
        failed(&inner);
    }
    let mut s = inner.lock();
    s.done = true;
    inner.cv.notify_all();
}

fn ctl_loop(inner: &Arc<Inner>, make: MakeEyes) {
    // on_change 只由看的线程调用；这里只能拿 Weak，两边不能互相拿着对方的 Arc
    let w = Arc::downgrade(inner);
    let on_change = move |v: &View| {
        let Some(i) = w.upgrade() else { return };
        // 把结论交给当前角色（调用时不拿锁）
        let (master, post) = {
            let s = i.lock();
            if s.stop {
                return;
            }
            match &s.actor {
                Actor::Host { master, .. } => (Some(master.clone()), None),
                Actor::Client(p) => (None, Some(p.clone())),
                Actor::Idle => (None, None),
            }
        };
        let r = Report { eye: v.eye.clone(), idle: (i.io.idle)() };
        // 没有摄像头、没开功能也一样要报，否则裁决不会切到这台
        if let Some(m) = master.and_then(|w| w.upgrade()) {
            m.report(&i.me_id, Some(r));
        } else if let Some(p) = post {
            p.set(r);
        }
        // 把 View 存进共享状态；只有变了才叫醒控制线程
        let mut s = i.lock();
        if s.view.as_ref() != Some(v) {
            let moved = s.view.as_ref().is_none_or(|x| (&x.asked, &x.device) != (&v.asked, &v.device));
            s.view = Some(v.clone());
            if !v.device.is_empty() {
                s.actual = (v.asked.clone(), v.device.clone());
            }
            // 打开的不在列表里，或者选的没打开、换成了别的，或者没了：列表旧了，重查
            let known = |id: &str| s.devices.iter().any(|d| d.0 == id);
            let old = match v.device.as_str() {
                "" => v.eye == Eye::Off(Why::Missing) && !s.devices.is_empty(),
                d => !known(d) || d != v.asked && known(&v.asked),
            };
            // 只在换的那一刻查：结论每帧都变，不能跟着查
            if s.listed && old && moved {
                s.list_at = Some(0);
            }
            s.wake = true;
            i.cv.notify_all();
        }
    };
    // 控制线程造 Eyes、放 Eyes，永远不在界面线程上做
    let eyes = make(Box::new(on_change));
    let mut page_was = false;
    loop {
        // ---- 锁外读当前角色的东西 ----
        let (post, gen) = {
            let mut s = inner.lock();
            if s.stop {
                break;
            }
            // 要在读之前清：读完以后再来的通知不能丢
            s.wake = false;
            (if let Actor::Client(p) = &s.actor { Some(p.clone()) } else { None }, s.role_gen)
        };
        let (setup, peer) = post.as_ref().map(|p| (p.setup(), p.peer())).unwrap_or(((false, Vec::new()), Peer::Offline));
        let mut s = inner.lock();
        if s.stop {
            break;
        }
        if s.role_gen != gen {
            continue; // 刚读的是上一个角色的，重新读
        }
        let shown = (s.peer, s.host_on);
        s.peer = if matches!(s.actor, Actor::Host { .. }) { Peer::Ready } else { peer };
        s.host_on = match &s.actor {
            Actor::Host { .. } => s.gaze.switch,
            Actor::Client(_) => setup.0,
            Actor::Idle => false,
        };
        // 页面没开时界面不会自己重画，“正在等主控回应”要在这里换掉
        let repaint = shown != (s.peer, s.host_on);
        if !setup.1.is_empty() {
            s.client_pcs = setup.1.clone();
        }
        let now = (inner.io.now)();
        // ---- wanted：被控断线保持 5 秒 ----
        let mut wanted = match &s.actor {
            Actor::Host { .. } => s.gaze.switch && !s.host.paused,
            Actor::Client(_) => setup.0,
            Actor::Idle => false,
        };
        if let Actor::Client(_) = &s.actor {
            // 设置总含主控；空的是断着时读的，刚好又连上了
            if peer == Peer::Ready && !setup.1.is_empty() {
                s.hold_until = None;
            } else if let Some(t) = s.hold_until {
                if now >= t {
                    // 保持到期：这一轮不许再进保持
                    s.hold_until = None;
                } else {
                    wanted = true;
                }
            } else if s.eff_wanted && !wanted {
                // 从真变假是因为连接断了：再保持 5 秒，闪断不反复开关摄像头
                s.hold_until = Some(now + HOLD_MS);
                wanted = true;
            }
        } else {
            s.hold_until = None;
        }
        s.eff_wanted = wanted;
        // ---- 页面租约 ----
        let mut beep = None;
        let page = s.drawn.is_some_and(|d| page_alive(d, now));
        if s.drawn.is_some() && !page {
            // 窗口收起来了，`closed` 不会来：和关页面一样处理
            s.drawn = None;
            beep = s.holding.then_some(2);
            user_cancel(&mut s);
        }
        let mut start_list = false;
        if !page {
            s.list_at = None;
        }
        if page && !s.listing && (!page_was || s.list_at.is_some_and(|t| now >= t)) {
            s.listing = true;
            s.list_at = None;
            start_list = true;
        }
        page_was = page;
        // ---- 记录 ----
        let mut do_store = None;
        let mut do_record = None;
        // 环境让它停下：换角色、布局变了、被控断线
        let env_stop = s.rec_meta.as_ref().is_some_and(|m| {
            m.role_gen != s.role_gen
                || m.layout_sig != layout_sig(&s)
                || matches!(&s.actor, Actor::Client(_) if peer != Peer::Ready)
        });
        let (rec, device) = s.view.as_ref().map(|v| (v.rec.clone(), v.device.clone())).unwrap_or_default();
        if let Some(mut m) = s.rec_meta.take() {
            let name = m.name.clone();
            // Clear 时看到的是上一次的，不认
            let rec = rec.filter(|(pc, _)| m.step == Step::Clear || *pc == m.id).map(|(_, r)| r);
            let late = now.saturating_sub(m.at) >= REC_WAIT_MS;
            let mut keep = false;
            match (m.step, rec) {
                _ if env_stop => {
                    s.pending_cancel = true;
                    s.stopped = Some(name);
                }
                (Step::Clear, None) => {
                    do_record = Some(m.id.clone());
                    (m.step, m.at) = (Step::Asked, now);
                    keep = true;
                }
                // 没有画面时 `Eyes::record` 不起作用，等不到就当断了
                (Step::Clear, Some(_)) | (Step::Asked, None) if !late => keep = true,
                (Step::Clear, Some(_)) | (Step::Running | Step::Asked, None) => {
                    s.pending_cancel = true;
                    s.stopped = Some(name);
                }
                (_, Some(Rec::Done(at))) => {
                    s.rec_show = Some((name, Rec::Done(at.clone())));
                    do_store = Some((m.id.clone(), m.add, std::mem::take(&mut m.keep), device, at));
                }
                (_, Some(r @ Rec::Failed(_))) => {
                    s.rec_show = Some((name, r));
                    s.rec_dev = device;
                }
                (_, Some(r)) => {
                    if r == Rec::Hold && !s.holding {
                        s.holding = true;
                        beep = Some(1);
                    } else if r != Rec::Hold && s.holding {
                        s.holding = false;
                        beep = Some(2);
                    }
                    s.rec_show = Some((name, r));
                    m.step = Step::Running;
                    keep = true;
                }
            }
            if keep {
                s.rec_meta = Some(m);
            } else {
                if s.stopped.is_some() {
                    s.rec_show = None;
                }
                if s.holding {
                    // 用户正看着别的屏幕等声音，断了也要叫回来
                    s.holding = false;
                    beep = Some(2);
                }
            }
        }
        let do_cancel = std::mem::take(&mut s.pending_cancel);
        // ---- Want ----
        let want = Want {
            again: s.again,
            on: needed(s.gaze.camera, s.released, wanted, page),
            off_why: Some(off_why(s.gaze.camera, s.released)),
            device: s.gaze.device.clone(),
            me: inner.me_id.clone(),
            dirs: judge::in_use(&s.gaze.dirs, &inner.me_id, &layout_ids(inner, &s)),
        };
        let mut do_set = None;
        if s.want.as_ref() != Some(&want) {
            s.want = Some(want);
            do_set = s.want.clone();
        }
        // ---- 睡到下一件事 ----
        let deadlines = [
            // 到点时还算开着，再过 1 毫秒才算关
            s.drawn.map(|d| d + PAGE_MS + 1),
            s.hold_until,
            s.list_at.filter(|_| !s.listing),
            s.rec_meta.as_ref().filter(|m| m.step != Step::Running).map(|m| m.at + REC_WAIT_MS),
        ];
        let deadline = deadlines.into_iter().flatten().min();
        let wait = deadline.map(|t| Duration::from_millis(t.saturating_sub(now)));
        drop(s);
        // ---- 锁外执行 ----
        if repaint {
            (inner.io.repaint)();
        }
        if start_list {
            let i = Arc::clone(&inner);
            if let Err(e) = thread::Builder::new().name("gaze-list".into()).spawn(move || {
                let devs = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (i.io.list)())).ok().flatten();
                let mut s = i.lock();
                s.listing = false;
                match devs {
                    Some(d) => {
                        s.devices = d;
                        s.listed = true;
                    }
                    // 没查到：过一会儿再查
                    None => s.list_at = Some((i.io.now)() + LIST_AGAIN_MS),
                }
                i.wake(&mut s);
                drop(s);
                (i.io.repaint)();
            }) {
                log::error!("看屏幕：建不了列表线程：{e}");
                let mut s = inner.lock();
                s.listing = false;
                s.list_at = Some((inner.io.now)() + LIST_AGAIN_MS);
            }
        }
        if do_cancel {
            eyes.cancel();
        }
        // 先给设置：`record` 会记下当时的摄像头
        if let Some(w) = do_set {
            eyes.set(w);
        }
        if let Some(id) = do_record {
            eyes.record(&id);
        }
        if let Some(n) = beep {
            (inner.io.beep)(n);
        }
        if let Some((id, add, keep, device, at)) = do_store {
            let mut cfg = inner.cfg.lock().unwrap();
            judge::store(&mut cfg.gaze.dirs, &id, &device, add, at, &keep);
            (inner.io.save)(&mut cfg);
            let mut s = inner.lock();
            s.gaze = cfg.gaze.clone();
            s.wake = true;
        }
        // ---- 睡 ----
        let idle = |s: &mut State| !s.wake && !s.stop;
        let s = inner.lock();
        match wait {
            Some(t) => drop(inner.cv.wait_timeout_while(s, t, idle)),
            None => drop(inner.cv.wait_while(s, idle)),
        }
    }
    // 退出：在控制线程上放掉 Eyes，最多等它 2.5 秒，摄像头随之放掉
    drop(eyes);
}

// ---------- PostLike：被控一侧，测试里换成手动的 ----------

/// `Post` 的读侧，测试里用假货。
trait PostLike: Send + Sync {
    fn set(&self, r: Report);
    fn setup(&self) -> (bool, Vec<(String, String)>);
    fn peer(&self) -> Peer;
}

impl PostLike for Post {
    fn set(&self, r: Report) {
        Post::set(self, r);
    }
    fn setup(&self) -> (bool, Vec<(String, String)>) {
        Post::setup(self)
    }
    fn peer(&self) -> Peer {
        Post::peer(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use joypass::gaze::judge::Rec;
    use joypass::layout::Layout;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::mpsc::channel;
    use std::time::Instant;

    /// 轮询等条件，最长 8 秒。
    fn until(what: &str, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(8), "超时：{what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    // ---------- 手动的看的线程 ----------
    struct FakeInner {
        sets: Mutex<Vec<Want>>,
        records: Mutex<Vec<String>>,
        /// 收到的命令，按次序
        log: Mutex<Vec<String>>,
        cancels: AtomicUsize,
        view: Mutex<View>,
        cb: Mutex<Option<Box<dyn Fn(&View) + Send>>>,
        drops: AtomicUsize,
        /// 放掉时卡住
        stuck: std::sync::atomic::AtomicBool,
    }
    impl Default for FakeInner {
        fn default() -> Self {
            FakeInner {
                sets: Mutex::new(Vec::new()),
                records: Mutex::new(Vec::new()),
                log: Mutex::new(Vec::new()),
                cancels: AtomicUsize::new(0),
                view: Mutex::new(View { eye: Eye::Off(Why::Idle), device: String::new(), asked: String::new(), rec: None }),
                cb: Mutex::new(None),
                drops: AtomicUsize::new(0),
                stuck: Default::default(),
            }
        }
    }

    /// 和真的一样，命令不当场做：另一个线程过一会儿按次序做。
    struct FakeEyes(Arc<FakeInner>, std::sync::mpsc::Sender<Option<String>>);
    impl FakeEyes {
        fn new(f: Arc<FakeInner>) -> FakeEyes {
            let (tx, rx) = channel::<Option<String>>();
            let w = Arc::downgrade(&f);
            thread::spawn(move || {
                for c in rx {
                    thread::sleep(Duration::from_millis(20));
                    let Some(f) = w.upgrade() else { return };
                    match c {
                        Some(pc) => f.records.lock().unwrap().push(pc),
                        None => {
                            let mut v = f.view.lock().unwrap().clone();
                            if v.rec.take().is_some() {
                                f.feed(v);
                            }
                        }
                    }
                }
            });
            FakeEyes(f, tx)
        }
    }
    impl EyesLike for FakeEyes {
        fn set(&self, w: Want) {
            self.0.log.lock().unwrap().push(format!("set {}", w.device));
            self.0.sets.lock().unwrap().push(w);
        }
        fn record(&self, pc: &str) {
            self.0.log.lock().unwrap().push(format!("record {pc}"));
            let _ = self.1.send(Some(pc.to_string()));
        }
        fn cancel(&self) {
            self.0.log.lock().unwrap().push("cancel".into());
            self.0.cancels.fetch_add(1, SeqCst);
            let _ = self.1.send(None);
        }
    }
    impl Drop for FakeEyes {
        fn drop(&mut self) {
            if self.0.stuck.load(SeqCst) {
                thread::sleep(Duration::from_secs(9));
            }
            self.0.drops.fetch_add(1, SeqCst);
        }
    }

    impl FakeInner {
        /// 喂一条 on_change，和控制线程的交互同真的一样
        fn feed(&self, v: View) {
            *self.view.lock().unwrap() = v.clone();
            let cb = self.cb.lock().unwrap();
            if let Some(f) = cb.as_ref() {
                f(&v);
            }
        }
        fn sets(&self) -> Vec<Want> {
            self.sets.lock().unwrap().clone()
        }
        fn cancels(&self) -> usize {
            self.cancels.load(SeqCst)
        }
    }

    // ---------- 手动的 Post ----------
    struct FakePost {
        setup: Mutex<(bool, Vec<(String, String)>)>,
        peer: Mutex<Peer>,
        sent: Mutex<Vec<Report>>,
        on_change: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
        on_cue: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    }
    impl Default for FakePost {
        fn default() -> Self {
            FakePost {
                setup: Mutex::new((false, Vec::new())),
                peer: Mutex::new(Peer::Offline),
                sent: Mutex::new(Vec::new()),
                on_change: Mutex::new(None),
                on_cue: Mutex::new(None),
            }
        }
    }
    impl PostLike for FakePost {
        fn set(&self, r: Report) {
            self.sent.lock().unwrap().push(r);
        }
        fn setup(&self) -> (bool, Vec<(String, String)>) {
            self.setup.lock().unwrap().clone()
        }
        fn peer(&self) -> Peer {
            *self.peer.lock().unwrap()
        }
    }
    impl FakePost {
        fn put(&self, on: bool, pcs: Vec<(String, String)>, peer: Peer) {
            *self.setup.lock().unwrap() = (on, pcs);
            *self.peer.lock().unwrap() = peer;
            if let Some(f) = self.on_change.lock().unwrap().as_ref() {
                f();
            }
        }
        fn cue(&self) {
            if let Some(f) = self.on_cue.lock().unwrap().as_ref() {
                f();
            }
        }
        fn sent(&self) -> Vec<Report> {
            self.sent.lock().unwrap().clone()
        }
    }

    #[derive(Default)]
    struct Sink {
        beeps: Vec<u32>,
        repaints: usize,
        flashes: Vec<[u8; 3]>,
        give_ups: usize,
        current_calls: usize,
        license_runs: usize,
        /// 问了几次时间：控制线程每转一圈问一次
        ticks: usize,
    }

    fn v(eye: Eye, rec: Option<(String, Rec)>) -> View {
        View { eye, device: "cam".into(), asked: String::new(), rec }
    }

    impl Ctl {
        /// 测试用：正在查摄像头。
        fn listing(&self) -> bool {
            self.inner.lock().listing
        }
        /// 测试用：被控断线的保持到期时刻。
        fn hold_until(&self) -> Option<u64> {
            self.inner.lock().hold_until
        }
        /// 测试用：叫醒控制线程跑一轮。
        fn kick(&self) {
            let mut s = self.inner.lock();
            self.inner.wake(&mut s);
        }
        /// 测试用：被控角色换成手动的 Post。
        fn fake_client(&self, post: Arc<FakePost>) {
            *post.on_change.lock().unwrap() = Some(Box::new(on_post(&self.inner)));
            *post.on_cue.lock().unwrap() = Some(Box::new(on_cue(&self.inner)));
            self.set_client(post);
        }
    }

    impl HostLook {
        #[cfg(test)]
        fn master(&self) -> Arc<Master> {
            self.master.clone()
        }
    }

    struct Rig {
        ctl: Ctl,
        eyes: Arc<FakeInner>,
        cfg: Arc<Mutex<Config>>,
        sink: Arc<Mutex<Sink>>,
        now: Arc<AtomicU64>,
        /// 打开后，时间自己往前走
        ticking: Arc<Mutex<Option<Instant>>>,
        list: Arc<Mutex<Vec<Vec<(String, String)>>>>,
        list_calls: Arc<AtomicUsize>,
        saves: Arc<Mutex<Vec<Gaze>>>,
    }

    impl Rig {
        fn with(mut cfg: Config, gaze: impl FnOnce(&mut Gaze)) -> Rig {
            gaze(&mut cfg.gaze);
            if !cfg.id.starts_with("pc-") {
                cfg.id = "me".into();
            }
            let cfg = Arc::new(Mutex::new(cfg));
            let eyes = Arc::new(FakeInner::default());
            let sink = Arc::new(Mutex::new(Sink::default()));
            let now = Arc::new(AtomicU64::new(0));
            let ticking = Arc::new(Mutex::new(None::<Instant>));
            let list = Arc::new(Mutex::new(Vec::new()));
            let list_calls = Arc::new(AtomicUsize::new(0));
            let saves = Arc::new(Mutex::new(Vec::new()));
            let io = {
                let (eyes, sink, now, list, saves, ticking) =
                    (eyes.clone(), sink.clone(), now.clone(), list.clone(), saves.clone(), ticking.clone());
                Io {
                    open: Box::new(|_, _| unreachable!("测试不得开摄像头")),
                    finder: || unreachable!("测试不得加载模型"),
                    list: {
                        let (list, n) = (list.clone(), list_calls.clone());
                        Arc::new(move || {
                            n.fetch_add(1, SeqCst);
                            list.lock().unwrap().pop()
                        })
                    },
                    beep: Arc::new({
                        let s = sink.clone();
                        move |n| s.lock().unwrap().beeps.push(n)
                    }),
                    idle: || 7700,
                    save: Arc::new(move |c| saves.lock().unwrap().push(c.gaze.clone())),
                    repaint: Arc::new({
                        let s = sink.clone();
                        move || s.lock().unwrap().repaints += 1
                    }),
                    flash: Arc::new({
                        let s = sink.clone();
                        move |rgb| s.lock().unwrap().flashes.push(rgb)
                    }),
                    licenses: Arc::new({
                        let s = sink.clone();
                        move || s.lock().unwrap().license_runs += 1
                    }),
                    now: Arc::new({
                        let s = sink.clone();
                        move || {
                            s.lock().unwrap().ticks += 1;
                            now.load(SeqCst) + ticking.lock().unwrap().map_or(0, |t| t.elapsed().as_millis() as u64)
                        }
                    }),
                    eyes: Some(Box::new(move |cb| {
                        *eyes.cb.lock().unwrap() = Some(cb);
                        Box::new(FakeEyes::new(eyes))
                    })),
                }
            };
            let ctl = Ctl::start(cfg.clone(), "主机".into(), io);
            until("看的线程还没建", || eyes.cb.lock().unwrap().is_some());
            Rig { ctl, eyes, cfg, sink, now, ticking, list, list_calls, saves }
        }

        fn last_set(&self) -> Option<Want> {
            self.eyes.sets().last().cloned()
        }
        fn sink<T>(&self, f: impl FnOnce(&Sink) -> T) -> T {
            f(&self.sink.lock().unwrap())
        }
        fn client(&self) -> Arc<FakePost> {
            let p = Arc::new(FakePost::default());
            self.ctl.fake_client(p.clone());
            p
        }
        fn host(&self) -> (HostLook, Arc<Mutex<Sink>>) {
            let seen = Arc::new(Mutex::new(Sink::default()));
            let s = seen.clone();
            let hands = HostHands {
                current: {
                    let s = s.clone();
                    Box::new(move || {
                        s.lock().unwrap().current_calls += 1;
                        Current { pc: None, seq: 0, cause: joypass::gaze::Cause::Manual }
                    })
                },
                idle: Box::new(|| Duration::from_secs(600)),
                mouse: Box::new(|| Duration::from_secs(600)),
                ask: Box::new(|_| {}),
                give_up: Box::new(move || s.lock().unwrap().give_ups += 1),
            };
            (self.ctl.host(hands), seen)
        }
        fn snap(&self, paused: bool, pcs: &[(&str, &str)]) -> Snapshot {
            let mut layout = Layout::default();
            for (id, name) in pcs {
                layout.upsert(id, name, vec![]);
            }
            let mut s = Snapshot { layout, ..Default::default() };
            s.links = pcs
                .iter()
                .filter(|(id, _)| *id != "me")
                .map(|(id, _)| (id.to_string(), channel::<joypass::protocol::ToClient>().0))
                .collect();
            s.paused = paused;
            s
        }
    }

    fn d(pc: &str, device: &str, n: usize) -> Dir {
        Dir { pc: pc.into(), device: device.into(), at: vec![(1.0, 2.0); n] }
    }

    // ---------- Step 1 的纯函数 ----------

    #[test]
    fn rows_for_host() {
        // 布局：me、a、b；方向：me 有 2 个，a 没有，b 有 7 个
        let layout = vec![("me".into(), "主机".into()), ("a".into(), "A".into()), ("b".into(), "B".into())];
        let dirs = vec![d("me", "cam", 2), d("b", "cam", 7), d("a", "old", 1)];
        let eye = |id: &str| match id {
            "a" => Some(Eye::Nobody),
            "b" => Some(Eye::Off(Why::Missing)),
            _ => None,
        };
        // 本机摄像头开着 → 本机 Camera；a 有 Eye 非 Off → Camera；b 是 Off 但本摄像头有 7 个方向 → Recorded
        let r = rows(&layout, "me", "主机", &dirs, "cam", true, &eye);
        assert_eq!(r[0].id, "me", "第一行必须是本机");
        assert_eq!((r[0].how, r[0].recorded, r[0].full), (How::Camera, true, false));
        assert_eq!((r[1].id.as_str(), r[1].how, r[1].recorded), ("a", How::Camera, false), "别的摄像头的方向不算 recorded");
        assert_eq!((r[2].id.as_str(), r[2].how, r[2].recorded, r[2].full), ("b", How::Recorded, true, true), "超过 6 个算满");
        // 本机摄像头没开、没方向 → Missing；eye None 也没有方向 → Missing
        let dirs = vec![d("a", "old", 1)];
        let r = rows(&layout, "me", "主机", &dirs, "cam", false, &|_| None);
        assert_eq!((r[0].how, r[1].how, r[2].how), (How::Missing, How::Missing, How::Missing));
        // 摄像头没开但本摄像头有方向 → Recorded
        let r = rows(&layout, "me", "主机", &vec![d("me", "cam", 1)], "cam", false, &|_| None);
        assert_eq!(r[0].how, How::Recorded);
        // eye 返回 Away 等非 Off 都算 Camera
        let r = rows(&layout, "me", "主机", &vec![d("a", "cam", 1)], "cam", false, &|_| Some(Eye::Away));
        assert_eq!((r[1].how, r[1].recorded), (How::Camera, true));
    }

    #[test]
    fn rows_for_client() {
        // 被控的布局里没有自己；别的电脑只有 Recorded 和 Missing
        let layout = vec![("host".into(), "主控".into()), ("b".into(), "B".into())];
        let dirs = vec![d("host", "cam", 1), d("me", "cam", 1)];
        let r = rows(&layout, "me", "我自己", &dirs, "cam", false, &|_| None);
        assert_eq!((r[0].id.as_str(), r[0].name.as_str(), r[0].how), ("me", "我自己", How::Recorded));
        assert_eq!((r[1].how, r[2].how), (How::Recorded, How::Missing));
        // 本机摄像头开着 → 自己 Camera；被控不传 eye_of，别的永远只按记录算
        let r = rows(&layout, "me", "我自己", &dirs, "cam", true, &|_| None);
        assert_eq!((r[0].how, r[1].how, r[2].how), (How::Camera, How::Recorded, How::Missing));
    }

    #[test]
    fn page_lease() {
        assert!(page_alive(1000, 3000));
        assert!(page_alive(0, PAGE_MS));
        assert!(!page_alive(0, 2100));
        assert!(page_alive(5000, 5000), "同一时刻画过也算开着");
    }

    #[test]
    fn off_why_table() {
        assert_eq!(off_why(false, false), Why::Disabled);
        assert_eq!(off_why(false, true), Why::Disabled);
        assert_eq!(off_why(true, true), Why::Released);
        assert_eq!(off_why(true, false), Why::Idle);
    }

    #[test]
    fn moved_camera_means_record_again() {
        let dirs = vec![d("a", "old", 1), d("me", "old", 1)];
        let ids = vec!["a".to_string()];
        assert!(moved(&dirs, &ids, "cam"), "有别的摄像头的方向，当前没有，且当前编号已知");
        assert!(!moved(&dirs, &ids, ""), "当前摄像头编号还不知道");
        assert!(!moved(&vec![d("a", "cam", 1)], &ids, "cam"), "当前摄像头有方向");
        assert!(!moved(&vec![d("x", "old", 1)], &ids, "cam"), "别的摄像头方向不在布局里");
    }

    // ---------- 接线的行为 ----------

    #[test]
    fn client_reports_off_without_camera() {
        let r = Rig::with(Config::default(), |_| {});
        let post = r.client();
        r.eyes.feed(v(Eye::Off(Why::Idle), None));
        until("没有报告到 Post", || !post.sent().is_empty());
        let s = post.sent();
        assert_eq!(s[0].eye, Eye::Off(Why::Idle));
        assert_eq!(s[0].idle, 7700, "idle 用 system_idle");
        // 每次 on_change（包括没变的心跳）都报
        r.eyes.feed(v(Eye::Off(Why::Idle), None));
        until("心跳没有再报", || post.sent().len() >= 2);
        // 没摄像头的电脑也照样报，裁决才可能切到它
        r.eyes.feed(v(Eye::Off(Why::Missing), None));
        until("Missing 没报", || post.sent().last().map(|r| r.eye.clone()) == Some(Eye::Off(Why::Missing)));
    }

    #[test]
    fn host_reports_to_master() {
        let r = Rig::with(Config::default(), |_| {});
        let (look, _seen) = r.host();
        let m = look.master();
        r.eyes.feed(v(Eye::Nobody, None));
        until("主控自己没进 Master", || m.eye("me").is_some());
        assert_eq!(m.eye("me"), Some(Eye::Nobody));
    }

    #[test]
    fn page_lease_opens_and_closes_camera() {
        let r = Rig::with(Config::default(), |g| g.camera = true);
        r.ctl.drawn();
        until("页面开着没有要摄像头", || r.last_set().is_some_and(|w| w.on));
        // 2 秒内没有再画：页面算关闭，摄像头放掉（窗口藏在托盘里也一样）
        r.now.fetch_add(2100, SeqCst);
        r.ctl.kick();
        until("过了租约还没关", || r.last_set().is_some_and(|w| !w.on));
        assert_eq!(r.last_set().unwrap().off_why, Some(Why::Idle));
    }

    #[test]
    fn released_and_disabled_have_their_why() {
        let r = Rig::with(Config::default(), |g| g.camera = true);
        Inner::toggle(&r.ctl.inner);
        until("放开没有生效", || r.last_set().is_some_and(|w| !w.on && w.off_why == Some(Why::Released)));
        Inner::toggle(&r.ctl.inner);
        r.ctl.act(GazeAct::Camera(false));
        until("关掉没有生效", || r.last_set().is_some_and(|w| !w.on && w.off_why == Some(Why::Disabled)));
    }

    #[test]
    fn client_wanted_follows_setup_and_holds_on_disconnect() {
        let r = Rig::with(Config::default(), |g| g.camera = true);
        let post = r.client();
        post.put(true, vec![("host".into(), "主控".into()), ("me".into(), "我".into())], Peer::Ready);
        until("主控开着还没有要摄像头", || r.last_set().is_some_and(|w| w.on));
        // 主控关了：连接还在，马上变假
        post.put(false, vec![("host".into(), "主控".into()), ("me".into(), "我".into())], Peer::Ready);
        until("主控关了没马上关", || r.last_set().is_some_and(|w| !w.on));
        // 又开，然后断线：保持 5 秒，电脑表也留着
        post.put(true, vec![("host".into(), "主控".into()), ("me".into(), "我".into())], Peer::Ready);
        until("重开没生效", || r.last_set().is_some_and(|w| w.on));
        r.now.fetch_add(1000, SeqCst);
        post.put(false, Vec::new(), Peer::Offline);
        // 等控制线程把断线消化掉：记下断线时刻才算（peer 变 Offline 可能早点）。
        // now 是假时钟，断线时一定记在 1000，保持到 6000 整
        until("断线没被消化", || r.ctl.hold_until().is_some());
        assert_eq!(r.ctl.hold_until(), Some(6000), "保持的时间不对");
        // 进到 5 秒内：还保持着
        r.now.fetch_add(4400, SeqCst);
        r.ctl.kick();
        thread::sleep(Duration::from_millis(150));
        r.ctl.kick();
        assert!(r.last_set().is_some_and(|w| w.on), "断线 5 秒内摄像头不关");
        assert_eq!(r.ctl.model().rows.len(), 2, "保持期间还要认得那些电脑");
        // 正好连回来，但设置是断着时读的：不能提前放掉
        post.put(false, Vec::new(), Peer::Ready);
        thread::sleep(Duration::from_millis(100));
        assert!(r.last_set().is_some_and(|w| w.on), "刚连回来就关了");
        post.put(false, Vec::new(), Peer::Offline);
        // 过了 5 秒：放掉
        r.now.fetch_add(1500, SeqCst);
        r.ctl.kick();
        until("保持过了还不关", || r.last_set().is_some_and(|w| !w.on));
    }

    #[test]
    fn dirs_come_from_client_setup() {
        let r = Rig::with(Config::default(), |g| {
            g.camera = true;
            g.dirs = vec![d("host", "cam", 1), d("me", "cam", 1), d("x", "cam", 1)];
        });
        let post = r.client();
        post.put(true, vec![("host".into(), "主控".into())], Peer::Ready);
        until("没有按布局过滤方向", || {
            r.last_set().is_some_and(|w| w.dirs.len() == 2 && w.dirs.iter().all(|d| d.pc != "x"))
        });
    }

    #[test]
    fn snapshot_turns_master_off_before_the_hook() {
        let r = Rig::with(Config::default(), |g| {
            g.camera = true;
            g.switch = true;
        });
        let (look, seen) = r.host();
        look.snapshot(&r.snap(false, &[("me", "主机")]));
        until("开着 Master 不问", || r.last_set().is_some_and(|w| w.on));
        // 等裁决线程真的跑起来，否则 set(false) 时它还没开，不会 give_up
        until("裁决线程还没开始问", || seen.lock().unwrap().current_calls >= 1);
        // 轮到钩子时，暂停必须已经给了 Master 和 Desk
        let look = Arc::new(look);
        let mut told = false;
        pass(&Arc::downgrade(&look), r.snap(true, &[("me", "主机")]), |s| {
            until("轮到钩子时 Master 还开着", || seen.lock().unwrap().give_ups >= 1);
            told = s.paused;
        });
        assert!(told, "先通知了钩子");
        until("暂停没让 Master 放弃", || seen.lock().unwrap().give_ups >= 1);
        until("暂停了摄像头还开着", || r.last_set().is_some_and(|w| !w.on));
    }

    #[test]
    fn switch_off_stops_at_once() {
        let r = Rig::with(Config::default(), |g| {
            g.camera = true;
            g.switch = true;
        });
        let (look, _seen) = r.host();
        look.snapshot(&r.snap(false, &[("me", "主机")]));
        until("没开", || r.last_set().is_some_and(|w| w.on));
        r.ctl.act(GazeAct::Switch(false));
        until("总开关关了没马上关", || r.last_set().is_some_and(|w| !w.on));
        assert!(!r.ctl.model().host_on, "关掉后 host_on 要跟着变");
        r.ctl.act(GazeAct::Switch(true));
        until("总开关开了没马上开", || r.last_set().is_some_and(|w| w.on));
        assert!(r.ctl.model().host_on);
    }

    /// 喂一条 rec 状态并等它被界面看见。
    fn rec_seen(r: &Rig, rec: Rec) {
        r.eyes.feed(v(Eye::Away, Some(("a".into(), rec.clone()))));
        until(&format!("没看到 {rec:?}"), || r.ctl.model().rec.as_ref().map(|(_, x)| x) == Some(&rec));
    }

    /// 开一个准备好录制的 Rig（被控连着、摄像头开着）。
    fn rec_rig() -> (Rig, Arc<FakePost>) {
        let r = Rig::with(Config::default(), |g| g.camera = true);
        let post = r.client();
        post.put(true, vec![("host".into(), "主控".into()), ("a".into(), "那台".into())], Peer::Ready);
        until("还没要摄像头", || r.last_set().is_some_and(|w| w.on));
        (r, post)
    }

    #[test]
    fn record_done_stores_once_and_beeps_1_2_1_2() {
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("record 没有交给看的线程", || r.eyes.records.lock().unwrap().len() == 1);
        assert_eq!(r.eyes.log.lock().unwrap().iter().rev().take(2).collect::<Vec<_>>(), ["record a", "cancel"], "先取消旧的，再开始");
        rec_seen(&r, Rec::Wait);
        rec_seen(&r, Rec::Hold);
        rec_seen(&r, Rec::Back);
        rec_seen(&r, Rec::Wait);
        rec_seen(&r, Rec::Hold);
        rec_seen(&r, Rec::Done(vec![(-40.0, -8.0), (-30.0, -6.0)]));
        until("没有存", || !r.saves.lock().unwrap().is_empty());
        assert_eq!(r.sink(|s| s.beeps.clone()), [1, 2, 1, 2], "进 Hold 一声，出 Hold 两声");
        // View 会反复报同一个 Done：只存一次
        r.eyes.feed(v(Eye::Away, Some(("a".into(), Rec::Done(vec![(-40.0, -8.0), (-30.0, -6.0)])))));
        thread::sleep(Duration::from_millis(200));
        r.ctl.kick();
        assert_eq!(r.saves.lock().unwrap().len(), 1, "同一个 Done 只能存一次");
        // 存的正是新方向，本机在 keep 里
        let g = r.cfg.lock().unwrap().gaze.clone();
        let d = g.dirs.iter().find(|d| d.pc == "a").unwrap();
        assert_eq!((d.device.as_str(), d.at.len()), ("cam", 2));
        // 界面显示电脑名，不是编号
        assert_eq!(r.ctl.model().rec.unwrap().0, "那台");
        assert!(r.ctl.model().stopped.is_none());
        // 新方向马上给看的线程，界面也马上算已记录
        until("新方向没给看的线程", || r.last_set().is_some_and(|w| w.dirs.iter().any(|d| d.pc == "a")));
        assert!(r.ctl.model().rows.iter().any(|x| x.id == "a" && x.recorded));
        // 存下的方向存完一次 JSON 往返还在
        let back: Gaze = serde_json::from_str(&serde_json::to_string(&g).unwrap()).unwrap();
        assert_eq!(back.dirs, g.dirs, "重新读配置方向还在");
    }

    #[test]
    fn record_interrupt_cancel_and_camera_off() {
        // 1. 录到一半断了 → stopped 填那台的名字，不保存
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Wait);
        rec_seen(&r, Rec::Hold);
        r.eyes.feed(v(Eye::Off(Why::Missing), None));
        until("没有 stopped", || r.ctl.model().stopped.is_some());
        assert_eq!(r.ctl.model().stopped.as_deref(), Some("那台"));
        assert!(r.ctl.model().rec.is_none() && r.saves.lock().unwrap().is_empty());

        // 2. 用户取消 → 没有 stopped
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        r.ctl.act(GazeAct::Cancel);
        r.eyes.feed(v(Eye::Away, None));
        thread::sleep(Duration::from_millis(100));
        r.ctl.kick();
        assert!(r.ctl.model().stopped.is_none() && r.ctl.model().rec.is_none(), "用户取消不提示中断");
        assert!(r.eyes.cancels() >= 2);

        // 3. 关摄像头 → 先 cancel，再关，不提示中断
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        r.ctl.act(GazeAct::Camera(false));
        r.eyes.feed(v(Eye::Off(Why::Disabled), None));
        until("没取消", || r.eyes.cancels() >= 2);
        thread::sleep(Duration::from_millis(100));
        r.ctl.kick();
        assert!(r.ctl.model().stopped.is_none(), "关摄像头不提示中断");
        assert!(r.cfg.lock().unwrap().gaze.camera == false);

        // 4. 点放开 → 同上
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        Inner::toggle(&r.ctl.inner);
        thread::sleep(Duration::from_millis(100));
        r.ctl.kick();
        assert!(r.ctl.model().stopped.is_none() && r.eyes.cancels() >= 2);
    }

    #[test]
    fn layout_change_aborts_recording() {
        let (r, look) = {
            let r = Rig::with(Config::default(), |g| {
                g.camera = true;
                g.switch = true;
            });
            let (look, _seen) = r.host();
            look.snapshot(&r.snap(false, &[("me", "主机"), ("a", "那台")]));
            until("还没要摄像头", || r.last_set().is_some_and(|w| w.on));
            (r, look)
        };
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        // 布局变了 → cancel，不保存，stopped
        look.snapshot(&r.snap(false, &[("me", "主机"), ("a", "那台"), ("b", "新来的")]));
        until("没有取消", || r.eyes.cancels() >= 2);
        until("没有 stopped", || r.ctl.model().stopped.is_some());
        assert!(r.saves.lock().unwrap().is_empty(), "布局变了不保存");
    }

    #[test]
    fn record_never_starts_counts_as_stopped() {
        let (r, _post) = rec_rig();
        // 没有画面：Eyes 不收 record，2 秒内 rec 还是没有 → stopped
        r.eyes.sets.lock().unwrap().clear();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("record 没交出去", || r.eyes.records.lock().unwrap().len() == 1);
        r.now.fetch_add(2100, SeqCst);
        r.ctl.kick();
        until("没有 stopped", || r.ctl.model().stopped.is_some());
        assert_eq!(r.ctl.model().stopped.as_deref(), Some("那台"));
    }

    #[test]
    fn closing_the_page_stops_and_clears() {
        let (r, _post) = rec_rig();
        r.ctl.drawn();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        r.ctl.closed();
        r.eyes.feed(v(Eye::Away, None));
        until("页面关了没取消", || r.eyes.cancels() >= 2);
        assert!(r.ctl.model().rec.is_none() && r.ctl.model().stopped.is_none());
        // 页面关了、主控也不要了 → 摄像头放掉
        _post.put(false, vec![("host".into(), "主控".into())], Peer::Ready);
        until("没有放掉摄像头", || r.last_set().is_some_and(|w| !w.on));
    }

    #[test]
    fn page_lists_cameras_once() {
        let r = Rig::with(Config::default(), |g| g.camera = true);
        r.list.lock().unwrap().push(vec![("cam".into(), "集成".into())]);
        r.ctl.drawn();
        until("列表没回来", || r.ctl.model().devices.iter().any(|d| d.0 == "cam"));
        assert!(!r.ctl.listing());
        // 关掉再打开会重新查
        r.list.lock().unwrap().push(vec![("cam2".into(), "USB".into())]);
        r.ctl.closed();
        until("关闭没被消化", || r.last_set().is_some_and(|w| !w.on));
        r.now.fetch_add(100, SeqCst);
        r.ctl.drawn();
        until("没有再查", || r.ctl.model().devices.iter().any(|d| d.0 == "cam2"));
    }

    #[test]
    fn a_client_flashes_when_told() {
        let r = Rig::with(Config::default(), |_| {});
        let post = r.client();
        r.ctl.set_accent(0x112233);
        post.cue();
        until("没闪", || !r.sink(|s| s.flashes.clone()).is_empty());
        assert_eq!(r.sink(|s| s.flashes.clone()), [[0x11, 0x22, 0x33]]);
    }

    #[test]
    fn licenses_opens_the_file() {
        let r = Rig::with(Config::default(), |_| {});
        r.ctl.act(GazeAct::Licenses);
        assert_eq!(r.sink(|s| s.license_runs), 1);
    }

    #[test]
    fn model_has_own_row_first_and_names() {
        let r = Rig::with(Config::default(), |g| {
            g.camera = true;
            g.dirs = vec![d("host", "cam", 1)];
        });
        let post = r.client();
        post.put(true, vec![("host".into(), "主控电脑".into())], Peer::Ready);
        until("peer 没就绪", || r.ctl.model().peer == Peer::Ready);
        let m = r.ctl.model();
        assert_eq!((m.rows[0].id.as_str(), m.rows[0].name.as_str()), ("me", "主机"));
        assert_eq!(m.rows[1].name, "主控电脑");
        assert!(m.host_on && m.camera);
        // 在看哪台换成名字
        r.eyes.feed(v(Eye::Other { pc: "host".into() }, None));
        until("looking 没换名字", || r.ctl.model().looking == "主控电脑");
    }

    #[test]
    fn drop_releases_camera_and_late_change_is_safe() {
        let r = Rig::with(Config::default(), |g| g.camera = true);
        let post = r.client();
        r.ctl.drawn();
        until("还没要摄像头", || r.last_set().is_some_and(|w| w.on));
        r.eyes.feed(v(Eye::Nobody, None));
        assert_eq!(post.sent().len(), 1);
        // 控制线程退出后、共享状态还在时，才会晚到
        let _inner = r.ctl.inner.clone();
        let eyes = r.eyes.clone();
        drop(r);
        assert_eq!(eyes.drops.load(SeqCst), 1, "Ctl::drop 后摄像头已经放掉");
        // 晚到一次的 on_change 不能出错，也不再报
        let n = post.sent().len();
        eyes.feed(v(Eye::Nobody, None));
        assert_eq!(post.sent().len(), n, "退出后又报了一次");
    }

    #[test]
    fn secs_are_clamped_to_the_known_range() {
        let r = Rig::with(Config::default(), |g| g.switch = true);
        r.ctl.act(GazeAct::Secs(9.0));
        assert_eq!(r.cfg.lock().unwrap().gaze.secs, 5.0);
        assert_eq!(r.ctl.model().secs, 5.0);
        r.ctl.act(GazeAct::Secs(-1.0));
        assert_eq!(r.cfg.lock().unwrap().gaze.secs, 0.0);
        r.ctl.act(GazeAct::Secs(f32::NAN));
        assert_eq!(r.cfg.lock().unwrap().gaze.secs, 2.0);
    }

    #[test]
    fn leaving_the_page_clears_stopped() {
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        r.eyes.feed(v(Eye::Off(Why::Missing), None));
        until("没有 stopped", || r.ctl.model().stopped.is_some());
        r.ctl.closed();
        assert!(r.ctl.model().stopped.is_none() && r.ctl.model().rec.is_none(), "离开页面要清掉");
        r.eyes.feed(v(Eye::Away, None));
    }

    #[test]
    fn store_keeps_own_directions() {
        // 本机的方向和要存的方向太近：keep 漏掉本机的话，本机的方向会被删掉
        let (r, _post) = rec_rig();
        r.cfg.lock().unwrap().gaze.dirs = vec![Dir { pc: "me".into(), device: "cam".into(), at: vec![(1.0, 2.0)] }];
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        rec_seen(&r, Rec::Done(vec![(1.0, 2.0)]));
        until("没有存", || !r.saves.lock().unwrap().is_empty());
        let g = r.cfg.lock().unwrap().gaze.clone();
        assert!(g.dirs.iter().any(|d| d.pc == "me" && !d.at.is_empty()), "本机的方向不能丢");
        assert!(g.dirs.iter().any(|d| d.pc == "a"));
    }

    #[test]
    fn looking_falls_back_to_the_id() {
        let r = Rig::with(Config::default(), |g| g.camera = true);
        let post = r.client();
        post.put(true, vec![("host".into(), "主控电脑".into())], Peer::Ready);
        until("peer 没就绪", || r.ctl.model().peer == Peer::Ready);
        // 报告里有个布局里没有的编号：用编号本身，不给空名字
        r.eyes.feed(v(Eye::Other { pc: "ghost".into() }, None));
        until("looking 落空", || r.ctl.model().looking == "ghost");
        // Fail::Near 里也要换名字
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        // Fail::Near 里换的是电脑名，所以直接看结果
        r.eyes.feed(v(Eye::Away, Some(("a".into(), Rec::Failed(Fail::Near("host".into()))))));
        until("rec 没显示", || matches!(r.ctl.model().rec, Some((_, Rec::Failed(_)))));
        match r.ctl.model().rec {
            Some((name, Rec::Failed(Fail::Near(n)))) => assert_eq!((name.as_str(), n.as_str()), ("a", "主控电脑")),
            other => panic!("rec 不对：{other:?}"),
        }
    }

    #[test]
    fn disconnect_aborts_recording() {
        let (r, post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        post.put(false, Vec::new(), Peer::Offline);
        until("没有取消", || r.eyes.cancels() >= 2);
        until("没有 stopped", || r.ctl.model().stopped.is_some());
        assert!(r.saves.lock().unwrap().is_empty());
    }

    #[test]
    fn stale_done_does_not_store_a_new_record() {
        // 上一次 Done 还停留在 view.rec 时开始新一次记录：不能把陈旧的终态当这次的
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        rec_seen(&r, Rec::Done(vec![(-40.0, -8.0)]));
        until("没有存", || r.saves.lock().unwrap().len() == 1);
        // 新一次记录：view 还会报一阵旧的 Done，不能立刻又存一份
        r.ctl.act(GazeAct::Record { id: "a".into(), add: true });
        until("新记录没交出去", || r.eyes.records.lock().unwrap().len() == 2);
        thread::sleep(Duration::from_millis(200));
        r.ctl.kick();
        assert_eq!(r.saves.lock().unwrap().len(), 1, "陈旧 Done 又存了一次");
        // 也要继续等新记录的状态
        rec_seen(&r, Rec::Wait);
    }

    #[test]
    fn listing_is_not_restarted_while_in_flight() {
        let r = Rig::with(Config::default(), |g| g.camera = true);
        // 拿住 list 的锁，让第一次查卡住
        let guard = r.list.lock().unwrap();
        r.ctl.drawn();
        until("第一次没查", || r.list_calls.load(SeqCst) >= 1);
        // 关掉再打开：上一次没回来，不许再调
        r.ctl.closed();
        until("关闭没被消化", || r.last_set().is_some_and(|w| !w.on));
        r.ctl.drawn();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(r.list_calls.load(SeqCst), 1, "上一次没返回不应再调 list()");
        drop(guard);
        until("列表没回来", || !r.ctl.listing());
    }

    #[test]
    fn hidden_window_ends_the_page_without_spinning() {
        let r = Rig::with(Config::default(), |g| g.camera = true);
        let post = r.client();
        post.put(false, vec![("a".into(), "那台".into())], Peer::Ready);
        r.ctl.drawn();
        until("还没要摄像头", || r.last_set().is_some_and(|w| w.on));
        until("没查摄像头", || r.list_calls.load(SeqCst) == 1 && !r.ctl.listing());
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        // 窗口收进托盘：不再有人调用 drawn 和 closed
        let cancels = r.eyes.cancels();
        r.now.fetch_add(2100, SeqCst);
        r.ctl.kick();
        until("没有放掉摄像头", || r.last_set().is_some_and(|w| !w.on));
        until("没取消记录", || r.eyes.cancels() > cancels);
        let m = r.ctl.model();
        assert!(m.rec.is_none() && m.stopped.is_none());
        thread::sleep(Duration::from_millis(50));
        let before = r.sink(|s| s.ticks);
        thread::sleep(Duration::from_millis(300));
        assert!(r.sink(|s| s.ticks) - before <= 3, "控制线程在空转");
        // 再打开要重新查摄像头
        r.ctl.drawn();
        until("没有重新查", || r.list_calls.load(SeqCst) == 2);
    }

    #[test]
    fn camera_off_page_does_not_spin_either() {
        let r = Rig::with(Config::default(), |_| {});
        r.ctl.drawn();
        until("没查摄像头", || r.list_calls.load(SeqCst) == 1 && !r.ctl.listing());
        thread::sleep(Duration::from_millis(50));
        let before = r.sink(|s| s.ticks);
        thread::sleep(Duration::from_millis(300));
        assert!(r.sink(|s| s.ticks) - before <= 3, "页面开着时在空转");
        // 有事时马上醒，不等定时到点
        let t = Instant::now();
        r.ctl.act(GazeAct::Camera(true));
        until("没有要摄像头", || r.last_set().is_some_and(|w| w.on));
        assert!(t.elapsed() < Duration::from_millis(1000), "没有马上醒：{:?}", t.elapsed());
        r.ctl.act(GazeAct::Camera(false));
        until("没有放掉摄像头", || r.last_set().is_some_and(|w| !w.on));
        r.now.fetch_add(2100, SeqCst);
        r.ctl.kick();
        thread::sleep(Duration::from_millis(100));
        let before = r.sink(|s| s.ticks);
        thread::sleep(Duration::from_millis(300));
        assert!(r.sink(|s| s.ticks) - before <= 3, "控制线程在空转");
        r.ctl.drawn();
        until("没有重新查", || r.list_calls.load(SeqCst) == 2);
    }

    #[test]
    fn host_that_failed_to_start_does_not_keep_the_camera() {
        let r = Rig::with(Config::default(), |g| (g.camera, g.switch) = (true, true));
        let (look, _) = r.host();
        until("还没要摄像头", || r.last_set().is_some_and(|w| w.on));
        drop(look); // 端口被占用时就是这样
        until("没有放掉摄像头", || r.last_set().is_some_and(|w| !w.on));
        // 旧的晚放掉，不能把新的角色清掉
        let (old, _) = r.host();
        let post = r.client();
        drop(old);
        post.put(true, Vec::new(), Peer::Ready);
        until("新角色被清掉了", || r.last_set().is_some_and(|w| w.on));
    }

    #[test]
    fn the_five_second_hold_is_not_taken_to_the_next_role() {
        let r = Rig::with(Config::default(), |g| (g.camera, g.switch) = (true, true));
        let (look, _) = r.host();
        until("还没要摄像头", || r.last_set().is_some_and(|w| w.on));
        r.ctl.idle();
        let _post = r.client();
        until("没有放掉摄像头", || r.last_set().is_some_and(|w| !w.on));
        assert!(r.ctl.hold_until().is_none());
        drop(look);
    }

    #[test]
    fn recording_again_right_after_a_cancel() {
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        until("没响", || r.sink(|s| s.beeps.clone()) == [1]);
        // 两下连着点，中间不等
        r.ctl.act(GazeAct::Cancel);
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("第二次没开始", || r.eyes.records.lock().unwrap().len() == 2);
        thread::sleep(Duration::from_millis(100));
        r.ctl.kick();
        rec_seen(&r, Rec::Wait);
        assert!(r.ctl.model().stopped.is_none(), "上一次的清空被当成了这一次断掉");
        assert_eq!(r.sink(|s| s.beeps.clone()), [1], "用户取消不再响");
        rec_seen(&r, Rec::Hold);
        until("第二次没响", || r.sink(|s| s.beeps.clone()) == [1, 1]);
        // 断了要叫用户回来
        r.eyes.feed(v(Eye::Off(Why::Missing), None));
        until("断了没响", || r.sink(|s| s.beeps.clone()) == [1, 1, 2]);
    }

    #[test]
    fn rows_follow_the_other_pcs_at_once() {
        let r = Rig::with(Config::default(), |_| {});
        let (look, _) = r.host();
        look.snapshot(&r.snap(false, &[("me", "主机"), ("a", "那台")]));
        assert_eq!(r.ctl.model().rows[1].how, How::Missing);
        look.master().report("a", Some(Report { eye: Eye::Away, idle: 0 }));
        assert_eq!(r.ctl.model().rows[1].how, How::Camera);
    }

    #[test]
    fn stop_can_be_called_twice() {
        let mut r = Rig::with(Config::default(), |_| {});
        r.ctl.stop();
        r.ctl.stop();
        assert_eq!(r.eyes.drops.load(SeqCst), 1);
    }

    #[test]
    fn it_wakes_by_itself_when_time_is_up() {
        // 没有任何人叫醒控制线程，也要按时放掉摄像头、按时放弃记录
        let start = |r: &Rig| *r.ticking.lock().unwrap() = Some(Instant::now());
        let page = Rig::with(Config::default(), |g| g.camera = true);
        start(&page);
        page.ctl.drawn();
        until("页面开着没有要摄像头", || page.last_set().is_some_and(|w| w.on));

        let (hold, post) = rec_rig();
        start(&hold);
        let held = Instant::now();
        post.put(false, Vec::new(), Peer::Offline);

        let (rec, _p) = rec_rig();
        start(&rec);
        rec.ctl.act(GazeAct::Record { id: "a".into(), add: false });

        until("租约到了没放掉", || page.last_set().is_some_and(|w| !w.on));
        until("记录没开始也没说", || rec.ctl.model().stopped.is_some());
        until("5 秒到了没放掉", || hold.last_set().is_some_and(|w| !w.on));
        assert!(held.elapsed() >= Duration::from_millis(4900), "放早了：{:?}", held.elapsed());
    }

    #[test]
    fn looking_at_a_pc_asks_the_hook_and_flashes_the_border() {
        // 裁决、在线、边框全接上：只有钩子是假的，收到请求就当作切过去了
        let r = Rig::with(Config::default(), |g| (g.switch, g.secs) = (true, 1.0));
        let cur = Arc::new(Mutex::new(Current { pc: Some("a".into()), seq: 1, cause: joypass::gaze::Cause::Manual }));
        let asks = Arc::new(Mutex::new(Vec::new()));
        let (c1, c2, a) = (cur.clone(), cur.clone(), asks.clone());
        let look = r.ctl.host(HostHands {
            current: Box::new(move || c1.lock().unwrap().clone()),
            idle: Box::new(|| Duration::from_secs(600)),
            mouse: Box::new(|| Duration::from_secs(600)),
            ask: Box::new(move |q| {
                a.lock().unwrap().push(q.to.clone());
                let mut c = c2.lock().unwrap();
                c.pc = (q.to != "me").then_some(q.to);
                c.seq += 1;
                c.cause = joypass::gaze::Cause::Gaze(q.no);
            }),
            give_up: Box::new(|| {}),
        });
        r.ctl.set_accent(0x0A0B0C);
        look.snapshot(&r.snap(false, &[("me", "主机"), ("a", "那台")]));
        let look_at = |mine: Eye, theirs: Eye, to: &str| {
            until(&format!("没有切到 {to}"), || {
                r.eyes.feed(v(mine.clone(), None));
                look.master().report("a", Some(Report { eye: theirs.clone(), idle: 600_000 }));
                thread::sleep(Duration::from_millis(100));
                asks.lock().unwrap().last().is_some_and(|x| x == to)
            })
        };
        look_at(Eye::Own { off: 0.1 }, Eye::Away, "me");
        until("自己没亮边框", || r.sink(|s| s.flashes.clone()) == [[0x0A, 0x0B, 0x0C]]);
        look_at(Eye::Away, Eye::Own { off: 0.1 }, "a");
        thread::sleep(Duration::from_millis(200));
        assert_eq!(r.sink(|s| s.flashes.len()), 1, "切到别的电脑时，亮的是那台，不是自己");
    }

    /// 整个程序同一时间只开一个摄像头，用真的看的线程的测试要排队。
    static ONE_CAMERA: Mutex<()> = Mutex::new(());

    /// 真的看的线程，假的摄像头：关掉功能也要报，退出时摄像头已经放掉。
    #[test]
    fn with_the_real_eyes() {
        use joypass::gaze::eye::{Camera, Image};
        let _turn = ONE_CAMERA.lock().unwrap_or_else(|e| e.into_inner());
        struct Cam(Arc<AtomicUsize>);
        impl Camera for Cam {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                thread::sleep(Duration::from_millis(20));
                Ok(Some(Image { w: 1, h: 1, rgb: vec![0; 3] }))
            }
        }
        impl Drop for Cam {
            fn drop(&mut self) {
                thread::sleep(Duration::from_millis(50));
                self.0.fetch_sub(1, SeqCst);
            }
        }
        struct NoFace;
        impl Finder for NoFace {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                None
            }
        }
        let open = Arc::new(AtomicUsize::new(0));
        let o = open.clone();
        let io = Io {
            open: Box::new(move |_, _| {
                o.fetch_add(1, SeqCst);
                Ok((Box::new(Cam(o.clone())), "真名".into()))
            }),
            finder: || Some(Box::new(NoFace)),
            list: Arc::new(|| None),
            beep: Arc::new(|_| {}),
            idle: || 5,
            save: Arc::new(|_| {}),
            repaint: Arc::new(|| {}),
            flash: Arc::new(|_| {}),
            licenses: Arc::new(|| {}),
            now: {
                let t = Instant::now();
                Arc::new(move || t.elapsed().as_millis() as u64)
            },
            eyes: None,
        };
        let mut cfg = Config::default();
        cfg.id = "me".into();
        cfg.gaze.dirs = vec![d("me", "真名", 1)];
        let ctl = Ctl::start(Arc::new(Mutex::new(cfg)), "我".into(), io);
        let post = Arc::new(FakePost::default());
        ctl.fake_client(post.clone());
        until("没开功能也要一直报", || post.sent().iter().filter(|r| r.eye == Eye::Off(Why::Disabled)).count() >= 3);
        assert_eq!(open.load(SeqCst), 0);
        ctl.act(GazeAct::Camera(true));
        post.put(true, vec![("host".into(), "主控".into())], Peer::Ready);
        until("没报没看到人", || post.sent().last().is_some_and(|r| r.eye == Eye::Nobody));
        assert_eq!(open.load(SeqCst), 1);
        assert_eq!(ctl.model().device, "真名");
        // 放开以后，还知道用的是哪个摄像头：已录的不能显示成没录
        ctl.act(GazeAct::Hold(true));
        until("没放开", || open.load(SeqCst) == 0);
        until("没报放开", || ctl.model().eye == Eye::Off(Why::Released));
        assert!(ctl.model().rows[0].recorded);
        ctl.act(GazeAct::Hold(false));
        until("没再打开", || open.load(SeqCst) == 1);
        drop(ctl);
        assert_eq!(open.load(SeqCst), 0, "退出后摄像头必须已经放掉");
        let n = post.sent().len();
        assert!(n > 0);
        thread::sleep(Duration::from_millis(700));
        assert_eq!(post.sent().len(), n, "退出后不再报");
    }

    #[test]
    fn a_change_from_the_main_pc_redraws_the_window() {
        let r = Rig::with(Config::default(), |_| {});
        let post = r.client();
        let n = r.sink(|s| s.repaints);
        post.put(false, Vec::new(), Peer::Ready);
        until("连上了没重画", || r.sink(|s| s.repaints) > n);
        let n = r.sink(|s| s.repaints);
        post.put(true, Vec::new(), Peer::Ready);
        until("主控打开了没重画", || r.sink(|s| s.repaints) > n);
    }

    #[test]
    fn a_failed_listing_keeps_the_old_list() {
        let r = Rig::with(Config::default(), |_| {});
        r.list.lock().unwrap().push(vec![("cam".into(), "集成".into())]);
        r.ctl.drawn();
        until("列表没回来", || r.ctl.model().devices.len() == 1);
        r.ctl.closed();
        thread::sleep(Duration::from_millis(100));
        r.ctl.drawn();
        until("没有再查", || r.list_calls.load(SeqCst) == 2 && !r.ctl.listing());
        assert_eq!(r.ctl.model().devices.len(), 1);
    }

    #[test]
    fn another_pc_is_never_stored_under_the_new_name() {
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "host".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        // 晚到的别的电脑的结果
        r.eyes.feed(v(Eye::Away, Some(("a".into(), Rec::Hold))));
        r.eyes.feed(v(Eye::Away, Some(("a".into(), Rec::Done(vec![(1.0, 1.0)])))));
        thread::sleep(Duration::from_millis(150));
        assert!(r.saves.lock().unwrap().is_empty() && r.sink(|s| s.beeps.is_empty()));
        r.eyes.feed(v(Eye::Away, Some(("host".into(), Rec::Wait))));
        until("自己的没认", || r.ctl.model().rec == Some(("主控".into(), Rec::Wait)));
    }

    #[test]
    fn quitting_does_not_wait_for_a_stuck_camera() {
        let r = Rig::with(Config::default(), |_| {});
        r.eyes.stuck.store(true, SeqCst);
        let t = Instant::now();
        drop(r);
        assert!(t.elapsed() < Duration::from_secs(6), "等了 {:?}", t.elapsed());
    }

    #[test]
    fn a_page_that_closes_itself_still_calls_the_user_back() {
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        until("没响", || r.sink(|s| s.beeps.clone()) == [1]);
        r.ctl.closed();
        assert_eq!(r.sink(|s| s.beeps.clone()), [1, 2]);
    }

    #[test]
    fn a_double_click_on_record_is_one_recording() {
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        thread::sleep(Duration::from_millis(150));
        assert_eq!(r.eyes.records.lock().unwrap().len(), 1);
        rec_seen(&r, Rec::Wait);
        assert!(r.ctl.model().stopped.is_none());
    }

    #[test]
    fn an_old_recording_that_never_clears_gives_up() {
        let (r, _post) = rec_rig();
        r.eyes.feed(v(Eye::Away, Some(("host".into(), Rec::Hold))));
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("没取消旧的", || r.eyes.cancels() >= 1);
        // 看的线程卡住了：旧的一直不清
        thread::sleep(Duration::from_millis(60));
        let (r, _post) = rec_rig();
        *r.eyes.view.lock().unwrap() = v(Eye::Away, None);
        r.ctl.inner.lock().view = Some(v(Eye::Away, Some(("host".into(), Rec::Hold))));
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        thread::sleep(Duration::from_millis(100));
        assert!(r.eyes.records.lock().unwrap().is_empty(), "旧的没清就开始了");
        r.now.fetch_add(2100, SeqCst);
        r.ctl.kick();
        until("没有放弃", || r.ctl.model().stopped.as_deref() == Some("那台"));
    }

    #[test]
    fn the_chosen_camera_shows_at_once() {
        let r = Rig::with(Config::default(), |g| {
            g.camera = true;
            g.dirs = vec![d("me", "one", 1)];
        });
        r.client().put(true, vec![("me".into(), "主机".into())], Peer::Ready);
        r.list.lock().unwrap().push(vec![("one".into(), "一".into()), ("two".into(), "二".into())]);
        r.ctl.drawn();
        until("列表没回来", || r.ctl.model().devices.len() == 2);
        // 没选过也没打开过：用的是第一个，已录的要认得
        let m = r.ctl.model();
        assert!(m.device == "one" && m.rows[0].recorded, "{:?}", m.device);
        r.ctl.act(GazeAct::Device("two".into()));
        until("没换摄像头", || r.last_set().is_some_and(|w| w.device == "two"));
        assert_eq!(r.saves.lock().unwrap().last().unwrap().device, "two", "没存盘");
        // 看的线程晚报一次旧的，然后新的打不开
        r.eyes.feed(View { eye: Eye::Own { off: 0.2 }, device: "one".into(), asked: String::new(), rec: None });
        assert_eq!(r.ctl.model().device, "two");
        r.eyes.feed(View { eye: Eye::Off(Why::Busy), device: String::new(), asked: "two".into(), rec: None });
        let m = r.ctl.model();
        assert!(m.device == "two" && !m.rows[0].recorded && m.moved);
    }

    /// 页面开着时拔掉选中的摄像头：换成了另一个，它录过的方向要认得，列表要重查
    #[test]
    fn unplugging_the_chosen_camera_shows_the_other_one() {
        let r = Rig::with(Config::default(), |g| {
            g.camera = true;
            g.device = "two".into();
            g.dirs = vec![d("me", "one", 1)];
        });
        r.client().put(true, vec![("me".into(), "主机".into())], Peer::Ready);
        let all = vec![("one".to_string(), "一".to_string()), ("two".into(), "二".into())];
        *r.list.lock().unwrap() = vec![all[..1].to_vec(), all];
        r.ctl.drawn();
        until("列表没回来", || r.ctl.model().devices.len() == 2);
        let on = |device: &str| View { eye: Eye::Away, device: device.into(), asked: "two".into(), rec: None };
        r.eyes.feed(on("two"));
        let m = r.ctl.model();
        assert!(m.device == "two" && !m.rows[0].recorded);
        r.eyes.feed(on("one"));
        let m = r.ctl.model();
        assert!(m.device == "one" && m.rows[0].recorded && !m.moved, "{}", m.device);
        until("列表没重查", || r.ctl.model().devices.len() == 1);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(r.list_calls.load(SeqCst), 2, "查到了就不再查");
    }

    #[test]
    fn a_failed_listing_is_tried_again() {
        let r = Rig::with(Config::default(), |_| {});
        r.ctl.drawn();
        until("没查", || r.list_calls.load(SeqCst) == 1 && !r.ctl.listing());
        r.list.lock().unwrap().push(vec![("cam".into(), "集成".into())]);
        for (step, calls) in [(1900, 1), (1900, 1), (1100, 1), (200, 2)] {
            r.now.fetch_add(step, SeqCst);
            r.ctl.drawn();
            r.ctl.kick();
            thread::sleep(Duration::from_millis(80));
            assert_eq!(r.list_calls.load(SeqCst), calls);
        }
        until("没查到", || r.ctl.model().devices.len() == 1);
    }

    /// 刚点“重录”，马上改点“再加一块屏”：以后一次为准，不能把旧方向换掉
    #[test]
    fn add_right_after_record_is_not_dropped() {
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        r.ctl.act(GazeAct::Record { id: "a".into(), add: true });
        assert!(r.ctl.inner.lock().rec_meta.as_ref().is_some_and(|m| m.add));
    }

    /// 窗口收起来时用户正等声音：也要响两声叫回来
    #[test]
    fn a_hidden_window_calls_the_user_back() {
        let (r, _post) = rec_rig();
        r.ctl.drawn();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        until("没响", || r.sink(|s| s.beeps.clone()) == [1]);
        r.now.fetch_add(2100, SeqCst);
        r.ctl.kick();
        until("没叫回来", || r.sink(|s| s.beeps.clone()) == [1, 2]);
    }

    #[test]
    fn a_broken_control_thread_says_so() {
        let r = Rig::with(Config::default(), |g| g.camera = true);
        r.client().put(true, vec![("me".into(), "我".into())], Peer::Ready);
        r.eyes.feed(v(Eye::Own { off: 0.1 }, None));
        assert_eq!(r.ctl.model().eye, Eye::Own { off: 0.1 });
        let n = r.sink(|s| s.repaints);
        failed(&r.ctl.inner);
        assert_eq!(r.ctl.model().eye, Eye::Off(Why::Missing));
        assert!(r.sink(|s| s.repaints) > n);
    }

    /// 两块屏对调以后，两台都录不了：清掉挡着的那台，就能录了
    #[test]
    fn clearing_the_direction_in_the_way() {
        let r = Rig::with(Config::default(), |g| {
            g.camera = true;
            g.dirs = vec![d("a", "cam", 1), d("b", "cam", 1), d("b", "old", 1)];
        });
        let pcs = [("me", "我"), ("a", "甲"), ("b", "乙")].map(|p| (p.0.to_string(), p.1.to_string()));
        r.client().put(true, pcs.to_vec(), Peer::Ready);
        r.ctl.drawn();
        r.eyes.feed(v(Eye::Away, None));
        until("布局没到", || r.ctl.model().rows.len() == 3);
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        r.eyes.feed(v(Eye::Away, Some(("a".into(), Rec::Failed(Fail::Near("b".into()))))));
        until("没报太接近", || r.ctl.model().near.as_deref() == Some("b"));
        assert_eq!(r.ctl.model().rec, Some(("甲".into(), Rec::Failed(Fail::Near("乙".into())))));
        // 清之前换了摄像头：清的仍是记录时那个的
        r.ctl.act(GazeAct::Device("old".into()));
        r.ctl.act(GazeAct::Clear("b".into()));
        let m = r.ctl.model();
        assert!(m.rec.is_none() && m.near.is_none());
        assert_eq!(m.note, Some(Note::Cleared("乙".into())), "要说接下来做什么");
        let left = r.saves.lock().unwrap().last().unwrap().dirs.clone();
        assert_eq!(left, [d("a", "cam", 1), d("b", "old", 1)], "只清当前摄像头的");
        until("看的线程没换方向", || r.last_set().is_some_and(|w| w.dirs.iter().all(|d| d.pc != "b" || d.device != "cam")));
    }

    /// 选的拔掉又插回来，设置没变：再选它，要重新打开；结论一直变也不能一直查列表
    #[test]
    fn choosing_the_replugged_camera_opens_it() {
        let r = Rig::with(Config::default(), |g| (g.camera, g.device) = (true, "two".into()));
        let all = vec![("one".to_string(), "一".to_string()), ("two".into(), "二".into())];
        *r.list.lock().unwrap() = vec![all; 50];
        r.client().put(true, vec![("me".into(), "我".into())], Peer::Ready);
        r.ctl.drawn();
        until("没查", || r.list_calls.load(SeqCst) == 1 && !r.ctl.listing());
        for i in 0..40 {
            r.eyes.feed(View { eye: Eye::Own { off: i as f32 / 100.0 }, device: "one".into(), asked: "two".into(), rec: None });
            r.ctl.drawn();
            thread::sleep(Duration::from_millis(5));
        }
        let n = r.list_calls.load(SeqCst);
        assert!(n <= 2, "查了 {n} 次");
        assert_eq!(r.ctl.model().device, "one");
        let before = r.last_set().unwrap().again;
        r.ctl.act(GazeAct::Device("two".into()));
        until("没有重新打开", || r.last_set().is_some_and(|w| w.device == "two" && w.again != before));
    }

    #[test]
    fn who_has_a_camera_of_its_own() {
        for w in [Why::Idle, Why::Busy] {
            assert!(has_cam(&Eye::Off(w)), "{w:?}");
        }
        for w in [Why::Missing, Why::Disabled, Why::Denied, Why::Slow, Why::Released] {
            assert!(!has_cam(&Eye::Off(w)), "{w:?}");
        }
        // 本机的摄像头不能用时，不能一边说“没有找到”，一边写“自己的摄像头”
        let r = Rig::with(Config::default(), |g| g.camera = true);
        r.client().put(true, vec![("me".into(), "我".into())], Peer::Ready);
        r.eyes.feed(v(Eye::Off(Why::Idle), None));
        assert_eq!(r.ctl.model().rows[0].how, How::Camera);
        r.eyes.feed(v(Eye::Off(Why::Missing), None));
        assert_eq!(r.ctl.model().rows[0].how, How::Missing);
    }

    #[test]
    fn not_found_yet_is_not_none() {
        let r = Rig::with(Config::default(), |_| {});
        assert!(r.ctl.model().listing);
        r.ctl.drawn(); // 这次没查到
        until("没查", || r.list_calls.load(SeqCst) == 1 && !r.ctl.listing());
        assert!(r.ctl.model().listing, "没查到不能说成没有摄像头");
        let n = r.sink(|s| s.repaints);
        r.ctl.closed();
        thread::sleep(Duration::from_millis(100));
        r.list.lock().unwrap().push(Vec::new());
        r.ctl.drawn();
        until("查完没重画", || r.sink(|s| s.repaints) > n);
        assert!(!r.ctl.model().listing);
    }

    /// 主控和被控各一个，中间是真的加密连接（只在本机回环）。假的只有看的线程、钩子和边框。
    #[test]
    fn two_pcs_over_a_real_connection() {
        use joypass::client::{Client, ClientCfg, Sink as Keys};
        use joypass::host::{Host, HostCfg};
        use joypass::protocol::ToClient;
        struct Nothing;
        impl Keys for Nothing {
            fn handle(&mut self, _: &ToClient) {}
        }
        let mons = || vec![joypass::layout::Monitor { name: "1".into(), x: 0, y: 0, w: 1920, h: 1080, scale: 1.0, primary: true }];
        let named = |id: &str, f: fn(&mut Gaze)| {
            let mut c = Config::default();
            c.id = id.into();
            Rig::with(c, f)
        };
        let main = named("pc-main", |g| g.secs = 3.0);
        let other = named("pc-b", |g| g.camera = true);
        other.ctl.set_accent(0x010203);

        let cur = Arc::new(Mutex::new(Current { pc: None, seq: 1, cause: joypass::gaze::Cause::Manual }));
        let asks = Arc::new(Mutex::new(Vec::<String>::new()));
        let (c1, c2, a) = (cur.clone(), cur.clone(), asks.clone());
        let look = Arc::new(main.ctl.host(HostHands {
            current: Box::new(move || c1.lock().unwrap().clone()),
            idle: Box::new(|| Duration::from_secs(600)),
            mouse: Box::new(|| Duration::from_secs(600)),
            ask: Box::new(move |q| {
                a.lock().unwrap().push(q.to.clone());
                *c2.lock().unwrap() = Current { pc: Some(q.to), seq: 2, cause: joypass::gaze::Cause::Gaze(q.no) };
            }),
            give_up: Box::new(|| {}),
        }));
        let code = joypass::net::new_code();
        let w = Arc::downgrade(&look);
        let host = Host::start(
            HostCfg {
                id: "pc-main".into(),
                name: "主控".into(),
                code: code.clone(),
                layout: Layout::default(),
                bind: "127.0.0.1:0".parse().unwrap(),
                udp_port: None,
                hub: None,
                on_drag: None,
                look: Some(look.desk()),
            },
            mons,
            move |s| pass(&w, s, |_| {}),
        )
        .unwrap();
        let client = Client::start(
            ClientCfg {
                id: "pc-b".into(),
                name: "那台".into(),
                code,
                addr: host.addr.to_string(),
                udp_port: 0,
                hub: None,
                look: Some(other.ctl.client()),
            },
            mons,
            Box::new(Nothing),
            || {},
        );
        let camera = |on: bool, what: &str| until(what, || other.last_set().is_some_and(|w| w.on == on));
        until("没连上", || other.ctl.model().peer == Peer::Ready && other.ctl.model().rows.len() == 2);
        assert_eq!(other.ctl.model().rows[1].name, "主控");
        assert!(!other.ctl.model().host_on);

        // 总开关、暂停都要传到被控
        main.ctl.act(GazeAct::Switch(true));
        camera(true, "主控打开了，被控没要摄像头");
        host.set_paused(true);
        camera(false, "暂停了，被控还开着摄像头");
        host.set_paused(false);
        camera(true, "继续了，被控没要摄像头");

        // 看着被控 1 秒（设置刚从 3 秒改的）：切过去，被控亮边框
        main.ctl.act(GazeAct::Secs(1.0));
        let t = Instant::now();
        until("看着被控没有切", || {
            other.eyes.feed(v(Eye::Own { off: 0.1 }, None));
            main.eyes.feed(v(Eye::Away, None));
            thread::sleep(Duration::from_millis(100));
            !asks.lock().unwrap().is_empty()
        });
        assert!(t.elapsed() < Duration::from_millis(2700), "改的秒数没生效：{:?}", t.elapsed());
        assert_eq!(asks.lock().unwrap()[0], "pc-b");
        until("被控没亮边框", || other.sink(|s| s.flashes.clone()) == [[1, 2, 3]]);
        assert!(main.sink(|s| s.flashes.is_empty()));
        until("主控上看不到那台的状态", || main.ctl.model().rows.iter().any(|x| x.id == "pc-b" && x.how == How::Camera));

        main.ctl.act(GazeAct::Switch(false));
        camera(false, "主控关了，被控还开着摄像头");
        let n = asks.lock().unwrap().len();
        *cur.lock().unwrap() = Current { pc: None, seq: 3, cause: joypass::gaze::Cause::Manual };
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(2500) {
            other.eyes.feed(v(Eye::Own { off: 0.1 }, None));
            main.eyes.feed(v(Eye::Away, None));
            thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(asks.lock().unwrap().len(), n, "关了总开关还在切");
        drop(client);
        drop(look);
        drop(host);
    }

    /// 真的看的线程录完整的一次（约 10 秒，都是设计定的时间）。
    #[test]
    fn a_full_recording_with_the_real_eyes() {
        // 和正式软件一样的进程优先级：看的线程是最低的，电脑忙时会抢不到时间
        win::stay_responsive();
        use joypass::gaze::eye::{Camera, Image};
        static AWAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let _turn = ONE_CAMERA.lock().unwrap_or_else(|e| e.into_inner());
        struct Cam;
        impl Camera for Cam {
            fn next(&mut self) -> Result<Option<Image>, Why> {
                thread::sleep(Duration::from_millis(30));
                Ok(Some(Image { w: 1, h: 1, rgb: vec![0; 3] }))
            }
        }
        struct Face;
        impl Finder for Face {
            fn see(&mut self, _: &Image, _: Duration) -> Option<(f32, f32)> {
                Some(if AWAY.load(SeqCst) { (40.0, 5.0) } else { (0.0, 0.0) })
            }
        }
        let mut r = Rig::with(Config::default(), |g| g.camera = true);
        let beeps = r.sink.clone();
        let t = Instant::now();
        let io = Io {
            open: Box::new(|_, _| Ok((Box::new(Cam), "真名".into()))),
            finder: || Some(Box::new(Face)),
            list: Arc::new(|| None),
            beep: Arc::new(move |n| beeps.lock().unwrap().beeps.push(n)),
            idle: || 5,
            save: Arc::new(|_| {}),
            repaint: Arc::new(|| {}),
            flash: Arc::new(|_| {}),
            licenses: Arc::new(|| {}),
            now: Arc::new(move || t.elapsed().as_millis() as u64),
            eyes: None,
        };
        r.ctl = Ctl::start(r.cfg.clone(), "我".into(), io);
        let post = r.client();
        post.put(true, vec![("host".into(), "主控".into()), ("a".into(), "那台".into())], Peer::Ready);
        until("没在看", || matches!(r.ctl.model().eye, Eye::Own { .. }));
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        let end = Instant::now() + Duration::from_secs(25);
        let done = loop {
            assert!(Instant::now() < end, "没录完：{:?}", r.ctl.model().rec);
            let m = r.ctl.model();
            assert!(m.stopped.is_none(), "断了");
            match m.rec {
                // 照提示做：让看哪里就看哪里
                Some((_, Rec::Wait | Rec::Hold)) => AWAY.store(true, SeqCst),
                Some((_, Rec::Back)) => AWAY.store(false, SeqCst),
                Some((name, Rec::Done(at))) => break (name, at),
                Some((_, Rec::Failed(f))) => panic!("没录成：{f:?}"),
                None => {}
            }
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(done, ("那台".into(), vec![(40.0, 5.0); 2]));
        assert_eq!(r.sink(|s| s.beeps.clone()), [1, 2, 1, 2]);
        until("录完没认出那台", || r.ctl.model().looking == "那台");
        let g = r.cfg.lock().unwrap().gaze.dirs.clone();
        assert!(g.len() == 1 && g[0].pc == "a" && g[0].device == "真名");
    }

    #[test]
    fn holding_the_camera_from_the_page_cancels_the_recording() {
        let (r, _post) = rec_rig();
        r.ctl.act(GazeAct::Record { id: "a".into(), add: false });
        until("还没录", || r.eyes.records.lock().unwrap().len() == 1);
        rec_seen(&r, Rec::Hold);
        let n = r.eyes.cancels();
        r.ctl.act(GazeAct::Hold(true));
        until("没取消", || r.eyes.cancels() > n);
        let m = r.ctl.model();
        assert!(m.released && m.rec.is_none() && m.stopped.is_none());
    }

    #[test]
    fn the_next_role_does_not_show_the_old_pcs() {
        let (r, _post) = rec_rig();
        assert_eq!(r.ctl.model().rows.len(), 3);
        let _new = r.client();
        assert_eq!(r.ctl.model().rows.len(), 1);
    }
}
