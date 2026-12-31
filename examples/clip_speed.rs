//! 量图片在模拟 Wi-Fi 上从“复制”到“可以粘贴”要多久。不碰用户的剪贴板，只用本机回环网络。
//! 用法：clip_speed <位图文件（DIB 内容）> [每秒 MB] [单程延迟毫秒]

use joypass::client::{Client, ClientCfg, Sink};
use joypass::clip::*;
use joypass::host::{Host, HostCfg};
use joypass::layout::{Layout, Monitor};
use joypass::net::new_code;
use joypass::protocol::ToClient;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{channel, sync_channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{sleep, spawn};
use std::time::{Duration, Instant};

struct Got(Mutex<Sender<Arc<Content>>>);
impl Board for Got {
    fn show(&self, c: Arc<Content>, _: Fresh) {
        let _ = self.0.lock().unwrap().send(c);
    }
    fn paths(&self, _: Arc<Content>, _: Vec<std::path::PathBuf>, _: Fresh) {}
    fn clear(&self) {}
}
struct Nothing;
impl Sink for Nothing {
    fn handle(&mut self, _: &ToClient) {}
}

/// 单向转发：限速，并加上延迟。
fn pipe(mut from: TcpStream, mut to: TcpStream, rate: f64, delay: Duration) {
    let (tx, rx) = sync_channel::<(Instant, Vec<u8>)>(64);
    spawn(move || {
        while let Ok((at, b)) = rx.recv() {
            sleep(at.saturating_duration_since(Instant::now()));
            if to.write_all(&b).is_err() {
                return;
            }
        }
    });
    spawn(move || {
        let mut free = Instant::now();
        let mut b = vec![0; 32 << 10];
        while let Ok(n) = from.read(&mut b) {
            if n == 0 {
                return;
            }
            free = free.max(Instant::now()) + Duration::from_secs_f64(n as f64 / rate);
            sleep((free - Duration::from_millis(2)).saturating_duration_since(Instant::now()));
            if tx.send((free + delay, b[..n].to_vec())).is_err() {
                return;
            }
        }
    });
}
fn wifi(to: SocketAddr, rate: f64, delay: Duration) -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap();
    spawn(move || {
        for s in l.incoming().flatten() {
            let d = TcpStream::connect(to).unwrap();
            let _ = (s.set_nodelay(true), d.set_nodelay(true));
            pipe(s.try_clone().unwrap(), d.try_clone().unwrap(), rate, delay);
            pipe(d, s, rate, delay);
        }
    });
    a
}
fn mons() -> Vec<Monitor> {
    vec![Monitor { name: "1".into(), x: 0, y: 0, w: 1920, h: 1080, scale: 1.0, primary: true }]
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut dib = std::fs::read(&a[1]).unwrap();
    let rate = a.get(2).map_or(40.0, |s| s.parse().unwrap());
    let delay = Duration::from_secs_f64(a.get(3).map_or(2.5, |s| s.parse().unwrap()) / 1e3);
    let dir = std::env::temp_dir().join(format!("mc-speed-{}", new_dir_name()));
    let (h1, h2) = (Hub::new(true, dir.join("1"), || {}), Hub::new(true, dir.join("2"), || {}));
    let (tx, rx) = channel();
    h2.set_board(Box::new(Got(Mutex::new(tx))));
    let code = new_code();
    let cfg = HostCfg { id: "h".into(), name: "h".into(), code: code.clone(), layout: Layout::default(), bind: "127.0.0.1:0".parse().unwrap(), udp_port: None, hub: Some(h1.clone()), on_drag: None, look: None };
    let host = Host::start(cfg, mons, |_| {}).unwrap();
    let addr = wifi(host.addr, rate * 1e6, delay);
    let cfg = ClientCfg { id: "c".into(), name: "c".into(), code, addr: addr.to_string(), udp_port: 0, hub: Some(h2.clone()), look: None };
    let _c = Client::start(cfg, mons, Box::new(Nothing), || {});
    while h1.peers() == 0 || h2.peers() == 0 {
        sleep(Duration::from_millis(5));
    }
    println!("位图 {:.1} MB，网速 {rate} MB/s，往返 {:?}", dib.len() as f64 / 1e6, delay * 2);
    // 换个名字就会用旧的通用压缩，便于对比
    for (name, f) in [("旧压缩", Format::Named("old".into())), ("新压缩", Format::Std(cf::DIB))] {
        let mut ms = Vec::new();
        let mut sent = 0;
        for _ in 0..3 {
            // 每次改一点，免得被当成同一次复制
            dib[100] ^= 1 + ms.len() as u8;
            let raw = Raw { blobs: vec![(f.clone(), dib.clone())], files: vec![] };
            let t = Instant::now();
            h1.local(raw);
            let c = rx.recv_timeout(Duration::from_secs(20)).expect("没有收到");
            let v = c.blob(0).unwrap();
            ms.push(t.elapsed().as_millis());
            assert!(v == dib, "内容不一致");
            sent = c.meta.blobs[0].packed;
        }
        ms.sort();
        println!("{name}：传输 {:.1} MB，中位 {} 毫秒 {ms:?}", sent as f64 / 1e6, ms[1]);
    }
}
