//! 被控端：把收到的输入注入本机。

use super::drag::Drag;
use super::logon::{Go, Logon};
use super::TAG;
use crate::client::Sink;
use crate::protocol::{Button, Key, ToClient, ToHost};
use std::collections::HashSet;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL};
use windows_sys::Win32::UI::Accessibility::MOUSEKEYS;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// winuser.h 中的值，windows-sys 没有收录
const MKF_MOUSEKEYSON: u32 = 1;
const MKF_AVAILABLE: u32 = 2;

#[derive(Default)]
pub struct Injector {
    keys: HashSet<Key>,
    buttons: HashSet<Button>,
    /// 抬起时注入失败的（例如正处于 UAC 桌面），稍后重试
    failed: HashSet<Up>,
    /// 在锁屏或 UAC 弹窗上松开过的，回到平时的桌面后要核对
    owed: HashSet<Up>,
    /// 锁屏和 UAC 弹窗时走这里
    logon: Option<Logon>,
    /// 上次用的是第几次连接
    link: u32,
    cursor: Option<CursorGuard>,
    drag: Option<Arc<Drag>>,
    out: Option<Sender<ToHost>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Up {
    Key(Key),
    Button(Button),
}

impl Injector {
    /// `drag` 负责跨屏拖动。
    pub fn new(drag: Arc<Drag>) -> Injector {
        let mut i = Injector::default();
        i.drag = Some(drag);
        i.logon = Logon::start();
        i
    }

    /// 锁屏或 UAC 弹窗时：把事件交给输入进程。不归它管的返回 false。
    fn far(&mut self, msg: &ToClient, send: &mut dyn FnMut(Go)) -> bool {
        match *msg {
            ToClient::Move { x, y } => send(Go::Move { x, y }),
            ToClient::Wheel { horizontal, delta } => send(Go::Wheel { horizontal, delta }),
            ToClient::Button { button, down: true } => {
                self.buttons.insert(button);
                send(Go::Button { button, down: true });
            }
            ToClient::Key { key, down: true } => {
                self.keys.insert(key);
                send(Go::Key { key, down: true });
            }
            ToClient::Button { button, down: false } => {
                if self.buttons.remove(&button) {
                    self.far_up(Up::Button(button), send);
                }
            }
            ToClient::Key { key, down: false } => {
                if self.keys.remove(&key) {
                    self.far_up(Up::Key(key), send);
                }
            }
            ToClient::ReleaseAll => {
                let k = std::mem::take(&mut self.keys).into_iter().map(Up::Key);
                for u in k.chain(std::mem::take(&mut self.buttons).into_iter().map(Up::Button)) {
                    self.far_up(u, send);
                }
            }
            _ => return false,
        }
        // 跨屏拖动不能带进锁屏
        if !matches!(msg, ToClient::Move { .. } | ToClient::Wheel { .. }) {
            if let Some(d) = &self.drag {
                // 已经松手、正在等文件传完的，等回来再放下
                if !d.dropping() {
                    d.leave();
                }
            }
        }
        true
    }

    /// 桌面可能正好在切换，那边没收到。所以记下来，回到平时的桌面后再核对。
    fn far_up(&mut self, u: Up, send: &mut dyn FnMut(Go)) {
        send(match u {
            Up::Key(key) => Go::Key { key, down: false },
            Up::Button(button) => Go::Button { button, down: false },
        });
        self.owed.insert(u);
    }

    fn held(&self, u: &Up) -> bool {
        match u {
            Up::Key(k) => self.keys.contains(k),
            Up::Button(b) => self.buttons.contains(b),
        }
    }

    fn up(&mut self, u: Up) {
        let ok = match u {
            Up::Key(k) => send_key(k, false),
            Up::Button(b) => send_button(b, false),
        };
        // 锁屏时系统可能说成功了，其实没有作用
        if !ok || (self.logon.is_some() && super::logon::away()) {
            self.failed.insert(u);
        }
    }
}

impl Sink for Injector {
    fn attach(&mut self, out: Sender<ToHost>) {
        self.out = Some(out);
    }

