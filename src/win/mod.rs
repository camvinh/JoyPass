//! Windows 专用部分。

pub mod autostart;
pub mod camera;
pub mod clipboard;
pub mod cue;
pub mod data;
pub mod drag;
mod drag_ole;
pub mod helper;
pub mod hook;
pub mod idle;
pub mod inject;
pub mod lan;
pub mod logon;
pub mod task;

use crate::lang::tr;
use crate::layout::Monitor;
use std::ptr::{null, null_mut};
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TokenElevationType, TokenElevationTypeDefault, TokenElevationTypeLimited, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemDirectoryW, GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// 本软件注入的事件带这个标记，钩子见到就放行，避免循环。
pub const TAG: usize = 0x4D59_4B56;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// 电脑很忙、内存紧张时，也要保证键鼠及时响应。
pub fn stay_responsive() {
    // 请系统至少留 48 MB 在内存里，别把本软件整个换到硬盘
    hurry(48);
}

/// 拖放小进程用：一直闲着，用到时必须马上响应。
pub fn stay_ready() {
    hurry(8);
}

/// 提高优先级，并至少留 `mb` MB 在内存里。
fn hurry(mb: usize) {
    unsafe {
        let me = GetCurrentProcess();
        SetPriorityClass(me, ABOVE_NORMAL_PRIORITY_CLASS);
        // Windows 11 会给收进托盘的软件降速，关掉
        let s = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        SetProcessInformation(me, ProcessPowerThrottling, &s as *const _ as _, size_of_val(&s) as u32);
        if SetProcessWorkingSetSize(me, mb << 20, 1 << 30) == 0 {
            log::warn!("未能保留内存：{}", std::io::Error::last_os_error());
        }
    }
}

/// 用户有没有在 Windows 里关掉动画效果。
pub fn animations_on() -> bool {
    let mut on: BOOL = 1;
    unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, &mut on as *mut _ as _, 0) };
    on != 0
}

/// 托盘图标的像素大小，随缩放比例变化。
pub fn small_icon() -> u32 {
    unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64) as u32
}

/// 内存占用百分比。
pub fn memory_load() -> u32 {
    unsafe {
        let mut m: MEMORYSTATUSEX = std::mem::zeroed();
        m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        GlobalMemoryStatusEx(&mut m);
        m.dwMemoryLoad
    }
}

pub fn local_time() -> String {
    let mut t: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
}

