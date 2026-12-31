//! 实测远程控制软件（如向日葵）的各种抢键鼠做法对本软件的影响。
//! 用户 60 秒没动键鼠才开始，约 15 秒；按键只用 F24 和 Ctrl+Alt+Home。
//! 程序名以 awesun- 开头时扮演远程控制软件，否则扮演游戏，所以要复制成两个名字各跑一次。
//! 运行：cargo run --release --example rival [最多等待空闲的秒数]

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


fn idle_ms() -> u32 {
    let mut l = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        GetLastInputInfo(&mut l);
        windows_sys::Win32::System::SystemInformation::GetTickCount().wrapping_sub(l.dwTime)
    }
}
static RIVAL: AtomicU32 = AtomicU32::new(0);
static RAW: AtomicU32 = AtomicU32::new(0);
static STOP: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn rival(code: i32, wp: usize, lp: isize) -> isize {
    let d = &*(lp as *const KBDLLHOOKSTRUCT);
    if code == 0 && d.vkCode == VK_F24 as u32 {
        RIVAL.fetch_add(1, SeqCst);
        return 1;
    }
    CallNextHookEx(std::ptr::null_mut(), code, wp, lp)
}

/// 每 `ms` 毫秒重装一次、并吞掉 F24 的对手；0 = 只装一次。返回停止用的编号。
fn install_rival(ms: u32) -> std::thread::JoinHandle<()> {
    let me = STOP.load(SeqCst);
    let t = std::thread::spawn(move || unsafe {
        let mut h = SetWindowsHookExW(WH_KEYBOARD_LL, Some(rival), std::ptr::null_mut(), 0);
        SetTimer(std::ptr::null_mut(), 0, if ms == 0 { 50 } else { ms }, None);
        let mut m = std::mem::zeroed();
        while STOP.load(SeqCst) == me && GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {
            if ms > 0 && m.message == WM_TIMER {
                let n = SetWindowsHookExW(WH_KEYBOARD_LL, Some(rival), std::ptr::null_mut(), 0);
                UnhookWindowsHookEx(h);
                h = n;
            }
        }
        UnhookWindowsHookEx(h);
    });
    nap(150);
    t
}

/// 后台原始输入：钩子吞掉的按键这里还收得到吗？
fn raw_sink() {
    std::thread::spawn(|| unsafe {
        use windows_sys::Win32::UI::Input::*;
        let c = win::wide("STATIC");
        let h = CreateWindowExW(0, c.as_ptr(), std::ptr::null(), 0, 0, 0, 0, 0, HWND_MESSAGE, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
        let d = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 6, dwFlags: RIDEV_INPUTSINK, hwndTarget: h };
        assert!(RegisterRawInputDevices(&d, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0);
        let mut m = std::mem::zeroed();
        while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {
            if m.message == WM_INPUT {
                RAW.fetch_add(1, SeqCst);
            }
            DispatchMessageW(&m);
        }
    });
}

/// 全屏窗口，隐藏光标，在前台时吞掉 F24。
unsafe extern "system" fn full_proc(h: windows_sys::Win32::Foundation::HWND, m: u32, w: usize, l: isize) -> isize {
    if m == WM_SETCURSOR {
        SetCursor(std::ptr::null_mut());
        return 1;
    }
    DefWindowProcW(h, m, w, l)
}
fn fullscreen(w: i32, h: i32) {
    std::thread::spawn(move || unsafe {
        let class = win::wide("McRivalFull");
        let mut c: WNDCLASSW = std::mem::zeroed();
        c.lpfnWndProc = Some(full_proc);
        c.lpszClassName = class.as_ptr();
        RegisterClassW(&c);
        CreateWindowExW(WS_EX_TOPMOST, class.as_ptr(), std::ptr::null(), WS_POPUP | WS_VISIBLE, 0, 0, w, h, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
        ShowCursor(0);
        let mut m = std::mem::zeroed();
        while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {
            DispatchMessageW(&m);
        }
    });
    nap(300);
}
fn combo(vks: &[u16]) {
    let send = |vk: u16, up: bool| {
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
        let ext = if vk == VK_HOME { KEYEVENTF_EXTENDEDKEY } else { 0 };
        let ki = KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: ext | if up { KEYEVENTF_KEYUP } else { 0 }, time: 0, dwExtraInfo: 0 };
        let i = INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } };
        unsafe { SendInput(1, &i, size_of::<INPUT>() as i32) };
        nap(15);
    };
    vks.iter().for_each(|v| send(*v, false));
    vks.iter().rev().for_each(|v| send(*v, true));
}

