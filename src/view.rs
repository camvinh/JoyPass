//! 界面绘制。只读 `Model`，把用户操作作为 `Action` 返回，不碰网络和钩子，
//! 所以正式软件、截图工具和测试用的是同一份代码。

use joypass::lang::{tr, Lang};
use joypass::tf;
use crate::gaze_view::{self, GazeAct, GazeModel};
use crate::theme::*;
use eframe::egui::{self, pos2, vec2, Align2, Pos2, Rect, ScrollArea, Sense, Shape, Stroke, Ui, UiBuilder};
use joypass::client::Status;
use joypass::clip::Progress;
use joypass::config::{Kind, Look as Skin, Problem, Role};
use joypass::layout::{self, Layout, Machine, Monitor};
use joypass::net::normalize_code;

const HEADER: f32 = 56.0;
const FOOTER: f32 = 48.0;
const SIDE: f32 = 288.0;
const GAP: f32 = 16.0;
/// 主体窄于这个宽度就改成上下排列。
const WIDE: f32 = 800.0;
const ROW: f32 = 48.0;
/// 蓝框滑动的秒数
const RING: f32 = 0.24;
const SWITCHES: f32 = 182.0;
/// 被控界面上单独的剪贴板开关
const CLIP: f32 = 130.0;
// 最后一行“看屏幕切换”高 36，下面至少留 12
const _: () = assert!(SWITCHES >= 16.0 + 116.0 + 36.0 + 12.0 && CLIP >= 74.0 + 36.0 + 12.0);
const FORM: f32 = 304.0;
/// 小窗口里两个输入框并排，“连接”按钮不用滚动就能看到
const FORM_ROW: f32 = 212.0;

pub struct Model {
    pub name: String,
    pub admin: bool,
    pub error: Option<String>,
    /// 设置没有保存
    pub save_error: Option<Problem>,
    pub role: Option<Role>,
    /// 主控已启动时才有
    pub host: Option<HostModel>,
    pub client: ClientModel,
    pub clip: ClipModel,
    pub gaze: GazeModel,
    pub look: Skin,
    pub lang: Lang,
    /// 开机时自动启动
    pub autostart: bool,
    /// 设置里的“以管理员身份运行”；`admin` 是现在有没有权限
    pub run_admin: bool,
    /// 锁屏和 UAC 弹窗时也能被控制
    pub logon: bool,
}

pub struct ClipModel {
    pub on: bool,
    pub progress: Option<Progress>,
    /// 出错提示
    pub note: Option<String>,
}

pub struct HostModel {
    pub layout: Layout,
    pub online: Vec<bool>,
    /// 正在控制哪台，None = 本机
    pub active: Option<String>,
    /// 刚才没能切换的原因
    pub blocked: Option<String>,
    pub paused: bool,
    pub discovery_ok: bool,
    pub code: String,
    pub ips: Vec<String>,
}

#[derive(Default)]
pub struct ClientModel {
    pub status: Option<Status>,
    /// 正在使用的配对码和地址
    pub code: String,
    pub addr: String,
}

#[derive(Default)]
pub struct State {
    pub code: String,
    pub addr: String,
    pub drag: Option<Drag>,
    /// “看屏幕切换”页开着
    pub gaze: bool,
    confirm: bool,
    ring: Option<Ring>,
    copied: Option<f64>,
    /// 页面是哪个角色打开的。换了角色就关掉
    gaze_role: Option<Role>,
}

impl State {
    pub fn new(code: &str, addr: &str) -> State {
        State { code: code.into(), addr: addr.into(), ..Default::default() }
    }
    #[allow(dead_code)] // 截图工具用
    pub fn confirming(mut self) -> State {
        self.confirm = true;
        self
    }
}

/// “正在控制”的蓝框。换电脑时从旧位置滑到新位置，用画布坐标，窗口缩放也不会错位。
struct Ring {
    id: String,
    from: Vec<layout::Rect>,
    /// 上一帧画在哪
    now: Vec<layout::Rect>,
    start: f64,
}

impl Ring {
    /// 当前位置和进度。两台的屏数不同时，多出的框与最后一个合并或分开。
    fn at(&self, to: &[layout::Rect], x: f32) -> Vec<layout::Rect> {
        if x >= 1.0 || self.from.is_empty() || to.is_empty() {
            return to.to_vec();
        }
        let e = GLIDE.at(x) as f64;
        let mix = |a: f64, b: f64| a + (b - a) * e;
        (0..to.len().max(self.from.len()))
            .map(|i| {
                let (a, b) = (self.from[i.min(self.from.len() - 1)], to[i.min(to.len() - 1)]);
                layout::Rect { x0: mix(a.x0, b.x0), y0: mix(a.y0, b.y0), x1: mix(a.x1, b.x1), y1: mix(a.y1, b.y1) }
            })
            .collect()
    }
}

pub struct Drag {
    id: String,
    /// 从起点累计的画布位移
    dx: f64,
    dy: f64,
    view: View,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    SetRole(Option<Role>),
    Retry,
    Admin,
    NewCode,
    Place(String, f64, f64),
    Remove(String),
    Pause(bool),
    Clip(bool),
    Look(Skin),
    Lang(Lang),
    Autostart(bool),
    RunAdmin(bool),
    Logon(bool),
    Connect { code: String, addr: String },
    Gaze(GazeAct),
}

/// 画布坐标 → 屏幕坐标。拖动时保持不变，避免画面跟着缩放。
#[derive(Clone, Copy)]
struct View {
    k: f32,
    off: egui::Vec2,
}

impl View {
    fn fit(l: &Layout, area: Rect) -> View {
        let mut b = Rect::NOTHING;
        for r in l.machines.iter().flat_map(|m| m.rects()) {
            b = b.union(Rect::from_min_max(pos2(r.x0 as f32, r.y0 as f32), pos2(r.x1 as f32, r.y1 as f32)));
        }
        if !b.is_positive() {
            return View { k: 0.1, off: area.center().to_vec2() };
        }
        let inner = area.shrink(24.0);
        let k = (inner.width() / b.width()).min(inner.height() / b.height()).clamp(0.005, 0.13);
        View { k, off: area.center().to_vec2() - b.center().to_vec2() * k }
    }
    fn rect(&self, r: layout::Rect) -> Rect {
        let p = |x: f64, y: f64| pos2(x as f32 * self.k, y as f32 * self.k) + self.off;
        Rect::from_min_max(p(r.x0, r.y0), p(r.x1, r.y1))
    }
    /// 屏幕之间留一条缝，用来画通道。屏很小时缝也跟着变小。
    fn tile(&self, r: layout::Rect) -> Rect {
        let q = self.rect(r);
        q.shrink((q.width().min(q.height()) * 0.1).min(3.0))
    }
}

pub fn show(ui: &mut Ui, m: &Model, st: &mut State) -> Option<Action> {
    let t = tokens(ui.ctx());
    let full = ui.max_rect();
    let mut p = P { ui, t };
    p.fill(full, 0, t.canvas);
    let mut act = None;

    header(&mut p, Rect::from_min_size(full.min, vec2(full.width(), HEADER)), m, &mut act);
    let mut body = Rect::from_min_max(pos2(full.left(), full.top() + HEADER), full.max);
    let blocked = m.host.as_ref().and_then(|h| h.blocked.as_deref());
    if !m.admin || blocked.is_some() {
        body.max.y -= FOOTER;
        footer(&mut p, Rect::from_min_max(pos2(full.left(), body.bottom()), full.max), m.admin, blocked, &mut act);
    }
    let pad = if full.width() - 48.0 >= WIDE { 24.0 } else { GAP };
    body = Rect::from_min_max(body.min + vec2(pad, GAP), body.max - vec2(pad, GAP));
    if let Some(e) = &m.error {
        body.min.y += banner(&mut p, body, e, Some(tr("重试")), &mut act) + GAP;
    }
    if let Some(e) = &m.save_error {
        body.min.y += banner(&mut p, body, &problem_text(e), None, &mut act) + GAP;
    }
    // 页面只在角色没变、对应的模型还在时开着
    let role_ok = match m.role {
        Some(Role::Host) => m.host.is_some(),
        // 主控停顿一下不关页面：正在记录时要能看到“记录中断了”
        Some(Role::Client) => m.client.status.is_some(),
        None => false,
    };
    if st.gaze {
        if st.gaze_role.is_none() {
            st.gaze_role = m.role;
        }
        if !role_ok || st.gaze_role != m.role {
            close_gaze(st);
        }
    }
    if st.gaze {
        let host = m.role == Some(Role::Host);
        let (a, back) = gaze_view::page(&mut p, body, host, &m.gaze);
        if back {
            close_gaze(st);
        }
        if let Some(a) = a {
            act = Some(Action::Gaze(a));
        }
    } else {
        match m.role {
            None => welcome(&mut p, body, &mut act),
            Some(Role::Host) => {
                if let Some(h) = &m.host {
                    if !h.discovery_ok {
                        let s = tr("自动查找不可用，端口被其他程序占用。请在其他电脑上手动填写本机地址。");
                        body.min.y += banner(&mut p, body, s, None, &mut act) + GAP;
                    }
                    host(&mut p, body, h, &m.clip, &m.gaze, st, &mut act);
                }
            }
            Some(Role::Client) => client(&mut p, body, m, st, &mut act),
        }
    }
    if matches!(act, Some(Action::SetRole(_) | Action::NewCode)) {
        st.confirm = false;
        st.drag = None;
    }
    if matches!(act, Some(Action::SetRole(_))) {
        close_gaze(st);
    }
    act
}

/// 关掉“看屏幕切换”页。
fn close_gaze(st: &mut State) {
    st.gaze = false;
    st.gaze_role = None;
}

/// 在 `view` 里放一段高 `height` 的内容，放不下就能滚动。滚动条画在右侧留白里。
pub(crate) fn scroll<R>(p: &mut P, view: Rect, id: &str, height: f32, f: impl FnOnce(&mut P, Rect) -> R) -> R {
    let outer = Rect::from_min_max(view.min, view.max + vec2(12.0, 0.0));
    let mut ui = p.ui.new_child(UiBuilder::new().id_salt(id).max_rect(outer));
    let t = p.t;
    ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink(false)
        .show(&mut ui, |ui| {
            let (r, _) = ui.allocate_exact_size(vec2(outer.width(), height.max(view.height())), Sense::hover());
            f(&mut P { ui, t }, Rect::from_min_max(r.min, r.max - vec2(12.0, 0.0)))
        })
        .inner
}

fn header(p: &mut P, r: Rect, m: &Model, act: &mut Option<Action>) {
    let t = p.t;
    let cy = r.center().y;
    p.fill(r, 0, t.tray);
    p.hline(r.left(), r.right(), r.bottom() - 1.0, t.hairline);
    p.fill(Rect::from_min_size(pos2(r.left() + 24.0, cy - 8.0), vec2(4.0, 16.0)), 1, t.accent);
    let mut right = r.right() - 24.0;
    let b = Rect::from_min_size(pos2(right - 32.0, cy - 16.0), vec2(32.0, 32.0));
    settings(p, b, m, act);
    right = b.left() - 8.0;
    if m.role.is_some() {
        let w = (p.width(tr("更改角色"), bold(14.0)) + 24.0).max(88.0);
        let b = Rect::from_min_size(pos2(right - w, cy - 16.0), vec2(w, 32.0));
        if p.button(b, "role", tr("更改角色"), Key::Normal, true).clicked() {
            *act = Some(Action::SetRole(None));
        }
        right = b.left() - 12.0;
        if let Some((l, s)) = badge(m) {
            right = p.badge_right(right, cy, l, &s, (r.width() * 0.36).max(160.0)) - 16.0;
        }
    }
    let x = r.left() + 40.0;
    let e = p.name_max(pos2(x, cy), Align2::LEFT_CENTER, &m.name, bold(18.0), t.text, right - x);
    let role = match m.role {
        Some(Role::Host) => tr("主控 · 键鼠插在这台电脑上"),
        Some(Role::Client) => tr("被控 · 由其他电脑控制"),
        None => "",
    };
    // 放不下时只留“主控 / 被控”，再放不下就不显示
    let x = e.right() + 12.0;
    let short = role.split(" · ").next().unwrap_or("");
    if let Some(s) = [role, short].into_iter().find(|s| x + p.width(s, ui(14.0)) <= right) {
        p.text(pos2(x, cy + 1.0), Align2::LEFT_CENTER, s, ui(14.0), t.text2);
    }
}

/// 设置按钮和它的菜单：深浅色、开机启动。
fn settings(p: &mut P, r: Rect, m: &Model, act: &mut Option<Action>) {
    let resp = p.button(r, "settings", "", Key::Normal, true);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tr("设置")));
    // 三根推子
    let (c, ink) = (r.center(), p.t.text);
    for (i, x) in [3.0, -3.0, 2.0].into_iter().enumerate() {
        let y = c.y + 5.0 * (i as f32 - 1.0);
        p.fill(Rect::from_center_size(pos2(c.x, y), vec2(15.0, 1.5)), 0, ink);
        p.fill(Rect::from_center_size(pos2(c.x + x, y), vec2(3.0, 4.5)), 0, ink);
    }
    egui::Popup::menu(&resp).align(egui::RectAlign::BOTTOM_END).width(312.0).show(|ui| {
        let small = |s: &str| egui::RichText::new(s).font(crate::theme::ui(12.0)).color(p.t.muted);
        ui.columns(2, |c| {
            c[0].label(small(tr("外观")));
            for (l, s) in [(Skin::System, tr("跟随系统")), (Skin::Light, tr("浅色")), (Skin::Dark, tr("深色"))] {
                if c[0].selectable_label(m.look == l, s).clicked() && m.look != l {
                    *act = Some(Action::Look(l));
                }
            }
            c[1].label(small(tr("语言")));
            for (l, s) in [(Lang::System, tr("跟随系统"))].into_iter().chain(Lang::ALL) {
                if c[1].selectable_label(m.lang == l, s).clicked() && m.lang != l {
                    *act = Some(Action::Lang(l));
                }
            }
        });
        ui.separator();
        let mut on = m.autostart;
        if ui.checkbox(&mut on, tr("开机自动启动")).clicked() {
            *act = Some(Action::Autostart(on));
        }
        ui.label(small(tr("启动后只留在托盘")));
        let mut on = m.run_admin;
        if ui.checkbox(&mut on, tr("以管理员身份运行")).clicked() {
            *act = Some(Action::RunAdmin(on));
        }
        ui.label(small(tr("下次启动生效。打开后能在管理员窗口上使用")));
        let mut on = m.logon;
        if ui.checkbox(&mut on, tr("锁屏和 UAC 弹窗时也能被控制")).clicked() {
            *act = Some(Action::Logon(on));
        }
        ui.label(small(tr("只用于被控电脑，会安装一个系统服务。要以管理员身份运行")));
        ui.separator();
        ui.label(small(&format!("{} {}  ·  {}", tr("欣越 JoyPass"), joypass::VERSION, tr("欣荣创 出品"))));
    });
    if !egui::Popup::is_id_open(p.ui.ctx(), egui::Popup::default_response_id(&resp)) {
        resp.on_hover_text(tr("设置"));
    }
}