    fn handle(&mut self, msg: &ToClient) {
        let id = self.logon.as_ref().and_then(|l| l.wanted());
        if let (Some(id), Some(l)) = (id, self.logon.take_if(|_| id.is_some())) {
            // 还没连上时在本机没松成的
            let mut again = std::mem::take(&mut self.failed);
            // 上次的连接可能没送到就断了
            if std::mem::replace(&mut self.link, id) != id {
                again.extend(self.owed.iter().copied());
            }
            for u in again {
                if !self.held(&u) {
                    self.far_up(u, &mut |g| l.send(g));
                }
            }
            let done = self.far(msg, &mut |g| l.send(g));
            self.logon = Some(l);
            if done {
                return;
            }
        } else if !self.owed.is_empty() && !super::logon::away() {
            // 系统认为还按着的才松：平白松开右键会弹出菜单
            let owed = std::mem::take(&mut self.owed);
            self.failed.extend(owed.into_iter().filter(is_down));
        }
        for u in std::mem::take(&mut self.failed) {
            // 又按下了的，等它自己松开
            if !self.held(&u) {
                self.up(u);
            }
        }
        match *msg {
            ToClient::Move { x, y } => {
                move_to(x, y);
            }
            ToClient::Button { button, down } => {
                // 只松开自己按下过的，不干扰本机自带的键鼠
                let drag = self.drag.as_ref().filter(|_| button == Button::Left);
                if down && drag.is_some_and(|d| d.dropping()) {
                    // 松手后还在等文件，此时点击会打断
                } else if down {
                    self.buttons.insert(button);
                    send_button(button, true);
                } else if drag.is_some_and(|d| d.drop_here()) {
                    self.buttons.remove(&button);
                } else if self.buttons.remove(&button) {
                    self.up(Up::Button(button));
                }
            }
            ToClient::Wheel { horizontal, delta } => {
                send_mouse(0, 0, delta, if horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL });
            }
            ToClient::Key { key, down } => {
                // 拖动窗口没有焦点，系统收不到 Esc，这里代为撤销
                if down && key.vk == VK_ESCAPE && self.drag.as_ref().is_some_and(|d| d.leave()) {
                } else if down {
                    self.keys.insert(key);
                    send_key(key, true);
                } else if self.keys.remove(&key) {
                    self.up(Up::Key(key));
                }
            }
            ToClient::DragProbe { no } => {
                let Some(out) = self.out.clone() else { return };
                match &self.drag {
                    Some(d) => d.probe(move |id| {
                        let _ = out.send(ToHost::Drag { no, id });
                    }),
                    None => {
                        let _ = out.send(ToHost::Drag { no, id: None });
                    }
                }
            }
            ToClient::DragEnter { id } => {
                // 之前在这台电脑上按下的左键，已随原来的拖动结束而松开
                self.buttons.remove(&Button::Left);
                if let Some(d) = &self.drag {
                    d.hub().pull_drag("host", id);
                    d.enter(id);
                }
            }
            ToClient::DragLeave => {
                if let Some(d) = &self.drag {
                    d.leave();
                }
            }
            ToClient::ReleaseAll => {
                if let Some(d) = &self.drag {
                    d.leave();
                }
                for k in std::mem::take(&mut self.keys) {
                    self.up(Up::Key(k));
                }
                for b in std::mem::take(&mut self.buttons) {
                    self.up(Up::Button(b));
                }
            }
            ToClient::Welcome { .. } | ToClient::Ping => {
                if self.cursor.is_none() {
                    self.cursor = CursorGuard::new();
                }
            }
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.handle(&ToClient::ReleaseAll);
    }
}

/// 系统认为它现在按着。
fn is_down(u: &Up) -> bool {
    let vk = match u {
        Up::Key(k) => k.vk,
        Up::Button(Button::Left) => VK_LBUTTON,
        Up::Button(Button::Right) => VK_RBUTTON,
        Up::Button(Button::Middle) => VK_MBUTTON,
        Up::Button(Button::X1) => VK_XBUTTON1,
        Up::Button(Button::X2) => VK_XBUTTON2,
    };
    unsafe { GetAsyncKeyState(vk as i32) < 0 }
}

/// 没插鼠标的 Windows 不显示光标。打开"鼠标键"可让它显示；退出时恢复原设置。
struct CursorGuard(MOUSEKEYS);

impl CursorGuard {
    fn new() -> Option<Self> {
        unsafe {
            if GetSystemMetrics(SM_MOUSEPRESENT) != 0 {
                return None;
            }
            let size = size_of::<MOUSEKEYS>() as u32;
            let mut old: MOUSEKEYS = std::mem::zeroed();
            old.cbSize = size;
            if SystemParametersInfoW(SPI_GETMOUSEKEYS, size, &mut old as *mut _ as _, 0) == 0 {
                return None;
            }
            let mut on = old;
            on.dwFlags = MKF_AVAILABLE | MKF_MOUSEKEYSON;
            on.iMaxSpeed = 10;
            on.iTimeToMaxSpeed = 1000;
            SystemParametersInfoW(SPI_SETMOUSEKEYS, size, &mut on as *mut _ as _, 0);
            Some(Self(old))
        }
    }
}

impl Drop for CursorGuard {
    fn drop(&mut self) {
        unsafe { SystemParametersInfoW(SPI_SETMOUSEKEYS, self.0.cbSize, &mut self.0 as *mut _ as _, 0) };
    }
}

fn send(input: INPUT) -> bool {
    unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) == 1 }
}

