//! 主控端：接受被控电脑连接，维护布局和在线状态。

use crate::clip::{run_link, Hub};
use crate::gaze::link::{Desk, LookDown, LookUp, Rate, LOOK_PING, LOOK_TIMEOUT};
use crate::layout::{Layout, Monitor};
use crate::net::{answer_discovery, handshake, SecureRx, SecureTx, AUTH_TIME, TIMEOUT};
use crate::win::lan;
use crate::protocol::{valid_monitors, ToClient, ToHost, MAX_MACHINES};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{sleep, spawn, JoinHandle};
use std::time::{Duration, Instant};

/// 尚未通过验证的连接数上限。已验证的不占名额。
const MAX_PENDING: usize = 64;
const MAX_PENDING_PER_IP: usize = 4;

/// 某一时刻的完整状态，交给键鼠钩子线程使用。
#[derive(Clone, Default)]
pub struct Snapshot {
    pub layout: Layout,
    pub links: HashMap<String, Sender<ToClient>>,
    pub paused: bool,
}

/// 一台电脑安静这么久，就先把键鼠还给本机
const GONE: Duration = Duration::from_secs(5);

struct Conn {
    no: usize,
    tx: Sender<ToClient>,
    stream: Arc<TcpStream>,
    /// 暂时没有响应
    quiet: bool,
}

struct State {
    layout: Layout,
    conns: HashMap<String, Conn>,
    /// 各台电脑的剪贴板连接
    clips: HashMap<String, Arc<TcpStream>>,
    /// 各台电脑的看屏幕连接
    looks: HashMap<String, Arc<TcpStream>>,
    paused: bool,
}

pub struct HostCfg {
    pub id: String,
    pub name: String,
    pub code: String,
    pub layout: Layout,
    pub bind: SocketAddr,
    /// None = 不响应自动发现
    pub udp_port: Option<u16>,
    /// None = 不共用剪贴板
    pub hub: Option<Arc<Hub>>,
    /// 被控对 DragProbe 的答复：(哪台, 问话编号, 内容编号)
    pub on_drag: Option<DragReply>,
    /// None = 不接收看屏幕的报告
    pub look: Option<Arc<Desk>>,
}

pub type DragReply = Box<dyn Fn(&str, u32, Option<u64>) + Send + Sync>;

struct Shared {
    id: String,
    name: String,
    code: String,
    hub: Option<Arc<Hub>>,
    on_drag: Option<DragReply>,
    look: Option<Arc<Desk>>,
    state: Mutex<State>,
    on_change: Box<dyn Fn(Snapshot) + Send + Sync>,
    monitors: Box<dyn Fn() -> Vec<Monitor> + Send + Sync>,
    stop: AtomicBool,
    pending: Mutex<HashMap<IpAddr, usize>>,
    next_no: AtomicUsize,
}

pub struct Host {
    shared: Arc<Shared>,
    pub addr: SocketAddr,
    pub discovery_ok: bool,
    /// 占用端口的线程；停止时要等它们退出，端口才能马上再用
    threads: Vec<JoinHandle<()>>,
}

