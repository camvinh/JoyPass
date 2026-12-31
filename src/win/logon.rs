//! 锁屏和 UAC 弹窗时的键鼠。那时的桌面只有系统账户能送输入，所以装一个很小的服务，
//! 由它在用户的会话里启动输入进程。设计和安全考虑见
//! `docs/superpowers/specs/2026-12-31-logon-service-design.md`。

use super::helper::{check, pipe_name, read, write, Handle, Pipe};
use super::{inject, task, wide};
use crate::lang::tr;
use crate::protocol::{Button, Key};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Error, ErrorKind, Result};
use std::os::windows::fs::OpenOptionsExt;
use std::ptr::{null, null_mut};
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering::SeqCst};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{sleep, spawn};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::{DELETE, SECURITY_IDENTIFICATION, WRITE_DAC};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::StationsAndDesktops::*;
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::*;

const SERVICE: &str = "--logon-service";
const INPUT: &str = "--logon-input";
/// 管道名的开头，后面是 32 位十六进制
const PIPE: &str = "Logon";
/// 主进程、服务和输入进程之间格式的编号。改 `Go`、`Say`、`Key` 或 `Button` 时要加一：
/// Program Files 里的程序可能被另一个用户换成别的版本，解错了会打出别的键
const FORMAT: u32 = 1;
const MAX_FRAME: u32 = 64;
/// 管道的缓冲区。要小，否则对方卡住时会积下成千上万个按键
const ROOM: u32 = 512;
/// 最多再排队这么多事件，满了说明对方卡住了
const QUEUE: usize = 4096;
/// 超过这么久的按下和移动不再送：不能过一会儿才打进密码框
const FRESH: u64 = 2000;
/// 高完整性：管理员程序的级别
const HIGH: u32 = 0x3000;
/// winnt.h 的 SYSTEM_MANDATORY_LABEL_ACE_TYPE，windows-sys 没有收录
const LABEL_ACE: u8 = 0x11;
const CONNECT_WAIT: Duration = Duration::from_secs(20);
/// 输入进程最多报告这么多次出错
const MAX_SAYS: usize = 20;

/// 主进程 → 输入进程。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum Go {
    Move { x: i32, y: i32 },
    Button { button: Button, down: bool },
    Wheel { horizontal: bool, delta: i32 },
    Key { key: Key, down: bool },
}

impl Go {
    fn is_up(&self) -> bool {
        matches!(self, Go::Key { down: false, .. } | Go::Button { down: false, .. })
    }
}

/// 带上发出的时间，两边在同一台电脑上，时钟一样。
#[derive(Serialize, Deserialize, Clone, Copy)]
struct Timed {
    at: u64,
    go: Go,
}

fn now() -> u64 {
    unsafe { GetTickCount64() }
}

/// 输入进程 → 主进程，只用来写日志。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
enum Say {
    Ready,
    /// 打不开或换不到当前桌面
    Desktop(u32),
    /// SendInput 失败
    Send(u32),
}

// ---------- 桌面 ----------

struct Desk(HDESK);
impl Drop for Desk {
    fn drop(&mut self) {
        unsafe { CloseDesktop(self.0) };
    }
}

fn input_desk(access: u32) -> Result<(Desk, String)> {
    unsafe {
        let h = OpenInputDesktop(0, 0, access);
        if h.is_null() {
            return Err(Error::last_os_error());
        }
        let d = Desk(h);
        let mut b = [0u16; 64];
        check(GetUserObjectInformationW(h as _, UOI_NAME, b.as_mut_ptr() as _, size_of_val(&b) as u32, null_mut()))?;
        let n = b.iter().position(|c| *c == 0).unwrap_or(b.len());
        Ok((d, String::from_utf16_lossy(&b[..n])))
    }
}

/// 前台是不是 UAC 弹窗。UAC 可以设成不变暗桌面，那时弹窗就在平时的桌面上，但只收系统级程序的输入。
fn consent_in_front() -> bool {
    thread_local!(static LAST: Cell<Option<(Instant, bool)>> = const { Cell::new(None) });
    // 鼠标移动时每秒问上千次，结果留一小会儿
    if let Some((_, v)) = LAST.get().filter(|(t, _)| t.elapsed() < Duration::from_millis(50)) {
        return v;
    }
    let v = super::foreground_path().is_some_and(|p| p.as_os_str().eq_ignore_ascii_case(super::system_dir().join("consent.exe")));
    LAST.set(Some((Instant::now(), v)));
    v
}

/// 主进程自己送不进去，要交给输入进程。
pub(super) fn away() -> bool {
    // 打不开也算：锁屏桌面不许管理员打开
    input_desk(DESKTOP_READOBJECTS).map_or(true, |(_, n)| !n.eq_ignore_ascii_case("Default")) || consent_in_front()
}

