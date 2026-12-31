//! 用计划任务开机启动：程序有管理员权限，又不用每次确认。
//! 任务启动的是 Program Files 里的一份，普通程序改不了那里。剩下的风险见设计文档。

use super::autostart::SILENT;
use crate::lang::tr;
use std::io::{Error, ErrorKind, Read, Result, Seek};
use std::fs::File;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken, QueryFullProcessImageNameW, CREATE_NO_WINDOW};
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};

pub(super) unsafe fn text(p: *const u16) -> String {
    let n = (0..).take_while(|i| *p.add(*i) != 0).count();
    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
}

/// 当前用户的 SID。
pub(super) fn sid() -> Option<String> {
    unsafe {
        let mut t = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t) == 0 {
            return None;
        }
        let r = sid_of(t);
        CloseHandle(t);
        r
    }
}

/// 令牌所属用户的 SID。
pub(super) fn sid_of(t: HANDLE) -> Option<String> {
    unsafe {
        let mut b = [0u64; 32]; // TOKEN_USER 要按 8 字节对齐
        let mut n = 0;
        let ok = GetTokenInformation(t, TokenUser, b.as_mut_ptr() as _, size_of_val(&b) as u32, &mut n) != 0;
        let mut s = null_mut();
        if !ok || ConvertSidToStringSidW((*(b.as_ptr() as *const TOKEN_USER)).User.Sid, &mut s) == 0 {
            return None;
        }
        let r = text(s);
        LocalFree(s as _);
        Some(r)
    }
}

/// 放程序的文件夹。向 Windows 查，不看环境变量：普通程序能改用户的环境变量。
pub(super) fn home() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| unsafe {
        let mut p = null_mut();
        // 只查一次，得到的几十个字节不还
        (SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut p) == 0).then(|| Path::new(&text(p)).join("JoyPass"))
    })
    .as_deref()
}

/// 每个用户一个任务，互不影响。
fn name(sid: &str) -> String {
    format!("JoyPass-{sid}")
}

fn file() -> Option<PathBuf> {
    Some(super::system_dir().join("Tasks").join(name(&sid()?)))
}

/// 有没有任务。普通身份也能查。
pub fn exists() -> bool {
    file().is_some_and(|f| match std::fs::metadata(f) {
        Err(e) => e.kind() == ErrorKind::PermissionDenied,
        Ok(_) => true,
    })
}

/// 现有任务的定义，读不到就是空的。
fn saved() -> String {
    let b = file().and_then(|f| std::fs::read(f).ok()).unwrap_or_default();
    String::from_utf16_lossy(&b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect::<Vec<_>>())
}

/// 用户有没有在“任务计划程序”里禁用它。
pub fn disabled() -> bool {
    is_off(&saved())
}

fn is_off(def: &str) -> bool {
    def.split_once("<Settings>").is_some_and(|(_, s)| s.contains("<Enabled>false</Enabled>"))
}

/// 现有任务启动的是不是我们的程序。
fn is_ours(def: &str, exe: &str) -> bool {
    def.contains(&format!("<Command>{}</Command>", escape(exe))) && def.contains("<RunLevel>HighestAvailable</RunLevel>")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// 正在运行的程序文件，锁住不让改名和删除，直到退出。程序多半放在普通程序也能改的地方：
/// 复制时再按路径去读，读到的可能已经被换掉，不是用户同意过的那一份。
static ME: OnceLock<Option<File>> = OnceLock::new();

/// 启动后尽早调用。从 Program Files 运行时不锁：别的用户更新时要能给它改名。
pub fn hold_exe() {
    ME.get_or_init(|| {
        let me = std::env::current_exe().ok()?;
        if home().is_some_and(|h| me.starts_with(h)) {
            return None;
        }
        lock(&me).map_err(|e| log::warn!("锁不住程序文件，不能用计划任务：{e}")).ok()
    });
}

fn lock(me: &Path) -> Result<File> {
    // 只许别人读
    let f = std::fs::OpenOptions::new().read(true).share_mode(1).open(me)?;
    // 锁住以前可能已经换过。程序文件改名后，Windows 报的是新名字
    if running_as()? != me {
        return Err(Error::other(tr("程序文件可能被换过，请重新启动 JoyPass")));
    }
    Ok(f)
}

/// 正在运行的程序文件现在叫什么。
fn running_as() -> Result<PathBuf> {
    let mut b = [0u16; 2048];
    let mut n = b.len() as u32;
    match unsafe { QueryFullProcessImageNameW(GetCurrentProcess(), 0, b.as_mut_ptr(), &mut n) } {
        0 => Err(Error::last_os_error()),
        _ => Ok(String::from_utf16_lossy(&b[..n as usize]).into()),
    }
}

/// 任务定义。默认的优先级 7 会让硬盘和处理器都排在后面，所以写明 4。
fn xml(sid: &str, exe: &str) -> String {
    let exe = escape(exe);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><SecurityDescriptor>O:BAD:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;FR;;;{sid})</SecurityDescriptor></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{sid}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Priority>4</Priority></Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command><Arguments>{SILENT}</Arguments></Exec></Actions>
</Task>
"#
    )
}