/// 让所有坐标都是真实物理像素。必须在创建窗口之前调用。
pub fn init_dpi() {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

pub fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn each(h: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> BOOL {
        let out = &mut *(out as *mut Vec<Monitor>);
        let mut info: MONITORINFOEXW = std::mem::zeroed();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(h, &mut info as *mut _ as *mut MONITORINFO) != 0 {
            let (mut dx, mut dy) = (96, 96);
            GetDpiForMonitor(h, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let r = info.monitorInfo.rcMonitor;
            let n = info.szDevice.iter().position(|c| *c == 0).unwrap_or(0);
            out.push(Monitor {
                name: String::from_utf16_lossy(&info.szDevice[..n]).trim_start_matches(r"\\.\DISPLAY").to_string(),
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
                scale: dx.max(48) as f64 / 96.0,
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        TRUE
    }
    let mut v: Vec<Monitor> = Vec::new();
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(each), &mut v as *mut _ as LPARAM) };
    v.sort_by_key(|m| (m.x, m.y));
    v
}

/// 把整个文件映射进内存，用到哪读到哪。一直不释放，只用于字体这类整个运行期都要用的文件。
pub fn map_file(path: &str) -> Option<&'static [u8]> {
    use windows_sys::Win32::System::Memory::*;
    use std::os::windows::io::AsRawHandle;
    let f = std::fs::File::open(path).ok()?;
    let n = f.metadata().ok()?.len() as usize;
    unsafe {
        let m = CreateFileMappingW(f.as_raw_handle() as _, null(), PAGE_READONLY, 0, 0, null());
        if m.is_null() {
            return None;
        }
        let v = MapViewOfFile(m, FILE_MAP_READ, 0, 0, 0);
        // 视图自己会保住映射
        CloseHandle(m);
        (!v.Value.is_null()).then(|| std::slice::from_raw_parts(v.Value as *const u8, n))
    }
}

/// 遮住窗口：系统仍当它是打开的，但屏幕和任务栏上都看不到。
pub fn cloak(hwnd: isize, on: bool) {
    let v = on as BOOL;
    unsafe { DwmSetWindowAttribute(hwnd as _, DWMWA_CLOAK as _, &v as *const _ as _, 4) };
}

/// 设置标题栏颜色。只有 Windows 11 支持，旧系统会忽略。
pub fn set_caption(hwnd: isize, dark: bool, back: [u8; 3], text: [u8; 3], border: [u8; 3]) {
    let c = |c: [u8; 3]| u32::from_le_bytes([c[0], c[1], c[2], 0]);
    for (key, v) in [
        (DWMWA_USE_IMMERSIVE_DARK_MODE, dark as u32),
        (DWMWA_CAPTION_COLOR, c(back)),
        (DWMWA_TEXT_COLOR, c(text)),
        (DWMWA_BORDER_COLOR, c(border)),
    ] {
        unsafe { DwmSetWindowAttribute(hwnd as HWND, key as u32, &v as *const u32 as _, 4) };
    }
}

/// 取消界面库（winit）登记的原始键鼠输入。
///
/// Windows 的怪癖：登记了原始键盘输入的程序在前台时，它自己的低级键盘钩子收不到按键，鼠标钩子却正常。
/// 结果是刚打开本软件就把鼠标移到别的电脑时打不了字，要先点一下别的窗口才行。
/// 界面不用这些原始事件。必须在事件循环建立之后调用。
pub fn drop_raw_input() -> bool {
    use windows_sys::Win32::UI::Input::*;
    let d = |usage| RAWINPUTDEVICE { usUsagePage: 1, usUsage: usage, dwFlags: RIDEV_REMOVE, hwndTarget: null_mut() };
    let all = [d(2), d(6)];
    unsafe { RegisterRawInputDevices(all.as_ptr(), 2, size_of::<RAWINPUTDEVICE>() as u32) != 0 }
}

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

/// 前台程序的文件名，不带“.exe”。
pub fn foreground_name() -> Option<String> {
    Some(foreground_path()?.file_stem()?.to_string_lossy().into_owned())
}

/// 前台程序的完整路径。
fn foreground_path() -> Option<std::path::PathBuf> {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if p.is_null() {
            return None;
        }
        let mut b = [0u16; 1024];
        let mut n = b.len() as u32;
        let ok = QueryFullProcessImageNameW(p, 0, b.as_mut_ptr(), &mut n) != 0;
        CloseHandle(p);
        ok.then(|| String::from_utf16_lossy(&b[..n as usize]).into())
    }
}

/// 是不是远程控制软件。它们的窗口全屏、隐藏光标都是常态，不能当成游戏。
pub fn is_remote_tool(name: &str) -> bool {
    const NAMES: [&str; 13] = [
        "awesun", "sunloginclient", "sunloginremote", "slrc", "todesk", "anydesk", "rustdesk", "teamviewer", "gameviewer", "mstsc", "msrdc", "parsecd", "vncviewer",
    ];
    let n = name.to_lowercase();
    NAMES.iter().any(|x| n == *x || n.starts_with(&format!("{x}_")) || n.starts_with(&format!("{x}-")))
}

/// 前台窗口是不是本进程的。
pub fn foreground_is_mine() -> bool {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut pid) != 0 && pid == GetCurrentProcessId() }
}

/// 前台窗口是否属于管理员程序。查询被拒绝也说明对方权限更高。
pub fn foreground_is_elevated() -> bool {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(GetForegroundWindow(), &mut pid);
        if pid == 0 {
            return false;
        }
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if p.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut t = null_mut();
        let opened = OpenProcessToken(p, TOKEN_QUERY, &mut t) != 0;
        let denied = !opened && GetLastError() == ERROR_ACCESS_DENIED;
        CloseHandle(p);
        if !opened {
            return denied;
        }
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut n = 0;
        GetTokenInformation(t, TokenElevation, &mut e as *mut _ as _, size_of::<TOKEN_ELEVATION>() as u32, &mut n);
        CloseHandle(t);
        e.TokenIsElevated != 0
    }
}

