//! 拖放小进程。主进程有管理员权限时，Windows 不让它和普通程序拖放，
//! 所以借资源管理器的普通身份另开一个自己，只做拖放。设计和安全考虑见
//! `docs/superpowers/specs/2026-12-31-drag-helper-design.md`。
//!
//! 主进程不信任小进程：用户的其他普通程序也能控制它。

use super::drag::Near;
use super::drag_ole::{self as ole, Mouse, Ride};
use super::{task, wide};
use crate::clip::{Content, Door, Format, Item, Raw, CHUNK, MAX_FILES};
use crate::lang::{self, tr, Lang};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Error, ErrorKind, Read, Result, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::{sleep, spawn};
use std::time::{Duration, Instant};
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSEnumerateProcessesW, WTSFreeMemory};
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, GetCursorPos, GetShellWindow, GetWindowThreadProcessId, WindowFromPoint};

const ARG: &str = "--drag-helper";
/// 主进程发出的一帧的上限。内容最多 128 MB，其余留给清单
const MAX_DOWN: u32 = 256 << 20;
/// 小进程发出的一帧的上限
const MAX_UP: u32 = 160 << 20;
/// 没有在等它交内容时的上限
const SMALL_UP: u32 = 64 << 10;
/// 小进程启动后，多久之内要连上来。内存紧张时启动很慢
const CONNECT_WAIT: Duration = Duration::from_secs(20);
/// 小进程多久没开始接收就放弃这次拖动
const BEGIN_WAIT: Duration = Duration::from_millis(1500);
/// 取压缩包、附件里的文件可能较慢
const CATCH_WAIT: Duration = Duration::from_secs(120);
/// 开始拖动时，多久之内要来请求按下左键
const PRESS_WAIT: Duration = Duration::from_secs(5);
/// 撤销以后最多再等它多久
const CANCEL_WAIT: Duration = Duration::from_secs(2);
/// 松开左键后，目标软件多久没有接收就撤销
const TAKE_WAIT: Duration = Duration::from_secs(10);
/// 还没写给小进程的答复超过这么多，就不再替它读文件
const MAX_READS: usize = 64;
/// 超过这么多，就当作它坏了
const MAX_DUE: usize = 4096;
/// 每个小进程最多记多少条日志
const MAX_LOGS: usize = 500;

type Wide = Vec<u16>;

/// 主进程 → 小进程。`no` 是第几次操作，`req` 是第几个请求。
#[derive(Serialize, Deserialize)]
enum Down {
    Catch { no: u32, tmp: Wide },
    Carry { no: u32, lang: Lang, meta: Vec<u8>, blobs: Vec<Vec<u8>>, paths: Option<Vec<Wide>> },
    Cancel { no: u32 },
    Commit { no: u32, on: bool },
    Yes { req: u32, ok: bool },
    Data { req: u32, r: std::result::Result<Vec<u8>, String> },
}

/// 小进程 → 主进程。
#[derive(Serialize, Deserialize)]
enum Up {
    Nudge { no: u32 },
    LeftUp { no: u32, req: u32 },
    Caught { no: u32, raw: Option<Flat> },
    Press { no: u32, req: u32 },
    Started { no: u32 },
    Dropped { no: u32 },
    Committed { no: u32 },
    Finish { no: u32, req: u32 },
    Read { no: u32, req: u32, file: u32, offset: u64, len: u32 },
    Done { no: u32, err: Option<String> },
    Log { warn: bool, text: String },
}

/// 拖出来的内容，连成几整块：很多零碎的小块解码后会胀大几十倍。
#[derive(Serialize, Deserialize)]
struct Flat {
    /// 各种格式和长度，postcard
    heads: Vec<u8>,
    body: Vec<u8>,
    /// 路径，每个后面跟一个 0
    files: Wide,
}

impl Flat {
    fn new(r: Raw) -> Flat {
        let heads: Vec<(&Format, u32)> = r.blobs.iter().map(|(f, b)| (f, b.len() as u32)).collect();
        Flat {
            heads: postcard::to_stdvec(&heads).unwrap_or_default(),
            files: r.files.iter().flat_map(|p| to_wide(p).into_iter().chain(Some(0))).collect(),
            body: r.blobs.into_iter().flat_map(|(_, b)| b).collect(),
        }
    }
    fn open(self) -> Option<Raw> {
        if self.heads.len() > SMALL_UP as usize {
            return None;
        }
        let heads: Vec<(Format, u32)> = postcard::from_bytes(&self.heads).ok()?;
        let (mut blobs, mut rest) = (Vec::new(), &self.body[..]);
        for (f, n) in heads {
            let (b, r) = rest.split_at_checked(n as usize)?;
            blobs.push((f, b.to_vec()));
            rest = r;
        }
        let files = self.files.split(|c| *c == 0).filter(|p| !p.is_empty()).take(MAX_FILES + 1).map(from_wide).collect();
        Some(Raw { blobs, files })
    }
}

/// 小进程给的文字，显示或写日志以前先截短，去掉换行等。
fn tidy(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(200).collect()
}

fn to_wide(p: &std::path::Path) -> Wide {
    p.as_os_str().encode_wide().collect()
}
fn from_wide(w: &[u16]) -> PathBuf {
    OsString::from_wide(w).into()
}

pub(super) fn write<T: Serialize>(f: &mut File, m: &T, max: u32) -> Result<()> {
    let b = postcard::to_stdvec(m).map_err(Error::other)?;
    let n = u32::try_from(b.len()).ok().filter(|n| *n <= max).ok_or_else(|| Error::other("frame too big"))?;
    f.write_all(&n.to_le_bytes())?;
    f.write_all(&b)
}