// ---------- 主进程一侧 ----------

/// 通往一个输入进程的路。
struct Link {
    /// 每次连接都不同，从 1 开始
    id: u32,
    q: SyncSender<Timed>,
    /// 作废以后，已经排队的也不再送
    dead: Arc<AtomicBool>,
    bye: Sender<()>,
}
impl Link {
    fn send(&self, go: Go) -> bool {
        let ok = match self.q.try_send(Timed { at: now(), go }) {
            // 鼠标报得很密，对方只停一下也会满。少移动几次没关系，丢了按键才要重来
            Err(TrySendError::Full(Timed { go: Go::Move { .. }, .. })) => true,
            r => r.is_ok(),
        };
        if !ok {
            self.dead.store(true, SeqCst);
            let _ = self.bye.send(());
        }
        ok
    }
}

type Slot = Mutex<Option<Link>>;

/// 用户刚关掉开关：先断开，让输入进程自己松开按着的键，再停服务
static OFF: AtomicBool = AtomicBool::new(false);
/// 第几次开始被控。重新开始时旧的可能还没停完，只有最新的能启动服务
static TURN: AtomicU32 = AtomicU32::new(0);
/// 从启动服务一直占到它停下
static OWNER: Mutex<()> = Mutex::new(());

/// 放掉它，输入进程和服务就会结束。
pub struct Logon(Arc<Slot>);

impl Logon {
    /// 被控开始时调用。没有管理员权限时用不了；开关关着时只是等着。
    pub fn start() -> Option<Logon> {
        if !allowed() {
            return None;
        }
        let slot: Arc<Slot> = Arc::default();
        let weak = Arc::downgrade(&slot);
        let turn = TURN.fetch_add(1, SeqCst) + 1;
        spawn(move || {
            let mine = || weak.strong_count() > 0 && TURN.load(SeqCst) == turn;
            let (mut wait, mut last) = (1, String::new());
            while mine() {
                if OFF.load(SeqCst) || !installed() {
                    wait = 1;
                    sleep(Duration::from_secs(1));
                    continue;
                }
                // 旧的完全停下以后新的才启动，否则会停掉对方的服务
                let one = OWNER.lock().unwrap_or_else(|e| e.into_inner());
                let go_on = || mine() && !OFF.load(SeqCst);
                if !go_on() {
                    continue;
                }
                let mut most = 5; // 锁着屏时用户在等，不能隔太久
                match launch(&go_on) {
                    Ok((s, link, gone, _alone)) => {
                        let t = Instant::now();
                        match weak.upgrade() {
                            Some(s) => *s.lock().unwrap() = Some(link),
                            None => return,
                        }
                        let mut leave = None;
                        while gone.recv_timeout(Duration::from_millis(100)) == Err(RecvTimeoutError::Timeout) {
                            if !go_on() {
                                clear(&weak);
                                // 它卡住时不会自己断开，只等一会儿
                                if leave.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(1) {
                                    break;
                                }
                            }
                        }
                        clear(&weak);
                        let r = s.halt(Duration::from_secs(1)).err().or_else(|| s.stopped()).filter(|e| e.kind() != ErrorKind::ConnectionAborted);
                        log::info!("锁屏输入已断开{}", r.map_or(String::new(), |e| format!("：{e}")));
                        last.clear();
                        if t.elapsed() > Duration::from_secs(10) {
                            wait = 1;
                        } else {
                            most = 30; // 一连上就断，不要一直折腾
                        }
                    }
                    Err(e) => {
                        let e = e.to_string();
                        if e != last && go_on() {
                            log::warn!("锁屏输入没有启动，锁屏和 UAC 弹窗时不能控制这台电脑：{e}");
                            last = e;
                        }
                    }
                }
                drop(one);
                sleep(Duration::from_secs(wait));
                wait = (wait * 2).min(most);
            }
        });
        Some(Logon(slot))
    }

    /// 现在该走这条路时，给出是第几次连接。
    pub fn wanted(&self) -> Option<u32> {
        let id = self.0.lock().unwrap().as_ref()?.id;
        away().then_some(id)
    }

    pub fn send(&self, g: Go) {
        push(&self.0, g);
    }
}

fn clear(slot: &std::sync::Weak<Slot>) {
    if let Some(s) = slot.upgrade() {
        *s.lock().unwrap() = None;
    }
}

fn push(slot: &Slot, g: Go) {
    let mut s = slot.lock().unwrap();
    if s.as_ref().is_some_and(|l| !l.send(g)) {
        log::warn!("锁屏输入跟不上，重新连接");
        *s = None;
    }
}

/// 试用版不碰系统设置。
fn allowed() -> bool {
    super::is_admin() && std::env::var_os("JOYPASS_DIR").is_none()
}

