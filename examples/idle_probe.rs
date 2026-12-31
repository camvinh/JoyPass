//! 实测 GetLastInputInfo 的两个问题（由协调者在用户同意后运行）：
//! 1. 键鼠事件被钩子拦下后，它是否更新？
//! 2. 程序自己调用 SetCursorPos 是否更新它？
//! 每次只测一项，免得时间不够：
//!   cargo run --example idle_probe keys     第一问，键盘
//!   cargo run --example idle_probe mouse    第一问，鼠标
//!   cargo run --example idle_probe cursor   第二问（不装钩子）
//!
//! 这个程序会吞掉用户的键鼠事件，所以做足保险：
//! - 整个过程最长 20 秒，另有看门狗线程到点一定结束进程；
//! - 装了钩子的每一段不超过 4 秒，段末立即卸钩子；
//! - 过了全局截止时刻，钩子一律放行；
//! - 抬起事件一律放行，只吞按下、滚轮和移动；
//! - 吞事件期间不打印，卸钩子后再打印；
//! - 检测到 JoyPass 正在运行就直接退出，不装钩子。

use joypass::win::idle::{since, system_idle};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::mpsc::{channel, Sender};
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, HANDLE, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenMutexW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// 看门狗到点一定结束进程
const TOTAL_MS: u32 = 20_000;
/// 全局截止时刻（GetTickCount 基准）：过了钩子一律放行，也不再开始新的段
const DEADLINE_MS: u32 = 19_000;
/// 装钩子的每一段最长吞这么久
const SEG_MS: u32 = 4_000;
/// 一次输入时刻与 dwTime 相差这么近，算“前进到了那一刻”
const NEAR_MS: u32 = 300;
/// 等停手满 2 秒；本来最多等 6 秒，为把总时间压在 20 秒内减到 4 秒
const IDLE_NEED: u32 = 2_000;
const IDLE_CAP: u32 = 4_000;

static DEADLINE: AtomicU32 = AtomicU32::new(0);
static ON: AtomicBool = AtomicBool::new(false);
static HOOK_ERR: AtomicU32 = AtomicU32::new(0);
static KEYS: AtomicU32 = AtomicU32::new(0);
static MICE: AtomicU32 = AtomicU32::new(0);
static LAST_KEY: AtomicU32 = AtomicU32::new(0);
static LAST_MOUSE: AtomicU32 = AtomicU32::new(0);
/// 吞事件期间放行的事件数（抬起等）。放行的会更新系统时间，这一段就不能算数
static PASSED: AtomicU32 = AtomicU32::new(0);
/// 回调里看到的 dwTime 最多落后多少毫秒：接近 0 说明系统在调用钩子之前就记下了
static LAG: AtomicU32 = AtomicU32::new(0);

/// 记下一次被吞的事件
fn note(n: &AtomicU32, last: &AtomicU32) {
    let now = tick_now();
    if let Some(t) = dw() {
        LAG.fetch_max(since(t, now), SeqCst);
    }
    n.fetch_add(1, SeqCst);
    last.store(now, SeqCst);
}

fn tick_now() -> u32 {
    unsafe { GetTickCount() }
}

/// 距全局截止时刻还剩多少毫秒
fn left() -> u32 {
    (DEADLINE.load(SeqCst).wrapping_sub(tick_now()) as i32).max(0) as u32
}

/// 钩子回调里先看：还没到全局截止时刻才能吞
fn live() -> bool {
    (tick_now().wrapping_sub(DEADLINE.load(SeqCst)) as i32) < 0
}

unsafe extern "system" fn key_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if live() && code == HC_ACTION as i32 && ON.load(SeqCst) {
        let d = &*(lp as *const KBDLLHOOKSTRUCT);
        // 抬起一律放行，只吞按下
        if d.flags & LLKHF_UP == 0 {
            note(&KEYS, &LAST_KEY);
            return 1;
        }
        PASSED.fetch_add(1, SeqCst);
    }
    CallNextHookEx(std::ptr::null_mut(), code, wp, lp)
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if live() && code == HC_ACTION as i32 && ON.load(SeqCst) {
        let m = wp as u32;
        let down = matches!(m, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN);
        // 抬起一律放行，只吞按下、滚轮和移动
        if m == WM_MOUSEMOVE || m == WM_MOUSEWHEEL || m == WM_MOUSEHWHEEL || down {
            note(&MICE, &LAST_MOUSE);
            return 1;
        }
        PASSED.fetch_add(1, SeqCst);
    }
    CallNextHookEx(std::ptr::null_mut(), code, wp, lp)
}

unsafe fn unhook(h: (HHOOK, HHOOK)) {
    for h in [h.0, h.1] {
        if !h.is_null() {
            UnhookWindowsHookEx(h);
        }
    }
}

