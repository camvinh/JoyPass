//! 跨屏拖动。
//!
//! 离开时：在光标下放一个几乎透明的接收窗口，正在进行的拖动会把数据对象交给它；
//! 读出内容后松开左键，原来的拖动就地作废，来源软件什么都不会丢。
//! 进入时：在光标下放一个小窗口，按下左键，用同一份内容重新开始一次系统拖动。
//!
//! 每次操作用一个新线程，因为系统的拖动过程会一直占住线程。
//!
//! 和 Windows 拖放打交道的部分在 `drag_ole`；以管理员身份运行时它在小进程里，见 `helper`。

use crate::lang::tr;
use crate::tf;
use super::drag_ole::{self as ole, Mouse, Ride};
use super::helper::{Keeper, Tell, Worker};
use crate::clip::Hub;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::thread::{sleep, spawn};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// 内容在路上时最多等多久才开始拖动
const START_WAIT: Duration = Duration::from_secs(60);
/// 兜底：正常情况下，传输停滞会先报错
const DROP_WAIT: Duration = Duration::from_secs(900);

pub struct Drag {
    hub: Arc<Hub>,
    /// 从进入到完全结束（包括松手后等文件）都留在这里，随时可以撤销
    cur: Mutex<Option<Arc<Session>>>,
    /// 以管理员身份运行时才有
    keeper: Option<Keeper>,
}

/// 本软件按住的左键数，退出前要等它归零
static HELD: AtomicUsize = AtomicUsize::new(0);

pub(super) struct Session {
    cancel: AtomicBool,
    /// 系统拖动已经开始
    started: AtomicBool,
    /// 文件已经传好，可以放下
    ready: AtomicBool,
    /// 用户已经松手，在等文件
    dropping: AtomicBool,
    /// 现在可以放下。此外任何原因的左键抬起都当作撤销，绝不放下残缺的文件
    commit: AtomicBool,
    /// 已经放下。目标软件可能还在处理（例如弹窗询问），此时用户要能点击
    dropped: AtomicBool,
    /// 系统拖动结束
    over: AtomicBool,
    /// 左键是不是由本会话按着。按下和松开都在锁内进行，保证恰好松一次
    held: Mutex<bool>,
    /// 按下或松开左键
    left: fn(bool) -> bool,
    /// 拖动在小进程里时，撤销和放下要告诉它
    far: Mutex<Option<Tell>>,
}

impl Session {
    pub(super) fn new(left: fn(bool) -> bool) -> Arc<Session> {
        let no = AtomicBool::default;
        Arc::new(Session { cancel: no(), started: no(), ready: no(), dropping: no(), commit: no(), dropped: no(), over: no(), held: Mutex::new(false), left, far: Mutex::new(None) })
    }

    /// 从现在起在小进程里进行。之前就撤销了的，也要告诉它。
    pub(super) fn go_far(&self, t: Tell) {
        *self.far.lock().unwrap() = Some(t);
    }

    pub(super) fn tell_cancel(&self) {
        if let Some(t) = &*self.far.lock().unwrap() {
            t.cancel();
        }
    }

    /// 允许或不许放下。小进程没有及时确认时返回 false，此时不能松开左键。
    pub(super) fn set_commit(&self, on: bool) -> bool {
        self.commit.store(on, SeqCst);
        // 不能占着锁等：钩子线程也要用它
        let far = self.far.lock().unwrap().clone();
        let Some(t) = far else { return true };
        match t.commit(on).recv_timeout(Duration::from_secs(1)) {
            Ok(()) => true,
            Err(RecvTimeoutError::Disconnected) => false,
            Err(RecvTimeoutError::Timeout) => {
                // 它卡住了。只撤销不够：它恢复时可能先看到“可以放下”，再看到左键松开
                t.kill();
                false
            }
        }
    }

    pub(super) fn was_dropped(&self) -> bool {
        self.dropped.load(SeqCst)
    }

    pub(super) fn alive(&self) -> bool {
        !self.cancel.load(SeqCst)
    }

