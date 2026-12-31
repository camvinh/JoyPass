//! 真实 TCP 回环测试：主控 + 被控，不碰本机键鼠。

use joypass::client::{Client, ClientCfg, Sink, Status};
use joypass::host::{Host, HostCfg, Snapshot};
use joypass::layout::{Layout, Monitor};
use joypass::net::new_code;
use joypass::protocol::{Key, ToClient};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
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
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(8), "超时: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn host(code: &str) -> (Host, Arc<Mutex<Snapshot>>) {
    let snap = Arc::new(Mutex::new(Snapshot::default()));
    let s2 = snap.clone();
    let cfg = HostCfg {
        id: "host".into(),
        name: "主控".into(),
        code: code.into(),
        layout: Layout::default(),
        bind: "127.0.0.1:0".parse().unwrap(),
        udp_port: None,
        hub: None, on_drag: None, look: None,
    };
    (Host::start(cfg, mons, move |s| *s2.lock().unwrap() = s).unwrap(), snap)
}

fn client(h: &Host, id: &str, code: &str, rec: Rec) -> Client {
    client_at(h.addr, id, code, rec)
}

fn client_at(addr: std::net::SocketAddr, id: &str, code: &str, rec: Rec) -> Client {
    let cfg = ClientCfg { id: id.into(), name: id.into(), code: code.into(), addr: addr.to_string(), udp_port: 0, hub: None, look: None };
    Client::start(cfg, mons, Box::new(rec), || {})
}

#[test]
fn input_arrives_in_order_and_disconnect_releases_keys() {
    let code = new_code();
    let (h, snap) = host(&code);
    let rec = Rec::default();
    let c = client(&h, "a", &code, rec.clone());
    wait("上线", || snap.lock().unwrap().links.contains_key("a"));
    wait("状态", || c.status() == Status::Connected("主控".into()));
    assert_eq!(h.view().1, vec![true, true]);

    let link = snap.lock().unwrap().links["a"].clone();
    let key = Key { vk: 65, scan: 30, ext: false };
    for i in 0..500 {
        link.send(ToClient::Move { x: i, y: i }).unwrap();
    }
    link.send(ToClient::Key { key, down: true }).unwrap();
    link.send(ToClient::Move { x: 7, y: 7 }).unwrap();
    link.send(ToClient::Key { key, down: false }).unwrap();
    wait("收到输入", || rec.0.lock().unwrap().contains(&ToClient::Key { key, down: false }));
    {
        let got = rec.0.lock().unwrap();
        // 移动可以合并，但按键前的最后位置和顺序必须准确
        assert_eq!(
            got[got.len() - 4..],
            [
                ToClient::Move { x: 499, y: 499 },
                ToClient::Key { key, down: true },
                ToClient::Move { x: 7, y: 7 },
                ToClient::Key { key, down: false }
            ]
        );
    }

    drop(h);
    wait("断线松键", || rec.0.lock().unwrap().last() == Some(&ToClient::ReleaseAll));
}

#[test]
fn wrong_code_is_rejected() {
    let (h, snap) = host(&new_code());
    let c = client(&h, "a", &new_code(), Rec::default());
    wait("报错", || matches!(c.status(), Status::Failed(m) if m.contains("配对码")));
    assert!(snap.lock().unwrap().links.is_empty());
    assert_eq!(h.view().0.machines.len(), 1);
}

#[test]
fn client_leaving_goes_offline_but_keeps_its_place() {
    let code = new_code();
    let (h, snap) = host(&code);
    let c = client(&h, "a", &code, Rec::default());
    wait("上线", || snap.lock().unwrap().links.contains_key("a"));
    h.place("a", 0.0, -1080.0);
    drop(c);
    wait("下线", || snap.lock().unwrap().links.is_empty());
    let (l, on) = h.view();
    assert_eq!(on, vec![true, false]);
    assert_eq!((l.machines[1].ox, l.machines[1].oy), (0.0, -1080.0));

    let _c = client(&h, "a", &code, Rec::default());
    wait("重新上线", || snap.lock().unwrap().links.contains_key("a"));
    assert_eq!(h.view().0.machines[1].oy, -1080.0);
}

#[test]
fn garbage_does_not_hurt_other_clients() {
    let code = new_code();
    let (h, snap) = host(&code);
    for junk in [&b"GET / HTTP/1.1\r\n\r\n"[..], &[0xff; 64], &[0, 0], &[0, 5, 1]] {
        let mut s = TcpStream::connect(h.addr).unwrap();
        s.write_all(junk).unwrap();
        let _ = s.shutdown(std::net::Shutdown::Write);
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut b = Vec::new();
        let _ = s.read_to_end(&mut b);
        assert!(b.is_empty(), "未认证的对方不应收到任何数据");
    }
    let _c = client(&h, "a", &code, Rec::default());
    wait("正常电脑仍能连接", || snap.lock().unwrap().links.contains_key("a"));
}

#[test]
fn port_is_free_right_after_host_stops() {
    let start = |bind: std::net::SocketAddr, udp| {
        let cfg = HostCfg { id: "h".into(), name: "h".into(), code: new_code(), layout: Layout::default(), bind, udp_port: Some(udp), hub: None, on_drag: None, look: None };
        Host::start(cfg, mons, |_| {}).unwrap()
    };
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let first = start("127.0.0.1:0".parse().unwrap(), udp);
    let addr = first.addr;
    drop(first);
    for _ in 0..5 {
        let h = start(addr, udp);
        assert!(h.discovery_ok);
    }
}

