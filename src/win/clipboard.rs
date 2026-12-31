//! 本机剪贴板：监听复制，放上其他电脑传来的内容。
//!
//! 全部在一个专用线程上进行。COM 调用期间窗口过程可能重入，所以它只记标志，
//! 真正的处理都在消息循环里做。

use crate::lang::tr;
use crate::tf;
use super::data::{self, CF_HDROP};
use crate::clip::{cf, Board, Content, Format, Fresh, Hub};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Weak};
use std::thread::{sleep, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{w, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{DeleteEnhMetaFile, HENHMETAFILE};
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleGetClipboard, OleInitialize, OleIsCurrentClipboard, OleSetClipboard, OleUninitialize};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::*;

enum Cmd {
    Show(Arc<Content>, Fresh),
    Paths(Arc<Content>, Vec<PathBuf>, Fresh),
    Clear,
    Quit,
}

#[derive(Clone)]
struct Port {
    tx: Sender<Cmd>,
    hwnd: isize,
}

impl Port {
    fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as _)), WM_APP, WPARAM(0), LPARAM(0));
        }
    }
}

impl Board for Port {
    fn show(&self, c: Arc<Content>, fresh: Fresh) {
        self.send(Cmd::Show(c, fresh));
    }
    fn paths(&self, c: Arc<Content>, files: Vec<PathBuf>, fresh: Fresh) {
        self.send(Cmd::Paths(c, files, fresh));
    }
    fn clear(&self) {
        self.send(Cmd::Clear);
    }
}

pub struct Clipboard {
    port: Port,
    thread: Option<JoinHandle<()>>,
}