fn badge(m: &Model) -> Option<(Lamp, String)> {
    match m.role? {
        Role::Host => {
            let h = m.host.as_ref()?;
            if h.paused {
                return Some((Lamp::Offline, tr("切换已暂停").into()));
            }
            let on = h.active.as_deref().and_then(|id| h.layout.index(id)).unwrap_or(0);
            Some((Lamp::Run, tf!("正在控制 {name}", name = h.layout.machines.get(on)?.name)))
        }
        Role::Client => Some(match &m.client.status {
            Some(Status::Connected(_)) => (Lamp::Run, tr("已连接").into()),
            Some(Status::Searching) => (Lamp::Offline, tr("正在查找").into()),
            Some(Status::Failed(_)) => (Lamp::Warn, tr("没有连上").into()),
            None => (Lamp::Offline, tr("未连接").into()),
        }),
    }
}

fn footer(p: &mut P, r: Rect, admin: bool, blocked: Option<&str>, act: &mut Option<Action>) {
    let t = p.t;
    p.fill(r, 0, t.tray);
    p.hline(r.left(), r.right(), r.top(), t.hairline);
    let w = (p.width(tr("以管理员身份重启"), bold(14.0)) + 24.0).max(144.0);
    let b = Rect::from_min_size(pos2(r.right() - 24.0 - w, r.center().y - 16.0), vec2(w, 32.0));
    let (s, color) = match blocked {
        Some(s) => (s, t.warn),
        None => (tr("任务管理器等管理员窗口在前台时，键鼠共享会失效。"), t.muted),
    };
    let right = if admin { r.right() - 24.0 } else { b.left() - 16.0 };
    // 一行放不下就分两行
    let w = right - r.left() - 24.0;
    let h = p.para_height(w, s, ui(12.0));
    p.para(pos2(r.left() + 24.0, r.center().y - h / 2.0), w, s, ui(12.0), color);
    if !admin && p.button(b, "admin", tr("以管理员身份重启"), Key::Normal, true).clicked() {
        *act = Some(Action::Admin);
    }
}

/// 设置没有保存的提示。
fn problem_text(p: &Problem) -> String {
    let (file, e) = (p.file.display(), std::io::Error::from_raw_os_error(p.code));
    match p.kind {
        Kind::Unread => tf!("读不到设置文件 {file}：{e}。这次的改动不会保存。请重启 JoyPass；如果还是读不到，请把这个文件改名为 config.bad，再重启并重新设置。", file, e),
        Kind::NoCopy => tf!("无法另存原来的设置 {file}：{e}。为了不丢失它，这次的改动不会保存。请排除这个问题后重启 JoyPass；或者把这个文件改名为 config.bad，再重启并重新设置。", file, e),
        Kind::Appeared => tf!("启动时没有找到的设置文件 {file} 又出现了。这次的改动不会保存，请重启 JoyPass。", file),
        Kind::Save => tf!("设置保存失败：{e}。请检查 {file} 是不是只读、磁盘是不是满了。下次改动设置时会再试。", e, file),
        Kind::Reset => tf!("设置文件有内容读不懂，已改用默认值。原来的文件另存在 {file}。请检查设置，需要时重新填写配对码。", file),
    }
}

/// 常驻的异常提示，返回高度。
fn banner(p: &mut P, body: Rect, s: &str, button: Option<&str>, act: &mut Option<Action>) -> f32 {
    let t = p.t;
    let w = body.width() - 48.0 - if button.is_some() { 96.0 } else { 16.0 };
    let th = p.para_height(w, s, ui(14.0));
    let r = Rect::from_min_size(body.min, vec2(body.width(), (th + 24.0).max(48.0)));
    p.fill(r, 4, t.warn_bg);
    p.stroke(r, 4, 1.0, t.warn);
    p.lamp(pos2(r.left() + 24.0, r.center().y), Lamp::Warn);
    p.para(pos2(r.left() + 48.0, r.center().y - th / 2.0), w, s, ui(14.0), t.text);
    if let Some(b) = button {
        let q = Rect::from_min_size(pos2(r.right() - 80.0, r.center().y - 16.0), vec2(72.0, 32.0));
        if p.button(q, "retry", b, Key::Normal, true).clicked() {
            *act = Some(Action::Retry);
        }
    }
    r.height()
}

// ---------- 首次启动 ----------

fn welcome(p: &mut P, body: Rect, act: &mut Option<Action>) {
    let t = p.t;
    let need = 64.0 + 280.0;
    scroll(p, body, "welcome", need, |p, r| {
        let w = r.width().min(720.0);
        let x = r.center().x - w / 2.0;
        // 视觉重心略高于正中
        let y = r.top() + ((r.height() - need) * 0.42).max(0.0);
        p.text(pos2(x, y + 12.0), Align2::LEFT_CENTER, tr("键盘和鼠标插在这台电脑上吗？"), bold(24.0), t.text);
        let s = tr("只有一台电脑选“是”，其余电脑都选“否”。以后可以更改。");
        p.text(pos2(x, y + 42.0), Align2::LEFT_CENTER, s, ui(14.0), t.text2);
        let cw = (w - GAP) / 2.0;
        for (i, title, sub, btn, role) in [
            (0, tr("主控"), tr("键鼠插在这里，由它控制其他电脑。"), tr("是，用它控制其他电脑"), Role::Host),
            (1, tr("被控"), tr("没有键鼠，或者想让别的电脑控制它。"), tr("否，让它被控制"), Role::Client),
        ] {
            let c = Rect::from_min_size(pos2(x + i as f32 * (cw + GAP), y + 64.0), vec2(cw, 280.0));
            p.card(c);
            let v = Rect::from_min_size(c.min + vec2(16.0, 16.0), vec2(cw - 32.0, 132.0));
            p.well(v);
            computer(p, v.center() - vec2(0.0, if i == 0 { 20.0 } else { 6.0 }), i == 0, i == 0);
            p.text(pos2(v.left(), v.bottom() + 24.0), Align2::LEFT_CENTER, title, bold(18.0), t.text);
            p.text_max(pos2(v.left(), v.bottom() + 48.0), Align2::LEFT_CENTER, sub, ui(12.0), t.muted, v.width());
            let b = Rect::from_min_size(pos2(v.left(), c.bottom() - 56.0), vec2(v.width(), 40.0));
            let key = if i == 0 { Key::Primary } else { Key::Normal };
            if p.button(b, title, btn, key, true).clicked() {
                *act = Some(Action::SetRole(Some(role)));
            }
        }
    });
}

/// 电脑示意图：`on` 高亮，`kb` 带键鼠。
fn computer(p: &P, c: Pos2, on: bool, kb: bool) {
    let t = p.t;
    let r = Rect::from_center_size(c, vec2(72.0, 46.0));
    p.key_face(r, t.keycap, t.key_border, t.key_top, true);
    if on {
        p.stroke(r, 4, 2.0, t.accent);
    }
    let col = if on { t.accent } else { t.ctl_border };
    p.fill(Rect::from_center_size(c + vec2(0.0, 27.0), vec2(4.0, 8.0)), 0, col);
    p.fill(Rect::from_center_size(c + vec2(0.0, 32.0), vec2(28.0, 2.0)), 0, col);
    if !kb {
        return;
    }
    let k = Rect::from_center_size(c + vec2(-8.0, 48.0), vec2(56.0, 18.0));
    p.key_face(k, t.keycap, col, t.key_top, true);
    for i in 0..16 {
        let at = vec2(5.0 + 6.0 * (i % 8) as f32, 5.0 + 5.0 * (i / 8) as f32);
        p.fill(Rect::from_min_size(k.min + at, vec2(4.0, 3.0)), 0, col);
    }
    let m = Rect::from_center_size(c + vec2(32.0, 48.0), vec2(12.0, 18.0));
    p.fill(m, 6, t.keycap);
    p.stroke(m, 6, 1.0, col);
    p.fill(Rect::from_center_size(m.center() - vec2(0.0, 4.0), vec2(1.0, 5.0)), 0, col);
}

// ---------- 主控 ----------

fn host(p: &mut P, body: Rect, h: &HostModel, c: &ClipModel, g: &GazeModel, st: &mut State, act: &mut Option<Action>) {
    let n = h.layout.machines.len();
    let code = code_height(h, st);
    let list = GAP + ROW * n.max(2) as f32;
    let split = |r: Rect, y: f32, h: f32| Rect::from_min_size(pos2(r.left(), y), vec2(r.width(), h));

    if body.width() >= WIDE {
        let left = Rect::from_min_max(body.min, pos2(body.right() - SIDE - GAP, body.bottom()));
        layout_card(p, left, h, st, act);
        let side = Rect::from_min_max(pos2(body.right() - SIDE, body.top()), body.max);
        // 高度够时三张卡片顶满整列，电脑多了只在列表内部滚动；不够时整列滚动
        let room = side.height() - code - SWITCHES - 2.0 * GAP;
        let list = if room >= GAP + ROW * 2.0 { room } else { list };
        scroll(p, side, "side", code + list + SWITCHES + 2.0 * GAP, |p, r| {
            code_card(p, split(r, r.top(), code), h, st, act);
            list_card(p, split(r, r.top() + code + GAP, list), h, act);
            switch_card(p, split(r, r.top() + code + list + 2.0 * GAP, SWITCHES), h, c, g, st, act);
        });
    } else {
        // 小窗口：布局在上，下面左边是配对码和开关，右边是电脑列表
        let top = (body.height() - 24.0).clamp(280.0, 400.0);
        let low = list.max(code + SWITCHES + GAP);
        scroll(p, body, "narrow", top + GAP + low, |p, r| {
            layout_card(p, split(r, r.top(), top), h, st, act);
            let y = r.top() + top + GAP;
            let w = (r.width() - GAP) / 2.0;
            let (a, b) = (Rect::from_min_size(pos2(r.left(), y), vec2(w, low)), Rect::from_min_size(pos2(r.left() + w + GAP, y), vec2(w, low)));
            code_card(p, split(a, y, code), h, st, act);
            switch_card(p, split(a, y + code + GAP, SWITCHES), h, c, g, st, act);
            list_card(p, b, h, act);
        });
    }
}

fn layout_card(p: &mut P, r: Rect, h: &HostModel, st: &mut State, act: &mut Option<Action>) {
    let t = p.t;
    p.card(r);
    let (x0, x1, cy) = (r.left() + 16.0, r.right() - 16.0, r.top() + 28.0);
    let e = p.text(pos2(x0, cy), Align2::LEFT_CENTER, tr("屏幕布局"), bold(18.0), t.text);
    if h.layout.machines.len() > 1 {
        let s = tr("拖动其他电脑，摆成实际的位置");
        p.text_max(pos2(x1, cy + 1.0), Align2::RIGHT_CENTER, s, ui(12.0), t.muted, x1 - e.right() - 16.0);
    }
    let area = Rect::from_min_max(pos2(x0, r.top() + 52.0), pos2(x1, r.bottom() - 44.0));
    p.well(area);
    canvas(p, area, h, st, act);

    let y = r.bottom() - 22.0;
    p.fill(Rect::from_min_size(pos2(x0, y - 2.0), vec2(24.0, 4.0)), 1, t.run);
    let e = p.text(pos2(x0 + 32.0, y), Align2::LEFT_CENTER, tr("鼠标可以从这条边过去"), ui(12.0), t.muted);
    let keys = ["Ctrl", "Alt", "Home"];
    let mut kx = x1 - 8.0 - keys.map(|s| p.width(s, num(12.0)) + 16.0).iter().sum::<f32>();
    let left = p.text(pos2(kx - 8.0, y), Align2::RIGHT_CENTER, tr("拉回本机"), ui(12.0), t.muted).left();
    for s in keys {
        kx = p.keycap_small(kx, y, s) + 4.0;
    }
    // 窄时省略：画布上的蓝框自己写着“正在控制”
    if left - e.right() < 24.0 + 28.0 + p.width(tr("正在控制的电脑"), ui(12.0)) + 16.0 {
        return;
    }
    let k = Rect::from_min_size(pos2(e.right() + 24.0, y - 6.0), vec2(20.0, 12.0));
    p.fill(k, 2, t.accent_soft);
    p.stroke(k, 2, 2.0, t.accent);
    p.text(pos2(k.right() + 8.0, y), Align2::LEFT_CENTER, tr("正在控制的电脑"), ui(12.0), t.muted);
}

