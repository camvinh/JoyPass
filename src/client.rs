//! 被控端：找到主控、保持连接、执行收到的输入。

use crate::lang::tr;
use crate::tf;
use crate::clip::{run_link, Hub};
use crate::gaze::link::{valid_setup, LookDown, LookUp, Peer, Post, Rate, LOOK_RESEND, LOOK_TIMEOUT, VER};
use crate::gaze::Report;
use crate::layout::Monitor;
use crate::net::{discover, handshake, AUTH_TIME, TIMEOUT};
use crate::net::SecureTx;
use crate::win::lan;
use crate::protocol::{ToClient, ToHost, TCP_PORT};
use std::io;
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{sleep, spawn, JoinHandle};
use std::time::{Duration, Instant};

/// 输入的执行者。真实实现调用 SendInput，测试里只记录。
pub trait Sink: Send {
    fn handle(&mut self, msg: &ToClient);
    /// 连上主控后给一个回话的通道。
    fn attach(&mut self, _out: Sender<ToHost>) {}
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Searching,
    Connected(String),
    Failed(String),
}

pub struct ClientCfg {
    pub id: String,
    pub name: String,
    pub code: String,
    /// 空 = 自动发现
    pub addr: String,
    pub udp_port: u16,
    /// None = 不共用剪贴板
    pub hub: Option<Arc<Hub>>,
    /// None = 不传看屏幕的报告
    pub look: Option<Arc<Post>>,
}

/// 心跳间隔是 0.6 秒，超过这么久没有数据就算停顿
const HITCH: Duration = Duration::from_millis(1000);

struct Shared {
    cfg: ClientCfg,
    stop: AtomicBool,
    stream: Mutex<Option<Arc<TcpStream>>>,
    status: Mutex<Status>,
    on_status: Box<dyn Fn() + Send + Sync>,
    monitors: Box<dyn Fn() -> Vec<Monitor> + Send + Sync>,
}

pub struct Client {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Client {
    pub fn start(
        cfg: ClientCfg,
        monitors: impl Fn() -> Vec<Monitor> + Send + Sync + 'static,
        mut sink: Box<dyn Sink>,
        on_status: impl Fn() + Send + Sync + 'static,
    ) -> Client {
        let shared = Arc::new(Shared {
            cfg,
            stop: AtomicBool::new(false),
            stream: Mutex::new(None),
            status: Mutex::new(Status::Searching),
            on_status: Box::new(on_status),
            monitors: Box::new(monitors),
        });
        let sh = shared.clone();
        let thread = spawn(move || {
            while !sh.stop.load(SeqCst) {
                let t = Instant::now();
                let was = attempt(&sh, sink.as_mut());
                // 用了一阵才断的，马上重连
                for _ in 0..if was && t.elapsed() > Duration::from_secs(5) { 0 } else { 10 } {
                    if !sh.stop.load(SeqCst) {
                        sleep(Duration::from_millis(100));
                    }
                }
            }
        });
        Client { shared, thread: Some(thread) }
    }