fn schtasks(args: &[&str]) -> Result<()> {
    let mut c = std::process::Command::new(super::system_dir().join("schtasks.exe")).args(args).creation_flags(CREATE_NO_WINDOW).spawn()?;
    // 在界面线程上等，不能一直等下去
    let end = Instant::now() + Duration::from_secs(5);
    let code = loop {
        match c.try_wait()? {
            Some(st) => break st.code(),
            None if Instant::now() < end => std::thread::sleep(Duration::from_millis(20)),
            None => {
                let _ = c.kill();
                return Err(ErrorKind::TimedOut.into());
            }
        }
    };
    if code == Some(0) { Ok(()) } else { Err(Error::other(format!("schtasks {code:?}"))) }
}

fn need<T>(x: Option<T>) -> Result<T> {
    x.ok_or_else(|| ErrorKind::NotFound.into())
}

/// 把 `new` 放到 `to`，内容一样就不动。返回有没有换。
fn put(new: &[u8], to: &Path) -> Result<bool> {
    if std::fs::read(to).is_ok_and(|old| old == new) {
        return Ok(false);
    }
    std::fs::create_dir_all(need(to.parent())?)?;
    // 先写好再改名，不留半个程序
    let tmp = to.with_extension("new");
    std::fs::write(&tmp, new)?;
    if std::fs::rename(&tmp, to).is_err() {
        // 正在运行的程序（可能是另一个用户的）不能盖掉，但能改名。旧的还在运行就删不掉，换个名字
        let old = need((0..20).map(|i| to.with_extension(format!("old{i}"))).find(|p| std::fs::remove_file(p).is_ok() || !p.exists()))?;
        std::fs::rename(to, &old)?;
        if let Err(e) = std::fs::rename(&tmp, to) {
            // 放回去，不能让开机时什么都没有
            let _ = std::fs::rename(&old, to);
            return Err(e);
        }
    }
    Ok(true)
}

/// Program Files 里的那一份换成正在运行的这份。
pub(super) fn copy_me() -> Result<bool> {
    // 开机启动和锁屏输入会同时要更新它
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let to = need(home())?.join("joypass.exe");
    if std::env::current_exe()? == to {
        return Ok(false);
    }
    let mut f = ME.get().and_then(|m| m.as_ref()).ok_or_else(|| Error::other(tr("程序文件可能被换过，请重新启动 JoyPass")))?;
    let mut new = Vec::new();
    f.rewind()?;
    f.read_to_end(&mut new)?;
    put(&new, &to)
}

/// UTF-16，带 BOM，`schtasks` 才认。
fn encode(s: &str) -> Vec<u8> {
    std::iter::once(0xFEFF).chain(s.encode_utf16()).flat_map(u16::to_le_bytes).collect()
}

/// 建任务，已有就换掉。要管理员权限。
pub fn install() -> Result<()> {
    let (sid, home) = (need(sid())?, need(home())?);
    copy_me()?;
    // 定义也放在受保护的文件夹里：放临时文件夹会被别的程序换掉
    let def = home.join("task.xml");
    std::fs::write(&def, encode(&xml(&sid, &home.join("joypass.exe").to_string_lossy())))?;
    // 先删再建：直接换的话，可能留着原来的权限
    let r = if exists() { remove() } else { Ok(()) };
    let r = r.and_then(|_| schtasks(&["/create", "/f", "/tn", &name(&sid), "/xml", &def.to_string_lossy()]));
    let _ = std::fs::remove_file(def);
    r
}