/// 在有消息循环的线程里装两个钩子，装成功就报线程号，收到 WM_APP 后卸掉退出。
fn hook_thread(tx: Sender<Result<u32, u32>>) {
    unsafe {
        // 先取一次消息，建立线程的消息队列
        let mut m: MSG = std::mem::zeroed();
        PeekMessageW(&mut m, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        let inst = GetModuleHandleW(std::ptr::null());
        let k = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), inst, 0);
        let mo = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), inst, 0);
        if k.is_null() || mo.is_null() {
            let err = GetLastError();
            HOOK_ERR.store(err, SeqCst);
            unhook((k, mo));
            let _ = tx.send(Err(err));
            return;
        }
        let _ = tx.send(Ok(GetCurrentThreadId()));
        while GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) > 0 {
            if m.message == WM_APP {
                break;
            }
        }
        unhook((k, mo));
    }
}

/// 一段吞事件的结果
struct Swallowed {
    keys: u32,
    mice: u32,
    last_key: u32,
    last_mouse: u32,
    /// 段末读到的 dwTime；None = GetLastInputInfo 失败
    after: Option<u32>,
}

/// 装钩子吞 `ms` 毫秒（不超过 SEG_MS 和剩余时间），段末先读 dwTime 再卸钩子。
/// 吞事件期间不打印。两个钩子都装成功才行，失败返回 None。
fn swallow(ms: u32) -> Option<Swallowed> {
    let ms = ms.min(SEG_MS).min(left());
    if ms < 500 {
        return None;
    }
    let (k0, m0) = (KEYS.load(SeqCst), MICE.load(SeqCst));
    PASSED.store(0, SeqCst);
    LAG.store(0, SeqCst);
    let start = tick_now();
    let (tx, rx) = channel();
    ON.store(true, SeqCst);
    let thread = std::thread::spawn(move || hook_thread(tx));
    let tid = match rx.recv() {
        Ok(Ok(tid)) => tid,
        _ => {
            ON.store(false, SeqCst);
            let _ = thread.join();
            return None;
        }
    };
    while since(start, tick_now()) < ms && left() > 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
    // 先读 dwTime，再立刻卸钩子
    let after = dw();
    ON.store(false, SeqCst);
    unsafe { PostThreadMessageW(tid, WM_APP, 0, 0) };
    let _ = thread.join();
    Some(Swallowed {
        keys: KEYS.load(SeqCst).wrapping_sub(k0),
        mice: MICE.load(SeqCst).wrapping_sub(m0),
        last_key: LAST_KEY.load(SeqCst),
        last_mouse: LAST_MOUSE.load(SeqCst),
        after,
    })
}

/// GetLastInputInfo 记下的最后一次输入时刻（GetTickCount 基准）。失败返回 None。
fn dw() -> Option<u32> {
    let mut i = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe { (GetLastInputInfo(&mut i) != 0).then_some(i.dwTime) }
}

