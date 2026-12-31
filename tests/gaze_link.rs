//! 传看屏幕结论的真实 TCP 回环测试：主控 + 被控，不碰本机键鼠。

use joypass::client::{Client, ClientCfg, Sink, Status};
use joypass::gaze::link::{Desk, LookDown, LookUp, Peer, Post, VER};
use joypass::gaze::{Eye, Report, Why};
use joypass::host::{Host, HostCfg, Snapshot};
use joypass::layout::{Layout, Monitor};
use joypass::net::{handshake, new_code, SecureRx, SecureTx, AUTH_TIME};
use joypass::protocol::{ToClient, ToHost};
use serde::{Deserialize, Serialize};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::spawn;
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
struct Rec(Arc<Mutex<Vec<ToClient>>>);
impl Sink for Rec {
    fn handle(&mut self, m: &ToClient) {
        if *m != ToClient::Ping {
            self.0.lock().unwrap().push(m.clone());
        }
    }
}

fn mons() -> Vec<Monitor> {
    vec![Monitor { name: "1".into(), x: 0, y: 0, w: 1920, h: 1080, scale: 1.0, primary: true }]
}

fn wait(what: &str, f: impl Fn() -> bool) {
    wait_for(8, what, f);
}

fn wait_for(secs: u64, what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(secs), "超时: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 丢弃一个对象，必须在 `secs` 秒内完成。
fn drop_within<T: Send + 'static>(secs: u64, what: &str, v: T) {
    let h = spawn(move || drop(v));
    wait_for(secs, what, || h.is_finished());
}

fn own(off: f32, idle: u32) -> Report {
    Report { eye: Eye::Own { off }, idle }
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)
}

fn host(code: &str, desk: Option<Arc<Desk>>) -> (Host, Arc<Mutex<Snapshot>>) {
    let snap = Arc::new(Mutex::new(Snapshot::default()));
    let s2 = snap.clone();
    let cfg = HostCfg {
        id: "host".into(),
        name: "主控".into(),
        code: code.into(),
        layout: Layout::default(),
        bind: "127.0.0.1:0".parse().unwrap(),
        udp_port: None,
        hub: None,
        on_drag: None,
        look: desk,
    };
    (Host::start(cfg, mons, move |s| *s2.lock().unwrap() = s).unwrap(), snap)
}

fn client_rec(addr: SocketAddr, id: &str, code: &str, post: Option<Arc<Post>>, rec: Rec) -> Client {
    let cfg = ClientCfg {
        id: id.into(),
        name: id.into(),
        code: code.into(),
        addr: addr.to_string(),
        udp_port: 0,
        hub: None,
        look: post,
    };
    Client::start(cfg, mons, Box::new(rec), || {})
}

fn client(addr: SocketAddr, id: &str, code: &str, post: Option<Arc<Post>>) -> Client {
    client_rec(addr, id, code, post, Rec::default())
}

type Seen = Arc<Mutex<Vec<(String, Option<Report>)>>>;

fn desk_log(seen: &Seen) -> Arc<Desk> {
    let s = seen.clone();
    Desk::new(move |id, r| s.lock().unwrap().push((id.to_string(), r)))
}

/// 手工打开的看屏幕连接。
struct LookCli {
    tx: SecureTx,
    rx: SecureRx,
}

fn open_look(addr: SocketAddr, code: &str, id: &str) -> std::io::Result<(LookCli, LookDown)> {
    let s = Arc::new(TcpStream::connect(addr)?);
    let (mut tx, mut rx) = handshake(s.clone(), code, true, Instant::now() + AUTH_TIME)?;
    let _ = s.set_write_timeout(Some(Duration::from_secs(4)));
    tx.send(&ToHost::Look { id: id.into(), ver: VER })?;
    let first = rx.recv_by::<LookDown>(Instant::now() + Duration::from_secs(4))?;
    Ok((LookCli { tx, rx }, first))
}

/// 连接在 `secs` 秒内被对方关掉就是 true；只是超时不算。
fn closes_within(cli: &mut LookCli, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        match cli.rx.recv_by::<LookDown>(end) {
            Ok(_) => {}
            Err(e) if is_timeout(&e) => return false,
            Err(_) => return true,
        }
    }
}

type FakeFn = dyn Fn(SecureTx, SecureRx, Arc<TcpStream>) + Send + Sync;

/// 测试用假主控：完成握手、读首条消息，按 Hello / Look 分别交给处理函数。
fn fake_host(
    code: &str,
    on_main: impl Fn(SecureTx, SecureRx, Arc<TcpStream>) + Send + Sync + 'static,
    on_look: impl Fn(SecureTx, SecureRx, Arc<TcpStream>) + Send + Sync + 'static,
) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let code = code.to_string();
    let on_main: Arc<FakeFn> = Arc::new(on_main);
    let on_look: Arc<FakeFn> = Arc::new(on_look);
    spawn(move || {
        for s in l.incoming().flatten() {
            let (code, on_main, on_look) = (code.clone(), on_main.clone(), on_look.clone());
            spawn(move || {
                let s = Arc::new(s);
                let Ok((tx, mut rx)) = handshake(s.clone(), &code, false, Instant::now() + AUTH_TIME) else { return };
                match rx.recv_by::<ToHost>(Instant::now() + Duration::from_secs(3)) {
                    Ok(ToHost::Hello { .. }) => on_main(tx, rx, s),
                    Ok(ToHost::Look { .. }) => on_look(tx, rx, s),
                    _ => {}
                }
            });
        }
    });
    addr
}