/// 最后一项占住这个用户的服务：同一个用户可能在两个会话里都运行着 JoyPass，不能互相停掉。
fn launch(go_on: &dyn Fn() -> bool) -> Result<(Service, Link, Receiver<()>, Handle)> {
    let lock = [wide("Global\\"), name()?].map(|mut v| {
        v.pop();
        v
    });
    let lock: Vec<u16> = lock.concat().into_iter().chain([0]).collect();
    let h = unsafe { CreateMutexW(null(), 0, lock.as_ptr()) };
    let e = Error::last_os_error();
    if h.is_null() {
        return Err(e);
    }
    let alone = Handle(h);
    if e.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
        return Err(Error::other("这个用户的另一个 JoyPass 正在用")); // 只进日志
    }
    let s = Service::open(SERVICE_START | SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_CHANGE_CONFIG | WRITE_DAC)?;
    // 上一次的可能还没结束
    s.halt(Duration::from_secs(1))?;
    // 程序换过版本后，两边的格式要一样
    task::copy_me()?;
    s.configure()?;
    let mut session = 0;
    check(unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) })?;
    let (link, gone) = connect("D:P(A;;GRGW;;;SY)S:(ML;;NWNR;;;HI)", |name| s.start(&[name, &session.to_string(), &FORMAT.to_string()]), &|| s.stopped().or_else(|| (!go_on()).then(|| ErrorKind::Interrupted.into()))).inspect_err(|_| {
        let _ = s.halt(Duration::ZERO);
    })?;
    Ok((s, link, gone, alone))
}

/// 建好管道，启动对方，等它连上。第二项在断开或作废时有回音。
fn connect(sd: &str, run: impl FnOnce(&str) -> Result<()>, dead: &dyn Fn() -> Option<Error>) -> Result<(Link, Receiver<()>)> {
    let name = pipe_name(PIPE)?;
    let (up, down) = (Pipe::with(&format!("{name}-up"), sd, ROOM)?, Pipe::with(&format!("{name}-down"), sd, ROOM)?);
    run(&name)?;
    let end = Instant::now() + CONNECT_WAIT;
    // 能打开管道的只有系统账户，不必再核对是哪个进程
    let (up, down) = (up.accept(None, dead, end)?, down.accept(None, dead, end)?);
    let (q, rx) = sync_channel::<Timed>(QUEUE);
    let (bye, gone) = channel();
    static ID: AtomicU32 = AtomicU32::new(1);
    let link = Link { id: ID.fetch_add(1, SeqCst), q, dead: Arc::default(), bye: bye.clone() };
    let stop = link.dead.clone();
    let mut down = down;
    spawn(move || while rx.recv().is_ok_and(|t| !stop.load(SeqCst) && write(&mut down, &t, MAX_FRAME).is_ok()) {});
    spawn(move || {
        let mut f = BufReader::new(up);
        let mut n = 0;
        while let Ok(Some(m)) = read::<Say>(&mut f, MAX_FRAME, || MAX_FRAME) {
            n += 1;
            if n > MAX_SAYS + 1 {
                break;
            }
            match m {
                Say::Ready => log::info!("锁屏输入已就绪"),
                Say::Desktop(e) => log::warn!("锁屏输入：换不到当前桌面：{}", Error::from_raw_os_error(e as i32)),
                Say::Send(e) => log::warn!("锁屏输入：送不进去：{}", Error::from_raw_os_error(e as i32)),
            }
        }
        let _ = bye.send(());
    });
    Ok((link, gone))
}

// ---------- 装和删 ----------

struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn sc(h: SC_HANDLE) -> Result<Sc> {
    if h.is_null() { Err(Error::last_os_error()) } else { Ok(Sc(h)) }
}

fn manager(access: u32) -> Result<Sc> {
    sc(unsafe { OpenSCManagerW(null(), null(), access) })
}

/// 每个用户一个服务。
fn name() -> Result<Vec<u16>> {
    Ok(wide(&format!("JoyPassLogon-{}", task::sid().ok_or(ErrorKind::NotFound)?)))
}

fn command() -> Result<Vec<u16>> {
    let exe = task::home().ok_or(ErrorKind::NotFound)?.join("joypass.exe");
    Ok(wide(&format!("\"{}\" {SERVICE}", exe.display())))
}

/// 只有管理员和系统能动它，本人只能查。能启动它就等于能让系统级的程序听自己的。
fn rights(sid: &str) -> String {
    format!("D:P(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWLOCRRC;;;{sid})")
}

struct Service(Sc);
impl Service {
    fn open(access: u32) -> Result<Service> {
        let m = manager(SC_MANAGER_CONNECT)?;
        sc(unsafe { OpenServiceW(m.0, name()?.as_ptr(), access) }).map(Service)
    }