    pub fn status(&self) -> Status {
        self.shared.status.lock().unwrap().clone()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shared.stop.store(true, SeqCst);
        if let Some(s) = self.shared.stream.lock().unwrap().take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        // 等线程松开所有按键后再返回
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Shared {
    fn set(&self, s: Status) {
        *self.status.lock().unwrap() = s;
        (self.on_status)();
    }
}

/// 返回是否曾经连上。
fn attempt(sh: &Arc<Shared>, sink: &mut dyn Sink) -> bool {
    let addr = sh.cfg.addr.trim();
    let targets: Vec<SocketAddr> = if addr.is_empty() {
        discover(sh.cfg.udp_port, Duration::from_millis(700))
    } else {
        let r = if addr.contains(':') { addr.to_socket_addrs() } else { (addr, TCP_PORT).to_socket_addrs() };
        match r {
            Ok(a) => a.filter(|a| a.is_ipv4()).collect(),
            Err(_) => {
                sh.set(Status::Failed(tf!("找不到地址 {addr}", addr)));
                return false;
            }
        }
    };
    if targets.is_empty() {
        sh.set(Status::Searching);
        return false;
    }
    let mut last = String::new();
    for t in targets {
        if sh.stop.load(SeqCst) {
            return false;
        }
        match session(sh, t, sink) {
            Ok(()) => {
                sh.set(Status::Searching);
                return true;
            }
            Err(e) => last = e,
        }
    }
    sh.set(Status::Failed(last));
    false
}

/// Ok = 曾经连上过；Err = 没连上及原因。
fn session(sh: &Arc<Shared>, to: SocketAddr, sink: &mut dyn Sink) -> Result<(), String> {
    let ip = to.ip();
    let stream = lan::connect(to, Duration::from_secs(2))
        .map_err(|_| tf!("连不上 {ip}。请确认主控已打开本软件，且防火墙允许它通信", ip))?;
    // 只给键鼠优先，剪贴板的大块数据不抢
    lan::prioritize(&stream);
    let stream = Arc::new(stream);
    *sh.stream.lock().unwrap() = Some(stream.clone());
    if sh.stop.load(SeqCst) {
        return Ok(());
    }
    let keep = stream.clone();
    let end = Instant::now() + AUTH_TIME;
    let (mut tx, mut rx) = handshake(stream, &sh.cfg.code, true, end).map_err(|e| match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => tf!("{ip} 没有响应", ip),
        _ => tf!("{ip} 拒绝了连接。请核对配对码，并确认两边软件版本相同", ip),
    })?;
    let mut last = (sh.monitors)();
    let hello = ToHost::Hello { id: sh.cfg.id.clone(), name: sh.cfg.name.clone(), monitors: last.clone() };
    tx.send(&hello).map_err(|e| e.to_string())?;
    let Ok(ToClient::Welcome { host }) = rx.recv_by::<ToClient>(end) else {
        return Err(tf!("{ip} 没有接受本机", ip));
    };
    let (out, replies) = channel();
    sink.attach(out);
    sink.handle(&ToClient::Welcome { host: host.clone() });
    sh.set(Status::Connected(host.clone()));
    log::info!("已连上主控 {host}");

    let done = Arc::new(AtomicBool::new(false));
    let (done2, sh2) = (done.clone(), sh.clone());
    let pinger = spawn(move || {
        while !done2.load(SeqCst) {
            let now = (sh2.monitors)();
            let msg = if !now.is_empty() && now != last {
                last = now.clone();
                ToHost::Monitors(now)
            } else {
                ToHost::Ping
            };
            if tx.send(&msg).is_err() {
                let _ = keep.shutdown(Shutdown::Both);
                break;
            }
            // 等下一次心跳的同时，回话随到随发。通道只会随会话一起关闭
            let next = Instant::now() + TIMEOUT / 4;
            while let Ok(m) = replies.recv_timeout(next.saturating_duration_since(Instant::now())) {
                if tx.send(&m).is_err() {
                    return;
                }
            }
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                sleep(d);
            }
        }
    });
    let clip = Arc::new(Mutex::new(None));
    if let Some(hub) = sh.cfg.hub.clone() {
        let (sh, done, clip) = (sh.clone(), done.clone(), clip.clone());
        spawn(move || clip_loop(&sh.cfg, &hub, to, &done, &clip));
    }
    let look = Arc::new(Mutex::new(None));
    let session = sh.cfg.look.as_ref().map(|p| p.new_session());
    if let (Some(post), Some(session)) = (sh.cfg.look.clone(), session) {
        let (sh, done, look) = (sh.clone(), done.clone(), look.clone());
        spawn(move || look_loop(&sh.cfg, &post, to, &done, &look, session));
    }
    let mut noted: Option<Instant> = None;
    let why = loop {
        let (mut stalled, mut late) = (None, Duration::ZERO);
        let r = rx.recv_alive::<ToClient>(&mut |d| {
            late = d;
            // 主控每 0.6 秒发一次心跳。安静太久就先松开所有键，但保住连接，等它恢复
            if d >= TIMEOUT && stalled.is_none() {
                sink.handle(&ToClient::ReleaseAll);
                sh.set(Status::Failed(tr("主控暂时没有响应，正在等它恢复").into()));
            }
            if d >= TIMEOUT {
                stalled = Some(d);
            }
            !sh.stop.load(SeqCst)
        });
        if let Some(d) = stalled.filter(|_| matches!(r, Ok(Some(_)))) {
            log::warn!("主控停顿了 {:.1} 秒，已恢复，没有断开。内存占用 {}%", d.as_secs_f32(), crate::win::memory_load());
            sh.set(Status::Connected(host.clone()));
        } else if late >= HITCH && r.is_ok() && noted.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
            // 短停顿不影响连接，但用起来就是“卡一下”。限量记下，方便查原因
            noted = Some(Instant::now());
            log::info!("主控的数据晚到了 {:.1} 秒", late.as_secs_f32());
        }
        match r {
            Ok(Some(msg)) if !sh.stop.load(SeqCst) => sink.handle(&msg),
            Ok(_) => break "本机停止".into(), // 只进日志
            Err(e) => break e.to_string(),
        }
    };
    log::info!("与主控断开：{why}，内存占用 {}%", crate::win::memory_load());
    // 断线时必须松开所有键，否则这台电脑会一直以为键还按着
    sink.handle(&ToClient::ReleaseAll);
    done.store(true, SeqCst);
    if let Some(s) = clip.lock().unwrap().take() {
        let _ = s.shutdown(Shutdown::Both);
    }
    if let Some(s) = look.lock().unwrap().take() {
        let _ = s.shutdown(Shutdown::Both);
    }
    if let (Some(post), Some(session)) = (&sh.cfg.look, session) {
        post.offline(session);
    }
    if let Some(s) = sh.stream.lock().unwrap().take() {
        let _ = s.shutdown(Shutdown::Both);
    }
    let _ = pinger.join();
    Ok(())
}