/// 收一帧。超过 `max` 就断开；超过 `now` 的丢掉，返回 None。
pub(super) fn read<T: DeserializeOwned>(f: &mut impl Read, max: u32, now: impl FnOnce() -> u32) -> Result<Option<T>> {
    let mut n = [0; 4];
    f.read_exact(&mut n)?;
    let n = u32::from_le_bytes(n);
    if n > max {
        return Err(Error::other("frame too big"));
    }
    if n > now() {
        let got = std::io::copy(&mut f.take(n as u64), &mut std::io::sink())?;
        return if got == n as u64 { Ok(None) } else { Err(std::io::ErrorKind::UnexpectedEof.into()) };
    }
    // 收到多少才占多少内存，不按对方说的先占
    let mut b = Vec::new();
    f.take(n as u64).read_to_end(&mut b)?;
    if b.len() != n as usize {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    postcard::from_bytes(&b).map(Some).map_err(Error::other)
}

/// 排队写出，写的人不用等。写不出去时结束，关掉管道，对方就知道了。
/// `P` 是随消息带着的东西，写完才放掉。
fn writer<T: Serialize + Send + 'static, P: Send + 'static>(mut f: File, max: u32) -> Sender<(T, P)> {
    let (tx, rx) = channel::<(T, P)>();
    spawn(move || while rx.recv().is_ok_and(|(m, _p)| write(&mut f, &m, max).is_ok()) {});
    tx
}

// ---------- 主进程一侧 ----------

pub(super) struct Handle(pub(super) HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// 启动好的小进程。
struct Proc {
    pid: u32,
    /// 测试时没有
    handle: Option<Handle>,
}
impl Proc {
    /// 结束它，等到它真的不在了。
    fn kill(&self) {
        if let Some(h) = &self.handle {
            unsafe {
                TerminateProcess(h.0, 1);
                WaitForSingleObject(h.0, 500);
            }
        }
    }
    fn exited(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| unsafe { WaitForSingleObject(h.0, 0) } == WAIT_OBJECT_0)
    }
}

/// 主进程替小进程做的动作。测试里换掉。
#[derive(Clone, Copy)]
struct Io {
    nudge: fn(),
    /// 光标下的窗口是不是这个进程的
    under: fn(u32) -> bool,
}

fn under(pid: u32) -> bool {
    unsafe {
        let mut p = POINT { x: 0, y: 0 };
        let mut owner = 0;
        GetCursorPos(&mut p) != 0 && GetWindowThreadProcessId(WindowFromPoint(p), &mut owner) != 0 && owner == pid
    }
}

enum Seen {
    Begun,
    End(Option<Raw>),
}

/// 一次拖动怎样结束的。
enum End {
    Done(Option<String>),
    /// 小进程断开了
    Gone,
    /// 目标软件没有接收
    Stuck,
}

struct Probe {
    tx: Sender<Seen>,
    begun: bool,
    /// 已经替它松开过左键
    up: bool,
}

struct Riding {
    near: Arc<Near>,
    c: Arc<Content>,
    pressed: bool,
    tx: Sender<Option<String>>,
}

#[derive(Default)]
struct St {
    dead: bool,
    probes: HashMap<u32, Probe>,
    rides: HashMap<u32, Riding>,
    acks: HashMap<u32, Sender<()>>,
}

/// 一个还没写出去的答复。写完放掉时，计数才减一。
struct Due(Arc<AtomicUsize>);
impl Drop for Due {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

pub(super) struct Worker {
    q: Sender<(Down, Option<Due>)>,
    st: Mutex<St>,
    next: AtomicU32,
    due: Arc<AtomicUsize>,
    /// 连续几次没有及时响应
    misses: AtomicU32,
    logs: AtomicUsize,
    nudged: Mutex<Option<Instant>>,
    proc: Proc,
    door: Option<Door>,
    io: Io,
}

/// 告诉小进程某一次拖动的变化。
#[derive(Clone)]
pub(super) struct Tell {
    w: Weak<Worker>,
    no: u32,
}
impl Tell {
    /// 小进程卡住了：结束它，会自动重启。可能等一会儿，不能在钩子线程用。
    pub(super) fn kill(&self) {
        if let Some(w) = self.w.upgrade() {
            log::warn!("拖放小进程没有确认放下，重启它");
            w.die();
        }
    }
    /// 不会等待，可以在钩子线程用。
    pub(super) fn cancel(&self) {
        if let Some(w) = self.w.upgrade() {
            w.send(Down::Cancel { no: self.no });
        }
    }
    /// 小进程收到后，返回的接收端会有回音。它断开时接收端立刻出错。
    pub(super) fn commit(&self, on: bool) -> Receiver<()> {
        let (tx, rx) = channel();
        if let Some(w) = self.w.upgrade() {
            let mut s = w.lock();
            if s.rides.contains_key(&self.no) {
                s.acks.insert(self.no, tx);
                drop(s);
                w.send(Down::Commit { no: self.no, on });
            }
        }
        rx
    }
}

impl Worker {
    fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn send(&self, m: Down) {
        let _ = self.q.send((m, None));
    }
    fn due(&self) -> Due {
        self.due.fetch_add(1, SeqCst);
        Due(self.due.clone())
    }
    fn reply(&self, m: Down) {
        let _ = self.q.send((m, Some(self.due())));
    }

    /// 读拖出来的文件时用的身份：用户的普通身份。
    pub(super) fn door(&self) -> Option<Door> {
        self.door.clone()
    }

    /// 光标处是不是正在拖内容。是就读出来，并结束原来的拖动。
    pub(super) fn catch(&self, tmp: PathBuf) -> Option<Raw> {
        let no = self.next.fetch_add(1, SeqCst);
        let (tx, rx) = channel();
        {
            let mut s = self.lock();
            if s.dead {
                return None;
            }
            s.probes.insert(no, Probe { tx, begun: false, up: false });
        }
        self.send(Down::Catch { no, tmp: to_wide(&tmp) });
        let first = rx.recv_timeout(BEGIN_WAIT);
        // 偶尔慢一次可能是电脑太忙，连续两次就重启它
        let misses = if first.is_ok() { self.misses.swap(0, SeqCst) } else { self.misses.fetch_add(1, SeqCst) + 1 };
        let r = match first {
            Ok(Seen::End(r)) => r,
            Ok(Seen::Begun) => match rx.recv_timeout(CATCH_WAIT) {
                Ok(Seen::End(r)) => r,
                _ => None,
            },
            Err(_) => {
                log::warn!("拖放小进程没有及时响应");
                if misses >= 2 {
                    self.die();
                }
                None
            }
        };
        // 之后它再要求松开左键，不会照做
        self.lock().probes.remove(&no);
        r
    }

    /// 在光标处开始拖动，直到目标软件取完内容才返回。
    pub(super) fn carry(self: &Arc<Self>, c: Arc<Content>, paths: Option<Vec<PathBuf>>, near: Near) -> Result<()> {
        let no = self.next.fetch_add(1, SeqCst);
        let near = Arc::new(near);
        let (tx, rx) = channel();
        let (meta, blobs) = c.parts();
        {
            let mut s = self.lock();
            if s.dead {
                return Err(Error::other(tr("拖动被中断，请再拖一次")));
            }
            s.rides.insert(no, Riding { near: near.clone(), c, pressed: false, tx });
        }
        near.session().go_far(Tell { w: Arc::downgrade(self), no });
        let paths = paths.map(|v| v.iter().map(|p| to_wide(p)).collect());
        self.send(Down::Carry { no, lang: lang::now(), meta, blobs, paths });
        // 在 go_far 之前就撤销了的，小进程还不知道
        if !near.alive() {
            self.send(Down::Cancel { no });
        }
        let r = self.wait(no, &near, &rx);
        let cancelled = !near.alive();
        {
            let mut s = self.lock();
            s.rides.remove(&no);
            s.acks.remove(&no);
        }
        near.finish();
        match r {
            End::Done(None) => Ok(()),
            End::Stuck => Err(Error::other(tr("拖动被中断，请再拖一次"))),
            // 用户自己撤销的，或撤销的原因已经提示过
            _ if cancelled => Ok(()),
            End::Done(Some(e)) => Err(Error::other(tidy(&e))),
            End::Gone => Err(Error::other(tr("拖动被中断，请再拖一次"))),
        }
    }

    /// 等一次拖动结束。小进程或目标软件卡住时不能一直等，否则用户的左键一直用不了。
    fn wait(&self, no: u32, near: &Near, rx: &Receiver<Option<String>>) -> End {
        let start = Instant::now();
        let (mut off, mut open, mut stuck): (Option<Instant>, Option<Instant>, bool) = (None, None, false);
        loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(_) if stuck => return End::Stuck,
                Ok(e) => return End::Done(e),
                Err(RecvTimeoutError::Disconnected) => return End::Gone,
                Err(RecvTimeoutError::Timeout) => {}
            }
            // 已经放下：目标软件取大文件要多久都行
            if near.session().was_dropped() {
                continue;
            }
            if !near.alive() {
                if off.get_or_insert_with(Instant::now).elapsed() > CANCEL_WAIT {
                    // 多半是目标软件卡住了。小进程可能还在替别的拖动传文件，不结束它
                    log::warn!("撤销后拖动没有结束，不再等");
                    return if stuck { End::Stuck } else { End::Done(None) };
                }
            } else if near.commit() {
                if open.get_or_insert_with(Instant::now).elapsed() > TAKE_WAIT {
                    log::warn!("松开左键后目标软件没有接收，撤销");
                    stuck = true;
                    near.session().stop();
                }
            } else if start.elapsed() > PRESS_WAIT && !self.lock().rides.get(&no).is_none_or(|r| r.pressed) {
                log::warn!("拖放小进程没有开始拖动，重启它");
                self.die();
            }
        }
    }

    fn near(&self, no: u32) -> Option<Arc<Near>> {
        self.lock().rides.get(&no).map(|r| r.near.clone())
    }

    fn handle(&self, m: Up) {
        match m {
            Up::Nudge { no } => {
                let ok = {
                    let mut s = self.lock();
                    let riding = s.rides.contains_key(&no);
                    let probing = s.probes.get_mut(&no).map(|p| {
                        if !std::mem::replace(&mut p.begun, true) {
                            let _ = p.tx.send(Seen::Begun);
                        }
                    });
                    riding || probing.is_some()
                };
                // 限制快慢，免得被用来塞满输入队列
                let mut last = self.nudged.lock().unwrap();
                if ok && last.is_none_or(|t| t.elapsed() > Duration::from_millis(3)) {
                    *last = Some(Instant::now());
                    (self.io.nudge)();
                }
            }
            Up::LeftUp { no, req } => {
                let first = self.lock().probes.get_mut(&no).is_some_and(|p| !std::mem::replace(&mut p.up, true));
                let ok = first && (self.io.under)(self.proc.pid) && super::inject::left(false);
                self.reply(Down::Yes { req, ok });
            }
            Up::Caught { no, raw } => {
                let probe = self.lock().probes.remove(&no);
                if let Some(p) = probe {
                    let _ = p.tx.send(Seen::End(raw.and_then(Flat::open)));
                }
            }
            Up::Press { no, req } => {
                let first = self.lock().rides.get_mut(&no).and_then(|r| (!std::mem::replace(&mut r.pressed, true)).then(|| r.near.clone()));
                // 别的程序可能控制了小进程，想借我们点击管理员窗口
                let ok = first.is_some_and(|n| (self.io.under)(self.proc.pid) && n.press());
                if !ok {
                    log::info!("没有替小进程按下左键：已撤销，或光标下不是它的窗口");
                }
                self.reply(Down::Yes { req, ok });
            }
            Up::Started { no } => {
                if let Some(n) = self.near(no) {
                    n.started();
                }
            }
            Up::Dropped { no } => {
                // 没允许放下时，它说放下了也不算
                if let Some(n) = self.near(no).filter(|n| n.commit()) {
                    n.dropped();
                }
            }
            Up::Committed { no } => {
                if let Some(t) = self.lock().acks.remove(&no) {
                    let _ = t.send(());
                }
            }
            Up::Finish { no, req } => {
                if let Some(n) = self.near(no) {
                    n.finish();
                }
                self.reply(Down::Yes { req, ok: true });
            }
            Up::Read { no, req, file, offset, len } => {
                // 以管理员身份打开的本机文件不给它读。这种内容给的是原始路径，用不着读
                let c = self.lock().rides.get(&no).map(|r| r.c.clone()).filter(|c| c.shareable());
                let Some(c) = c.filter(|_| self.due.load(SeqCst) < MAX_READS) else {
                    return self.reply(Down::Data { req, r: Err(String::new()) });
                };
                let (q, due) = (self.q.clone(), self.due());
                // 要等来源电脑，不能占着读管道的线程
                spawn(move || {
                    let r = c.read(Item::File(file), offset, len.min(CHUNK)).map_err(|e| {
                        log::warn!("读取远程文件失败: {e}");
                        e.to_string()
                    });
                    let _ = q.send((Down::Data { req, r }, Some(due)));
                });
            }
            Up::Done { no, err } => {
                if let Some(r) = self.lock().rides.get(&no) {
                    let _ = r.tx.send(err);
                }
            }
            Up::Log { warn, text } => {
                if self.logs.fetch_add(1, SeqCst) < MAX_LOGS {
                    let level = if warn { log::Level::Warn } else { log::Level::Info };
                    log::log!(level, "小进程：{}", tidy(&text));
                }
            }
        }
    }

    /// 小进程断开了，或者要重启它：等着它的都不用再等。
    fn die(&self) {
        // 先结束它再松开左键，免得它把内容放下
        self.proc.kill();
        let old = std::mem::replace(&mut *self.lock(), St { dead: true, ..Default::default() });
        for r in old.rides.values() {
            r.near.finish();
        }
    }
}