    /// 写成规定的样子，不管现在是什么样。
    fn configure(&self) -> Result<()> {
        // 空的也要写明：不写就是保留原来的
        let (cmd, who, no) = (command()?, wide("LocalSystem"), [0u16; 2]);
        let sd = wide(&rights(&task::sid().ok_or(ErrorKind::NotFound)?));
        unsafe {
            check(ChangeServiceConfigW(self.0 .0, SERVICE_WIN32_OWN_PROCESS, SERVICE_DEMAND_START, SERVICE_ERROR_NORMAL, cmd.as_ptr(), no.as_ptr(), null_mut(), no.as_ptr(), who.as_ptr(), no.as_ptr(), null()))?;
            let mut d: PSECURITY_DESCRIPTOR = null_mut();
            check(ConvertStringSecurityDescriptorToSecurityDescriptorW(sd.as_ptr(), SDDL_REVISION_1, &mut d, null_mut()))?;
            let r = check(SetServiceObjectSecurity(self.0 .0, DACL_SECURITY_INFORMATION, d));
            LocalFree(d as _);
            r
        }
    }

    fn start(&self, args: &[&str]) -> Result<()> {
        // 第一个参数由系统填成服务名
        let args: Vec<Vec<u16>> = args.iter().map(|a| wide(a)).collect();
        let p: Vec<*const u16> = args.iter().map(|a| a.as_ptr()).collect();
        check(unsafe { StartServiceW(self.0 .0, p.len() as u32, p.as_ptr()) })
    }

    fn status(&self) -> Result<SERVICE_STATUS> {
        unsafe {
            let mut s: SERVICE_STATUS = std::mem::zeroed();
            check(QueryServiceStatus(self.0 .0, &mut s))?;
            Ok(s)
        }
    }

    /// 等它停下，过了 `grace` 还没停就叫它停。
    fn halt(&self, grace: Duration) -> Result<()> {
        let start = Instant::now();
        while self.stopped().is_none() {
            if start.elapsed() >= grace {
                // 正在启动时还不接受停止，所以要再试
                let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
                unsafe { ControlService(self.0 .0, SERVICE_CONTROL_STOP, &mut st) };
            }
            if start.elapsed() > grace + Duration::from_secs(5) {
                return Err(Error::other(tr("系统服务没有停下，请稍后再试")));
            }
            sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    /// 已经停了就说明原因。
    fn stopped(&self) -> Option<Error> {
        let s = self.status().ok().filter(|s| s.dwCurrentState == SERVICE_STOPPED)?;
        let e = if s.dwWin32ExitCode == ERROR_SERVICE_SPECIFIC_ERROR { s.dwServiceSpecificExitCode } else { s.dwWin32ExitCode };
        Some(if e == 0 { ErrorKind::ConnectionAborted.into() } else { Error::from_raw_os_error(e as i32) })
    }
}

/// 开关是不是打开的，也就是服务装没装。普通身份也能查。
pub fn installed() -> bool {
    std::env::var_os("JOYPASS_DIR").is_none()
        && match Service::open(SERVICE_QUERY_STATUS) {
            Ok(_) => true,
            Err(e) => e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32),
        }
}

/// 打开或关闭。要管理员权限。可能要好几秒，不要在界面线程上调用。
pub fn set(on: bool) -> Result<()> {
    if std::env::var_os("JOYPASS_DIR").is_some() {
        return Err(Error::other(tr("试用版不能改这个开关")));
    }
    if !allowed() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    OFF.store(!on, SeqCst);
    if !on {
        return remove().inspect_err(|_| OFF.store(!installed(), SeqCst));
    }
    // 刚关掉就打开：旧的还没删完
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match install() {
            Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_MARKED_FOR_DELETE as i32) && Instant::now() < end => sleep(Duration::from_millis(100)),
            r => return r,
        }
    }
}

fn install() -> Result<()> {
    task::copy_me()?;
    let m = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    // 显示的名字也不许重复，所以不另起，就用服务名
    let (name, cmd) = (name()?, command()?);
    let access = SERVICE_CHANGE_CONFIG | WRITE_DAC | DELETE;
    let r = sc(unsafe {
        CreateServiceW(m.0, name.as_ptr(), null(), access, SERVICE_WIN32_OWN_PROCESS, SERVICE_DEMAND_START, SERVICE_ERROR_NORMAL, cmd.as_ptr(), null(), null_mut(), null(), null(), null())
    });
    match r {
        Ok(s) => {
            let s = Service(s);
            // 权限没设好的不能留着
            s.configure().inspect_err(|_| unsafe {
                DeleteService(s.0 .0);
            })
        }
        Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_EXISTS as i32) => Service::open(SERVICE_CHANGE_CONFIG | WRITE_DAC)?.configure(),
        Err(e) => Err(e),
    }
}