/// 键鼠连接在线期间，保持一条剪贴板连接。
fn clip_loop(cfg: &ClientCfg, hub: &Arc<Hub>, to: SocketAddr, done: &AtomicBool, slot: &Mutex<Option<Arc<TcpStream>>>) {
    let mut wait = 0;
    while !done.load(SeqCst) {
        if wait > 0 || !hub.on() {
            wait -= (wait > 0) as u32;
            sleep(Duration::from_millis(200));
            continue;
        }
        wait = 10;
        let Ok(s) = lan::connect(to, Duration::from_secs(2)) else { continue };
        let s = Arc::new(s);
        *slot.lock().unwrap() = Some(s.clone());
        // 先登记再看停止标志：会话结束时要么看到登记并关掉它，要么这里看到标志
        if done.load(SeqCst) {
            return;
        }
        let Ok((mut tx, rx)) = handshake(s.clone(), &cfg.code, true, Instant::now() + AUTH_TIME) else { continue };
        if tx.send(&ToHost::Clip { id: cfg.id.clone() }).is_ok() {
            run_link(hub, "host", true, s, tx, rx);
        }
    }
}

const LOOK_RETRY: Duration = Duration::from_secs(2);
const LOOK_OLD_RETRY: Duration = Duration::from_secs(60);
/// 主控较旧时每试一次，它的日志就多一行，所以越试越少，最少每小时一次。
const LOOK_OLD_MAX: Duration = Duration::from_secs(3600);
/// 两次发送至少隔这么久，中间的变化合并为最新值。
const LOOK_GAP: Duration = Duration::from_millis(100);

/// 键鼠连接在线期间，保持一条传看屏幕报告的连接。
fn look_loop(cfg: &ClientCfg, post: &Arc<Post>, to: SocketAddr, done: &AtomicBool, slot: &Mutex<Option<Arc<TcpStream>>>, session: u64) {
    let mut streak = 0u32;
    let mut wait = Duration::ZERO;
    let mut old = LOOK_OLD_RETRY;
    while wait_done(done, wait) {
        wait = look_once(cfg, post, to, done, slot, &mut streak, session);
        if post.peer() == Peer::Old {
            wait = old;
            old = (old * 2).min(LOOK_OLD_MAX);
        } else {
            old = LOOK_OLD_RETRY;
        }
    }
}

/// 关掉这条看屏幕连接并清空登记。
fn close_stream(slot: &Mutex<Option<Arc<TcpStream>>>, s: &Arc<TcpStream>) {
    let _ = s.shutdown(Shutdown::Both);
    let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().is_some_and(|x| Arc::ptr_eq(x, s)) {
        *g = None;
    }
}

