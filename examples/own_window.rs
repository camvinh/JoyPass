//! 实测：本软件自己的窗口在前台时，键盘钩子还能不能收到按键。
//! 用户 60 秒没动键鼠才开始，约 3 秒；按键只用 F24。
//! 运行：cargo run --release --example own_window [最多等待空闲的秒数]

use eframe::egui;
use joypass::win;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

static KEYS: AtomicU32 = AtomicU32::new(0);
static MOVES: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn key(code: i32, wp: usize, lp: isize) -> isize {
    if code == 0 && (*(lp as *const KBDLLHOOKSTRUCT)).vkCode == VK_F24 as u32 {
        KEYS.fetch_add(1, SeqCst);
        return 1;
    }
    CallNextHookEx(std::ptr::null_mut(), code, wp, lp)
}
unsafe extern "system" fn mouse(code: i32, wp: usize, lp: isize) -> isize {
    if code == 0 {
        MOVES.fetch_add(1, SeqCst);
    }
    CallNextHookEx(std::ptr::null_mut(), code, wp, lp)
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
fn send(i: INPUT) {
    unsafe { SendInput(1, &i, size_of::<INPUT>() as i32) };
    nap(8);
}
fn click(flags: u32) {
    send(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } } });
}
fn f24(up: bool) {
    let ki = KEYBDINPUT { wVk: VK_F24, wScan: 0x76, dwFlags: if up { KEYEVENTF_KEYUP } else { 0 }, time: 0, dwExtraInfo: 0 };
    send(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } });
}

struct App;
impl eframe::App for App {
    fn ui(&mut self, _: &mut egui::Ui, _: &mut eframe::Frame) {}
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
    let opts = eframe::NativeOptions { viewport: egui::ViewportBuilder::default().with_inner_size([400.0, 300.0]).with_always_on_top(), ..Default::default() };
    eframe::run_native("mc-own", opts, Box::new(|_| {
        std::thread::spawn(|| unsafe {
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(key), std::ptr::null_mut(), 0);
            SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), std::ptr::null_mut(), 0);
            let mut m = std::mem::zeroed();
            while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {}
        });
        std::thread::spawn(move || unsafe {
            nap(800);
            let title = win::wide("mc-own");
            let mut r: RECT = std::mem::zeroed();
            GetWindowRect(FindWindowW(std::ptr::null(), title.as_ptr()), &mut r);
            let mut before = POINT { x: 0, y: 0 };
            GetCursorPos(&mut before);
            SetCursorPos((r.left + r.right) / 2, (r.top + r.bottom) / 2);
            click(MOUSEEVENTF_LEFTDOWN);
            click(MOUSEEVENTF_LEFTUP);
            nap(200);
            println!("前台: {:?}", win::foreground_name());
            let test = |name: &str| {
                KEYS.store(0, SeqCst);
                MOVES.store(0, SeqCst);
                for _ in 0..20 {
                    f24(false);
                    f24(true);
                    click(MOUSEEVENTF_MOVE);
                }
                nap(100);
                println!("{name}：键盘钩子 {}/40，鼠标钩子 {}/20", KEYS.load(SeqCst), MOVES.load(SeqCst));
                KEYS.load(SeqCst)
            };
            let old = test("修复前");
            // 登记是按进程算的，哪个线程取消都行
            println!("取消登记: {}", win::drop_raw_input());
            let new = test("修复后");
            SetCursorPos(before.x, before.y);
            println!("{}", if new == 40 { if old < 40 { "复现并修好" } else { "没有复现" } } else { "修复无效" });
            std::process::exit(0);
        });
        Ok(Box::new(App))
    }))
    .unwrap();
}
