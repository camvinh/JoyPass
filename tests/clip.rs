//! 内容共用的真实网络测试：一台主控、两台被控，剪贴板用假的，不碰用户的剪贴板。

use joypass::client::{Client, ClientCfg, Sink};
use joypass::clip::*;
use joypass::host::{Host, HostCfg, Snapshot};
use joypass::layout::{Layout, Monitor};
use joypass::net::new_code;
use joypass::protocol::{Key, ToClient};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
#[allow(clippy::type_complexity)]
struct Fake(Arc<Mutex<(Vec<Arc<Content>>, Vec<Vec<PathBuf>>, usize)>>);
impl Board for Fake {
    fn show(&self, c: Arc<Content>, fresh: Fresh) {
        if fresh() {
            self.0.lock().unwrap().0.push(c);
        }
    }
    fn paths(&self, _: Arc<Content>, f: Vec<PathBuf>, fresh: Fresh) {
        if fresh() {
            self.0.lock().unwrap().1.push(f);
        }
    }
    fn clear(&self) {
        self.0.lock().unwrap().2 += 1;
    }
}
impl Fake {
    fn text(&self) -> Option<String> {
        let s = self.0.lock().unwrap();
        let c = s.0.last()?;
        let i = c.meta.blobs.iter().position(|b| b.format == Format::Std(cf::UNICODETEXT))?;
        let w: Vec<u16> = c.blob(i).unwrap().as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        Some(String::from_utf16(&w).unwrap().trim_end_matches('\0').to_string())
    }
    fn last(&self) -> Arc<Content> {
        self.0.lock().unwrap().0.last().unwrap().clone()
    }
}

#[derive(Clone, Default)]
struct Keys(Arc<Mutex<Vec<Instant>>>);
impl Sink for Keys {
    fn handle(&mut self, m: &ToClient) {
        if matches!(m, ToClient::Key { .. }) {
            self.0.lock().unwrap().push(Instant::now());
        }
    }
}

