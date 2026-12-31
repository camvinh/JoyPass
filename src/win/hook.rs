//! 主控端：全局键鼠钩子。
//!
//! 所有状态只属于钩子线程，不加锁；其他线程通过消息更新。
//! 钩子回调必须很快返回，否则 Windows 会跳过甚至卸掉它，所以网络发送只入队。

use crate::lang::tr;
use crate::tf;
use super::drag::Drag;
use super::idle::{Idle, Moves};
use super::{foreground_is_elevated, foreground_name, is_admin, is_remote_tool, wide, TAG};
use crate::engine::{Action, DragOp, Engine, Input};
use crate::gaze::{Cause, Current, Request};
use crate::host::Snapshot;
use crate::protocol::{Button, Key, ToClient};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WAKE: u32 = WM_APP + 1;
const REHOOK: u32 = WM_APP + 2;
/// 控制远端时每次重装钩子的间隔；在本机时放慢 LOCAL_TICKS 倍。
const TICK_MS: u32 = 500;
const LOCAL_TICKS: u32 = 20;
const VK_PACKET: u32 = 0xE7;
const VK_ESC: u32 = 0x1B;
const VK_HOME: u16 = 0x24;

/// 当前被控制的电脑 ID；None = 本机。
pub type Active = Arc<Mutex<Option<String>>>;

/// 最近一次没能切换的原因；切换成功后清空。
pub type Why = Arc<Mutex<Option<Blocked>>>;

pub struct Hook {
    tid: u32,
    tx: Sender<Update>,
    pub active: Active,
    pub blocked: Why,
    /// 当前电脑和序号：每变一次都公布
    pub current: Arc<Mutex<Current>>,
    /// 最近一次键鼠操作的时间
    pub idle: Arc<Idle>,
    thread: Option<JoinHandle<()>>,
}

/// 公布给其他线程的内容，由钩子线程更新。
struct Shared {
    active: Active,
    blocked: Why,
    current: Arc<Mutex<Current>>,
    idle: Arc<Idle>,
}

/// 可跨线程使用的更新入口。
#[derive(Clone)]
pub struct Updater {
    tid: u32,
    tx: Sender<Update>,
}

enum Update {
    Snapshot(Snapshot),
    /// DragProbe 的答复。None = 本机
    Probed(Option<String>, u32, Option<u64>),
    /// 看屏幕切换的请求
    Look(Request),
    /// 不再看任何目标
    LookEnd,
}

impl Updater {
    pub fn update(&self, s: Snapshot) {
        self.send(Update::Snapshot(s));
    }
    pub fn probed(&self, from: Option<&str>, no: u32, id: Option<u64>) {
        self.send(Update::Probed(from.map(str::to_string), no, id));
    }
    /// 看着 `r.to` 就切过去。过期、条件不满足时钩子线程会拒绝。
    pub fn look(&self, r: Request) {
        self.send(Update::Look(r));
    }
    /// 不再看任何目标：清掉由看屏幕切换产生的提示。
    pub fn look_end(&self) {
        self.send(Update::LookEnd);
    }
    fn send(&self, u: Update) {
        if self.tx.send(u).is_ok() {
            unsafe { PostThreadMessageW(self.tid, WAKE, 0, 0) };
        }
    }
}

impl Hook {
    pub fn start(drag: Arc<Drag>, on_switch: impl Fn() + Send + 'static) -> Result<Hook, String> {
        let (tx, rx) = channel();
        let (ready_tx, ready_rx) = channel();
        let active = Active::default();
        let blocked = Why::default();
        let current: Arc<Mutex<Current>> = Arc::default();
        let idle: Arc<Idle> = Arc::default();
        let shared = Shared { active: active.clone(), blocked: blocked.clone(), current: current.clone(), idle: idle.clone() };
        let tx2 = tx.clone();
        let thread = std::thread::spawn(move || run(rx, tx2, drag, ready_tx, shared, Box::new(on_switch)));
        let tid = ready_rx.recv().map_err(|_| tr("钩子线程启动失败").to_string())??;
        Ok(Hook { tid, tx, active, blocked, current, idle, thread: Some(thread) })
    }