fn remove() -> Result<()> {
    let s = match Service::open(SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE) {
        Err(e) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => return Ok(()),
        s => s?,
    };
    // 先删，免得停下以后又被启动
    check(unsafe { DeleteService(s.0 .0) })?;
    // 留一点时间，让输入进程松开按着的键
    s.halt(Duration::from_secs(1))
}

// ---------- 服务 ----------

/// 在 main 最前面调用。这次是作为服务或输入进程启动的，就一直运行到结束，返回 true。
pub fn run_if_asked() -> bool {
    let a: Vec<String> = std::env::args().skip(1).take(4).collect();
    match a.first().map(|s| s.as_str()) {
        Some(SERVICE) => {
            let mut none = [0u16];
            let t = [
                SERVICE_TABLE_ENTRYW { lpServiceName: none.as_mut_ptr(), lpServiceProc: Some(service_main) },
                SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None },
            ];
            unsafe { StartServiceCtrlDispatcherW(t.as_ptr()) };
        }
        Some(INPUT) => {
            // 格式再核对一次：服务启动后，程序可能刚被换掉
            if a.get(3) != Some(&FORMAT.to_string()) {
                std::process::exit(ERROR_REVISION_MISMATCH as i32);
            }
            if let (Some(name), Some(Ok(boss))) = (a.get(1).filter(|n| is_pipe(n)), a.get(2).map(|p| p.parse())) {
                super::init_dpi();
                super::stay_ready();
                if let Err(e) = follow(boss).and_then(|_| serve(name, Hands::default(), HIGH)) {
                    std::process::exit(e.raw_os_error().unwrap_or(1));
                }
            }
        }
        _ => return false,
    }
    true
}

/// 是不是 `pipe_name` 给出的样子。它会放进命令行。
fn is_pipe(s: &str) -> bool {
    s.strip_prefix(r"\\.\pipe\JoyPass").and_then(|s| s.strip_prefix(PIPE)).and_then(|s| s.strip_prefix('-')).is_some_and(|h| h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// 服务的启动参数：管道名、会话编号、格式编号。
fn parse(a: &[String]) -> Option<(&str, u32)> {
    let [name, session, format] = a else { return None };
    if *format != FORMAT.to_string() {
        return None;
    }
    let session = session.parse().ok().filter(|s| *s != 0)?;
    is_pipe(name).then_some((name, session))
}

/// 收到停止命令时置位的事件
static STOP: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());

unsafe extern "system" fn control(code: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP => {
            SetEvent(STOP.load(SeqCst));
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(argc: u32, argv: *mut *mut u16) {
    // 一直用到进程结束，不关
    STOP.store(CreateEventW(null(), 1, 0, null()), SeqCst);
    let h = RegisterServiceCtrlHandlerExW(*argv, Some(control), null());
    if h.is_null() {
        return;
    }
    let tell = |state, code: u32| {
        let s = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP } else { 0 },
            dwWin32ExitCode: code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: 0,
        };
        SetServiceStatus(h, &s);
    };
    tell(SERVICE_RUNNING, 0);
    let args: Vec<String> = (1..argc as usize).map(|i| task::text(*argv.add(i))).collect();
    let r = match parse(&args) {
        Some((name, session)) => watch(name, session),
        // 多半是 Program Files 里的程序换成了别的版本
        None => Err(Error::from_raw_os_error(ERROR_REVISION_MISMATCH as i32)),
    };
    tell(SERVICE_STOPPED, r.err().map_or(0, |e| e.raw_os_error().unwrap_or(ERROR_GEN_FAILURE as i32) as u32));
}

/// 启动输入进程，等它结束或收到停止命令。
fn watch(name: &str, session: u32) -> Result<()> {
    unsafe {
        let token = input_token(session)?;
        let exe = std::env::current_exe()?;
        let mut line = wide(&format!("\"{}\" {INPUT} {name} {} {FORMAT}", exe.display(), GetCurrentProcessId()));
        let (exe, dir) = (wide(&exe.to_string_lossy()), wide(&super::system_dir().to_string_lossy()));
        let mut desk = wide(r"winsta0\Winlogon");
        let si = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, dwFlags: STARTF_FORCEOFFFEEDBACK, lpDesktop: desk.as_mut_ptr(), ..std::mem::zeroed() };
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        check(CreateProcessAsUserW(token.0, exe.as_ptr(), line.as_mut_ptr(), null(), null(), 0, CREATE_NO_WINDOW, null(), dir.as_ptr(), &si, &mut pi))?;
        CloseHandle(pi.hThread);
        let p = Handle(pi.hProcess);
        // 不用作业对象管它：作业和进程必须在同一个会话，服务在 0 号
        let both = [p.0, STOP.load(SeqCst)];
        if WaitForMultipleObjects(2, both.as_ptr(), 0, INFINITE) != WAIT_OBJECT_0 {
            TerminateProcess(p.0, 0);
            WaitForSingleObject(p.0, 2000);
            return Ok(());
        }
        let mut code = 0;
        GetExitCodeProcess(p.0, &mut code);
        if code == 0 { Ok(()) } else { Err(Error::from_raw_os_error(code as i32)) }
    }
}

