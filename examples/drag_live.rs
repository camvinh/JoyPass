//! 跨屏拖动实机测试。会占用鼠标约 20 秒，所以只在用户 60 秒没动键鼠时开始，用户一动就停。
//!
//! 来源和目标是另一个程序的两个小窗口；中间是两个 Hub 和真实加密连接。
//! 用法：drag_live tests/ps/drag.ps1 [最多等待空闲的秒数] [--helper]
//! --helper：拖放在小进程里做，和以管理员身份运行时一样（但两边权限相同）

use joypass::client::{Client, ClientCfg, Sink};
use joypass::clip::{new_dir_name, Hub};
use joypass::host::{Host, HostCfg};
use joypass::layout::{Layout, Monitor};
use joypass::net::new_code;
use joypass::protocol::ToClient;
use joypass::win::{self, drag::Drag, inject};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, GetLastInputInfo, LASTINPUTINFO, VK_LBUTTON};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// 40 MB 全是 7 的文件的 SHA-256
const HASH: &str = "BFD1B483F7DBEAC112F74C31C80C5E586D93EAF8130110B7A6053658A09C328B";

enum How {
    None,
    Drop,
    Click,
    Ask,
    Leave(u64),
}

struct Nop;
impl Sink for Nop {
    fn handle(&mut self, _: &ToClient) {}
}
fn mons() -> Vec<Monitor> {
    vec![Monitor { name: "1".into(), x: 0, y: 0, w: 1920, h: 1080, scale: 1.0, primary: true }]
}
fn nap(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}
fn idle_ms() -> u32 {
    let mut l = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        GetLastInputInfo(&mut l);
        GetTickCount().wrapping_sub(l.dwTime)
    }
}
fn cursor() -> (i32, i32) {
    let mut p = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}
fn center(title: &str) -> (i32, i32) {
    let t = win::wide(title);
    let mut r: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(FindWindowW(std::ptr::null(), t.as_ptr()), &mut r) };
    ((r.left + r.right) / 2, (r.top + r.bottom) / 2)
}

struct Rig {
    out: Receiver<String>,
    home: (i32, i32),
    at: (i32, i32),
}
impl Drop for Rig {
    fn drop(&mut self) {
        inject::left(false);
        unsafe { SetCursorPos(self.home.0, self.home.1) };
    }
}
impl Rig {
    fn go(&mut self, p: (i32, i32)) {
        let c = cursor();
        if (c.0 - self.at.0).abs() + (c.1 - self.at.1).abs() > 6 {
            panic!("用户在动鼠标，停止测试");
        }
        unsafe { SetCursorPos(p.0, p.1) };
        self.at = p;
        inject::jiggle();
        nap(30);
    }
    fn line(&self, what: &str) -> String {
        while let Ok(l) = self.out.recv_timeout(Duration::from_secs(6)) {
            if l.starts_with(what) {
                return l;
            }
        }
        format!("（没有等到：{what}）")
    }
}

