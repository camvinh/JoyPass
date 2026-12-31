//! 真实剪贴板测试。在单独的窗口站里运行，那里有自己的剪贴板，不影响用户正在用的。
//!
//! 用法：clip_rig <脚本.ps1>
//! 本进程扮演被控（真实剪贴板），同进程里还有一台假主控（只记录和发送）。
//! 复制和粘贴由另一个真实程序（PowerShell）完成，两边用标准输入输出对话。

use joypass::client::{Client, ClientCfg, Sink};
use joypass::clip::*;
use joypass::host::{Host, HostCfg};
use joypass::layout::{Layout, Monitor};
use joypass::net::new_code;
use joypass::protocol::ToClient;
use joypass::win::clipboard::Clipboard;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use joypass::win::wide;
use std::io::{PipeReader, PipeWriter};
use std::os::windows::io::AsRawHandle;
use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT};
use windows::Win32::System::Threading::*;
use windows::Win32::System::StationsAndDesktops::*;

#[derive(Clone, Default)]
struct Rec(Arc<Mutex<Vec<Arc<Content>>>>);
impl Board for Rec {
    fn show(&self, c: Arc<Content>, _: Fresh) {
        self.0.lock().unwrap().push(c);
    }
    fn paths(&self, _: Arc<Content>, _: Vec<PathBuf>, _: Fresh) {}
    fn clear(&self) {}
}
struct Nop;
impl Sink for Nop {
    fn handle(&mut self, _: &ToClient) {}
}
fn mons() -> Vec<Monitor> {
    vec![Monitor { name: "1".into(), x: 0, y: 0, w: 1920, h: 1080, scale: 1.0, primary: true }]
}