#[test]
fn slow_unauthenticated_connections_cannot_lock_out_real_ones() {
    let code = new_code();
    let (h, snap) = host(&code);
    let mut evil: Vec<_> = (0..40)
        .filter_map(|_| {
            let mut s = TcpStream::connect(h.addr).ok()?;
            s.write_all(&[0, 100]).ok()?;
            Some(s)
        })
        .collect();
    let _c = client(&h, "a", &code, Rec::default());
    let t = Instant::now();
    while !snap.lock().unwrap().links.contains_key("a") {
        assert!(t.elapsed() < Duration::from_secs(10), "正常电脑被挡在外面");
        for s in &mut evil {
            let _ = s.write_all(&[1]);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn number_of_machines_is_limited() {
    let code = new_code();
    let (h, snap) = host(&code);
    let all: Vec<_> = (0..20).map(|i| client(&h, &format!("m{i}"), &code, Rec::default())).collect();
    wait("到达上限", || snap.lock().unwrap().links.len() == 15);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(h.view().0.machines.len(), 16);

    // 停止必须很快返回：曾因关闭复制的套接字失败而永远卡住
    let t = Instant::now();
    let stops: Vec<_> = all.into_iter().map(|c| std::thread::spawn(move || drop(c))).collect();
    wait("全部停止", || stops.iter().all(|s| s.is_finished()));
    assert!(t.elapsed() < Duration::from_secs(5));
}

/// 可以暂停的转发，模拟无线网卡住。暂停期间的数据不丢，恢复后送达。返回地址、暂停开关、连接次数。
fn shaky(to: std::net::SocketAddr) -> (std::net::SocketAddr, Arc<AtomicBool>, Arc<AtomicUsize>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (addr, hold, count) = (l.local_addr().unwrap(), Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let (h, n) = (hold.clone(), count.clone());
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            n.fetch_add(1, SeqCst);
            let Ok(d) = TcpStream::connect(to) else { continue };
            for (mut a, mut b) in [(s.try_clone().unwrap(), d.try_clone().unwrap()), (d, s)] {
                let h = h.clone();
                std::thread::spawn(move || {
                    let mut buf = [0; 4096];
                    while let Ok(n @ 1..) = a.read(&mut buf) {
                        while h.load(SeqCst) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        if b.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = b.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
    (addr, hold, count)
}

fn stall(secs: f32, returned: bool) {
    let code = new_code();
    let (h, snap) = host(&code);
    let (addr, hold, count) = shaky(h.addr);
    let rec = Rec::default();
    let c = client_at(addr, "a", &code, rec.clone());
    let online = || snap.lock().unwrap().links.contains_key("a");
    wait("上线", online);
    let key = Key { vk: 65, scan: 30, ext: false };
    let send = |m| snap.lock().unwrap().links["a"].send(m).unwrap();
    send(ToClient::Key { key, down: true });
    wait("按下", || rec.0.lock().unwrap().contains(&ToClient::Key { key, down: true }));

    hold.store(true, SeqCst);
    let t = Instant::now();
    // 停顿刚开始时又按了一个键，它会在恢复后才送到
    let late = Key { vk: 66, scan: 48, ext: false };
    send(ToClient::Key { key: late, down: true });
    wait("停顿时松键", || rec.0.lock().unwrap().last() == Some(&ToClient::ReleaseAll));
    assert!(t.elapsed() < Duration::from_secs(4));
    // 被控先松键，紧接着才改状态，所以要等一下
    wait("显示没有响应", || matches!(c.status(), Status::Failed(m) if m.contains("没有响应")));
    std::thread::sleep(Duration::from_secs_f32(secs).saturating_sub(t.elapsed()));
    assert_eq!(online(), !returned, "停顿 {secs} 秒时键鼠是否还给主控");
    hold.store(false, SeqCst);

    wait("恢复", || online() && c.status() == Status::Connected("主控".into()));
    wait("迟到的按键", || rec.0.lock().unwrap().contains(&ToClient::Key { key: late, down: true }));
    if returned {
        // 主控已经收回键鼠，不会再发抬起，必须补一次松开
        wait("补松键", || rec.0.lock().unwrap().last() == Some(&ToClient::ReleaseAll));
    }
    send(ToClient::Move { x: 3, y: 4 });
    wait("继续可用", || rec.0.lock().unwrap().last() == Some(&ToClient::Move { x: 3, y: 4 }));
    assert_eq!(count.load(SeqCst), 1, "不应重新连接");
}

#[test]
fn short_stall_keeps_the_connection() {
    stall(4.0, false);
}

#[test]
fn long_stall_returns_the_mouse_but_keeps_the_connection() {
    stall(7.0, true);
}

#[test]
fn dead_network_is_noticed_and_reconnects() {
    let code = new_code();
    let (h, snap) = host(&code);
    let (addr, hold, count) = shaky(h.addr);
    let _c = client_at(addr, "a", &code, Rec::default());
    wait("上线", || snap.lock().unwrap().links.contains_key("a"));
    hold.store(true, SeqCst);
    let t = Instant::now();
    while count.load(SeqCst) == 1 {
        assert!(t.elapsed() < Duration::from_secs(20), "一直没有发现断线");
        std::thread::sleep(Duration::from_millis(20));
    }
    hold.store(false, SeqCst);
    wait("重新上线", || snap.lock().unwrap().links.contains_key("a"));
}
