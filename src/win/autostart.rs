//! 开机自动启动。普通身份写在当前用户的注册表 Run 项里；以管理员身份运行时用计划任务，见 `task`。
//! 以注册表和任务为准，不另存一份设置，这样在任务管理器或“任务计划程序”里改了也能对上。

use crate::lang::tr;
use super::{task, wide};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::*;

/// 带这个参数启动时不显示窗口，只留在托盘。
pub const SILENT: &str = "--tray";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// 任务管理器“启动应用”里的开关记在这里，首字节是奇数表示被禁用
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

fn name() -> &'static str {
    // 测试时用另一个名字，不碰用户真正的设置
    if std::env::var_os("JOYPASS_DIR").is_some() { "JoyPass Test" } else { "JoyPass" }
}

/// 改名前用的名字
fn old_name() -> &'static str {
    if std::env::var_os("JOYPASS_DIR").is_some() { "MyComputer Test" } else { "MyComputer" }
}

fn command() -> Option<String> {
    Some(format!("\"{}\" {SILENT}", std::env::current_exe().ok()?.to_str()?))
}

fn read(key: &str, name: &str, flags: u32) -> Option<Vec<u8>> {
    let (key, name) = (wide(key), wide(name));
    let mut buf = vec![0u8; 2048];
    let mut n = buf.len() as u32;
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), flags, null_mut(), buf.as_mut_ptr() as _, &mut n) };
    (r == ERROR_SUCCESS).then(|| {
        buf.truncate(n as usize);
        buf
    })
}

fn current(name: &str) -> Option<String> {
    let b = read(RUN, name, RRF_RT_REG_SZ)?;
    let w: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|c| *c != 0).collect();
    Some(String::from_utf16_lossy(&w))
}

fn delete(key: &str, name: &str) -> Result<(), String> {
    let (key, name) = (wide(key), wide(name));
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        e => Err(std::io::Error::from_raw_os_error(e as i32).to_string()),
    }
}

fn write(name: &str, value: &str) -> Result<(), String> {
    let (key, name, v) = (wide(RUN), wide(name), wide(value));
    match unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, v.as_ptr() as _, (v.len() * 2) as u32) } {
        ERROR_SUCCESS => Ok(()),
        e => Err(std::io::Error::from_raw_os_error(e as i32).to_string()),
    }
}

fn enabled(name: &str) -> bool {
    let off = read(APPROVED, name, RRF_RT_REG_BINARY).is_some_and(|b| b.first().is_some_and(|x| x & 1 == 1));
    current(name).is_some() && !off
}

/// 能不能动计划任务：要管理员权限；试用版不碰用户真正的设置。
fn may_task() -> bool {
    super::is_admin() && std::env::var_os("JOYPASS_DIR").is_none()
}

fn has_task() -> bool {
    std::env::var_os("JOYPASS_DIR").is_none() && task::exists()
}

pub fn is_on() -> bool {
    enabled(name()) || has_task() && !task::disabled()
}

/// 任务在，但现在删不掉它：关掉“以管理员身份运行”也没用，下次开机仍有管理员权限。
pub fn locked() -> bool {
    has_task() && !may_task()
}

pub fn locked_text() -> &'static str {
    tr("请先点“以管理员身份重启”，再关掉它")
}

/// 怎样达到用户要的结果。
#[derive(Debug, PartialEq)]
enum Way {
    Task,
    Run,
    Off,
    /// 已经是这样
    Keep,
    /// 任务删不掉，要先有管理员权限
    Refuse,
}

/// `admin` = 设置里的“以管理员身份运行”；`may` = 现在能动计划任务；`task` = 已有任务。
fn way(on: bool, admin: bool, may: bool, task: bool) -> Way {
    match (on, task && !may) {
        (true, true) => Way::Keep,
        (false, true) => Way::Refuse,
        (true, false) if admin && may => Way::Task,
        (true, false) => Way::Run,
        (false, false) => Way::Off,
    }
}

pub fn set(on: bool, admin: bool) -> Result<(), String> {
    let had = has_task();
    let no_task = || if had { task::remove().map_err(|e| e.to_string()) } else { Ok(()) };
    match way(on, admin, may_task(), had) {
        Way::Keep => Ok(()),
        Way::Refuse => Err(locked_text().into()),
        Way::Task => match task::install() {
            Ok(()) => {
                log::info!("开机启动已改用计划任务");
                delete(RUN, name())
            }
            Err(e) => {
                log::warn!("建不了计划任务，开机启动用普通身份：{e}");
                // 换的时候可能旧的删了、新的没建成
                if has_task() { Err(e.to_string()) } else { run_on() }
            }
        },
        // 先写好新的再删旧的，中间出错也还能开机启动
        Way::Run => run_on().and_then(|_| no_task()),
        Way::Off => no_task().and_then(|_| delete(RUN, name())),
    }
}