fn mons() -> Vec<Monitor> {
    vec![Monitor { name: "1".into(), x: 0, y: 0, w: 1920, h: 1080, scale: 1.0, primary: true }]
}
fn wait(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        // 传 100 MB 的用例平时就要 10 秒左右，电脑忙时更慢
        assert!(t.elapsed() < Duration::from_secs(30), "超时: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn text(s: &str) -> Raw {
    let b = s.encode_utf16().chain(Some(0)).flat_map(|c| c.to_le_bytes()).collect();
    Raw { blobs: vec![(Format::Std(cf::UNICODETEXT), b)], files: vec![] }
}
fn noise(n: usize) -> Vec<u8> {
    let mut x = 0x9E3779B97F4A7C15u64;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

struct Node {
    hub: Arc<Hub>,
    board: Fake,
}
struct Net {
    // 顺序即析构顺序
    clients: Vec<Client>,
    host: Option<Host>,
    snap: Arc<Mutex<Snapshot>>,
    nodes: Vec<Node>,
    keys: Vec<Keys>,
    dir: PathBuf,
    code: String,
}
impl Drop for Net {
    fn drop(&mut self) {
        self.clients.clear();
        self.host = None;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn node(dir: &std::path::Path, i: usize, door: Option<Door>) -> Node {
    let hub = Hub::new_as(true, dir.join(format!("recv{i}")), door, || {});
    let board = Fake::default();
    hub.set_board(Box::new(board.clone()));
    Node { hub, board }
}
impl Net {
    /// 0 号是主控，其余是被控。
    fn new(n: usize) -> Net {
        Net::with(n, None)
    }
    /// 主控用 `door` 的身份读写文件。
    fn with(n: usize, door: Option<Door>) -> Net {
        let dir = std::env::temp_dir().join(format!("mc-test-{}", new_dir_name()));
        std::fs::create_dir_all(&dir).unwrap();
        let nodes: Vec<Node> = (0..n).map(|i| node(&dir, i, door.clone().filter(|_| i == 0))).collect();
        let snap = Arc::new(Mutex::new(Snapshot::default()));
        let (s2, code) = (snap.clone(), new_code());
        let cfg = HostCfg {
            id: "h".into(),
            name: "h".into(),
            code: code.clone(),
            layout: Layout::default(),
            bind: "127.0.0.1:0".parse().unwrap(),
            udp_port: None,
            hub: Some(nodes[0].hub.clone()), on_drag: None, look: None,
        };
        let host = Host::start(cfg, mons, move |s| *s2.lock().unwrap() = s).unwrap();
        let mut net = Net { clients: vec![], host: Some(host), snap, nodes, keys: vec![], dir, code };
        for i in 1..n {
            net.join(i);
        }
        wait("全部连上", || net.nodes[0].hub.peers() == n - 1 && net.nodes[1..].iter().all(|x| x.hub.peers() == 1));
        net
    }
    fn join(&mut self, i: usize) {
        let k = Keys::default();
        self.keys.push(k.clone());
        let cfg = ClientCfg {
            id: format!("c{i}"),
            name: format!("c{i}"),
            code: self.code.clone(),
            addr: self.host.as_ref().unwrap().addr.to_string(),
            udp_port: 0,
            hub: Some(self.nodes[i].hub.clone()),
            look: None,
        };
        self.clients.push(Client::start(cfg, mons, Box::new(k), || {}));
    }
    fn file(&self, name: &str, data: &[u8]) -> PathBuf {
        let p = self.dir.join(name);
        std::fs::write(&p, data).unwrap();
        p
    }
}

#[test]
fn text_reaches_every_machine_from_anyone() {
    let n = Net::new(3);
    for from in 0..3 {
        let s = format!("来自 {from} 的文字 😀");
        n.nodes[from].hub.local(text(&s));
        for to in (0..3).filter(|t| *t != from) {
            wait("收到文字", || n.nodes[to].board.text().as_deref() == Some(&s));
        }
    }
    std::thread::sleep(Duration::from_millis(300));
    for x in &n.nodes {
        assert_eq!(x.board.0.lock().unwrap().0.len(), 2, "自己复制的不应再写回来，也不应重复");
    }
}

#[test]
fn large_image_and_rich_formats_are_exact() {
    let n = Net::new(3);
    let (img, html) = (noise(20 << 20), b"Version:0.9\r\n<b>x</b>".to_vec());
    let mut raw = text("图");
    raw.blobs.push((Format::Named("PNG".into()), img.clone()));
    raw.blobs.push((Format::Named("HTML Format".into()), html.clone()));
    raw.blobs.push((Format::Named("空".into()), vec![]));
    n.nodes[1].hub.local(raw);
    wait("收到图片", || !n.nodes[2].board.0.lock().unwrap().0.is_empty());
    let c = n.nodes[2].board.last();
    assert!(c.blob(1).unwrap() == img);
    assert_eq!(c.blob(2).unwrap(), html);
    assert_eq!(c.blob(3).unwrap(), b"");
}

#[test]
fn small_files_are_ready_on_disk() {
    let n = Net::new(3);
    let d = n.dir.join("资料");
    std::fs::create_dir_all(d.join("空夹")).unwrap();
    let data = noise(3_000_001);
    std::fs::write(d.join("大.bin"), &data).unwrap();
    std::fs::write(d.join("零.txt"), b"").unwrap();
    let one = n.file("单个.txt", b"hi");
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::options().write(true).open(&one).unwrap().set_modified(old).unwrap();
    n.nodes[1].hub.local(Raw { blobs: vec![], files: vec![d, one] });
    wait("文件到齐", || !n.nodes[2].board.0.lock().unwrap().1.is_empty());
    let got = n.nodes[2].board.0.lock().unwrap().1[0].clone();
    let names: Vec<_> = got.iter().map(|p| p.file_name().unwrap().to_str().unwrap()).collect();
    assert_eq!(names, ["资料", "单个.txt"]);
    assert!(std::fs::read(got[0].join("大.bin")).unwrap() == data);
    assert_eq!(std::fs::read(got[0].join("零.txt")).unwrap(), b"");
    assert!(got[0].join("空夹").is_dir());
    assert_eq!(std::fs::metadata(&got[1]).unwrap().modified().unwrap(), old);
}

/// 取不到普通身份时，不往临时目录写，粘贴时才传。取到以后恢复自动传好。
#[test]
fn without_the_door_files_are_fetched_on_demand() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let open = Arc::new(AtomicBool::new(false));
    let o = open.clone();
    let door: Door = Arc::new(move |f| {
        let ok = o.load(SeqCst);
        if ok {
            f();
        }
        ok
    });
    let n = Net::with(2, Some(door));
    let raw = Raw { blobs: vec![], files: vec![n.file("a.txt", b"hello")] };
    n.nodes[1].hub.local(raw.clone());
    wait("收到清单", || !n.nodes[0].board.0.lock().unwrap().0.is_empty());
    let (hub, c) = (&n.nodes[0].hub, n.nodes[0].board.last());
    assert_eq!(c.read(Item::File(0), 0, 100).unwrap(), b"hello");
    // 拖动走的是这两个
    assert!(!hub.fits(&c));
    assert_eq!(hub.prepare(&c).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
    std::thread::sleep(Duration::from_millis(300));
    assert!(n.nodes[0].board.0.lock().unwrap().1.is_empty() && !hub.dir().exists());
    assert_eq!(hub.status().1, None, "不是错误，不必提示");

    open.store(true, SeqCst);
    n.nodes[1].hub.local(raw);
    wait("自动传好", || !n.nodes[0].board.0.lock().unwrap().1.is_empty());
    let got = n.nodes[0].board.0.lock().unwrap().1[0].clone();
    assert_eq!(std::fs::read(&got[0]).unwrap(), b"hello");
}

/// 普通程序能把管理员才能读的文件的路径放上剪贴板，所以复制的文件只用普通身份读。
#[test]
fn copied_files_are_read_only_through_the_door() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    let (open, used) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let (o, u) = (open.clone(), used.clone());
    let door: Door = Arc::new(move |f| {
        let ok = o.load(SeqCst);
        if ok {
            u.fetch_add(1, SeqCst);
            f();
        }
        ok
    });
    let n = Net::with(2, Some(door));
    let raw = Raw { blobs: vec![], files: vec![n.file("a.txt", b"hello")] };
    let (from, to) = (&n.nodes[0].hub, &n.nodes[1].board);
    from.local(raw.clone());
    wait("提示没有共用", || from.status().1.is_some());
    assert!(to.0.lock().unwrap().0.is_empty());
    // 没有文件的复制不受影响
    from.local(text("文字"));
    wait("收到文字", || to.text().as_deref() == Some("文字"));

    open.store(true, SeqCst);
    from.local(raw);
    wait("收到文件", || !to.0.lock().unwrap().1.is_empty());
    let got = to.0.lock().unwrap().1[0].clone();
    assert_eq!(std::fs::read(&got[0]).unwrap(), b"hello");
    assert!(used.load(SeqCst) >= 2, "列清单和读内容都要换身份");
}

#[test]
fn huge_file_is_fetched_on_demand_while_keys_stay_fast() {
    let n = Net::new(3);
    let p = n.file("很大.bin", b"start");
    let f = std::fs::File::options().write(true).open(&p).unwrap();
    f.set_len(6 << 30).unwrap();
    use std::os::windows::fs::FileExt;
    f.seek_write(b"end!", (6 << 30) - 4).unwrap();
    n.nodes[1].hub.local(Raw { blobs: vec![], files: vec![p] });
    wait("收到清单", || !n.nodes[2].board.0.lock().unwrap().0.is_empty());
    let c = n.nodes[2].board.last();
    assert_eq!(&c.read(Item::File(0), 0, 5).unwrap(), b"start");
    assert_eq!(&c.read(Item::File(0), (6 << 30) - 4, 100).unwrap(), b"end!", "超过 4 GB 的位置也要正确");

    // 边传大文件边打字
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (s2, c2) = (stop.clone(), c.clone());
    let puller = std::thread::spawn(move || {
        let (t, mut at) = (Instant::now(), 0u64);
        while !s2.load(std::sync::atomic::Ordering::SeqCst) {
            at += c2.read(Item::File(0), at, CHUNK).unwrap().len() as u64;
        }
        at as f64 / t.elapsed().as_secs_f64() / 1e6
    });
    let link = n.snap.lock().unwrap().links["c2"].clone();
    let mut worst = Duration::ZERO;
    for i in 0..100 {
        let t = Instant::now();
        link.send(ToClient::Key { key: Key { vk: 65, scan: 30, ext: false }, down: i % 2 == 0 }).unwrap();
        wait("按键", || n.keys[1].0.lock().unwrap().len() > i);
        worst = worst.max(n.keys[1].0.lock().unwrap()[i] - t);
        std::thread::sleep(Duration::from_millis(10));
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    println!("按键最大延迟 {worst:?}，同时传输 {:.0} MB/s", puller.join().unwrap());
    assert!(worst < Duration::from_millis(100), "{worst:?}");
    assert!(n.nodes[2].board.0.lock().unwrap().1.is_empty(), "大文件不应自动下载");
}

#[test]
fn simultaneous_copies_converge() {
    let n = Net::new(3);
    for round in 0..3 {
        std::thread::scope(|s| {
            for (i, x) in n.nodes.iter().enumerate() {
                s.spawn(move || x.hub.local(text(&format!("{round}-{i}"))));
            }
        });
        let ids = || n.nodes.iter().map(|x| x.hub.latest()).collect::<Vec<_>>();
        std::thread::sleep(Duration::from_millis(600));
        // 电脑忙时会慢一些，但最后一定要一致
        let t = Instant::now();
        loop {
            let now = ids();
            if now.iter().all(|i| *i == now[0]) {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(8), "同时复制后各台不一致: {now:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn echo_from_remote_desktop_tools_does_not_loop() {
    let n = Net::new(2);
    n.nodes[0].hub.local(text("一次"));
    wait("收到", || n.nodes[1].board.text().as_deref() == Some("一次"));
    let id = n.nodes[1].hub.latest();
    n.nodes[1].hub.local(text("一次"));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!((n.nodes[0].hub.latest(), n.nodes[1].hub.latest()), (id, id));
}

#[test]
fn reconnect_delivers_offline_copy_and_source_loss_is_an_error() {
    let mut n = Net::new(3);
    let p = n.file("a.bin", b"");
    std::fs::File::options().write(true).open(&p).unwrap().set_len(300 << 20).unwrap();
    n.nodes[1].hub.local(Raw { blobs: vec![], files: vec![p] });
    wait("清单", || !n.nodes[2].board.0.lock().unwrap().0.is_empty());
    let c = n.nodes[2].board.last();
    drop(n.clients.remove(0));
    wait("断开", || n.nodes[0].hub.peers() == 1);
    let t = Instant::now();
    assert!(c.read(Item::File(0), 0, CHUNK).is_err(), "来源离线后必须报错");
    assert!(t.elapsed() < Duration::from_secs(3), "报错要快");
    n.nodes[1].hub.local(text("离线时复制"));
    n.join(1);
    for i in [0, 2] {
        wait("补发", || n.nodes[i].board.text().as_deref() == Some("离线时复制"));
    }
}

#[test]
fn turning_off_stops_sharing_and_on_resumes() {
    let n = Net::new(2);
    n.nodes[1].hub.set_on(false);
    wait("断开", || n.nodes[0].hub.peers() == 0);
    n.nodes[0].hub.local(text("关着"));
    n.nodes[1].hub.local(text("关着2"));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!((n.nodes[0].board.text(), n.nodes[1].board.text()), (None, None));
    n.nodes[1].hub.set_on(true);
    wait("恢复", || n.nodes[0].hub.peers() == 1 && n.nodes[1].hub.peers() == 1);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(n.nodes[1].board.text(), None, "关闭期间剪贴板可能已是用户自己的内容，不能盖掉");
    n.nodes[0].hub.local(text("打开后"));
    wait("继续共用", || n.nodes[1].board.text().as_deref() == Some("打开后"));
}

#[test]
fn deleted_file_reports_instead_of_hanging() {
    let n = Net::new(2);
    let p = n.file("x.txt", b"hello");
    n.nodes[0].hub.local(Raw { blobs: vec![], files: vec![p.clone(), n.dir.join("不存在.txt")] });
    wait("本机提示", || n.nodes[0].hub.status().1.is_some());
    assert!(n.nodes[1].board.0.lock().unwrap().0.is_empty());
}

/// 断线重连一号被控。
fn bounce(n: &mut Net) {
    drop(n.clients.remove(0));
    wait("断开", || n.nodes[0].hub.peers() == 0);
    n.join(1);
    wait("重连", || n.nodes[0].hub.peers() == 1 && n.nodes[1].hub.peers() == 1);
    std::thread::sleep(Duration::from_millis(300));
}

#[test]
fn reconnect_never_overwrites_newer_local_copy() {
    let mut n = Net::new(2);
    n.nodes[0].hub.local(text("旧"));
    wait("收到", || n.nodes[1].board.text().as_deref() == Some("旧"));
    // 复制了不能共用的内容
    n.nodes[1].hub.local(Raw { blobs: vec![], files: vec!["C:\\".into()] });
    bounce(&mut n);
    assert_eq!(n.nodes[1].board.0.lock().unwrap().0.len(), 1, "旧内容盖掉了用户刚复制的");
    // 保密内容
    n.nodes[0].hub.local(text("旧2"));
    wait("收到", || n.nodes[1].board.text().as_deref() == Some("旧2"));
    n.nodes[1].hub.touch();
    bounce(&mut n);
    assert_eq!(n.nodes[1].board.0.lock().unwrap().0.len(), 2);
}

#[test]
fn copy_interrupted_midway_is_sent_again() {
    let mut n = Net::new(2);
    n.nodes[0].hub.local(text("旧"));
    wait("收到", || n.nodes[1].board.text().as_deref() == Some("旧"));
    n.nodes[1].hub.local(Raw { blobs: vec![(Format::Named("PNG".into()), noise(100 << 20))], files: vec![] });
    wait("开始传", || n.nodes[0].hub.latest() == n.nodes[1].hub.latest());
    assert!(n.nodes[0].board.0.lock().unwrap().0.is_empty(), "用例要求在传完前断开");
    bounce(&mut n);
    wait("补发", || !n.nodes[0].board.0.lock().unwrap().0.is_empty());
    assert_eq!(n.nodes[1].board.0.lock().unwrap().0.len(), 1, "主控的旧内容不应发回来");
}

#[test]
fn private_copy_stops_older_files_in_transit() {
    let n = Net::new(2);
    let p = n.file("f.bin", &noise(60 << 20));
    n.nodes[0].hub.local(Raw { blobs: vec![], files: vec![p] });
    wait("清单", || !n.nodes[1].board.0.lock().unwrap().0.is_empty());
    n.nodes[1].hub.touch();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(n.nodes[1].board.0.lock().unwrap().1.is_empty(), "较早的文件盖掉了刚复制的密码");
}

#[test]
fn file_being_copied_survives_later_drags() {
    let n = Net::new(3);
    let p = n.file("大.bin", b"");
    std::fs::File::options().write(true).open(&p).unwrap().set_len(1 << 30).unwrap();
    let id = n.nodes[1].hub.publish_drag(Raw { blobs: vec![], files: vec![p] }).unwrap();
    let wait_s = Duration::from_secs(5);
    n.nodes[0].hub.pull_drag("c1", id);
    n.nodes[2].hub.pull_drag("host", id);
    let c = n.nodes[2].hub.drag_content(id, wait_s, &|| true).unwrap();
    assert_eq!(c.read(Item::File(0), 0, 10).unwrap().len(), 10);
    for i in 0..6 {
        let t = n.nodes[1].hub.publish_drag(text(&format!("文字{i}"))).unwrap();
        n.nodes[0].hub.pull_drag("c1", t);
        n.nodes[2].hub.pull_drag("host", t);
        assert_eq!(n.nodes[2].hub.drag_content(t, wait_s, &|| true).unwrap().meta.blobs.len(), 1);
    }
    assert_eq!(c.read(Item::File(0), 500 << 20, 10).unwrap().len(), 10, "后来的拖动不能打断正在传的文件");
}

#[test]
fn copy_from_host_interrupted_midway_is_sent_again() {
    let mut n = Net::new(2);
    n.nodes[0].hub.local(Raw { blobs: vec![(Format::Named("PNG".into()), noise(100 << 20))], files: vec![] });
    wait("开始传", || n.nodes[0].hub.latest() == n.nodes[1].hub.latest());
    assert!(n.nodes[1].board.0.lock().unwrap().0.is_empty(), "用例要求在传完前断开");
    bounce(&mut n);
    wait("补发", || !n.nodes[1].board.0.lock().unwrap().0.is_empty());
}

/// 文件传到一半出错时，不能把旧文件再发回去，盖掉之后复制的密码。
#[test]
fn failed_files_are_not_echoed_over_newer_private_copy() {
    let n = Net::new(3);
    let p = n.file("f.bin", &noise(150 << 20));
    n.nodes[1].hub.local(Raw { blobs: vec![], files: vec![p.clone()] });
    wait("清单", || n.nodes[2].board.0.lock().unwrap().0.len() == 1);
    n.nodes[1].hub.touch();
    std::fs::File::options().write(true).open(&p).unwrap().set_len(0).unwrap();
    wait("失败提示", || n.nodes[0].hub.status().1.is_some() && n.nodes[2].hub.status().1.is_some());
    std::thread::sleep(Duration::from_millis(300));
    let shown: Vec<_> = n.nodes.iter().map(|x| x.board.0.lock().unwrap().0.len()).collect();
    assert_eq!(shown, [1, 0, 1]);
}

#[test]
fn lost_ack_does_not_bring_back_an_old_copy() {
    let mut n = Net::new(3);
    n.nodes[1].hub.local(text("旧"));
    wait("收到", || n.nodes[2].board.text().as_deref() == Some("旧"));
    drop(n.clients.remove(0));
    wait("断开", || n.nodes[0].hub.peers() == 1);
    n.nodes[1].hub.lose_ack();
    n.nodes[0].hub.local(text("新"));
    wait("新的", || n.nodes[2].board.text().as_deref() == Some("新"));
    n.join(1);
    wait("被控补上新的", || n.nodes[1].board.text().as_deref() == Some("新"));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(n.nodes[2].board.text().as_deref(), Some("新"));
    assert_eq!(n.nodes[0].board.0.lock().unwrap().0.len(), 1, "主控收到旧内容一次，不应再收");
}

#[test]
fn duplicate_png_is_not_sent_and_its_echo_does_not_loop() {
    let n = Net::new(3);
    let (w, h) = (300u32, 200u32);
    let mut rgb = noise((w * h * 3) as usize);
    rgb.iter_mut().for_each(|b| *b = 100 + (*b & 3));
    let mut dib = vec![0u8; 40];
    dib[0] = 40;
    dib[4..8].copy_from_slice(&w.to_le_bytes());
    dib[8..12].copy_from_slice(&h.to_le_bytes());
    (dib[12], dib[14]) = (1, 32);
    rgb.chunks(3).for_each(|p| dib.extend_from_slice(&[p[2], p[1], p[0], 255]));
    let mut file = Vec::new();
    let mut e = png::Encoder::new(&mut file, w, h);
    e.set_color(png::ColorType::Rgb);
    e.set_compression(png::Compression::NoCompression);
    e.write_header().unwrap().write_image_data(&rgb).unwrap();
    let raw = Raw { blobs: vec![(Format::Std(cf::DIB), dib.clone()), (Format::Named("PNG".into()), file)], files: vec![] };
    n.nodes[1].hub.local(raw.clone());
    wait("收到图片", || !n.nodes[2].board.0.lock().unwrap().0.is_empty());
    let c = n.nodes[2].board.last();
    assert_eq!(c.meta.blobs.len(), 1, "重复的 PNG 不该传");
    assert!(c.meta.blobs[0].image && c.meta.blobs[0].packed < c.meta.blobs[0].size / 2);
    assert!(c.blob(0).unwrap() == dib);
    // 来源电脑上的远程软件把同一份内容又放了一遍
    n.nodes[1].hub.local(raw);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(n.nodes[2].board.0.lock().unwrap().0.len(), 1);
}