impl Host {
    /// `on_change` 在每次状态变化时调用，调用顺序与变化顺序一致。
    pub fn start(
        cfg: HostCfg,
        monitors: impl Fn() -> Vec<Monitor> + Send + Sync + 'static,
        on_change: impl Fn(Snapshot) + Send + Sync + 'static,
    ) -> io::Result<Host> {
        let listener = TcpListener::bind(cfg.bind)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;

        // 主控必须是 0 号。换过主控的旧布局在这里纠正。
        let mut layout = cfg.layout;
        if let Some(i) = layout.index(&cfg.id) {
            layout.machines.swap(0, i);
            layout.upsert(&cfg.id, &cfg.name, monitors());
        } else {
            // 本机那一条读不出来或还没有，不能连累其他电脑的位置
            layout.insert_first(&cfg.id, &cfg.name, monitors());
        }

        let shared = Arc::new(Shared {
            id: cfg.id,
            name: cfg.name,
            code: cfg.code,
            hub: cfg.hub,
            on_drag: cfg.on_drag,
            look: cfg.look,
            state: Mutex::new(State { layout, conns: HashMap::new(), clips: HashMap::new(), looks: HashMap::new(), paused: false }),
            on_change: Box::new(on_change),
            monitors: Box::new(monitors),
            stop: AtomicBool::new(false),
            pending: Mutex::new(HashMap::new()),
            next_no: AtomicUsize::new(0),
        });
        shared.change(|_| {});

        let udp = cfg.udp_port.and_then(|p| UdpSocket::bind((cfg.bind.ip(), p)).ok());
        let mut threads = Vec::new();
        let discovery_ok = udp.is_some() || cfg.udp_port.is_none();
        if let Some(u) = udp {
            let sh = shared.clone();
            let _ = u.set_read_timeout(Some(Duration::from_millis(100)));
            threads.push(spawn(move || {
                while !sh.stop.load(SeqCst) {
                    answer_discovery(&u, addr.port());
                }
            }));
        }

        let sh = shared.clone();
        threads.push(spawn(move || accept_loop(listener, sh)));

        let sh = shared.clone();
        spawn(move || {
            while !sh.stop.load(SeqCst) {
                sleep(Duration::from_secs(2));
                let ms = (sh.monitors)();
                let changed = !ms.is_empty() && sh.lock().layout.machines[0].monitors != ms;
                if changed && !sh.stop.load(SeqCst) {
                    sh.change(|s| s.layout.upsert(&sh.id, &sh.name, ms));
                }
            }
        });

        Ok(Host { shared, addr, discovery_ok, threads })
    }

    /// 当前布局和每台电脑是否在线。
    pub fn view(&self) -> (Layout, Vec<bool>) {
        let s = self.shared.lock();
        let on = s.layout.machines.iter().enumerate().map(|(i, m)| i == 0 || s.conns.get(&m.id).is_some_and(|c| !c.quiet)).collect();
        (s.layout.clone(), on)
    }

    pub fn paused(&self) -> bool {
        self.shared.lock().paused
    }

    pub fn set_paused(&self, p: bool) {
        self.shared.change(|s| s.paused = p);
    }

    /// 移动一台电脑并吸附。
    pub fn place(&self, id: &str, ox: f64, oy: f64) {
        self.shared.change(|s| {
            if let Some(i) = s.layout.index(id).filter(|i| *i != 0) {
                s.layout.place(i, ox, oy);
            }
        });
    }

