//! 正式软件：把界面接到联网、钩子和托盘上。

use joypass::lang::{self, tr};
use joypass::tf;
use crate::gaze_ctl::{self, Ctl, HostLook};
use crate::theme;
use crate::view::{self, Action, ClientModel, ClipModel, HostModel, Model, State};
use eframe::egui;
use joypass::client::{Client, ClientCfg};
use joypass::clip::Hub;
use joypass::config::{computer_name, Config, Role};
use joypass::host::{Host, HostCfg};
use joypass::layout::Layout;
use joypass::net::{local_ips, new_code, normalize_code};
use joypass::protocol::{TCP_PORT, UDP_PORT};
use joypass::win::{self, clipboard::Clipboard, drag::Drag, hook::{Blocked, Hook}, inject::Injector};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

enum Running {
    Idle,
    // 字段顺序即析构顺序：先停 Master，再停钩子把控制权还给本机，再断网
    Host { _look: Arc<HostLook>, hook: Hook, host: Host },
    Client(Client),
}

pub struct App {
    cfg: Arc<Mutex<Config>>,
    run: Running,
    /// 看屏幕切换的控制器；放在 `run` 后面声明，先结束角色再停它
    ctl: Ctl,
    hub: Arc<Hub>,
    drag: Arc<Drag>,
    /// 剪贴板线程，None = 启动失败
    _clipboard: Option<Clipboard>,
    error: Option<String>,
    state: State,
    name: String,
    ips: Vec<String>,
    ips_at: Instant,
    autostart: bool,
    /// 静默启动的进度：已经过了几帧。None = 正常显示
    hiding: Option<u8>,
    admin: bool,
    /// 锁屏和 UAC 弹窗时也能被控制
    logon: bool,
    /// 正在后台改上面这个开关
    logon_job: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    /// 标题栏当前是不是深色
    caption: Option<bool>,
    quit: Arc<AtomicBool>,
    tray: Option<Tray>,
    /// 托盘里“暂时放开摄像头”现在显示的样子；None = 没有这项
    release_shown: Option<bool>,
    /// 界面刚画过“看屏幕切换”页，用来发现页面关了
    gaze_was: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, silent: bool, cfg: Config) -> App {
        theme::setup(&cc.egui_ctx);
        win::drop_raw_input();
        let quit = Arc::new(AtomicBool::new(false));
        theme::set_look(&cc.egui_ctx, cfg.look);
        theme::set_motion(win::animations_on());
        let c = cc.egui_ctx.clone();
        let dir = std::env::temp_dir().join("JoyPass").join("received");
        // 普通程序也能改这个目录，不能用管理员身份在里面写和删
        let door = win::helper::user_door();
        let hub = Hub::new_as(cfg.clipboard, dir, door.clone(), move || c.request_repaint());
        // 开机时资源管理器可能还没起来，拿不到普通身份，等一等再试
        std::thread::spawn(move || {
            for _ in 0..30 {
                if joypass::clip::clean_old(&door) {
                    break;
                }
                std::thread::sleep(Duration::from_secs(10));
            }
        });
        let clipboard = Clipboard::start(&hub);
        if let Err(e) = &clipboard {
            hub.note(tf!("剪贴板无法使用：{e}", e));
        }
        let cfg = Arc::new(Mutex::new(cfg));
        let ctl = Ctl::start(cfg.clone(), computer_name(), gaze_ctl::real_io(&cc.egui_ctx));
        let ctl_weak = ctl.inner_weak();
        let (code, addr) = {
            let c = cfg.lock().unwrap();
            (c.client_code.clone(), c.host_addr.clone())
        };
        let mut app = App {
            state: State::new(&code, &addr),
            run: Running::Idle,
            ctl,
            cfg,
            // 管理员程序和普通程序之间不能拖放，要有一个普通权限的小进程
            drag: if joypass::win::is_admin() { Drag::with_helper(hub.clone()) } else { Drag::new(hub.clone()) },
            hub,
            _clipboard: clipboard.ok(),
            error: None,
            name: computer_name(),
            ips: local_ips(),
            ips_at: Instant::now(),
            autostart: win::autostart::is_on(),
            hiding: None,
            admin: win::is_admin(),
            logon: win::logon::installed(),
            logon_job: None,
            caption: None,
            tray: tray(&cc.egui_ctx, quit.clone(), ctl_weak),
            quit,
            release_shown: None,
            gaze_was: false,
        };
        {
            let admin = app.cfg.lock().unwrap().admin;
            win::autostart::refresh(admin);
        }
        // 没有托盘图标，或还没设置过时，必须让用户看到窗口
        let ready = app.cfg.lock().unwrap().role.is_some();
        if silent && ready && app.tray.is_some() {
            if let Some(h) = hwnd(cc) {
                win::cloak(h, true);
                app.hiding = Some(0);
            }
        }
        app.save();
        app.restart(&cc.egui_ctx);
        app
    }

    fn save(&mut self) {
        self.cfg.lock().unwrap().save();
    }

    /// 按当前配置重新启动主控或被控。
    fn restart(&mut self, ctx: &egui::Context) {
        if let Running::Client(c) = std::mem::replace(&mut self.run, Running::Idle) {
            // 停止被控可能要等网络超时，不卡界面
            std::thread::spawn(move || drop(c));
        }
        self.ctl.idle();
        self.drag.leave();
        self.hub.reset();
        self.error = None;
        self.state.drag = None;
        let cfg = self.cfg.lock().unwrap().clone();
        match cfg.role {
            Some(Role::Host) => match self.start_host(cfg, ctx) {
                Ok(r) => self.run = r,
                Err(e) => self.error = Some(e),
            },
            Some(Role::Client) if normalize_code(&cfg.client_code).is_some() => {
                let c = ctx.clone();
                self.run = Running::Client(Client::start(
                    ClientCfg {
                        id: cfg.id,
                        name: computer_name(),
                        code: cfg.client_code,
                        addr: cfg.host_addr,
                        udp_port: UDP_PORT,
                        hub: Some(self.hub.clone()),
                        look: Some(self.ctl.client()),
                    },
                    win::monitors,
                    Box::new(Injector::new(self.drag.clone())),
                    move || c.request_repaint(),
                ));
            }
            _ => {}
        }
    }

    fn start_host(&self, cfg: Config, ctx: &egui::Context) -> Result<Running, String> {
        let c = ctx.clone();
        let hook = Hook::start(self.drag.clone(), move || c.request_repaint())?;
        let replies = hook.updater();
        let (up, shared, c) = (hook.updater(), self.cfg.clone(), ctx.clone());
        // 裁决的入口：钩子的 current、idle，和向钩子发请求的 Updater
        let (cur, idl, up2) = (hook.current.clone(), hook.idle.clone(), hook.updater());
        let look = Arc::new(self.ctl.host(gaze_ctl::HostHands {
            current: {
                let cur = cur.clone();
                Box::new(move || cur.lock().unwrap().clone())
            },
            mouse: {
                let idl = idl.clone();
                Box::new(move || Duration::from_millis(idl.mouse_ms() as u64))
            },
            idle: {
                Box::new(move || {
                    // 当前电脑是主控时钩子还看得到系统输入，被控时只用钩子记下的
                    let on_host = cur.lock().unwrap().pc.is_none();
                    Duration::from_millis(idl.ms(on_host) as u64)
                })
            },
            ask: {
                let u = up2.clone();
                Box::new(move |r| u.look(r))
            },
            give_up: {
                let u = up2;
                Box::new(move || u.look_end())
            },
        }));
        let look_w: Weak<HostLook> = Arc::downgrade(&look);
        // 开发测试用：只监听回环地址，不触发防火墙询问
        let ip = if std::env::var_os("JOYPASS_LOCAL").is_some() { [127, 0, 0, 1] } else { [0, 0, 0, 0] };
        let host = Host::start(
            HostCfg {
                id: cfg.id,
                name: computer_name(),
                code: cfg.host_code,
                layout: cfg.layout,
                bind: (ip, TCP_PORT).into(),
                udp_port: Some(UDP_PORT),
                hub: Some(self.hub.clone()),
                on_drag: Some(Box::new(move |from, no, id| replies.probed(Some(from), no, id))),
                // 总开关关着也给 Desk，否则被控会显示“主控版本较旧”
                look: Some(look.desk()),
            },
            win::monitors,
            move |s| {
                keep_layout(&shared, &s.layout, Config::save);
                gaze_ctl::pass(&look_w, s, |s| up.update(s));
                c.request_repaint();
            },
        )
        .map_err(|e| tf!("端口 {TCP_PORT} 无法使用：{e}", TCP_PORT, e))?;
        Ok(Running::Host { _look: look, hook, host })
    }

    fn model(&mut self) -> Model {
        // 开机时网络可能还没连上，之后也可能换网络
        if self.ips_at.elapsed() > Duration::from_secs(3) {
            self.ips = local_ips();
            self.ips_at = Instant::now();
        }
        let host = if let Running::Host { hook, host, .. } = &self.run {
            // 先取完再查主控，不同时占用两把锁
            let active = hook.active.lock().unwrap().clone();
            let blocked = hook.blocked.lock().unwrap().clone().map(|b| match b {
                Blocked::Elevated(n) => tf!("没能切换：{n} 有管理员权限。请点右侧按钮。", n),
                Blocked::Locked(n) => tf!("没能切换：{n} 锁住了鼠标。按 Ctrl+Alt+Home 切换。", n),
            });
            let (layout, online) = host.view();
            Some(HostModel {
                layout,
                online,
                active,
                blocked,
                paused: host.paused(),
                discovery_ok: host.discovery_ok,
                code: self.cfg.lock().unwrap().host_code.clone(),
                ips: self.ips.clone(),
            })
        } else {
            None
        };
        let status = if let Running::Client(c) = &self.run { Some(c.status()) } else { None };
        let cfg = self.cfg.lock().unwrap();
        let (progress, note) = self.hub.status();
        let mut m = model_of(&cfg);
        (m.clip.progress, m.clip.note) = (progress, note);
        m.name = self.name.clone();
        m.admin = self.admin;
        m.logon = self.logon;
        m.error = self.error.clone();
        m.autostart = self.autostart;
        m.host = host;
        m.client.status = status;
        m.gaze = self.ctl.model();
        m
    }

    fn apply(&mut self, a: Action, ctx: &egui::Context) {
        match a {
            Action::SetRole(r) => {
                self.cfg.lock().unwrap().role = r;
                self.save_and_restart(ctx);
            }
            Action::Clip(on) => {
                self.cfg.lock().unwrap().clipboard = on;
                self.save();
                self.hub.set_on(on);
            }
            Action::Look(l) => {
                self.cfg.lock().unwrap().look = l;
                self.save();
                theme::set_look(ctx, l);
            }
            Action::Lang(l) => {
                self.cfg.lock().unwrap().lang = l;
                self.save();
                lang::set(l);
                theme::fonts(ctx);
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(tr("欣越 JoyPass").into()));
                if let Some(t) = &self.tray {
                    t.relabel(self.release_shown);
                }
            }
            Action::Autostart(on) => {
                let admin = self.cfg.lock().unwrap().admin;
                if let Err(e) = win::autostart::set(on, admin) {
                    self.error = Some(tf!("开机启动设置失败：{e}", e));
                }
                self.autostart = win::autostart::is_on();
            }
            Action::RunAdmin(false) if win::autostart::locked() => self.error = Some(win::autostart::locked_text().into()),
            Action::RunAdmin(on) => {
                self.cfg.lock().unwrap().admin = on;
                self.save();
                win::autostart::refresh(on);
                self.autostart = win::autostart::is_on();
            }
            Action::Logon(on) => {
                if !self.admin {
                    self.error = Some(tr("请先点“以管理员身份重启”，再改这个开关").into());
                } else if self.logon_job.is_none() {
                    // 要复制程序、等服务停下，可能要好几秒
                    let ((tx, rx), c) = (std::sync::mpsc::channel(), ctx.clone());
                    self.logon_job = Some(rx);
                    self.logon = on;
                    std::thread::spawn(move || {
                        let r = win::logon::set(on);
                        match &r {
                            Ok(()) => log::info!("锁屏输入已{}", if on { "打开" } else { "关闭" }),
                            Err(e) => log::warn!("锁屏输入的开关没有改成：{e}"),
                        }
                        let _ = tx.send(r.map_err(|e| e.to_string()));
                        c.request_repaint();
                    });
                }
            }
            Action::Retry => self.restart(ctx),
            Action::NewCode => {
                self.cfg.lock().unwrap().host_code = new_code();
                self.save_and_restart(ctx);
            }
            Action::Connect { code, addr } => {
                {
                    let mut c = self.cfg.lock().unwrap();
                    c.client_code = code;
                    c.host_addr = addr;
                }
                self.save_and_restart(ctx);
            }
            Action::Admin => {
                if win::relaunch_admin() {
                    self.run = Running::Idle;
                    self.quit.store(true, SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Action::Place(..) | Action::Remove(_) | Action::Pause(_) => {
                let Running::Host { host, .. } = &self.run else { return };
                match a {
                    Action::Place(id, x, y) => host.place(&id, x, y),
                    Action::Remove(id) => host.remove(&id),
                    Action::Pause(on) => host.set_paused(on),
                    _ => {}
                }
            }
            Action::Gaze(g) => self.ctl.act(g),
        }
        ctx.request_repaint();
    }

    fn save_and_restart(&mut self, ctx: &egui::Context) {
        self.save();
        self.restart(ctx);
    }

    /// 标题栏与界面同色，深浅色变化时重设。
    fn paint_caption(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let dark = ctx.theme() == egui::Theme::Dark;
        if self.caption == Some(dark) {
            return;
        }
        if let Some(h) = hwnd(frame) {
            let t = theme::tokens(ctx);
            let rgb = |c: egui::Color32| [c.r(), c.g(), c.b()];
            win::set_caption(h, dark, rgb(t.tray), rgb(t.text), rgb(t.key_border));
            self.caption = Some(dark);
        }
    }
}

/// 布局变了就记下来，并用 `save` 存盘。
fn keep_layout(cfg: &Mutex<Config>, layout: &Layout, save: impl FnOnce(&mut Config)) {
    let mut cfg = cfg.lock().unwrap();
    if cfg.layout != *layout {
        cfg.layout = layout.clone();
        save(&mut cfg);
    }
}

/// 界面内容里来自设置的部分，其余留空。
fn model_of(cfg: &Config) -> Model {
    Model {
        clip: ClipModel { on: cfg.clipboard, progress: None, note: None },
        name: String::new(),
        admin: false,
        error: None,
        save_error: cfg.problem.clone(),
        role: cfg.role,
        look: cfg.look,
        autostart: false,
        run_admin: cfg.admin,
        logon: false,
        lang: cfg.lang,
        host: None,
        client: ClientModel { status: None, code: cfg.client_code.clone(), addr: cfg.host_addr.clone() },
        gaze: Default::default(),
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        use std::sync::mpsc::TryRecvError;
        if let Some(r) = self.logon_job.as_ref().map(|j| j.try_recv()).filter(|r| *r != Err(TryRecvError::Empty)) {
            self.logon_job = None;
            self.logon = win::logon::installed();
            if let Ok(Err(e)) = r {
                self.error = Some(tf!("锁屏输入设置失败：{e}", e));
            }
        }
        // 窗口画完第一帧总会被显示出来。静默启动时先遮住它，显示后马上隐藏，再揭开
        if let Some(n) = self.hiding {
            self.hiding = Some(n + 1);
            match n {
                0 => {}
                1 => ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false)),
                _ => {
                    if let Some(h) = hwnd(frame) {
                        win::cloak(h, false);
                    }
                    self.hiding = None;
                }
            }
            ctx.request_repaint();
        }
        // 关窗口只是收进托盘；只有托盘的“退出”才真正退出
        if ctx.input(|i| i.viewport().close_requested()) && !self.quit.load(SeqCst) && self.tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        // “暂时放开摄像头”只在摄像头开关打开时存在；窗口藏着时这里仍会跑
        if let Some(t) = &mut self.tray {
            let want = self.ctl.camera_on().then(|| self.ctl.released());
            if want != self.release_shown {
                match (self.release_shown, want) {
                    (None, Some(_)) => {
                        let _ = t.menu.insert_items(&[&t.release], 1);
                    }
                    (Some(_), None) => {
                        let _ = t.menu.remove(&t.release);
                    }
                    _ => {}
                }
                self.release_shown = want;
                t.relabel(want);
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.paint_caption(ui.ctx(), frame);
        // 边框提示用界面的强调色
        let a = theme::tokens(ui.ctx()).accent;
        self.ctl.set_accent(((a.r() as u32) << 16) | ((a.g() as u32) << 8) | a.b() as u32);
        let m = self.model();
        if let Some(a) = view::show(ui, &m, &mut self.state) {
            self.apply(a, ui.ctx());
        }
        // 页面开着：每 0.5 秒重画一次续租约；关掉时马上通知
        if self.state.gaze {
            self.ctl.drawn();
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        } else if self.gaze_was {
            self.ctl.closed();
        }
        self.gaze_was = self.state.gaze;
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        // 先叫摄像头停，后面几步可能要等几秒
        self.ctl.stop_soon();
        self.drag.shutdown();
        self.run = Running::Idle;
        // 停下之前可能又开始了一次
        self.drag.shutdown();
        // 等摄像头放掉再退出
        self.ctl.stop();
    }
}

fn hwnd(w: &impl HasWindowHandle) -> Option<isize> {
    match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

struct Tray {
    icon: TrayIcon,
    menu: Menu,
    /// 打开、日志、退出
    items: [MenuItem; 3],
    /// 摄像头开关打开时才有：“暂时放开摄像头”/“继续使用摄像头”
    release: MenuItem,
}

impl Tray {
    /// 换语言后更新文字。
    fn relabel(&self, released: Option<bool>) {
        for (i, s) in self.items.iter().zip(labels()) {
            i.set_text(s);
        }
        if let Some(r) = released {
            self.release.set_text(if r { tr("继续使用摄像头") } else { tr("暂时放开摄像头") });
        }
        let _ = self.icon.set_tooltip(Some(tooltip()));
    }
}

fn labels() -> [&'static str; 3] {
    [tr("打开设置"), tr("查看日志"), tr("退出")]
}

fn tooltip() -> String {
    format!("{} {}", tr("欣越 JoyPass"), tr("键鼠共享"))
}

fn tray(ctx: &egui::Context, quit: Arc<AtomicBool>, ctl: Weak<gaze_ctl::Inner>) -> Option<Tray> {
    let menu = Menu::new();
    let [open, log, exit] = labels().map(|s| MenuItem::new(s, true, None));
    let release = MenuItem::new(tr("暂时放开摄像头"), true, None);
    menu.append_items(&[&open, &log, &exit]).ok()?;
    let show = |c: &egui::Context| {
        c.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        c.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        c.send_viewport_cmd(egui::ViewportCommand::Focus);
        c.request_repaint();
    };
    let (c, exit_id, log_id, release_id) = (ctx.clone(), exit.id().clone(), log.id().clone(), release.id().clone());
    MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
        if e.id == exit_id {
            quit.store(true, SeqCst);
            c.send_viewport_cmd(egui::ViewportCommand::Close);
            c.request_repaint();
        } else if e.id == log_id {
            win::notepad(&joypass::logfile::path());
        } else if e.id == release_id {
            if let Some(i) = ctl.upgrade() {
                gaze_ctl::Inner::toggle(&i);
            }
            c.request_repaint();
        } else {
            show(&c);
        }
    })));
    let c = ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |e| {
        if let TrayIconEvent::Click { button: MouseButton::Left, .. } = e {
            show(&c);
        }
    }));
    let n = win::small_icon();
    let icon = TrayIconBuilder::new()
        .with_tooltip(tooltip())
        .with_menu(Box::new(menu.clone()))
        .with_menu_on_left_click(false)
        .with_icon(Icon::from_rgba(joypass::icon::rgba(n), n, n).ok()?)
        .build()
        .ok()?;
    Some(Tray { icon, menu, items: [open, log, exit], release })
}

#[cfg(test)]
mod tests {
    use super::*;
    use joypass::config::{Kind, Problem};

    #[test]
    fn changed_layout_is_saved_once() {
        let cfg = Mutex::new(Config::default());
        let mut l = Layout::default();
        l.upsert("me", "me", vec![]);
        let mut saved = Vec::new();
        for _ in 0..2 {
            keep_layout(&cfg, &l, |c| saved.push(c.layout.clone()));
        }
        assert_eq!(saved, [l], "变了就保存新布局，没变就不保存");
    }

    #[test]
    fn unsaved_settings_always_show_a_warning() {
        let mut c = Config::default();
        assert_eq!(model_of(&c).save_error, None);
        for kind in [Kind::Unread, Kind::Save] {
            c.problem = Some(Problem { kind, file: "f".into(), code: 32 });
            assert_eq!(model_of(&c).save_error, c.problem);
        }
    }
}