impl Clipboard {
    /// 开始监听，并把自己登记为 `hub` 的剪贴板。
    pub fn start(hub: &Arc<Hub>) -> std::result::Result<Clipboard, String> {
        let (tx, rx) = channel();
        let (ready, wait) = channel();
        let weak = Arc::downgrade(hub);
        let thread = std::thread::spawn(move || run(weak, rx, ready));
        let hwnd = wait.recv().map_err(|e| e.to_string())??;
        let port = Port { tx, hwnd };
        hub.set_board(Box::new(port.clone()));
        Ok(Clipboard { port, thread: Some(thread) })
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.port.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

thread_local! {
    static CHANGED: Cell<Option<Instant>> = const { Cell::new(None) };
    /// 还没读的变化中，最早的一次
    static FIRST: Cell<Option<Instant>> = const { Cell::new(None) };
}
/// 复制时很多软件会连续改几次剪贴板，等它停下来再读
const SETTLE: Duration = Duration::from_millis(60);

/// 来源软件一直没有响应时，最多等多久再读
/// 到时仍要读：命令行程序从不处理消息，但它的内容早已写好（实测过，跳过会漏掉它们的复制）
const OWNER_WAIT: Duration = Duration::from_millis(1500);
/// 一直变个不停时，最多等多久就读
const MAX_WAIT: Duration = Duration::from_secs(4);

/// 来源软件是否在处理消息。
///
/// 很多软件（.NET 等）先放上“需要时再给”的内容，稍后才写入真正的数据。若在两步之间读取，
/// 我们会占着剪贴板等它给数据，而它在等剪贴板，它的复制就会失败。所以没有响应时不去碰剪贴板。
/// 试过只在剪贴板有 DataObject 格式时才等：没有变快，还会让复制图片偶尔失败。
fn owner_ready() -> bool {
    unsafe {
        let Ok(o) = GetClipboardOwner() else { return true };
        SendMessageTimeoutW(o, WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG | SMTO_BLOCK, 20, None).0 != 0
    }
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m == WM_CLIPBOARDUPDATE {
        CHANGED.set(Some(Instant::now()));
        FIRST.set(FIRST.get().or(CHANGED.get()));
        SetTimer(Some(h), 1, SETTLE.as_millis() as u32, None);
        return LRESULT(0);
    }
    DefWindowProcW(h, m, w, l)
}

fn window() -> Result<HWND> {
    unsafe {
        let inst = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst, lpszClassName: w!("JoyPassClipboard"), ..Default::default() };
        RegisterClassW(&class);
        let h = CreateWindowExW(WINDOW_EX_STYLE(0), class.lpszClassName, w!(""), WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(inst), None)?;
        AddClipboardFormatListener(h)?;
        Ok(h)
    }
}

fn run(hub: Weak<Hub>, rx: Receiver<Cmd>, ready: Sender<std::result::Result<isize, String>>) {
    unsafe {
        if let Err(e) = OleInitialize(None) {
            let _ = ready.send(Err(e.message()));
            return;
        }
        let h = match window() {
            Ok(h) => h,
            Err(e) => {
                let _ = ready.send(Err(e.message()));
                return;
            }
        };
        let _ = ready.send(Ok(h.0 as isize));
        let mut d = Desk { hwnd: h, hub, busy: Arc::default(), object: None, late: None };
        let mut msg = MSG::default();
        'main: while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
            if let Some(t) = CHANGED.get() {
                let long = FIRST.get().is_some_and(|t| t.elapsed() > MAX_WAIT);
                let settled = t.elapsed() >= SETTLE - Duration::from_millis(10) && (t.elapsed() > OWNER_WAIT || owner_ready());
                if !settled && !long {
                    // 下面的命令也要等：用户刚复制的内容先登记，否则会被较早的远程内容盖掉
                    SetTimer(Some(h), 1, 30, None);
                    continue;
                }
                d.read();
            }
            loop {
                // 用户刚刚又复制了：命令留到读完之后
                let mut m = MSG::default();
                while PeekMessageW(&mut m, Some(h), WM_CLIPBOARDUPDATE, WM_CLIPBOARDUPDATE, PM_REMOVE).as_bool() {
                    DispatchMessageW(&m);
                }
                if CHANGED.get().is_some() {
                    break;
                }
                let Ok(c) = rx.try_recv() else { break };
                match c {
                    Cmd::Show(c, f) => d.show(c, f),
                    Cmd::Paths(c, p, f) => d.late = Some((c, p, f)),
                    Cmd::Clear => d.clear(),
                    Cmd::Quit => {
                        d.clear();
                        break 'main;
                    }
                }
            }
            d.settle();
        }
        drop(d);
        let _ = RemoveClipboardFormatListener(h);
        let _ = DestroyWindow(h);
        OleUninitialize();
    }
}

/// 还没交给系统的内存块，丢弃时释放。
struct Item(u16, HANDLE);
impl Drop for Item {
    fn drop(&mut self) {
        unsafe {
            if self.0 == cf::ENHMETAFILE {
                let _ = DeleteEnhMetaFile(Some(HENHMETAFILE(self.1 .0)));
            } else {
                let _ = GlobalFree(Some(HGLOBAL(self.1 .0)));
            }
        }
    }
}

type Late = (Arc<Content>, Vec<PathBuf>, Fresh);

struct Desk {
    hwnd: HWND,
    hub: Weak<Hub>,
    busy: Arc<AtomicUsize>,
    /// 放在剪贴板上、粘贴时才取文件的对象
    object: Option<IDataObject>,
    /// 文件已经传好，等正在进行的粘贴结束后换上
    late: Option<Late>,
}

/// 别的软件可能正占用剪贴板，稍等再试。
fn retry<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    for _ in 0..15 {
        if let Ok(v) = f() {
            return Ok(v);
        }
        sleep(Duration::from_millis(20));
    }
    f()
}