fn canvas(p: &mut P, area: Rect, h: &HostModel, st: &mut State, act: &mut Option<Action>) {
    let t = p.t;
    let l = &h.layout;
    let mut ui = p.ui.new_child(UiBuilder::new().id_salt("canvas").max_rect(area));
    ui.shrink_clip_rect(area);
    let bg = ui.interact(area, ui.scope_id().with("drag"), Sense::click_and_drag());
    let p = &mut P { ui: &mut ui, t };

    let mut g = 32.0;
    while g < area.width().max(area.height()) {
        if g < area.width() - 1.0 {
            p.fill(Rect::from_min_size(pos2(area.left() + g, area.top() + 2.0), vec2(1.0, area.height() - 3.0)), 0, t.grid);
        }
        if g < area.height() - 1.0 {
            p.hline(area.left() + 1.0, area.right() - 1.0, area.top() + g, t.grid);
        }
        g += 32.0;
    }

    let view = st.drag.as_ref().map_or_else(|| View::fit(l, area), |d| d.view);
    let hit = |at: Option<Pos2>| {
        let at = at?;
        (0..l.machines.len()).rev().find(|i| l.machines[*i].rects().iter().any(|r| view.rect(*r).contains(at)))
    };
    if bg.drag_started() {
        let at = p.ui.input(|i| i.pointer.press_origin());
        st.drag = hit(at).filter(|i| *i > 0).map(|i| Drag { id: l.machines[i].id.clone(), dx: 0.0, dy: 0.0, view });
    }
    let mut shown = l.clone();
    let mut moving = None;
    if let Some(d) = &mut st.drag {
        let delta = bg.drag_delta();
        d.dx += (delta.x / d.view.k) as f64;
        d.dy += (delta.y / d.view.k) as f64;
        moving = l.index(&d.id);
        if let Some(i) = moving {
            shown.machines[i].ox += d.dx;
            shown.machines[i].oy += d.dy;
        }
        if bg.drag_stopped() {
            if let Some(i) = moving {
                let m = &shown.machines[i];
                *act = Some(Action::Place(m.id.clone(), m.ox, m.oy));
            }
        }
        // 松手，或者按下状态已丢失（例如切走窗口）
        if !bg.dragged() {
            st.drag = None;
        }
    }

    let reach = l.reachable(|i| h.online[i]);
    let active = h.active.as_deref().and_then(|a| l.index(a)).unwrap_or(0);
    let look = |i: usize| Look { host: i == 0, online: h.online[i], active: active == i, moving: moving == Some(i) };
    let faces = |p: &mut P, i: usize| shown.machines[i].rects().iter().for_each(|r| face(p, view.tile(*r), look(i)));
    let (ring, arrived) = ring(p, &shown.machines[active], &mut st.ring);
    let glow = |p: &mut P| {
        for r in &ring {
            p.fill(view.tile(*r), 4, t.accent_soft);
            p.stroke(view.tile(*r), 4, 2.0, t.accent);
        }
    };
    let labels = |p: &mut P, i: usize| {
        let m = &shown.machines[i];
        m.monitors.iter().for_each(|mo| label(p, view.tile(m.rect(mo)), m, mo, look(i), arrived));
    };
    let rest = || (0..l.machines.len()).filter(|i| moving != Some(*i));
    rest().for_each(|i| faces(p, i));
    if moving != Some(active) {
        glow(p);
    }
    rest().for_each(|i| labels(p, i));
    if let Some(i) = moving {
        for r in l.machines[i].rects() {
            p.dashed(view.tile(r), 1.0, t.key_border);
        }
        let mut target = shown.clone();
        target.snap(i, true);
        for r in target.machines[i].rects() {
            let q = view.tile(r);
            p.fill(q, 4, t.accent_soft);
            p.dashed(q, 1.5, t.accent);
            if q.width() >= 90.0 {
                p.text(q.center_bottom() - vec2(0.0, 14.0), Align2::CENTER_CENTER, tr("松手放在这里"), bold(12.0), t.accent);
            }
        }
        faces(p, i);
        if i == active {
            glow(p);
        }
        labels(p, i);
        p.ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        return;
    }
    // 暂停时通道向中间收拢
    let open = p.tween("seams", !h.paused as u8 as f32, 0.2, GLIDE);
    if open > 0.0 {
        for (i, a) in l.machines.iter().enumerate() {
            for (j, b) in l.machines.iter().enumerate().skip(i + 1) {
                if reach[i] && reach[j] {
                    for a in a.rects() {
                        for b in b.rects() {
                            seam(p, &view, a, b, open);
                        }
                    }
                }
            }
        }
    }
    if l.machines.len() == 1 {
        let at = area.center_bottom() - vec2(0.0, 24.0);
        p.text(at, Align2::CENTER_CENTER, tr("其他电脑连上后会出现在这里"), ui14(), t.text2);
    }
    if let Some(i) = hit(bg.hover_pos()) {
        if i > 0 {
            p.ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
        // 屏画得太小、写不下字时，悬停看完整信息
        let m = &l.machines[i];
        if m.monitors.iter().any(|mo| !fits(view.tile(m.rect(mo)))) {
            bg.on_hover_ui_at_pointer(|ui| {
                ui.label(egui::RichText::new(&m.name).font(bold(14.0)));
                for mo in &m.monitors {
                    ui.label(egui::RichText::new(format!("{}  {}×{}", tf!("屏 {n}", n = mo.name), mo.w, mo.h)).small());
                }
                if !h.online[i] {
                    ui.label(egui::RichText::new(tr("离线")).small());
                }
            });
        }
    }
}

fn ui14() -> egui::FontId {
    ui(14.0)
}

#[derive(Clone, Copy)]
struct Look {
    host: bool,
    online: bool,
    active: bool,
    moving: bool,
}

/// 够不够写下名字、分辨率和状态三行。
fn fits(q: Rect) -> bool {
    q.height() >= 76.0 && q.width() >= 104.0
}

/// 蓝框现在该画在哪，以及走完了多少。
fn ring(p: &P, m: &Machine, st: &mut Option<Ring>) -> (Vec<layout::Rect>, f32) {
    let (ctx, to) = (p.ui.ctx(), m.rects());
    let time = ctx.input(|i| i.time);
    let r = st.get_or_insert_with(|| Ring { id: m.id.clone(), from: to.clone(), now: to.clone(), start: f64::MIN });
    if r.id != m.id {
        // 滑到一半又换了目标，就从当前位置接着走
        *r = Ring { id: m.id.clone(), from: r.now.clone(), now: Vec::new(), start: time };
    }
    let x = progress(ctx, r.start, RING);
    let now = r.at(&to, x);
    if x >= 1.0 {
        // 记下停住的位置，作为下一次的起点
        r.from = to;
    }
    r.now = now.clone();
    (now, x)
}

fn face(p: &P, q: Rect, k: Look) {
    let t = p.t;
    if k.online {
        let (fill, edge) = if k.moving { (t.keycap_hover, t.accent) } else { (t.keycap, t.key_border) };
        p.key_face(q, fill, edge, t.key_top, true);
    } else {
        p.fill(q, 4, t.tray);
        p.dashed(q, 1.0, if k.moving { t.accent } else { t.ctl_border });
    }
}

/// 屏上的文字。`arrived`：蓝框到达的进度，“正在控制”随它显现。
fn label(p: &mut P, q: Rect, m: &Machine, mo: &Monitor, k: Look, arrived: f32) {
    let t = p.t;
    let accent = t.accent.gamma_multiply(arrived);
    let ink = if k.online { t.text } else { t.text2 };
    if !fits(q) {
        // 小屏只写名字，再小就只画方块，悬停可看详情
        if q.height() >= 18.0 && q.width() >= 40.0 {
            let c = q.center();
            let s = match k {
                Look { online: false, .. } => tr("离线"),
                Look { active: true, .. } if mo.primary => tr("正在控制"),
                Look { host: true, .. } => tr("本机"),
                _ => "",
            };
            let two = q.height() >= 40.0 && !s.is_empty();
            let at = if two { c - vec2(0.0, 8.0) } else { c };
            p.name_max(at, Align2::CENTER_CENTER, &m.name, bold(12.0), ink, q.width() - 12.0);
            if two {
                let col = if k.active { accent } else { t.muted };
                p.text_max(c + vec2(0.0, 9.0), Align2::CENTER_CENTER, s, ui(12.0), col, q.width() - 8.0);
            }
        }
        return;
    }
    let max = q.width() - 24.0;
    let own = if k.host && mo.primary { p.width(tr("本机"), ui(12.0)) + 8.0 } else { 0.0 };
    let e = p.name_max(q.min + vec2(12.0, 18.0), Align2::LEFT_CENTER, &m.name, bold(14.0), ink, max - own);
    if own > 0.0 {
        p.text(pos2(e.right() + 8.0, e.center().y), Align2::LEFT_CENTER, tr("本机"), ui(12.0), t.muted);
    }
    let mut at = q.min + vec2(12.0, 38.0);
    if m.monitors.len() > 1 {
        at.x = p.text(at, Align2::LEFT_CENTER, &tf!("屏 {n}", n = mo.name), ui(12.0), t.muted).right() + 8.0;
    }
    let size = format!("{}×{}", mo.w, mo.h);
    p.text_max(at, Align2::LEFT_CENTER, &size, num(12.0), t.muted, q.right() - 12.0 - at.x);
    let y = q.bottom() - 17.0;
    if !k.online {
        p.lamp(pos2(q.left() + 20.0, y), Lamp::Offline);
        p.text(pos2(q.left() + 34.0, y), Align2::LEFT_CENTER, tr("离线"), ui(12.0), t.muted);
    } else if k.active && mo.primary {
        let o = pos2(q.left() + 13.0, y - 6.5);
        // 光标箭头。拆成两个三角形，因为凹多边形不能直接填充
        for tri in [[vec2(0.0, 0.0), vec2(9.0, 9.0), vec2(3.8, 9.2)], [vec2(0.0, 0.0), vec2(3.8, 9.2), vec2(0.0, 12.8)]] {
            p.ui.painter().add(Shape::convex_polygon(tri.map(|v| o + v).to_vec(), accent, Stroke::NONE));
        }
        p.text(pos2(q.left() + 28.0, y), Align2::LEFT_CENTER, tr("正在控制"), bold(12.0), accent);
    }
}

/// 两块屏的公共边：鼠标能过去的地方。
fn seam(p: &P, v: &View, a: layout::Rect, b: layout::Rect, open: f32) {
    let Some((from, to)) = a.shared_edge(&b) else { return };
    let r = v.rect(layout::Rect { x0: from.0, y0: from.1, x1: to.0, y1: to.1 });
    let across = r.width() > r.height();
    let len = if across { r.width() } else { r.height() };
    let end = (len * 0.1).min(6.0);
    let end = end + (len / 2.0 - end) * (1.0 - open);
    let r = if across {
        Rect::from_min_max(pos2(r.left() + end, r.center().y - 2.0), pos2(r.right() - end, r.center().y + 2.0))
    } else {
        Rect::from_min_max(pos2(r.center().x - 2.0, r.top() + end), pos2(r.center().x + 2.0, r.bottom() - end))
    };
    p.fill(r, 1, p.t.run);
}

fn code_height(h: &HostModel, st: &State) -> f32 {
    let extra = 20.0 * h.ips.len().saturating_sub(1) as f32;
    extra + if st.confirm { 212.0 } else { 204.0 }
}

fn code_card(p: &mut P, r: Rect, h: &HostModel, st: &mut State, act: &mut Option<Action>) {
    let t = p.t;
    p.card(r);
    let (x, w) = (r.left() + 16.0, r.width() - 32.0);
    let mut y = r.top() + 16.0;
    p.text(pos2(x, y + 12.0), Align2::LEFT_CENTER, tr("配对码"), bold(18.0), t.text);
    y += 36.0;
    let code = Rect::from_min_size(pos2(x, y), vec2(w, 48.0));
    p.well(code);
    p.text(code.center(), Align2::CENTER_CENTER, &h.code, numb(18.0), t.text);
    y += 56.0;
    let half = vec2(w / 2.0 - 4.0, 32.0);
    let second = x + w / 2.0 + 4.0;
    if st.confirm {
        p.lamp(pos2(x + 8.0, y + 10.0), Lamp::Warn);
        p.text(pos2(x + 24.0, y + 10.0), Align2::LEFT_CENTER, tr("更换后，所有电脑都要重新输入。"), ui(12.0), t.text);
        y += 28.0;
        if p.button(Rect::from_min_size(pos2(x, y), half), "code-yes", tr("确定更换"), Key::Danger, true).clicked() {
            *act = Some(Action::NewCode);
        }
        if p.button(Rect::from_min_size(pos2(second, y), half), "code-no", tr("取消"), Key::Normal, true).clicked() {
            st.confirm = false;
        }
    } else {
        let now = p.ui.input(|i| i.time);
        let copied = st.copied.is_some_and(|at| now - at < 2.0);
        let label = if copied { tr("已复制") } else { tr("复制") };
        if p.button(Rect::from_min_size(pos2(x, y), half), "copy", label, Key::Normal, true).clicked() {
            p.ui.ctx().copy_text(h.code.clone());
            st.copied = Some(now);
            p.ui.ctx().request_repaint_after(std::time::Duration::from_millis(2050));
        }
        if p.button(Rect::from_min_size(pos2(second, y), half), "code-new", tr("更换"), Key::Normal, true).clicked() {
            st.confirm = true;
        }
        let s = tr("在其他电脑上选“否”，再输入这个配对码。");
        p.text_max(pos2(x, y + 52.0), Align2::LEFT_CENTER, s, ui(12.0), t.muted, w);
    }
    let y = r.bottom() - 22.0 - 20.0 * h.ips.len().saturating_sub(1) as f32;
    p.text(pos2(x, y), Align2::LEFT_CENTER, tr("本机地址"), ui(12.0), t.muted);
    if h.ips.is_empty() {
        p.text(pos2(x + w, y), Align2::RIGHT_CENTER, tr("没有连接网络"), ui(12.0), t.warn);
    }
    for (i, ip) in h.ips.iter().enumerate() {
        p.text(pos2(x + w, y + 20.0 * i as f32), Align2::RIGHT_CENTER, ip, num(14.0), t.text2);
    }
}

fn list_card(p: &mut P, r: Rect, h: &HostModel, act: &mut Option<Action>) {
    let t = p.t;
    p.card(r);
    let n = h.layout.machines.len();
    let inner = Rect::from_min_max(r.min + vec2(16.0, 8.0), r.max - vec2(16.0, 8.0));
    let row = (inner.height() / n.max(3) as f32).clamp(36.0, 56.0);
    let reach = h.layout.reachable(|i| h.online[i]);
    scroll(p, inner, "list", row * n as f32, |p, q| {
        let (x, x1) = (q.left(), q.right());
        for (i, m) in h.layout.machines.iter().enumerate() {
            let y = q.top() + row * i as f32;
            let cy = y + row / 2.0;
            if i > 0 {
                p.hline(x, x1, y, t.hairline);
            }
            let left = |dy: f32| pos2(x + 24.0, cy + dy);
            if !h.online[i] {
                p.lamp(pos2(x + 8.0, cy), Lamp::Offline);
                let bw = (p.width(tr("移除"), bold(14.0)) + 24.0).max(56.0);
                let b = Rect::from_min_size(pos2(x1 - bw, cy - 16.0), vec2(bw, 32.0));
                let e = p.name_max(left(0.0), Align2::LEFT_CENTER, &m.name, bold(14.0), t.text2, b.left() - x - 24.0 - 16.0 - p.width(tr("离线"), ui(12.0)));
                p.text(pos2(e.right() + 8.0, cy), Align2::LEFT_CENTER, tr("离线"), ui(12.0), t.muted);
                if p.button(b, &format!("remove-{}", m.id), tr("移除"), Key::Normal, true).clicked() {
                    *act = Some(Action::Remove(m.id.clone()));
                }
            } else if !reach[i] {
                p.lamp(pos2(x + 8.0, cy), Lamp::Warn);
                p.name_max(left(-9.0), Align2::LEFT_CENTER, &m.name, bold(14.0), t.text, q.width() - 24.0);
                let s = tr("鼠标到不了，请贴着在线的屏");
                p.text_max(left(10.0), Align2::LEFT_CENTER, s, ui(12.0), t.warn, q.width() - 24.0);
            } else {
                p.lamp(pos2(x + 8.0, cy), Lamp::Run);
                p.name_max(left(0.0), Align2::LEFT_CENTER, &m.name, bold(14.0), t.text, q.width() - 24.0 - 16.0 - p.width(tr("本机"), ui(12.0)));
                let s = if i == 0 { tr("本机") } else { tr("在线") };
                p.text(pos2(x1, cy), Align2::RIGHT_CENTER, s, ui(12.0), t.text2);
            }
        }
        if n == 1 {
            p.text(pos2(x, q.top() + row * 1.5), Align2::LEFT_CENTER, tr("还没有其他电脑连上"), ui(12.0), t.muted);
        }
    });
}

fn switch_card(p: &mut P, r: Rect, h: &HostModel, c: &ClipModel, g: &GazeModel, st: &mut State, act: &mut Option<Action>) {
    let t = p.t;
    p.card(r);
    let (x, x1, y) = (r.left() + 16.0, r.right() - 16.0, r.top() + 16.0);
    p.text(pos2(x, y + 10.0), Align2::LEFT_CENTER, tr("暂停切换"), ui(14.0), t.text);
    let s = if h.paused { tr("已暂停，鼠标只留在本机") } else { tr("鼠标只留在本机") };
    p.roll("pause", s, pos2(x, y + 30.0), s, ui(12.0), t.muted, x1 - x - 60.0);
    let k = Rect::from_min_size(pos2(x1 - 48.0, y + 8.0), vec2(48.0, 24.0));
    if p.toggle(k, "pause", tr("暂停切换"), h.paused, true).clicked() {
        *act = Some(Action::Pause(!h.paused));
    }
    p.hline(x, x1, y + 52.0, t.hairline);
    clip_row(p, x, x1, y + 52.0 + 6.0, c, act);
    p.hline(x, x1, y + 110.0, t.hairline);
    if gaze_view::row(p, x, x1, y + 116.0, true, true, g) {
        st.gaze = true;
        st.gaze_role = Some(Role::Host);
    }
}

fn clip_row(p: &mut P, x: f32, x1: f32, y: f32, c: &ClipModel, act: &mut Option<Action>) {
    let t = p.t;
    p.text(pos2(x, y + 10.0), Align2::LEFT_CENTER, tr("共用剪贴板和拖动"), ui(14.0), t.text);
    let (key, s, col) = match (&c.progress, &c.note) {
        _ if !c.on => ("off", tr("内容只留在本机").to_string(), t.muted),
        (Some(g), _) => ("busy", tf!("正在接收 {n}%  {name}", n = g.done * 100 / g.total.max(1), name = g.name), t.text2),
        (_, Some(n)) => ("note", n.clone(), t.warn),
        _ => ("on", tr("复制、拖动都能到其他电脑").to_string(), t.muted),
    };
    p.roll("clip", key, pos2(x, y + 30.0), &s, ui(12.0), col, x1 - x - 60.0);
    if c.on && (c.progress.is_some() || c.note.is_some()) {
        let r = Rect::from_min_max(pos2(x, y + 20.0), pos2(x1 - 60.0, y + 40.0));
        p.ui.interact(r, p.ui.scope_id().with("clip-note"), Sense::hover()).on_hover_text(s);
    }
    let k = Rect::from_min_size(pos2(x1 - 48.0, y + 8.0), vec2(48.0, 24.0));
    if p.toggle(k, "clip", tr("共用剪贴板和拖动"), c.on, true).clicked() {
        *act = Some(Action::Clip(!c.on));
    }
}

// ---------- 被控 ----------

fn client(p: &mut P, body: Rect, m: &Model, st: &mut State, act: &mut Option<Action>) {
    let (title, text) = match &m.client.status {
        Some(Status::Connected(h)) => (tf!("已连接到 {h}", h), tf!("在 {h} 上拖动屏幕，设置这台电脑的位置。", h)),
        Some(Status::Searching) => (
            tr("正在查找主控电脑").into(),
            tr("请确认主控已打开本软件，且两台电脑在同一局域网。一直找不到时，请填写主控地址。").into(),
        ),
        Some(Status::Failed(e)) => (tr("没有连上，正在重试").into(), tf!("{e}。", e)),
        None => (tr("输入配对码，连接主控").into(), tr("配对码显示在主控电脑的窗口上。").into()),
    };
    let wide = body.width() >= WIDE;
    let w = body.width() - if wide { SIDE + GAP } else { 0.0 };
    let status = 24.0 + 48.0 + p.para_height(w - 48.0, &text, ui(14.0)) + 24.0;
    let need = if wide { (FORM + GAP + CLIP).max(status) } else { status + 2.0 * GAP + FORM_ROW + CLIP };
    scroll(p, body, "client", need, |p, r| {
        let (a, b) = if wide {
            (Rect::from_min_size(r.min, vec2(w, r.height())), Rect::from_min_size(pos2(r.right() - SIDE, r.top()), vec2(SIDE, FORM)))
        } else {
            let a = Rect::from_min_size(r.min, vec2(w, status));
            (a, Rect::from_min_size(pos2(r.left(), a.bottom() + GAP), vec2(w, FORM_ROW)))
        };
        let t = p.t;
        p.card(a);
        let x = a.left() + 24.0;
        p.text_max(pos2(x, a.top() + 40.0), Align2::LEFT_CENTER, &title, bold(24.0), t.text, w - 48.0);
        p.para(pos2(x, a.top() + 72.0), w - 48.0, &text, ui(14.0), t.text2);
        let v = Rect::from_min_max(pos2(x, a.top() + status), a.max - vec2(24.0, 24.0));
        if v.height() >= 180.0 {
            link(p, v, m);
        }
        form(p, b, m, st, act);
        let c = Rect::from_min_size(b.left_bottom() + vec2(0.0, GAP), vec2(b.width(), CLIP));
        p.card(c);
        clip_row(p, c.left() + 16.0, c.right() - 16.0, c.top() + 16.0, &m.clip, act);
        p.hline(c.left() + 16.0, c.right() - 16.0, c.top() + 68.0, t.hairline);
        let linked = matches!(m.client.status, Some(Status::Connected(_)));
        if gaze_view::row(p, c.left() + 16.0, c.right() - 16.0, c.top() + 74.0, false, linked, &m.gaze) {
            st.gaze = true;
            st.gaze_role = Some(Role::Client);
        }
    });
}

/// 连接示意图。
fn link(p: &P, v: Rect, m: &Model) {
    let t = p.t;
    p.well(v);
    let cy = v.center().y - 28.0;
    let arm = (v.width() * 0.22).max(88.0);
    let (a, b) = (pos2(v.left() + arm, cy), pos2(v.right() - arm, cy));
    let (l0, l1) = (a.x + 52.0, b.x - 52.0);
    let (name, sub) = match &m.client.status {
        Some(Status::Connected(h)) => (h.as_str(), tr("主控")),
        Some(Status::Searching) => (tr("主控电脑"), tr("正在查找")),
        _ => (tr("主控电脑"), tr("未连接")),
    };
    let on = matches!(m.client.status, Some(Status::Connected(_)));
    if on {
        p.fill(Rect::from_min_max(pos2(l0, cy - 2.0), pos2(l1, cy + 2.0)), 1, t.run);
    } else {
        let mid = (l0 + l1) / 2.0;
        let bad = matches!(m.client.status, Some(Status::Failed(_)));
        let gap = if bad { 20.0 } else { 0.0 };
        for (u, w) in [(l0, mid - gap), (mid + gap, l1)] {
            p.ui.painter().extend(Shape::dashed_line(&[pos2(u, cy), pos2(w, cy)], Stroke::new(2.0, t.ctl_border), 6.0, 4.0));
        }
        if bad {
            p.lamp(pos2(mid, cy), Lamp::Warn);
        }
    }
    computer(p, a, on, true);
    computer(p, b, false, false);
    for (c, n, s) in [(a, name, sub), (b, m.name.as_str(), tr("本机"))] {
        p.text_max(c + vec2(0.0, 80.0), Align2::CENTER_CENTER, n, bold(14.0), t.text, 2.0 * arm - 16.0);
        p.text(c + vec2(0.0, 100.0), Align2::CENTER_CENTER, s, ui(12.0), t.muted);
    }
}

fn form(p: &mut P, r: Rect, m: &Model, st: &mut State, act: &mut Option<Action>) {
    let t = p.t;
    p.card(r);
    let (x, w, y) = (r.left() + 16.0, r.width() - 32.0, r.top() + 16.0);
    p.text(pos2(x, y + 12.0), Align2::LEFT_CENTER, tr("连接设置"), bold(18.0), t.text);
    let field = |y: f32| Rect::from_min_size(pos2(x, y), vec2(w, 40.0));
    let half = (w - GAP) / 2.0;
    let row = r.height() < FORM;
    let (first, second) = if row {
        let at = |x: f32| Rect::from_min_size(pos2(x, y + 64.0), vec2(half, 40.0));
        (at(x), at(x + half + GAP))
    } else {
        (field(y + 64.0), field(y + 140.0))
    };
    p.text(pos2(x, y + 48.0), Align2::LEFT_CENTER, tr("配对码"), ui(14.0), t.text);
    let a = p.input(first, "code", tr("配对码"), &mut st.code, "XXXX-XXXX-XXXX-XXXX", true);
    p.text(pos2(second.left(), second.top() - 16.0), Align2::LEFT_CENTER, tr("主控地址"), ui(14.0), t.text);
    let b = p.input(second, "addr", tr("主控地址"), &mut st.addr, tr("留空则自动查找"), true);
    let enter = (a.lost_focus() || b.lost_focus()) && p.ui.input(|i| i.key_pressed(egui::Key::Enter));

    let code = normalize_code(&st.code);
    let addr = st.addr.trim().to_string();
    let fresh = m.client.status.is_none() || code.as_deref() != Some(&m.client.code) || addr != m.client.addr;
    let ok = code.is_some() && fresh;
    let go = p.button(field(r.bottom() - 84.0), "connect", tr("连接"), Key::Primary, ok).clicked();
    let (s, col) = if code.is_none() && !st.code.trim().is_empty() {
        (tr("配对码是 16 位字母和数字。"), t.warn)
    } else if code.is_none() {
        (tr("配对码显示在主控电脑的窗口上"), t.muted)
    } else if !fresh {
        (tr("修改配对码或地址后可重新连接"), t.muted)
    } else {
        ("", t.muted)
    };
    p.text(pos2(x, r.bottom() - 24.0), Align2::LEFT_CENTER, s, ui(12.0), col);
    if let (true, Some(code)) = (ok && (go || enter), code) {
        st.code = code.clone();
        *act = Some(Action::Connect { code, addr });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Context, Event, PointerButton, RawInput, Theme};

    fn mon(w: i32, h: i32) -> Vec<Monitor> {
        vec![Monitor { name: "1".into(), x: 0, y: 0, w, h, scale: 1.0, primary: true }]
    }

    fn host_model(n: usize) -> Model {
        let mut layout = Layout::default();
        for i in 0..n {
            layout.upsert(&format!("m{i}"), &format!("PC-{i}"), mon(1920, 1080));
        }
        Model {
            name: "PC-0".into(),
            admin: false,
            error: None,
            save_error: None,
            role: Some(Role::Host),
            host: Some(HostModel {
                online: vec![true; n],
                layout,
                active: None,
                blocked: None,
                paused: false,
                discovery_ok: true,
                code: "7K2M-9QXD-4HTA-W8PN".into(),
                ips: vec!["192.168.1.20".into()],
            }),
            client: ClientModel::default(),
            clip: ClipModel { on: true, progress: None, note: None },
            gaze: GazeModel::default(),
            look: Skin::System,
            autostart: false,
            run_admin: true,
            logon: false,
            lang: Lang::Hans,
        }
    }

    struct Rig {
        ctx: Context,
        size: egui::Vec2,
        time: f64,
        st: State,
    }

    impl Rig {
        fn new(w: f32, h: f32) -> Rig {
            let ctx = Context::default();
            setup(&ctx);
            let mut r = Rig { ctx, size: vec2(w, h), time: 0.0, st: State::default() };
            r.frame(&host_model(1), vec![]);
            r
        }
        fn frame(&mut self, m: &Model, events: Vec<Event>) -> (Option<Action>, Vec<(String, Rect)>) {
            self.time += 0.05;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
                time: Some(self.time),
                events,
                system_theme: Some(Theme::Dark),
                ..Default::default()
            };
            let mut act = None;
            let mut out = self.ctx.run_ui(input, |ui| act = show(ui, m, &mut self.st).or(act.take()));
            out.textures_delta.clear();
            let mut texts = Vec::new();
            for s in &out.shapes {
                if let Shape::Text(t) = &s.shape {
                    let r = t.visual_bounding_rect();
                    // 只收真正看得见的
                    if s.clip_rect.expand(1.0).contains_rect(r) {
                        texts.push((t.galley.text().to_string(), r));
                    }
                }
            }
            (act, texts)
        }
        fn find(&mut self, m: &Model, s: &str) -> Pos2 {
            let (_, texts) = self.frame(m, vec![]);
            let hit = texts.iter().find(|(t, _)| t == s).unwrap_or_else(|| panic!("找不到 {s}：{texts:?}"));
            hit.1.center()
        }
        fn press(&mut self, m: &Model, at: Pos2, pressed: bool) -> Option<Action> {
            let e = Event::PointerButton { pos: at, button: PointerButton::Primary, pressed, modifiers: Default::default() };
            self.frame(m, vec![Event::PointerMoved(at), e]).0
        }
        fn click(&mut self, m: &Model, s: &str) -> Option<Action> {
            let at = self.find(m, s);
            self.frame(m, vec![Event::PointerMoved(at)]);
            self.press(m, at, true);
            self.press(m, at, false)
        }
    }

    const SIZES: [(f32, f32); 3] = [(960.0, 680.0), (620.0, 480.0), (1600.0, 1000.0)];

    #[test]
    fn roles() {
        for (w, h) in SIZES {
            let mut r = Rig::new(w, h);
            let mut m = host_model(1);
            m.role = None;
            assert_eq!(r.click(&m, "是，用它控制其他电脑"), Some(Action::SetRole(Some(Role::Host))));
            assert_eq!(r.click(&m, "否，让它被控制"), Some(Action::SetRole(Some(Role::Client))));
            assert_eq!(r.click(&m, "以管理员身份重启"), Some(Action::Admin));
            m.role = Some(Role::Host);
            assert_eq!(r.click(&m, "更改角色"), Some(Action::SetRole(None)));
            m.error = Some("端口无法使用".into());
            assert_eq!(r.click(&m, "重试"), Some(Action::Retry));
            // 两条提示同时出现，互不遮挡
            let e = Problem { kind: Kind::Unread, file: FILE.into(), code: 32 };
            let s = problem_text(&e);
            assert!(s.contains("config.bad"), "要告诉用户出路：{s}");
            m.save_error = Some(e);
            let (a, b) = (r.find(&m, "端口无法使用"), r.find(&m, &s));
            assert!((a.y - b.y).abs() >= 48.0);
            assert_eq!(r.click(&m, "重试"), Some(Action::Retry));
            m.role = None;
            r.find(&m, &s);
        }
    }

    const FILE: &str = r"C:\Users\someone.lastname\AppData\Roaming\MyComputer\config.json";

    #[test]
    fn each_problem_has_its_own_words() {
        let text = |kind| problem_text(&Problem { kind, file: FILE.into(), code: 32 });
        let all = [Kind::Unread, Kind::NoCopy, Kind::Appeared, Kind::Save, Kind::Reset].map(text);
        for (i, a) in all.iter().enumerate() {
            assert!(i == 2 || i == 4 || a.contains("(os error 32)"), "{a}");
            assert!(a.contains(FILE), "{a}");
            assert!(i >= 3 || a.contains("不会保存") && a.contains("重启 JoyPass"), "{a}");
            assert!(all[..i].iter().all(|b| a != b));
            // 只移走的话，会搬回 MyComputer 的旧设置；改名为 config.bad 才是重新开始
            assert!(i > 1 || a.contains("config.bad") && a.contains("重新设置"), "{a}");
        }
    }

    #[test]
    fn new_code_needs_confirm() {
        let mut r = Rig::new(960.0, 680.0);
        let m = host_model(2);
        assert_eq!(r.click(&m, "更换"), None);
        assert_eq!(r.click(&m, "取消"), None);
        assert_eq!(r.click(&m, "更换"), None);
        assert_eq!(r.click(&m, "确定更换"), Some(Action::NewCode));
        // 换完回到普通状态
        r.find(&m, "复制");
    }

    #[test]
    fn drag_places_machine() {
        for (w, h) in SIZES {
            let mut r = Rig::new(w, h);
            let m = host_model(2);
            let l = &m.host.as_ref().unwrap().layout;
            let area = {
                r.frame(&m, vec![]);
                // 画布内 PC-1 的位置：取第一处出现的名字（布局先于列表绘制）
                r.find(&m, "PC-1")
            };
            r.press(&m, area, true);
            let mut act = None;
            for i in 1..=10 {
                act = act.or(r.frame(&m, vec![Event::PointerMoved(area + vec2(-6.0 * i as f32, -8.0 * i as f32))]).0);
            }
            assert_eq!(act, None, "松手前不能移动");
            assert!(r.st.drag.is_some());
            let Some(Action::Place(id, x, y)) = r.press(&m, area + vec2(-60.0, -80.0), false) else { panic!("没有放下") };
            assert_eq!(id, "m1");
            let (dx, dy) = (x - l.machines[1].ox, y - l.machines[1].oy);
            assert!(dx < 0.0 && dy < 0.0 && (dy / dx - 80.0 / 60.0).abs() < 0.01, "{dx} {dy}");
            assert!(r.st.drag.is_none());
        }
    }

    #[test]
    fn host_machine_cannot_be_dragged() {
        let mut r = Rig::new(960.0, 680.0);
        let m = host_model(2);
        let (_, texts) = r.frame(&m, vec![]);
        // 标题栏也有这个名字，画布里的在其下方
        let at = texts.iter().find(|(t, q)| t == "PC-0" && q.top() > HEADER).unwrap().1.center();
        r.press(&m, at, true);
        r.frame(&m, vec![Event::PointerMoved(at + vec2(50.0, 50.0))]);
        assert!(r.st.drag.is_none());
        assert_eq!(r.press(&m, at + vec2(50.0, 50.0), false), None);
    }

    #[test]
    fn remove_offline() {
        let mut r = Rig::new(960.0, 680.0);
        let mut m = host_model(3);
        m.host.as_mut().unwrap().online[2] = false;
        assert_eq!(r.click(&m, "移除"), Some(Action::Remove("m2".into())));
    }

    #[test]
    fn clipboard_switch_works_in_both_roles() {
        let client = |mut m: Model| {
            m.role = Some(Role::Client);
            m.host = None;
            m
        };
        for (mut m, w, h) in [(host_model(2), 960.0, 680.0), (client(host_model(1)), 960.0, 680.0), (host_model(2), 620.0, 1000.0), (client(host_model(1)), 620.0, 1000.0)] {
            for on in [true, false] {
                m.clip.on = on;
                let mut r = Rig::new(w, h);
                let at = pos2(0.0, r.find(&m, "共用剪贴板和拖动").y + 10.0);
                // 开关在文字右侧，沿这一行找
                let hit = (0..w as i32 / 8).rev().find_map(|i| {
                    let at = pos2(i as f32 * 8.0, at.y);
                    r.frame(&m, vec![Event::PointerMoved(at)]);
                    r.press(&m, at, true);
                    r.press(&m, at, false)
                });
                assert_eq!(hit, Some(Action::Clip(!on)), "{w}x{h}");
            }
        }
    }

    #[test]
    fn pause_toggles_both_ways() {
        let mut r = Rig::new(960.0, 680.0);
        let mut m = host_model(2);
        for on in [false, true] {
            m.host.as_mut().unwrap().paused = on;
            let label = r.find(&m, "暂停切换");
            let at = pos2(960.0 - 24.0 - 16.0 - 24.0, label.y + 10.0);
            r.press(&m, at, true);
            assert_eq!(r.press(&m, at, false), Some(Action::Pause(!on)));
        }
    }

    #[test]
    fn connect() {
        for (w, h) in [(960.0, 680.0), (620.0, 560.0)] {
            let mut r = Rig::new(w, h);
            let mut m = host_model(1);
            m.role = Some(Role::Client);
            r.st.code = "7k2m".into();
            assert_eq!(r.click(&m, "连接"), None, "配对码不完整时不能连接");
            r.find(&m, "配对码是 16 位字母和数字。");
            r.st.code = "7k2m9qxd4htaw8pn".into();
            r.st.addr = " 192.168.1.20 ".into();
            let want = Action::Connect { code: "7K2M-9QXD-4HTA-W8PN".into(), addr: "192.168.1.20".into() };
            assert_eq!(r.click(&m, "连接"), Some(want));
            // 连上后没有改动，就不能重复点
            m.client = ClientModel { status: Some(Status::Searching), code: "7K2M-9QXD-4HTA-W8PN".into(), addr: "192.168.1.20".into() };
            assert_eq!(r.click(&m, "连接"), None);
        }
    }

    #[test]
    fn typing_then_enter_connects() {
        let mut r = Rig::new(960.0, 680.0);
        let mut m = host_model(1);
        m.role = Some(Role::Client);
        // 点输入框左侧的内边距，也要能输入
        let hint = r.find(&m, "XXXX-XXXX-XXXX-XXXX");
        let at = pos2(960.0 - 24.0 - 16.0 - 250.0, hint.y);
        r.press(&m, at, true);
        r.press(&m, at, false);
        r.frame(&m, vec![Event::Text("7k2m9qxd4htaw8pn".into())]);
        assert_eq!(r.st.code, "7k2m9qxd4htaw8pn");
        let key = Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
        let a = r.frame(&m, vec![key]).0;
        assert_eq!(a, Some(Action::Connect { code: "7K2M-9QXD-4HTA-W8PN".into(), addr: String::new() }));
    }

    #[test]
    fn many_machines_do_not_hide_controls() {
        // 16 台、离线、不可达，任何尺寸都不能崩，宽窗口里关键控件都要看得见
        for (w, h) in [(960.0, 680.0), (860.0, 480.0), (620.0, 480.0), (1600.0, 1000.0), (300.0, 200.0)] {
            for n in [1, 4, 16] {
                let mut m = host_model(n);
                let hm = m.host.as_mut().unwrap();
                for i in 1..n {
                    hm.online[i] = i % 3 != 0;
                }
                hm.discovery_ok = n != 4;
                let mut r = Rig::new(w, h);
                r.frame(&m, vec![]);
                let (_, texts) = r.frame(&m, vec![]);
                if (w, h) == (960.0, 680.0) {
                    let mut want = vec!["屏幕布局", "配对码", "复制"];
                    if n != 4 {
                        want.extend(["暂停切换", "拉回本机"]);
                    }
                    for s in want {
                        assert!(texts.iter().any(|(t, _)| t == s), "{n} 台时看不到 {s}");
                    }
                }
            }
        }
    }

    #[test]
    fn follows_windows_theme() {
        let ctx = Context::default();
        setup(&ctx);
        let mut seen = Vec::new();
        for theme in [Theme::Dark, Theme::Light, Theme::Dark] {
            let input = RawInput { system_theme: Some(theme), ..Default::default() };
            ctx.run_ui(input, |ui| seen.push(tokens(ui.ctx()).canvas)).textures_delta.clear();
        }
        assert_eq!(seen[0], seen[2]);
        assert_ne!(seen[0], seen[1]);
    }

    /// 画一帧，返回还要不要继续刷新，以及画面内容。
    fn busy(r: &mut Rig, m: &Model, dt: f64) -> (bool, String) {
        r.time += dt - 0.05;
        let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, r.size)), time: Some(r.time), system_theme: Some(Theme::Dark), ..Default::default() };
        r.time += 0.05;
        let mut out = r.ctx.run_ui(input, |ui| {
            show(ui, m, &mut r.st);
        });
        out.textures_delta.clear();
        let again = out.viewport_output.values().any(|v| v.repaint_delay.is_zero());
        // 文字只比较内容、位置和颜色，字形在贴图里的存放位置与画面无关
        let seen = out.shapes.iter().map(|s| match &s.shape {
            Shape::Text(t) => format!("{} {:?} {:?} {}", t.galley.text(), t.pos, t.galley.job.sections[0].format.color, t.opacity_factor),
            x => format!("{x:?}"),
        });
        (again, seen.collect::<Vec<_>>().join("\n"))
    }

    #[test]
    fn animations_start_settle_and_stop() {
        let still = |m: &Model| {
            let mut r = Rig::new(960.0, 680.0);
            (0..4).for_each(|_| _ = busy(&mut r, m, 0.5));
            let (again, s) = busy(&mut r, m, 0.5);
            assert!(!again, "静止时不能一直刷新");
            s
        };
        let a = host_model(3);
        let (mut paused, mut moved, mut off) = (host_model(3), host_model(3), host_model(3));
        paused.host.as_mut().unwrap().paused = true;
        moved.host.as_mut().unwrap().active = Some("m1".into());
        off.clip.on = !off.clip.on;
        for (name, b) in [("暂停", paused), ("换电脑", moved), ("开关", off)] {
            for (from, to) in [(&a, &b), (&b, &a)] {
                let mut r = Rig::new(960.0, 680.0);
                (0..4).for_each(|_| _ = busy(&mut r, from, 0.5));
                let start = busy(&mut r, to, 0.016);
                assert!(start.0, "{name} 没有动画");
                let mid = busy(&mut r, to, 0.08);
                assert!(mid.0 && mid.1 != start.1 && mid.1 != still(to), "{name} 中途应在变化");
                busy(&mut r, to, 0.3);
                let end = busy(&mut r, to, 0.3);
                assert!(!end.0, "{name} 走完后要停止刷新");
                let want = still(to);
                let at = end.1.bytes().zip(want.bytes()).position(|(a, b)| a != b);
                let near = |s: &str| at.map(|i| String::from_utf8_lossy(&s.as_bytes()[i.saturating_sub(300)..(i + 80).min(s.len())]).into_owned());
                assert!(end.1 == want, "{name} 的终点要和静止画面一样：\n{:?}\n{:?}", near(&end.1), near(&want));
            }
        }
    }

    #[test]
    fn ring_follows_a_second_change_midway() {
        let mut r = Rig::new(960.0, 680.0);
        let mut m = host_model(3);
        busy(&mut r, &m, 0.5);
        m.host.as_mut().unwrap().active = Some("m1".into());
        busy(&mut r, &m, 0.016);
        busy(&mut r, &m, 0.08);
        let before = r.st.ring.as_ref().unwrap().now[0];
        let l = m.host.as_ref().unwrap().layout.clone();
        m.host.as_mut().unwrap().active = Some("m2".into());
        busy(&mut r, &m, 0.001);
        let after = r.st.ring.as_ref().unwrap().now[0];
        let gap = (before.x0 - after.x0).hypot(before.y0 - after.y0);
        let full = (l.machines[0].rects()[0].x0 - before.x0).hypot(l.machines[0].rects()[0].y0 - before.y0);
        assert!(full > 10.0, "应该已经滑出一段");
        assert!(gap < full * 0.2 + 1.0, "中途换目标不能跳回起点：差 {gap}，已走 {full}");
    }

    #[test]
    fn settings_menu_works_everywhere() {
        let mut first = host_model(1);
        (first.role, first.host) = (None, None);
        let mut client = host_model(1);
        (client.role, client.host) = (Some(Role::Client), None);
        for m in [host_model(2), first, client] {
            for (w, h) in SIZES {
                let on = Model { autostart: true, ..host_model(1) };
                let off = Model { run_admin: false, logon: true, ..host_model(1) };
                for (m, s, want) in [
                    (&m, "浅色", Action::Look(Skin::Light)),
                    (&m, "深色", Action::Look(Skin::Dark)),
                    (&m, "开机自动启动", Action::Autostart(true)),
                    (&on, "开机自动启动", Action::Autostart(false)),
                    (&m, "以管理员身份运行", Action::RunAdmin(false)),
                    (&off, "以管理员身份运行", Action::RunAdmin(true)),
                    (&m, "锁屏和 UAC 弹窗时也能被控制", Action::Logon(true)),
                    (&off, "锁屏和 UAC 弹窗时也能被控制", Action::Logon(false)),
                ] {
                    let mut r = Rig::new(w, h);
                    r.frame(m, vec![]);
                    let at = pos2(w - 24.0 - 16.0, HEADER / 2.0);
                    r.press(m, at, true);
                    r.press(m, at, false);
                    r.frame(m, vec![]);
                    assert_eq!(r.click(m, s), Some(want), "{w}x{h}");
                }
            }
        }
    }

    // ---------- 看屏幕切换页 ----------

    use crate::gaze_view::{How, Row};
    use joypass::gaze::judge::{Fail, Rec};
    use joypass::gaze::link::Peer;
    use joypass::gaze::{Eye, Why};

    fn gaze_model() -> GazeModel {
        GazeModel {
            switch: false,
            secs: 2.0,
            camera: true,
            released: false,
            devices: vec![("c0".into(), "集成摄像头".into()), ("c1".into(), "USB 摄像头".into())],
            device: "c0".into(),
            eye: Eye::Own { off: 0.1 },
            looking: "PC-0".into(),
            listing: false,
            rec: None,
            near: None,
            note: None,
            stopped: None,
            rows: (0..3)
                .map(|i| Row { id: format!("m{i}"), name: format!("PC-{i}"), how: How::Missing, recorded: false, full: false })
                .collect(),
            peer: Peer::Ready,
            host_on: true,
            moved: false,
        }
    }

    fn client_model(mut m: Model) -> Model {
        m.role = Some(Role::Client);
        m.host = None;
        m.client.status = Some(Status::Connected("PC-0".into()));
        m
    }

    /// 第 n 个文字（按从上到下）的中间。
    fn nth(r: &mut Rig, m: &Model, s: &str, n: usize) -> Pos2 {
        let (_, texts) = r.frame(m, vec![]);
        let mut v: Vec<Pos2> = texts.iter().filter(|(t, _)| t == s).map(|(_, q)| q.center()).collect();
        v.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap());
        v.get(n).copied().unwrap_or_else(|| panic!("找不到第 {n} 个 {s}"))
    }

    /// 点一下某个位置，返回这一下的动作。
    fn hit(r: &mut Rig, m: &Model, at: Pos2) -> Option<Action> {
        r.frame(m, vec![Event::PointerMoved(at)]);
        r.press(m, at, true);
        r.press(m, at, false)
    }

    /// 点第 n 个同名文字，返回这一下的动作。
    fn hit_at(r: &mut Rig, m: &Model, s: &str, n: usize) -> Option<Action> {
        let at = nth(r, m, s, n);
        hit(r, m, at)
    }

    #[test]
    fn page_opens_and_closes_in_both_roles() {
        for (w, h) in [(960.0, 1000.0), (620.0, 1400.0)] {
            // 主控：从开关卡片进入，返回后回到布局
            let mut m = host_model(3);
            m.gaze = gaze_model();
            let mut r = Rig::new(w, h);
            r.find(&m, "已关闭");
            m.gaze.switch = true;
            r.frame(&m, vec![]);
            r.time += 1.0;
            r.find(&m, "已打开");
            m.gaze.switch = false;
            r.frame(&m, vec![]);
            r.time += 1.0;
            r.click(&m, "设置");
            assert!(r.st.gaze, "主控进不去看屏幕切换页：{w}x{h}");
            r.find(&m, "每台电脑怎么判断");
            r.click(&m, "返回");
            assert!(!r.st.gaze);
            r.find(&m, "屏幕布局");
            // 换了角色就关掉，不留半个页面
            r.click(&m, "设置");
            assert!(r.st.gaze);
            m.role = None;
            m.host = None;
            r.frame(&m, vec![]);
            assert!(!r.st.gaze);
            r.find(&m, "键盘和鼠标插在这台电脑上吗？");
            // 直接从主控换成被控，模型都在，也要关掉
            m.role = Some(Role::Host);
            m.host = host_model(3).host;
            r.frame(&m, vec![]);
            r.click(&m, "设置");
            assert!(r.st.gaze);
            m.role = Some(Role::Client);
            m.host = None;
            m.client.status = Some(Status::Connected("PC-0".into()));
            r.frame(&m, vec![]);
            assert!(!r.st.gaze, "换了角色，页面要关掉");

            // 被控：从剪贴板卡片进入
            let mut c = client_model(host_model(2));
            c.gaze = gaze_model();
            let mut r = Rig::new(w, h);
            r.find(&c, "已打开");
            c.gaze.host_on = false;
            r.frame(&c, vec![]);
            r.time += 1.0;
            r.find(&c, "已关闭");
            c.gaze.host_on = true;
            r.frame(&c, vec![]);
            r.time += 1.0;
            r.click(&c, "设置");
            assert!(r.st.gaze, "被控进不去看屏幕切换页：{w}x{h}");
            r.find(&c, "每台电脑怎么判断");
            r.click(&c, "返回");
            assert!(!r.st.gaze);
            r.find(&c, "连接设置");
            r.click(&c, "设置");
            assert!(r.st.gaze);
            // 主控停顿、断线重连时留着，才看得到“记录中断了”
            for st in [Status::Failed("主控暂时没有响应".into()), Status::Searching] {
                c.client.status = Some(st);
                r.frame(&c, vec![]);
                assert!(r.st.gaze);
            }
            c.client.status = None;
            r.frame(&c, vec![]);
            assert!(!r.st.gaze, "断开后页面要关掉");
        }
    }

    #[test]
    fn switches_and_seconds() {
        let mut m = host_model(3);
        m.gaze = gaze_model();
        m.gaze.camera = false;
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        let right = 960.0 - 24.0 - 16.0 - 24.0;
        // 总开关
        let y = r.find(&m, "看着哪台，就切到哪台").y;
        assert_eq!(hit(&mut r, &m, pos2(right, y)), Some(Action::Gaze(GazeAct::Switch(true))));
        // 摄像头开关
        let y = r.find(&m, "用这台电脑的摄像头").y;
        assert_eq!(hit(&mut r, &m, pos2(right, y)), Some(Action::Gaze(GazeAct::Camera(true))));
        // 2.0 点 + → 2.5
        m.gaze.secs = 2.0;
        r.find(&m, "2.0 秒");
        assert_eq!(r.click(&m, "+"), Some(Action::Gaze(GazeAct::Secs(2.5))));
        // 配置里是 2.3 这类值时，按一次后落到合法值
        m.gaze.secs = 2.3;
        r.find(&m, "2.5 秒");
        assert_eq!(r.click(&m, "+"), Some(Action::Gaze(GazeAct::Secs(3.0))));
        // 0.0 点 − 和 5.0 点 + 没有动作
        m.gaze.secs = 0.0;
        r.find(&m, "0.0 秒");
        assert_eq!(r.click(&m, "−"), None);
        m.gaze.secs = 5.0;
        assert_eq!(r.click(&m, "+"), None);
        m.gaze.secs = 0.5;
        assert_eq!(r.click(&m, "−"), Some(Action::Gaze(GazeAct::Secs(0.0))));
        // 超出范围的值先修正再显示
        m.gaze.secs = 99.0;
        r.find(&m, "5.0 秒");
        m.gaze.secs = -3.0;
        r.find(&m, "0.0 秒");
        m.gaze.secs = f32::NAN;
        r.find(&m, "2.0 秒");
    }

    #[test]
    fn client_page_has_no_master_switch() {
        let mut m = client_model(host_model(2));
        m.gaze = gaze_model();
        m.gaze.host_on = false;
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        let (_, texts) = r.frame(&m, vec![]);
        assert!(texts.iter().all(|(t, _)| t != "看着哪台，就切到哪台" && t != "看多久后切换"), "被控不该有主控的开关");
        assert!(texts.iter().any(|(t, _)| t == "请先在主控上打开看屏幕切换"), "主控没打开时要写明");
        m.gaze.peer = Peer::Old;
        let (_, texts) = r.frame(&m, vec![]);
        assert!(texts.iter().any(|(t, _)| t == "主控版本较旧，不支持看屏幕切换"), "主控旧时要写明");
        assert_eq!(r.click(&m, "记录"), None, "主控旧时不能记录");
    }

    #[test]
    fn record_buttons() {
        let mut m = host_model(3);
        m.gaze = gaze_model();
        m.gaze.rows = vec![
            Row { id: "m0".into(), name: "PC-0".into(), how: How::Missing, recorded: false, full: false },
            Row { id: "m1".into(), name: "PC-1".into(), how: How::Recorded, recorded: true, full: false },
            Row { id: "m2".into(), name: "PC-2".into(), how: How::Recorded, recorded: true, full: true },
        ];
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        // 三种判断方式各有文字，而且跟着各自的电脑
        r.find(&m, "还没有记录");
        m.gaze.rows[0].how = How::Camera;
        m.gaze.rows[1].how = How::Recorded;
        let (_, texts) = r.frame(&m, vec![]);
        let on_row = |name: &str, how: &str| {
            texts.iter().any(|(t, q)| t == how && texts.iter().any(|(n, y)| n == name && (y.center().y - q.center().y).abs() < 4.0))
        };
        assert!(on_row("PC-0", "自己的摄像头"), "PC-0 用自己的摄像头");
        assert!(on_row("PC-1", "已记录方向"), "PC-1 已记录方向");
        // 没方向的只有“记录”
        assert_eq!(r.click(&m, "记录"), Some(Action::Gaze(GazeAct::Record { id: "m0".into(), add: false })));
        let (_, texts) = r.frame(&m, vec![]);
        assert_eq!(texts.iter().filter(|(t, _)| t == "记录").count(), 1);
        assert_eq!(texts.iter().filter(|(t, _)| t == "重录").count(), 2);
        // 有方向的：“重录”和“再加一块屏”
        assert_eq!(r.click(&m, "重录"), Some(Action::Gaze(GazeAct::Record { id: "m1".into(), add: false })));
        assert_eq!(hit_at(&mut r, &m, "再加一块屏", 0), Some(Action::Gaze(GazeAct::Record { id: "m1".into(), add: true })));
        // full 时“再加一块屏”不可点
        assert_eq!(hit_at(&mut r, &m, "再加一块屏", 1), None);
        // 换了摄像头时“再加一块屏”不可点，“重录”仍可点
        m.gaze.moved = true;
        assert_eq!(hit_at(&mut r, &m, "再加一块屏", 0), None);
        assert_eq!(r.click(&m, "重录"), Some(Action::Gaze(GazeAct::Record { id: "m1".into(), add: false })));
    }

    #[test]
    fn recording_blocks_other_buttons() {
        let mut m = host_model(3);
        m.gaze = gaze_model();
        m.gaze.rows[1].recorded = true;
        m.gaze.rows[1].how = How::Recorded;
        m.gaze.rec = Some(("PC-1".into(), Rec::Hold));
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        r.find(&m, "正在记录，请看着 PC-1 的屏幕不动");
        assert_eq!(r.click(&m, "取消"), Some(Action::Gaze(GazeAct::Cancel)));
        // 其余按钮都不能点
        assert_eq!(r.click(&m, "记录"), None);
        assert_eq!(r.click(&m, "重录"), None);
        assert_eq!(hit_at(&mut r, &m, "再加一块屏", 0), None);
        assert_eq!(r.click(&m, "+"), None);
        assert_eq!(r.click(&m, "−"), None);
        assert_eq!(r.click(&m, "集成摄像头"), None);
        r.frame(&m, vec![]);
        assert!(r.frame(&m, vec![]).1.iter().all(|(t, _)| t != "USB 摄像头"), "记录时不能选摄像头");
        let right = 960.0 - 24.0 - 16.0 - 24.0;
        let y = r.find(&m, "看着哪台，就切到哪台").y;
        assert_eq!(hit(&mut r, &m, pos2(right, y)), None);
        assert!(hints(&mut r, &m, pos2(right, y)).contains(&"正在记录，请先取消".to_string()));
        // 让摄像头停，任何时候都要能点
        let y = r.find(&m, "用这台电脑的摄像头").y;
        assert_eq!(hit(&mut r, &m, pos2(right, y)), Some(Action::Gaze(GazeAct::Camera(false))));
        let y = r.find(&m, "暂时放开摄像头").y;
        assert_eq!(hit(&mut r, &m, pos2(right, y)), Some(Action::Gaze(GazeAct::Hold(true))));
        // Done、Failed 不算正在记录：显示结果，按钮恢复
        for (rec, text) in [
            (Rec::Done(vec![(1.0, 2.0)]), "PC-1：记录好了"),
            (Rec::Failed(Fail::Moving), "PC-1：头动得太多。请看着屏幕不动，再录一次。"),
        ] {
            m.gaze.rec = Some(("PC-1".into(), rec.clone()));
            r.find(&m, text);
            assert!(r.frame(&m, vec![]).1.iter().all(|(t, _)| t != "取消"), "记录完了就没有取消");
            r.time += 1.0; // 卡片刚变时不接受点击
            assert_eq!(r.click(&m, "重录"), Some(Action::Gaze(GazeAct::Record { id: "m1".into(), add: false })), "{rec:?}");
        }
        // 记录的电脑不在列表里也不能崩
        m.gaze.rec = Some(("不见了的电脑".into(), Rec::Wait));
        r.find(&m, "现在请看着 不见了的电脑 的屏幕，听到提示音后保持不动，响两声再看回来");
    }

    /// 和另一台太接近：旁边有按钮，可以清掉那台的旧方向
    #[test]
    fn a_direction_in_the_way_can_be_cleared() {
        for (w, h) in SIZES {
            let mut r = Rig::new(w, h);
            r.st.gaze = true;
            let mut m = host_model(3);
            m.gaze = gaze_model();
            m.gaze.rec = Some(("PC-1".into(), Rec::Failed(Fail::Near("PC-2".into()))));
            m.gaze.near = Some("m2".into());
            assert_eq!(r.click(&m, "清除方向"), Some(Action::Gaze(GazeAct::Clear("m2".into()))));
            // 别的失败原因没有这个按钮
            m.gaze.rec = Some(("PC-1".into(), Rec::Failed(Fail::Moving)));
            assert!(r.frame(&m, vec![]).1.iter().all(|(t, _)| t != "清除方向"));
        }
    }

    /// 双击“清除方向”或“取消”：内容移动了，第二下不能落到别的开关上
    #[test]
    fn a_double_click_does_not_hit_what_moved_there() {
        for w in [620.0, 960.0, 1600.0] {
            for clear in [true, false] {
                let mut r = Rig::new(w, 1400.0);
                r.st.gaze = true;
                let mut m = host_model(3);
                m.gaze = gaze_model();
                m.gaze.rec = Some(("PC-1".into(), if clear { Rec::Failed(Fail::Near("PC-2".into())) } else { Rec::Hold }));
                m.gaze.near = clear.then(|| "m2".into());
                let at = r.find(&m, if clear { "清除方向" } else { "取消" });
                assert!(hit(&mut r, &m, at).is_some());
                (m.gaze.rec, m.gaze.near) = (None, None);
                m.gaze.note = clear.then(|| crate::gaze_view::Note::Cleared("PC-2".into()));
                assert_eq!(hit(&mut r, &m, at), None, "{w} {clear}");
                // 过一会儿就能点了
                r.time += 1.0;
                assert!(r.click(&m, "+").is_some());
            }
        }
    }

    #[test]
    fn camera_off_explains_why() {
        let cases = [
            (Why::Missing, "没有找到摄像头。可以让旁边有摄像头的电脑代为判断。"),
            (Why::Disabled, "没有打开摄像头。"),
            (Why::Busy, "摄像头正被别的软件使用，会自动重试。"),
            (Why::Denied, "Windows 不允许使用摄像头。请在“设置 > 隐私和安全性 > 摄像头”里允许桌面应用。"),
            (Why::Slow, "画面处理太慢，已停用摄像头。过一会儿会自动再试，也可以换一个摄像头。"),
            (Why::Released, "已暂时放开摄像头。"),
            (Why::Idle, "正在打开摄像头…"),
        ];
        for (why, text) in cases {
            let mut m = host_model(3);
            m.gaze = gaze_model();
            m.gaze.camera = why != Why::Disabled;
            m.gaze.eye = Eye::Off(why);
            let mut r = Rig::new(960.0, 1000.0);
            r.st.gaze = true;
            r.find(&m, text);
            // 没有画面时“记录”不可点
            assert_eq!(r.click(&m, "记录"), None, "{why:?}");
        }
        // 摄像头开关关着时“记录”不可点
        let mut m = host_model(3);
        m.gaze = gaze_model();
        m.gaze.camera = false;
        m.gaze.eye = Eye::Own { off: 0.0 };
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        assert_eq!(r.click(&m, "记录"), None);
        // 被控连上了主控，但主控没打开总开关
        let mut m = client_model(host_model(2));
        m.gaze = gaze_model();
        m.gaze.host_on = false;
        m.gaze.eye = Eye::Off(Why::Idle);
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        r.find(&m, "请先在主控上打开看屏幕切换");
        // 总开关关着也能录，所以不能把它说成摄像头没开的原因
        r.find(&m, "正在打开摄像头…");
        m.gaze.peer = Peer::Offline;
        r.find(&m, "正在等主控回应…");
        // 还在查找时不说“没有摄像头”
        m.gaze.devices.clear();
        r.find(&m, "没有摄像头");
        m.gaze.listing = true;
        r.find(&m, "正在查找摄像头…");
    }

    #[test]
    fn unknown_pc_has_no_row() {
        let mut m = host_model(1);
        m.gaze = gaze_model();
        m.gaze.rows = vec![Row { id: "m0".into(), name: "PC-0".into(), how: How::Camera, recorded: false, full: false }];
        m.gaze.eye = Eye::Other { pc: "ghost".into() };
        m.gaze.looking = "鬼".into();
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        r.find(&m, "没在看任何一台");
        let (_, texts) = r.frame(&m, vec![]);
        assert!(texts.iter().all(|(t, _)| !t.contains("鬼")), "不在列表里的电脑不该显示");
    }

    #[test]
    fn many_pcs_scroll() {
        let mut m = host_model(16);
        m.gaze = gaze_model();
        m.gaze.rows = (0..16)
            .map(|i| Row { id: format!("m{i}"), name: format!("PC-{i}"), how: How::Missing, recorded: false, full: false })
            .collect();
        let mut r = Rig::new(960.0, 680.0);
        r.st.gaze = true;
        r.frame(&m, vec![]);
        // 把鼠标放到页面上，滚到底
        let at = pos2(480.0, 340.0);
        for _ in 0..30 {
            r.frame(&m, vec![Event::PointerMoved(at), Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: vec2(0.0, -8.0), phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown, modifiers: Default::default() }]);
        }
        let (_, texts) = r.frame(&m, vec![]);
        let name = texts.iter().find(|(t, _)| t == "PC-15").unwrap_or_else(|| panic!("滚不到最后一行：{}", texts.len()));
        let rec = texts
            .iter()
            .find(|(t, q)| t == "记录" && (q.center().y - name.1.center().y).abs() < 4.0)
            .expect("最后一行没有记录按钮");
        assert_eq!(hit(&mut r, &m, rec.1.center()), Some(Action::Gaze(GazeAct::Record { id: "m15".into(), add: false })));
    }

    #[test]
    fn recording_failures_explain() {
        let cases = [
            (Fail::FewFaces, "没看清你的脸。请把摄像头朝向自己一些，再录一次。"),
            (Fail::FewFrames, "电脑太忙，没看够。请等它空一些，再录一次。"),
            (Fail::Moving, "头动得太多。请看着屏幕不动，再录一次。"),
            (Fail::Near("PC-0".into()), "这个方向和 PC-0 太接近，分不开。搬动过屏幕时，请先清除 PC-0 的方向；没有搬动过，请把两块屏幕分开些，再录一次。"),
            (Fail::NearSelf, "这个方向和本机太接近。请先记录本机，或把屏幕分开些，再录这台。"),
            (Fail::Apart, "两次看的方向差得太多。请两次都看着同一块屏幕，再录一次。"),
        ];
        for (fail, text) in cases {
            let mut m = host_model(3);
            m.gaze = gaze_model();
            m.gaze.rec = Some(("PC-1".into(), Rec::Failed(fail)));
            let mut r = Rig::new(960.0, 1000.0);
            r.st.gaze = true;
            r.find(&m, &format!("PC-1：{text}"));
        }
        // 中途断了也要说
        let mut m = host_model(3);
        m.gaze = gaze_model();
        m.gaze.stopped = Some("PC-1".into());
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        r.find(&m, "PC-1：记录中断了，请再录一次。");
    }

    #[test]
    fn device_and_other_buttons() {
        let mut m = host_model(3);
        m.gaze = gaze_model();
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        // 选摄像头：点开按钮，再点列表里的名字
        r.click(&m, "集成摄像头");
        r.frame(&m, vec![]);
        assert_eq!(r.click(&m, "USB 摄像头"), Some(Action::Gaze(GazeAct::Device("c1".into()))));
        // 暂时放开摄像头
        let right = 960.0 - 24.0 - 16.0 - 24.0;
        let y = r.find(&m, "暂时放开摄像头").y;
        assert_eq!(hit(&mut r, &m, pos2(right, y)), Some(Action::Gaze(GazeAct::Hold(true))));
        // 开源许可在页尾
        assert_eq!(r.click(&m, "开源许可"), Some(Action::Gaze(GazeAct::Licenses)));
    }

    #[test]
    fn now_shows_what_the_camera_sees() {
        let cases = [
            (Eye::Own { off: 0.1 }, "PC-0", "现在：在看 PC-0"),
            (Eye::Own { off: 0.0 }, "", "现在：在看 本机"),
            (Eye::Other { pc: "m1".into() }, "PC-1", "现在：在看 PC-1"),
            (Eye::Other { pc: "m1".into() }, "", "现在：在看 PC-1"),
            (Eye::Nobody, "", "没看到人"),
            (Eye::Away, "", "没在看任何一台"),
            (Eye::Recording, "", "正在记录"),
        ];
        for (eye, looking, text) in cases {
            let mut m = host_model(3);
            m.gaze = gaze_model();
            m.gaze.eye = eye;
            m.gaze.looking = looking.into();
            let mut r = Rig::new(960.0, 1000.0);
            r.st.gaze = true;
            r.find(&m, text);
        }
    }

    #[test]
    fn moved_camera_asks_to_record_again() {
        let mut m = host_model(3);
        m.gaze = gaze_model();
        m.gaze.moved = true;
        m.gaze.rows[0].recorded = true;
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        r.find(&m, "换了摄像头，请重录。");
        r.find(&m, "有几块屏时，每块都要录，包括主屏。");
        r.find(&m, "搬动屏幕或摄像头后，请重录。");
        // 旧方向不可用：“再加一块屏”不可点
        assert_eq!(hit_at(&mut r, &m, "再加一块屏", 0), None);
    }

    #[test]
    fn weird_names_do_not_break_the_page() {
        let mut m = host_model(3);
        m.gaze = gaze_model();
        m.gaze.rows = vec![
            Row { id: "a".into(), name: String::new(), how: How::Camera, recorded: false, full: false },
            Row { id: "b".into(), name: "{}".into(), how: How::Missing, recorded: false, full: false },
            Row { id: "c".into(), name: format!("{}😀😀😀😀😀", "一台名字特别特别长的电脑".repeat(6)), how: How::Missing, recorded: false, full: false },
        ];
        m.gaze.devices = vec![("c0".into(), String::new()), ("c1".into(), "很长的摄像头名字很长的摄像头名字很长的摄像头名字".into())];
        m.gaze.device = "c1".into();
        m.gaze.rec = Some(("{}".into(), Rec::Wait));
        let mut r = Rig::new(620.0, 1400.0);
        r.st.gaze = true;
        let (_, texts) = r.frame(&m, vec![]);
        // 花括号不当作占位符
        assert!(texts.iter().any(|(t, _)| t == "{}"), "{texts:?}");
        assert!(texts.iter().any(|(t, _)| t.contains("现在请看着 {} 的屏幕")), "记录里的名字不当占位符");
        // 太长的名字加省略号，不超出页面
        let long = texts.iter().find(|(t, _)| t.contains('…')).expect("长名字要省略");
        assert!(long.1.right() <= 620.0 - 16.0, "{} 超出页面", long.0);
    }

    /// 鼠标停在 `at` 时多出来的文字。
    fn hints(r: &mut Rig, m: &Model, at: Pos2) -> Vec<String> {
        let names = |v: Vec<(String, Rect)>| v.into_iter().map(|x| x.0).collect::<Vec<_>>();
        r.frame(m, vec![Event::PointerMoved(pos2(2.0, 200.0))]);
        r.time += 1.0;
        let mut old = names(r.frame(m, vec![]).1);
        r.frame(m, vec![Event::PointerMoved(at)]);
        let mut now = Vec::new();
        for _ in 0..12 {
            r.time += 0.1;
            now = names(r.frame(m, vec![]).1);
        }
        // 同一句话页面上本来就有时，多出来的那份也算
        now.retain(|s| match old.iter().position(|o| o == s) {
            Some(i) => {
                old.remove(i);
                false
            }
            None => true,
        });
        now
    }

    #[test]
    fn disabled_buttons_say_why() {
        let mut m = host_model(3);
        m.gaze = gaze_model();
        m.gaze.camera = false;
        m.gaze.eye = Eye::Own { off: 0.0 };
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        let mut why = |m: &Model, s: &str| {
            let at = r.find(m, s);
            hints(&mut r, m, at)
        };
        let has = |v: Vec<String>, s: &str| assert!(v.contains(&s.to_string()), "{s}：{v:?}");
        has(why(&m, "记录"), "没有打开摄像头。");
        m.gaze.camera = true;
        m.gaze.eye = Eye::Off(Why::Idle);
        has(why(&m, "记录"), "正在打开摄像头…");
        m.gaze.eye = Eye::Nobody;
        m.gaze.rows[0].recorded = true;
        m.gaze.rows[0].full = true;
        has(why(&m, "再加一块屏"), "每台电脑最多 4 块屏");
        m.gaze.rows[0].full = false;
        m.gaze.moved = true;
        has(why(&m, "再加一块屏"), "换了摄像头，请重录。");
    }

    #[test]
    fn page_does_not_keep_repainting() {
        let mut m = host_model(3);
        m.gaze = gaze_model();
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        (0..4).for_each(|_| _ = busy(&mut r, &m, 0.5));
        let (again, _) = busy(&mut r, &m, 0.5);
        assert!(!again, "看屏幕切换页不该一直刷新");
    }

    fn wheel(r: &mut Rig, m: &Model, n: usize) {
        let at = pos2(r.size.x / 2.0, r.size.y / 2.0);
        for _ in 0..n {
            r.frame(m, vec![Event::PointerMoved(at), Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: vec2(0.0, -8.0), phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown, modifiers: Default::default() }]);
        }
    }

    #[test]
    fn recording_is_always_in_view() {
        // 真实的窗口大小，电脑再多、滚到哪里，指示和“取消”都看得见
        for (w, h) in [(960.0, 680.0), (620.0, 480.0)] {
            for n in [2, 16] {
                let mut m = host_model(n);
                m.gaze = gaze_model();
                m.gaze.rows = (0..n)
                    .map(|i| Row { id: format!("m{i}"), name: format!("PC-{i}"), how: How::Missing, recorded: false, full: false })
                    .collect();
                m.gaze.rec = Some(("PC-1".into(), Rec::Hold));
                let mut r = Rig::new(w, h);
                r.st.gaze = true;
                for _ in 0..2 {
                    r.find(&m, "正在记录，请看着 PC-1 的屏幕不动");
                    assert_eq!(r.click(&m, "取消"), Some(Action::Gaze(GazeAct::Cancel)));
                    wheel(&mut r, &m, 40);
                }
                // 滚到底，最后一个按钮完整可点
                assert_eq!(r.click(&m, "开源许可"), Some(Action::Gaze(GazeAct::Licenses)));
            }
        }
    }

    #[test]
    fn tab_scrolls_to_the_button() {
        let mut m = host_model(16);
        m.gaze = gaze_model();
        m.gaze.rows = (0..16)
            .map(|i| Row { id: format!("m{i}"), name: format!("PC-{i}"), how: How::Missing, recorded: false, full: false })
            .collect();
        let mut r = Rig::new(620.0, 480.0);
        r.st.gaze = true;
        let key = |key, pressed| Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: Default::default() };
        for _ in 0..60 {
            r.frame(&m, vec![key(egui::Key::Tab, true)]);
            r.frame(&m, vec![key(egui::Key::Tab, false)]);
            for _ in 0..8 {
                r.time += 0.1;
                r.frame(&m, vec![]);
            }
            let Some(q) = r.ctx.memory(|x| x.focused()).and_then(|id| r.ctx.read_response(id)).map(|x| x.rect) else { continue };
            let (_, texts) = r.frame(&m, vec![]);
            // 焦点停在哪个按钮，它的字就得完整看得见（拨杆和菜单按钮没有字）
            let shown = texts.iter().any(|(_, t)| q.expand(1.0).contains_rect(*t));
            assert!(shown || q.width() <= 48.0, "焦点在看不见的地方：{q:?}");
            if texts.iter().any(|(t, n)| t == "PC-15" && (n.center().y - q.center().y).abs() < 4.0) {
                return;
            }
        }
        panic!("Tab 走不到最后一台");
    }

    #[test]
    fn a_low_window_keeps_the_pc_list() {
        // 高度不够时整栏滚动，不能把电脑列表压没
        let m = host_model(3);
        for h in (560..700).step_by(10) {
            let mut r = Rig::new(960.0, h as f32);
            let (_, texts) = r.frame(&m, vec![]);
            for name in ["PC-0", "PC-1"] {
                let q = texts.iter().find(|(t, q)| t == name && q.left() > 960.0 - 24.0 - SIDE).unwrap_or_else(|| panic!("{h} {name}")).1;
                // 下一张卡片看得见时，名字不能压到它上面
                if let Some((_, next)) = texts.iter().find(|(t, _)| t == "暂停切换") {
                    assert!(q.bottom() + GAP + 8.0 < next.top(), "{h} {name}");
                }
            }
        }
    }

    #[test]
    fn not_connected_means_no_page() {
        let mut m = client_model(host_model(2));
        m.gaze = gaze_model();
        for st in [None, Some(Status::Searching), Some(Status::Failed("x".into()))] {
            m.client.status = st;
            let mut r = Rig::new(960.0, 680.0);
            r.find(&m, "请先连接主控");
            r.click(&m, "设置");
            assert!(!r.st.gaze);
        }
        // 主控刚连上，看屏幕的连接还没好
        m.client.status = Some(Status::Connected("PC-0".into()));
        m.gaze.peer = Peer::Offline;
        Rig::new(960.0, 680.0).find(&m, "正在等主控回应…");
    }

    #[test]
    fn warnings_look_like_warnings() {
        // 颜色从画出来的图形里取
        let color = |m: &Model, s: &str| {
            let mut r = Rig::new(960.0, 1000.0);
            r.st.gaze = true;
            r.frame(m, vec![]);
            let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, r.size)), system_theme: Some(Theme::Dark), ..Default::default() };
            let mut out = r.ctx.run_ui(input, |ui| _ = show(ui, m, &mut r.st));
            out.textures_delta.clear();
            let warn = tokens(&r.ctx).warn;
            out.shapes.iter().any(|x| matches!(&x.shape, Shape::Text(t) if t.galley.text() == s && (t.fallback_color == warn || t.galley.job.sections.iter().any(|c| c.format.color == warn))))
        };
        let mut m = host_model(3);
        m.gaze = gaze_model();
        m.gaze.rec = Some(("PC-1".into(), Rec::Failed(Fail::Moving)));
        assert!(color(&m, "PC-1：头动得太多。请看着屏幕不动，再录一次。"));
        m.gaze.rec = Some(("PC-1".into(), Rec::Done(vec![(1.0, 2.0)])));
        assert!(!color(&m, "PC-1：记录好了"));
        // 隐私说明一直在；主控上不会叫人去主控
        let mut r = Rig::new(960.0, 1000.0);
        r.st.gaze = true;
        r.find(&m, "画面只在本机处理，不保存，不发送。");
        m.gaze.host_on = false;
        assert!(r.frame(&m, vec![]).1.iter().all(|(t, _)| t != "请先在主控上打开看屏幕切换"));
        // 已经放开时，再点是继续使用
        m.gaze.released = true;
        m.gaze.eye = Eye::Off(Why::Released);
        let y = r.find(&m, "暂时放开摄像头").y;
        assert_eq!(hit(&mut r, &m, pos2(960.0 - 24.0 - 16.0 - 24.0, y)), Some(Action::Gaze(GazeAct::Hold(false))));
    }

    /// 各语言里的文字都要放得下：不截断、不重叠、不越界。
    /// 语言是全局的，所以单独开一个进程跑，不影响同时进行的其他测试。
    #[test]
    fn every_language_fits() {
        let Some(only) = std::env::var("JOYPASS_LANG_TEST").ok().and_then(|s| s.parse::<usize>().ok()) else {
            // 每种语言一个进程，每次跑三个
            for part in (0..Lang::ALL.len()).collect::<Vec<_>>().chunks(3) {
                let run = |i: &usize| {
                    std::process::Command::new(std::env::current_exe().unwrap())
                        .args(["--exact", "view::tests::every_language_fits", "--nocapture"])
                        .env("JOYPASS_LANG_TEST", i.to_string())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped())
                        .spawn()
                        .unwrap()
                };
                let kids: Vec<_> = part.iter().map(run).collect();
                for k in kids {
                    let out = k.wait_with_output().unwrap();
                    let s = String::from_utf8_lossy(&out.stdout);
                    assert!(out.status.success() && s.contains("1 passed"), "{s}{}", String::from_utf8_lossy(&out.stderr));
                }
            }
            return;
        };
        let mut bad = std::collections::BTreeSet::new();
        for (lang, name) in [Lang::ALL[only]] {
            joypass::lang::set(lang);
            let mut scenes: Vec<(&str, Model, f32, bool)> = vec![("主控", host_model(3), 0.0, false)];
            let mut add = |s: &'static str, f: &dyn Fn(&mut Model)| {
                let mut m = host_model(3);
                f(&mut m);
                scenes.push((s, m, 0.0, false));
            };
            add("暂停、关闭共用", &|m| {
                m.host.as_mut().unwrap().paused = true;
                m.clip.on = false;
            });
            add("离线", &|m| m.host.as_mut().unwrap().online = vec![true, false, true]);
            for s in [joypass::tf!("没能切换：{n} 有管理员权限。请点右侧按钮。", n = "AweSun"), joypass::tf!("没能切换：{n} 锁住了鼠标。按 Ctrl+Alt+Home 切换。", n = "AweSun")] {
                add("没能切换", &|m| m.host.as_mut().unwrap().blocked = Some(s.clone()));
            }
            add("断网", &|m| m.host.as_mut().unwrap().ips.clear());
            add("首次", &|m| (m.role, m.host) = (None, None));
            for (s, st) in [
                ("未连接", None),
                ("查找", Some(Status::Searching)),
                ("已连接", Some(Status::Connected("PC-0".into()))),
                ("失败", Some(Status::Failed(joypass::tf!("连不上 {ip}。请确认主控已打开本软件，且防火墙允许它通信", ip = "192.168.1.20")))),
            ] {
                add(s, &|m| {
                    (m.role, m.host) = (Some(Role::Client), None);
                    m.client.status = st.clone();
                });
            }
            let again = ["重新设置", "重新設定", "set it up again", "設定し直", "다시 설정", "cài đặt lại"][Lang::ALL.iter().position(|l| l.0 == lang).unwrap()];
            for kind in [Kind::Unread, Kind::NoCopy] {
                let s = problem_text(&Problem { kind, file: FILE.into(), code: 32 });
                assert!(s.contains("config.bad") && s.contains(again), "{name}：{s}");
            }
            for kind in [Kind::Unread, Kind::NoCopy, Kind::Appeared, Kind::Save, Kind::Reset] {
                let e = Problem { kind, file: FILE.into(), code: 32 };
                add("没有保存", &|m| m.save_error = Some(e.clone()));
                add("没有保存、首次", &|m| (m.role, m.host, m.save_error) = (None, None, Some(e.clone())));
            }
            // 看屏幕切换页：主控、被控、记录的每一步、每种失败、每种摄像头问题、旧主控
            let mut page = |s: &'static str, client: bool, f: &dyn Fn(&mut GazeModel)| {
                let mut m = if client { client_model(host_model(2)) } else { host_model(3) };
                m.gaze = gaze_model();
                if client {
                    m.gaze.rows = vec![
                        Row { id: "m0".into(), name: "PC-0".into(), how: How::Recorded, recorded: true, full: false },
                        Row { id: "m1".into(), name: "PC-1".into(), how: How::Missing, recorded: false, full: false },
                    ];
                }
                f(&mut m.gaze);
                scenes.push((s, m, 500.0, true));
            };
            page("主控页", false, &|g| g.switch = true);
            page("被控页", true, &|_| {});
            page("被控页、主控没打开", true, &|g| {
                g.host_on = false;
                g.eye = Eye::Off(Why::Idle);
            });
            page("被控页、旧主控", true, &|g| {
                g.peer = Peer::Old;
                g.eye = Eye::Off(Why::Idle);
            });
            page("被控页、没连上", true, &|g| {
                g.peer = Peer::Offline;
                g.eye = Eye::Off(Why::Idle);
            });
            let names = ["等待", "正在记录", "看回来", "记录好了"];
            for (i, rec) in [Rec::Wait, Rec::Hold, Rec::Back, Rec::Done(vec![(1.0, 2.0), (3.0, 4.0)])].into_iter().enumerate() {
                page(names[i], false, &|g| g.rec = Some(("PC-1".into(), rec.clone())));
            }
            for note in [crate::gaze_view::Note::Cleared("PC-0".into()), crate::gaze_view::Note::Dead] {
                page("说一句话", false, &|g| g.note = Some(note.clone()));
            }
            page("可以清除方向", false, &|g| {
                g.rec = Some(("PC-1".into(), Rec::Failed(Fail::Near("PC-0".into()))));
                g.near = Some("m0".into());
            });
            for f in [Fail::FewFaces, Fail::FewFrames, Fail::Moving, Fail::Near("PC-0".into()), Fail::NearSelf, Fail::Apart] {
                page("记录失败", false, &|g| g.rec = Some(("PC-1".into(), Rec::Failed(f.clone()))));
            }
            for w in [Why::Missing, Why::Disabled, Why::Busy, Why::Denied, Why::Slow, Why::Released, Why::Idle] {
                page("摄像头问题", false, &|g| {
                    g.camera = w != Why::Disabled;
                    g.eye = Eye::Off(w);
                });
            }
            page("在看另一台", false, &|g| {
                g.eye = Eye::Other { pc: "m1".into() };
                g.looking = "PC-1".into();
            });
            page("没看到人", false, &|g| g.eye = Eye::Nobody);
            page("没在看任何一台", false, &|g| g.eye = Eye::Away);
            page("换了摄像头", false, &|g| {
                g.moved = true;
                for r in &mut g.rows {
                    r.how = How::Missing;
                    r.recorded = true;
                }
            });
            page("暂时放开", false, &|g| {
                g.released = true;
                g.eye = Eye::Off(Why::Released);
            });
            page("记录中断", false, &|g| g.stopped = Some("PC-1".into()));
            page("正在查找摄像头", true, &|g| {
                g.devices.clear();
                g.listing = true;
                g.moved = true;
                g.host_on = false;
            });
            page("记录别的电脑", false, &|g| g.rec = Some(("不在列表里的电脑".into(), Rec::Wait)));
            for (scene, m, tall, page) in &scenes {
                // 提示和加高的卡片占去的高度要补上，否则右栏会滚动，边缘的文字只露出一半，被当成越界
                let more = if m.save_error.is_some() { 100.0 } else { 0.0 } + tall;
                for (w, h) in [(960.0, 680.0 + more), (620.0, 1100.0 + more)] {
                    for extra in ["", "确认", "配对码不全", "菜单"] {
                        // 这两种只和主页有关
                        if *page && matches!(extra, "确认" | "配对码不全") {
                            continue;
                        }
                        let mut r = Rig::new(w, h);
                        match extra {
                            "确认" => r.st = State::default().confirming(),
                            "配对码不全" => r.st.code = "7K".into(),
                            _ => {}
                        }
                        r.st.gaze = *page;
                        r.frame(m, vec![]);
                        if extra == "菜单" {
                            let at = pos2(w - 40.0, HEADER / 2.0);
                            r.press(m, at, true);
                            r.press(m, at, false);
                            r.frame(m, vec![]);
                        }
                        r.time += 1.0;
                        r.frame(m, vec![]);
                        let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, r.size)), time: Some(r.time + 1.0), ..Default::default() };
                        let mut out = r.ctx.run_ui(input, |ui| _ = show(ui, m, &mut r.st));
                        out.textures_delta.clear();
                        let mut seen: Vec<(String, Rect)> = Vec::new();
                        let mut note = |what: &str, s: &str| _ = bad.insert(format!("{name} {w} {scene} {extra} {what}：{s}"));
                        for s in &out.shapes {
                            let Shape::Text(t) = &s.shape else { continue };
                            let (q, s1) = (t.visual_bounding_rect(), t.galley.text().to_string());
                            if s1.trim().is_empty() || !s.clip_rect.intersects(q) {
                                continue;
                            }
                            if t.galley.elided {
                                note("截断", &s1);
                            }
                            if q.bottom() > h || (q.top() < h - FOOTER && q.bottom() > h - FOOTER + 2.0 && s.clip_rect.bottom() >= h) {
                                note("超出底栏", &s1);
                            }
                            if !s.clip_rect.expand(1.0).contains_rect(q) && q.bottom() < h - 60.0 && q.top() > 60.0 {
                                note("越界", &s1);
                            }
                            // 菜单浮在上面，盖住下面的文字是正常的
                            if extra != "菜单" {
                                for (s2, o) in &seen {
                                    if o.shrink(1.0).intersects(q.shrink(1.0)) {
                                        note("重叠", &format!("{s1} / {s2}"));
                                    }
                                }
                                if q.right() > w - if w > WIDE { 23.0 } else { 15.0 } {
                                    note("超出右边距", &s1);
                                }
                                // 右栏卡片的右边留白
                                if w > WIDE && q.left() > w - 24.0 - SIDE && q.top() > HEADER && q.bottom() < h - FOOTER && q.right() > w - 24.0 - 10.0 {
                                    note("超出卡片", &s1);
                                }
                            }
                            seen.push((s1, q));
                        }
                    }
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.into_iter().collect::<Vec<_>>().join("\n"));
    }
}