/// 让小进程一直在。
pub(super) struct Keeper(Arc<Mutex<Option<Arc<Worker>>>>);

impl Keeper {
    pub(super) fn start() -> Keeper {
        let slot: Arc<Mutex<Option<Arc<Worker>>>> = Arc::default();
        let weak = Arc::downgrade(&slot);
        spawn(move || {
            let (mut wait, mut last) = (1, String::new());
            // 开机时资源管理器可能还没起来，所以要重试
            while weak.strong_count() > 0 {
                match launch() {
                    Ok((w, gone)) => {
                        log::info!("拖放小进程已启动");
                        last.clear();
                        let t = Instant::now();
                        let Some(s) = weak.upgrade() else { return };
                        *s.lock().unwrap() = Some(w);
                        drop(s);
                        let _ = gone.recv();
                        let Some(s) = weak.upgrade() else { return };
                        *s.lock().unwrap() = None;
                        log::warn!("拖放小进程退出了，马上重启");
                        if t.elapsed() > Duration::from_secs(60) {
                            wait = 1;
                        }
                    }
                    Err(e) => {
                        let e = e.to_string();
                        if e != last {
                            log::warn!("拖放小进程没有启动，普通程序的内容暂时不能跨屏拖动：{e}");
                            last = e;
                        }
                    }
                }
                sleep(Duration::from_secs(wait));
                wait = (wait * 2).min(60);
            }
        });
        Keeper(slot)
    }

    pub(super) fn get(&self) -> Option<Arc<Worker>> {
        self.0.lock().unwrap().clone()
    }
}

/// 启动小进程并连上。第二项在它断开时有回音。
fn launch() -> Result<(Arc<Worker>, Receiver<()>)> {
    let exe = std::env::current_exe()?;
    let token = if super::is_admin() { Some(shell_token()?) } else { None };
    let door = token.clone().map(|t| Arc::new(move |f: &mut dyn FnMut()| t.act_or_warn(f)) as Door);
    connect(
        |name| match &token {
            Some(t) => t.run(&exe, &[ARG.as_ref(), name.as_ref()]),
            None => {
                let c = std::process::Command::new(&exe).args([ARG, name]).spawn()?;
                let pid = c.id();
                Ok(Proc { pid, handle: Some(own(c)) })
            }
        },
        door,
        Io { nudge: super::inject::jiggle, under },
    )
}

fn own(c: std::process::Child) -> Handle {
    use std::os::windows::io::IntoRawHandle;
    Handle(c.into_raw_handle() as HANDLE)
}

pub(super) fn check(ok: BOOL) -> Result<()> {
    if ok == 0 { Err(Error::last_os_error()) } else { Ok(()) }
}

/// 随机的管道名。
pub(super) fn pipe_name(kind: &str) -> Result<String> {
    let mut r = [0u8; 16];
    getrandom::fill(&mut r).map_err(|e| Error::other(e.to_string()))?;
    Ok(format!(r"\\.\pipe\JoyPass{kind}-{:032x}", u128::from_le_bytes(r)))
}

/// 只有指定的人能打开的管道，等一个进程连上来。
pub(super) struct Pipe(File);
impl Pipe {
    /// 当前用户能打开。
    fn new(name: &str) -> Result<Pipe> {
        let sid = task::sid().ok_or_else(Error::last_os_error)?;
        // 默认权限下，普通身份只能读。标签写明“中”，小进程才能写
        Pipe::with(name, &format!("D:P(A;;GRGW;;;{sid})S:(ML;;NWNR;;;ME)"), 1 << 20)
    }

    /// `sd` 说明谁能打开；`room` 是缓冲区的字节数。
    pub(super) fn with(name: &str, sd: &str, room: u32) -> Result<Pipe> {
        let (name, sd) = (wide(name), wide(sd));
        unsafe {
            let mut d: PSECURITY_DESCRIPTOR = null_mut();
            check(ConvertStringSecurityDescriptorToSecurityDescriptorW(sd.as_ptr(), SDDL_REVISION_1, &mut d, null_mut()))?;
            let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: d, bInheritHandle: 0 };
            // 先用不等待的方式，才能限时等对方连上。
            // 每条只用一个方向，但单向打开的不能再改等待方式
            let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS;
            let h = CreateNamedPipeW(name.as_ptr(), PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE, mode, 1, room, room, 0, &sa);
            let e = Error::last_os_error();
            LocalFree(d as _);
            if h == INVALID_HANDLE_VALUE {
                return Err(e);
            }
            Ok(Pipe(File::from_raw_handle(h as _)))
        }
    }

    /// 等进程 `pid` 连上来，换成别的进程就算失败。`dead` 给出原因时不再等。
    pub(super) fn accept(self, pid: Option<u32>, dead: &dyn Fn() -> Option<Error>, end: Instant) -> Result<File> {
        let h = self.0.as_raw_handle() as HANDLE;
        unsafe {
            loop {
                if ConnectNamedPipe(h, null_mut()) != 0 {
                    // 不等待的管道第一次调用会返回成功，但还没有人连上
                } else {
                    match GetLastError() {
                        ERROR_PIPE_CONNECTED => break,
                        ERROR_PIPE_LISTENING => {}
                        e => return Err(Error::from_raw_os_error(e as i32)),
                    }
                }
                if let Some(e) = dead() {
                    return Err(e);
                }
                if Instant::now() > end {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                sleep(Duration::from_millis(10));
            }
            let mut who = 0;
            check(GetNamedPipeClientProcessId(h, &mut who))?;
            if pid.is_some_and(|p| p != who) {
                return Err(Error::other("连上来的不是刚启动的小进程")); // 只进日志
            }
            check(SetNamedPipeHandleState(h, &(PIPE_READMODE_BYTE | PIPE_WAIT), null(), null()))?;
        }
        Ok(self.0)
    }
}

fn connect(run: impl FnOnce(&str) -> Result<Proc>, door: Option<Door>, io: Io) -> Result<(Arc<Worker>, Receiver<()>)> {
    let name = pipe_name("")?;
    let (up, down) = (Pipe::new(&format!("{name}-up"))?, Pipe::new(&format!("{name}-down"))?);
    let proc = run(&name)?;
    let end = Instant::now() + CONNECT_WAIT;
    let dead = || proc.exited().then(|| Error::other("小进程一启动就退出了")); // 只进日志
    let both = up.accept(Some(proc.pid), &dead, end).and_then(|u| Ok((u, down.accept(Some(proc.pid), &dead, end)?)));
    let (up, down) = both.inspect_err(|_| proc.kill())?;
    let w = Arc::new(Worker { 
        q: writer(down, MAX_DOWN),
        st: Mutex::default(),
        next: AtomicU32::new(1),
        due: Arc::default(),
        misses: AtomicU32::new(0),
        logs: AtomicUsize::new(0),
        nudged: Mutex::new(None),
        proc,
        door,
        io,
    });
    let (tx, gone) = channel();
    let weak = Arc::downgrade(&w);
    spawn(move || {
        let mut f = BufReader::new(up);
        // 只在等它交内容时收大的
        let now = || if weak.upgrade().is_some_and(|w| !w.lock().probes.is_empty()) { MAX_UP } else { SMALL_UP };
        while let Ok(m) = read::<Up>(&mut f, MAX_UP, now) {
            let Some(w) = weak.upgrade() else { break };
            if w.due.load(SeqCst) > MAX_DUE {
                break;
            }
            if let Some(m) = m {
                w.handle(m);
            }
        }
        if let Some(w) = weak.upgrade() {
            w.die();
        }
        let _ = tx.send(());
    });
    Ok((w, gone))
}

/// 用户的普通身份。
#[derive(Clone)]
struct Token(Arc<Handle>);

