//! 看屏幕切过来时，主屏四边亮一下。不抢焦点，不挡鼠标。

use super::wide;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// 亮这么久。
const SHOW: Duration = Duration::from_millis(600);
/// 100% 缩放时的粗细（像素）。
const THICK: f32 = 4.0;

/// 正在用的颜色，COLORREF 格式（0x00BBGGRR）。
static COLOR: AtomicU32 = AtomicU32::new(0);

/// 主屏四边亮一下。立即返回；重复调用时从头计时，用最新的颜色。
pub fn flash(rgb: [u8; 3]) {
    static TX: OnceLock<Option<Mutex<Sender<[u8; 3]>>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = channel();
        match std::thread::Builder::new().name("gaze-cue".into()).spawn(move || run(rx)) {
            Ok(_) => Some(Mutex::new(tx)),
            Err(e) => {
                log::error!("看屏幕：建不了提示线程：{e}");
                None
            }
        }
    });
    if let Some(tx) = tx {
        let _ = tx.lock().unwrap_or_else(|e| e.into_inner()).send(rgb);
    }
}

/// 边框的四条边：上、下、左、右，每条是（左, 上, 右, 下）。都在屏内，互不重叠。
fn edges(x: i32, y: i32, w: i32, h: i32, t: i32) -> [(i32, i32, i32, i32); 4] {
    let (w, h) = (w.max(0), h.max(0));
    // 太粗时，两边各占一半
    let (top, left) = (t.clamp(0, h - h / 2), t.clamp(0, w - w / 2));
    let (bottom, right) = (t.clamp(0, h - top), t.clamp(0, w - left));
    let (r, b) = (x + w, y + h);
    [
        (x, y, r, y + top),
        (x, b - bottom, r, b),
        (x, y + top, x + left, b - bottom),
        (r - right, y + top, r, b - bottom),
    ]
}

fn thick(dpi: u32) -> i32 {
    (THICK * dpi as f32 / 96.0).round().max(1.0) as i32
}

fn run(rx: Receiver<[u8; 3]>) {
    // 发送端在静态变量里，一直都在，所以这里会一直等到程序结束
    let mut next = None;
    while let Some(rgb) = next.take().or_else(|| rx.recv().ok()) {
        COLOR.store(colorref(rgb), Relaxed);
        let wins = show();
        let end = Instant::now() + SHOW;
        loop {
            pump();
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match rx.recv_timeout(left.min(Duration::from_millis(15))) {
                Ok(rgb) => {
                    // 重建窗口：主屏或分辨率可能刚变过
                    next = Some(rgb);
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        for w in wins {
            // SAFETY: 同一线程建的窗口，只销毁一次
            unsafe { DestroyWindow(w) };
        }
        pump();
    }
}

/// COLORREF：0x00BBGGRR。
fn colorref([r, g, b]: [u8; 3]) -> u32 {
    u32::from_le_bytes([r, g, b, 0])
}

/// 主屏的位置和缩放。没有显示器时 None。
fn screen() -> Option<(RECT, u32)> {
    // SAFETY: 输出都指向本函数的变量，cbSize 按要求填写
    unsafe {
        let m = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut i: MONITORINFO = std::mem::zeroed();
        i.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if m.is_null() || GetMonitorInfoW(m, &mut i) == 0 {
            return None;
        }
        let (mut dx, mut dy) = (96, 96);
        if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) != 0 {
            dx = 96;
        }
        Some((i.rcMonitor, dx))
    }
}

/// 建四个窗口并显示。建不了的跳过。
fn show() -> Vec<HWND> {
    let Some((r, dpi)) = screen() else { return Vec::new() };
    let class = wide("JoyPassCue");
    let mut out = Vec::new();
    // SAFETY: class 在调用期间有效；窗口过程是本文件的 proc，进程内一直有效
    unsafe {
        let inst = GetModuleHandleW(null());
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(proc);
        wc.hInstance = inst;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc); // 已注册过时失败，不影响使用
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT;
        for (x0, y0, x1, y1) in edges(r.left, r.top, r.right - r.left, r.bottom - r.top, thick(dpi)) {
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let w = CreateWindowExW(ex, class.as_ptr(), null(), WS_POPUP, x0, y0, x1 - x0, y1 - y0, null_mut(), null_mut(), inst, null());
            if w.is_null() {
                continue;
            }
            SetLayeredWindowAttributes(w, 0, 255, LWA_ALPHA);
            ShowWindow(w, SW_SHOWNOACTIVATE);
            out.push(w);
        }
    }
    out
}

/// 处理本线程的窗口消息。每次最多 64 条，万一画不出来也不会一直转。
fn pump() {
    // SAFETY: m 是本函数的变量；只取本线程的消息
    unsafe {
        let mut m: MSG = std::mem::zeroed();
        for _ in 0..64 {
            if PeekMessageW(&mut m, null_mut(), 0, 0, PM_REMOVE) == 0 {
                break;
            }
            DispatchMessageW(&m);
        }
    }
}

// 前提：只由系统按窗口过程的约定调用
unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut p: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(h, &mut p);
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(h, &mut r);
            let brush = CreateSolidBrush(COLOR.load(Relaxed));
            FillRect(dc, &r, brush);
            DeleteObject(brush);
            EndPaint(h, &p);
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn border_rects() {
        // 主屏在左边
        assert_eq!(edges(-1920, 0, 1920, 1080, 4), [(-1920, 0, 0, 4), (-1920, 1076, 0, 1080), (-1920, 4, -1916, 1076), (-4, 4, 0, 1076)]);
        for (x, y, w, h, t) in [(-1920, 0, 1920, 1080, 4), (0, 0, 7, 5, 100), (3, -9, 5, 80, 4), (0, 0, 1, 1, 4), (0, 0, 8, 8, 4), (-3, 2, 9, 9, 1), (0, 0, 5, 5, 0), (0, 0, 0, 9, 4), (0, 0, -5, -5, 4), (0, 0, 6, 6, -2)] {
            let e = edges(x, y, w, h, t);
            // 逐点数：边框上的点恰好盖一次，里面和外面不盖
            if w <= 80 {
                for py in y - 2..y + h.max(0) + 2 {
                    for px in x - 2..x + w.max(0) + 2 {
                        let n = e.iter().filter(|(a, b, c, d)| px >= *a && px < *c && py >= *b && py < *d).count();
                        let inside = px >= x && py >= y && px < x + w && py < y + h;
                        let border = inside && (px - x < t || py - y < t || x + w - px <= t || y + h - py <= t);
                        assert_eq!(n, border as usize, "({px},{py}) 屏 {x},{y},{w},{h} 粗 {t}");
                    }
                }
            }
        }
    }

    #[test]
    fn thickness_follows_the_scale() {
        assert_eq!([96, 120, 144, 192, 240].map(thick), [4, 5, 6, 8, 10]);
        assert_eq!(thick(0), 1);
        assert_eq!(colorref([0x11, 0x22, 0x33]), 0x33_22_11);
    }
}