impl Desk {
    fn read(&mut self) {
        CHANGED.set(None);
        FIRST.set(None);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), 1);
        }
        let Some(hub) = self.hub.upgrade().filter(|h| h.on()) else { return };
        // 自己放上去的不再发出去。界面上复制的配对码也因此不会外传
        if let Ok(o) = unsafe { GetClipboardOwner() } {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(o, Some(&mut pid)) };
            if pid == unsafe { GetCurrentProcessId() } {
                return;
            }
        }
        self.object = None;
        self.late = None;
        let r = retry(|| unsafe { OleGetClipboard() }).map_err(|e| std::io::Error::other(e.message()));
        match r.and_then(|o| data::read(&o, hub.dir(), hub.door())) {
            Ok(Some(raw)) => hub.local(raw),
            // 剪贴板已是用户的新内容，较早的远程内容不能再盖上去
            Ok(None) => hub.touch(),
            Err(e) => {
                hub.touch();
                hub.note(tf!("没有共用这次复制：{e}", e))
            }
        }
    }

    fn show(&mut self, c: Arc<Content>, fresh: Fresh) {
        if !fresh() {
            return;
        }
        self.late = None;
        let r = if c.meta.files.is_empty() {
            self.put(&c, &[])
        } else {
            let o = data::object(c, None, self.busy.clone());
            let r = retry(|| unsafe { OleSetClipboard(&o) });
            self.object = r.is_ok().then_some(o);
            r
        };
        self.report(r);
    }

    fn settle(&mut self) {
        let Some((_, _, fresh)) = &self.late else { return };
        if !fresh() {
            self.late = None;
        } else if self.busy.load(SeqCst) > 0 {
            unsafe { SetTimer(Some(self.hwnd), 2, 200, None) };
        } else if let Some((c, files, _)) = self.late.take() {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), 2);
            }
            let r = self.put(&c, &files);
            self.report(r);
        }
    }

    /// 直接写入剪贴板。这样即使本软件退出，内容也还在。
    fn put(&mut self, c: &Content, files: &[PathBuf]) -> Result<()> {
        let mut items = Vec::new();
        if !files.is_empty() {
            items.push(Item(CF_HDROP, data::handle(&Format::Std(CF_HDROP), &data::hdrop(files))?));
            items.push(Item(data::register("Preferred DropEffect"), data::handle(&Format::Std(0), &1u32.to_le_bytes())?));
        }
        for (i, b) in c.meta.blobs.iter().enumerate() {
            // 位图先核对再交给系统，只解压一次
            let ok = |v: &Vec<u8>| !matches!(b.format, Format::Std(cf::DIB | cf::DIBV5)) || data::dib_bits(v).is_some();
            match c.blob(i).and_then(|v| ok(&v).then_some(v).ok_or_else(|| std::io::Error::other(tr("位图无效")))).map(|v| data::handle(&b.format, &v)) {
                Ok(Ok(h)) => items.push(Item(data::format_id(&b.format), h)),
                _ => log::warn!("剪贴板格式 {:?} 无法还原", b.format),
            }
        }
        unsafe {
            let seq = GetClipboardSequenceNumber();
            retry(|| OpenClipboard(Some(self.hwnd)))?;
            if GetClipboardSequenceNumber() != seq {
                // 等待期间用户复制了新内容，不能盖掉
                let _ = CloseClipboard();
                return Ok(());
            }
            let r = EmptyClipboard();
            for i in items {
                // 成功后内存归系统所有
                if r.is_ok() && SetClipboardData(i.0 as u32, Some(i.1)).is_ok() {
                    std::mem::forget(i);
                }
            }
            let _ = CloseClipboard();
            self.object = None;
            r
        }
    }

    fn clear(&mut self) {
        self.late = None;
        if let Some(o) = self.object.take() {
            unsafe {
                if OleIsCurrentClipboard(&o).is_ok() {
                    let _ = OleSetClipboard(None);
                }
            }
        }
    }

    fn report(&self, r: Result<()>) {
        if let (Err(e), Some(h)) = (r, self.hub.upgrade()) {
            h.note(tf!("剪贴板被其他软件占用：{e}", e = e.message()));
        }
    }
}