/// 连一次看屏幕连接。返回下一次连接前要等多久。
fn look_once(cfg: &ClientCfg, post: &Arc<Post>, to: SocketAddr, done: &AtomicBool, slot: &Mutex<Option<Arc<TcpStream>>>, streak: &mut u32, session: u64) -> Duration {
    let Ok(s) = lan::connect(to, Duration::from_secs(2)) else {
        *streak = 0;
        return LOOK_RETRY;
    };
    let s = Arc::new(s);
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(s.clone());
    // 先登记再看停止标志：会话结束时要么看到登记并关掉它，要么这里看到标志
    if done.load(SeqCst) {
        close_stream(slot, &s);
        return LOOK_RETRY;
    }
    let Ok((mut tx, mut rx)) = handshake(s.clone(), &cfg.code, true, Instant::now() + AUTH_TIME) else {
        *streak = 0;
        close_stream(slot, &s);
        return LOOK_RETRY;
    };
    let _ = s.set_write_timeout(Some(LOOK_TIMEOUT));
    if tx.send(&ToHost::Look { id: cfg.id.clone(), ver: VER }).is_err() {
        *streak = 0;
        close_stream(slot, &s);
        return LOOK_RETRY;
    }
    if done.load(SeqCst) {
        *streak = 0;
        close_stream(slot, &s);
        return LOOK_RETRY;
    }
    let Some(gen) = post.new_conn(session) else {
        close_stream(slot, &s);
        return LOOK_RETRY;
    };
    let (ver, on, pcs) = match rx.recv_by::<LookDown>(Instant::now() + LOOK_TIMEOUT) {
        Ok(LookDown::Setup { ver, on, pcs }) if valid_setup(&pcs) => (ver, on, pcs),
        Ok(_) => {
            *streak = 0;
            close_stream(slot, &s);
            return LOOK_RETRY;
        }
        Err(e) => {
            close_stream(slot, &s);
            return old_or_retry(&e, streak, post, gen, done);
        }
    };
    *streak = 0;
    if !post.got_setup(gen, ver, on, pcs) {
        close_stream(slot, &s);
        return LOOK_RETRY;
    }
    let (wake, out) = channel();
    post.set_wake(gen, wake);
    let writer = {
        let (post, stream) = (post.clone(), s.clone());
        spawn(move || look_writer(tx, &post, gen, &stream, out))
    };
    let mut rate = Rate::new();
    loop {
        if done.load(SeqCst) || !post.alive(gen) {
            break;
        }
        match rx.recv_by::<LookDown>(Instant::now() + LOOK_TIMEOUT) {
            Ok(LookDown::Setup { ver, on, pcs }) => {
                if !rate.hit() || !valid_setup(&pcs) {
                    break;
                }
                post.got_setup(gen, ver, on, pcs);
            }
            Ok(LookDown::Cue) => {
                if !rate.hit() {
                    break;
                }
                post.cue(gen);
            }
            Ok(LookDown::Ping) => {
                if !rate.hit() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    close_stream(slot, &s);
    post.disconnected(gen);
    let _ = writer.join();
    LOOK_RETRY
}

/// 报告有变化马上发（两次发送至少隔 `LOOK_GAP`）；没变化每秒重发一次。
fn look_writer(mut tx: SecureTx, post: &Arc<Post>, gen: u64, stream: &Arc<TcpStream>, wake: Receiver<()>) {
    let mut sent: Option<(Report, Instant)> = None;
    loop {
        let Some(latest) = post.latest(gen) else { return };
        let now = Instant::now();
        let gap = sent.as_ref().is_none_or(|(_, t)| now.saturating_duration_since(*t) >= LOOK_GAP);
        let changed = sent.as_ref().is_none_or(|(r, _)| r != &latest);
        let due = sent.as_ref().is_none_or(|(_, t)| now.saturating_duration_since(*t) >= LOOK_RESEND);
        if gap && (changed || due) {
            if tx.send(&LookUp::Report(latest.clone())).is_err() {
                break;
            }
            sent = Some((latest.clone(), now));
        }
        let wait = match &sent {
            None => Duration::ZERO,
            Some((r, t)) => {
                let resend = LOOK_RESEND.saturating_sub(t.elapsed());
                if r != &latest {
                    // 变化被限速挡住，到点马上补发最新的一份
                    resend.min(LOOK_GAP.saturating_sub(t.elapsed()))
                } else {
                    resend
                }
            }
        };
        match wake.recv_timeout(wait.max(Duration::from_millis(1))) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

/// 发出 Look 后被对方关掉：连续两次就是旧主控。超时、连不上、握手失败都清零。
fn old_or_retry(e: &io::Error, streak: &mut u32, post: &Arc<Post>, gen: u64, done: &AtomicBool) -> Duration {
    use io::ErrorKind::*;
    match e.kind() {
        UnexpectedEof | ConnectionReset | ConnectionAborted | BrokenPipe | NotConnected => {
            if done.load(SeqCst) {
                *streak = 0;
                return LOOK_RETRY;
            }
            *streak += 1;
            if *streak >= 2 {
                post.old(gen);
                return LOOK_OLD_RETRY;
            }
        }
        _ => *streak = 0,
    }
    LOOK_RETRY
}

/// 等一会儿再试，期间随时可以被停止。返回 false = 已经停止。
fn wait_done(done: &AtomicBool, d: Duration) -> bool {
    let end = Instant::now() + d;
    loop {
        if done.load(SeqCst) {
            return false;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        sleep(left.min(Duration::from_millis(50)));
    }
}