    /// 从布局删除一台离线电脑。
    pub fn remove(&self, id: &str) {
        self.shared.change(|s| {
            if !s.conns.contains_key(id) && id != self.shared.id {
                s.layout.machines.retain(|m| m.id != id);
            }
        });
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.shared.stop.store(true, SeqCst);
        {
            let s = self.shared.lock();
            for c in s.conns.values().map(|c| &c.stream).chain(s.clips.values()).chain(s.looks.values()) {
                let _ = c.shutdown(Shutdown::Both);
            }
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl State {
    fn close_clip(&mut self, id: &str) {
        if let Some(c) = self.clips.remove(id) {
            let _ = c.shutdown(Shutdown::Both);
        }
    }

    fn close_look(&mut self, id: &str) {
        if let Some(c) = self.looks.remove(id) {
            let _ = c.shutdown(Shutdown::Both);
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_quiet(&self, id: &str, no: usize, quiet: bool) {
        let mut s = self.lock();
        if self.stop.load(SeqCst) {
            return;
        }
        let Some(c) = s.conns.get_mut(id).filter(|c| c.no == no) else { return };
        if !quiet {
            // 停顿前发出的按键可能刚刚才到，而抬起已经不会再发
            let _ = c.tx.send(ToClient::ReleaseAll);
        }
        c.quiet = quiet;
        // 持 State 锁通知看屏幕那边，免得和新的连接抢顺序
        if let Some(d) = &self.look {
            d.set_quiet(id, no, quiet);
        }
        (self.on_change)(snapshot(&s));
    }

    fn change(&self, f: impl FnOnce(&mut State)) {
        let mut s = self.lock();
        // 停止后不再通知，以免旧状态覆盖新主控写的配置
        if self.stop.load(SeqCst) {
            return;
        }
        f(&mut s);
        // 持锁通知，保证快照不会乱序
        (self.on_change)(snapshot(&s));
    }
}

fn snapshot(s: &State) -> Snapshot {
    Snapshot {
        layout: s.layout.clone(),
        links: s.conns.iter().filter(|(_, c)| !c.quiet).map(|(k, c)| (k.clone(), c.tx.clone())).collect(),
        paused: s.paused,
    }
}

fn accept_loop(l: TcpListener, sh: Arc<Shared>) {
    while !sh.stop.load(SeqCst) {
        match l.accept() {
            Ok((s, from)) => {
                let Some(slot) = Slot::take(&sh, from.ip()) else { continue };
                let sh = sh.clone();
                spawn(move || {
                    let _ = s.set_nonblocking(false);
                    if let Err(e) = serve(Arc::new(s), &sh, slot) {
                        note_end(from.ip(), e.to_string());
                    }
                });
            }
            Err(_) => sleep(Duration::from_millis(50)),
        }
    }
}

/// 最近记过的“连接结束”：哪台、原因、何时。
type Ended = Vec<(IpAddr, String, Instant)>;

/// 记一行“连接结束”。同一台、同样的原因一分钟只记一次：反复连接不能把有用的日志冲掉。
fn note_end(ip: IpAddr, why: String) {
    static LAST: Mutex<Ended> = Mutex::new(Vec::new());
    if worth_noting(&mut LAST.lock().unwrap_or_else(|e| e.into_inner()), ip, &why, Instant::now()) {
        log::info!("与 {ip} 的一条连接结束: {why}");
    }
}

fn worth_noting(last: &mut Ended, ip: IpAddr, why: &str, now: Instant) -> bool {
    last.retain(|x| now.saturating_duration_since(x.2) < Duration::from_secs(60));
    if last.iter().any(|x| x.0 == ip && x.1 == why) {
        return false;
    }
    if last.len() >= 64 {
        last.remove(0);
    }
    last.push((ip, why.to_string(), now));
    true
}

/// 未验证连接的名额，离开作用域自动归还（包括 panic）。
struct Slot(Arc<Shared>, IpAddr);

impl Slot {
    fn take(sh: &Arc<Shared>, ip: IpAddr) -> Option<Slot> {
        let mut p = sh.pending.lock().unwrap_or_else(|e| e.into_inner());
        if p.values().sum::<usize>() >= MAX_PENDING || p.get(&ip).is_some_and(|n| *n >= MAX_PENDING_PER_IP) {
            return None;
        }
        *p.entry(ip).or_default() += 1;
        Some(Slot(sh.clone(), ip))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut p = self.0.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = p.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                p.remove(&self.1);
            }
        }
    }
}

fn serve(stream: Arc<TcpStream>, sh: &Arc<Shared>, slot: Slot) -> io::Result<()> {
    lan::pin_back(&stream);
    let end = Instant::now() + AUTH_TIME;
    let (tx, mut rx) = handshake(stream.clone(), &sh.code, false, end)?;
    let deny = |m: &str| Err(io::Error::new(io::ErrorKind::InvalidData, m.to_string()));
    let (id, name, monitors) = match rx.recv_by(end)? {
        ToHost::Hello { id, name, monitors } => (id, name, monitors),
        ToHost::Clip { id } => {
            drop(slot);
            return serve_clip(stream, sh, id, tx, rx);
        }
        ToHost::Look { id, ver } => {
            drop(slot);
            return serve_look(stream, sh, id, ver, tx, rx);
        }
        _ => return deny("首条消息不是 Hello"),
    };
    lan::prioritize(&*stream);
    if id.is_empty() || id.len() > 64 || id == sh.id || name.len() > 256 || !valid_monitors(&monitors) {
        return deny("Hello 内容无效");
    }
    drop(slot);

    let no = sh.next_no.fetch_add(1, SeqCst);
    let (q, queue) = channel();
    // 登记后其他线程马上会往队列里发输入，所以欢迎消息要先入队
    let _ = q.send(ToClient::Welcome { host: sh.name.clone() });
    let mut full = false;
    let writer_stream = stream.clone();
    let reg_stream = stream.clone();
    sh.change(|s| {
        // 检查和登记必须在同一次加锁内，否则几台同时连入会超过上限
        full = s.layout.index(&id).is_none() && s.layout.machines.len() >= MAX_MACHINES;
        if full {
            return;
        }
        s.layout.upsert(&id, &name, monitors);
        if let Some(old) = s.conns.insert(id.clone(), Conn { no, tx: q, stream: reg_stream, quiet: false }) {
            let _ = old.stream.shutdown(Shutdown::Both);
            s.close_clip(&id);
            s.close_look(&id);
            if let Some(d) = &sh.look {
                d.drop_main(&id, old.no);
            }
        }
    });
    if full {
        return deny("电脑数量已达上限");
    }
    spawn(move || {
        write_loop(tx, queue);
        let _ = writer_stream.shutdown(Shutdown::Both);
    });
    // Host 可能恰好在登记前停止
    if sh.stop.load(SeqCst) {
        let _ = stream.shutdown(Shutdown::Both);
    }

    // 带编号前几位：“切换到”那行只有编号
    log::info!("{name}（{}）已连上", id.get(..6).unwrap_or(&id));
    let result = loop {
        // 已停止，或被同一台电脑的新连接顶替
        if sh.stop.load(SeqCst) || sh.lock().conns.get(&id).is_none_or(|c| c.no != no) {
            break Ok(());
        }
        let mut stalled = None;
        let r = rx.recv_alive::<ToHost>(&mut |d| {
            if d >= GONE && stalled.is_none() {
                // 先当作不在线，把键鼠还给本机，但保住连接
                sh.set_quiet(&id, no, true);
            }
            if d >= GONE {
                stalled = Some(d);
            }
            !sh.stop.load(SeqCst) && sh.lock().conns.get(&id).is_some_and(|c| c.no == no)
        });
        if let Some(d) = stalled.filter(|_| matches!(r, Ok(Some(_)))) {
            log::warn!("{name} 停顿了 {:.1} 秒，已恢复，没有断开。内存占用 {}%", d.as_secs_f32(), crate::win::memory_load());
            sh.set_quiet(&id, no, false);
        }
        let Some(msg) = r.transpose() else { continue };
        match msg {
            Ok(ToHost::Ping) => {}
            Ok(ToHost::Drag { no: n, id: content }) => {
                if let Some(f) = &sh.on_drag {
                    f(&id, n, content);
                }
            }
            Ok(ToHost::Monitors(ms)) if valid_monitors(&ms) => {
                sh.change(|s| {
                    if s.conns.get(&id).is_some_and(|c| c.no == no) {
                        s.layout.upsert(&id, &name, ms);
                    }
                });
                // 限速：每次变化都要重排并写盘
                sleep(Duration::from_millis(300));
            }
            Ok(_) => break deny("意外的消息"),
            Err(e) => break Err(e),
        }
    };
    if let Err(e) = &result {
        log::info!("与 {name} 断开：{e}，内存占用 {}%", crate::win::memory_load());
    }
    let _ = stream.shutdown(Shutdown::Both);
    let mine = sh.lock().conns.get(&id).is_some_and(|c| c.no == no);
    if mine && !sh.stop.load(SeqCst) {
        sh.change(|s| {
            if s.conns.get(&id).is_some_and(|c| c.no == no) {
                s.conns.remove(&id);
                s.close_clip(&id);
                s.close_look(&id);
                // 不等看屏幕那条的读线程超时，马上当作这台不在了
                if let Some(d) = &sh.look {
                    d.drop_main(&id, no);
                }
            }
        });
    }
    result
}

/// 剪贴板连接。只接受键鼠连接已经在线的电脑，并随它一起断开。
fn serve_clip(stream: Arc<TcpStream>, sh: &Arc<Shared>, id: String, tx: SecureTx, rx: SecureRx) -> io::Result<()> {
    let Some(hub) = &sh.hub else { return Ok(()) };
    {
        let mut s = sh.lock();
        if sh.stop.load(SeqCst) || !s.conns.contains_key(&id) {
            return Err(io::Error::other("剪贴板连接没有对应的电脑"));
        }
        s.close_clip(&id);
        s.clips.insert(id.clone(), stream.clone());
    }
    run_link(hub, &id, false, stream.clone(), tx, rx);
    let mut s = sh.lock();
    if s.clips.get(&id).is_some_and(|c| Arc::ptr_eq(c, &stream)) {
        s.clips.remove(&id);
    }
    Ok(())
}

/// 看屏幕连接。只接受键鼠连接已经在线的电脑，并随它一起断开。
fn serve_look(stream: Arc<TcpStream>, sh: &Arc<Shared>, id: String, _ver: u16, tx: SecureTx, mut rx: SecureRx) -> io::Result<()> {
    let Some(desk) = sh.look.clone() else { return Ok(()) };
    let (main_no, token, out) = {
        let mut s = sh.lock();
        let (no, quiet) = match s.conns.get(&id) {
            Some(c) if !sh.stop.load(SeqCst) => (c.no, c.quiet),
            _ => return Err(io::Error::other("看屏幕连接没有对应的电脑")),
        };
        s.close_look(&id);
        s.looks.insert(id.clone(), stream.clone());
        let (q, out) = channel();
        // 持 State 锁登记到 Desk：刚读到的 quiet 不会过期
        let token = desk.attach(&id, no, q, quiet);
        (no, token, out)
    };
    let _ = stream.set_write_timeout(Some(LOOK_TIMEOUT));
    let writer_stream = stream.clone();
    spawn(move || {
        look_write_loop(tx, out);
        let _ = writer_stream.shutdown(Shutdown::Both);
    });
    let result = look_read(sh, &desk, &id, main_no, token, &stream, &mut rx);
    let _ = stream.shutdown(Shutdown::Both);
    {
        let mut s = sh.lock();
        if s.looks.get(&id).is_some_and(|c| Arc::ptr_eq(c, &stream)) {
            s.looks.remove(&id);
        }
    }
    desk.detach(&id, token);
    result
}

fn look_read(sh: &Arc<Shared>, desk: &Arc<Desk>, id: &str, main_no: usize, token: u64, stream: &Arc<TcpStream>, rx: &mut SecureRx) -> io::Result<()> {
    let mut rate = Rate::new();
    loop {
        if sh.stop.load(SeqCst) {
            return Ok(());
        }
        match rx.recv_by::<LookUp>(Instant::now() + LOOK_TIMEOUT)? {
            LookUp::Report(r) => {
                if !rate.hit() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "看屏幕连接每秒消息过多"));
                }
                if !r.valid() {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "看屏幕报告无效"));
                }
                let alive = {
                    let s = sh.lock();
                    let same_look = s.looks.get(id).is_some_and(|c| Arc::ptr_eq(c, stream));
                    s.conns.get(id).is_some_and(|c| c.no == main_no) && same_look
                };
                if !alive {
                    return Ok(());
                }
                // quiet 由 Desk 在锁内判断
                desk.report(id, token, r);
            }
        }
    }
}