/// 能动计划任务时，启动后要做什么。
#[derive(Debug, PartialEq)]
enum Fix {
    Nothing,
    Update,
    /// 换成现在该用的办法
    Set,
}

fn fix(admin: bool, task: bool, run: bool) -> Fix {
    match (admin, task) {
        (true, true) => Fix::Update,
        (false, true) => Fix::Set,
        (true, false) if run => Fix::Set,
        _ => Fix::Nothing,
    }
}

fn run_on() -> Result<(), String> {
    // 用户在这里重新打开，就清掉任务管理器里的禁用
    delete(APPROVED, name())?;
    write(name(), &command().ok_or(tr("程序路径无法识别"))?)
}

/// 换了新版本或挪了位置后，让开机启动指向现在这份程序。没打开时什么也不做。
/// `admin` 见 `way`。
pub fn refresh(admin: bool) {
    if current(old_name()).is_some() {
        // 旧版设过开机启动，就换成新名字，免得开机时启动两份
        let on = enabled(old_name());
        if (!on || run_on().is_ok()) && delete(RUN, old_name()).is_ok() {
            let _ = delete(APPROVED, old_name());
        }
    }
    if let (Some(old), Some(new)) = (current(name()), command()) {
        if old != new {
            match write(name(), &new) {
                Ok(()) => log::info!("开机启动已改为当前程序"),
                Err(e) => log::warn!("开机启动没能更新：{e}"),
            }
        }
    }
    if !may_task() {
        return;
    }
    let r = match fix(admin, has_task(), enabled(name())) {
        // 正在运行的就是那一份时，内容一样，什么也不做
        Fix::Update => match task::update() {
            Ok(new) => {
                if new {
                    log::info!("开机启动的程序已更新");
                }
                // 两样都在的话，开机时可能抢先启动普通身份的
                delete(RUN, name())
            }
            Err(e) => Err(e.to_string()),
        },
        Fix::Set => set(true, admin),
        Fix::Nothing => Ok(()),
    };
    if let Err(e) = r {
        log::warn!("开机启动没能更新：{e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_to_fix_after_starting() {
        for run in [true, false] {
            assert_eq!(fix(true, true, run), Fix::Update);
            assert_eq!(fix(false, true, run), Fix::Set, "开关关了，要换回普通身份");
            assert_eq!(fix(false, false, run), Fix::Nothing);
        }
        assert_eq!(fix(true, false, true), Fix::Set);
        assert_eq!(fix(true, false, false), Fix::Nothing, "没打开开机启动，不能擅自建任务");
    }

    #[test]
    fn how_to_start_with_windows() {
        for admin in [true, false] {
            // 普通身份：不碰任务
            assert_eq!(way(true, admin, false, false), Way::Run);
            assert_eq!(way(false, admin, false, false), Way::Off);
            assert_eq!(way(true, admin, false, true), Way::Keep);
            assert_eq!(way(false, admin, false, true), Way::Refuse);
            for had in [true, false] {
                assert_eq!(way(true, admin, true, had), if admin { Way::Task } else { Way::Run });
                assert_eq!(way(false, admin, true, had), Way::Off);
            }
        }
    }

    #[test]
    fn registry_round_trip() {
        // 用专门的名字，测完删掉
        let n = format!("JoyPass Unit Test {}", std::process::id());
        assert!(!enabled(&n));
        let cmd = r#""C:\我的 软件\mycomputer.exe" --tray"#;
        write(&n, cmd).unwrap();
        assert_eq!(current(&n).as_deref(), Some(cmd));
        assert!(enabled(&n));
        // 任务管理器里禁用
        let (k, w, off) = (wide(APPROVED), wide(&n), [3u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, k.as_ptr(), w.as_ptr(), REG_BINARY, off.as_ptr() as _, 12) };
        assert!(!enabled(&n), "在任务管理器里禁用后应显示为关闭");
        delete(APPROVED, &n).unwrap();
        delete(RUN, &n).unwrap();
        delete(RUN, &n).unwrap();
        assert!(!enabled(&n));
        assert!(command().unwrap().ends_with("\" --tray"));
    }
}