    /// 按下左键。已撤销时不按。
    fn press(&self) -> bool {
        let mut h = self.held.lock().unwrap();
        // 撤销方先置标志再来拿锁：要么这里看到标志，要么对方看到 held
        if !self.alive() || !(self.left)(true) {
            return false;
        }
        *h = true;
        HELD.fetch_add(1, SeqCst);
        true
    }

    /// 松开左键。锁屏或 UAC 桌面上会失败，返回 false。
    fn release(&self) -> bool {
        let mut h = self.held.lock().unwrap();
        if *h && (self.left)(false) {
            *h = false;
            HELD.fetch_sub(1, SeqCst);
        }
        !*h
    }

    /// 一直试到松开为止。
    fn release_sure(&self) {
        while !self.release() {
            sleep(Duration::from_millis(100));
        }
    }

    /// 可在钩子线程调用，不会等待。
    /// 不能在那里直接松键：按键的线程持锁等钩子放行，钩子再等锁就会互相等到系统超时。
    pub(super) fn stop(self: &Arc<Self>) {
        self.cancel.store(true, SeqCst);
        self.tell_cancel();
        let s = self.clone();
        spawn(move || s.release_sure());
    }
}

impl Drag {
    pub fn new(hub: Arc<Hub>) -> Arc<Drag> {
        Arc::new(Drag { hub, cur: Mutex::new(None), keeper: None })
    }

    /// 拖放在普通权限的小进程里做。
    pub fn with_helper(hub: Arc<Hub>) -> Arc<Drag> {
        Arc::new(Drag { hub, cur: Mutex::new(None), keeper: Some(Keeper::start()) })
    }

    pub fn helper_ready(&self) -> bool {
        self.helper().is_some()
    }

