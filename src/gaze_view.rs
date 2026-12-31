//! 看屏幕切换页：总开关、秒数、摄像头状态，以及每台电脑的记录。
//! 只读 `GazeModel`，用户的操作作为 `GazeAct` 返回。

use crate::theme::*;
use crate::view::scroll;
use eframe::egui::{self, pos2, vec2, Align2, Rect};
use joypass::gaze::judge::{Fail, Rec};
use joypass::gaze::link::Peer;
use joypass::gaze::{fix_secs, Eye, Why, SECS};
use joypass::lang::tr;
use joypass::tf;

/// 卡片里的一行
const ROW: f32 = 40.0;
/// 每台电脑一行
const PC: f32 = 48.0;
/// 卡片的内边距
const PAD: f32 = 16.0;
/// 标题那一行，含下面的空隙
const TITLE: f32 = 40.0;
/// 卡片之间的空隙
const GAP: f32 = 16.0;
/// 没在记录时，标题下面要说的话。
#[derive(Clone, Debug, PartialEq)]
pub enum Note {
    /// 清除了这台的方向
    Cleared(String),
    /// 控制线程出错，本功能停了
    Dead,
}

/// 上面那张卡片刚变过时，这么久内不接受点击：内容会移动，双击的第二下会落到别的开关上。
const HUSH: f64 = 0.4;

/// “取消”按钮的最小宽度
const CANCEL: f32 = 72.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum How {
    /// 自己的摄像头
    Camera,
    /// 已记录方向
    Recorded,
    /// 还没有记录
    Missing,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: String,
    pub name: String,
    pub how: How,
    pub recorded: bool,
    /// 当前摄像头的方向已超过 6 个，再加 2 个就满了
    pub full: bool,
}

/// 看屏幕切换页要显示的内容。
#[derive(Clone, Debug, PartialEq)]
pub struct GazeModel {
    pub switch: bool,
    pub secs: f32,
    pub camera: bool,
    /// 用户点了“暂时放开摄像头”
    pub released: bool,
    /// (编号, 名字)
    pub devices: Vec<(String, String)>,
    /// 正在查找摄像头，`devices` 还不能信
    pub listing: bool,
    pub device: String,
    pub eye: Eye,
    /// 正在看的电脑名，没有则空
    pub looking: String,
    /// (电脑名, 状态)。`Fail::Near` 里也要先换成电脑名。离开页面时清掉
    pub rec: Option<(String, Rec)>,
    /// `rec` 是 `Fail::Near` 时，太接近的那台的编号
    pub near: Option<String>,
    /// 没在记录时要说的话
    pub note: Option<Note>,
    /// 记录到一半断了（不是用户取消的）：那台的名字。`rec` 有值时不看它。离开页面时清掉
    pub stopped: Option<String>,
    /// 第一行是本机
    pub rows: Vec<Row>,
    pub peer: Peer,
    /// 主控打开了看屏幕切换
    pub host_on: bool,
    /// 换了摄像头，旧方向不可用
    pub moved: bool,
}