fn main() {
    if win::helper::run_if_asked() {
        return;
    }
    win::init_dpi();
    let far = std::env::args().any(|a| a == "--helper");
    let mut a = std::env::args().skip(1);
    let script = a.next().expect("缺少脚本");
    let wait: u64 = a.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let t = Instant::now();
    while idle_ms() < 60_000 {
        if t.elapsed().as_secs() >= wait {
            println!("用户正在使用电脑，未测试");
            std::process::exit(3);
        }
        nap(500);
    }

    let dir = std::env::temp_dir().join(format!("mc-drag-{}", new_dir_name()));
    std::fs::create_dir_all(dir.join("夹\\子")).unwrap();
    std::fs::write(dir.join("夹\\子\\a.txt"), b"a").unwrap();
    std::fs::write(dir.join("图.bin"), vec![7u8; 40 << 20]).unwrap();
    std::fs::File::create(dir.join("大.bin")).unwrap().set_len(300 << 20).unwrap();
    // 压缩不了的内容，传得慢一些，才有时间在传输中点击
    let mut x = 88172645463325252u64;
    let noise: Vec<u8> = (0..(190usize << 17)).flat_map(|_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()
    }).collect();
    std::fs::write(dir.join("乱.bin"), noise).unwrap();
    let hubs = [Hub::new(true, dir.join("r0"), || {}), Hub::new(true, dir.join("r1"), || {})];
    let code = new_code();
    let cfg = HostCfg {
        id: "h".into(),
        name: "h".into(),
        code: code.clone(),
        layout: Layout::default(),
        bind: "127.0.0.1:0".parse().unwrap(),
        udp_port: None,
        hub: Some(hubs[0].clone()),
        on_drag: None,
        look: None,
    };
    let host = Host::start(cfg, mons, |_| {}).unwrap();
    let c = ClientCfg { id: "c".into(), name: "c".into(), code, addr: host.addr.to_string(), udp_port: 0, hub: Some(hubs[1].clone()), look: None };
    let client = Client::start(c, mons, Box::new(Nop), || {});
    while !hubs[0].linked("c") || !hubs[1].linked("host") {
        nap(10);
    }
    let new = if far { Drag::with_helper } else { Drag::new };
    let (from, to) = (new(hubs[0].clone()), new(hubs[1].clone()));
    let t = Instant::now();
    while far && !(from.helper_ready() && to.helper_ready()) {
        assert!(t.elapsed().as_secs() < 30, "小进程没有启动");
        nap(10);
    }
    if far {
        println!("两个小进程已启动，用时 {:?}", t.elapsed());
    }

    let mut ps = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File", &script, dir.to_str().unwrap()])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, out) = channel();
    let so = ps.stdout.take().unwrap();
    std::thread::spawn(move || BufReader::new(so).lines().map_while(Result::ok).all(|l| tx.send(l).is_ok()));
    let (home, start) = (cursor(), Instant::now());
    let mut r = Rig { out, home, at: home };
    let body = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        println!("{}", r.line("就绪"));
        nap(300);
        let (src, dst) = (center("mc-drag-src"), center("mc-drag-dst"));
        let ok = |name: &str, good: bool, info: String| println!("{}  {name}  {info}", if good { "通过" } else { "失败" });
        // (名称, 怎么放, 放下后应看到)
        let cases: [(&str, How, &str); 14] = [
            ("没有拖内容", How::None, ""),
            ("文字", How::Drop, "拖动的文字 😀"),
            ("网页链接", How::Drop, "链接|网页|https://example.com/"),
            ("图片", How::Drop, "图 800x600 255"),
            ("文件和文件夹", How::Drop, "夹:2|图.bin="),
            ("超过 200 MB 的文件", How::Drop, "虚拟文件"),
            ("带格式的文字", How::Drop, "格式文字|粗"),
            ("传输中乱点", How::Click, ""),
            ("放下后弹窗", How::Ask, "弹窗"),
            ("经过后离开 300 毫秒", How::Leave(300), ""),
            ("经过后离开 60 毫秒", How::Leave(60), ""),
            ("经过后离开 25 毫秒", How::Leave(25), ""),
            ("经过后离开 8 毫秒", How::Leave(8), ""),
            ("经过后离开 0 毫秒", How::Leave(0), ""),
        ];
        for (name, how, want) in cases {
            r.go(src);
            inject::left(true);
            nap(120);
            let t = Instant::now();
            let (tx, rx) = channel();
            from.probe(move |id| {
                let _ = tx.send(id);
            });
            let id = rx.recv_timeout(Duration::from_secs(5)).expect("探测没有答复");
            let probe = t.elapsed();
            let (How::Drop | How::Click | How::Ask | How::Leave(_), Some(id)) = (&how, id) else {
                inject::left(false);
                ok(name, matches!(how, How::None) && id.is_none(), format!("探测 {probe:?}"));
                r.line("来源");
                continue;
            };
            let left = r.line("来源");
            if left != "来源 None" {
                ok(name, false, format!("原来的拖动没有取消：{left}"));
            }
            r.go(dst);
            let t = Instant::now();
            to.hub().pull_drag("host", id);
            to.enter(id);
            match how {
                // 立刻松手，不等内容传完：真实用户也可能这样
                How::Drop => {
                    to.drop_here();
                    let l = r.line("放下");
                    let hash = l.split('=').nth(1).is_none_or(|h| h == HASH);
                    ok(name, l.starts_with(&format!("放下 {want}")) && hash, format!("探测 {probe:?}，放下 {:?}  {l}", t.elapsed()));
                }
                How::Ask => {
                    to.drop_here();
                    let l = r.line("处理中");
                    nap(50);
                    let free = !to.dropping() && !to.leave() && !to.drop_here();
                    let l2 = r.line("放下");
                    ok(name, free && l2 == "放下 弹窗", format!("弹窗期间点击不被拦：{free}  {l} {l2}"));
                }
                How::Click => {
                    to.drop_here();
                    nap(120);
                    // 等于那台电脑自己的鼠标点了一下
                    inject::left(false);
                    nap(2500);
                    let l: Vec<_> = r.out.try_iter().collect();
                    ok(name, l.is_empty(), format!("残缺的文件不应放下 {l:?}"));
                }
                How::Leave(ms) => {
                    nap(ms);
                    to.leave();
                    nap(700);
                    let l: Vec<_> = r.out.try_iter().collect();
                    ok(name, l.is_empty(), format!("{l:?}"));
                }
                How::None => {}
            }
            nap(60);
            if unsafe { GetAsyncKeyState(VK_LBUTTON as i32) } < 0 {
                ok(name, false, "左键卡在按下状态".into());
                inject::left(false);
            }
        }
    }));
    drop(r);
    println!("占用鼠标 {:?}{}", start.elapsed(), if body.is_err() { "，中途停止" } else { "" });
    let _ = ps.kill();
    let _ = ps.wait();
    drop(client);
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