/// 从资源管理器取得普通身份。
fn shell_token() -> Result<Token> {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(GetShellWindow(), &mut pid);
        if pid == 0 {
            return Err(Error::other("资源管理器没有运行")); // 只进日志
        }
        let (mut mine, mut its) = (0, 0);
        check(ProcessIdToSessionId(GetCurrentProcessId(), &mut mine))?;
        check(ProcessIdToSessionId(pid, &mut its))?;
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if p.is_null() {
            return Err(Error::last_os_error());
        }
        let p = Handle(p);
        let mut t = null_mut();
        check(OpenProcessToken(p.0, TOKEN_QUERY | TOKEN_DUPLICATE, &mut t))?;
        let t = Handle(t);
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut n = 0;
        check(GetTokenInformation(t.0, TokenElevation, &mut e as *mut _ as _, size_of::<TOKEN_ELEVATION>() as u32, &mut n))?;
        // 绝不能用管理员身份，或别人的身份启动小进程
        if e.TokenIsElevated != 0 || mine != its || task::sid().is_none_or(|s| task::sid_of(t.0) != Some(s)) {
            return Err(Error::other("资源管理器不是当前用户的普通身份")); // 只进日志
        }
        let mut d = null_mut();
        check(DuplicateTokenEx(t.0, RUN, null(), SecurityImpersonation, TokenPrimary, &mut d))?;
        Ok(Token(Arc::new(Handle(d))))
    }
}

/// 主进程有管理员权限时，在普通程序也能改的地方读写文件要用的身份。
/// None = 直接做就行：没有管理员权限，或者没有开 UAC，用户的程序权限都一样。
pub fn user_door() -> Option<Door> {
    if !super::is_admin() || super::no_split() {
        return None;
    }
    // 开机时资源管理器可能还没起来，所以用到时才取；取到后一直用
    let slot: Mutex<(Option<Token>, String)> = Mutex::default();
    Some(Arc::new(move |f| {
        let t = {
            let mut s = slot.lock().unwrap_or_else(|e| e.into_inner());
            if s.0.is_none() {
                match shell_token() {
                    Ok(t) => s.0 = Some(t),
                    Err(e) => {
                        let e = e.to_string();
                        if e != s.1 {
                            log::warn!("取不到普通身份，暂时不写临时目录，文件在粘贴或放下时才传：{e}");
                            s.1 = e;
                        }
                    }
                }
            }
            s.0.clone()
        };
        t.is_some_and(|t| t.act_or_warn(f))
    }))
}

/// 读写设置和日志文件夹要用的身份：本进程这个用户的普通身份。None 的意思和 `user_door` 一样。
///
/// 不只向资源管理器借：开机时它可能还没起来，设置和日志却马上要用。
/// 日志也走这里，所以里面不能写日志。取不到时什么也不做，绝不改用管理员身份。
pub fn own_door() -> &'static Option<Door> {
    static DOOR: OnceLock<Option<Door>> = OnceLock::new();
    DOOR.get_or_init(|| {
        if !super::is_split_admin() {
            return None;
        }
        let slot: Mutex<Option<Token>> = Mutex::default();
        Some(Arc::new(move |f| {
            let t = {
                let mut s = slot.lock().unwrap_or_else(|e| e.into_inner());
                if s.is_none() {
                    *s = normal_token().ok();
                }
                s.clone()
            };
            // 一个普通程序都没有，才用自己降权的；不记住，下次再找
            t.or_else(|| plain_token().ok()).is_some_and(|t| t.act(f).is_ok())
        }))
    })
}

/// 从同一用户正在运行的普通程序取得普通身份。用另一个管理员账户提升时，通常一个也没有。
///
/// 比 `plain_token` 好：那个仍属于提权的登录，别的程序若用管道拿到它，或让它去连本机的网络共享，
/// 可能换回管理员权限。从普通程序取的，它们本来就有。
fn normal_token() -> Result<Token> {
    unsafe {
        let mut t = null_mut();
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t))?;
        let mut t = Handle(t);
        if super::is_split_admin() {
            // 和提权的登录成对的那个普通登录
            let mut l = TOKEN_LINKED_TOKEN { LinkedToken: null_mut() };
            check(GetTokenInformation(t.0, TokenLinkedToken, &mut l as *mut _ as _, size_of_val(&l) as u32, &mut 0))?;
            t = Handle(l.LinkedToken);
        }
        let login = login_of(&t)?;
        let mut mine = 0;
        check(ProcessIdToSessionId(GetCurrentProcessId(), &mut mine))?;
        let (mut list, mut n) = (null_mut(), 0);
        check(WTSEnumerateProcessesW(null_mut(), 0, 1, &mut list, &mut n))?;
        let pids: Vec<u32> = std::slice::from_raw_parts(list, n as usize).iter().filter(|p| p.SessionId == mine).map(|p| p.ProcessId).collect();
        WTSFreeMemory(list as _);
        pids.into_iter().find_map(|pid| normal_of(pid, login).ok()).ok_or_else(|| ErrorKind::NotFound.into())
    }
}

/// 令牌属于哪次登录。
fn login_of(t: &Handle) -> Result<(u32, i32)> {
    unsafe {
        let mut s: TOKEN_STATISTICS = std::mem::zeroed();
        check(GetTokenInformation(t.0, TokenStatistics, &mut s as *mut _ as _, size_of_val(&s) as u32, &mut 0))?;
        Ok((s.AuthenticationId.LowPart, s.AuthenticationId.HighPart))
    }
}

/// 进程 `pid` 的身份，要正好是 `login` 这次登录的普通身份。
fn normal_of(pid: u32, login: (u32, i32)) -> Result<Token> {
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if p.is_null() {
            return Err(Error::last_os_error());
        }
        let p = Handle(p);
        let mut t = null_mut();
        check(OpenProcessToken(p.0, TOKEN_QUERY | TOKEN_DUPLICATE, &mut t))?;
        let t = Handle(t);
        // 沙盒里的程序权限更少，写不了设置
        let mut boxed = 0u32;
        check(GetTokenInformation(t.0, TokenIsAppContainer, &mut boxed as *mut _ as _, 4, &mut 0))?;
        if login_of(&t)? != login || level_of(&t)? != MEDIUM || boxed != 0 || IsTokenRestricted(t.0) != 0 {
            return Err(ErrorKind::NotFound.into());
        }
        let mut d = null_mut();
        check(DuplicateTokenEx(t.0, RUN, null(), SecurityImpersonation, TokenPrimary, &mut d))?;
        Ok(Token(Arc::new(Handle(d))))
    }
}

