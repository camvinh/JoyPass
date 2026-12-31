//! 跨屏拖动里和 Windows 拖放（OLE）打交道的部分：接收正在拖的内容，以及重新开始一次拖动。
//!
//! 主进程和来源、目标软件的权限不同时，Windows 不让它们拖放，所以这部分可以放到
//! 普通权限的小进程里运行，见 `helper`。鼠标和进度经过 `Mouse`、`Ride`，不直接操作。

use super::{data, wide};
use crate::clip::{Content, Door, Raw};
use crate::lang::tr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows::core::{implement, Ref, Result, BOOL, HRESULT, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::*;

/// 等拖动把数据对象交过来的时间。拖窗口、拉滑块时等满就放弃
const PROBE_WAIT: Duration = Duration::from_millis(250);

/// 接收时要用的鼠标动作。
pub trait Mouse {
    /// 光标原地动一下，触发一次移动事件。
    fn nudge(&self);
    /// 松开左键，结束原来的拖动。
    fn left_up(&self) -> bool;
}

/// 进行中的一次拖动。
pub trait Ride: Send + Sync {
    fn nudge(&self);
    /// 没有被撤销
    fn alive(&self) -> bool;
    /// 现在可以放下
    fn commit(&self) -> bool;
    fn started(&self);
    fn dropped(&self);
    /// 按下左键。已撤销时不按，返回 false。
    fn press(&self) -> bool;
    /// 松开左键，允许下一次拖动。可以多次调用。
    fn finish(&self);
}

fn cursor() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

struct Ole;
impl Ole {
    fn new() -> Result<Ole> {
        unsafe { OleInitialize(None) }.map(|_| Ole)
    }
}
impl Drop for Ole {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

/// 窗口半径。要大到光标在几十毫秒内跑不出去
const HALF: i32 = 200;

struct Window(HWND);
impl Window {
    /// 以光标为中心的小窗口：置顶、不抢焦点、几乎透明。
    fn new() -> Result<Window> {
        unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            DefWindowProcW(h, m, w, l)
        }
        unsafe {
            let inst = GetModuleHandleW(None)?.into();
            let class = wide("JoyPassDrag");
            let name = PCWSTR(class.as_ptr());
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: name, ..Default::default() });
            let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
            let p = cursor();
            let h = CreateWindowExW(ex, name, None, WS_POPUP, p.x - HALF, p.y - HALF, 2 * HALF, 2 * HALF, None, None, Some(inst), None)?;
            SetLayeredWindowAttributes(h, COLORREF(0), 1, LWA_ALPHA)?;
            Ok(Window(h))
        }
    }
    fn show(&self) {
        let p = cursor();
        unsafe {
            let _ = SetWindowPos(self.0, Some(HWND_TOPMOST), p.x - HALF, p.y - HALF, 2 * HALF, 2 * HALF, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    }
    /// 光标下最上层的是不是本窗口。
    fn under_cursor(&self) -> bool {
        unsafe { WindowFromPoint(cursor()) == self.0 }
    }
    fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.0, SW_HIDE);
        }
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

/// 处理消息，直到条件成立（true）或超时（false）。
fn pump(time: Duration, mut f: impl FnMut(&MSG) -> bool) -> bool {
    let end = Instant::now() + time;
    let mut m = MSG::default();
    loop {
        while unsafe { PeekMessageW(&mut m, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&m) };
            if f(&m) {
                return true;
            }
        }
        if f(&MSG::default()) {
            return true;
        }
        if Instant::now() > end {
            return false;
        }
        sleep(Duration::from_millis(2));
    }
}

// ---------- 离开 ----------

#[derive(Default)]
struct Got {
    entered: bool,
    /// 光标不在接收窗口上
    left: bool,
    /// 收到过多少次 DragOver
    overs: u32,
    raw: Option<Raw>,
}

#[implement(IDropTarget, Agile = false)]
struct Catcher {
    tmp: PathBuf,
    door: Option<Door>,
    got: Arc<Mutex<Got>>,
}

impl IDropTarget_Impl for Catcher_Impl {
    fn DragEnter(&self, o: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, eff: *mut DROPEFFECT) -> Result<()> {
        unsafe { *eff = DROPEFFECT_NONE };
        self.got.lock().unwrap().left = false;
        if !self.got.lock().unwrap().entered {
            let raw = o.as_ref().and_then(|o| data::read(o, &self.tmp, &self.door).ok().flatten());
            let mut g = self.got.lock().unwrap();
            g.raw = raw.filter(|r| !r.blobs.is_empty() || !r.files.is_empty());
            g.entered = true;
        }
        Ok(())
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, eff: *mut DROPEFFECT) -> Result<()> {
        unsafe { *eff = DROPEFFECT_NONE };
        self.got.lock().unwrap().overs += 1;
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        self.got.lock().unwrap().left = true;
        Ok(())
    }
    fn Drop(&self, _: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, eff: *mut DROPEFFECT) -> Result<()> {
        unsafe { *eff = DROPEFFECT_NONE };
        self.got.lock().unwrap().left = true;
        Ok(())
    }
}

