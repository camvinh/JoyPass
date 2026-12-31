//! 运行日志：%APPDATA%\JoyPass\log.txt。只记连接和故障，不记按键。

use crate::clip::{through, Door};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

const MAX: u64 = 512 << 10;

/// 日志写到哪里。
enum Out {
    /// 文件还没打开，先记在内存里
    Early(Vec<String>),
    /// None = 打不开
    Open(Option<File>),
}

struct Logger(Mutex<Out>);

static LOG: Logger = Logger(Mutex::new(Out::Early(Vec::new())));

pub fn path() -> PathBuf {
    crate::config::dir().join("log.txt")
}

/// 打开时锁着 `LOG`，所以里面不能写日志。
fn open() -> Option<File> {
    open_as(&path(), crate::win::helper::own_door())
}

/// 普通程序也能改这个文件夹，所以用 `door` 的身份打开。换不成时不写日志。
fn open_as(p: &Path, door: &Option<Door>) -> Option<File> {
    let dir = p.parent()?;
    let f = through(door, || {
        fs::create_dir_all(dir)?;
        if fs::metadata(p).is_ok_and(|m| m.len() > MAX) {
            let _ = fs::rename(p, p.with_file_name("log.old.txt"));
        }
        // 以后是用管理员身份往里写。文件夹可能被指到别人的管道，不能让对方借用这个身份
        OpenOptions::new().create(true).append(true).security_qos_flags(SECURITY_IDENTIFICATION).open(p)
    });
    f.ok()
}

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.target().starts_with("joypass") && m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let line = format!("{} {}\r\n", crate::win::local_time(), r.args());
        let mut out = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let f = match &mut *out {
            Out::Early(v) => return v.push(line),
            Out::Open(f) => f,
        };
        // 上次没打开的，再试一次
        if f.as_ref().is_none_or(|f| f.metadata().is_ok_and(|m| m.len() > MAX)) {
            *f = None;
            *f = open();
        }
        if let Some(f) = f.as_mut() {
            let _ = f.write_all(line.as_bytes());
        }
    }
    fn flush(&self) {}
}

fn load_then_open<T>(log: &Logger, load: impl FnOnce() -> T, open: impl FnOnce() -> Option<File>) -> T {
    let v = load();
    let mut out = log.0.lock().unwrap_or_else(|e| e.into_inner());
    let mut f = open();
    if let (Out::Early(lines), Some(f)) = (&*out, &mut f) {
        let _ = f.write_all(lines.concat().as_bytes());
    }
    *out = Out::Open(f);
    v
}

pub fn start() {
    start_after(|| ());
}

/// 先读配置（`load`），再打开日志文件，期间的日志随后补写。
/// 顺序不能反：打开日志会建文件夹，之后就分不清原来的文件夹在不在了。
pub fn start_after<T>(load: impl FnOnce() -> T) -> T {
    if log::set_logger(&LOG).is_err() {
        return load();
    }
    log::set_max_level(log::LevelFilter::Info);
    log::info!("---- 启动 {} ----", env!("CARGO_PKG_VERSION"));
    let v = load_then_open(&LOG, load, open);
    // 本软件自己有没有被系统“冻住”。断开时对照它，就能分清是网络还是电脑太忙
    std::thread::spawn(|| {
        const STEP: Duration = Duration::from_millis(500);
        loop {
            let t = Instant::now();
            std::thread::sleep(STEP);
            let late = t.elapsed().saturating_sub(STEP);
            if late > Duration::from_secs(1) {
                log::warn!("本机卡住了 {:.1} 秒（或刚从睡眠恢复），内存占用 {}%", late.as_secs_f32(), crate::win::memory_load());
            }
        }
    });
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Log;

    /// 普通程序把日志文件夹换成指向受保护目录的联接。
    #[test]
    fn a_junction_cannot_redirect_the_log() {
        use crate::win::helper::tests::{junction, low, Place};
        for door in [None, Some(low())] {
            let p = Place::new();
            let guarded = door.is_some();
            junction(&p.at(r"open\JoyPass"), &p.at("safe"));
            let log = p.at(r"open\JoyPass\log.txt");
            assert_eq!(open_as(&log, &door).is_none(), guarded);
            assert_eq!(p.safe().is_empty(), guarded, "新建：{:?}", p.safe());
            // 已有文件：不能往后加，太大时也不能改名、不能盖掉旧的
            fs::write(p.at(r"safe\log.txt"), vec![b'x'; MAX as usize + 1]).unwrap();
            fs::write(p.at(r"safe\log.old.txt"), b"precious").unwrap();
            if let Some(mut f) = open_as(&log, &door) {
                f.write_all(b"line").unwrap();
            }
            let same = fs::read(p.at(r"safe\log.old.txt")).unwrap() == b"precious" && fs::metadata(p.at(r"safe\log.txt")).unwrap().len() == MAX + 1;
            assert_eq!(same, guarded);
        }
    }

    #[test]
    fn the_log_works_through_the_door() {
        use crate::win::helper::tests::{low, Place};
        let p = Place::new();
        let log = p.at(r"open\JoyPass\log.txt");
        let door = Some(low());
        open_as(&log, &door).unwrap().write_all(&vec![b'x'; MAX as usize + 1]).unwrap();
        // 太大了，换新的
        open_as(&log, &door).unwrap().write_all(b"new").unwrap();
        assert_eq!(fs::read(&log).unwrap(), b"new");
        assert_eq!(fs::metadata(log.with_file_name("log.old.txt")).unwrap().len(), MAX + 1);
        // 换不成身份时不写，也不改用自己的身份
        assert!(open_as(&p.at(r"open\other\log.txt"), &Some(std::sync::Arc::new(|_: &mut dyn FnMut()| false))).is_none());
        assert!(!p.at(r"open\other").exists());
    }

    #[test]
    fn warnings_before_the_file_opens_are_kept() {
        let d = std::env::temp_dir().join(format!("joypass-logfile-{}", std::process::id()));
        let p = d.join("log.txt");
        let log = Logger(Mutex::new(Out::Early(Vec::new())));
        let warn = |s: &str| {
            log.log(&log::Record::builder().target("joypass").level(log::Level::Warn).args(format_args!("{s}")).build())
        };
        let early = load_then_open(
            &log,
            || {
                warn("early");
                d.exists()
            },
            || {
                fs::create_dir_all(&d).unwrap();
                File::create(&p).ok()
            },
        );
        warn("late");
        let text = fs::read_to_string(&p).unwrap();
        drop(log);
        fs::remove_dir_all(&d).unwrap();
        assert!(!early, "读配置时日志还不能建文件夹");
        let ends: Vec<_> = text.lines().map(|l| l.rsplit(' ').next().unwrap()).collect();
        assert_eq!(ends, ["early", "late"]);
    }
}