fn level_of(t: &Handle) -> Result<u32> {
    unsafe {
        let mut b = [0u64; 32]; // 要按 8 字节对齐
        check(GetTokenInformation(t.0, TokenIntegrityLevel, b.as_mut_ptr() as _, size_of_val(&b) as u32, &mut 0))?;
        Ok(*GetSidSubAuthority((*(b.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid, 0))
    }
}

/// 本进程的身份去掉管理员权限。它仍属于提权的登录，只在没有普通程序在运行时用。
fn plain_token() -> Result<Token> {
    unsafe {
        let mut t = null_mut();
        check(OpenProcessToken(GetCurrentProcess(), RUN, &mut t))?;
        let t = Handle(t);
        let mut d = null_mut();
        check(CreateRestrictedToken(t.0, LUA_TOKEN, 0, null(), 0, null(), 0, null(), &mut d))?;
        let d = Handle(d);
        // 完整性级别不会自己降下来
        set_level(&d, MEDIUM)?;
        // 新文件归用户自己，不归管理员组
        let mut b = [0u64; 32]; // TOKEN_USER 要按 8 字节对齐
        let mut n = 0;
        check(GetTokenInformation(d.0, TokenUser, b.as_mut_ptr() as _, size_of_val(&b) as u32, &mut n))?;
        let o = TOKEN_OWNER { Owner: (*(b.as_ptr() as *const TOKEN_USER)).User.Sid };
        check(SetTokenInformation(d.0, TokenOwner, &o as *const _ as _, size_of_val(&o) as u32))?;
        Ok(Token(Arc::new(d)))
    }
}

/// 中完整性：普通程序的级别。
const MEDIUM: u32 = 0x2000;

fn set_level(t: &Handle, level: u32) -> Result<()> {
    let mut sid = SID { Revision: 1, SubAuthorityCount: 1, IdentifierAuthority: SID_IDENTIFIER_AUTHORITY { Value: [0, 0, 0, 0, 0, 16] }, SubAuthority: [level] };
    let l = TOKEN_MANDATORY_LABEL { Label: SID_AND_ATTRIBUTES { Sid: &mut sid as *mut _ as _, Attributes: 0x20 } };
    unsafe { check(SetTokenInformation(t.0, TokenIntegrityLevel, &l as *const _ as _, size_of_val(&l) as u32)) }
}

/// 用普通身份启动别的程序，绝不带管理员权限。只在 `is_split_admin` 时用。
pub(super) fn run_normal(exe: &std::path::Path, args: &[&OsStr]) -> Result<()> {
    let p = normal_token().or_else(|_| plain_token())?.run(exe, args)?;
    // 让它的窗口能到最前面
    unsafe { AllowSetForegroundWindow(p.pid) };
    Ok(())
}

/// 每一项都加引号，以 0 结尾。
fn command_line(exe: &OsStr, args: &[&OsStr]) -> Vec<u16> {
    let mut line = vec![];
    for a in std::iter::once(&exe).chain(args) {
        line.push(b'"' as u16);
        line.extend(a.encode_wide());
        line.extend([b'"' as u16, b' ' as u16]);
    }
    line.pop();
    line.push(0);
    line
}

/// 启动程序要用到的权限。
const RUN: u32 = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;

impl Token {
    /// 用这个身份启动程序。
    fn run(&self, exe: &std::path::Path, args: &[&OsStr]) -> Result<Proc> {
        let path: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut line = command_line(exe.as_os_str(), args);
        let mut desk = wide(r"winsta0\default");
        let dir = wide(&super::system_dir().to_string_lossy());
        unsafe {
            // 不要让光标转圈
            let si = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, dwFlags: STARTF_FORCEOFFFEEDBACK, lpDesktop: desk.as_mut_ptr(), ..std::mem::zeroed() };
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let mut go = |flags, env: *const u16| check(CreateProcessWithTokenW(self.0 .0, 0, path.as_ptr(), line.as_mut_ptr(), flags, env as _, dir.as_ptr(), &si, &mut pi));
            match go(0, null()) {
                // 用户在文件属性里勾了“以管理员身份运行此程序”：忽略这一项
                Err(e) if e.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED as i32) => {
                    let mut vars: Vec<_> = std::env::vars_os().filter(|(k, _)| !k.eq_ignore_ascii_case("__COMPAT_LAYER")).collect();
                    vars.push(("__COMPAT_LAYER".into(), "RunAsInvoker".into()));
                    vars.sort_by_key(|(k, _)| k.to_ascii_uppercase());
                    let mut env: Vec<u16> = vec![];
                    for (k, v) in vars {
                        env.extend(k.encode_wide().chain(Some(b'=' as u16)).chain(v.encode_wide()).chain(Some(0)));
                    }
                    env.push(0);
                    go(CREATE_UNICODE_ENVIRONMENT, env.as_ptr())?;
                }
                r => r?,
            }
            CloseHandle(pi.hThread);
            Ok(Proc { pid: pi.dwProcessId, handle: Some(Handle(pi.hProcess)) })
        }
    }

    fn act_or_warn(&self, f: &mut dyn FnMut()) -> bool {
        self.act(f).inspect_err(|e| log::warn!("换不成普通身份：{e}")).is_ok()
    }

    /// 让当前线程暂时用这个身份做一件事。写日志也会用到它，所以这里不能写日志。
    fn act(&self, f: &mut dyn FnMut()) -> Result<()> {
        /// 原来的身份。None = 进程自己的
        struct Back(Option<Handle>);
        impl Drop for Back {
            fn drop(&mut self) {
                let ok = match &self.0 {
                    None => unsafe { RevertToSelf() },
                    Some(t) => unsafe { SetThreadToken(null(), t.0) },
                };
                // 换不回来时，这个线程以后做的事身份都不对，不能继续
                if ok == 0 {
                    std::process::abort();
                }
            }
        }
        // 可能已经换过身份，例如换了以后又写日志。做完要回到那个身份，不能回到管理员
        let mut t = null_mut();
        let old = match check(unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY | TOKEN_IMPERSONATE, 1, &mut t) }) {
            Ok(()) => Some(Handle(t)),
            Err(e) if e.raw_os_error() == Some(ERROR_NO_TOKEN as i32) => None,
            Err(e) => return Err(e),
        };
        check(unsafe { ImpersonateLoggedOnUser(self.0 .0) })?;
        let _back = Back(old);
        f();
        Ok(())
    }
}

// ---------- 小进程一侧 ----------

/// 真正做拖放的函数。测试里换掉。
#[derive(Clone, Copy)]
struct Jobs {
    catch: fn(PathBuf, &dyn Mouse) -> Option<Raw>,
    carry: fn(Arc<Content>, Option<Vec<PathBuf>>, Arc<dyn Ride>) -> Result<()>,
}

/// 在 main 最前面调用。这次是作为小进程启动的就一直运行到主进程退出，返回 true。
pub fn run_if_asked() -> bool {
    let mut a = std::env::args().skip(1);
    if a.next().as_deref() != Some(ARG) {
        return false;
    }
    let Some(name) = a.next() else { return true };
    if log::set_logger(&LOG).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    super::init_dpi();
    super::stay_ready();
    // 连不上时主进程会记日志
    let _ = serve(&name, Jobs { catch: |tmp, mouse| ole::catch(tmp, None, mouse), carry: ole::carry });
    true
}

enum Ans {
    Yes(bool),
    Data(std::result::Result<Vec<u8>, String>),
}

#[derive(Default)]
struct Flags {
    cancel: AtomicBool,
    commit: AtomicBool,
}

struct Far {
    q: Sender<(Up, ())>,
    next: AtomicU32,
    /// None = 主进程已断开
    waits: Mutex<Option<HashMap<u32, Sender<Ans>>>>,
    rides: Mutex<HashMap<u32, Arc<Flags>>>,
}

impl Far {
    fn send(&self, m: Up) {
        let _ = self.q.send((m, ()));
    }
    fn ask(&self, f: impl FnOnce(u32) -> Up) -> Option<Ans> {
        let req = self.next.fetch_add(1, SeqCst);
        let (tx, rx) = channel();
        self.waits.lock().unwrap().as_mut()?.insert(req, tx);
        self.send(f(req));
        rx.recv().ok()
    }
    fn yes(&self, f: impl FnOnce(u32) -> Up) -> bool {
        matches!(self.ask(f), Some(Ans::Yes(true)))
    }
    fn answer(&self, req: u32, a: Ans) {
        if let Some(t) = self.waits.lock().unwrap().as_mut().and_then(|w| w.remove(&req)) {
            let _ = t.send(a);
        }
    }
}

struct FarMouse<'a> {
    f: &'a Far,
    no: u32,
}
impl Mouse for FarMouse<'_> {
    fn nudge(&self) {
        self.f.send(Up::Nudge { no: self.no });
    }
    fn left_up(&self) -> bool {
        self.f.yes(|req| Up::LeftUp { no: self.no, req })
    }
}

struct FarRide {
    f: Arc<Far>,
    no: u32,
    flags: Arc<Flags>,
    told: AtomicBool,
    finished: AtomicBool,
}
impl Ride for FarRide {
    fn nudge(&self) {
        self.f.send(Up::Nudge { no: self.no });
    }
    fn alive(&self) -> bool {
        !self.flags.cancel.load(SeqCst)
    }
    fn commit(&self) -> bool {
        self.flags.commit.load(SeqCst)
    }
    fn started(&self) {
        if !self.told.swap(true, SeqCst) {
            self.f.send(Up::Started { no: self.no });
        }
    }
    fn dropped(&self) {
        self.f.send(Up::Dropped { no: self.no });
    }
    fn press(&self) -> bool {
        self.f.yes(|req| Up::Press { no: self.no, req })
    }
    fn finish(&self) {
        if !self.finished.swap(true, SeqCst) {
            self.f.yes(|req| Up::Finish { no: self.no, req });
        }
    }
}

/// 小进程的日志交给主进程写。
struct Relay(OnceLock<Sender<(Up, ())>>);
static LOG: Relay = Relay(OnceLock::new());
impl log::Log for Relay {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if let Some(q) = self.0.get().filter(|_| self.enabled(r.metadata())) {
            let _ = q.send((Up::Log { warn: r.level() <= log::Level::Warn, text: tidy(&r.args().to_string()) }, ()));
        }
    }
    fn flush(&self) {}
}