    fn helper(&self) -> Option<Arc<Worker>> {
        self.keeper.as_ref()?.get()
    }

    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// 光标处是不是正在拖内容。是就读出内容、结束原来的拖动，并答复内容编号。
    pub fn probe(self: &Arc<Self>, reply: impl FnOnce(Option<u64>) + Send + 'static) {
        let me = self.clone();
        spawn(move || {
            let dir = me.hub.dir().to_path_buf();
            if !me.hub.on() {
                return reply(None);
            }
            let far = me.helper();
            if let Some(h) = &far {
                if let Some(r) = h.catch(dir.clone()) {
                    return reply(me.hub.publish_drag_as(r, h.door()));
                }
                // 从管理员窗口拖出来的，小进程收不到，再由主进程试一次。
                // 前台不一定是来源：从后面的窗口直接拖文件时，它不会到前台来
                if !super::is_admin() || super::foreground_is_mine() || !super::foreground_is_elevated() {
                    return reply(None);
                }
            }
            let raw = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ole::catch(dir, me.hub.door().clone(), &Here))).unwrap_or(None);
            reply(raw.and_then(|r| me.hub.publish_drag(r)));
        });
    }

    /// 用内容 `id` 在光标处开始拖动。
    pub fn enter(self: &Arc<Self>, id: u64) {
        let s = Session::new(super::inject::left);
        let old = self.cur.lock().unwrap().replace(s.clone());
        if let Some(o) = &old {
            o.stop();
        }
        let me = self.clone();
        spawn(move || {
            // 两个系统拖动不能重叠
            // 但上一次放下后，目标软件可能一直停在询问窗口，不能无限等；左键没松开时则必须等
            let end = Instant::now() + Duration::from_secs(5);
            while old.as_ref().is_some_and(|o| !o.over.load(SeqCst) && (Instant::now() < end || *o.held.lock().unwrap())) && s.alive() {
                sleep(Duration::from_millis(2));
            }
            let done = Finish { drag: me.clone(), s: s.clone() };
            if let Err(e) = carry(&me, id, &s, done) {
                me.hub.note(tf!("拖动没有完成：{e}", e));
            }
        });
    }

    /// 撤销，不放下。没有在拖动时返回 false。
    pub fn leave(&self) -> bool {
        let s = self.cur.lock().unwrap().take_if(|s| !s.dropped.load(SeqCst));
        if let Some(s) = &s {
            s.stop();
        }
        s.is_some()
    }

    /// 退出前调用：撤销，并等左键松开。
    pub fn shutdown(&self) {
        self.leave();
        let end = Instant::now() + Duration::from_millis(500);
        while HELD.load(SeqCst) > 0 && Instant::now() < end {
            sleep(Duration::from_millis(5));
        }
    }

    /// 用户已松手，正在等文件传完。这期间的点击要忽略。
    pub fn dropping(&self) -> bool {
        self.cur.lock().unwrap().as_ref().is_some_and(|s| s.alive() && s.dropping.load(SeqCst) && !s.dropped.load(SeqCst))
    }

    /// 用户松手：等内容到齐，在松手的位置放下。没有在拖动时返回 false。
    pub fn drop_here(&self) -> bool {
        let Some(s) = self.cur.lock().unwrap().clone() else { return false };
        if s.dropped.load(SeqCst) {
            return false;
        }
        if s.dropping.swap(true, SeqCst) {
            return true;
        }
        let at = cursor();
        let hub = self.hub.clone();
        spawn(move || {
            let end = Instant::now() + DROP_WAIT;
            // 锁屏或 UAC 桌面上动不了光标，等回来再放
            while !(s.started.load(SeqCst) && s.ready.load(SeqCst) && super::inject::move_to(cursor().x, cursor().y)) {
                if s.over.load(SeqCst) || !s.alive() {
                    return;
                }
                if Instant::now() > end {
                    hub.note(tr("拖动的文件太久没有传完，已取消").into());
                    return s.stop();
                }
                sleep(Duration::from_millis(3));
            }
            // 等待期间用户可能移走了光标：锁在松手处放下，再还给用户
            let now = cursor();
            let _pass = Pass::new(at);
            super::inject::move_to(at.x, at.y);
            unsafe {
                let _ = ClipCursor(Some(&RECT { left: at.x - 1, top: at.y - 1, right: at.x + 2, bottom: at.y + 2 }));
            }
            // 让目标窗口先看到光标移到这里，系统才知道放给谁
            nudge();
            sleep(Duration::from_millis(40));
            if !s.set_commit(true) {
                // 拖动已经结束，或小进程断开了。要提示的话，由 `carry` 提示
                s.stop();
            } else if !s.release() {
                // 恰好这时锁屏：之后光标不知在哪，不能再放
                hub.note(tr("放下时屏幕被锁定，请重新拖动").into());
                s.set_commit(false);
                s.stop();
            }
            // 目标软件反应慢时，光标要留在原处等它接收
            let end = Instant::now() + Duration::from_secs(2);
            while !s.over.load(SeqCst) && !s.dropped.load(SeqCst) && s.alive() && Instant::now() < end {
                sleep(Duration::from_millis(2));
            }
            unsafe {
                let _ = ClipCursor(None);
            }
            if (now.x - at.x).abs() + (now.y - at.y).abs() > 3 {
                super::inject::move_to(now.x, now.y);
            }
        });
        true
    }
}

/// 主控控制别的电脑时，屏幕正中有一个隐藏光标用的小窗口。放下的位置恰好在那里时，让它暂时不挡。
struct Pass(Option<HWND>);
impl Pass {
    fn new(at: POINT) -> Pass {
        unsafe {
            let h = WindowFromPoint(at);
            let mut name = [0u16; 32];
            let n = GetClassNameW(h, &mut name) as usize;
            if String::from_utf16_lossy(&name[..n]) != "JoyPassOverlay" {
                return Pass(None);
            }
            SetWindowLongPtrW(h, GWL_EXSTYLE, GetWindowLongPtrW(h, GWL_EXSTYLE) | WS_EX_TRANSPARENT.0 as isize);
            Pass(Some(h))
        }
    }
}
impl Drop for Pass {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            unsafe { SetWindowLongPtrW(h, GWL_EXSTYLE, GetWindowLongPtrW(h, GWL_EXSTYLE) & !(WS_EX_TRANSPARENT.0 as isize)) };
        }
    }
}