    pub fn updater(&self) -> Updater {
        Updater { tid: self.tid, tx: self.tx.clone() }
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        unsafe { PostThreadMessageW(self.tid, WM_QUIT, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Ctx {
    engine: Engine,
    links: HashMap<String, Sender<ToClient>>,
    rx: Receiver<Update>,
    /// 给自己发答复用
    up: Updater,
    drag: Arc<Drag>,
    overlay: HWND,
    admin: bool,
    active: Active,
    blocked: Why,
    current: Arc<Mutex<Current>>,
    idle: Arc<Idle>,
    /// 鼠标移动的小抖动累计
    moves: Moves,
    /// 界面上的“没能切换”提示
    hints: Hints,
    /// 前台窗口上次是不是管理员程序
    elevated: bool,
    on_switch: Box<dyn Fn()>,
}

/// 界面上的“没能切换”提示：手动产生的和看屏幕产生的各记一条。
/// 看屏幕的临时盖过手动的；`look_end` 时恢复手动的；手动产生新提示时立即显示；切换成功全清。
#[derive(Clone, Debug, Default, PartialEq)]
struct Hints {
    /// 手动产生的提示（推边缘、管理员窗口抢到前台）
    manual: Option<Blocked>,
    /// 看屏幕切换被拒的提示
    gaze: Option<Blocked>,
}

impl Hints {
    /// 现在该显示哪条：看屏幕的临时提示优先
    fn shown(&self) -> Option<Blocked> {
        self.gaze.clone().or_else(|| self.manual.clone())
    }
    /// 手动产生的提示：总是立即显示
    fn manual(&mut self, b: Blocked) {
        self.manual = Some(b);
        self.gaze = None;
    }
    /// 看屏幕切换被拒：临时盖过手动的
    fn gaze(&mut self, b: Blocked) {
        self.gaze = Some(b);
    }
    /// 不再看目标：只清看屏幕产生的提示，手动的恢复显示
    fn look_end(&mut self) {
        self.gaze = None;
    }
    /// 切换成功等：什么提示都不留
    fn clear(&mut self) {
        self.manual = None;
        self.gaze = None;
    }
}

impl Ctx {
    /// 更新界面上的提示，内容变了才重画。
    fn show(&self, b: Option<Blocked>) {
        let mut cur = self.blocked.lock().unwrap();
        if *cur != b {
            *cur = b;
            drop(cur);
            (self.on_switch)();
        }
    }
    /// 手动产生的提示：推边缘、管理员窗口抢到前台
    fn block_manual(&mut self, b: Blocked) {
        self.hints.manual(b);
        self.show(self.hints.shown());
    }
    /// 不再看目标：只清看屏幕产生的提示
    fn look_end(&mut self) {
        self.hints.look_end();
        self.show(self.hints.shown());
    }
    /// 切走了：什么提示都不留
    fn clear_blocked(&mut self) {
        self.hints.clear();
        self.show(None);
    }
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    /// 正在自己移动光标，由此产生的事件不是用户输入
    static MOVING: Cell<bool> = const { Cell::new(false) };
}

/// 运行状态机，然后在释放借用之后才动光标：
/// SetCursorPos / SetWindowPos 可能让钩子重入。
/// `cause` 记在 `Current` 里，告诉裁决这次当前电脑为什么变了。
fn with_engine(cause: Cause, f: impl FnOnce(&mut Ctx) -> (bool, Vec<Action>)) -> bool {
    if MOVING.get() {
        return false;
    }
    // panic 不能穿过系统回调，否则整个进程会终止。出错时放行事件
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_engine(cause, f))).unwrap_or(false)
}

/// 运行状态机，发消息、公布当前电脑。不动光标：返回 (是否拦截, 剩下的动作, 遮罩窗口)。
fn run_ctx(cause: Cause, f: impl FnOnce(&mut Ctx) -> (bool, Vec<Action>)) -> Option<(bool, Vec<(Action, Arc<Drag>)>, HWND)> {
    CTX.with(|c| {
        let mut c = c.try_borrow_mut().ok()?;
        let ctx = c.as_mut()?;
        let before = ctx.engine.active().map(str::to_string);
        let (swallow, acts) = f(ctx);
        let mut cursor = Vec::new();
        for a in acts {
            match a {
                Action::Send(id, msg) => {
                    if matches!(msg, ToClient::DragEnter { .. }) && !ctx.drag.hub().linked(&id) {
                        ctx.drag.hub().note(tr("那台电脑没有开启共用，拖动的内容过不去").into());
                    }
                    if let Some(l) = ctx.links.get(&id) {
                        let _ = l.send(msg);
                    }
                }
                Action::Probe { no, from, to } => {
                    let hub = ctx.drag.hub();
                    let up = ctx.up.clone();
                    // 对方没开共用时不必打断拖动
                    let able = hub.on() && [&from, &Some(to)].into_iter().flatten().all(|k| hub.linked(k) || ctx.engine.is_host(k));
                    match from {
                        _ if !able => up.probed(from.as_deref(), no, None),
                        None => ctx.drag.probe(move |id| up.probed(None, no, id)),
                        Some(f) => {
                            if let Some(l) = ctx.links.get(&f) {
                                let _ = l.send(ToClient::DragProbe { no });
                            }
                        }
                    }
                }
                Action::Fetch { from, id } => {
                    if let Some(f) = from {
                        ctx.drag.hub().pull_drag(&f, id);
                    }
                }
                other => cursor.push((other, ctx.drag.clone())),
            }
        }
        if ctx.engine.active() != before.as_deref() {
            let now = ctx.engine.active().map(str::to_string);
            *ctx.active.lock().unwrap() = now.clone();
            // 每变一次序号加 1：变了又变回来也看得出来
            {
                let mut cur = ctx.current.lock().unwrap();
                publish(&mut cur, now, cause);
            }
            (ctx.on_switch)();
            if ctx.engine.active().is_some() {
                ctx.clear_blocked();
                unsafe { PostThreadMessageW(GetCurrentThreadId(), REHOOK, 0, 0) };
            }
        }
        Some((swallow, cursor, ctx.overlay))
    })
}

fn run_engine(cause: Cause, f: impl FnOnce(&mut Ctx) -> (bool, Vec<Action>)) -> bool {
    let Some((swallow, cursor, overlay)) = run_ctx(cause, f) else { return false };
    // 中途出错也要复位，否则钩子从此失效
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            MOVING.set(false);
        }
    }
    let _reset = Reset;
    MOVING.set(true);
    for (a, drag) in cursor {
        unsafe {
            match a {
                Action::Park => {
                    // 光标停在主屏中央，上面盖一个几乎透明、光标为空的小窗口
                    // 别的软件可能锁着鼠标，先解开，否则停不到中央
                    ClipCursor(null());
                    let (x, y) = center();
                    SetWindowPos(overlay, HWND_TOPMOST, x - 50, y - 50, 100, 100, SWP_NOACTIVATE | SWP_SHOWWINDOW);
                    SetCursorPos(x, y);
                }
                Action::Restore(x, y) => {
                    ShowWindow(overlay, SW_HIDE);
                    SetCursorPos(x, y);
                }
                // 光标已经放好，拖动从这里开始
                Action::Drag(DragOp::Enter(id)) => drag.enter(id),
                Action::Drag(DragOp::Leave) => {
                    drag.leave();
                }
                Action::Drag(DragOp::Drop) => {
                    drag.drop_here();
                }
                Action::Send(..) | Action::Probe { .. } | Action::Fetch { .. } => {}
            }
        }
    }
    swallow
}

/// 没能切换的原因，显示在界面上。
#[derive(Clone, Debug, PartialEq)]
pub enum Blocked {
    /// 前台是管理员程序，本软件收不到键盘
    Elevated(String),
    /// 前台程序锁住了鼠标，像是游戏
    Locked(String),
}

fn front() -> String {
    foreground_name().unwrap_or_else(|| tr("前台软件").into())
}

/// 光标正要离开本机屏幕时，是否应该拦住不让切走。
unsafe fn must_stay(pt: POINT, admin: bool) -> Option<Blocked> {
    // 只在要离开屏幕时才查询，平时不增加开销
    if !MonitorFromPoint(pt, MONITOR_DEFAULTTONULL).is_null() {
        return None;
    }
    // 管理员窗口在前台时钩子收不到键盘，切过去后打的字会漏进本机
    if !admin && foreground_is_elevated() {
        return Some(Blocked::Elevated(front()));
    }
    // 远程控制窗口也会全屏、隐藏光标、锁住鼠标，但用户推向边缘就是想离开
    (mouse_locked() && !foreground_name().is_some_and(|n| is_remote_tool(&n))).then(|| Blocked::Locked(front()))
}

/// 游戏把光标锁在窗口里。
unsafe fn mouse_locked() -> bool {
    if clipped() {
        return true;
    }
    // 单屏时锁定范围等于整个桌面，看不出来；改看“全屏且隐藏光标”
    let mut ci: CURSORINFO = std::mem::zeroed();
    ci.cbSize = size_of::<CURSORINFO>() as u32;
    let hidden = GetCursorInfo(&mut ci) != 0 && ci.flags == 0;
    let mut f: RECT = std::mem::zeroed();
    hidden
        && GetWindowRect(GetForegroundWindow(), &mut f) != 0
        && f.right - f.left >= GetSystemMetrics(SM_CXSCREEN)
        && f.bottom - f.top >= GetSystemMetrics(SM_CYSCREEN)
}