/// 连上主进程，一直服务到它断开。
fn serve(name: &str, jobs: Jobs) -> Result<()> {
    let up = OpenOptions::new().write(true).open(format!("{name}-up"))?;
    let mut down = BufReader::new(OpenOptions::new().read(true).open(format!("{name}-down"))?);
    let f = Arc::new(Far { q: writer(up, MAX_UP), next: AtomicU32::new(1), waits: Mutex::new(Some(HashMap::new())), rides: Mutex::default() });
    let _ = LOG.0.set(f.q.clone());
    while let Ok(Some(m)) = read::<Down>(&mut down, MAX_DOWN, || MAX_DOWN) {
        match m {
            Down::Catch { no, tmp } => {
                let f = f.clone();
                spawn(move || {
                    let m = FarMouse { f: &f, no };
                    let raw = catch_unwind(AssertUnwindSafe(|| (jobs.catch)(from_wide(&tmp), &m))).unwrap_or(None);
                    f.send(Up::Caught { no, raw: raw.map(Flat::new) });
                });
            }
            Down::Carry { no, lang, meta, blobs, paths } => {
                lang::set(lang);
                let flags = Arc::new(Flags::default());
                f.rides.lock().unwrap().insert(no, flags.clone());
                let f = f.clone();
                spawn(move || {
                    let r = catch_unwind(AssertUnwindSafe(|| {
                        let g = f.clone();
                        let get = move |file, offset, len| match g.ask(|req| Up::Read { no, req, file, offset, len }) {
                            Some(Ans::Data(r)) => r.map_err(Error::other),
                            _ => Err(std::io::ErrorKind::BrokenPipe.into()),
                        };
                        let c = Arc::new(Content::from_parts(&meta, blobs, Box::new(get))?);
                        let paths = paths.map(|v| v.iter().map(|p| from_wide(p)).collect());
                        let ride = FarRide { f: f.clone(), no, flags, told: AtomicBool::new(false), finished: AtomicBool::new(false) };
                        (jobs.carry)(c, paths, Arc::new(ride))
                    }));
                    let err = match r {
                        Ok(Ok(())) => None,
                        Ok(Err(e)) => Some(tidy(&e.to_string())),
                        Err(_) => Some(tr("拖动被中断，请再拖一次").into()),
                    };
                    f.rides.lock().unwrap().remove(&no);
                    f.send(Up::Done { no, err });
                });
            }
            Down::Cancel { no } => {
                if let Some(r) = f.rides.lock().unwrap().get(&no) {
                    r.cancel.store(true, SeqCst);
                }
            }
            Down::Commit { no, on } => {
                if let Some(r) = f.rides.lock().unwrap().get(&no) {
                    r.commit.store(on, SeqCst);
                    f.send(Up::Committed { no });
                }
            }
            Down::Yes { req, ok } => f.answer(req, Ans::Yes(ok)),
            Down::Data { req, r } => f.answer(req, Ans::Data(r)),
        }
    }
    // 主进程不在了：放弃所有等待
    *f.waits.lock().unwrap() = None;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::clip::cf;
    use crate::win::drag::Session;

    /// 按下、松开的记录。测试共用一份，所以逐个运行。
    static LEFT: Mutex<Vec<bool>> = Mutex::new(Vec::new());
    static ONE: Mutex<()> = Mutex::new(());

    fn left(down: bool) -> bool {
        LEFT.lock().unwrap().push(down);
        true
    }
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    fn until(what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + ms(5000);
        while !f() {
            assert!(Instant::now() < end, "没有等到：{what}");
            sleep(ms(2));
        }
    }
    fn text(s: &str) -> Raw {
        Raw { blobs: vec![(Format::Std(cf::UNICODETEXT), s.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect())], files: vec![] }
    }
    const IO: Io = Io { nudge: || {}, under: |_| true };

    /// 真实的管道，小进程换成本进程里的一个线程。
    fn rig(jobs: Jobs, io: Io) -> (Arc<Worker>, Receiver<()>, MutexGuard<'static, ()>) {
        let g = ONE.lock().unwrap_or_else(|e| e.into_inner());
        LEFT.lock().unwrap().clear();
        let run = |name: &str| {
            let name = name.to_string();
            spawn(move || serve(&name, jobs));
            Ok(Proc { pid: std::process::id(), handle: None })
        };
        let (w, gone) = connect(run, None, io).unwrap();
        (w, gone, g)
    }

    fn no_catch(_: PathBuf, _: &dyn Mouse) -> Option<Raw> {
        None
    }
    fn no_carry(_: Arc<Content>, _: Option<Vec<PathBuf>>, _: Arc<dyn Ride>) -> Result<()> {
        Ok(())
    }

    /// 像 DoDragDrop 那样：按下，等到放下或撤销，再松开。
    fn wait_carry(_: Arc<Content>, _: Option<Vec<PathBuf>>, s: Arc<dyn Ride>) -> Result<()> {
        if !s.press() {
            return Err(Error::other("no press"));
        }
        s.started();
        let end = Instant::now() + ms(5000);
        while s.alive() && !s.commit() && Instant::now() < end {
            sleep(ms(1));
        }
        if s.alive() && s.commit() {
            s.dropped();
        }
        s.finish();
        Ok(())
    }

    #[test]
    fn caught_content_comes_back_whole() {
        let jobs = Jobs {
            catch: |tmp, m| {
                m.nudge();
                let mut r = text("你好 😀");
                r.files = vec![tmp.join("文件 a.txt")];
                Some(r)
            },
            carry: no_carry,
        };
        let (w, _gone, _g) = rig(jobs, IO);
        let r = w.catch(PathBuf::from(r"C:\临时")).unwrap();
        assert_eq!(r.files, [PathBuf::from(r"C:\临时\文件 a.txt")]);
        assert_eq!(r.blobs, text("你好 😀").blobs);
        assert!(w.lock().probes.is_empty());
    }

    #[test]
    fn a_silent_helper_is_not_waited_for() {
        let (w, _gone, _g) = rig(Jobs { catch: |_, _| { sleep(ms(3000)); None }, carry: no_carry }, IO);
        let t = Instant::now();
        assert!(w.catch(PathBuf::new()).is_none());
        assert!(t.elapsed() < ms(2500), "{:?}", t.elapsed());
    }

    #[test]
    fn drop_waits_for_the_helper() {
        let (w, _gone, _g) = rig(Jobs { catch: no_catch, carry: wait_carry }, IO);
        let s = Session::new(left);
        let near = Near::test(s.clone());
        let c = Arc::new(Content::local(text("x")).unwrap());
        let (w2, s2) = (w.clone(), s.clone());
        let t = spawn(move || w2.carry(c, None, near));
        until("开始", || s2.has_started());
        assert_eq!(*LEFT.lock().unwrap(), [true]);
        assert!(s.set_commit(true), "小进程要确认");
        t.join().unwrap().unwrap();
        assert!(s.was_dropped());
        assert_eq!(*LEFT.lock().unwrap(), [true, false], "恰好松一次");
        assert!(w.lock().rides.is_empty() && w.lock().acks.is_empty());
        assert!(!s.set_commit(true), "结束以后不再有确认");
    }

    #[test]
    fn cancel_reaches_the_helper() {
        let (w, _gone, _g) = rig(Jobs { catch: no_catch, carry: wait_carry }, IO);
        for early in [false, true] {
            LEFT.lock().unwrap().clear();
            let s = Session::new(left);
            if early {
                s.stop();
            }
            let near = Near::test(s.clone());
            let c = Arc::new(Content::local(text("x")).unwrap());
            let w2 = w.clone();
            let t = spawn(move || w2.carry(c, None, near));
            if !early {
                until("开始", || s.has_started());
                s.stop();
            }
            // 撤销不算出错
            t.join().unwrap().unwrap();
            until("松开", || LEFT.lock().unwrap().len() == if early { 0 } else { 2 });
            assert!(!s.was_dropped());
        }
    }

    #[test]
    fn big_files_are_read_through_the_main_process() {
        let dir = std::env::temp_dir().join(format!("mc-helper-{}", crate::clip::new_dir_name()));
        std::fs::create_dir_all(&dir).unwrap();
        let data: Vec<u8> = (0..(CHUNK as usize * 2 + 77)).map(|i| (i * 7 % 251) as u8).collect();
        std::fs::write(dir.join("a.bin"), &data).unwrap();
        let carry = |c: Arc<Content>, p: Option<Vec<PathBuf>>, _: Arc<dyn Ride>| {
            let n = c.meta.files[0].size;
            let mut v = Vec::new();
            while (v.len() as u64) < n {
                v.extend(c.read(Item::File(0), v.len() as u64, CHUNK)?);
            }
            // 没有这个文件，要报错而不是卡住
            let bad = c.read(Item::File(9), 0, 10).is_err();
            std::fs::write(p.unwrap()[0].join("out"), &v)?;
            if bad { Ok(()) } else { Err(Error::other("bad")) }
        };
        let (w, _gone, _g) = rig(Jobs { catch: no_catch, carry }, IO);
        // 顺便看换身份的门有没有用上
        let used = Arc::new(AtomicUsize::new(0));
        let u = used.clone();
        let door: Door = Arc::new(move |f| {
            u.fetch_add(1, SeqCst);
            f();
            true
        });
        let c = Content::local_as(Raw { blobs: vec![], files: vec![dir.join("a.bin")] }, Some(door)).unwrap();
        w.carry(Arc::new(c), Some(vec![dir.clone()]), Near::test(Session::new(left))).unwrap();
        assert!(std::fs::read(dir.join("out")).unwrap() == data);
        assert_eq!(used.load(SeqCst), 4, "列文件一次，读三段");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_closed_door_reads_nothing() {
        let me = std::env::current_exe().unwrap();
        let shut: Door = Arc::new(|_| false);
        assert!(Content::local_as(Raw { blobs: vec![], files: vec![me] }, Some(shut)).is_err());
    }

    /// 小进程被别的程序控制了也不能乱来。
    #[test]
    fn a_hostile_helper_gets_little() {
        // 光标下不是它的窗口：不按
        let (w, _gone, g) = rig(Jobs { catch: no_catch, carry: wait_carry }, Io { nudge: || {}, under: |_| false });
        let c = || Arc::new(Content::local(text("x")).unwrap());
        assert!(w.carry(c(), None, Near::test(Session::new(left))).is_err());
        assert!(LEFT.lock().unwrap().is_empty());
        drop((w, g));

        // 一次拖动只能按一次；没允许放下时，说放下了也不算
        let carry = |_: Arc<Content>, _: Option<Vec<PathBuf>>, s: Arc<dyn Ride>| {
            let twice = (s.press(), s.press());
            s.dropped();
            if twice == (true, false) { Ok(()) } else { Err(Error::other("pressed twice")) }
        };
        let (w, _gone, _g) = rig(Jobs { catch: no_catch, carry }, IO);
        let s = Session::new(left);
        w.carry(c(), None, Near::test(s.clone())).unwrap();
        assert!(!s.was_dropped());
        assert_eq!(*LEFT.lock().unwrap(), [true, false]);

        // 没有在拖动时，什么请求都不理
        for m in [Up::Press { no: 99, req: 1 }, Up::LeftUp { no: 99, req: 2 }, Up::Finish { no: 99, req: 3 }, Up::Read { no: 99, req: 4, file: 0, offset: 0, len: 1 }, Up::Done { no: 99, err: None }] {
            w.handle(m);
        }
        assert_eq!(LEFT.lock().unwrap().len(), 2);
        until("答复写完", || w.due.load(SeqCst) == 0);
    }

    #[test]
    fn no_press_after_the_end() {
        let _g = ONE.lock().unwrap_or_else(|e| e.into_inner());
        LEFT.lock().unwrap().clear();
        let n = Near::test(Session::new(left));
        n.finish();
        assert!(!n.press());
        assert!(LEFT.lock().unwrap().is_empty(), "没有人会来松开");
    }

    /// 小进程没有断开，但卡住了。
    #[test]
    fn a_stuck_helper_lets_go() {
        // 一直不来按左键：重启它
        let (w, _gone, g) = rig(Jobs { catch: no_catch, carry: |_, _, _| { sleep(ms(7000)); Ok(()) } }, IO);
        let c = || Arc::new(Content::local(text("x")).unwrap());
        let t = Instant::now();
        assert!(w.carry(c(), None, Near::test(Session::new(left))).is_err());
        assert!(t.elapsed() < ms(6500) && w.lock().dead);
        assert!(LEFT.lock().unwrap().is_empty());
        drop((w, g));

        // 撤销后不结束：不再等它，左键已经松开，但不影响别的拖动
        let (w, _gone, _g) = rig(Jobs { catch: no_catch, carry: |_, _, s| { s.press(); s.started(); sleep(ms(4000)); Ok(()) } }, IO);
        let s = Session::new(left);
        let near = Near::test(s.clone());
        let w2 = w.clone();
        let h = spawn(move || w2.carry(c(), None, near));
        until("开始", || s.has_started());
        let t = Instant::now();
        s.stop();
        h.join().unwrap().unwrap();
        assert!(t.elapsed() < ms(3500), "{:?}", t.elapsed());
        assert_eq!(*LEFT.lock().unwrap(), [true, false]);
        assert!(!w.lock().dead);
    }

    /// 整个小进程停住：没有确认，就结束它，而且不能当作已放下。
    #[test]
    fn no_ack_kills_the_helper() {
        let g = ONE.lock().unwrap_or_else(|e| e.into_inner());
        LEFT.lock().unwrap().clear();
        let run = |name: &str| {
            let name = name.to_string();
            // 只连上，不处理
            spawn(move || {
                let _up = OpenOptions::new().write(true).open(format!("{name}-up")).unwrap();
                let _down = OpenOptions::new().read(true).open(format!("{name}-down")).unwrap();
                sleep(ms(4000));
            });
            Ok(Proc { pid: std::process::id(), handle: None })
        };
        let (w, _gone) = connect(run, None, IO).unwrap();
        let s = Session::new(left);
        let near = Near::test(s.clone());
        let w2 = w.clone();
        let h = spawn(move || w2.carry(Arc::new(Content::local(text("x")).unwrap()), None, near));
        until("登记", || !w.lock().rides.is_empty());
        w.handle(Up::Press { no: 1, req: 1 });
        assert!(!s.set_commit(true));
        assert!(w.lock().dead && !s.was_dropped());
        assert!(h.join().unwrap().is_err());
        assert_eq!(*LEFT.lock().unwrap(), [true, false]);
        drop(g);
    }

    /// 以管理员身份打开的本机文件，小进程读不到。
    #[test]
    fn admin_files_are_not_handed_over() {
        let carry = |c: Arc<Content>, _: Option<Vec<PathBuf>>, _: Arc<dyn Ride>| if c.read(Item::File(0), 0, 10).is_err() { Ok(()) } else { Err(Error::other("read")) };
        let (w, _gone, _g) = rig(Jobs { catch: no_catch, carry }, IO);
        let c = Content::local(Raw { blobs: vec![], files: vec![std::env::current_exe().unwrap()] }).unwrap();
        w.carry(Arc::new(c), None, Near::test(Session::new(left))).unwrap();
    }

    #[test]
    fn flat_content_is_checked() {
        let mut r = text("ab");
        r.blobs.push((Format::Named("空".into()), vec![]));
        r.files = vec![r"C:\一".into(), r"D:\二 2".into()];
        let (blobs, files) = (r.blobs.clone(), r.files.clone());
        let got = Flat::new(r).open().unwrap();
        assert!(got.blobs == blobs && got.files == files);
        let mut f = Flat::new(text("ab"));
        f.body.pop();
        assert!(f.open().is_none(), "长度对不上");
        assert_eq!(tidy("a\r\nb"), "ab");
        assert_eq!(tidy(&"长".repeat(999)).chars().count(), 200);
    }

    #[test]
    fn helper_gone_ends_everything() {
        let (w, gone, _g) = rig(Jobs { catch: no_catch, carry: |_, _, s| { s.press(); s.started(); sleep(ms(1000)); Ok(()) } }, IO);
        let s = Session::new(left);
        let near = Near::test(s.clone());
        let w2 = w.clone();
        let t = spawn(move || w2.carry(Arc::new(Content::local(text("x")).unwrap()), None, near));
        until("开始", || s.has_started());
        w.die();
        assert!(t.join().unwrap().is_err());
        assert_eq!(*LEFT.lock().unwrap(), [true, false], "左键不能一直按着");
        assert!(!s.set_commit(true));
        assert!(w.catch(PathBuf::new()).is_none());
        assert!(w.carry(Arc::new(Content::local(text("x")).unwrap()), None, Near::test(Session::new(left))).is_err());
        // 主进程放掉以后，小进程也要结束
        drop(w);
        gone.recv_timeout(ms(5000)).unwrap();
    }

    #[test]
    fn strangers_cannot_connect() {
        let run = |name: &str| {
            let name = name.to_string();
            spawn(move || serve(&name, Jobs { catch: no_catch, carry: no_carry }));
            // 启动的是别的进程，连上来的却是这个
            Ok(Proc { pid: std::process::id() + 1, handle: None })
        };
        let e = connect(run, None, IO).err().unwrap().to_string();
        assert!(e.contains("连上来的不是"), "{e}");
    }

    #[test]
    fn broken_frames_are_refused() {
        let r = |b: &[u8]| read::<Down>(&mut &b[..], MAX_DOWN, || MAX_DOWN);
        assert!(r(&u32::MAX.to_le_bytes()).is_err());
        assert!(r(&[9, 0, 0, 0, 1]).is_err());
        assert!(r(&[1, 0, 0, 0, 200]).is_err());
        // 现在不该来的大帧：丢掉，后面的照常收
        let mut b: &[u8] = &[3, 0, 0, 0, 9, 9, 9, 1, 0, 0, 0, 200];
        assert!(matches!(read::<Down>(&mut b, 10, || 2), Ok(None)));
        assert_eq!(b.len(), 5);
    }

    // ---- 收到的文件用普通身份写 ----

    /// 比本进程低一级的身份。低完整性写不了中完整性的目录，正如普通程序写不了管理员的目录，由系统把关。
    pub(crate) fn low() -> Door {
        unsafe {
            let (mut t, mut d) = (null_mut(), null_mut());
            check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE, &mut t)).unwrap();
            let t = Handle(t);
            let want = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT;
            check(DuplicateTokenEx(t.0, want, null(), SecurityImpersonation, TokenPrimary, &mut d)).unwrap();
            let d = Handle(d);
            set_level(&d, 0x1000).unwrap();
            let t = Token(Arc::new(d));
            Arc::new(move |f| t.act_or_warn(f))
        }
    }

    fn cmd(exe: &str, args: &[&std::ffi::OsStr]) {
        let o = std::process::Command::new(crate::win::system_dir().join(exe)).args(args).output().unwrap();
        assert!(o.status.success(), "{exe}: {}", String::from_utf8_lossy(&o.stdout));
    }

    /// `safe` 只有主进程能写，`open` 谁都能写，`src` 是要传的内容。
    pub(crate) struct Place(PathBuf);
    impl Place {
        pub(crate) fn new() -> Place {
            let p = Place(std::env::temp_dir().join(format!("mc-door-{}", crate::clip::new_dir_name())));
            for d in ["safe", "open", r"src\夹"] {
                std::fs::create_dir_all(p.0.join(d)).unwrap();
            }
            std::fs::write(p.0.join(r"src\夹\a.txt"), b"from afar").unwrap();
            cmd("icacls.exe", &[p.0.join("open").as_os_str(), "/setintegritylevel".as_ref(), "(OI)(CI)low".as_ref()]);
            p
        }
        pub(crate) fn at(&self, s: &str) -> PathBuf {
            self.0.join(s)
        }
        fn content(&self) -> Content {
            Content::local(Raw { blobs: vec![], files: vec![self.at(r"src\夹")] }).unwrap()
        }
        fn hub(&self, dir: PathBuf, door: Option<Door>) -> Arc<crate::clip::Hub> {
            crate::clip::Hub::new_as(true, dir, door, || {})
        }
        /// `safe` 里的全部名字。
        pub(crate) fn safe(&self) -> Vec<String> {
            std::fs::read_dir(self.at("safe")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
        }
    }
    impl Drop for Place {
        fn drop(&mut self) {
            // 不跟随目录联接
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    pub(crate) fn junction(from: &std::path::Path, to: &std::path::Path) {
        cmd("cmd.exe", &["/c".as_ref(), "mklink".as_ref(), "/J".as_ref(), from.as_os_str(), to.as_os_str()]);
    }

    #[test]
    fn a_junction_cannot_redirect_the_contents() {
        for door in [None, Some(low())] {
            let p = Place::new();
            std::fs::write(p.at(r"safe\a.txt"), b"precious!").unwrap();
            let guarded = door.is_some();
            let (hub, c) = (p.hub(p.at(r"open\recv"), door), p.content());
            let (root, _) = hub.prepare(&c).unwrap();
            std::fs::remove_dir_all(root.join("夹")).unwrap();
            junction(&root.join("夹"), &p.at("safe"));
            let r = hub.fill(&c, &root, &|| true);
            let now = std::fs::read(p.at(r"safe\a.txt")).unwrap();
            if guarded {
                assert_eq!(now, b"precious!", "借主进程改写了受保护的文件");
                assert!(r.is_err());
            } else {
                assert_eq!(now, b"from afar", "没有门时确实会被改写，说明这个测试有效");
            }
        }
    }

    #[test]
    fn a_junction_cannot_redirect_new_folders() {
        for door in [None, Some(low())] {
            let p = Place::new();
            let guarded = door.is_some();
            let hub = p.hub(p.at(r"open\recv"), door);
            junction(&p.at(r"open\recv"), &p.at("safe"));
            let r = hub.prepare(&p.content());
            assert_eq!((r.is_err(), p.safe().is_empty()), (guarded, guarded), "{:?}", p.safe());
        }
    }

    #[test]
    fn a_junction_cannot_redirect_cleaning() {
        for door in [None, Some(low())] {
            let p = Place::new();
            let guarded = door.is_some();
            // 清理时会直接删掉的名字
            std::fs::create_dir_all(p.at(r"safe\0123456789abcdef.del\x")).unwrap();
            junction(&p.at(r"open\recv"), &p.at("safe"));
            let hub = p.hub(p.at(r"open\recv"), door);
            assert_eq!(!p.safe().is_empty(), guarded, "启动时的清理");
            // 每次接收前也清理
            std::fs::create_dir_all(p.at(r"safe\0123456789abcdef.del\x")).unwrap();
            let _ = hub.prepare(&p.content());
            assert_eq!(p.safe().iter().any(|n| n.ends_with(".del")), guarded, "接收前的清理");
        }
    }

    /// 压缩包、附件里的文件要先取到同一个目录。
    #[test]
    fn a_junction_cannot_redirect_extracted_files() {
        for door in [None, Some(low())] {
            let p = Place::new();
            let guarded = door.is_some();
            junction(&p.at(r"open\recv"), &p.at("safe"));
            let o = crate::win::data::object(Arc::new(p.content()), None, Arc::default());
            let r = crate::win::data::read(&o, &p.at(r"open\recv"), &door);
            assert_eq!((r.is_err(), p.safe().is_empty()), (guarded, guarded), "{:?}", p.safe());
        }
    }

    /// 只有一个文件，不先建文件夹：写文件本身也要换身份。
    #[test]
    fn a_junction_cannot_redirect_an_extracted_file() {
        for door in [None, Some(low())] {
            let p = Place::new();
            let guarded = door.is_some();
            let c = Content::local(Raw { blobs: vec![], files: vec![p.at(r"src\夹\a.txt")] }).unwrap();
            let o = crate::win::data::object(Arc::new(c), None, Arc::default());
            assert_eq!(crate::win::data::read(&o, &p.at("safe"), &door).is_err(), guarded);
            assert_eq!(p.safe().is_empty(), guarded, "{:?}", p.safe());
        }
    }

    /// 取出的附件要等对方来要时才读，中间可能被换成指向别处的联接。
    #[test]
    fn extracted_files_are_read_back_through_the_door() {
        let p = Place::new();
        let used = Arc::new(AtomicUsize::new(0));
        let u = used.clone();
        let door: Door = Arc::new(move |f| {
            u.fetch_add(1, SeqCst);
            f();
            true
        });
        let hub = p.hub(p.at("open"), Some(door));
        std::fs::write(p.at(r"open\附件.txt"), b"zip").unwrap();
        let read = |f: PathBuf| {
            let id = hub.publish_drag(Raw { blobs: vec![], files: vec![f] }).unwrap();
            let c = hub.drag_content(id, ms(5000), &|| true).unwrap();
            let n = used.load(SeqCst);
            c.read(Item::File(0), 0, 3).unwrap();
            used.load(SeqCst) - n
        };
        assert_eq!(read(p.at(r"open\附件.txt")), 1);
        assert_eq!(read(p.at(r"src\夹\a.txt")), 0, "别处的文件和以前一样");
    }

    #[test]
    fn identity_comes_back_after_a_panic() {
        let p = Place::new();
        let door = low();
        let write = || std::fs::write(p.at(r"safe\x"), b"x").is_ok();
        let mut inside = true;
        let r = catch_unwind(AssertUnwindSafe(|| {
            door(&mut || {
                inside = write();
                std::panic::resume_unwind(Box::new(()))
            })
        }));
        assert!(r.is_err() && !inside && write());
    }

    /// 换了身份以后又写日志：日志用自己的身份打开文件，做完必须回到外面那个身份，不能回到管理员。
    #[test]
    fn a_door_inside_a_door_goes_back_to_the_outer_one() {
        let p = Place::new();
        let write = || std::fs::write(p.at(r"safe\x"), b"x").is_ok();
        let inner = plain_token().unwrap();
        let (mut before, mut inside, mut after) = (true, false, true);
        assert!(low()(&mut || {
            before = write();
            inner.act(&mut || inside = write()).unwrap();
            after = write();
        }));
        assert_eq!((before, inside, after, write()), (false, true, false, true));
    }

    /// 从正在运行的普通程序取的身份：不是管理员，能写用户自己的文件夹。
    #[test]
    fn a_running_program_lends_the_normal_identity() {
        let p = Place::new();
        let t = normal_token().unwrap();
        assert_eq!(level_of(&t.0).unwrap(), MEDIUM);
        let (mut admin, mut wrote) = (true, false);
        t.act(&mut || {
            admin = crate::win::is_admin();
            wrote = std::fs::write(p.at(r"open\x"), b"x").is_ok();
        })
        .unwrap();
        assert_eq!((admin, wrote), (false, true));
        // 别的登录的程序不借
        let me = unsafe { GetCurrentProcessId() };
        assert!(normal_of(me, (0x3e7, 0)).is_err());
    }

    #[test]
    fn paths_with_spaces_stay_one_argument() {
        let line = |a: &[&str]| {
            let v = command_line(r"C:\a b\n.exe".as_ref(), &a.iter().map(OsStr::new).collect::<Vec<_>>());
            String::from_utf16(&v).unwrap()
        };
        assert_eq!(line(&[r"C:\用 户\log.txt"]), "\"C:\\a b\\n.exe\" \"C:\\用 户\\log.txt\"\0");
        assert_eq!(line(&[ARG, "x"]), "\"C:\\a b\\n.exe\" \"--drag-helper\" \"x\"\0");
    }

    /// 去掉管理员权限后的身份。用管理员身份跑测试时，才能看出真的去掉了。
    #[test]
    fn the_plain_identity_is_not_an_admin() {
        let p = Place::new();
        let t = plain_token().unwrap();
        let info = |class, b: &mut [u64; 32]| unsafe {
            check(GetTokenInformation(t.0 .0, class, b.as_mut_ptr() as _, size_of_val(b) as u32, &mut 0)).unwrap();
        };
        let (mut owner, mut user) = ([0u64; 32], [0u64; 32]);
        assert_eq!(level_of(&t.0).unwrap(), MEDIUM);
        info(TokenOwner, &mut owner);
        info(TokenUser, &mut user);
        unsafe {
            assert!(EqualSid((*(owner.as_ptr() as *const TOKEN_OWNER)).Owner, (*(user.as_ptr() as *const TOKEN_USER)).User.Sid) != 0);
        }
        let (mut admin, mut wrote, mut system) = (true, false, true);
        let probe = crate::win::system_dir().join(format!("joypass-{}.tmp", crate::clip::new_dir_name()));
        t.act(&mut || {
            admin = crate::win::is_admin();
            wrote = std::fs::write(p.at(r"safe\x"), b"x").is_ok();
            system = std::fs::write(&probe, b"x").is_ok();
        })
        .unwrap();
        let _ = std::fs::remove_file(&probe);
        assert_eq!((admin, wrote, system), (false, true, false));
    }

    #[test]
    fn receiving_works_through_the_door() {
        let p = Place::new();
        let (hub, c) = (p.hub(p.at(r"open\recv"), Some(low())), p.content());
        assert!(hub.fits(&c));
        let (root, top) = hub.prepare(&c).unwrap();
        hub.fill(&c, &root, &|| true).unwrap();
        assert_eq!(std::fs::read(top[0].join("a.txt")).unwrap(), b"from afar");
        assert!(root.with_extension("seal").exists());
    }
}