fn main() {
    win::init_dpi();
    let wait: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let t = Instant::now();
    while idle_ms() < 60_000 {
        if t.elapsed().as_secs() >= wait {
            println!("用户正在使用电脑，未测试");
            std::process::exit(3);
        }
        nap(500);
    }
    let ms = win::monitors();
    println!("本机显示屏: {ms:?}");
    let p = ms.iter().find(|m| m.primary).unwrap().clone();

    let code = joypass::net::new_code();
    let hook = Hook::start(Drag::new(Hub::new(false, std::env::temp_dir().join("mc-none"), || {})), || {}).unwrap();
    let up = hook.updater();
    let cfg = HostCfg {
        id: "me".into(),
        name: "me".into(),
        code: code.clone(),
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
    let ccfg = ClientCfg { id: "up".into(), name: "上面的电脑".into(), code: code.clone(), addr: host.addr.to_string(), udp_port: 0, hub: None, look: None };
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


    let keys = || got.lock().unwrap().iter().filter(|m| matches!(m, ToClient::Key { .. })).count();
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
    let cross = || {
        unsafe { SetCursorPos(x, p.y + 3) };
        nap(30);
        for _ in 0..4 {
            mouse(0, -5, MOUSEEVENTF_MOVE);
            nap(15);
        }
        nap(50);
        active().is_some()
    };
    let last = || got.lock().unwrap().iter().rev().find_map(|m| if let ToClient::Move { x, y } = m { Some((*x, *y)) } else { None });
    let home = || {
        for _ in 0..60 {
            if active().is_none() {
                break;
            }
            mouse(0, 100, MOUSEEVENTF_MOVE);
            nap(5);
        }
    };

    use windows_sys::Win32::Foundation::RECT;
    // 1. 前台是全屏、隐藏光标的窗口
    let tool = win::is_remote_tool(std::env::current_exe().unwrap().file_stem().unwrap().to_str().unwrap());
    println!("扮演{}", if tool { "远程控制软件" } else { "游戏" });
    let mut all = true;
    let mut ok = |name: &str, good: bool, info: String| {
        all &= good;
        println!("{}  {name}  {info}", if good { "通过" } else { "失败" });
    };
    fullscreen(p.w, p.h);
    unsafe { SetCursorPos(x, p.y + p.h / 2) };
    mouse(0, 0, MOUSEEVENTF_LEFTDOWN);
    mouse(0, 0, MOUSEEVENTF_LEFTUP);
    nap(200);
    let front = win::foreground_name();
    ok("测试窗口在前台", front == std::env::current_exe().unwrap().file_stem().map(|s| s.to_string_lossy().into_owned()), format!("{front:?}"));
    let t = install_rival(0);
    nap(700);
    let went = cross();
    let why = hook.blocked.lock().unwrap().clone();
    ok(if tool { "全屏且隐藏光标时能切走" } else { "全屏游戏不会误切走" }, went == tool && why.is_some() != tool, format!("{why:?}"));
    if went {
        ok("切走后打字", press(20, 8) == 40, String::new());
    }
    home();
    // 2. 鼠标锁在 10×10 的小框里（向日葵锁定鼠标时的做法）
    let tiny = RECT { left: x, top: p.y + 400, right: x + 10, bottom: p.y + 410 };
    unsafe { ClipCursor(&tiny) };
    ok("被锁住时推不出去", !cross(), String::new());
    combo(&[VK_LCONTROL, VK_LMENU, VK_HOME]);
    nap(100);
    ok("Ctrl+Alt+Home 切走", active().is_some(), String::new());
    let n = press(20, 8);
    ok("切走后打字", n == 40, format!("{n}/40"));
    // 3. 对方再次锁住
    unsafe { ClipCursor(&tiny) };
    nap(700);
    ok("再次被锁后，光标仍停在中央", cursor() == (p.w / 2, p.h / 2), format!("{:?}", cursor()));
    let n = press(20, 8);
    ok("再次被锁后打字", n == 40, format!("{n}/40"));
    combo(&[VK_LCONTROL, VK_LMENU, VK_HOME]);
    nap(100);
    ok("Ctrl+Alt+Home 回来", active().is_none(), String::new());
    unsafe { ClipCursor(std::ptr::null()) };
    STOP.fetch_add(1, SeqCst);
    let _ = t.join();
    if tool {
        unsafe { SetCursorPos(before.0, before.1) };
        println!("{}", if all { "全部通过" } else { "有失败" });
        std::process::exit(!all as i32);
    }
    unsafe { ShowWindow(FindWindowW(win::wide("McRivalFull").as_ptr(), std::ptr::null()), SW_HIDE) };
    nap(200);

    assert!(cross(), "没有切到远端");
    // 2. 已在远端时才锁：转发的位移对不对
    let at = |f: &dyn Fn()| {
        mouse(1, 0, MOUSEEVENTF_MOVE);
        nap(20);
        let a = last().unwrap_or((0, 0));
        f();
        nap(30);
        let b = last().unwrap_or((0, 0));
        (b.0 - a.0, b.1 - a.1)
    };
    let twenty = || (0..20).for_each(|_| { mouse(5, 0, MOUSEEVENTF_MOVE); nap(3) });
    println!("正常：右移 100，远端移动 {:?}", at(&twenty));
    let c = cursor();
    let far = RECT { left: p.x, top: p.y, right: p.x + 100, bottom: p.y + 100 };
    unsafe { ClipCursor(&far) };
    println!("控制远端时鼠标被锁到别处（光标 {c:?} → {:?}）：右移 100，远端移动 {:?}", cursor(), at(&twenty));
    unsafe { ClipCursor(std::ptr::null()) };
    // 3. 别的软件给的是绝对位置（有人用向日葵远程操作主控）
    let abs = |x: i32, y: i32| mouse(x * 65536 / p.w, y * 65536 / p.h, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE);
    println!("绝对位置原地不动 10 次：远端移动 {:?}", at(&|| (0..10).for_each(|_| { abs(p.w / 2 + 60, p.h / 2); nap(3) })));

    // 4. 抢键盘
    raw_sink();
    nap(100);
    println!("无对手：到达远端 {}/60，原始输入 {}", press(30, 5), RAW.swap(0, SeqCst));
    for ms in [0, 200, 100, 30] {
        if active().is_none() { cross(); }
        let t = install_rival(ms);
        RIVAL.store(0, SeqCst);
        let n = press(60, 8);
        println!("对手{}：到达远端 {n}/120，被抢 {}，原始输入 {}", if ms == 0 { "装一次".into() } else { format!("每 {ms} 毫秒重装") }, RIVAL.load(SeqCst), RAW.swap(0, SeqCst));
        STOP.fetch_add(1, SeqCst);
        let _ = t.join();
    }
    println!("仍在远端: {}", active().is_some());
    drop(client);
    nap(100);
    drop(host);
    drop(hook);
    unsafe { SetCursorPos(before.0, before.1) };
}