/// 在指定桌面上启动程序。必须写明桌面，否则子进程会回到用户的窗口站，动到用户的剪贴板。
fn spawn(cmd: &str, desktop: &str) -> (PipeWriter, PipeReader, HANDLE) {
    let (inr, inw) = std::io::pipe().unwrap();
    let (outr, outw) = std::io::pipe().unwrap();
    let mut cmd = wide(cmd);
    let mut desktop = wide(desktop);
    unsafe {
        let h = |h: *mut std::ffi::c_void| {
            let h = HANDLE(h);
            SetHandleInformation(h, 1, HANDLE_FLAG_INHERIT).unwrap();
            h
        };
        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: h(inr.as_raw_handle()),
            hStdOutput: h(outw.as_raw_handle()),
            hStdError: h(outw.as_raw_handle()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        CreateProcessW(None, Some(PWSTR(cmd.as_mut_ptr())), None, None, true, CREATE_NO_WINDOW, None, None, &si, &mut pi).expect("启动");
        (inw, outr, pi.hProcess)
    }
}

struct Log;
impl log::Log for Log {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.target().starts_with("joypass")
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            println!("    [{}] {}", r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

fn main() {
    if std::env::var_os("RIG_LOG").is_some() {
        let _ = log::set_logger(&Log);
        log::set_max_level(log::LevelFilter::Debug);
    }
    // 所有访问权限；桌面属于新的窗口站
    let desktop = unsafe {
        let s = CreateWindowStationW(None, 0, 0x37F, None).expect("窗口站");
        SetProcessWindowStation(s).expect("切换窗口站");
        let d = CreateDesktopW(w!("rig"), None, None, DESKTOP_CONTROL_FLAGS(0), 0x1FF, None).expect("桌面");
        SetThreadDesktop(d).expect("切换桌面");
        let mut b = [0u16; 128];
        GetUserObjectInformationW(HANDLE(s.0), UOI_NAME, Some(b.as_mut_ptr() as _), 256, None).expect("窗口站名");
        let name = String::from_utf16_lossy(&b).trim_end_matches('\0').to_string();
        assert!(name.starts_with("Service-0x"), "没有隔离: {name}");
        format!("{name}\\rig")
    };
    let dir = std::env::temp_dir().join(format!("mc-rig-{}", new_dir_name()));
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = (Hub::new(true, dir.join("ra"), || {}), Hub::new(true, dir.join("rb"), || {}));
    let rec = Rec::default();
    a.set_board(Box::new(rec.clone()));
    let clip = Clipboard::start(&b).unwrap();
    let code = new_code();
    let host = Host::start(
        HostCfg { id: "h".into(), name: "h".into(), code: code.clone(), layout: Layout::default(), bind: "127.0.0.1:0".parse().unwrap(), udp_port: None, hub: Some(a.clone()), on_drag: None, look: None },
        mons,
        |_| {},
    )
    .unwrap();
    let client = Client::start(
        ClientCfg { id: "c".into(), name: "c".into(), code, addr: host.addr.to_string(), udp_port: 0, hub: Some(b.clone()), look: None },
        mons,
        Box::new(Nop),
        || {},
    );
    while a.peers() == 0 || b.peers() == 0 {
        std::thread::sleep(Duration::from_millis(10));
    }

    let script = std::env::args().nth(1).expect("缺少脚本");
    let args = std::env::args().skip(2).collect::<Vec<_>>().join(" ");
    let cmd = format!("powershell -NoProfile -STA -ExecutionPolicy Bypass -File \"{script}\" \"{}\" {args}", dir.display());
    let (mut to, out, child) = spawn(&cmd, &desktop);
    let mut slow = Duration::ZERO;
    for line in BufReader::new(out).lines() {
        let line = String::from_utf8_lossy(line.unwrap_or_default().as_bytes()).to_string();
        let mut p = line.split('|');
        let reply = match (p.next(), p.next()) {
            // 等下一次复制传到主控，报告收到的格式
            (Some("@recv"), Some(n)) => {
                let n: usize = n.parse().unwrap();
                let t = Instant::now();
                while rec.0.lock().unwrap().len() < n && t.elapsed() < Duration::from_secs(6) && a.status().1.is_none() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                slow = slow.max(t.elapsed());
                let r = rec.0.lock().unwrap();
                match r.get(n - 1) {
                    Some(c) if r.len() == n => {
                        let mut s: Vec<String> = c.meta.blobs.iter().map(|b| format!("{:?}={}", b.format, b.size)).collect();
                        s.extend(c.meta.files.iter().map(|f| format!("file:{}={}", f.path, f.size)));
                        for (i, b) in c.meta.blobs.iter().enumerate() {
                            std::fs::write(dir.join(format!("blob-{}", format!("{:?}", b.format).replace(['"', '(', ')', ' ', '/'], "_"))), c.blob(i).unwrap()).unwrap();
                        }
                        s.join(";")
                    }
                    _ => format!("无 共{} 提示 {:?}", r.len(), b.status().1),
                }
            }
            // 主控把上一次收到的内容当作自己复制的再发回来
            (Some("@send"), Some(n)) => {
                let c = rec.0.lock().unwrap()[n.parse::<usize>().unwrap() - 1].clone();
                let blobs = c.meta.blobs.iter().enumerate().map(|(i, b)| (b.format.clone(), c.blob(i).unwrap())).collect();
                a.local(Raw { blobs, files: vec![] });
                "ok".into()
            }
            (Some("@files"), Some(list)) => {
                a.local(Raw { blobs: vec![], files: list.split('*').map(PathBuf::from).collect() });
                "ok".into()
            }
            (Some("@off"), _) => {
                b.set_on(false);
                "ok".into()
            }
            _ => {
                println!("{line}");
                continue;
            }
        };
        let _ = writeln!(to, "{reply}");
        let _ = to.flush();
    }
    unsafe { WaitForSingleObject(child, 5000) };
    println!("复制到对方可用的最长时间 {slow:?}");
    drop(client);
    drop(host);
    drop(clip);
    let _ = std::fs::remove_dir_all(&dir);
}
