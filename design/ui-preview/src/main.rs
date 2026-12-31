//! 用正式软件的界面代码渲染各种状态，读出画好的内容，存成 PNG。不装钩子、不联网。
#[path = "../../../src/theme.rs"]
mod theme;
#[path = "../../../src/view.rs"]
mod view;
#[path = "../../../src/gaze_view.rs"]
mod gaze_view;

use eframe::egui::{self, vec2};
use joypass::client::Status;
use joypass::clip::Progress;
use joypass::config::Role;
use joypass::layout::{Layout, Monitor};
use gaze_view::{GazeModel, How, Row};
use joypass::gaze::judge::{Fail, Rec};
use joypass::gaze::link::Peer;
use joypass::gaze::{Eye, Why};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use view::*;
use windows_sys::Win32::Foundation::{HWND, LPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CODE: &str = "7K2M-9QXD-4HTA-W8PN";

fn mon(name: &str, x: i32, w: i32, h: i32, scale: f64) -> Monitor {
    Monitor { name: name.into(), x, y: 0, w, h, scale, primary: x == 0 }
}

struct Scene {
    name: &'static str,
    size: [f32; 2],
    model: Model,
    state: State,
}

fn host(n: usize) -> Model {
    let mut l = Layout::default();
    l.upsert("a", "Z-BOOK", vec![mon("1", 0, 2560, 1600, 1.5), mon("2", 2560, 2560, 1440, 1.5)]);
    if n > 1 {
        l.upsert("b", "STUDIO-PC", vec![mon("1", 0, 3840, 2160, 2.25)]);
        l.place(1, 1706.0, -960.0);
        l.upsert("c", "LAPTOP", vec![mon("1", 0, 1920, 1200, 1.25)]);
    }
    for i in 3..n {
        l.upsert(&format!("x{i}"), &format!("WORKSTATION-{i:02}"), vec![mon("1", 0, 1920, 1080, 1.0)]);
        // 摆成几排，接近真实机房
        l.place(i, -1920.0 + 1920.0 * ((i - 3) % 5) as f64, 1080.0 * (1 + (i - 3) / 5) as f64);
    }
    Model {
        name: "Z-BOOK".into(),
        admin: false,
        error: None,
        save_error: None,
        role: Some(Role::Host),
        host: Some(HostModel {
            online: vec![true; l.machines.len()],
            layout: l,
            active: None,
            blocked: None,
            paused: false,
            discovery_ok: true,
            code: CODE.into(),
            ips: vec!["192.168.1.20".into()],
        }),
        client: ClientModel::default(),
        clip: ClipModel { on: true, progress: None, note: None },
        gaze: gaze(),
        look: Default::default(),
        autostart: true,
        run_admin: true,
        lang: joypass::lang::now(),
    }
}

/// 看屏幕切换：主控开着，正在看一台只有方向的电脑。
fn gaze() -> GazeModel {
    let row = |id: &str, name: &str, how, recorded, full| Row { id: id.into(), name: name.into(), how, recorded, full };
    GazeModel {
        switch: true,
        secs: 2.0,
        camera: true,
        released: false,
        devices: vec![("c0".into(), "Integrated Camera".into()), ("c1".into(), "Logitech HD Pro Webcam C920 (046d:082d)".into())],
        device: "c0".into(),
        eye: Eye::Other { pc: "c".into() },
        looking: String::new(),
        listing: false,
        rec: None,
        near: None,
        note: None,
        stopped: None,
        rows: vec![
            row("a", "Z-BOOK", How::Camera, true, false),
            row("b", "STUDIO-PC", How::Recorded, true, true),
            row("c", "LAPTOP", How::Missing, false, false),
        ],
        peer: Peer::Ready,
        host_on: true,
        moved: false,
    }
}

fn client(status: Option<Status>, addr: &str) -> Model {
    let code = if status.is_some() { CODE } else { "" };
    Model { name: "LAPTOP".into(), role: Some(Role::Client), host: None, client: ClientModel { status, code: code.into(), addr: addr.into() }, ..host(1) }
}

fn blocked(why: &str) -> Model {
    let mut m = host(3);
    m.host.as_mut().unwrap().blocked = Some(why.into());
    m
}

fn scenes() -> Vec<Scene> {
    let std = [960.0, 680.0];
    let small = [620.0, 480.0];
    let s = |name, size, model, state| Scene { name, size, model, state };
    let on = |mut m: Model, f: &dyn Fn(&mut HostModel)| {
        f(m.host.as_mut().unwrap());
        m
    };
    let ctl = |h: &mut HostModel| h.active = Some("b".into());
    let bad = |h: &mut HostModel| {
        h.online[1] = false;
        h.layout.place(2, 3414.0, -970.0);
        h.ips.push("10.8.0.3".into());
    };
    let many = |h: &mut HostModel| {
        h.active = Some("b".into());
        for i in [4, 9] {
            if i < h.online.len() {
                h.online[i] = false;
            }
        }
    };
    let ok = || Some(Status::Connected("Z-BOOK".into()));
    let fail = || Some(Status::Failed("连不上 192.168.1.20。请确认主控已打开本软件，且防火墙允许它通信".into()));
    let mut banner = on(host(3), &|h| h.discovery_ok = false);
    banner.host.as_mut().unwrap().paused = true;
    let look = |f: &dyn Fn(&mut GazeModel)| {
        let mut m = on(host(3), &ctl);
        f(&mut m.gaze);
        m
    };
    let looks = |f: &dyn Fn(&mut GazeModel)| {
        let mut m = client(ok(), "");
        f(&mut m.gaze);
        m
    };
    let page = || {
        let mut s = State::default();
        s.gaze = true;
        s
    };
    vec![
        s("01-主控-正常", std, on(host(3), &ctl), State::default()),
        s("02-主控-异常", std, on(host(3), &bad), State::default().confirming()),
        s("03-主控-单台", std, host(1), State::default()),
        s("04-主控-6台", std, on(host(6), &many), State::default()),
        s("05-主控-16台", std, on(host(16), &many), State::default()),
        s("06-主控-暂停和查找不可用", std, banner, State::default()),
        s("07-主控-启动失败", std, Model { error: Some("端口 24850 无法使用：通常每个套接字地址只允许使用一次。".into()), host: None, ..host(1) }, State::default()),
        s("08-首次启动", std, Model { role: None, host: None, ..host(1) }, State::default()),
        s("09-被控-已连接", std, client(ok(), ""), State::new(CODE, "")),
        s("10-被控-连接失败", std, client(fail(), "192.168.1.20"), State::new(CODE, "192.168.1.20")),
        s("11-被控-未输入", std, client(None, ""), State::default()),
        s("12-小窗口-主控", small, on(host(3), &ctl), State::default()),
        s("13-小窗口-主控全长", [620.0, 860.0], on(host(6), &many), State::default()),
        s("14-小窗口-首次启动", small, Model { role: None, host: None, ..host(1) }, State::default()),
        s("15-小窗口-被控", small, client(fail(), "192.168.1.20"), State::new(CODE, "192.168.1.20")),
        s("16-矮窗口-主控", [900.0, 480.0], on(host(6), &many), State::default()),
        s("18-主控-正在接收", std, Model { clip: ClipModel { on: true, progress: Some(Progress { name: "设计稿 最终版.psd".into(), done: 45, total: 100 }), note: None }, ..on(host(3), &ctl) }, State::default()),
        s("19-被控-剪贴板提示", std, Model { clip: ClipModel { on: true, progress: None, note: Some("没有共用这次复制：文件超过 20000 个".into()) }, ..client(ok(), "") }, State::new(CODE, "")),
        s("20-主控-没能切换", std, blocked("没能切换：AweSun 有管理员权限。请点右侧按钮。"), State::default()),
        s("21-小窗口-没能切换", small, blocked("没能切换：AweSun 锁住了鼠标。按 Ctrl+Alt+Home 切换。"), State::default()),
        s("22-动画-换电脑", std, host(3), State::default()),
        s("23-动画-暂停和开关", std, host(3), State::default()),
        s("24-设置菜单", std, on(host(3), &ctl), State::default()),
        s("25-看屏幕-主控", [960.0, 760.0], look(&|_| {}), page()),
        s("26-看屏幕-主控-默认窗口", std, look(&|_| {}), page()),
        s("27-看屏幕-小窗口", small, look(&|_| {}), page()),
        s("28-看屏幕-正在记录", [960.0, 800.0], look(&|g| { g.eye = Eye::Recording; g.rec = Some(("LAPTOP".into(), Rec::Wait)) }), page()),
        s("29-看屏幕-记录失败", [620.0, 960.0], look(&|g| { g.moved = true; g.rec = Some(("LAPTOP".into(), Rec::Failed(Fail::Near("STUDIO-PC".into())))); g.near = Some("b".into()) }), page()),
        s("30-看屏幕-不允许", [620.0, 960.0], look(&|g| g.eye = Eye::Off(Why::Denied)), page()),
        s("31-看屏幕-选摄像头", [960.0, 760.0], look(&|_| {}), page()),
        s("32-看屏幕-被控没有摄像头", std, looks(&|g| { g.devices.clear(); g.camera = false; g.eye = Eye::Off(Why::Missing); g.host_on = false }), page()),
        s("33-看屏幕-被控主控较旧", [620.0, 960.0], looks(&|g| { g.peer = Peer::Old; g.host_on = false; g.eye = Eye::Off(Why::Idle) }), page()),
        s("17-大窗口-16台", [1400.0, 900.0], on(host(16), &many), State::default()),
    ]
}

/// 动画场景的终点画面。
fn after(name: &str) -> Option<Model> {
    let mut m = host(3);
    let h = m.host.as_mut().unwrap();
    match name {
        "22-动画-换电脑" => h.active = Some("b".into()),
        "23-动画-暂停和开关" => {
            h.paused = true;
            m.clip.on = false;
        }
        _ => return None,
    }
    Some(m)
}

struct App {
    /// 切到动画终点
    go: Arc<AtomicUsize>,
    clicks: Vec<egui::Event>,
    seen: usize,
    at: Arc<AtomicUsize>,
    scenes: Vec<Scene>,
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, _: &egui::Context, i: &mut egui::RawInput) {
        // “深浅色”菜单要点一下才出现；一帧只送一个事件
        if let Some(e) = self.clicks.pop() {
            i.events = vec![e];
        }
    }
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let n = self.at.load(SeqCst);
        ui.ctx().set_theme(if n < self.scenes.len() { egui::Theme::Dark } else { egui::Theme::Light });
        let i = n % self.scenes.len();
        let s = &mut self.scenes[i];
        if n != self.seen {
            self.seen = n;
            let menu = match &s.name[..2] {
                "24" => Some(egui::pos2(ui.max_rect().right() - 40.0, 28.0)),
                "31" => Some(egui::pos2(160.0, 308.0)),
                _ => None,
            };
            if let Some(pos) = menu {
                let e = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
                self.clicks = vec![e(false), e(true), egui::Event::PointerMoved(pos)];
            }
        }
        if self.go.load(SeqCst) == n + 1 {
            if let Some(m) = after(s.name) {
                s.model = m;
            }
        } else if after(s.name).is_some() {
            s.model = host(3);
        }
        ui.push_id(n, |ui| show(ui, &s.model, &mut s.state));
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
    }
}