/// 点“是”就能取得管理员权限吗。普通账户要输入别人的密码，软件会以那个人的身份运行，设置都不是原来的。
pub fn can_elevate() -> bool {
    elevation_type() == Some(TokenElevationTypeLimited)
}

/// 用户没有“管理员”和“普通”两种身份之分，例如关掉了 UAC。查不到时当作有。
fn no_split() -> bool {
    elevation_type() == Some(TokenElevationTypeDefault)
}

/// 本进程用的是两种身份里的管理员那一种吗。查不到时当作是。
/// 看进程，不看线程：线程可能正换着别的身份。
fn is_split_admin() -> bool {
    elevation_type().is_none_or(|k| k != TokenElevationTypeDefault && k != TokenElevationTypeLimited)
}

fn elevation_type() -> Option<i32> {
    unsafe {
        let mut t = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t) == 0 {
            return None;
        }
        let (mut k, mut n) = (0i32, 0);
        let ok = GetTokenInformation(t, TokenElevationType, &mut k as *mut _ as _, 4, &mut n) != 0;
        CloseHandle(t);
        ok.then_some(k)
    }
}

/// `C:\Windows\System32`。向 Windows 查，不看环境变量。
pub fn system_dir() -> std::path::PathBuf {
    let mut b = [0u16; 260];
    let n = unsafe { GetSystemDirectoryW(b.as_mut_ptr(), b.len() as u32) } as usize;
    String::from_utf16_lossy(&b[..n.min(b.len())]).into()
}

/// 用记事本打开。写全路径，不能启动放在旁边的同名程序。
/// 有管理员权限时换成普通身份：文件在普通程序也能改的文件夹里，可能已经被指到别处。
pub fn notepad(file: &std::path::Path) {
    let file = file.to_path_buf();
    // 启动可能要等，出错时还要等用户点确定，都不能卡界面
    std::thread::spawn(move || {
        let exe = system_dir().join("notepad.exe");
        let r = if is_split_admin() {
            helper::run_normal(&exe, &[file.as_os_str()])
        } else {
            std::process::Command::new(exe).arg(&file).spawn().map(|_| ())
        };
        if let Err(e) = r {
            log::warn!("打不开记事本：{e}");
            message_box(&crate::tf!("打不开记事本：{e}。请自己打开这个文件：{file}", e, file = file.display()));
        }
    });
}

/// 以管理员身份再启动一份。用户在 UAC 里拒绝则返回 false。
pub fn relaunch_admin() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let (verb, exe, args) = (wide("runas"), wide(&exe.to_string_lossy()), wide("--wait"));
    let r = unsafe { ShellExecuteW(null_mut(), verb.as_ptr(), exe.as_ptr(), args.as_ptr(), null(), SW_SHOWNORMAL) };
    r as usize > 32
}

/// 只允许运行一份。句柄故意不关，进程退出时由系统回收。
pub fn single_instance() -> bool {
    // 测试时用独立的配置目录，可以和正在用的那份同时运行
    let test = if std::env::var_os("JOYPASS_DIR").is_some() { "Test" } else { "" };
    let name = wide(&format!(r"Local\MyComputerSharedInput{test}")); // 沿用旧名，免得和旧版同时运行
    unsafe {
        let h = CreateMutexW(null(), 0, name.as_ptr());
        if h.is_null() {
            // 管理员身份的实例持有它时，普通身份打不开
            return false;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(h);
            return false;
        }
        true
    }
}

pub fn message_box(text: &str) {
    let (t, c) = (wide(text), wide(tr("欣越 JoyPass")));
    unsafe { MessageBoxW(null_mut(), t.as_ptr(), c.as_ptr(), MB_OK | MB_ICONINFORMATION) };
}