/// 系统账户在会话 `session` 里的身份，去掉全部特权：送输入用不着它们。
fn input_token(session: u32) -> Result<Handle> {
    unsafe {
        let mut t = null_mut();
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID, &mut t))?;
        let t = Handle(t);
        let mut d = null_mut();
        check(CreateRestrictedToken(t.0, DISABLE_MAX_PRIVILEGE, 0, null(), 0, null(), 0, null(), &mut d))?;
        let d = Handle(d);
        check(SetTokenInformation(d.0, TokenSessionId, &session as *const _ as _, 4))?;
        Ok(d)
    }
}

// ---------- 输入进程 ----------

/// 服务 `pid` 结束时，本进程也结束。
fn follow(pid: u32) -> Result<()> {
    let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if h.is_null() {
        return Err(Error::last_os_error());
    }
    let h = Handle(h);
    spawn(move || {
        let h = h;
        unsafe { WaitForSingleObject(h.0, INFINITE) };
        std::process::exit(0);
    });
    Ok(())
}

/// 管道是不是级别至少为 `level` 的程序建的。主进程要是不在了，普通程序能用同一个名字建一个，
/// 等我们连上去听它指挥；但它标不出比自己高的级别。
fn made_by(f: &File, level: u32) -> Result<()> {
    unsafe {
        let mut b = [0u64; 64]; // 安全描述符要对齐
        let mut n = 0;
        check(GetKernelObjectSecurity(f.as_raw_handle() as _, LABEL_SECURITY_INFORMATION, b.as_mut_ptr() as _, size_of_val(&b) as u32, &mut n))?;
        let (mut has, mut acl, mut def) = (0, null_mut(), 0);
        check(GetSecurityDescriptorSacl(b.as_mut_ptr() as _, &mut has, &mut acl, &mut def))?;
        let mut ace = null_mut();
        let got = has != 0 && !acl.is_null() && GetAce(acl, 0, &mut ace) != 0 && {
            let a = &*(ace as *const SYSTEM_MANDATORY_LABEL_ACE);
            let sid = &a.SidStart as *const u32 as PSID;
            a.Header.AceType == LABEL_ACE && a.Header.AceFlags & INHERIT_ONLY_ACE as u8 == 0 && (*GetSidIdentifierAuthority(sid)).Value == [0, 0, 0, 0, 0, 16] && *GetSidSubAuthorityCount(sid) == 1 && *GetSidSubAuthority(sid, 0) >= level
        };
        if got { Ok(()) } else { Err(Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)) }
    }
}

/// 真正送输入的手。测试里换掉。
trait Put {
    fn put(&mut self, g: Go) -> std::result::Result<(), Say>;
}

/// 跟着当前桌面走。
#[derive(Default)]
struct Hands(Option<(Desk, String)>);
impl Put for Hands {
    fn put(&mut self, g: Go) -> std::result::Result<(), Say> {
        let bad = |e: Error| Say::Desktop(e.raw_os_error().unwrap_or(0) as u32);
        let new = input_desk(GENERIC_ALL).map_err(bad)?;
        if self.0.as_ref().is_none_or(|(_, n)| *n != new.1) {
            check(unsafe { SetThreadDesktop(new.0 .0) }).map_err(bad)?;
            self.0 = Some(new);
        }
        // 平时的桌面归主进程管，这里只管 UAC 弹窗。不是出错
        if self.0.as_ref().is_some_and(|(_, n)| n.eq_ignore_ascii_case("Default")) && !consent_in_front() {
            return Ok(());
        }
        if inject::put(g) { Ok(()) } else { Err(Say::Send(unsafe { GetLastError() })) }
    }
}

/// 按着的键和鼠标键，断开时要松开。
#[derive(Default)]
struct Held {
    keys: HashSet<Key>,
    buttons: HashSet<Button>,
}
impl Held {
    fn note(&mut self, g: Go) {
        match g {
            Go::Key { key, down: true } => drop(self.keys.insert(key)),
            Go::Key { key, down: false } => drop(self.keys.remove(&key)),
            Go::Button { button, down: true } => drop(self.buttons.insert(button)),
            Go::Button { button, down: false } => drop(self.buttons.remove(&button)),
            Go::Move { .. } | Go::Wheel { .. } => {}
        }
    }
    fn ups(self) -> impl Iterator<Item = Go> {
        let k = self.keys.into_iter().map(|key| Go::Key { key, down: false });
        k.chain(self.buttons.into_iter().map(|button| Go::Button { button, down: false }))
    }
}