unsafe fn clipped() -> bool {
    let (l, t) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
    let (w, h) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
    let mut r: RECT = std::mem::zeroed();
    GetClipCursor(&mut r) != 0 && (r.left > l || r.top > t || r.right < l + w || r.bottom < t + h)
}

/// 主屏中央：控制别的电脑时，本机光标停在这里。
unsafe fn center() -> (i32, i32) {
    (GetSystemMetrics(SM_CXSCREEN) / 2, GetSystemMetrics(SM_CYSCREEN) / 2)
}

/// 看屏幕切换的检查结果
#[derive(Clone, Copy, Debug, PartialEq)]
enum Verdict {
    Go,
    Quiet,
    Elevated,
    Locked,
}

/// 从主控离开时要查的几项
#[derive(Clone, Copy, Debug, PartialEq)]
struct Leaving {
    elevated: bool,
    admin: bool,
    clipped: bool,
    remote_tool: bool,
    desktop: bool,
}

/// 看屏幕切换在钩子线程里的检查。请求太旧、停手不够、正在等文件放下，
/// 或者离开主控时前台、鼠标、桌面不合适，都不切。
fn verdict(age: Duration, idle: u32, dropping: bool, leaving: Option<Leaving>) -> Verdict {
    if age > Duration::from_millis(300) || idle < 1000 || dropping {
        return Verdict::Quiet;
    }
    let Some(l) = leaving else { return Verdict::Go };
    // 桌面不对（锁屏、UAC）时怎么都不能切，也就不提示别的原因
    if !l.desktop {
        return Verdict::Quiet;
    }
    if l.elevated && !l.admin {
        return Verdict::Elevated;
    }
    if l.clipped && !l.remote_tool {
        return Verdict::Locked;
    }
    Verdict::Go
}

/// 查前台和输入桌面。只在前面那些便宜的条件都满足、而且是主控时才调用。
unsafe fn leaving(admin: bool) -> Leaving {
    let name = foreground_name();
    Leaving {
        elevated: foreground_is_elevated(),
        admin,
        clipped: clipped(),
        remote_tool: name.as_deref().is_some_and(is_remote_tool),
        desktop: desktop_is_default(),
    }
}

/// 输入桌面是不是 Default。锁屏、UAC、Ctrl+Alt+Del 时不是；打不开也算不是。
unsafe fn desktop_is_default() -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
    };
    /// 不管后面怎样，桌面句柄都要关掉
    struct Guard(HDESK);
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe { let _ = CloseDesktop(self.0); }
        }
    }
    let Ok(d) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) else { return false };
    let _guard = Guard(d);
    let mut buf = [0u16; 32];
    let mut n = 0u32;
    let ok = GetUserObjectInformationW(HANDLE(d.0), UOI_NAME, Some(buf.as_mut_ptr() as *mut _), size_of_val(&buf) as u32, Some(&mut n));
    if ok.is_err() {
        return false;
    }
    let n = (n as usize / 2).min(buf.len());
    String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').eq_ignore_ascii_case("Default")
}

/// 看屏幕切换的流程：检查条件、查前台和桌面、查光标、切、更新提示。
/// 查询都从参数或闭包来，方便测试。返回要执行的动作；没切返回 None。
fn look_flow(
    age: Duration,
    host: bool,
    dropping: bool,
    can: bool,
    mut idle: impl FnMut(bool) -> u32,
    leave: impl FnOnce() -> Option<Leaving>,
    cursor: impl FnOnce() -> Option<(i32, i32)>,
    front: impl FnOnce() -> String,
    switch: impl FnOnce((i32, i32)) -> Option<Vec<Action>>,
    hints: &mut Hints,
) -> Option<Vec<Action>> {
    // 引擎那边就不能切（暂停、按着键、目标不在线等）：不查前台、不显示提示
    if !can {
        return None;
    }
    // 便宜的条件先查；都过了、而且是主控时才查前台和输入桌面
    if verdict(age, idle(host), dropping, None) != Verdict::Go {
        return None;
    }
    let lv = if host { leave() } else { None };
    match verdict(age, idle(host), dropping, lv) {
        Verdict::Quiet => None,
        Verdict::Elevated => {
            hints.gaze(Blocked::Elevated(front()));
            None
        }
        Verdict::Locked => {
            hints.gaze(Blocked::Locked(front()));
            None
        }
        Verdict::Go => {
            // 查不到光标就不切
            let cur = cursor()?;
            let acts = switch(cur)?;
            // 切换成功：什么提示都不留
            hints.clear();
            Some(acts)
        }
    }
}

/// 执行一次看屏幕切换：先查条件，再让状态机切。返回 (是否拦截, 动作)。
fn look(c: &mut Ctx, r: Request, now: u32) -> (bool, Vec<Action>) {
    let host = c.engine.active().is_none();
    let dropping = c.drag.dropping();
    let admin = c.admin;
    let age = r.at.elapsed();
    let to = r.to.as_str();
    let can = c.engine.can_look(to, now);
    let acts = look_flow(
        age,
        host,
        dropping,
        can,
        |on_host| c.idle.ms(on_host),
        || host.then(|| unsafe { leaving(admin) }),
        || unsafe {
            let mut p = POINT { x: 0, y: 0 };
            (GetCursorPos(&mut p) != 0).then_some((p.x, p.y))
        },
        front,
        |cur| c.engine.look_at(to, cur, now),
        &mut c.hints,
    );
    c.show(c.hints.shown());
    (false, acts.unwrap_or_default())
}

/// 执行请求这一步：原因带上请求编号，裁决才认得出是哪次请求切的。
fn look_step(r: Request) -> (Cause, impl FnOnce(&mut Ctx) -> (bool, Vec<Action>)) {
    (Cause::Gaze(r.no), move |c| look(c, r, unsafe { GetTickCount() }))
}

/// 当前电脑变了就更新公布的内容：序号加 1，原因记这次的。没变返回 false。
fn publish(cur: &mut Current, pc: Option<String>, cause: Cause) -> bool {
    if cur.pc == pc {
        return false;
    }
    cur.pc = pc;
    cur.seq += 1;
    cur.cause = cause;
    true
}

/// 这条消息让当前电脑变化时，原因算哪一种。
fn cause_of(u: &Update) -> Cause {
    match u {
        Update::Snapshot(_) | Update::LookEnd => Cause::Forced,
        Update::Probed(..) => Cause::Manual,
        Update::Look(r) => Cause::Gaze(r.no),
    }
}

