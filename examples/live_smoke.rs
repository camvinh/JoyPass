//! 本机实测：真实钩子 + 真实网络 + 只做记录的假被控。
//! 会短暂移动本机鼠标（约 3 秒），按键只用 F24。
//! 运行：cargo run --example live_smoke

use joypass::clip::Hub;
use joypass::client::{Client, ClientCfg, Sink};
use joypass::host::{Host, HostCfg};
use joypass::layout::{Layout, Monitor};
use joypass::protocol::{Button, ToClient};
use joypass::win::{self, drag::Drag, hook::Hook};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

struct Rec(Arc<Mutex<Vec<ToClient>>>);
impl Sink for Rec {
    fn handle(&mut self, m: &ToClient) {
        self.0.lock().unwrap().push(m.clone());
    }
}

fn mouse(dx: i32, dy: i32, flags: u32) {
    let mi = MOUSEINPUT { dx, dy, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 };
    let i = INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } };
    unsafe { SendInput(1, &i, size_of::<INPUT>() as i32) };
}
fn f24(up: bool) {
    let ki = KEYBDINPUT { wVk: VK_F24, wScan: 0x76, dwFlags: if up { KEYEVENTF_KEYUP } else { 0 }, time: 0, dwExtraInfo: 0 };
    let i = INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } };
    unsafe { SendInput(1, &i, size_of::<INPUT>() as i32) };
}
fn cursor() -> (i32, i32) {
    let mut p = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}
fn last_input() -> u32 {
    let mut l = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe { GetLastInputInfo(&mut l) };
    l.dwTime
}
fn nap(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn main() {
    win::init_dpi();
    let ms = win::monitors();
    println!("本机显示屏: {ms:?}");
    let p = ms.iter().find(|m| m.primary).unwrap().clone();

    let hook = Hook::start(Drag::new(Hub::new(false, std::env::temp_dir().join("mc-none"), || {})), || {}).unwrap();
    let up = hook.updater();
    let cfg = HostCfg {
        id: "me".into(),
        name: "me".into(),
        code: "K".into(),
        layout: Layout::default(),
        bind: "127.0.0.1:0".parse().unwrap(),
        udp_port: None,
        hub: None,
        on_drag: None,
        look: None,
    };
    let host = Host::start(cfg, win::monitors, move |s| up.update(s)).unwrap();
    let got = Arc::new(Mutex::new(vec![]));
    let fake = || vec![Monitor { name: "1".into(), x: 0, y: 0, w: 3840, h: 2160, scale: 2.0, primary: true }];
    let ccfg = ClientCfg { id: "up".into(), name: "上面的电脑".into(), code: "K".into(), addr: host.addr.to_string(), udp_port: 0, hub: None, look: None };
    let client = Client::start(ccfg, fake, Box::new(Rec(got.clone())), || {});
    let t = Instant::now();
    while host.view().1.len() < 2 {
        assert!(t.elapsed() < Duration::from_secs(5), "未连上");
        nap(10);
    }
    host.place("up", 0.0, -1080.0);
    nap(100);
    let active = || hook.active.lock().unwrap().clone();
    let before = cursor();
    let x = p.x + (p.w / 4).min(1000);

    // 1. 从上边移出
    unsafe { SetCursorPos(x, p.y + 3) };
    nap(30);
    for _ in 0..4 {
        mouse(0, -5, MOUSEEVENTF_MOVE);
        nap(15);
    }
    nap(50);
    let entered = active();
    let parked = cursor();
    println!("上移后控制: {entered:?}，本机光标停在 {parked:?}");

    // 2. 键鼠只对远端生效
    got.lock().unwrap().clear();
    let idle0 = last_input();
    nap(40);
    mouse(40, -40, MOUSEEVENTF_MOVE);
    nap(20);
    println!("被拦截的输入是否刷新系统空闲计时: {}", last_input() != idle0);
    mouse(0, 0, MOUSEEVENTF_LEFTDOWN);
    mouse(0, 0, MOUSEEVENTF_LEFTUP);
    f24(false);
    nap(20);
    let leaked = unsafe { GetAsyncKeyState(VK_F24 as i32) } as u16 & 0x8000 != 0;
    f24(true);
    nap(80);
    let still = cursor();
    let events: Vec<_> = got.lock().unwrap().iter().filter(|m| **m != ToClient::Ping).cloned().collect();
    println!("远端收到: {events:?}");

    // 3. 从下边移回
    for _ in 0..40 {
        if active().is_none() {
            break;
        }
        mouse(0, 40, MOUSEEVENTF_MOVE);
        nap(10);
    }
    nap(50);
    let back = active();
    let home = cursor();
    println!("下移后控制: {back:?}，本机光标 {home:?}");

    // 4. 右边缘
    host.place("up", p.w as f64 / p.scale, 0.0);
    nap(50);
    unsafe { SetCursorPos(p.x + p.w - 3, p.y + p.h / 2) };
    nap(30);
    for _ in 0..4 {
        mouse(5, 0, MOUSEEVENTF_MOVE);
        nap(15);
    }
    nap(50);
    let right = active();

    // 5. 远端断线，控制权自动回来
    drop(client);
    nap(300);
    let after_drop = active();

    // 6. 注入精度：每个目标像素必须准确到达
    let mut inj = win::inject::Injector::default();
    let exact = [(p.x, p.y), (p.x + p.w - 1, p.y + p.h - 1), (p.x + 777, p.y + 333), (p.x + 1001, p.y + 1)].iter().all(|&(x, y)| {
        inj.handle(&ToClient::Move { x, y });
        nap(15);
        let c = cursor();
        if c != (x, y) {
            println!("目标 {:?} 实际 {c:?}", (x, y));
        }
        c == (x, y)
    });
    nap(100);
    drop(host);
    drop(hook);
    unsafe { SetCursorPos(before.0, before.1) };

    let has = |f: &dyn Fn(&ToClient) -> bool| events.iter().any(f);
    let checks = [
        ("移出上边后切到远端", entered.as_deref() == Some("up")),
        ("本机光标固定不动", parked == still),
        ("本机收不到按键", !leaked),
        ("远端收到移动", has(&|m| matches!(m, ToClient::Move { .. }))),
        ("远端收到左键按下和抬起", {
            has(&|m| *m == ToClient::Button { button: Button::Left, down: true })
                && has(&|m| *m == ToClient::Button { button: Button::Left, down: false })
        }),
        ("远端收到按键按下和抬起", {
            has(&|m| matches!(m, ToClient::Key { key, down: true } if key.vk == VK_F24))
                && has(&|m| matches!(m, ToClient::Key { key, down: false } if key.vk == VK_F24))
        }),
        ("移出下边后回到本机", back.is_none() && home.1 < p.y + 60),
        ("移出右边后切到远端", right.as_deref() == Some("up")),
        ("远端断线后回到本机", after_drop.is_none()),
        ("注入的光标位置精确到像素", exact),
    ];
    let mut ok = true;
    for (name, pass) in checks {
        println!("{} {name}", if pass { "通过" } else { "失败" });
        ok &= pass;
    }
    std::process::exit(if ok { 0 } else { 1 });
}