/// 等系统停手满 `need` 毫秒，最多等 `cap` 毫秒。等不到返回 false。
fn wait_idle(need: u32, cap: u32) -> bool {
    let start = tick_now();
    loop {
        if system_idle() >= need {
            return true;
        }
        if since(start, tick_now()) >= cap || left() == 0 {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// JoyPass 正在运行吗？它运行时一直开着这个互斥量（见 win::single_instance）。
fn joypass_running() -> bool {
    for name in ["Local\\MyComputerSharedInput", "Local\\MyComputerSharedInputTest"] {
        let w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let h: HANDLE = unsafe { OpenMutexW(SYNCHRONIZE, 0, w.as_ptr()) };
        if !h.is_null() {
            unsafe { CloseHandle(h) };
            return true;
        }
        // 以管理员身份运行的 JoyPass 不让普通程序打开：打不开也说明它在
        if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            return true;
        }
    }
    false
}

/// 第一问的一段：等停手满 2 秒，记下 dwTime，再吞最多 4 秒。
/// 返回 Some(是否更新)；没测到（无效）返回 None。
fn q1(name: &str, keys: bool) -> Option<bool> {
    // 留出吞的 4 秒，后面还要留时间做别的
    let cap = IDLE_CAP.min(left().saturating_sub(SEG_MS + 500));
    println!("第一问（{name}）：先等停手满 2 秒（最多等 4 秒）。");
    if cap < 500 || !wait_idle(IDLE_NEED, cap) {
        println!("第一问（{name}）：停手没满 2 秒，无效。");
        return None;
    }
    let before = match dw() {
        Some(v) => v,
        None => {
            println!("第一问（{name}）：GetLastInputInfo 失败，无效。");
            return None;
        }
    };
    if keys {
        println!("接下来最多 4 秒会吞掉键盘事件：请按住一个字母键不放，不要换键，看到“结束”再松手；不要碰鼠标。松手前可能会打出几个字母。");
    } else {
        println!("接下来最多 4 秒会吞掉鼠标事件：请持续移动鼠标，不要点击；不要按键。");
    }
    let Some(sw) = swallow(SEG_MS) else {
        println!("第一问（{name}）：钩子安装失败（错误 {}）或时间不够，无效。", HOOK_ERR.load(SeqCst));
        return None;
    };
    let (count, last) = if keys { (sw.keys, sw.last_key) } else { (sw.mice, sw.last_mouse) };
    println!("第一问（{name}）：结束，可以松手。");
    let Some(after) = sw.after else {
        println!("第一问（{name}）：GetLastInputInfo 失败，无效。");
        return None;
    };
    let other = if keys { sw.mice } else { sw.keys };
    let passed = PASSED.load(SeqCst);
    if other > 0 || passed > 0 {
        println!("第一问（{name}）：中途有别的事件（另一种设备 {other} 个，放行 {passed} 个），无效，请重来。");
        return None;
    }
    println!("第一问（{name}）：回调里 dwTime 最多落后 {} 毫秒。", LAG.load(SeqCst));
    if count == 0 {
        println!("第一问（{name}）：没收到被吞的{name}事件，无效。");
        return None;
    }
    let moved = after.wrapping_sub(before) as i32;
    let near = (after.wrapping_sub(last) as i32).unsigned_abs() <= NEAR_MS;
    let yes = moved > 0 && near;
    println!(
        "第一问（{name}）：吞了 {count} 个事件；dwTime 之前 {before}、之后 {after}，最后一次被吞事件在 {last}。→ {}",
        if yes { "是（会更新）" } else { "否（不更新）" }
    );
    Some(yes)
}

/// 第二问的一次：等停手满 2 秒，朝主屏中央方向移 40 像素，150 毫秒后看 dwTime，再移回。
/// 返回 Some(是否更新)；没测到（无效）返回 None。
fn q2_trial() -> Option<bool> {
    let cap = IDLE_CAP.min(left().saturating_sub(500));
    if cap < 500 || !wait_idle(IDLE_NEED, cap) {
        return None;
    }
    dw()?;
    let mut p = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut p) } == 0 {
        return None;
    }
    let (cx, cy) = unsafe { (GetSystemMetrics(SM_CXSCREEN) / 2, GetSystemMetrics(SM_CYSCREEN) / 2) };
    // 朝主屏中央方向移 40 像素
    let (dx, dy) = if p.x != cx {
        (if p.x < cx { 40 } else { -40 }, 0)
    } else if p.y != cy {
        (0, if p.y < cy { 40 } else { -40 })
    } else {
        (40, 0)
    };
    let (x, y) = (p.x + dx, p.y + dy);
    let at = tick_now();
    if unsafe { SetCursorPos(x, y) } == 0 {
        return None;
    }
    let mut q = POINT { x: 0, y: 0 };
    let ok = unsafe { GetCursorPos(&mut q) } != 0 && q.x == x && q.y == y;
    std::thread::sleep(Duration::from_millis(150));
    let after = dw();
    unsafe { SetCursorPos(p.x, p.y) };
    if !ok {
        return None;
    }
    let after = after?;
    Some((after.wrapping_sub(at) as i32).unsigned_abs() <= NEAR_MS)
}

fn main() {
    let part = std::env::args().nth(1).unwrap_or_default();
    if !["keys", "mouse", "cursor"].contains(&part.as_str()) {
        println!("用法：idle_probe keys | mouse | cursor");
        return;
    }
    let t0 = tick_now();
    DEADLINE.store(t0.wrapping_add(DEADLINE_MS), SeqCst);
    println!("这个程序会短暂吞掉键鼠事件，用来实测 GetLastInputInfo 的两个问题。");
    println!("请先退出 JoyPass；整个过程最长 20 秒；请放开所有键。");
    if joypass_running() {
        println!("检测到 JoyPass 正在运行，请先退出再来。未安装钩子，直接退出。");
        return;
    }
    // 看门狗：到点不论什么情况都结束进程，免得钩子把人锁住
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(TOTAL_MS as u64));
        eprintln!("超时，强制退出。");
        std::process::exit(3);
    });
    joypass::win::init_dpi();
    println!();
    match part.as_str() {
        "keys" => {
            q1("键盘", true);
            return;
        }
        "mouse" => {
            q1("鼠标", false);
            return;
        }
        _ => {}
    }
    // 第二问：没装钩子，做 3 次
    println!("第二问：程序自己调用 SetCursorPos 是否更新 GetLastInputInfo？");
    println!("请停手、不要动键鼠；程序会朝主屏中央方向移 40 像素再移回，共 3 次。");
    let mut results = Vec::new();
    let mut valid = true;
    for _ in 0..3 {
        if left() < 1_200 {
            valid = false;
            break;
        }
        match q2_trial() {
            Some(v) => results.push(v),
            None => {
                valid = false;
                break;
            }
        }
    }
    if valid && results.len() == 3 && results.iter().all(|r| *r == results[0]) {
        println!(
            "第二问：三次一致，SetCursorPos {}",
            if results[0] { "会更新 GetLastInputInfo。" } else { "不更新 GetLastInputInfo。" }
        );
    } else {
        println!("第二问：无效（没测到、GetLastInputInfo 或 SetCursorPos 失败，或三次结果不一致）。");
    }
}
