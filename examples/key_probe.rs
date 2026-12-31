//! 诊断：在被控电脑上数一数按键和鼠标事件来自哪里。只计数，不记录按了什么键。
//! 用法：key_probe [秒数]，每 2 秒输出一行（没有事件就不输出）。

use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::time::{Duration, Instant};
use joypass::win::{self, TAG};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// 本软件的键、其他软件模拟的键、真实键盘；鼠标同样三类
static N: [AtomicU32; 6] = [const { AtomicU32::new(0) }; 6];

fn count(base: usize, extra: usize, injected: bool) {
    N[base + if extra == TAG { 0 } else if injected { 1 } else { 2 }].fetch_add(1, SeqCst);
}
unsafe extern "system" fn key(code: i32, wp: usize, lp: isize) -> isize {
    if code == 0 {
        let d = &*(lp as *const KBDLLHOOKSTRUCT);
        count(0, d.dwExtraInfo, d.flags & LLKHF_INJECTED != 0);
    }
    CallNextHookEx(std::ptr::null_mut(), code, wp, lp)
}
unsafe extern "system" fn mouse(code: i32, wp: usize, lp: isize) -> isize {
    if code == 0 {
        let d = &*(lp as *const MSLLHOOKSTRUCT);
        count(3, d.dwExtraInfo, d.flags & LLMHF_INJECTED != 0);
    }
    CallNextHookEx(std::ptr::null_mut(), code, wp, lp)
}

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(60);
    std::thread::spawn(|| unsafe {
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(key), std::ptr::null_mut(), 0);
        SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), std::ptr::null_mut(), 0);
        let mut m = std::mem::zeroed();
        while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {}
    });
    let t = Instant::now();
    println!("秒 | 键：本软件 其他模拟 真键盘 | 鼠标：本软件 其他模拟 真鼠标 | 前台（管理员）");
    while t.elapsed().as_secs() < secs {
        std::thread::sleep(Duration::from_secs(2));
        let n: Vec<u32> = N.iter().map(|x| x.swap(0, SeqCst)).collect();
        if n.iter().any(|x| *x > 0) {
            println!("{:>4} | {} {} {} | {} {} {} | {} ({})", t.elapsed().as_secs(), n[0], n[1], n[2], n[3], n[4], n[5], win::foreground_name().unwrap_or_default(), win::foreground_is_elevated());
        }
    }
}