/// 换了新版本后，更新 Program Files 里的那一份；任务被改过就重建。要管理员权限。
pub fn update() -> Result<bool> {
    let exe = need(home())?.join("joypass.exe");
    if !is_ours(&saved(), &exe.to_string_lossy()) {
        return install().map(|_| true);
    }
    copy_me()
}

/// 删任务。要管理员权限。
pub fn remove() -> Result<()> {
    schtasks(&["/delete", "/f", "/tn", &name(&need(sid())?)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definition_is_strict() {
        let s = xml("S-1-5-21-1", r"C:\A & B\joypass.exe");
        assert!(s.contains(r"<Command>C:\A &amp; B\joypass.exe</Command><Arguments>--tray</Arguments>"));
        assert!(s.contains("<RunLevel>HighestAvailable</RunLevel>") && s.contains("<LogonType>InteractiveToken</LogonType>"));
        // 本人只能读：能改任务就等于能取得管理员权限
        assert!(s.contains(">O:BAD:P(A;;FA;;;BA)(A;;FA;;;SY)(A;;FR;;;S-1-5-21-1)<"));
        // 只在本人登录时启动；没有 UserId 就是任何人登录都启动
        assert!(s.contains("<LogonTrigger><Enabled>true</Enabled><UserId>S-1-5-21-1</UserId></LogonTrigger>"));
        assert!(s.contains("<Priority>4<") && encode(&s).starts_with(&[0xFF, 0xFE, b'<', 0]));
        assert!(is_ours(&s, r"C:\A & B\joypass.exe") && !is_ours(&s, r"C:\B\joypass.exe") && !is_ours("", "x"));
        assert!(!is_off(&s));
        assert!(is_off(&s.replace("<Settings>", "<Settings><Enabled>false</Enabled>")));
        assert!(s.contains("<ExecutionTimeLimit>PT0S<") && s.contains("<DisallowStartIfOnBatteries>false<"));
    }

    #[test]
    fn places_come_from_windows() {
        assert!(sid().unwrap().starts_with("S-1-"));
        let h = home().unwrap();
        assert!(h.is_absolute() && h.ends_with("JoyPass"), "{h:?}");
        assert!(!h.starts_with(std::env::var("USERPROFILE").unwrap()), "不能放在用户自己能改的地方：{h:?}");
        assert!(super::super::system_dir().join("schtasks.exe").is_file());
    }

    #[test]
    fn the_copy_is_replaced_even_while_running() {
        let d = std::env::temp_dir().join(format!("joypass-task-{}", std::process::id()));
        let b = d.join("sub").join("joypass.exe");
        assert!(put(b"1", &b).unwrap());
        assert!(!put(b"1", &b).unwrap(), "一样就不动");
        // 像正在运行的程序：不能盖、不能删、能改名。旧的一直占着，也要一次次都成
        let mut busy = Vec::new();
        for text in ["2", "3", "4"] {
            busy.push(std::fs::OpenOptions::new().read(true).share_mode(1 | 4).open(&b).unwrap());
            assert!(put(text.as_bytes(), &b).unwrap());
            assert_eq!(std::fs::read_to_string(&b).unwrap(), text);
        }
        // 连改名都不行：报错，原来的还在
        let f = std::fs::OpenOptions::new().read(true).share_mode(1).open(&b).unwrap();
        assert!(put(b"5", &b).is_err());
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "4");
        drop((f, busy));
        std::fs::remove_dir_all(d).unwrap();
    }

    /// 锁住以后，路径上的文件换不掉；认得出它是不是正在运行的
    #[test]
    fn the_running_file_cannot_be_swapped() {
        let me = std::env::current_exe().unwrap();
        assert_eq!(running_as().unwrap(), me);
        let d = std::env::temp_dir().join(format!("joypass-hold-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let other = d.join("a.exe");
        std::fs::write(&other, "x").unwrap();
        assert!(lock(&other).is_err(), "不是正在运行的");
        let f = lock(&me).unwrap();
        assert!(std::fs::rename(&me, me.with_extension("moved")).is_err());
        drop(f);
        std::fs::remove_dir_all(d).unwrap();
    }
}