fn look_write_loop(mut tx: SecureTx, q: Receiver<LookDown>) {
    loop {
        let msg = match q.recv_timeout(LOOK_PING) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => LookDown::Ping,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if tx.send(&msg).is_err() {
            return;
        }
    }
}

fn write_loop(mut tx: SecureTx, q: Receiver<ToClient>) {
    let mut held: Option<ToClient> = None;
    loop {
        let mut msg = match held.take() {
            Some(m) => m,
            None => match q.recv_timeout(TIMEOUT / 4) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => ToClient::Ping,
                Err(RecvTimeoutError::Disconnected) => return,
            },
        };
        // 网络慢时只发最新位置；遇到其他消息就停，保证先后顺序
        while matches!(msg, ToClient::Move { .. }) {
            match q.try_recv() {
                Ok(m @ ToClient::Move { .. }) => msg = m,
                Ok(m) => {
                    held = Some(m);
                    break;
                }
                Err(_) => break,
            }
        }
        if tx.send(&msg).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_ending_is_noted_once_a_minute() {
        let (mut last, t) = (Vec::new(), Instant::now());
        let (a, b): (IpAddr, IpAddr) = ([10, 0, 0, 1].into(), [10, 0, 0, 2].into());
        let mut n = |ip, why, s| worth_noting(&mut last, ip, why, t + Duration::from_secs(s));
        assert!(n(a, "x", 0));
        assert!(!n(a, "x", 59));
        assert!(n(a, "x", 61));
        assert!(n(a, "y", 62));
        assert!(n(b, "y", 63));
        // 两台交替也一样
        assert!(!n(a, "y", 64) && !n(b, "y", 65) && !n(a, "x", 66));
    }
}