/// 光标处是不是正在拖内容。是就读出来，并结束原来的拖动。`tmp` 里的文件用 `door` 的身份写。
pub fn catch(tmp: PathBuf, door: Option<Door>, mouse: &dyn Mouse) -> Option<Raw> {
    let _ole = Ole::new().ok()?;
    let w = Window::new().ok()?;
    let got = Arc::new(Mutex::new(Got::default()));
    let t: IDropTarget = Catcher { tmp, door, got: got.clone() }.into();
    unsafe { RegisterDragDrop(w.0, &t) }.ok()?;
    w.show();
    mouse.nudge();
    let mut last = Instant::now();
    pump(PROBE_WAIT, |_| {
        if last.elapsed() > Duration::from_millis(30) {
            last = Instant::now();
            // 用户还在移动，窗口要跟着
            w.show();
            mouse.nudge();
        }
        got.lock().unwrap().entered
    });
    let mut raw = got.lock().unwrap().raw.take();
    if raw.is_some() {
        // 读内容可能花了一段时间，光标也许已经移开。必须确认接收方仍是本窗口才能松开左键，
        // 否则原来的内容会被放进光标下的别的地方
        let n = got.lock().unwrap().overs;
        let mut last = Instant::now() - Duration::from_secs(1);
        let safe = pump(Duration::from_millis(600), |_| {
            if last.elapsed() > Duration::from_millis(20) {
                last = Instant::now();
                w.show();
                mouse.nudge();
            }
            let g = got.lock().unwrap();
            g.overs > n && !g.left && w.under_cursor()
        });
        if safe && mouse.left_up() {
            pump(Duration::from_millis(500), |_| got.lock().unwrap().left);
        } else {
            raw = None;
        }
    }
    unsafe {
        let _ = RevokeDragDrop(w.0);
    }
    raw
}

// ---------- 进入 ----------

#[implement(IDropSource, Agile = false)]
struct Source(Arc<dyn Ride>);

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, esc: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        self.0.started();
        if esc.as_bool() || !self.0.alive() {
            DRAGDROP_S_CANCEL
        } else if !keys.contains(MK_LBUTTON) {
            // 不是我们松开的（例如那台电脑自己的鼠标点了一下），文件可能还没传完
            if self.0.commit() {
                self.0.dropped();
                DRAGDROP_S_DROP
            } else {
                DRAGDROP_S_CANCEL
            }
        } else {
            S_OK
        }
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// 在光标处用 `c` 开始一次系统拖动，直到目标软件取完内容才返回。
pub fn carry(c: Arc<Content>, paths: Option<Vec<PathBuf>>, s: Arc<dyn Ride>) -> std::io::Result<()> {
    let e = |e: windows::core::Error| std::io::Error::other(e.message());
    let _ole = Ole::new().map_err(e)?;
    let w = Window::new().map_err(e)?;
    let busy = Arc::new(AtomicUsize::new(0));
    let files = !c.meta.files.is_empty();
    let o = data::object(c, paths, busy.clone());
    if !s.alive() {
        return Ok(());
    }
    // 只有光标下确实是本窗口才能按，否则会按到用户的图标或按钮上
    let mut tries = 0;
    while { w.show(); !w.under_cursor() } {
        tries += 1;
        if tries > 20 {
            return Err(std::io::Error::other(tr("光标处有权限更高或始终置顶的窗口")));
        }
        pump(Duration::from_millis(5), |_| false);
    }
    if !s.press() {
        // 没有撤销却按不了
        return if s.alive() { Err(std::io::Error::other(tr("光标处有权限更高的窗口"))) } else { Ok(()) };
    }
    if !pump(Duration::from_millis(500), |m| m.hwnd == w.0 && m.message == WM_LBUTTONDOWN) {
        // 趁窗口还在，把左键松在它上面
        s.finish();
        pump(Duration::from_millis(50), |_| false);
        return Err(std::io::Error::other(tr("光标处有权限更高的窗口")));
    }
    // 窗口藏起来，下面的软件才能成为接收方；鼠标由系统的拖动过程接管
    w.hide();
    s.nudge();
    let src: IDropSource = Source(s.clone()).into();
    // 文件只允许复制。文字、链接还允许“链接”，浏览器标签栏等需要它
    let allow = if files { DROPEFFECT_COPY } else { DROPEFFECT_COPY | DROPEFFECT_LINK };
    let mut eff = DROPEFFECT_NONE;
    let r = unsafe { DoDragDrop(&o, &src, allow, &mut eff) };
    log::debug!("拖动结束 {r:?} {eff:?}");
    // 松开左键，允许下一次拖动
    s.finish();
    drop(o);
    if r != DRAGDROP_S_DROP {
        return if r == DRAGDROP_S_CANCEL { Ok(()) } else { Err(e(r.into())) };
    }
    // 有的软件放下后才慢慢取内容，数据对象属于本线程，取完之前要继续处理消息
    pump(Duration::from_secs(5), |_| false);
    pump(Duration::from_secs(24 * 3600), |_| busy.load(SeqCst) == 0);
    Ok(())
}