/// 这批消息里最后一份快照的链路。整批都用最新的链路发送。
fn last_links(batch: &[Update]) -> Option<HashMap<String, Sender<ToClient>>> {
    batch.iter().rev().find_map(|u| match u {
        Update::Snapshot(s) => Some(s.links.clone()),
        _ => None,
    })
}

/// 前台从管理员窗口变成普通窗口：钩子重新收得到键盘，当作刚操作过。
fn left_elevated(was: bool, now: bool) -> bool {
    was && !now
}

/// 一次 WAKE 里可能排着几条看屏幕的消息：只执行最后一个；
/// `look_end` 之前排队的看屏幕请求不再执行。
fn last_look(updates: &[Update]) -> Option<Request> {
    let mut last = None;
    for u in updates {
        match u {
            Update::Look(r) => last = Some(r.clone()),
            Update::LookEnd => last = None,
            _ => {}
        }
    }
    last
}

/// 触摸屏和手写笔产生的鼠标事件
fn from_touch(extra: usize) -> bool {
    extra & 0xFFFF_FF00 == 0xFF51_5700
}

/// 不用看位移就能确定是用户操作的事件：不是自己注入的按键（包括触摸键盘、语音输入
/// 用的 VK_PACKET），以及触摸和手写笔。它们不一定交给引擎，但都要算操作。
/// 鼠标移动另看位移，见 `Moves`。
fn sure_input(extra: usize, key: bool) -> bool {
    extra != TAG && (key || from_touch(extra))
}

/// 钩子看到了一个键鼠事件（包括小抖动、自己注入的、被吞掉的）：
/// 最前面只写原子量，给停手时间分辨系统输入是不是钩子看不见的。
/// `op` = 已经能确定是用户操作。
fn saw(op: bool) {
    CTX.with(|c| {
        if let Ok(c) = c.try_borrow() {
            if let Some(c) = c.as_ref() {
                c.idle.saw();
                if op {
                    c.idle.touch();
                }
            }
        }
    });
}

unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let d = &*(lp as *const MSLLHOOKSTRUCT);
        saw(sure_input(d.dwExtraInfo, false));
        let hi = (d.mouseData >> 16) as u16;
        let x = if hi == 2 { Button::X2 } else { Button::X1 };
        let btn = |button, down| Some(Input::Button { button, down });
        let ev = match wp as u32 {
            _ if d.dwExtraInfo == TAG => None,
            // 触摸屏和手写笔给的是绝对位置，不能当鼠标位移
            _ if from_touch(d.dwExtraInfo) => None,
            WM_MOUSEMOVE => {
                let mut c = POINT { x: 0, y: 0 };
                (GetCursorPos(&mut c) != 0).then_some(Input::Move { cur: (c.x, c.y), pt: (d.pt.x, d.pt.y) })
            }
            WM_LBUTTONDOWN => btn(Button::Left, true),
            WM_LBUTTONUP => btn(Button::Left, false),
            WM_RBUTTONDOWN => btn(Button::Right, true),
            WM_RBUTTONUP => btn(Button::Right, false),
            WM_MBUTTONDOWN => btn(Button::Middle, true),
            WM_MBUTTONUP => btn(Button::Middle, false),
            WM_XBUTTONDOWN => btn(x, true),
            WM_XBUTTONUP => btn(x, false),
            WM_MOUSEWHEEL => Some(Input::Wheel { horizontal: false, delta: hi as i16 as i32 }),
            WM_MOUSEHWHEEL => Some(Input::Wheel { horizontal: true, delta: hi as i16 as i32 }),
            _ => None,
        };
        if let Some(ev) = ev {
            let swallow = with_engine(Cause::Manual, |c| {
                // 鼠标移动要累计够 5 像素才算操作；按键、滚轮直接算
                let op = match ev {
                    Input::Move { cur, pt } => c.moves.add(pt.0 - cur.0, pt.1 - cur.1),
                    _ => true,
                };
                if op {
                    c.idle.touch();
                    c.idle.touch_mouse();
                }
                if let (Input::Move { .. }, None) = (ev, c.engine.active()) {
                    if let Some(b) = must_stay(d.pt, c.admin) {
                        c.block_manual(b);
                        return (false, vec![]);
                    }
                }
                // 带到本机的内容还在等文件传完，此时点击会打断
                let left = matches!(ev, Input::Button { button: Button::Left, .. });
                if left && c.engine.active().is_none() && c.drag.dropping() {
                    // 抬起仍要记账，否则会以为一直按着
                    let up = matches!(ev, Input::Button { down: false, .. });
                    return (true, if up { c.engine.handle(ev).1 } else { vec![] });
                }
                c.engine.handle(ev)
            });
            if swallow {
                return 1;
            }
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

unsafe extern "system" fn key_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let d = &*(lp as *const KBDLLHOOKSTRUCT);
        saw(sure_input(d.dwExtraInfo, true));
        if d.dwExtraInfo != TAG && d.vkCode != VK_PACKET {
            let key = Key { vk: d.vkCode as u16, scan: d.scanCode as u16, ext: d.flags & LLKHF_EXTENDED != 0 };
            let down = d.flags & LLKHF_UP == 0;
            let ev = Input::Key { key, down, time: d.time };
            let esc = d.vkCode == VK_ESC && down;
            if with_engine(Cause::Manual, |c| {
                // 拖动窗口没有焦点，系统收不到 Esc，这里代为撤销
                if esc && c.engine.active().is_none() && c.drag.leave() {
                    return (true, vec![]);
                }
                // 鼠标被锁住时到不了屏幕边缘，用 Ctrl+Alt+Home 切走。
                // 微软远程桌面自己用这个快捷键，不抢
                if down && key.vk == VK_HOME && c.engine.active().is_none() {
                    let name = foreground_name().unwrap_or_default();
                    let mut p = POINT { x: 0, y: 0 };
                    if !name.eq_ignore_ascii_case("mstsc") && (is_remote_tool(&name) || mouse_locked()) && GetCursorPos(&mut p) != 0 {
                        if let Some(acts) = c.engine.jump(key, d.time, (p.x, p.y)) {
                            return (true, acts);
                        }
                    }
                }
                c.engine.handle(ev)
            }) {
                return 1;
            }
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

unsafe extern "system" fn desktop_proc(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    with_engine(Cause::Forced, |c| {
        // 桌面切回来，当作刚操作过
        c.idle.touch();
        (false, c.engine.desktop_switched())
    });
}

/// 管理员窗口抢到前台：之后收不到键盘，立即把控制权还给本机，避免远端卡键。
unsafe extern "system" fn foreground_proc(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    with_engine(Cause::Forced, |c| {
        let remote = c.engine.active().is_some();
        // 远程控制窗口会吞掉按键，在本机时也要排在它前面，快捷键才有用
        if remote || foreground_name().is_some_and(|n| is_remote_tool(&n)) {
            PostThreadMessageW(GetCurrentThreadId(), REHOOK, 0, 0);
        }
        // 管理员窗口在前台时钩子收不到键盘；回到普通窗口，当作刚操作过
        let elevated = foreground_is_elevated();
        if left_elevated(c.elevated, elevated) {
            c.idle.touch();
        }
        c.elevated = elevated;
        let lost = remote && !c.admin && elevated;
        if lost {
            c.block_manual(Blocked::Elevated(front()));
        }
        (false, if lost { c.engine.desktop_switched() } else { vec![] })
    });
}

unsafe extern "system" fn overlay_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if m == WM_SETCURSOR {
        SetCursor(null_mut());
        return 1;
    }
    DefWindowProcW(h, m, wp, lp)
}

fn run(rx: Receiver<Update>, tx: Sender<Update>, drag: Arc<Drag>, ready: Sender<Result<u32, String>>, shared: Shared, on_switch: Box<dyn Fn()>) {
    unsafe {
        let inst = GetModuleHandleW(null());
        let class = wide("JoyPassOverlay");
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(overlay_proc);
        wc.hInstance = inst;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc); // 已注册过时失败，不影响使用
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
        let overlay = CreateWindowExW(ex, class.as_ptr(), null(), WS_POPUP, 0, 0, 1, 1, null_mut(), null_mut(), inst, null());
        SetLayeredWindowAttributes(overlay, 0, 1, LWA_ALPHA);

        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        let install = || {
            (
                SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), inst, 0),
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_proc), inst, 0),
            )
        };
        CTX.with(|c| {
            let Shared { active, blocked, current, idle } = shared;
            *c.borrow_mut() = Some(Ctx {
                engine: Engine::default(),
                links: HashMap::new(),
                rx,
                up: Updater { tid: GetCurrentThreadId(), tx },
                drag,
                overlay,
                admin: is_admin(),
                active,
                blocked,
                current,
                idle,
                moves: Moves::default(),
                hints: Hints::default(),
                elevated: foreground_is_elevated(),
                on_switch,
            })
        });
        let mut hooks = install();
        if hooks.0.is_null() || hooks.1.is_null() {
            let _ = ready.send(Err(tf!("无法安装键鼠钩子（错误 {code}）", code = GetLastError())));
            unhook(hooks);
            DestroyWindow(overlay);
            CTX.with(|c| c.borrow_mut().take());
            return;
        }
        let watch = |ev, f| SetWinEventHook(ev, ev, null_mut(), Some(f), 0, 0, WINEVENT_OUTOFCONTEXT);
        let events = [
            watch(EVENT_SYSTEM_DESKTOPSWITCH, desktop_proc as unsafe extern "system" fn(_, _, _, _, _, _, _)),
            watch(EVENT_SYSTEM_FOREGROUND, foreground_proc),
        ];
        // 定时重装，两个原因：
        // - Windows 会悄悄卸掉超时的钩子。
        // - 后装的钩子先收到按键。远程控制软件（如向日葵）打开窗口时会装钩子并吞掉按键，
        //   控制远端期间必须保持排在它前面。
        SetTimer(null_mut(), 0, TICK_MS, None);
        let mut ticks = 0u32;

        let mut msg: MSG = std::mem::zeroed();
        // 创建过窗口，消息队列已存在，此后可以安全 PostThreadMessage
        let _ = ready.send(Ok(GetCurrentThreadId()));
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            match msg.message {
                WAKE => {
                    // 一次处理里看屏幕只执行最后一个；`look_end` 之前排队的作废
                    let mut batch: Vec<Update> = Vec::new();
                    CTX.with(|c| {
                        if let Ok(c) = c.try_borrow() {
                            if let Some(c) = c.as_ref() {
                                while let Ok(u) = c.rx.try_recv() {
                                    batch.push(u);
                                }
                            }
                        }
                    });
                    // 整批都用这批里最后一份快照的链路发送
                    if let Some(links) = last_links(&batch) {
                        CTX.with(|c| {
                            if let Ok(mut c) = c.try_borrow_mut() {
                                if let Some(c) = c.as_mut() {
                                    c.links = links;
                                }
                            }
                        });
                    }
                    let last = last_look(&batch);
                    for u in batch {
                        let cause = cause_of(&u);
                        match u {
                            Update::Snapshot(s) => {
                                // 暂停时对方仍在线，用新链路就能送达松键消息
                                with_engine(cause, move |c| {
                                    let acts = c.engine.update(s.layout, s.links.keys().cloned().collect(), s.paused);
                                    (false, acts)
                                });
                            }
                            Update::Probed(from, no, id) => {
                                with_engine(cause, move |c| (false, c.engine.probed(from.as_deref(), no, id)));
                            }
                            Update::LookEnd => {
                                with_engine(cause, |c| {
                                    c.look_end();
                                    (false, vec![])
                                });
                            }
                            Update::Look(_) => {}
                        }
                    }
                    if let Some(r) = last {
                        let (cause, f) = look_step(r);
                        with_engine(cause, f);
                    }
                }
                WM_TIMER | REHOOK if msg.hwnd.is_null() => {
                    let remote = CTX.with(|c| c.borrow().as_ref().is_some_and(|c| c.engine.active().is_some()));
                    ticks += 1;
                    if remote && clipped() {
                        // 控制别的电脑期间又被锁住：光标要留在中央的遮罩上
                        ClipCursor(null());
                        let (x, y) = center();
                        MOVING.set(true);
                        SetCursorPos(x, y);
                        MOVING.set(false);
                    }
                    // 远程窗口可能在成为前台之后才装钩子，所以这时也要勤一些
                    let often = remote || msg.message == REHOOK || foreground_name().is_some_and(|n| is_remote_tool(&n));
                    if !often && ticks < LOCAL_TICKS {
                        continue;
                    }
                    ticks = 0;
                    let new = install();
                    if !new.0.is_null() && !new.1.is_null() {
                        unhook(hooks);
                        hooks = new;
                    } else {
                        unhook(new);
                    }
                }
                _ => {
                    DispatchMessageW(&msg);
                }
            }
        }

        // 退出前把控制权还给本机，并松开远端按键
        with_engine(Cause::Forced, |c| {
            let acts = c.engine.desktop_switched();
            (false, acts)
        });
        unhook(hooks);
        for e in events {
            UnhookWinEvent(e);
        }
        CTX.with(|c| c.borrow_mut().take());
        DestroyWindow(overlay);
    }
}