impl Default for GazeModel {
    fn default() -> Self {
        GazeModel {
            switch: false,
            secs: 2.0,
            camera: false,
            released: false,
            devices: Vec::new(),
            listing: false,
            device: String::new(),
            eye: Eye::Off(Why::Idle),
            looking: String::new(),
            rec: None,
            near: None,
            note: None,
            stopped: None,
            rows: Vec::new(),
            peer: Peer::Offline,
            host_on: false,
            moved: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum GazeAct {
    Switch(bool),
    Secs(f32),
    Camera(bool),
    Device(String),
    Record { id: String, add: bool },
    Cancel,
    /// 清除这台在当前摄像头下的方向
    Clear(String),
    /// “暂时放开摄像头”
    Hold(bool),
    Licenses,
}

/// 正在记录方向。`Done`、`Failed` 不算。
fn busy(m: &GazeModel) -> bool {
    matches!(m.rec.as_ref(), Some((_, Rec::Wait | Rec::Hold | Rec::Back)))
}

/// 一台电脑的三种判断方式和它们的文字。变体只由调用者填进 `Row::how`。
fn how_kinds() -> [(How, &'static str); 3] {
    [(How::Camera, tr("自己的摄像头")), (How::Recorded, tr("已记录方向")), (How::Missing, tr("还没有记录"))]
}

fn how_text(h: How) -> &'static str {
    how_kinds().into_iter().find(|(k, _)| *k == h).map_or("", |(_, s)| s)
}

/// 摄像头没工作的原因。
/// 页面开着、摄像头开关开着、没有放开时一定要用摄像头，所以这时的 `Idle` 就是“还没打开好”。
fn why_text(w: Why, m: &GazeModel) -> &'static str {
    match w {
        Why::Missing => tr("没有找到摄像头。可以让旁边有摄像头的电脑代为判断。"),
        Why::Disabled => tr("没有打开摄像头。"),
        Why::Busy => tr("摄像头正被别的软件使用，会自动重试。"),
        Why::Denied => tr("Windows 不允许使用摄像头。请在“设置 > 隐私和安全性 > 摄像头”里允许桌面应用。"),
        Why::Slow => tr("画面处理太慢，已停用摄像头。过一会儿会自动再试，也可以换一个摄像头。"),
        Why::Released => tr("已暂时放开摄像头。"),
        Why::Idle if m.camera && !m.released => tr("正在打开摄像头…"),
        Why::Idle => tr("没有打开摄像头。"),
    }
}

fn fail_text(f: &Fail) -> String {
    match f {
        Fail::FewFaces => tr("没看清你的脸。请把摄像头朝向自己一些，再录一次。").to_string(),
        Fail::FewFrames => tr("电脑太忙，没看够。请等它空一些，再录一次。").to_string(),
        Fail::Moving => tr("头动得太多。请看着屏幕不动，再录一次。").to_string(),
        Fail::Near(name) => tf!("这个方向和 {name} 太接近，分不开。搬动过屏幕时，请先清除 {name} 的方向；没有搬动过，请把两块屏幕分开些，再录一次。", name = name),
        Fail::NearSelf => tr("这个方向和本机太接近。请先记录本机，或把屏幕分开些，再录这台。").to_string(),
        Fail::Apart => tr("两次看的方向差得太多。请两次都看着同一块屏幕，再录一次。").to_string(),
    }
}

fn rec_text(name: &str, rec: &Rec) -> String {
    match rec {
        Rec::Wait => tf!("现在请看着 {name} 的屏幕，听到提示音后保持不动，响两声再看回来", name = name),
        Rec::Hold => tf!("正在记录，请看着 {name} 的屏幕不动", name = name),
        Rec::Back => tr("看回这里，马上再录一次").to_string(),
        Rec::Done(_) => tf!("{name}：{text}", name = name, text = tr("记录好了")),
        Rec::Failed(f) => tf!("{name}：{text}", name = name, text = fail_text(f)),
    }
}

/// “现在”那一行：状态灯和文字。
fn now_line(m: &GazeModel) -> (Lamp, String) {
    match &m.eye {
        Eye::Off(w) => {
            let l = match w {
                Why::Missing | Why::Denied | Why::Busy | Why::Slow => Lamp::Warn,
                _ => Lamp::Offline,
            };
            (l, why_text(*w, m).to_string())
        }
        Eye::Recording => (Lamp::Warn, tr("正在记录").to_string()),
        Eye::Nobody => (Lamp::Offline, tr("没看到人").to_string()),
        Eye::Away => (Lamp::Offline, tr("没在看任何一台").to_string()),
        Eye::Own { .. } => {
            let name = if m.looking.is_empty() { tr("本机").to_string() } else { m.looking.clone() };
            (Lamp::Run, tf!("现在：在看 {name}", name = name))
        }
        Eye::Other { pc } => match m.rows.iter().find(|r| &r.id == pc) {
            Some(r) => {
                let name = if m.looking.is_empty() { r.name.clone() } else { m.looking.clone() };
                (Lamp::Run, tf!("现在：在看 {name}", name = name))
            }
            None => (Lamp::Offline, tr("没在看任何一台").to_string()),
        },
    }
}

/// 被控页面上的说明：(文字, 是否醒目)。
fn notices(host: bool, m: &GazeModel) -> Vec<(&'static str, bool)> {
    let mut v = Vec::new();
    if host {
        return v;
    }
    match m.peer {
        Peer::Old => v.push((tr("主控版本较旧，不支持看屏幕切换"), true)),
        // 看屏幕的连接还没好，或者主控停顿、断开了
        Peer::Offline => v.push((tr("正在等主控回应…"), false)),
        Peer::Ready if !m.host_on => v.push((tr("请先在主控上打开看屏幕切换"), false)),
        _ => {}
    }
    v
}

/// 电脑列表下面的说明：(文字, 是否醒目)。
fn footers(m: &GazeModel) -> Vec<(&'static str, bool)> {
    let mut v = vec![(tr("有几块屏时，每块都要录，包括主屏。"), false), (tr("搬动屏幕或摄像头后，请重录。"), false)];
    if m.moved {
        v.push((tr("换了摄像头，请重录。"), true));
    }
    v
}

/// 现在能不能记录。
fn can_record(host: bool, m: &GazeModel) -> bool {
    !busy(m) && m.camera && !matches!(&m.eye, Eye::Off(_)) && (host || m.peer == Peer::Ready)
}

/// “记录”不能点的原因。
fn why_blocked(host: bool, m: &GazeModel) -> Option<String> {
    if busy(m) {
        return Some(tr("正在记录，请先取消").to_string());
    }
    if !m.camera {
        return Some(why_text(Why::Disabled, m).to_string());
    }
    if let Eye::Off(w) = &m.eye {
        return Some(why_text(*w, m).to_string());
    }
    if !host && m.peer != Peer::Ready {
        let s = if m.peer == Peer::Old { tr("主控版本较旧，不支持看屏幕切换") } else { tr("正在等主控回应…") };
        return Some(s.to_string());
    }
    None
}

/// “再加一块屏”不能点的原因。
fn add_block(row: &Row, m: &GazeModel, base: Option<String>) -> Option<String> {
    if base.is_some() {
        return base;
    }
    if m.moved {
        return Some(tr("换了摄像头，请重录。").to_string());
    }
    if row.full {
        return Some(tr("每台电脑最多 4 块屏").to_string());
    }
    None
}

/// 卡片里那一行的状态。`linked`：连着主控。
fn summary(host: bool, linked: bool, m: &GazeModel) -> String {
    if !host && !linked {
        tr("请先连接主控").to_string()
    } else if host {
        if m.switch { tr("已打开") } else { tr("已关闭") }.to_string()
    } else if m.peer == Peer::Old {
        tr("不支持").to_string()
    } else if m.peer == Peer::Offline {
        tr("正在等主控回应…").to_string()
    } else if m.host_on {
        tr("已打开").to_string()
    } else {
        tr("已关闭").to_string()
    }
}

/// 开关卡片里的一行：标题、状态和“设置”按钮。返回是否点了“设置”。
pub fn row(p: &mut P, x: f32, x1: f32, y: f32, host: bool, linked: bool, m: &GazeModel) -> bool {
    let t = p.t;
    p.text(pos2(x, y + 10.0), Align2::LEFT_CENTER, tr("看屏幕切换"), ui(14.0), t.text);
    let s = summary(host, linked, m);
    p.roll("gaze", &s, pos2(x, y + 30.0), &s, ui(12.0), t.muted, (x1 - x - 72.0).max(0.0));
    let w = (p.width(tr("设置"), bold(14.0)) + 24.0).max(56.0);
    let b = Rect::from_min_size(pos2(x1 - w, y + 4.0), vec2(w, 32.0));
    p.button_named(b, "gaze-set", tr("设置"), &format!("{} {}", tr("看屏幕切换"), tr("设置")), Key::Normal, host || linked).clicked()
}

/// 标题和返回按钮。返回是否点了返回。
fn title(p: &mut P, body: Rect) -> bool {
    let t = p.t;
    let cy = body.top() + 16.0;
    p.text(pos2(body.left(), cy), Align2::LEFT_CENTER, tr("看屏幕切换"), bold(24.0), t.text);
    let w = (p.width(tr("返回"), bold(14.0)) + 24.0).max(72.0);
    let r = Rect::from_min_size(pos2(body.right() - w, cy - 16.0), vec2(w, 32.0));
    p.button(r, "gaze-back", tr("返回"), Key::Normal, true).clicked()
}

/// 三张卡片的高度。画完后核对，对不上时测试会失败。
fn heights(p: &P, w: f32, host: bool, m: &GazeModel) -> (f32, f32, f32) {
    let inner = w - 2.0 * PAD;
    let c1 = if host { 16.0 + ROW + ROW + 16.0 } else { 0.0 };
    let note = p.para_height(inner, tr("画面只在本机处理，不保存，不发送。"), ui(12.0));
    let (_, s) = now_line(m);
    let mut c2 = 16.0 + ROW + ROW + note + 12.0 + p.para_height(inner - 28.0, &s, ui(14.0)).max(24.0) + 16.0;
    if m.camera {
        c2 += ROW;
    }
    let mut c3 = 16.0 + 32.0;
    for (s, _) in notices(host, m) {
        c3 += p.para_height(inner, s, ui(12.0)) + 8.0;
    }
    c3 += PC * m.rows.len() as f32;
    c3 += 8.0;
    for (s, _) in footers(m) {
        c3 += p.para_height(inner, s, ui(12.0)) + 4.0;
    }
    c3 += 16.0;
    (c1, c2, c3)
}

/// 看屏幕切换页。第二项：点了返回。
pub fn page(p: &mut P, body: Rect, host: bool, m: &GazeModel) -> (Option<GazeAct>, bool) {
    let mut act = None;
    let back = title(p, body);
    let mut view = Rect::from_min_max(pos2(body.left(), body.top() + TITLE), body.max);
    let top = progress(p, view, m, &mut act);
    view.min.y += top;
    // 卡片的高度或按钮变了，就是内容移动了
    let now = p.ui.input(|i| i.time);
    let shape = (top.to_bits(), busy(m), m.near.is_some());
    let id = egui::Id::unique("gaze-card");
    let since = p.ui.data_mut(|d| {
        let (old, t) = *d.get_temp_mut_or(id, (shape, f64::NEG_INFINITY));
        let t = if old == shape { t } else { now };
        d.insert_temp(id, (shape, t));
        t
    });
    let (c1, c2, c3) = heights(p, view.width(), host, m);
    let need = c1 + c2 + c3 + if host { 2.0 } else { 1.0 } * GAP + GAP + 40.0;
    let locked = busy(m);
    scroll(p, view, "gaze", need, |p, r| {
        let w = r.width();
        let mut y = r.top();
        let card = |y: f32, h: f32| Rect::from_min_size(pos2(r.left(), y), vec2(w, h));
        if host {
            switch_card(p, card(y, c1), m, locked, &mut act);
            y += c1 + GAP;
        }
        camera_card(p, card(y, c2), m, locked, &mut act);
        y += c2 + GAP;
        list_card(p, card(y, c3), host, m, &mut act);
        y += c3 + GAP;
        let bw = (p.width(tr("开源许可"), bold(14.0)) + 24.0).max(96.0);
        let b = Rect::from_min_size(pos2(r.left() + PAD, y), vec2(bw, 32.0));
        if p.button(b, "gaze-lic", tr("开源许可"), Key::Normal, true).clicked() {
            act = Some(GazeAct::Licenses);
        }
    });
    (act.filter(|_| now - since >= HUSH), back)
}

/// 卡片画到了 `y`，应当正好到底。
fn check(r: Rect, y: f32) {
    debug_assert!((r.bottom() - y).abs() < 0.6, "{} != {y}", r.bottom());
}

/// 记录的提示和结果。固定在标题下面，不随页面滚动：用户点了“记录”必须马上看得见。返回占用的高度。
fn progress(p: &mut P, r: Rect, m: &GazeModel, act: &mut Option<GazeAct>) -> f32 {
    let (text, warn) = match (&m.rec, &m.stopped) {
        (Some((name, rec)), _) => (rec_text(name, rec), matches!(rec, Rec::Failed(_))),
        (None, Some(name)) => (tf!("{name}：{text}", name = name, text = tr("记录中断了，请再录一次。")), true),
        _ => match &m.note {
            Some(Note::Cleared(n)) => (tf!("已清除 {name} 的方向。请重新记录 {name} 和刚才没录成的那台。", name = n), false),
            Some(Note::Dead) => (tr("看屏幕切换出错，已停用。请重启 JoyPass。").to_string(), true),
            None => return 0.0,
        },
    };
    let t = p.t;
    // 右边的按钮：正在记录时是“取消”；和另一台太接近时，可以清掉那台的旧方向
    let near = m.near.as_ref().filter(|_| matches!(&m.rec, Some((_, Rec::Failed(Fail::Near(_))))));
    let label = if busy(m) { Some(tr("取消")) } else { near.map(|_| tr("清除方向")) };
    let bw = label.map_or(0.0, |s| (p.width(s, bold(14.0)) + 24.0).max(CANCEL));
    let w = r.width() - 2.0 * PAD - if label.is_some() { bw + 12.0 } else { 0.0 };
    let th = p.para_height(w, &text, ui(14.0));
    let h = th.max(32.0) + 16.0;
    let c = Rect::from_min_size(r.min, vec2(r.width(), h));
    p.card(c);
    p.para(pos2(c.left() + PAD, c.center().y - th / 2.0), w, &text, ui(14.0), if warn { t.warn } else { t.text });
    let b = Rect::from_min_size(pos2(c.right() - PAD - bw, c.center().y - 16.0), vec2(bw, 32.0));
    if busy(m) {
        if p.button(b, "gaze-cancel", tr("取消"), Key::Normal, true).clicked() {
            *act = Some(GazeAct::Cancel);
        }
    } else if let (Some(id), Some((_, Rec::Failed(Fail::Near(name))))) = (near, &m.rec) {
        if p.button_named(b, "gaze-clear", tr("清除方向"), &format!("{} {name}", tr("清除方向")), Key::Normal, true).clicked() {
            *act = Some(GazeAct::Clear(id.clone()));
        }
    }
    h + 12.0
}

/// 记录时锁住的控件，鼠标停在上面时说明原因。
fn say_locked(resp: egui::Response, locked: bool) -> egui::Response {
    if locked {
        return resp.on_hover_text(tr("正在记录，请先取消"));
    }
    resp
}

/// 主控的总开关和秒数。
fn switch_card(p: &mut P, r: Rect, m: &GazeModel, locked: bool, act: &mut Option<GazeAct>) {
    let t = p.t;
    p.card(r);
    let (x, x1) = (r.left() + PAD, r.right() - PAD);
    let y = r.top() + 16.0;
    p.text(pos2(x, y + ROW / 2.0), Align2::LEFT_CENTER, tr("看着哪台，就切到哪台"), ui(14.0), t.text);
    let k = Rect::from_min_size(pos2(x1 - 48.0, y + (ROW - 24.0) / 2.0), vec2(48.0, 24.0));
    let resp = p.toggle(k, "gaze-switch", tr("看着哪台，就切到哪台"), m.switch, !locked);
    if say_locked(resp, locked).clicked() {
        *act = Some(GazeAct::Switch(!m.switch));
    }
    let y = y + ROW;
    p.text(pos2(x, y + ROW / 2.0), Align2::LEFT_CENTER, tr("看多久后切换"), ui(14.0), t.text);
    let cur = fix_secs(m.secs);
    let vw = (0..=10).map(|i| p.width(&tf!("{n} 秒", n = format!("{:.1}", i as f32 * 0.5)), ui(14.0))).fold(0.0, f32::max);
    let by = y + (ROW - 24.0) / 2.0;
    let plus = Rect::from_min_size(pos2(x1 - 32.0, by), vec2(32.0, 24.0));
    let minus = Rect::from_min_size(pos2(x1 - 80.0 - vw, by), vec2(32.0, 24.0));
    let s = tf!("{n} 秒", n = format!("{:.1}", cur));
    p.text(pos2(minus.right() + 8.0 + vw / 2.0, y + ROW / 2.0), Align2::CENTER_CENTER, &s, ui(14.0), t.text);
    let name = tr("看多久后切换");
    let resp = p.button_named(minus, "gaze-minus", "−", &format!("{name} −"), Key::Normal, cur > *SECS.start() && !locked);
    if say_locked(resp, locked).clicked() {
        *act = Some(GazeAct::Secs(fix_secs(cur - 0.5)));
    }
    let resp = p.button_named(plus, "gaze-plus", "+", &format!("{name} +"), Key::Normal, cur < *SECS.end() && !locked);
    if say_locked(resp, locked).clicked() {
        *act = Some(GazeAct::Secs(fix_secs(cur + 0.5)));
    }
    check(r, y + ROW + 16.0);
}

/// 摄像头开关、选择，以及“现在”看到的结果。
/// 关掉和放开随时都能点，记录时也一样：用户要摄像头停，就得马上停。
fn camera_card(p: &mut P, r: Rect, m: &GazeModel, locked: bool, act: &mut Option<GazeAct>) {
    let t = p.t;
    p.card(r);
    let (x, x1) = (r.left() + PAD, r.right() - PAD);
    let w = x1 - x;
    let y = r.top() + 16.0;
    p.text(pos2(x, y + ROW / 2.0), Align2::LEFT_CENTER, tr("用这台电脑的摄像头"), ui(14.0), t.text);
    let k = Rect::from_min_size(pos2(x1 - 48.0, y + (ROW - 24.0) / 2.0), vec2(48.0, 24.0));
    if p.toggle(k, "gaze-cam", tr("用这台电脑的摄像头"), m.camera, true).clicked() {
        *act = Some(GazeAct::Camera(!m.camera));
    }
    let y = y + ROW;
    let e = p.text(pos2(x, y + ROW / 2.0), Align2::LEFT_CENTER, tr("摄像头"), ui(14.0), t.text);
    let dx = e.right() + 16.0;
    let dr = Rect::from_min_size(pos2(dx, y + (ROW - 28.0) / 2.0), vec2((x1 - dx).min(240.0), 28.0));
    device(p, dr, m, locked, act);
    let y = y + ROW;
    let h = p.para(pos2(x, y), w, tr("画面只在本机处理，不保存，不发送。"), ui(12.0), t.muted);
    let mut y = y + h + 12.0;
    if m.camera {
        p.text(pos2(x, y + ROW / 2.0), Align2::LEFT_CENTER, tr("暂时放开摄像头"), ui(14.0), t.text);
        let k = Rect::from_min_size(pos2(x1 - 48.0, y + (ROW - 24.0) / 2.0), vec2(48.0, 24.0));
        if p.toggle(k, "gaze-hold", tr("暂时放开摄像头"), m.released, true).clicked() {
            *act = Some(GazeAct::Hold(!m.released));
        }
        y += ROW;
    }
    let (lamp, s) = now_line(m);
    let sw = w - 28.0;
    let h = p.para_height(sw, &s, ui(14.0)).max(24.0);
    p.lamp(pos2(x + 8.0, y + h / 2.0), lamp);
    p.para(pos2(x + 28.0, y + (h - p.para_height(sw, &s, ui(14.0))) / 2.0), sw, &s, ui(14.0), t.text);
    check(r, y + h + 16.0);
}

/// 摄像头选择：按钮显示选中的名字，点开列出所有摄像头。
fn device(p: &mut P, r: Rect, m: &GazeModel, locked: bool, act: &mut Option<GazeAct>) {
    let name = m
        .devices
        .iter()
        .find(|d| d.0 == m.device)
        .or_else(|| m.devices.first())
        .map(|d| if d.1.trim().is_empty() { d.0.clone() } else { d.1.clone() })
        .filter(|s| !s.trim().is_empty());
    let ok = !m.devices.is_empty() && !locked;
    let s = name.as_deref().unwrap_or(if m.listing { tr("正在查找摄像头…") } else { tr("没有摄像头") });
    let resp = say_locked(p.button_named(r, "gaze-dev", s, &format!("{} {s}", tr("摄像头")), Key::Normal, ok), locked);
    if ok {
        egui::Popup::menu(&resp).align(egui::RectAlign::BOTTOM_START).width(r.width()).show(|ui| {
            for (id, name) in &m.devices {
                let s = if name.trim().is_empty() { id.as_str() } else { name.as_str() };
                if ui.selectable_label(*id == m.device, s).clicked() {
                    *act = Some(GazeAct::Device(id.clone()));
                }
            }
        });
    }
}

/// 每台电脑怎么判断，以及记录的结果。
fn list_card(p: &mut P, r: Rect, host: bool, m: &GazeModel, act: &mut Option<GazeAct>) {
    let t = p.t;
    p.card(r);
    let (x, w) = (r.left() + PAD, r.width() - 2.0 * PAD);
    let mut y = r.top() + 16.0;
    p.text(pos2(x, y + 12.0), Align2::LEFT_CENTER, tr("每台电脑怎么判断"), bold(18.0), t.text);
    y += 32.0;
    for (s, warn) in notices(host, m) {
        let h = p.para(pos2(x, y), w, s, ui(12.0), if warn { t.warn } else { t.muted });
        y += h + 8.0;
    }
    for (i, row) in m.rows.iter().enumerate() {
        pc_row(p, Rect::from_min_size(pos2(x, y), vec2(w, PC)), row, i == 0, host, m, act);
        y += PC;
    }
    y += 8.0;
    for (s, warn) in footers(m) {
        let h = p.para(pos2(x, y), w, s, ui(12.0), if warn { t.warn } else { t.muted });
        y += h + 4.0;
    }
    check(r, y + 16.0);
}

/// 电脑列表里的一行：名字、判断方式、记录按钮。
fn pc_row(p: &mut P, r: Rect, row: &Row, me: bool, host: bool, m: &GazeModel, act: &mut Option<GazeAct>) {
    let t = p.t;
    let (x, x1, cy) = (r.left(), r.right(), r.center().y);
    let can = can_record(host, m);
    let bw = |p: &P, s: &str| (p.width(s, bold(14.0)) + 24.0).max(56.0);
    let mut bx = x1;
    if row.recorded {
        let s = tr("再加一块屏");
        let w = bw(p, s);
        let b = Rect::from_min_size(pos2(bx - w, cy - 16.0), vec2(w, 32.0));
        let ok = can && !row.full && !m.moved;
        let resp = p.button_named(b, &format!("gaze-add-{}", row.id), s, &format!("{s} {}", row.name), Key::Normal, ok);
        if resp.clicked() {
            *act = Some(GazeAct::Record { id: row.id.clone(), add: true });
        }
        if !ok {
            if let Some(s) = add_block(row, m, why_blocked(host, m)) {
                resp.on_hover_text(s);
            }
        }
        bx -= w + 8.0;
    }
    let s = if row.recorded { tr("重录") } else { tr("记录") };
    let w = bw(p, s);
    let b = Rect::from_min_size(pos2(bx - w, cy - 16.0), vec2(w, 32.0));
    let resp = p.button_named(b, &format!("gaze-rec-{}", row.id), s, &format!("{s} {}", row.name), Key::Normal, can);
    if resp.clicked() {
        *act = Some(GazeAct::Record { id: row.id.clone(), add: false });
    }
    if !can {
        if let Some(s) = why_blocked(host, m) {
            resp.on_hover_text(s);
        }
    }
    bx -= w;
    let how = how_text(row.how);
    let hw = p.width(how, ui(12.0));
    p.text_max(pos2(bx - 12.0, cy), Align2::RIGHT_CENTER, how, ui(12.0), t.muted, hw + 2.0);
    let tag = if me { p.width(tr("本机"), ui(12.0)) + 8.0 } else { 0.0 };
    let n = p.name_max(pos2(x, cy), Align2::LEFT_CENTER, &row.name, bold(14.0), t.text, (bx - 12.0 - hw - 8.0 - tag - x).max(0.0));
    if me {
        p.text(pos2(n.right().max(x) + 8.0, cy), Align2::LEFT_CENTER, tr("本机"), ui(12.0), t.muted);
    }
}
