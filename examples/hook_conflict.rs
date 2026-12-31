//! 实测：另一个软件也装键盘钩子抢按键（远程控制软件的做法）时，按键还能否到达远端。
//! 约 9 秒，期间本机键鼠会被接管；按键只用 F24。
//! 运行：cargo run --example hook_conflict

use joypass::clip::Hub;
use joypass::client::{Client, ClientCfg, Sink};
use joypass::host::{Host, HostCfg};
use joypass::layout::{Layout, Monitor};
use joypass::protocol::ToClient;
use joypass::win::{self, drag::Drag, hook::Hook};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{*};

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
fn nap(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

static RIVAL: AtomicU32 = AtomicU32::new(0);

/// 对手钩子：吞掉它见到的 F24。
unsafe extern "system" fn rival(code: i32, wp: usize, lp: isize) -> isize {
    let d = &*(lp as *const KBDLLHOOKSTRUCT);
    if code == 0 && d.vkCode == VK_F24 as u32 {
        RIVAL.fetch_add(1, SeqCst);
        return 1;
    }
    CallNextHookEx(std::ptr::null_mut(), code, wp, lp)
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

    // 对手装好后会吞掉 F24
    let install_rival = || {
        std::thread::spawn(|| unsafe {
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(rival), std::ptr::null_mut(), 0);
            let mut m = std::mem::zeroed();
            while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {}
        });
        nap(150);
    };
    let keys = || got.lock().unwrap().iter().filter(|m| matches!(m, ToClient::Key { .. })).count();
    // 发 n 次按下+抬起，返回到达远端的事件数
    let press = |n: usize, gap: u64| {
        got.lock().unwrap().clear();
        for _ in 0..n {
            f24(false);
            nap(gap);
            f24(true);
            nap(gap);
        }
        nap(150);
        keys()
    };

    // 1. 对手先装好（向日葵打开远程窗口），然后鼠标才移到远端
    install_rival();
    unsafe { SetCursorPos(x, p.y + 3) };
    nap(30);
    for _ in 0..4 {
        mouse(0, -5, MOUSEEVENTF_MOVE);
        nap(15);
    }
    nap(50);
    assert!(active().is_some(), "没有切到远端");
    let first = press(20, 20);
    println!("对手先装钩子：到达远端 {first}/40");

    // 2. 已在远端时，对手又装一个
    install_rival();
    let t0 = RIVAL.load(SeqCst);
    let mid = press(50, 10);
    let stolen = RIVAL.load(SeqCst) - t0;
    println!("中途再装钩子：到达远端 {mid}/100，被抢 {stolen}");

    // 3. 密集按键，横跨多次重装，一个都不能丢
    let dense = press(1000, 1);
    println!("密集按键：到达远端 {dense}/2000");

    drop(client);
    nap(100);
    drop(host);
    drop(hook);
    unsafe { SetCursorPos(before.0, before.1) };
    let ok = first == 40 && mid >= 40 && dense == 2000;
    println!("{}", if ok { "通过" } else { "失败" });
    std::process::exit(!ok as i32);
}