unsafe fn unhook(h: (HHOOK, HHOOK)) {
    for h in [h.0, h.1] {
        if !h.is_null() {
            UnhookWindowsHookEx(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn leaving(elevated: bool, admin: bool, clipped: bool, remote_tool: bool, desktop: bool) -> Option<Leaving> {
        Some(Leaving { elevated, admin, clipped, remote_tool, desktop })
    }

    #[test]
    fn look_verdicts() {
        let ok = || leaving(false, false, false, false, true);
        // 太旧、停手不够、正在拖内容
        assert_eq!(verdict(Duration::from_millis(301), 5000, false, ok()), Verdict::Quiet);
        assert_eq!(verdict(Duration::from_millis(300), 5000, false, ok()), Verdict::Go, "300 毫秒还可以");
        assert_eq!(verdict(Duration::ZERO, 999, false, ok()), Verdict::Quiet);
        assert_eq!(verdict(Duration::ZERO, 1000, false, ok()), Verdict::Go, "刚好 1 秒可以");
        assert_eq!(verdict(Duration::ZERO, 5000, true, ok()), Verdict::Quiet);
        // 不离开主控时不查 Leaving
        assert_eq!(verdict(Duration::ZERO, 5000, false, None), Verdict::Go);
        // 离开主控
        assert_eq!(verdict(Duration::ZERO, 5000, false, leaving(false, false, false, false, false)), Verdict::Quiet, "不在 Default 桌面");
        assert_eq!(verdict(Duration::ZERO, 5000, false, leaving(true, false, false, false, true)), Verdict::Elevated);
        assert_eq!(verdict(Duration::ZERO, 5000, false, leaving(true, false, false, false, false)), Verdict::Quiet, "桌面不对就不提示");
        assert_eq!(verdict(Duration::ZERO, 5000, false, leaving(true, true, false, false, true)), Verdict::Go, "自己有管理员权限时不受限");
        assert_eq!(verdict(Duration::ZERO, 5000, false, leaving(false, false, true, false, true)), Verdict::Locked);
        assert_eq!(verdict(Duration::ZERO, 5000, false, leaving(false, false, true, true, true)), Verdict::Go, "远程控制软件不算锁鼠标");
    }

    #[test]
    fn seq_counts_every_change() {
        let mut cur = Current::default();
        assert!(!publish(&mut cur, None, Cause::Manual), "没变不加");
        assert_eq!(cur, Current::default());
        assert!(publish(&mut cur, Some("a".into()), Cause::Manual));
        assert_eq!((cur.seq, cur.cause, cur.pc.as_deref()), (1, Cause::Manual, Some("a")));
        // 变了又变回来：每变一次都加 1
        assert!(publish(&mut cur, None, Cause::Gaze(7)));
        assert!(publish(&mut cur, Some("a".into()), Cause::Forced));
        assert_eq!((cur.seq, cur.cause), (3, Cause::Forced));
        // 没变时也不改原因
        assert!(!publish(&mut cur, Some("a".into()), Cause::Manual));
        assert_eq!((cur.seq, cur.cause), (3, Cause::Forced));
    }

    #[test]
    fn look_messages_never_touch_manual() {
        let mut h = Hints::default();
        let game = Blocked::Locked("game".into());
        let admin = Blocked::Elevated("admin".into());
        // 手动推边缘的提示
        h.manual(game.clone());
        assert_eq!(h.shown(), Some(game.clone()));
        // 看屏幕被拒的提示临时盖过手动的旧提示
        h.gaze(admin.clone());
        assert_eq!(h.shown(), Some(admin.clone()));
        // look_end 恢复手动的，不清掉它
        h.look_end();
        assert_eq!(h.shown(), Some(game.clone()), "手动产生的提示还在");
        // 手动产生新提示时总是立即显示
        h.gaze(admin.clone());
        h.manual(game.clone());
        assert_eq!(h.shown(), Some(game.clone()));
        // 看屏幕的提示可以换成新的
        h.gaze(admin.clone());
        h.gaze(game.clone());
        assert_eq!(h.shown(), Some(game.clone()));
        // 切换成功全清
        h.clear();
        assert_eq!(h.shown(), None);
    }

    #[test]
    fn only_the_last_look_counts() {
        let req = |no: u32, to: &str| Request { no, to: to.into(), at: Instant::now() };
        let msgs = [Update::Look(req(1, "a")), Update::Look(req(2, "b"))];
        assert_eq!(last_look(&msgs).map(|r| (r.no, r.to)), Some((2, String::from("b"))));
        // look_end 之前排队的看屏幕请求不再执行
        let msgs = [Update::Look(req(3, "a")), Update::LookEnd];
        assert!(last_look(&msgs).is_none());
        // look_end 之后的新请求照常
        let msgs = [Update::Look(req(4, "a")), Update::LookEnd, Update::Look(req(5, "c"))];
        assert_eq!(last_look(&msgs).map(|r| r.no), Some(5));
        // 别的消息不影响
        let msgs = [Update::Probed(None, 1, None), Update::Look(req(6, "d"))];
        assert_eq!(last_look(&msgs).map(|r| r.no), Some(6));
        assert!(last_look(&[]).is_none());
    }

    #[test]
    fn touch_pen_and_typed_text_count_as_input() {
        // 触摸 0xFF515780 起，手写笔 0xFF515700 起
        assert!(sure_input(0xFF51_5700, false));
        assert!(sure_input(0xFF51_5785, false));
        // 普通鼠标事件要另看位移；自己注入的都不算
        assert!(!sure_input(0, false));
        assert!(!sure_input(TAG, false));
        assert!(!sure_input(TAG, true));
        // 按键（包括 VK_PACKET、别的软件注入的）都算
        assert!(sure_input(0, true));
        assert!(sure_input(0x1234, true));
    }

    /// 直接调用钩子函数（不装钩子，不动真实键鼠），看停手时间有没有清零。
    #[test]
    fn real_hook_procs_reset_the_idle_time() {
        let idle: Arc<Idle> = Arc::default();
        CTX.with(|c| *c.borrow_mut() = Some(ctx(&idle, None).0));
        let key = |vk: u32, extra: usize| {
            let d = KBDLLHOOKSTRUCT { vkCode: vk, scanCode: 0, flags: 0, time: 0, dwExtraInfo: extra };
            unsafe { key_proc(HC_ACTION as i32, WM_KEYDOWN as WPARAM, &d as *const _ as LPARAM) };
        };
        let mouse = |msg: u32, extra: usize| {
            let d = MSLLHOOKSTRUCT { pt: POINT { x: 0, y: 0 }, mouseData: 120 << 16, flags: 0, time: 0, dwExtraInfo: extra };
            unsafe { mouse_proc(HC_ACTION as i32, msg as WPARAM, &d as *const _ as LPARAM) };
        };
        // 自己注入的不算操作，但要记下看到过
        key(0x41, TAG);
        mouse(WM_MOUSEWHEEL, TAG);
        assert!(!idle.touched(), "自己注入的不算");
        let cases: [(&str, &dyn Fn()); 4] = [
            ("按键", &|| key(0x41, 0)),
            ("触摸键盘、语音输入", &|| key(VK_PACKET, 0)),
            ("触摸", &|| mouse(WM_MOUSEMOVE, 0xFF51_5785)),
            ("滚轮", &|| mouse(WM_MOUSEWHEEL, 0)),
        ];
        for (what, f) in cases {
            idle.forget();
            f();
            assert!(idle.touched(), "{what} 应算操作");
            assert_eq!(idle.mouse_ms() < 5000, what == "滚轮", "{what}：只有鼠标算动过鼠标");
        }
        // 鼠标移动：1 像素的抖动不算，50 像素算
        let shift = |by: i32| {
            let mut p = POINT { x: 0, y: 0 };
            unsafe { GetCursorPos(&mut p) };
            let d = MSLLHOOKSTRUCT { pt: POINT { x: p.x + by, y: p.y }, mouseData: 0, flags: 0, time: 0, dwExtraInfo: 0 };
            unsafe { mouse_proc(HC_ACTION as i32, WM_MOUSEMOVE as WPARAM, &d as *const _ as LPARAM) };
        };
        idle.forget();
        shift(1);
        assert!(!idle.touched(), "小抖动不算操作");
        assert_eq!(idle.mouse_ms(), u32::MAX, "小抖动不算动过鼠标");
        shift(50);
        assert!(idle.touched(), "真的移动算操作");
        assert!(idle.mouse_ms() < 5000, "真的移动算动过鼠标");
        // 桌面切换（锁屏回来）当作刚操作过
        idle.forget();
        unsafe { desktop_proc(null_mut(), 0, null_mut(), 0, 0, 0, 0) };
        assert!(idle.touched(), "桌面切换算操作");
        assert_eq!(idle.mouse_ms(), u32::MAX, "桌面切换不算动过鼠标");
        CTX.with(|c| *c.borrow_mut() = None);
    }

    #[test]
    fn cause_of_messages() {
        let r = |no: u32| Request { no, to: "a".into(), at: Instant::now() };
        assert_eq!(cause_of(&Update::Look(r(7))), Cause::Gaze(7));
        assert_eq!(cause_of(&Update::LookEnd), Cause::Forced);
        assert_eq!(cause_of(&Update::Probed(None, 1, None)), Cause::Manual);
        let snap = || Update::Snapshot(Snapshot { layout: crate::layout::Layout::default(), links: HashMap::new(), paused: false });
        assert_eq!(cause_of(&snap()), Cause::Forced);
    }

    #[test]
    fn batch_uses_the_last_snapshot_links() {
        let (a, _ra) = channel();
        let (b, _rb) = channel();
        let mut one = Snapshot { layout: crate::layout::Layout::default(), links: HashMap::new(), paused: false };
        one.links.insert("pc1".into(), a);
        let mut two = Snapshot { layout: crate::layout::Layout::default(), links: HashMap::new(), paused: false };
        two.links.insert("pc2".into(), b);
        let batch = [Update::Snapshot(one), Update::Probed(None, 1, None), Update::Snapshot(two)];
        let links = last_links(&batch).unwrap();
        assert!(links.contains_key("pc2") && !links.contains_key("pc1"), "整批用最后一份快照的链路");
        assert!(last_links(&[Update::LookEnd]).is_none());
    }

    #[test]
    fn elevated_to_normal_counts_as_input() {
        assert!(left_elevated(true, false), "管理员窗口 → 普通窗口");
        assert!(!left_elevated(true, true), "还在管理员窗口");
        assert!(!left_elevated(false, true), "普通 → 管理员");
        assert!(!left_elevated(false, false));
    }

    #[test]
    fn look_flow_second_check_uses_leaving() {
        let mut h = Hints::default();
        let out = look_flow(
            Duration::ZERO,
            true,
            false,
            true,
            |_| 5000,
            || leaving(true, false, false, false, true),
            || panic!("被拒了不该查光标"),
            || "admin".into(),
            |_| panic!("被拒了不该切"),
            &mut h,
        );
        assert!(out.is_none());
        assert_eq!(h.shown(), Some(Blocked::Elevated("admin".into())));

        // 不在 Default 桌面：不切也不提示
        let mut h = Hints::default();
        let out = look_flow(
            Duration::ZERO,
            true,
            false,
            true,
            |_| 5000,
            || leaving(false, false, true, false, false),
            || panic!("不该查光标"),
            || panic!("不该查前台名"),
            |_| panic!("不该切"),
            &mut h,
        );
        assert!(out.is_none());
        assert_eq!(h, Hints::default(), "桌面不行就直接不切，不显示提示");

        // 鼠标被锁：提示 Locked
        let mut h = Hints::default();
        let out = look_flow(
            Duration::ZERO,
            true,
            false,
            true,
            |_| 5000,
            || leaving(false, false, true, false, true),
            || panic!("不该查光标"),
            || "game".into(),
            |_| panic!("不该切"),
            &mut h,
        );
        assert!(out.is_none());
        assert_eq!(h.shown(), Some(Blocked::Locked("game".into())));
    }

    #[test]
    fn look_flow_does_not_query_leaving_off_host() {
        let mut h = Hints::default();
        let out = look_flow(
            Duration::ZERO,
            false,
            false,
            true,
            |on_host| {
                assert!(!on_host, "当前在被控");
                5000
            },
            || panic!("控制别的电脑时不查前台和桌面"),
            || Some((11, 22)),
            || panic!("不该查前台名"),
            |cur| {
                assert_eq!(cur, (11, 22));
                Some(vec![])
            },
            &mut h,
        );
        assert_eq!(out, Some(vec![]));
    }

    #[test]
    fn look_flow_uses_idle_for_host_and_client() {
        // 主控停手 999 毫秒：不切
        let mut h = Hints::default();
        let mut calls = Vec::new();
        let out = look_flow(
            Duration::ZERO,
            true,
            false,
            true,
            |on_host| {
                calls.push(on_host);
                999
            },
            || panic!("停手不够不查前台"),
            || panic!("不该查光标"),
            || panic!("不该查前台名"),
            |_| panic!("不该切"),
            &mut h,
        );
        assert!(out.is_none());
        assert_eq!(calls, vec![true]);
        // 被控用同一个钩子传 false，两次检查都问它
        let out = look_flow(
            Duration::ZERO,
            false,
            false,
            true,
            |on_host| {
                calls.push(on_host);
                5000
            },
            || panic!("控制别的电脑时不查前台"),
            || Some((1, 2)),
            || panic!("不该查前台名"),
            |_| Some(vec![]),
            &mut h,
        );
        assert_eq!(out, Some(vec![]));
        assert_eq!(calls, vec![true, false, false]);
    }

    #[test]
    fn look_flow_stops_on_dropping() {
        let mut h = Hints::default();
        h.manual(Blocked::Locked("game".into()));
        let before = h.clone();
        let out = look_flow(
            Duration::ZERO,
            true,
            true,
            true,
            |_| 5000,
            || panic!("拖内容时不查前台"),
            || panic!("不该查光标"),
            || panic!("不该查前台名"),
            |_| panic!("不该切"),
            &mut h,
        );
        assert!(out.is_none());
        assert_eq!(h, before);
    }

    #[test]
    fn look_flow_stops_when_cursor_fails() {
        let mut h = Hints::default();
        h.manual(Blocked::Locked("game".into()));
        let before = h.clone();
        let out = look_flow(
            Duration::ZERO,
            false,
            false,
            true,
            |_| 5000,
            || panic!("控制别的电脑时不查前台"),
            || None,
            || panic!("不该查前台名"),
            |_| panic!("查不到光标不切"),
            &mut h,
        );
        assert!(out.is_none());
        assert_eq!(h, before, "提示不变");
    }

    #[test]
    fn look_flow_clears_hints_on_success_and_keeps_them_on_none() {
        let mut h = Hints::default();
        h.manual(Blocked::Locked("game".into()));
        h.gaze(Blocked::Elevated("admin".into()));
        // look_at 返回 None：提示不变
        let before = h.clone();
        let out = look_flow(
            Duration::ZERO,
            false,
            false,
            true,
            |_| 5000,
            || panic!("控制别的电脑时不查前台"),
            || Some((1, 2)),
            || panic!("不该查前台名"),
            |_| None,
            &mut h,
        );
        assert!(out.is_none());
        assert_eq!(h, before);
        // 切换成功：全清
        let out = look_flow(
            Duration::ZERO,
            false,
            false,
            true,
            |_| 5000,
            || panic!("控制别的电脑时不查前台"),
            || Some((1, 2)),
            || panic!("不该查前台名"),
            |_| Some(vec![Action::Park]),
            &mut h,
        );
        assert_eq!(out, Some(vec![Action::Park]));
        assert_eq!(h, Hints::default());
    }

    #[test]
    fn look_flow_does_nothing_when_cannot_look() {
        let mut h = Hints::default();
        h.manual(Blocked::Locked("game".into()));
        let before = h.clone();
        let out = look_flow(
            Duration::ZERO,
            true,
            false,
            false,
            |_| panic!("不能切时不查停手"),
            || panic!("不能切时不查前台"),
            || panic!("不能切时不查光标"),
            || panic!("不能切时不查前台名"),
            |_| panic!("不能切时不切"),
            &mut h,
        );
        assert!(out.is_none());
        assert_eq!(h, before, "不显示新提示");
    }

    // ---- look() 的接线：不装钩子，不动光标 ----

    /// 一份上下文。`layout` 有时，主控是 pc2，pc1 在线。
    fn ctx(idle: &Arc<Idle>, layout: Option<crate::layout::Layout>) -> (Ctx, Receiver<ToClient>) {
        let hub = crate::clip::Hub::new(false, std::env::temp_dir().join(format!("joypass-hook-{}", std::process::id())), || {});
        let (tx, rx) = channel();
        let (link, sent) = channel();
        let mut c = Ctx {
            engine: Engine::default(),
            links: HashMap::from([("pc1".to_string(), link)]),
            rx,
            up: Updater { tid: 0, tx },
            drag: Drag::new(hub),
            overlay: null_mut(),
            admin: true,
            active: Active::default(),
            blocked: Why::default(),
            current: Arc::default(),
            idle: idle.clone(),
            moves: Moves::default(),
            hints: Hints::default(),
            elevated: false,
            on_switch: Box::new(|| {}),
        };
        if let Some(l) = layout {
            c.engine.update(l, std::collections::HashSet::from(["pc1".to_string()]), false);
        }
        (c, sent)
    }

    /// 在被控上看回主控：太旧、停手不够都不切；切成功公布的原因带请求编号。
    #[test]
    fn looking_home_from_a_remote_pc() {
        let idle: Arc<Idle> = Arc::default();
        let (mut c, _sent) = ctx(&idle, Some(crate::layout::tests::example()));
        c.engine.look_at("pc1", (5, 5), unsafe { GetTickCount() }).expect("先到 pc1");
        c.current.lock().unwrap().pc = Some("pc1".into());
        let current = c.current.clone();
        CTX.with(|x| *x.borrow_mut() = Some(c));
        let go = |ago: u64| {
            let (cause, f) = look_step(Request { no: 7, to: "pc2".into(), at: Instant::now() - Duration::from_millis(ago) });
            run_ctx(cause, f).expect("有上下文").1.into_iter().map(|x| x.0).collect::<Vec<_>>()
        };
        idle.pretend(900, 900);
        assert_eq!(go(10), [], "停手不够 1 秒");
        // 控制别的电脑时只看钩子的时间：这里一天没操作，系统的时间总比它近
        idle.pretend(86_400_000, 86_400_000);
        assert_eq!(go(320), [], "请求太旧");
        assert_eq!(current.lock().unwrap().seq, 0);
        assert!(matches!(go(10)[..], [Action::Restore(..)]), "应切回主控");
        let cur = current.lock().unwrap().clone();
        assert_eq!((cur.pc, cur.seq, cur.cause), (None, 1, Cause::Gaze(7)));
        // 已经在主控上：再来一次什么也不做
        assert_eq!(go(10), []);
        CTX.with(|x| *x.borrow_mut() = None);
    }

    /// 从主控看过去：真的去查前台和桌面，查到不合适就不切。
    #[test]
    fn looking_away_from_the_host_checks_the_desktop() {
        let idle: Arc<Idle> = Arc::default();
        let (mut c, _sent) = ctx(&idle, Some(crate::layout::tests::example()));
        idle.pretend(86_400_000, 86_400_000);
        // 主控上还要看系统时间：用户正在用电脑时，这里本来就不该切
        let l = unsafe { super::leaving(true) };
        assert_eq!(l.desktop, unsafe { desktop_is_default() });
        let r = Request { no: 1, to: "pc1".into(), at: Instant::now() };
        let acts = look(&mut c, r, unsafe { GetTickCount() }).1;
        if !l.desktop {
            assert_eq!(acts, [], "锁屏时不切");
        }
        assert_eq!(c.engine.active().is_some(), !acts.is_empty());
    }
}