fn send_mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> bool {
    let mi = MOUSEINPUT { dx, dy, mouseData: data as _, dwFlags: flags, time: 0, dwExtraInfo: TAG };
    send(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } })
}

/// 像素 → SendInput 的 0..65536 坐标。取像素中心，保证换算回来是同一个像素。
fn normalize(p: i32, origin: i32, size: i32) -> i32 {
    ((((p - origin) as i64) * 65536 + 32768) / size.max(1) as i64) as i32
}

/// 事件带本软件的标记，钩子不会把它当成用户的动作。
pub fn move_to(x: i32, y: i32) -> bool {
    let (l, t, w, h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    send_mouse(normalize(x, l, w), normalize(y, t, h), 0, flags)
}

/// 按下或松开左键。跨屏拖动用。
pub fn left(down: bool) -> bool {
    // 左右键互换时，注入的是物理键，要反过来才是“左键”
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
    send_button(if swapped { Button::Right } else { Button::Left }, down)
}

/// 光标不动，只产生一次移动事件。
pub fn jiggle() {
    // 在屏幕右边缘先往左，否则每次都会净移动一格
    let edge = unsafe {
        let mut p = std::mem::zeroed();
        GetCursorPos(&mut p);
        p.x += 1;
        MonitorFromPoint(p, MONITOR_DEFAULTTONULL).is_null()
    };
    let d = if edge { -1 } else { 1 };
    send_mouse(d, 0, 0, MOUSEEVENTF_MOVE);
    send_mouse(-d, 0, 0, MOUSEEVENTF_MOVE);
}

/// 输入进程用。
pub(super) fn put(g: Go) -> bool {
    match g {
        Go::Move { x, y } => move_to(x, y),
        Go::Button { button, down } => send_button(button, down),
        Go::Wheel { horizontal, delta } => send_mouse(0, 0, delta, if horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL }),
        Go::Key { key, down } => send_key(key, down),
    }
}

fn send_button(b: Button, down: bool) -> bool {
    let (d, u, data) = match b {
        Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        Button::X1 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
        Button::X2 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
    };
    send_mouse(0, 0, data, if down { d } else { u })
}

fn send_key(k: Key, down: bool) -> bool {
    let mut flags = 0;
    if k.ext {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    let ki = KEYBDINPUT { wVk: k.vk, wScan: k.scan, dwFlags: flags, time: 0, dwExtraInfo: TAG };
    send(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只看交出去的事件，不真的动键鼠。
    #[test]
    fn the_logon_screen_gets_the_input() {
        let mut i = Injector::default();
        let go = |i: &mut Injector, m| {
            let mut v = Vec::new();
            let done = i.far(&m, &mut |g| v.push(g));
            (done, v)
        };
        let (k, b) = (Key { vk: 13, scan: 28, ext: false }, Button::Left);
        assert_eq!(go(&mut i, ToClient::Move { x: 3, y: 4 }), (true, vec![Go::Move { x: 3, y: 4 }]));
        // 没按过的不松
        assert_eq!(go(&mut i, ToClient::Key { key: k, down: false }), (true, vec![]));
        assert!(i.owed.is_empty());
        for down in [true, false] {
            assert_eq!(go(&mut i, ToClient::Key { key: k, down }), (true, vec![Go::Key { key: k, down }]));
        }
        assert!(i.owed.contains(&Up::Key(k)), "回到平时的桌面后要核对");
        go(&mut i, ToClient::Key { key: k, down: true });
        assert!(i.held(&Up::Key(k)), "又按下了，不能替用户松开");
        go(&mut i, ToClient::Button { button: b, down: true });
        let (_, v) = go(&mut i, ToClient::ReleaseAll);
        assert_eq!(v, [Go::Key { key: k, down: false }, Go::Button { button: b, down: false }]);
        assert!(i.keys.is_empty() && i.buttons.is_empty() && i.owed.len() == 2 && i.failed.is_empty());
        // 不归它管
        assert_eq!(go(&mut i, ToClient::Ping), (false, vec![]));
        // 没有真的按过，所以什么也不用松
        assert!(!is_down(&Up::Key(Key { vk: VK_F24, scan: 0, ext: false })));
    }

    #[test]
    fn every_pixel_survives_normalization() {
        for (origin, size) in [(0, 1920), (-2560, 6400), (0, 3840), (-1080, 2520), (0, 15360)] {
            for p in origin..origin + size {
                let n = normalize(p, origin, size) as i64;
                assert!((0..65536).contains(&n));
                assert_eq!((n * size as i64 / 65536) as i32 + origin, p);
            }
        }
    }
}