/// 假主控的键鼠连接：发 Welcome，定时心跳，读到断开为止。
fn keep_main(mut tx: SecureTx, mut rx: SecureRx, s: Arc<TcpStream>) {
    if tx.send(&ToClient::Welcome { host: "假主控".into() }).is_err() {
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (st, keep) = (stop.clone(), s.clone());
    let pinger = spawn(move || {
        while !st.load(SeqCst) {
            if tx.send(&ToClient::Ping).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    while rx.recv_by::<ToHost>(Instant::now() + Duration::from_secs(5)).is_ok() {}
    stop.store(true, SeqCst);
    let _ = keep.shutdown(Shutdown::Both);
    let _ = pinger.join();
}

/// 手工键鼠连接：Hello 后收到 Welcome。
fn open_main(addr: SocketAddr, code: &str, id: &str) -> (SecureTx, SecureRx, Arc<TcpStream>) {
    let s = Arc::new(TcpStream::connect(addr).unwrap());
    let (mut tx, mut rx) = handshake(s.clone(), code, true, Instant::now() + AUTH_TIME).unwrap();
    let _ = s.set_write_timeout(Some(Duration::from_secs(4)));
    tx.send(&ToHost::Hello { id: id.into(), name: id.into(), monitors: mons() }).unwrap();
    match rx.recv_by::<ToClient>(Instant::now() + Duration::from_secs(3)).unwrap() {
        ToClient::Welcome { .. } => {}
        other => panic!("等 Welcome 收到 {other:?}"),
    }
    (tx, rx, s)
}

#[test]
fn reports_reach_the_host_and_setup_reaches_the_client() {
    let code = new_code();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let desk = desk_log(&seen);
    let (h, snap) = host(&code, Some(desk.clone()));
    let cues = Arc::new(AtomicUsize::new(0));
    let c2 = cues.clone();
    let post = Post::new(|| {}, move || {
        c2.fetch_add(1, SeqCst);
    });
    assert_eq!(post.setup(), (false, Vec::new()), "没连上时 setup 是 (false, 空)");

    // 没连上时先记住，连上后马上发
    let r1 = own(0.3, 7);
    post.set(r1.clone());
    let _c = client(h.addr, "a", &code, Some(post.clone()));
    wait("连上后补发", || seen.lock().unwrap().iter().any(|(id, r)| id == "a" && r.as_ref() == Some(&r1)));

    // 值变了马上发
    let t = Instant::now();
    let r2 = own(0.5, 8);
    post.set(r2.clone());
    wait("变化马上发", || seen.lock().unwrap().iter().any(|(id, r)| id == "a" && r.as_ref() == Some(&r2)));
    assert!(t.elapsed() < Duration::from_millis(500), "变化后 {:.0} 毫秒才发", t.elapsed().as_secs_f64() * 1000.0);

    let setup = (true, vec![("host".to_string(), "主控".to_string()), ("a".to_string(), "A".to_string())]);
    desk.setup(setup.0, setup.1.clone());
    wait("设置送到被控", || post.setup() == setup);

    desk.cue("a");
    wait("亮边框", || cues.load(SeqCst) == 1);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(cues.load(SeqCst), 1, "cue 只亮一次");

    wait("键鼠在线", || snap.lock().unwrap().links.contains_key("a"));
    assert_eq!(post.peer(), Peer::Ready);
}

#[test]
fn repeats_every_second_and_dies_with_the_main_link() {
    let code = new_code();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let desk = desk_log(&seen);
    let (h, _snap) = host(&code, Some(desk));
    let post = Post::new(|| {}, || {});
    let c = client(h.addr, "a", &code, Some(post.clone()));
    wait("看屏幕连上", || post.peer() == Peer::Ready);

    let r = own(0.2, 5);
    post.set(r.clone());
    let count = |seen: &Seen| seen.lock().unwrap().iter().filter(|(id, x)| id == "a" && x.as_ref() == Some(&r)).count();
    wait("第一次报告", || count(&seen) >= 1);
    let t = Instant::now();
    // 看的线程每 0.5 秒刷新一次，值没变
    wait("每秒重发", || {
        post.set(r.clone());
        count(&seen) >= 3
    });
    assert!(t.elapsed() < Duration::from_secs(3), "3 秒内至少重发 2 次，实际 {:?}", t.elapsed());

    // 看的线程卡住，不再刷新：很快改发 Off，不一直重发旧结论
    let off = Report { eye: Eye::Off(Why::Missing), idle: 0 };
    wait_for(4, "过期后改发 Off", || seen.lock().unwrap().last().is_some_and(|(_, x)| x.as_ref() == Some(&off)));

    drop(c);
    wait("断开时通知 None", || {
        let s = seen.lock().unwrap();
        s.iter().rev().find(|(id, _)| id == "a").is_some_and(|(_, r)| r.is_none())
    });
    wait("状态 Offline", || post.peer() == Peer::Offline);
    assert_eq!(post.setup(), (false, Vec::new()), "断开后设置应清空");
}

#[test]
fn new_connection_replaces_the_old() {
    let code = new_code();
    let log: Seen = Arc::new(Mutex::new(Vec::new()));
    let (entered_tx, entered_rx): (Sender<()>, Receiver<()>) = channel();
    let (release_tx, release_rx): (Sender<()>, Receiver<()>) = channel();
    let entered_tx = Arc::new(Mutex::new(entered_tx));
    let release_rx = Arc::new(Mutex::new(release_rx));
    let a = own(0.1, 111);
    let b = own(0.2, 222);
    let block_a = a.clone();
    let desk = Desk::new({
        let log = log.clone();
        let e = entered_tx.clone();
        let r = release_rx.clone();
        move |id, report| {
            log.lock().unwrap().push((id.to_string(), report.clone()));
            if id == "a" && report.as_ref() == Some(&block_a) {
                let _ = e.lock().unwrap().send(());
                // 挡住通知，让新连接的报告排在旧连接清理之前
                let _ = r.lock().unwrap().recv();
            }
        }
    });
    let (h, snap) = host(&code, Some(desk));
    let _main = client(h.addr, "a", &code, None);
    wait("键鼠上线", || snap.lock().unwrap().links.contains_key("a"));

    // 第一条看屏幕连接
    let (mut l1, s1) = open_look(h.addr, &code, "a").unwrap();
    assert_eq!(s1, LookDown::Setup { ver: VER, on: false, pcs: vec![] });
    l1.tx.send(&LookUp::Report(a.clone())).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // 同一 id 再连一条，把旧的顶掉
    let (mut l2, s2) = open_look(h.addr, &code, "a").unwrap();
    assert_eq!(s2, LookDown::Setup { ver: VER, on: false, pcs: vec![] });
    l2.tx.send(&LookUp::Report(b.clone())).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    release_tx.send(()).unwrap();

    wait("新报告送到", || log.lock().unwrap().iter().any(|(id, r)| id == "a" && r.as_ref() == Some(&b)));
    std::thread::sleep(Duration::from_millis(400));
    let s = log.lock().unwrap();
    let first_b = s.iter().position(|(id, r)| id == "a" && r.as_ref() == Some(&b)).unwrap();
    assert!(
        s[first_b..].iter().all(|(id, r)| id != "a" || r.is_some()),
        "旧连接的 None 盖掉了新连接的报告: {:?}",
        &s[first_b..]
    );
    let last = s.iter().rev().find(|(id, _)| id == "a").unwrap();
    assert_eq!(last.1.as_ref(), Some(&b), "最后的通知应是新连接的报告");
}

#[test]
fn hostile_reports_close_only_the_look_link() {
    let code = new_code();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let desk = desk_log(&seen);
    let (h, snap) = host(&code, Some(desk));
    let rec = Rec::default();
    let c = client_rec(h.addr, "a", &code, None, rec.clone());
    wait("键鼠上线", || snap.lock().unwrap().links.contains_key("a"));

    // off = NaN：该连接关闭，报告不交给主控
    let (mut bad, first) = open_look(h.addr, &code, "a").unwrap();
    assert_eq!(first, LookDown::Setup { ver: VER, on: false, pcs: vec![] });
    bad.tx.send(&LookUp::Report(Report { eye: Eye::Own { off: f32::NAN }, idle: 0 })).unwrap();
    assert!(closes_within(&mut bad, 3), "无效报告后连接应关闭");
    wait("断开后通知 None", || seen.lock().unwrap().iter().any(|(id, r)| id == "a" && r.is_none()));
    assert!(seen.lock().unwrap().iter().all(|(id, r)| id != "a" || r.is_none()), "无效报告不应交给主控");

    // 每秒 60 条：连接关闭
    let (mut fast, first) = open_look(h.addr, &code, "a").unwrap();
    assert_eq!(first, LookDown::Setup { ver: VER, on: false, pcs: vec![] });
    let r = Report { eye: Eye::Nobody, idle: 0 };
    for _ in 0..60 {
        if fast.tx.send(&LookUp::Report(r.clone())).is_err() {
            break;
        }
    }
    assert!(closes_within(&mut fast, 3), "每秒 60 条应断开");

    // 键鼠连接一直在线
    assert!(snap.lock().unwrap().links.contains_key("a"));
    assert_eq!(c.status(), Status::Connected("主控".into()));
    snap.lock().unwrap().links["a"].send(ToClient::Move { x: 4, y: 5 }).unwrap();
    wait("键鼠还能用", || rec.0.lock().unwrap().contains(&ToClient::Move { x: 4, y: 5 }));
}

#[test]
fn look_without_a_main_link_is_refused() {
    let code = new_code();
    let called = Arc::new(AtomicUsize::new(0));
    let called2 = called.clone();
    let desk = Desk::new(move |_, _| {
        called2.fetch_add(1, SeqCst);
    });
    let (h, _snap) = host(&code, Some(desk));
    let s = Arc::new(TcpStream::connect(h.addr).unwrap());
    let (mut tx, mut rx) = handshake(s.clone(), &code, true, Instant::now() + AUTH_TIME).unwrap();
    let _ = s.set_write_timeout(Some(Duration::from_secs(4)));
    tx.send(&ToHost::Look { id: "a".into(), ver: VER }).unwrap();
    let r = rx.recv_by::<LookDown>(Instant::now() + Duration::from_secs(3));
    let e = r.expect_err("没有键鼠连接时不应接受看屏幕连接");
    assert!(!is_timeout(&e), "应直接关闭，不能挂着: {e:?}");
    assert_eq!(called.load(SeqCst), 0);
}

/// 照抄 0.6 的 ToHost：没有 Look。
#[derive(Serialize, Deserialize, Debug, PartialEq)]
enum OldToHost {
    Hello { id: String, name: String, monitors: Vec<Monitor> },
    Monitors(Vec<Monitor>),
    Clip { id: String },
    Drag { no: u32, id: Option<u64> },
    Ping,
}

struct OldHost {
    addr: SocketAddr,
    /// 收到不认识的消息而关掉的连接数（看屏幕连接）
    looks: Arc<AtomicUsize>,
    /// 收到 Hello 的键鼠连接总数
    mains: Arc<AtomicUsize>,
    /// 让当前键鼠连接断开一次
    kick: Arc<AtomicBool>,
}

fn old_host(code: &str) -> OldHost {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let looks = Arc::new(AtomicUsize::new(0));
    let mains = Arc::new(AtomicUsize::new(0));
    let kick = Arc::new(AtomicBool::new(false));
    let (code, lk, mn, kk) = (code.to_string(), looks.clone(), mains.clone(), kick.clone());
    spawn(move || {
        for s in l.incoming().flatten() {
            let (code, lk, mn, kk) = (code.clone(), lk.clone(), mn.clone(), kk.clone());
            spawn(move || old_conn(s, &code, &lk, &mn, &kk));
        }
    });
    OldHost { addr, looks, mains, kick }
}

fn old_conn(s: TcpStream, code: &str, looks: &AtomicUsize, mains: &AtomicUsize, kick: &AtomicBool) {
    let s = Arc::new(s);
    let Ok((mut tx, mut rx)) = handshake(s.clone(), code, false, Instant::now() + AUTH_TIME) else { return };
    match rx.recv_by::<OldToHost>(Instant::now() + Duration::from_secs(3)) {
        Ok(OldToHost::Hello { id, name, monitors }) => {
            let _ = (id, name, monitors);
        }
        _ => {
            looks.fetch_add(1, SeqCst);
            let _ = s.shutdown(Shutdown::Both);
            return;
        }
    }
    mains.fetch_add(1, SeqCst);
    if tx.send(&ToClient::Welcome { host: "旧主控".into() }).is_err() {
        return;
    }
    // 0.6 的主控每秒发心跳，别让被控以为断线
    let stop = Arc::new(AtomicBool::new(false));
    let st = stop.clone();
    spawn(move || {
        while !st.load(SeqCst) {
            if tx.send(&ToClient::Ping).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    let mut quiet = |_: Duration| !kick.swap(false, SeqCst);
    loop {
        match rx.recv_alive::<OldToHost>(&mut quiet) {
            Ok(Some(OldToHost::Hello { id, name, monitors })) => {
                let _ = (id, name, monitors);
            }
            Ok(Some(OldToHost::Monitors(ms))) => {
                let _ = ms;
            }
            Ok(Some(OldToHost::Clip { id })) => {
                let _ = id;
            }
            Ok(Some(OldToHost::Drag { no, id })) => {
                let _ = (no, id);
            }
            Ok(Some(OldToHost::Ping)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }
    stop.store(true, SeqCst);
    let _ = s.shutdown(Shutdown::Both);
}

#[test]
fn old_host_keeps_working() {
    let code = new_code();
    let old = old_host(&code);
    let post = Post::new(|| {}, || {});
    let cfg = ClientCfg {
        id: "a".into(),
        name: "a".into(),
        code: code.clone(),
        addr: old.addr.to_string(),
        udp_port: 0,
        hub: None,
        look: Some(post.clone()),
    };
    let c = Client::start(cfg, mons, Box::new(Rec::default()), || {});
    wait("连上旧主控", || c.status() == Status::Connected("旧主控".into()));
    let up = Instant::now();
    wait("认出旧主控", || post.peer() == Peer::Old);
    std::thread::sleep(Duration::from_secs(5).saturating_sub(up.elapsed()));
    assert!(up.elapsed() >= Duration::from_secs(5) - Duration::from_millis(100));
    assert_eq!(c.status(), Status::Connected("旧主控".into()), "键鼠连接应保持 5 秒以上");
    assert_eq!(old.mains.load(SeqCst), 1, "不应重连");
    assert_eq!(old.looks.load(SeqCst), 2, "两次就认出旧主控，之后 60 秒才再试");

    // 键鼠连接重连后次数清零，马上再试
    let before = old.looks.load(SeqCst);
    old.kick.store(true, SeqCst);
    wait("旧主控重连", || old.mains.load(SeqCst) >= 2 && c.status() == Status::Connected("旧主控".into()));
    wait("次数清零后马上再试", || old.looks.load(SeqCst) >= before + 2);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(old.looks.load(SeqCst), before + 2, "认出后又应该等 60 秒");
    drop(c);
}

#[test]
fn old_client_keeps_working() {
    let code = new_code();
    let (h, snap) = host(&code, Some(Desk::new(|_, _| {})));
    let got: Arc<Mutex<Vec<ToClient>>> = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (gt, code2, addr) = (got.clone(), code.clone(), h.addr);
    let t = spawn(move || {
        let s = Arc::new(TcpStream::connect(addr).unwrap());
        let (mut tx, mut rx) = handshake(s.clone(), &code2, true, Instant::now() + AUTH_TIME).unwrap();
        tx.send(&OldToHost::Hello { id: "oldc".into(), name: "旧".into(), monitors: mons() }).unwrap();
        match rx.recv_by::<ToClient>(Instant::now() + Duration::from_secs(3)).unwrap() {
            ToClient::Welcome { .. } => {}
            other => panic!("等 Welcome 收到 {other:?}"),
        }
        let st2 = stop.clone();
        let ps = s.clone();
        let pinger = spawn(move || {
            while !st2.load(SeqCst) {
                if tx.send(&OldToHost::Ping).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        loop {
            match rx.recv_alive::<ToClient>(&mut |_| !stop.load(SeqCst)) {
                Ok(Some(m)) => {
                    if m != ToClient::Ping {
                        gt.lock().unwrap().push(m);
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        stop.store(true, SeqCst);
        let _ = ps.shutdown(Shutdown::Both);
        let _ = pinger.join();
    });
    wait("旧被控上线", || snap.lock().unwrap().links.contains_key("oldc"));
    snap.lock().unwrap().links["oldc"].send(ToClient::Move { x: 5, y: 6 }).unwrap();
    wait("收到 Move", || got.lock().unwrap().contains(&ToClient::Move { x: 5, y: 6 }));
    std::thread::sleep(Duration::from_secs(2));
    assert!(snap.lock().unwrap().links.contains_key("oldc"), "旧被控不应被断开");
    assert!(!t.is_finished(), "旧被控的读线程不应结束");
    drop(h);
    wait("线程结束", || t.is_finished());
    t.join().unwrap();
}

fn first_byte<T: serde::Serialize>(v: &T) -> u8 {
    postcard::to_stdvec(v).unwrap()[0]
}

#[test]
fn enum_numbers_did_not_move() {
    assert_eq!(first_byte(&ToHost::Hello { id: String::new(), name: String::new(), monitors: vec![] }), 0);
    assert_eq!(first_byte(&ToHost::Monitors(vec![])), 1);
    assert_eq!(first_byte(&ToHost::Clip { id: String::new() }), 2);
    assert_eq!(first_byte(&ToHost::Drag { no: 0, id: None }), 3);
    assert_eq!(first_byte(&ToHost::Ping), 4);
    assert_eq!(first_byte(&ToHost::Look { id: String::new(), ver: VER }), 5);
    assert_eq!(first_byte(&LookUp::Report(own(0.0, 0))), 0);
    assert_eq!(first_byte(&LookDown::Setup { ver: VER, on: false, pcs: vec![] }), 0);
    assert_eq!(first_byte(&LookDown::Cue), 1);
    assert_eq!(first_byte(&LookDown::Ping), 2);
}

#[test]
fn stopping_is_quick() {
    let code = new_code();
    let desk = Desk::new(|_, _| {});
    let (h, _snap) = host(&code, Some(desk));
    let post = Post::new(|| {}, || {});
    let c = client(h.addr, "a", &code, Some(post.clone()));
    wait("看屏幕连上", || post.peer() == Peer::Ready);
    post.set(own(0.2, 3));
    std::thread::sleep(Duration::from_millis(100));
    let t = Instant::now();
    drop(c);
    assert!(t.elapsed() < Duration::from_secs(3), "丢弃 Client 太慢: {:?}", t.elapsed());

    let post2 = Post::new(|| {}, || {});
    let c2 = client(h.addr, "b", &code, Some(post2.clone()));
    wait("第二台看屏幕连上", || post2.peer() == Peer::Ready);
    post2.set(own(0.4, 4));
    let t = Instant::now();
    drop(h);
    assert!(t.elapsed() < Duration::from_secs(3), "丢弃 Host 太慢: {:?}", t.elapsed());
    let t = Instant::now();
    drop(c2);
    assert!(t.elapsed() < Duration::from_secs(3), "丢弃 Client 太慢: {:?}", t.elapsed());
}

#[test]
fn fast_but_normal_reports_keep_the_link() {
    let code = new_code();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let desk = desk_log(&seen);
    let (h, _snap) = host(&code, Some(desk));
    let post = Post::new(|| {}, || {});
    let _c = client(h.addr, "a", &code, Some(post.clone()));
    wait("看屏幕连上", || post.peer() == Peer::Ready);
    for i in 1..=18u32 {
        let r = own(i as f32 / 100.0, i);
        post.set(r.clone());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(post.peer(), Peer::Ready, "每 0.1 秒一条不应被当成恶意");
    }
    let last = own(0.18, 18);
    wait("最后一条送到", || seen.lock().unwrap().iter().any(|(id, r)| id == "a" && r.as_ref() == Some(&last)));
}

#[test]
fn setup_is_sent_only_when_it_changes() {
    let code = new_code();
    let desk = Desk::new(|_, _| {});
    let (h, snap) = host(&code, Some(desk.clone()));
    let _main = client(h.addr, "a", &code, None);
    wait("键鼠上线", || snap.lock().unwrap().links.contains_key("a"));
    let (mut l, first) = open_look(h.addr, &code, "a").unwrap();
    assert_eq!(first, LookDown::Setup { ver: VER, on: false, pcs: vec![] });

    // 同一份设置不应重发
    desk.setup(false, Vec::new());
    let r = l.rx.recv_by::<LookDown>(Instant::now() + Duration::from_millis(300));
    match r {
        Err(e) if is_timeout(&e) => {}
        other => panic!("相同的设置不应重发: {other:?}"),
    }

    let pcs = vec![("host".to_string(), "主控".to_string())];
    desk.setup(true, pcs.clone());
    match l.rx.recv_by::<LookDown>(Instant::now() + Duration::from_secs(3)) {
        Ok(LookDown::Setup { ver, on, pcs: got }) => {
            assert_eq!((ver, on, got), (VER, true, pcs));
        }
        other => panic!("应该收到新设置: {other:?}"),
    }
    // 空闲时主控每秒发一个 Ping
    match l.rx.recv_by::<LookDown>(Instant::now() + Duration::from_secs(2)) {
        Ok(LookDown::Ping) => {}
        other => panic!("空闲时应收到 Ping: {other:?}"),
    }
}

#[test]
fn bad_setup_is_rejected_by_the_client() {
    let code = new_code();
    // 主控的 Desk 会先整理设置，所以这里用假主控直接发不合法的设置
    let valid = Arc::new(AtomicBool::new(false));
    let looks = Arc::new(AtomicUsize::new(0));
    let (v, n) = (valid.clone(), looks.clone());
    let addr = fake_host(
        &code,
        keep_main,
        move |mut tx, _rx, _s| {
            n.fetch_add(1, SeqCst);
            let ok = v.load(SeqCst);
            let pcs = if ok { vec![("host".to_string(), "主控".to_string())] } else { vec![(String::new(), "bad".to_string())] };
            let _ = tx.send(&LookDown::Setup { ver: VER, on: true, pcs });
            // 合法的设置之后保持连接，随时发 Ping
            while ok {
                if tx.send(&LookDown::Ping).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        },
    );
    let post = Post::new(|| {}, || {});
    let _c = client(addr, "a", &code, Some(post.clone()));
    wait("连上假主控", || looks.load(SeqCst) >= 1);
    assert_eq!(post.peer(), Peer::Offline);
    assert_eq!(post.setup(), (false, Vec::new()));
    // 一直有报告，免得主控因为 4 秒没收到报告而断开
    post.set(own(0.1, 1));

    // 重连后假主控仍发这份坏设置，还是不能连上
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(post.peer(), Peer::Offline, "重连后仍应拒绝坏设置");
    assert_eq!(post.setup(), (false, Vec::new()));

    // 改回合法设置后能恢复
    valid.store(true, SeqCst);
    wait("恢复", || post.peer() == Peer::Ready && post.setup() == (true, vec![("host".to_string(), "主控".to_string())]));
}

#[test]
fn quiet_main_link_clears_the_report_and_resend_fills_it() {    let code = new_code();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let desk = desk_log(&seen);
    let (h, _snap) = host(&code, Some(desk));

    // 手工键鼠连接：先打招呼，然后安静 5 秒
    let s = Arc::new(TcpStream::connect(h.addr).unwrap());
    let (mut mtx, mut mrx) = handshake(s.clone(), &code, true, Instant::now() + AUTH_TIME).unwrap();
    let _ = s.set_write_timeout(Some(Duration::from_secs(4)));
    mtx.send(&ToHost::Hello { id: "q".into(), name: "q".into(), monitors: mons() }).unwrap();
    match mrx.recv_by::<ToClient>(Instant::now() + Duration::from_secs(3)).unwrap() {
        ToClient::Welcome { .. } => {}
        other => panic!("等 Welcome 收到 {other:?}"),
    }
    let (mut l, _) = open_look(h.addr, &code, "q").unwrap();
    let r1 = own(0.1, 1);
    l.tx.send(&LookUp::Report(r1.clone())).unwrap();
    wait("先收到报告", || seen.lock().unwrap().iter().any(|(id, r)| id == "q" && r.as_ref() == Some(&r1)));

    // 键鼠安静 5 秒后主控当作不在线；看屏幕连接一直有报告，保持不断
    let t = Instant::now();
    loop {
        l.tx.send(&LookUp::Report(r1.clone())).unwrap();
        if seen.lock().unwrap().iter().rev().find(|(id, _)| id == "q").is_some_and(|(_, r)| r.is_none()) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(8), "5 秒后应通知 None");
        std::thread::sleep(Duration::from_millis(700));
    }
    // 安静期间发来的报告不再交给主控
    let after_none = seen.lock().unwrap().len();
    l.tx.send(&LookUp::Report(r1.clone())).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let now = seen.lock().unwrap();
    assert!(now[after_none..].iter().all(|(id, _)| id != "q"), "quiet 期间不应再送报告: {:?}", &now[after_none..]);
    drop(now);

    // 键鼠恢复后，下一次重发补上
    mtx.send(&ToHost::Ping).unwrap();
    let r2 = own(0.4, 2);
    let t = Instant::now();
    loop {
        if seen.lock().unwrap().iter().any(|(id, r)| id == "q" && r.as_ref() == Some(&r2)) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(4), "恢复后报告没补上");
        std::thread::sleep(Duration::from_millis(200));
        l.tx.send(&LookUp::Report(r2.clone())).unwrap();
    }
}

#[test]
fn stuck_callback_does_not_block_keyboard_link() {
    let code = new_code();
    let (entered_tx, entered_rx) = channel::<String>();
    let (release_tx, release_rx) = channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let entered_tx = Arc::new(Mutex::new(entered_tx));
    let desk = Desk::new({
        let release_rx = release_rx.clone();
        let entered_tx = entered_tx.clone();
        move |id, _| {
            let _ = entered_tx.lock().unwrap().send(id.to_string());
            let _ = release_rx.lock().unwrap().recv();
        }
    });
    let (h, snap) = host(&code, Some(desk.clone()));
    // a 的报告让回调卡住
    let post = Post::new(|| {}, || {});
    let _a = client(h.addr, "a", &code, Some(post.clone()));
    wait("a 看屏幕连上", || post.peer() == Peer::Ready);
    post.set(own(0.2, 3));
    assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)).unwrap(), "a");

    // b 的键鼠连接安静 5 秒被当作不在线，再发 Ping 恢复
    let (mut btx, _brx, _bs) = open_main(h.addr, &code, "b");
    wait("b 键鼠上线", || snap.lock().unwrap().links.contains_key("b"));
    let (mut bl, _) = open_look(h.addr, &code, "b").unwrap();
    let t = Instant::now();
    loop {
        // 让 b 的看屏幕连接一直在线，这样 quiet 变化会经过被卡住的通知队列
        let _ = bl.tx.send(&LookUp::Report(own(0.1, 0)));
        if !snap.lock().unwrap().links.contains_key("b") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(8), "超时: b 停顿后先下线");
        std::thread::sleep(Duration::from_millis(200));
    }
    btx.send(&ToHost::Ping).unwrap();
    wait("b 恢复在线", || snap.lock().unwrap().links.contains_key("b"));

    // 回调还卡着，Host 也能在 3 秒内停止
    drop_within(3, "Host 应在 3 秒内停止", h);
    release_tx.send(()).unwrap();
    drop(desk);
    let _ = release_tx.send(());
}

#[test]
fn panicking_callback_is_survived() {
    let code = new_code();
    let calls = Arc::new(AtomicUsize::new(0));
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let desk = Desk::new({
        let calls = calls.clone();
        let seen = seen.clone();
        move |id, r| {
            if calls.fetch_add(1, SeqCst) == 0 {
                panic!("第一次回调故意出错");
            }
            seen.lock().unwrap().push((id.to_string(), r));
        }
    });
    let (h, _snap) = host(&code, Some(desk));
    let post = Post::new(|| {}, || {});
    let _c = client(h.addr, "a", &code, Some(post.clone()));
    wait("看屏幕连上", || post.peer() == Peer::Ready);
    wait("第一次回调被调用", || calls.load(SeqCst) >= 1);
    let r = own(0.2, 2);
    post.set(r.clone());
    wait("后面的报告仍送到", || seen.lock().unwrap().iter().any(|(id, x)| id == "a" && x.as_ref() == Some(&r)));
}

#[test]
fn stuck_client_callback_does_not_block_stop() {
    let code = new_code();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let desk = desk_log(&seen);
    let (h, _snap) = host(&code, Some(desk.clone()));
    let (cue_entered_tx, cue_entered_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let changes = Arc::new(AtomicUsize::new(0));
    let post = Post::new(
        {
            let release_rx = release_rx.clone();
            let changes = changes.clone();
            move || {
                // 第二次变化是断开时送来的，卡住它
                if changes.fetch_add(1, SeqCst) + 1 == 2 {
                    let _ = release_rx.lock().unwrap().recv();
                }
            }
        },
        {
            let cue_entered_tx = cue_entered_tx.clone();
            let release_rx = release_rx.clone();
            move || {
                let _ = cue_entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        },
    );
    let c = client(h.addr, "a", &code, Some(post.clone()));
    wait("看屏幕连上", || post.peer() == Peer::Ready);
    desk.cue("a");
    cue_entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // on_cue 卡住时 Client 和 Post 都能很快停止
    drop_within(3, "Client 应在 3 秒内停止", c);
    drop_within(3, "Post 应在 3 秒内丢弃", post);
    release_tx.send(()).unwrap();
    let _ = release_tx.send(());
    drop(h);
}

struct Flag(Arc<AtomicBool>);
impl Drop for Flag {
    fn drop(&mut self) {
        self.0.store(true, SeqCst);
    }
}

#[test]
fn dropped_desk_stops_its_thread() {
    let flag = Arc::new(AtomicBool::new(false));
    let f = Flag(flag.clone());
    let desk = Desk::new(move |_, _| {
        let _ = &f;
    });
    drop(desk);
    wait("Desk 的通知线程应退出", || flag.load(SeqCst));
}

#[test]
fn attach_while_quiet_recovers() {
    let code = new_code();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let desk = desk_log(&seen);
    let (h, snap) = host(&code, Some(desk));
    let (mut mtx, _mrx, _ms) = open_main(h.addr, &code, "q");
    wait("q 键鼠上线", || snap.lock().unwrap().links.contains_key("q"));
    wait("q 停顿后下线", || !snap.lock().unwrap().links.contains_key("q"));

    // quiet 期间接上看屏幕连接，报告先不交出去
    let (mut l, _) = open_look(h.addr, &code, "q").unwrap();
    let r1 = own(0.1, 1);
    l.tx.send(&LookUp::Report(r1.clone())).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        !seen.lock().unwrap().iter().any(|(id, r)| id == "q" && r.as_ref() == Some(&r1)),
        "quiet 时不应交出报告"
    );

    // 键鼠恢复后，下一次报告补上
    mtx.send(&ToHost::Ping).unwrap();
    wait("q 恢复在线", || snap.lock().unwrap().links.contains_key("q"));
    let r2 = own(0.4, 2);
    let t = Instant::now();
    loop {
        l.tx.send(&LookUp::Report(r2.clone())).unwrap();
        if seen.lock().unwrap().iter().any(|(id, r)| id == "q" && r.as_ref() == Some(&r2)) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(3), "恢复后报告没送到");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn unset_post_keeps_the_link() {
    let code = new_code();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let desk = desk_log(&seen);
    let (h, snap) = host(&code, Some(desk));
    let changes = Arc::new(AtomicUsize::new(0));
    let c2 = changes.clone();
    let post = Post::new(
        move || {
            c2.fetch_add(1, SeqCst);
        },
        || {},
    );
    let _c = client(h.addr, "a", &code, Some(post.clone()));
    wait("看屏幕连上", || post.peer() == Peer::Ready);
    let idle = Report { eye: Eye::Off(Why::Missing), idle: 0 };
    wait("连上就发", || seen.lock().unwrap().iter().any(|(id, r)| id == "a" && r.as_ref() == Some(&idle)));
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(6) {
        assert_eq!(post.peer(), Peer::Ready, "没有 set 也应保持连接");
        assert!(snap.lock().unwrap().links.contains_key("a"));
        std::thread::sleep(Duration::from_millis(100));
    }
    let s = seen.lock().unwrap();
    assert!(s.iter().all(|(id, r)| id != "a" || r.is_some()), "6 秒内不应通知 None: {s:?}");
    assert!(s.iter().filter(|(id, r)| id == "a" && r.as_ref() == Some(&idle)).count() >= 5, "应每秒重发");
    drop(s);
    assert_eq!(changes.load(SeqCst), 1, "on_change 只应在连上时调用一次");
}

#[test]
fn timeouts_do_not_count_as_old() {
    let code = new_code();
    let attempts = Arc::new(AtomicUsize::new(0));
    let a2 = attempts.clone();
    let addr = fake_host(
        &code,
        keep_main,
        move |_tx, mut rx, _s| {
            let n = a2.fetch_add(1, SeqCst);
            if n == 1 {
                // 不回应，等被控自己超时关掉这条连接
                let _ = rx.recv_by::<LookUp>(Instant::now() + Duration::from_secs(8));
            }
            // 其他情况直接关掉：发出 Look 后没收到 Setup 就被关
        },
    );
    let post = Post::new(|| {}, || {});
    let cfg = ClientCfg {
        id: "a".into(),
        name: "a".into(),
        code: code.clone(),
        addr: addr.to_string(),
        udp_port: 0,
        hub: None,
        look: Some(post.clone()),
    };
    let _c = Client::start(cfg, mons, Box::new(Rec::default()), || {});
    wait_for(15, "第 3 次尝试", || attempts.load(SeqCst) >= 3);
    std::thread::sleep(Duration::from_millis(400));
    assert_ne!(post.peer(), Peer::Old, "中间超时后连关两次还不算旧主控");
    wait_for(15, "第 4 次尝试", || attempts.load(SeqCst) >= 4);
    wait("认出旧主控", || post.peer() == Peer::Old);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(attempts.load(SeqCst), 4, "认出后应等 60 秒再试");
}

#[test]
fn silent_look_is_closed_in_time() {
    let code = new_code();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let desk = desk_log(&seen);
    let (h, snap) = host(&code, Some(desk));
    let _main = client(h.addr, "a", &code, None);
    wait("键鼠上线", || snap.lock().unwrap().links.contains_key("a"));
    let (mut l, first) = open_look(h.addr, &code, "a").unwrap();
    assert_eq!(first, LookDown::Setup { ver: VER, on: false, pcs: vec![] });
    let t = Instant::now();
    assert!(closes_within(&mut l, 6), "4 秒没消息应断开");
    let e = t.elapsed();
    assert!(e >= Duration::from_secs(3), "不应过早断开: {e:?}");
    assert!(snap.lock().unwrap().links.contains_key("a"), "键鼠连接应一直在");
    wait("断开时通知 None", || {
        seen.lock().unwrap().iter().rev().find(|(id, _)| id == "a").is_some_and(|(_, r)| r.is_none())
    });
}

#[test]
fn look_connections_return_pending_slots() {
    let code = new_code();
    let desk = Desk::new(|_, _| {});
    let (h, snap) = host(&code, Some(desk));
    let mut mains = Vec::new();
    let mut looks = Vec::new();
    for id in ["a", "b", "c", "d"] {
        mains.push(client(h.addr, id, &code, None));
        wait("键鼠上线", || snap.lock().unwrap().links.contains_key(id));
        let (l, first) = open_look(h.addr, &code, id).unwrap();
        assert_eq!(first, LookDown::Setup { ver: VER, on: false, pcs: vec![] });
        looks.push(l);
    }
    // 这 4 条看屏幕连接不占未验证名额：第 5 台还能连上
    let _e = client(h.addr, "e", &code, None);
    let t = Instant::now();
    loop {
        for l in &mut looks {
            let _ = l.tx.send(&LookUp::Report(own(0.1, 0)));
        }
        if snap.lock().unwrap().links.contains_key("e") {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(2), "看屏幕连接占了未验证名额");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(mains);
}

#[test]
fn look_dies_when_main_is_replaced() {
    let code = new_code();
    let desk = Desk::new(|_, _| {});
    let (h, snap) = host(&code, Some(desk));
    let _m1 = open_main(h.addr, &code, "a");
    wait("键鼠上线", || snap.lock().unwrap().links.contains_key("a"));
    let (mut l, _) = open_look(h.addr, &code, "a").unwrap();
    let _m2 = open_main(h.addr, &code, "a");
    assert!(closes_within(&mut l, 3), "键鼠连接被顶替后旧 Look 应关闭");
}

#[test]
fn look_dies_when_main_disconnects() {
    let code = new_code();
    let desk = Desk::new(|_, _| {});
    let (h, snap) = host(&code, Some(desk));
    let (mtx, mrx, ms) = open_main(h.addr, &code, "a");
    wait("键鼠上线", || snap.lock().unwrap().links.contains_key("a"));
    let (mut l, _) = open_look(h.addr, &code, "a").unwrap();
    drop(mtx);
    drop(mrx);
    let _ = ms.shutdown(Shutdown::Both);
    drop(ms);
    assert!(closes_within(&mut l, 3), "键鼠断开后 Look 应关闭");
}

#[test]
fn look_dies_when_host_stops() {
    let code = new_code();
    let desk = Desk::new(|_, _| {});
    let (h, snap) = host(&code, Some(desk));
    let _m = open_main(h.addr, &code, "a");
    wait("键鼠上线", || snap.lock().unwrap().links.contains_key("a"));
    let (mut l, _) = open_look(h.addr, &code, "a").unwrap();
    drop_within(3, "Host 应在 3 秒内停止", h);
    assert!(closes_within(&mut l, 3), "Host 停止后 Look 应关闭");
}

#[test]
fn client_teardown_closes_look_stream() {
    let code = new_code();
    let closed = Arc::new(AtomicBool::new(false));
    let c2 = closed.clone();
    let addr = fake_host(
        &code,
        keep_main,
        move |mut tx, mut rx, _s| {
            if tx.send(&LookDown::Setup { ver: VER, on: false, pcs: vec![] }).is_err() {
                return;
            }
            // 之后不再发消息：被控会话结束时必须自己关掉这条流
            loop {
                match rx.recv_by::<LookUp>(Instant::now() + Duration::from_millis(150)) {
                    Ok(_) => {}
                    Err(e) if is_timeout(&e) => {}
                    Err(_) => {
                        c2.store(true, SeqCst);
                        return;
                    }
                }
            }
        },
    );
    let post = Post::new(|| {}, || {});
    let c = client(addr, "a", &code, Some(post.clone()));
    wait("看屏幕连上", || post.peer() == Peer::Ready);
    drop_within(3, "Client 应在 3 秒内停止", c);
    wait_for(2, "会话结束后看屏幕流应关闭", || closed.load(SeqCst));
}

#[test]
fn retry_after_bad_setup_is_slow() {
    let code = new_code();
    let conns = Arc::new(AtomicUsize::new(0));
    let closed_early = Arc::new(AtomicUsize::new(0));
    let (c2, e2) = (conns.clone(), closed_early.clone());
    let addr = fake_host(
        &code,
        keep_main,
        move |mut tx, mut rx, _s| {
            c2.fetch_add(1, SeqCst);
            // 不合法的设置（空编号）：被控应马上关掉这条流
            if tx.send(&LookDown::Setup { ver: VER, on: true, pcs: vec![(String::new(), "bad".to_string())] }).is_err() {
                return;
            }
            let t = Instant::now();
            let _ = rx.recv_by::<LookUp>(Instant::now() + Duration::from_secs(2));
            if t.elapsed() < Duration::from_secs(1) {
                e2.fetch_add(1, SeqCst);
            }
        },
    );
    let post = Post::new(|| {}, || {});
    let _c = client(addr, "a", &code, Some(post));
    wait("第一次看屏幕连接", || conns.load(SeqCst) >= 1);
    wait_for(3, "不合法设置后马上关流", || closed_early.load(SeqCst) >= 1);
    // 重试是 2 秒后，不能立刻连着来
    std::thread::sleep(Duration::from_millis(1200));
    assert!(conns.load(SeqCst) <= 2, "重试太快：连了 {} 次", conns.load(SeqCst));
}

#[test]
fn client_rate_limits_sends() {
    let code = new_code();
    let got: Arc<Mutex<Vec<(Instant, Report)>>> = Arc::new(Mutex::new(Vec::new()));
    let g2 = got.clone();
    let addr = fake_host(
        &code,
        keep_main,
        move |mut tx, mut rx, _s| {
            if tx.send(&LookDown::Setup { ver: VER, on: false, pcs: vec![] }).is_err() {
                return;
            }
            // 定时 Ping，免得被控 4 秒收不到消息
            let stop = Arc::new(AtomicBool::new(false));
            let st = stop.clone();
            let pinger = spawn(move || {
                while !st.load(SeqCst) {
                    if tx.send(&LookDown::Ping).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            });
            loop {
                match rx.recv_by::<LookUp>(Instant::now() + Duration::from_secs(3)) {
                    Ok(LookUp::Report(r)) => g2.lock().unwrap().push((Instant::now(), r)),
                    Err(_) => break,
                }
            }
            stop.store(true, SeqCst);
            let _ = pinger.join();
        },
    );
    let post = Post::new(|| {}, || {});
    let _c = client(addr, "a", &code, Some(post.clone()));
    wait("看屏幕连上", || post.peer() == Peer::Ready);
    wait("首条报告", || !got.lock().unwrap().is_empty());
    std::thread::sleep(Duration::from_millis(100));
    let before = got.lock().unwrap().len();

    // 300 毫秒里不停变：两次发送至少隔 100 毫秒，中间的变化合并成最新值
    let mut last = own(0.0, 0);
    let t = Instant::now();
    let mut i = 0u32;
    while t.elapsed() < Duration::from_millis(300) {
        i += 1;
        last = own((i % 100) as f32 / 100.0, i);
        post.set(last.clone());
        std::thread::yield_now();
    }
    wait("最后一份送到", || got.lock().unwrap().iter().any(|(_, r)| r == &last));
    let g = got.lock().unwrap();
    let sent = g.len() - before;
    assert!(sent <= 6, "变化没有限速，一共产生了 {sent} 条");
    assert_eq!(g.last().unwrap().1, last);
}

#[test]
fn eye_and_why_numbers_did_not_move() {
    let eye = |v: &Eye| postcard::to_stdvec(v).unwrap()[0];
    assert_eq!(eye(&Eye::Off(Why::Missing)), 0);
    assert_eq!(eye(&Eye::Recording), 1);
    assert_eq!(eye(&Eye::Nobody), 2);
    assert_eq!(eye(&Eye::Away), 3);
    assert_eq!(eye(&Eye::Own { off: 0.5 }), 4);
    assert_eq!(eye(&Eye::Other { pc: "a".into() }), 5);
    let why = |v: &Why| postcard::to_stdvec(v).unwrap()[0];
    assert_eq!(why(&Why::Missing), 0);
    assert_eq!(why(&Why::Disabled), 1);
    assert_eq!(why(&Why::Busy), 2);
    assert_eq!(why(&Why::Denied), 3);
    assert_eq!(why(&Why::Slow), 4);
    assert_eq!(why(&Why::Released), 5);
    assert_eq!(why(&Why::Idle), 6);
}

#[test]
fn main_disconnect_is_reported_at_once() {
    let code = new_code();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let (h, snap) = host(&code, Some(desk_log(&seen)));
    let (_mtx, _mrx, ms) = open_main(h.addr, &code, "a");
    wait("键鼠上线", || snap.lock().unwrap().links.contains_key("a"));
    // 这一头的看屏幕连接不关：主控也不能等它 4 秒超时
    let (mut l, _) = open_look(h.addr, &code, "a").unwrap();
    l.tx.send(&LookUp::Report(own(0.1, 0))).unwrap();
    wait("报告送到", || seen.lock().unwrap().iter().any(|(_, r)| r.is_some()));
    let _ = ms.shutdown(Shutdown::Both);
    wait_for(1, "断开后马上通知 None", || seen.lock().unwrap().last().is_some_and(|(_, r)| r.is_none()));
}

#[test]
fn silent_host_is_dropped_by_the_client() {
    let code = new_code();
    let addr = fake_host(&code, keep_main, |mut tx, _rx, s| {
        let _ = tx.send(&LookDown::Setup { ver: VER, on: true, pcs: vec![] });
        // 之后一直不出声，也不关
        std::thread::sleep(Duration::from_secs(12));
        drop(s);
    });
    let post = Post::new(|| {}, || {});
    let _c = client(addr, "a", &code, Some(post.clone()));
    wait("看屏幕连上", || post.peer() == Peer::Ready);
    let t = Instant::now();
    wait_for(6, "4 秒没消息应断开", || post.peer() == Peer::Offline);
    assert!(t.elapsed() > Duration::from_secs(3), "不应过早断开");
}

#[test]
fn a_setup_in_between_is_not_an_old_host() {
    let code = new_code();
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    // 第 1、3 次直接关，第 2 次先发设置再关：不算连续两次
    let addr = fake_host(&code, keep_main, move |mut tx, _rx, _s| {
        if n2.fetch_add(1, SeqCst) == 1 {
            let _ = tx.send(&LookDown::Setup { ver: VER, on: true, pcs: vec![] });
            std::thread::sleep(Duration::from_millis(200));
        }
    });
    let post = Post::new(|| {}, || {});
    let _c = client(addr, "a", &code, Some(post.clone()));
    wait_for(12, "第 3 次连接", || n.load(SeqCst) >= 3);
    std::thread::sleep(Duration::from_millis(400));
    assert_ne!(post.peer(), Peer::Old);
}