/// 连上主进程，一直送到它断开。
fn serve(name: &str, mut hands: impl Put, level: u32) -> Result<()> {
    // 不让管道那头借用系统账户的身份
    let open = |end: &str| -> Result<File> { OpenOptions::new().read(end == "down").write(end == "up").security_qos_flags(SECURITY_IDENTIFICATION).open(format!("{name}-{end}")) };
    let (mut up, down) = (open("up")?, open("down")?);
    made_by(&up, level)?;
    made_by(&down, level)?;
    let mut down = BufReader::new(down);
    write(&mut up, &Say::Ready, MAX_FRAME)?;
    let (mut held, mut last, mut said) = (Held::default(), None, 0);
    // 丢过以后，追上了才再送：只送后半截密码更糟
    let mut late = false;
    while let Ok(Some(Timed { at, go: g })) = read::<Timed>(&mut down, MAX_FRAME, || MAX_FRAME) {
        late = now().saturating_sub(at) > if late { FRESH / 20 } else { FRESH };
        if late && !g.is_up() {
            continue;
        }
        held.note(g);
        let bad = hands.put(g).err();
        // 一样的错只报一次
        if bad.is_some() && bad != last && said < MAX_SAYS {
            said += 1;
            let _ = write(&mut up, &bad.unwrap(), MAX_FRAME);
        }
        last = bad;
    }
    for g in held.ups() {
        let _ = hands.put(g);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEDIUM: u32 = 0x2000;
    const K: Key = Key { vk: 65, scan: 30, ext: false };

    struct Fake(Arc<Mutex<Vec<Go>>>, Option<Say>);
    impl Put for Fake {
        fn put(&mut self, g: Go) -> std::result::Result<(), Say> {
            self.0.lock().unwrap().push(g);
            self.1.map_or(Ok(()), Err)
        }
    }

    fn mine() -> String {
        format!("D:P(A;;GRGW;;;{})S:(ML;;NWNR;;;ME)", task::sid().unwrap())
    }

    /// 真实的管道，输入进程换成一个线程。断开后仍按着的要松开。
    #[test]
    fn events_arrive_in_order_and_held_keys_are_let_go() {
        for bad in [None, Some(Say::Send(5))] {
            let seen: Arc<Mutex<Vec<Go>>> = Arc::default();
            let s = seen.clone();
            let run = |n: &str| {
                assert!(is_pipe(n), "{n}");
                let n = n.to_string();
                spawn(move || serve(&n, Fake(s, bad), MEDIUM).unwrap());
                Ok(())
            };
            let (link, gone) = connect(&mine(), run, &|| None).unwrap();
            let b = Button::Left;
            let sent = [
                Go::Move { x: -5, y: 70_000 },
                Go::Key { key: K, down: true },
                Go::Button { button: b, down: true },
                Go::Button { button: b, down: false },
                Go::Wheel { horizontal: true, delta: -120 },
            ];
            for g in sent {
                assert!(link.send(g));
            }
            // 太旧的按下不送，松开照样送
            let k = Key { vk: 66, ..K };
            for down in [true, false] {
                link.q.send(Timed { at: now().saturating_sub(FRESH + 1), go: Go::Key { key: k, down } }).unwrap();
            }
            drop(link);
            gone.recv_timeout(Duration::from_secs(5)).unwrap();
            let seen = seen.lock().unwrap();
            assert_eq!(seen[..5], sent);
            assert_eq!(seen[5..], [Go::Key { key: k, down: false }, Go::Key { key: K, down: false }]);
        }
    }

    #[test]
    fn a_dead_service_is_not_waited_for() {
        let t = Instant::now();
        let e = connect(&mine(), |_| Ok(()), &|| Some(Error::from_raw_os_error(5))).err().unwrap();
        assert_eq!(e.raw_os_error(), Some(5));
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    /// 对方卡住时，积压的按键不能过一会儿才打进密码框。
    #[test]
    fn a_stuck_link_is_dropped() {
        let (hold, held) = channel::<()>();
        let run = |n: &str| {
            let n = n.to_string();
            spawn(move || {
                let _up = OpenOptions::new().write(true).open(format!("{n}-up")).unwrap();
                let mut down = OpenOptions::new().read(true).open(format!("{n}-down")).unwrap();
                let _ = held.recv();
                // 恢复以后还能读到多少
                while let Ok(Some(_)) = read::<Timed>(&mut down, MAX_FRAME, || MAX_FRAME) {
                    COUNT.fetch_add(1, SeqCst);
                }
                DONE.store(true, SeqCst);
            });
            Ok(())
        };
        static COUNT: AtomicU32 = AtomicU32::new(0);
        static DONE: AtomicBool = AtomicBool::new(false);
        let (link, gone) = connect(&mine(), run, &|| None).unwrap();
        let slot = Mutex::new(Some(link));
        let mut sent = 0;
        while slot.lock().unwrap().is_some() {
            push(&slot, Go::Key { key: K, down: true });
            sent += 1;
            if sent == QUEUE / 2 {
                // 光是鼠标移动填满的，不算卡住
                for _ in 0..QUEUE {
                    push(&slot, Go::Move { x: 0, y: 0 });
                }
                assert!(slot.lock().unwrap().is_some());
            }
            assert!(sent < 2 * QUEUE, "一直没有发现对方卡住");
        }
        gone.recv_timeout(Duration::from_secs(1)).expect("要马上重连，不能等对方");
        push(&slot, Go::Key { key: K, down: true });
        drop(hold);
        let end = Instant::now() + Duration::from_secs(5);
        while !DONE.load(SeqCst) {
            assert!(Instant::now() < end);
            sleep(Duration::from_millis(5));
        }
        // 只有已经进了管道的那一点，而且太旧的还会被丢掉
        assert!(COUNT.load(SeqCst) < 100, "{}", COUNT.load(SeqCst));
    }

    /// 名字空出来以后，普通程序抢先建了同名的管道。
    #[test]
    fn a_pipe_made_by_a_normal_program_is_refused() {
        for sd in [mine(), format!("D:P(A;;GRGW;;;{})", task::sid().unwrap())] {
            let n = pipe_name(PIPE).unwrap();
            let _p = (Pipe::with(&format!("{n}-up"), &sd, ROOM).unwrap(), Pipe::with(&format!("{n}-down"), &sd, ROOM).unwrap());
            let e = serve(&n, Fake(Arc::default(), None), HIGH).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        }
    }

    /// 普通程序，哪怕是同一个用户的，也打不开真正用的那种管道。
    #[test]
    fn only_the_system_can_open_the_pipe() {
        if super::super::is_admin() {
            return; // 标签“高”要管理员才能设，反过来管理员自己也不该测出“打不开”以外的结果
        }
        let n = pipe_name(PIPE).unwrap();
        let _p = Pipe::with(&n, "D:P(A;;GRGW;;;SY)", ROOM).unwrap();
        for w in [true, false] {
            let e = OpenOptions::new().read(!w).write(w).open(&n).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        }
    }

    #[test]
    fn arguments_are_checked() {
        let n = pipe_name(PIPE).unwrap();
        let p = |a: &[&str]| parse(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>()).map(|(n, s)| (n.to_string(), s));
        let v = FORMAT.to_string();
        let v = v.as_str();
        assert_eq!(p(&[&n, "3", v]), Some((n.clone(), 3)));
        let long = format!("{n}0");
        let n = n.as_str();
        for bad in [&[][..], &[n], &[n, "1"], &[n, "0", v], &[n, "x", v], &[n, "1", "0"], &[n, "1", v, "1"], &[&long, "1", v], &[r"\\pc\pipe\JoyPassLogon-0", "1", v]] {
            assert_eq!(p(bad), None, "{bad:?}");
        }
        assert!(!is_pipe(&n.replace('-', "\" ")));
    }

    #[test]
    fn the_service_is_locked_down() {
        let r = rights("S-1-5-21-1");
        // 本人只能查：RP = 启动，WP = 停止，DC = 改配置，WD/WO = 改权限
        let mine = r.split('(').find(|a| a.contains("S-1-5-21-1")).unwrap().split(';').nth(2).unwrap();
        assert_eq!(mine, "CCLCSWLOCRRC");
        assert!(!r.contains("WD)") && !r.contains(";AU)") && !r.contains(";IU)"));
        let c = String::from_utf16(&command().unwrap()).unwrap();
        assert!(c.starts_with('"') && c.trim_end_matches('\0').ends_with("\\JoyPass\\joypass.exe\" --logon-service"), "{c}");
        if !super::super::is_admin() {
            assert!(set(true).is_err() && set(false).is_err() && Logon::start().is_none());
        }
    }

    #[test]
    fn this_desktop_is_recognized() {
        // 测试时可能正锁着屏，所以只核对两种说法一致
        let name = input_desk(DESKTOP_READOBJECTS).map(|(_, n)| n);
        if name.is_ok_and(|n| n == "Default") {
            assert_eq!(away(), consent_in_front());
        } else {
            assert!(away());
        }
    }

    #[test]
    fn frames_are_small() {
        for g in [Go::Move { x: i32::MIN, y: i32::MIN }, Go::Wheel { horizontal: true, delta: i32::MIN }, Go::Key { key: Key { vk: u16::MAX, scan: u16::MAX, ext: true }, down: true }] {
            assert!(postcard::to_stdvec(&Timed { at: u64::MAX, go: g }).unwrap().len() < MAX_FRAME as usize);
        }
    }
}