/// 主进程自己的鼠标。
struct Here;
impl Mouse for Here {
    fn nudge(&self) {
        nudge();
    }
    fn left_up(&self) -> bool {
        super::inject::left(false)
    }
}

/// 主进程一侧的一次拖动。拖动在小进程里时，它的请求也落到这里。
pub(super) struct Near {
    s: Arc<Session>,
    done: Mutex<Option<Finish>>,
}
impl Near {
    pub(super) fn session(&self) -> &Arc<Session> {
        &self.s
    }
}
impl Ride for Near {
    fn nudge(&self) {
        nudge();
    }
    fn alive(&self) -> bool {
        self.s.alive()
    }
    fn commit(&self) -> bool {
        self.s.commit.load(SeqCst)
    }
    fn started(&self) {
        self.s.started.store(true, SeqCst);
    }
    fn dropped(&self) {
        self.s.dropped.store(true, SeqCst);
    }
    fn press(&self) -> bool {
        // 占着锁按：结束以后再按，就没有人来松开了
        let d = self.done.lock().unwrap();
        d.is_some() && self.s.press()
    }
    fn finish(&self) {
        // 先取出来再放掉：放掉时要松开左键，不能占着锁
        let d = self.done.lock().unwrap().take();
        drop(d);
    }
}

/// 不论怎样离开，都松开左键并注销会话。
struct Finish {
    drag: Arc<Drag>,
    s: Arc<Session>,
}
impl Drop for Finish {
    fn drop(&mut self) {
        if self.s.release() {
            self.s.over.store(true, SeqCst);
        } else {
            let s = self.s.clone();
            spawn(move || {
                s.release_sure();
                s.over.store(true, SeqCst);
            });
        }
        let mut c = self.drag.cur.lock().unwrap();
        if c.as_ref().is_some_and(|c| Arc::ptr_eq(c, &self.s)) {
            *c = None;
        }
    }
}

fn cursor() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

/// 原地动一下，触发一次移动事件。
fn nudge() {
    super::inject::jiggle();
}

fn carry(me: &Arc<Drag>, id: u64, s: &Arc<Session>, done: Finish) -> std::io::Result<()> {
    let hub = &me.hub;
    let c = match hub.drag_content(id, START_WAIT, &|| s.alive()) {
        Ok(c) => c,
        // 取内容失败的具体原因已由取的一方提示
        Err(_) if !s.alive() || hub.status().1.is_some() => return Ok(()),
        Err(e) => return Err(e),
    };
    // 小文件给真实路径，任何软件都能接收；松手后等传完才放下。大文件边放边传
    let mut paths = c.own_paths().filter(|p| !p.is_empty());
    if paths.is_none() && !c.meta.files.is_empty() && hub.fits(&c) {
        let (root, top) = hub.prepare(&c)?;
        paths = Some(top);
        let (hub, c, s) = (hub.clone(), c.clone(), s.clone());
        spawn(move || {
            // 传到一半被带去别的电脑时停下
            match hub.fill(&c, &root, &|| s.alive() && !s.over.load(SeqCst)) {
                Ok(()) => s.ready.store(true, SeqCst),
                Err(e) if s.alive() && !s.over.load(SeqCst) => {
                    hub.note(tf!("拖动的文件没有传完：{e}", e));
                    s.stop();
                }
                Err(_) => {}
            }
            hub.idle();
        });
    } else {
        s.ready.store(true, SeqCst);
    }

    let near = Near { s: s.clone(), done: Mutex::new(Some(done)) };
    match me.helper() {
        Some(h) => h.carry(c, paths, near),
        None => ole::carry(c, paths, Arc::new(near)),
    }
}

#[cfg(test)]
impl Session {
    pub(super) fn has_started(&self) -> bool {
        self.started.load(SeqCst)
    }
}

#[cfg(test)]
impl Near {
    pub(super) fn test(s: Arc<Session>) -> Near {
        let drag = Arc::new(Drag { hub: Hub::new(false, std::env::temp_dir().join("mc-none"), || {}), cur: Mutex::new(Some(s.clone())), keeper: None });
        Near { done: Mutex::new(Some(Finish { drag, s: s.clone() })), s }
    }
}