unsafe extern "system" fn first(h: HWND, p: LPARAM) -> i32 {
    if IsWindowVisible(h) != 0 { *(p as *mut HWND) = h; return 0 }
    1
}

/// 让界面库读出刚画好的内容，存成文件（不含标题栏）。锁屏时也能用。
fn shot(ctx: &egui::Context, file: &str) {
    let (tx, rx) = std::sync::mpsc::channel();
    ctx.request_screenshot(move |i| {
        let _ = tx.send(i);
    });
    for _ in 0..100 {
        ctx.request_repaint();
        if let Ok(i) = rx.recv_timeout(std::time::Duration::from_millis(20)) {
            let px: Vec<u8> = i.pixels().iter().flat_map(|c| [c.r(), c.g(), c.b()]).collect();
            image::RgbImage::from_raw(i.width() as u32, i.height() as u32, px).unwrap().save(file).unwrap();
            return;
        }
    }
    eprintln!("没截到：{file}");
}

fn main() {
    joypass::win::init_dpi();
    let out = std::env::args().nth(1).expect("用法：ui-preview <输出目录> [场景编号前缀，可用逗号隔开几个]");
    let only = std::env::args().nth(2).unwrap_or_default();
    // 第三个参数选语言，按菜单里的次序从 0 数
    let l = std::env::args().nth(3).map_or(0, |s| s.parse().unwrap());
    joypass::lang::set(joypass::lang::Lang::ALL[l].0);
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 680.0])
            .with_active(false)
            .with_position([-20000.0, 100.0])
            .with_taskbar(false)
            .with_mouse_passthrough(true)
            .with_icon(egui::IconData { rgba: joypass::icon::rgba(256), width: 256, height: 256 }),
        ..Default::default()
    };
    eframe::run_native(
        joypass::lang::tr("欣越 JoyPass"),
        opts,
        Box::new(move |cc| {
            theme::setup(&cc.egui_ctx);
            let at = Arc::new(AtomicUsize::new(0));
            let list: Vec<_> = scenes().iter().map(|s| (s.name, s.size)).collect();
            let go = Arc::new(AtomicUsize::new(0));
            let g = go.clone();
            let (s, ctx, tid) = (at.clone(), cc.egui_ctx.clone(), unsafe { GetCurrentThreadId() });
            std::thread::spawn(move || unsafe {
                let ms = |n| std::thread::sleep(std::time::Duration::from_millis(n));
                ms(1200);
                let mut h: HWND = std::ptr::null_mut();
                EnumThreadWindows(tid, Some(first), &mut h as *mut HWND as LPARAM);
                // 只在最右边露出 6 个像素，不挡用户。完全在屏幕外时系统不让重画，截出来是黑的
                let right = GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN);
                SetWindowPos(h, std::ptr::null_mut(), right - 6 - 11, 0, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                ms(300);
                for n in 0..list.len() * 2 {
                    let (name, size) = list[n % list.len()];
                    if !only.split(',').any(|o| name.starts_with(o)) {
                        continue;
                    }
                    let dark = n < list.len();
                    let rgb = if dark { ([0x15, 0x19, 0x20], [0xE6, 0xE9, 0xEF]) } else { ([0xE7, 0xEA, 0xE5], [0x15, 0x18, 0x16]) };
                    joypass::win::set_caption(h as isize, dark, rgb.0, rgb.1, rgb.0);
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(size[0], size[1])));
                    s.store(n, SeqCst);
                    ctx.request_repaint();
                    ms(400);
                    if after(name).is_some() {
                        g.store(n + 1, SeqCst);
                        for k in 0..5 {
                            shot(&ctx, &format!("{out}/{name}-{}-{k}.png", if dark { "深色" } else { "浅色" }));
                        }
                        ms(300);
                    }
                    shot(&ctx, &format!("{out}/{name}-{}.png", if dark { "深色" } else { "浅色" }));
                }
                std::process::exit(0);
            });
            Ok(Box::new(App { go, clicks: Vec::new(), seen: usize::MAX, at, scenes: scenes() }))
        }),
    )
    .unwrap();
}
