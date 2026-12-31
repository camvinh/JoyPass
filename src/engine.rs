//! 切换状态机：决定每个输入事件归谁。纯逻辑，不调用 Windows。
//!
//! 核心规则：
//! - 某个键在哪台电脑按下，就在哪台电脑抬起。这样切换瞬间不会卡键。
//! - 有鼠标键按住时不切换，避免拖拽断在半路。唯一的例外是拖着内容（文件、文字等）：
//!   先问光标所在的电脑拖的是什么，拿到内容后带着它一起过去。

use crate::layout::{Layout, Step};
use crate::protocol::{Button, Key, ToClient};
use std::collections::{HashMap, HashSet};

const VK_LCONTROL: u16 = 0xA2;
const VK_RCONTROL: u16 = 0xA3;
const VK_LMENU: u16 = 0xA4;
const VK_RMENU: u16 = 0xA5;
const VK_HOME: u16 = 0x24;
/// 按住的键通常 1 秒内会重复。超过这个时间又收到按下，说明抬起事件丢了。
const STALE_MS: u32 = 3000;
/// 键盘键 10 秒没有重复，当作抬起丢失。
const HELD_MS: i32 = 10_000;

#[derive(Clone, Copy, Debug)]
pub enum Input {
    /// `cur` 是移动前光标位置，`pt` 是想移到的位置（可能超出屏幕）。
    Move { cur: (i32, i32), pt: (i32, i32) },
    Button { button: Button, down: bool },
    Wheel { horizontal: bool, delta: i32 },
    Key { key: Key, down: bool, time: u32 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Send(String, ToClient),
    /// 离开本机：藏起并固定本机光标。
    Park,
    /// 回到本机：在此处显示光标。
    Restore(i32, i32),
    /// 问 `from`（None = 本机）是不是在拖内容，准备带到 `to`。
    Probe { no: u32, from: Option<String>, to: String },
    /// 内容编号 `id` 已从 `from` 带出，需要取回来
    Fetch { from: Option<String>, id: u64 },
    /// 本机的拖动
    Drag(DragOp),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DragOp {
    Enter(u64),
    Leave,
    Drop,
}

#[derive(Default)]
enum Drag {
    #[default]
    Idle,
    Probing { no: u32, from: Option<String>, to: String, at: (f64, f64), cur: (i32, i32) },
    /// 拖的是窗口、滑块之类，松手前不再问
    Refused,
    Carrying(u64),
}

/// 顶着屏幕边缘推这么多像素才算想过去，免得在边缘放东西时误触
const PUSH: f64 = 12.0;

/// 按下的键归谁。
#[derive(Clone, Debug, PartialEq)]
enum Owner {
    Local,
    Remote(String),
    /// 远端已松开：之后的重复和抬起都丢弃
    Nobody,
}

struct Held {
    key: Key,
    owner: Owner,
    time: u32,
}

/// 用扫描码认键：按住小键盘 7 时切换 Shift/NumLock，vk 会变，扫描码不变。
/// 高位是 Windows 给合成 Shift/Ctrl 加的标记，去掉后才能和真实按键配对。
fn key_id(k: &Key) -> (u16, bool) {
    if k.scan & 0xFF != 0 { (k.scan & 0xFF, k.ext) } else { (0x100 | k.vk, k.ext) }
}

#[derive(Default)]
pub struct Engine {
    layout: Layout,
    online: HashSet<String>,
    paused: bool,
    /// None = 本机
    active: Option<String>,
    /// 当前远端光标（画布坐标）
    pos: (f64, f64),
    /// 离开本机时的位置，断线时回到这里
    left_at: (i32, i32),
    keys: HashMap<(u16, bool), Held>,
    buttons: HashMap<Button, Option<String>>,
    drag: Drag,
    push: f64,
    probe_no: u32,
    /// 上次控制的电脑
    last: Option<String>,
    /// 每台被控电脑上次离开时的光标像素位置
    spots: HashMap<String, (i32, i32)>,
}

impl Engine {
    pub fn active(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// 是不是主控自己。
    pub fn is_host(&self, id: &str) -> bool {
        self.layout.index(id) == Some(0)
    }

    pub fn buttons_held(&self) -> bool {
        !self.buttons.is_empty()
    }

    /// 有没有真的按着键。鼠标键没有重复消息，按下就一直算按着，直到抬起；
    /// 键盘键 10 秒没有重复的当作抬起丢失。
    /// 时间会回绕；差值按有符号算，`time` 比按下还早时也算按着。
    pub fn keys_held(&self, time: u32) -> bool {
        !self.buttons.is_empty() || self.keys.values().any(|h| (time.wrapping_sub(h.time) as i32) < HELD_MS)
    }

    /// 布局、在线状态或暂停状态变化。
    pub fn update(&mut self, layout: Layout, online: HashSet<String>, paused: bool) -> Vec<Action> {
        // 画布整体可能移动了，用物理像素保住远端光标位置
        let px = self.active_index().map(|i| self.layout.machines[i].to_px(self.pos.0, self.pos.1));
        // 换布局之前记下光标像素，换完再算就是另一台电脑上的位置了
        self.leave();
        self.layout = layout;
        self.online = online;
        self.paused = paused;
        // 移出布局的电脑不再留位置记录
        self.spots.retain(|id, _| self.layout.index(id).is_some());
        if self.active.is_none() {
            // 问话途中被控断开，不会再有答复
            if matches!(&self.drag, Drag::Probing { from: Some(f), .. } if !self.online.contains(f)) {
                self.drag = Drag::Refused;
            }
            return vec![];
        }
        let usable = self.active.as_ref().is_some_and(|a| self.online.contains(a));
        match (self.active_index(), px) {
            (Some(i), Some((x, y))) if usable && !paused => {
                let m = &self.layout.machines[i];
                let (x, y) = m.clamp_px(x, y);
                self.pos = m.to_canvas(x, y);
                vec![]
            }
            _ => self.go_home(self.left_at),
        }
    }

    /// 桌面被切走（UAC、锁屏、Ctrl+Alt+Del）：之后的抬起事件收不到，全部清空。
    pub fn desktop_switched(&mut self) -> Vec<Action> {
        self.leave();
        let mut owners: HashSet<String> = self
            .keys
            .values()
            .filter_map(|h| if let Owner::Remote(id) = &h.owner { Some(id.clone()) } else { None })
            .collect();
        owners.extend(self.buttons.values().flatten().cloned());
        owners.extend(self.active.clone());
        self.keys.clear();
        self.buttons.clear();
        let mut out: Vec<_> = owners.into_iter().map(|o| Action::Send(o, ToClient::ReleaseAll)).collect();
        if matches!(std::mem::take(&mut self.drag), Drag::Carrying(_)) && self.active.is_none() {
            out.push(Action::Drag(DragOp::Leave));
        }
        if self.active.take().is_some() {
            out.push(Action::Restore(self.left_at.0, self.left_at.1));
        }
        out
    }

    /// 返回 (是否拦截, 要执行的动作)。
    pub fn handle(&mut self, ev: Input) -> (bool, Vec<Action>) {
        let r = self.on_input(ev);
        if self.active.is_some() && self.active != self.last {
            self.last = self.active.clone();
        }
        r
    }

    /// 用快捷键切到另一台：上次控制的，否则第一台在线的。鼠标被别的软件锁住时靠它离开。
    /// 不是这个快捷键，或没有可去的电脑时返回 None。
    pub fn jump(&mut self, mut key: Key, time: u32, cur: (i32, i32)) -> Option<Vec<Action>> {
        key.scan &= 0xFF;
        let combo = key.vk == VK_HOME && self.held(&[VK_LCONTROL, VK_RCONTROL]) && self.held(&[VK_LMENU, VK_RMENU]);
        if !combo || self.active.is_some() || self.paused || self.buttons_held() {
            return None;
        }
        let ok = |m: &&crate::layout::Machine| self.online.contains(&m.id) && !m.monitors.is_empty();
        let others = || self.layout.machines.iter().skip(1).filter(ok);
        let m = others().find(|m| Some(&m.id) == self.last.as_ref()).or_else(|| others().next())?;
        let s = m.monitors.iter().find(|s| s.primary).unwrap_or(&m.monitors[0]);
        let (x, y) = (s.x + s.w / 2, s.y + s.h / 2);
        let id = m.id.clone();
        self.pos = m.to_canvas(x, y);
        self.left_at = cur;
        self.active = Some(id.clone());
        self.last = self.active.clone();
        // 重复的按下和抬起都不要漏出去
        self.keys.insert(key_id(&key), Held { key, owner: Owner::Nobody, time });
        Some(vec![Action::Park, Action::Send(id, ToClient::Move { x, y })])
    }

    /// 只看条件够不够切过去，不改任何状态。`look_at` 自己也用它判断。
    pub fn can_look(&self, to: &str, time: u32) -> bool {
        // 暂停、按着鼠标键或键盘键时不切
        if self.paused || self.keys_held(time) {
            return false;
        }
        let Some(i) = self.layout.index(to) else { return false };
        // 已经在那台电脑上
        if (i == 0 && self.active.is_none()) || self.active.as_deref() == Some(to) {
            return false;
        }
        if i > 0 {
            // 目标要在线，并且有屏幕信息
            let m = &self.layout.machines[i];
            if !self.online.contains(to) || m.monitors.is_empty() {
                return false;
            }
        }
        true
    }

    /// 看着某台切过去。`to` 可以是主控。条件不满足，或已经在那台时返回 None。
    /// `cur` 只在从主控离开时用，其他时候本机光标停在屏幕中央，不能记进 `left_at`。
    pub fn look_at(&mut self, to: &str, cur: (i32, i32), time: u32) -> Option<Vec<Action>> {
        if !self.can_look(to, time) {
            return None;
        }
        let i = self.layout.index(to)?;
        self.leave();
        if i == 0 {
            // 回主控：不发 ReleaseAll（对方可能正在等文件传完再放下），
            // 只给仍归旧电脑的按键补发抬起
            let old = self.active.take()?;
            let mut acts = self.abandon(&old);
            let (x, y) = inset(&self.layout.machines[0], self.left_at);
            acts.push(Action::Restore(x, y));
            return Some(acts);
        }
        let m = &self.layout.machines[i];
        let (x, y) = inset(m, self.arrive(i));
        let (id, at) = (m.id.clone(), m.to_canvas(x, y));
        self.pos = at;
        let mut acts = vec![];
        match self.active.replace(id.clone()) {
            Some(old) => {
                // 被控到被控：同样不发 ReleaseAll，只补发旧电脑的按键抬起，不用 Park
                acts.extend(self.abandon(&old));
            }
            None => {
                self.left_at = cur;
                acts.push(Action::Park);
            }
        }
        acts.push(Action::Send(id, ToClient::Move { x, y }));
        self.last = self.active.clone();
        Some(acts)
    }

    fn on_input(&mut self, ev: Input) -> (bool, Vec<Action>) {
        match ev {
            Input::Move { cur, pt } => self.on_move(cur, pt),
            Input::Button { button, down } => {
                let owner = if down {
                    self.buttons.insert(button, self.active.clone());
                    self.active.clone()
                } else {
                    self.buttons.remove(&button).unwrap_or(None)
                };
                if button == Button::Left {
                    let was = std::mem::take(&mut self.drag);
                    self.push = 0.0;
                    // 本机没有真的按着左键，抬起交给拖动模块处理
                    if matches!(was, Drag::Carrying(_)) && !down && owner.is_none() {
                        return (true, vec![Action::Drag(DragOp::Drop)]);
                    }
                }
                route(owner, ToClient::Button { button, down })
            }
            Input::Wheel { horizontal, delta } => route(self.active.clone(), ToClient::Wheel { horizontal, delta }),
            Input::Key { key, down, time } => self.on_key(key, down, time),
        }
    }

    fn on_key(&mut self, mut key: Key, down: bool, time: u32) -> (bool, Vec<Action>) {
        key.scan &= 0xFF;
        let id = key_id(&key);
        if !down {
            // 抬起的必须是当初按下的那个键
            return match self.keys.remove(&id) {
                Some(Held { key, owner: Owner::Remote(to), .. }) => (true, vec![Action::Send(to, ToClient::Key { key, down })]),
                Some(Held { owner: Owner::Nobody, .. }) => (true, vec![]),
                _ => (false, vec![]),
            };
        }
        if key.vk == VK_HOME && self.active.is_some() && self.held(&[VK_LCONTROL, VK_RCONTROL]) && self.held(&[VK_LMENU, VK_RMENU]) {
            self.keys.insert(id, Held { key, owner: Owner::Nobody, time });
            self.leave();
            return (true, self.go_home(self.left_at));
        }
        let mut acts = vec![];
        let now = self.active.clone().map_or(Owner::Local, Owner::Remote);
        let (owner, key) = match self.keys.remove(&id) {
            Some(h) if time.wrapping_sub(h.time) < STALE_MS => (h.owner, h.key),
            Some(Held { key: old, owner: Owner::Remote(to), .. }) if Owner::Remote(to.clone()) != now || old.vk != key.vk => {
                // 上次的抬起丢了，补给原来的电脑。小键盘切换 NumLock 后，同一个键的 vk 会变
                acts.push(Action::Send(to, ToClient::Key { key: old, down: false }));
                (now, key)
            }
            _ => (now, key),
        };
        self.keys.insert(id, Held { key, owner: owner.clone(), time });
        match owner {
            Owner::Local => (false, acts),
            Owner::Nobody => (true, acts),
            Owner::Remote(to) => {
                acts.push(Action::Send(to, ToClient::Key { key, down }));
                (true, acts)
            }
        }
    }

    fn held(&self, vks: &[u16]) -> bool {
        self.keys.values().any(|h| vks.contains(&h.key.vk))
    }

    fn active_index(&self) -> Option<usize> {
        self.active.as_ref().and_then(|a| self.layout.index(a))
    }

    /// 回到本机，并让远端松开所有键。调用前先 `leave()` 记下远端光标像素。
    fn go_home(&mut self, at: (i32, i32)) -> Vec<Action> {
        let Some(a) = self.active.take() else { return vec![] };
        let _ = self.abandon(&a);
        // 鼠标键抬起时仍归远端（对方会忽略），本机不会收到多余的抬起
        vec![Action::Send(a, ToClient::ReleaseAll), Action::Restore(at.0, at.1)]
    }

    /// 离开当前电脑：记下光标在这台电脑上的像素位置。主控的位置另由 `left_at` 记。
    fn leave(&mut self) {
        let Some(i) = self.active_index() else { return };
        let m = &self.layout.machines[i];
        let px = m.to_px(self.pos.0, self.pos.1);
        self.spots.insert(m.id.clone(), px);
    }

    /// 归 `id` 的按键改为丢弃，拖动作废。返回要补给旧电脑的按键抬起，顺序固定
    /// （按 vk、scan）：看屏幕切换离开被控时不能发 ReleaseAll，那会让对方放弃
    /// 正在等文件传完的放下。
    fn abandon(&mut self, id: &str) -> Vec<Action> {
        if !matches!(self.drag, Drag::Idle) {
            self.drag = Drag::Refused;
        }
        let mut keys: Vec<Key> = Vec::new();
        for h in self.keys.values_mut() {
            if matches!(&h.owner, Owner::Remote(o) if o == id) {
                h.owner = Owner::Nobody;
                keys.push(h.key);
            }
        }
        keys.sort_by_key(|k| (k.vk, k.scan, k.ext));
        keys.into_iter().map(|key| Action::Send(id.to_string(), ToClient::Key { key, down: false })).collect()
    }

    /// 到 `i` 号被控电脑时把光标放在哪里：上次离开时的像素，没去过就放主屏中央。
    fn arrive(&self, i: usize) -> (i32, i32) {
        let m = &self.layout.machines[i];
        match self.spots.get(&m.id) {
            // 分辨率变了、少了一块屏，就收到最近的屏幕里
            Some(&(x, y)) => m.clamp_px(x, y),
            None => {
                let s = m.monitors.iter().find(|s| s.primary).unwrap_or(&m.monitors[0]);
                (s.x + s.w / 2, s.y + s.h / 2)
            }
        }
    }

    fn on_move(&mut self, cur: (i32, i32), pt: (i32, i32)) -> (bool, Vec<Action>) {
        if self.layout.machines.is_empty() {
            return (false, vec![]);
        }
        let host = &self.layout.machines[0];
        let online = &self.online;
        let layout = &self.layout;
        let usable = |i: usize| i == 0 || online.contains(&layout.machines[i].id);

        let Some(ai) = self.active_index() else {
            if self.paused || (self.buttons_held() && !self.may_drag()) {
                return (false, vec![]);
            }
            let step = layout.step(0, host.to_canvas(cur.0, cur.1), host.to_canvas(pt.0, pt.1), usable);
            let Step::Cross(i, x, y) = step else {
                self.push = 0.0;
                return (false, vec![]);
            };
            if self.buttons_held() {
                let far = ((pt.0 - cur.0) as f64).hypot((pt.1 - cur.1) as f64);
                let acts = self.drag_out(i, (x, y), cur, far);
                return (self.active.is_some(), acts);
            }
            let m = &layout.machines[i];
            let (px, py) = m.to_px(x, y);
            let id = m.id.clone();
            self.pos = (x, y);
            self.left_at = cur;
            self.active = Some(id.clone());
            return (true, vec![Action::Park, Action::Send(id, ToClient::Move { x: px, y: py })]);
        };

        // 按本机缩放换算位移，不同分辨率下手感一致
        let s = host.scale();
        let to = (self.pos.0 + (pt.0 - cur.0) as f64 / s, self.pos.1 + (pt.1 - cur.1) as f64 / s);
        let dragging = self.buttons_held();
        if dragging && self.may_drag() {
            if let Step::Cross(i, x, y) = layout.step(ai, self.pos, to, usable) {
                let far = (to.0 - self.pos.0).hypot(to.1 - self.pos.1);
                let acts = self.drag_out(i, (x, y), self.left_at, far);
                if self.active_index() != Some(ai) {
                    return (true, acts);
                }
                let Step::Stay(x, y) = self.layout.step(ai, self.pos, to, |_| false) else { return (true, acts) };
                self.pos = (x, y);
                let m = &self.layout.machines[ai];
                let (x, y) = m.to_px(x, y);
                let stay = Action::Send(m.id.clone(), ToClient::Move { x, y });
                return (true, std::iter::once(stay).chain(acts).collect());
            }
            self.push = 0.0;
        }
        let (layout, online) = (&self.layout, &self.online);
        let host = &layout.machines[0];
        let usable = |i: usize| i == 0 || online.contains(&layout.machines[i].id);
        let step = layout.step(ai, self.pos, to, |i| !dragging && usable(i));
        match step {
            Step::Stay(x, y) => {
                self.pos = (x, y);
                let (x, y) = layout.machines[ai].to_px(x, y);
                (true, vec![Action::Send(layout.machines[ai].id.clone(), ToClient::Move { x, y })])
            }
            Step::Cross(0, x, y) => {
                let (x, y) = host.to_px(x, y);
                // 按住的键仍归原电脑，由抬起事件释放，不发 ReleaseAll
                self.leave();
                self.active = None;
                (true, vec![Action::Restore(x, y)])
            }
            Step::Cross(i, x, y) => {
                let m = &layout.machines[i];
                let (px, py) = m.to_px(x, y);
                let id = m.id.clone();
                self.leave();
                self.pos = (x, y);
                self.active = Some(id.clone());
                (true, vec![Action::Send(id, ToClient::Move { x: px, y: py })])
            }
        }
    }
}

impl Engine {
    /// 只按着左键，并且没有确认过“不是拖内容”。
    fn may_drag(&self) -> bool {
        self.buttons.len() == 1 && self.buttons.contains_key(&Button::Left) && !matches!(self.drag, Drag::Refused)
    }

    /// 按着左键推向 `i` 号电脑。
    fn drag_out(&mut self, i: usize, at: (f64, f64), cur: (i32, i32), far: f64) -> Vec<Action> {
        if let Drag::Carrying(id) = self.drag {
            let leave = match &self.active {
                Some(a) => Action::Send(a.clone(), ToClient::DragLeave),
                None => Action::Drag(DragOp::Leave),
            };
            let mut acts = vec![leave];
            acts.extend(self.carry(i, at, cur, id));
            return acts;
        }
        self.push += far;
        let target = self.layout.machines[i].id.clone();
        if let Drag::Probing { to, at: a, cur: c, .. } = &mut self.drag {
            (*to, *a, *c) = (target, at, cur);
            return vec![];
        }
        if self.push < PUSH {
            return vec![];
        }
        self.probe_no = self.probe_no.wrapping_add(1);
        let (no, from) = (self.probe_no, self.active.clone());
        self.drag = Drag::Probing { no, from: from.clone(), to: target.clone(), at, cur };
        vec![Action::Probe { no, from, to: target }]
    }

    /// Probe 的答复。`from` 必须是当初问的那台。
    pub fn probed(&mut self, from: Option<&str>, no: u32, id: Option<u64>) -> Vec<Action> {
        let Drag::Probing { no: n, from: f, to, at, cur } = &self.drag else { return vec![] };
        if *n != no || f.as_deref() != from {
            return vec![];
        }
        let (to, at, cur) = (to.clone(), *at, *cur);
        self.drag = Drag::Refused;
        let Some(id) = id else { return vec![] };
        let Some(i) = self.layout.index(&to).filter(|i| *i == 0 || self.online.contains(&to)) else { return vec![] };
        // 问话期间可能又按了别的键、暂停了，或已经回到本机
        if self.paused || self.active.as_deref() != from || self.buttons.len() != 1 || !self.buttons.contains_key(&Button::Left) {
            return vec![];
        }
        self.drag = Drag::Carrying(id);
        let mut acts = vec![Action::Fetch { from: from.map(str::to_string), id }];
        acts.extend(self.carry(i, at, cur, id));
        acts
    }

    /// 带着内容过到 `i` 号电脑。
    fn carry(&mut self, i: usize, at: (f64, f64), cur: (i32, i32), id: u64) -> Vec<Action> {
        let m = &self.layout.machines[i];
        let (x, y) = m.to_px(at.0, at.1);
        if i == 0 {
            self.leave();
            self.active = None;
            self.buttons.insert(Button::Left, None);
            return vec![Action::Restore(x, y), Action::Drag(DragOp::Enter(id))];
        }
        let to = m.id.clone();
        let mut acts = vec![];
        if self.active.is_none() {
            self.left_at = cur;
            acts.push(Action::Park);
        } else {
            // 从一台被控拖到另一台：记下原来那台的光标像素
            self.leave();
        }
        self.pos = at;
        self.active = Some(to.clone());
        // 抬起要发给新电脑
        self.buttons.insert(Button::Left, Some(to.clone()));
        acts.push(Action::Send(to.clone(), ToClient::Move { x, y }));
        acts.push(Action::Send(to, ToClient::DragEnter { id }));
        acts
    }
}

fn route(owner: Option<String>, msg: ToClient) -> (bool, Vec<Action>) {
    match owner {
        Some(id) => (true, vec![Action::Send(id, msg)]),
        None => (false, vec![]),
    }
}

/// 看屏幕切过去时，光标离屏幕边缘至少这么多像素。再乘以屏幕缩放：放大 200% 的屏上，
/// 鼠标走同样的距离，像素要多一倍
const INSET: i32 = 40;

/// 把落点收进屏幕里面。推边缘离开时记下的位置正好在边上，照原样放回去，
/// 轻轻一动又会跳走。只给看屏幕切换用，快捷键仍回到原来的像素。
fn inset(m: &crate::layout::Machine, at: (i32, i32)) -> (i32, i32) {
    let (x, y) = m.clamp_px(at.0, at.1);
    let Some(s) = m.monitors.iter().find(|s| x >= s.x && x < s.x + s.w && y >= s.y && y < s.y + s.h) else { return (x, y) };
    // 屏幕再小也不能越过中线
    let far = (INSET as f64 * s.scale.clamp(1.0, 5.0)).round() as i32;
    let (ex, ey) = (far.min((s.w - 1) / 2), far.min((s.h - 1) / 2));
    (x.clamp(s.x + ex, s.x + s.w - 1 - ex), y.clamp(s.y + ey, s.y + s.h - 1 - ey))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::{example, mach, mon};

    const A: Key = Key { vk: 0x41, scan: 0x1E, ext: false };
    const CTRL: Key = Key { vk: VK_LCONTROL, scan: 0x1D, ext: false };
    const ALT: Key = Key { vk: VK_LMENU, scan: 0x38, ext: false };
    const HOME: Key = Key { vk: VK_HOME, scan: 0x47, ext: true };

    fn engine() -> Engine {
        let mut e = Engine::default();
        e.update(example(), HashSet::from(["pc1".to_string()]), false);
        e
    }
    fn mv(e: &mut Engine, cur: (i32, i32), d: (i32, i32)) -> (bool, Vec<Action>) {
        e.handle(Input::Move { cur, pt: (cur.0 + d.0, cur.1 + d.1) })
    }
    fn key(e: &mut Engine, key: Key, down: bool, time: u32) -> (bool, Vec<Action>) {
        e.handle(Input::Key { key, down, time })
    }
    fn to_pc1(e: &mut Engine) {
        assert!(mv(e, (2880, 0), (0, -5)).0);
        assert_eq!(e.active(), Some("pc1"));
    }
    fn sent(m: ToClient) -> (bool, Vec<Action>) {
        (true, vec![Action::Send("pc1".into(), m)])
    }

    #[test]
    fn user_scenario_keyboard_follows_mouse() {
        let mut e = engine();
        assert_eq!(key(&mut e, A, true, 0), (false, vec![]));
        assert_eq!(key(&mut e, A, false, 10), (false, vec![]));

        let (swallow, acts) = mv(&mut e, (2880, 0), (0, -5));
        assert!(swallow);
        assert_eq!(acts, vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 1920, y: 2158 })]);

        assert_eq!(key(&mut e, A, true, 20), sent(ToClient::Key { key: A, down: true }));
        assert_eq!(key(&mut e, A, false, 30), sent(ToClient::Key { key: A, down: false }));

        // 1.0 缩放的 10 像素 = 2.0 缩放的 20 像素
        assert_eq!(mv(&mut e, (500, 500), (10, -10)), sent(ToClient::Move { x: 1940, y: 2138 }));

        let (swallow, acts) = mv(&mut e, (500, 500), (0, 100));
        assert!(swallow);
        assert_eq!(acts, vec![Action::Restore(2890, 1)]);
        assert_eq!(key(&mut e, A, true, 40), (false, vec![]));
    }

    #[test]
    fn key_released_where_it_was_pressed() {
        let mut e = engine();
        key(&mut e, CTRL, true, 0);
        to_pc1(&mut e);
        assert_eq!(key(&mut e, CTRL, false, 100), (false, vec![]));

        key(&mut e, A, true, 200);
        mv(&mut e, (500, 500), (0, 100));
        assert_eq!(e.active(), None);
        // 自动重复和抬起仍发给电脑1
        assert_eq!(key(&mut e, A, true, 230), sent(ToClient::Key { key: A, down: true }));
        assert_eq!(key(&mut e, A, false, 260), sent(ToClient::Key { key: A, down: false }));
    }

    #[test]
    fn hotkey_jumps_out_when_mouse_is_locked() {
        let mut e = engine();
        assert!(e.jump(HOME, 2, (5, 5)).is_none(), "没按 Ctrl+Alt");
        key(&mut e, CTRL, true, 0);
        key(&mut e, ALT, true, 1);
        let acts = e.jump(HOME, 2, (5, 5)).unwrap();
        assert_eq!(acts, vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 1920, y: 1080 })]);
        assert_eq!(key(&mut e, HOME, false, 3), (true, vec![]));
        // 修饰键在本机按下，就在本机抬起；之后打字去远端
        assert_eq!(key(&mut e, CTRL, false, 4), (false, vec![]));
        assert_eq!(key(&mut e, ALT, false, 5), (false, vec![]));
        assert_eq!(key(&mut e, A, true, 6), sent(ToClient::Key { key: A, down: true }));
        // 同一个快捷键回来，光标回到原处
        key(&mut e, CTRL, true, 7);
        key(&mut e, ALT, true, 8);
        assert!(key(&mut e, HOME, true, 9).1.contains(&Action::Restore(5, 5)));

        let mut e = engine();
        e.update(example(), HashSet::new(), false);
        key(&mut e, CTRL, true, 0);
        key(&mut e, ALT, true, 1);
        assert!(e.jump(HOME, 2, (5, 5)).is_none(), "对方不在线");
    }

    #[test]
    fn lost_key_up_does_not_misroute_forever() {
        let mut e = engine();
        key(&mut e, A, true, 0);
        to_pc1(&mut e);
        assert_eq!(key(&mut e, A, true, 5000), sent(ToClient::Key { key: A, down: true }));
    }

    #[test]
    fn no_crossing_while_dragging_either_direction() {
        let mut e = engine();
        let down = Input::Button { button: Button::Left, down: true };
        let up = Input::Button { button: Button::Left, down: false };
        assert!(!e.handle(down).0);
        assert_eq!(mv(&mut e, (2880, 0), (0, -5)), (false, vec![]));
        assert!(!e.handle(up).0);
        to_pc1(&mut e);
        assert!(e.handle(down).0);
        mv(&mut e, (500, 500), (0, 100));
        e.probed(Some("pc1"), 1, None);
        mv(&mut e, (500, 500), (0, 100));
        assert_eq!(e.active(), Some("pc1"));
        assert_eq!(e.handle(up), sent(ToClient::Button { button: Button::Left, down: false }));
        mv(&mut e, (500, 500), (0, 100));
        assert_eq!(e.active(), None);
    }

    const DOWN: Input = Input::Button { button: Button::Left, down: true };
    const UP: Input = Input::Button { button: Button::Left, down: false };

    /// 从本机拖着内容 7 过到电脑1。
    fn carry_to_pc1(e: &mut Engine) {
        e.handle(DOWN);
        assert_eq!(mv(e, (2880, 0), (0, -5)), (false, vec![]), "轻轻碰到边缘不算");
        assert_eq!(mv(e, (2880, 0), (0, -8)), (false, vec![Action::Probe { no: 1, from: None, to: "pc1".into() }]));
        assert_eq!(mv(e, (2880, 0), (0, -8)), (false, vec![]), "不重复问");
        let acts = e.probed(None, 1, Some(7));
        assert!(matches!(
            &acts[..],
            [Action::Fetch { from: None, id: 7 }, Action::Park, Action::Send(_, ToClient::Move { .. }), Action::Send(_, ToClient::DragEnter { id: 7 })]
        ));
        assert_eq!(e.active(), Some("pc1"));
    }

    #[test]
    fn drag_content_to_remote_and_drop() {
        let mut e = engine();
        carry_to_pc1(&mut e);
        assert!(mv(&mut e, (500, 500), (10, -10)).0);
        assert_eq!(e.handle(UP), sent(ToClient::Button { button: Button::Left, down: false }));
        // 之后一切照旧
        mv(&mut e, (500, 500), (0, 100));
        assert_eq!(e.active(), None);
        assert_eq!(e.handle(DOWN), (false, vec![]));
        assert_eq!(e.handle(UP), (false, vec![]));
    }

    #[test]
    fn drag_there_and_back_drops_locally() {
        let mut e = engine();
        carry_to_pc1(&mut e);
        let (swallow, acts) = mv(&mut e, (500, 500), (0, 100));
        assert!(swallow);
        assert!(matches!(
            &acts[..],
            [Action::Send(_, ToClient::DragLeave), Action::Restore(..), Action::Drag(DragOp::Enter(7))]
        ));
        assert_eq!(e.handle(UP), (true, vec![Action::Drag(DragOp::Drop)]), "本机没按着，抬起不能漏进系统");
        assert_eq!(e.handle(DOWN), (false, vec![]));
    }

    #[test]
    fn drag_from_remote_to_host() {
        let mut e = engine();
        to_pc1(&mut e);
        assert!(e.handle(DOWN).0);
        let (_, acts) = mv(&mut e, (500, 500), (0, 100));
        assert!(matches!(&acts[..], [Action::Send(_, ToClient::Move { .. }), Action::Probe { no: 1, from: Some(_), .. }]));
        assert!(e.probed(None, 1, Some(9)).is_empty(), "别的电脑冒充答复无效");
        assert!(e.probed(Some("pc1"), 2, Some(9)).is_empty());
        let acts = e.probed(Some("pc1"), 1, Some(9));
        assert!(matches!(&acts[..], [Action::Fetch { .. }, Action::Restore(..), Action::Drag(DragOp::Enter(9))]));
        assert_eq!(e.active(), None);
    }

    #[test]
    fn drag_answers_that_come_too_late_are_ignored() {
        let mut e = engine();
        e.handle(DOWN);
        mv(&mut e, (2880, 0), (0, -20));
        assert_eq!(e.handle(UP), (false, vec![]));
        assert!(e.probed(None, 1, Some(7)).is_empty());
        assert_eq!(e.active(), None);
        // 拖窗口：问一次就不再问，直到松手
        e.handle(DOWN);
        mv(&mut e, (2880, 0), (0, -20));
        assert!(e.probed(None, 2, None).is_empty());
        assert_eq!(mv(&mut e, (2880, 0), (0, -50)), (false, vec![]));
        e.handle(UP);
        to_pc1(&mut e);
    }

    #[test]
    fn losing_the_target_while_carrying_is_clean() {
        let mut e = engine();
        carry_to_pc1(&mut e);
        let acts = e.update(example(), HashSet::new(), false);
        assert!(acts.contains(&Action::Send("pc1".into(), ToClient::ReleaseAll)));
        assert_eq!(e.active(), None);
        assert!(e.handle(UP).0, "本机不应收到没有按下的抬起");
        let mut e = engine();
        carry_to_pc1(&mut e);
        mv(&mut e, (500, 500), (0, 100));
        assert!(e.desktop_switched().contains(&Action::Drag(DragOp::Leave)));
    }

    #[test]
    fn disconnect_returns_control_to_where_it_left() {
        let mut e = engine();
        to_pc1(&mut e);
        key(&mut e, A, true, 0);
        let acts = e.update(example(), HashSet::new(), false);
        assert!(acts.contains(&Action::Restore(2880, 0)));
        assert_eq!(e.active(), None);
        // 还按着的键不能漏进本机
        assert!(key(&mut e, A, true, 30).0);
        assert!(key(&mut e, A, false, 60).0);
        assert!(!key(&mut e, A, true, 90).0);
    }

    #[test]
    fn hotkey_forces_return() {
        let mut e = engine();
        to_pc1(&mut e);
        key(&mut e, CTRL, true, 0);
        key(&mut e, ALT, true, 10);
        let (swallow, acts) = key(&mut e, HOME, true, 20);
        assert!(swallow);
        assert_eq!(acts, vec![Action::Send("pc1".into(), ToClient::ReleaseAll), Action::Restore(2880, 0)]);
        for k in [HOME, ALT, CTRL] {
            assert!(key(&mut e, k, false, 30).0, "本机不应收到没有按下的抬起");
        }
        assert!(!key(&mut e, A, true, 40).0);
    }

    #[test]
    fn pause_blocks_and_recalls() {
        let mut e = engine();
        to_pc1(&mut e);
        assert!(!e.update(example(), HashSet::from(["pc1".into()]), true).is_empty());
        assert_eq!(e.active(), None);
        assert_eq!(mv(&mut e, (2880, 0), (0, -5)), (false, vec![]));
    }

    #[test]
    fn desktop_switch_releases_everything() {
        let mut e = engine();
        to_pc1(&mut e);
        key(&mut e, CTRL, true, 0);
        let acts = e.desktop_switched();
        assert_eq!(acts, vec![Action::Send("pc1".into(), ToClient::ReleaseAll), Action::Restore(2880, 0)]);
        assert!(!key(&mut e, CTRL, true, 10).0);
    }

    #[test]
    fn remote_to_remote() {
        let mut l = example();
        l.machines.push(mach("pc3", 3840.0, -1080.0, vec![mon(0, 0, 1920, 1080, 1.0, true)]));
        let mut e = Engine::default();
        e.update(l, HashSet::from(["pc1".into(), "pc3".into()]), false);
        to_pc1(&mut e);
        let (_, acts) = mv(&mut e, (500, 500), (3000, -300));
        assert_eq!(e.active(), Some("pc3"));
        assert!(matches!(&acts[..], [Action::Send(id, ToClient::Move { x: 1, .. })] if id == "pc3"));
    }

    #[test]
    fn layout_edit_keeps_remote_cursor_pixel() {
        let mut e = engine();
        to_pc1(&mut e);
        let mut l = example();
        l.machines[1].ox -= 300.0;
        assert!(e.update(l, HashSet::from(["pc1".into()]), false).is_empty());
        assert_eq!(mv(&mut e, (500, 500), (0, -1)), sent(ToClient::Move { x: 1920, y: 2156 }));
    }

    #[test]
    fn numpad_key_released_even_if_vk_changed() {
        let mut e = engine();
        to_pc1(&mut e);
        let num7 = Key { vk: 0x67, scan: 0x47, ext: false };
        key(&mut e, num7, true, 0);
        let as_home = Key { vk: VK_HOME, ..num7 };
        assert_eq!(key(&mut e, as_home, false, 10), sent(ToClient::Key { key: num7, down: false }));
    }

    #[test]
    fn synthetic_shift_pairs_with_real_shift() {
        let mut e = engine();
        to_pc1(&mut e);
        let shift = Key { vk: 0xA0, scan: 0x2A, ext: false };
        key(&mut e, shift, true, 0);
        let fake = Key { scan: 0x22A, ..shift };
        assert_eq!(key(&mut e, fake, false, 10), sent(ToClient::Key { key: shift, down: false }));
        assert_eq!(key(&mut e, fake, true, 20), sent(ToClient::Key { key: shift, down: true }));
        assert_eq!(key(&mut e, shift, false, 30), sent(ToClient::Key { key: shift, down: false }));
    }

    #[test]
    fn nothing_is_sent_after_release_all() {
        let mut e = engine();
        to_pc1(&mut e);
        for (k, t) in [(CTRL, 0), (ALT, 10), (HOME, 20)] {
            key(&mut e, k, true, t);
        }
        assert_eq!(key(&mut e, HOME, true, 520), (true, vec![]));
        assert_eq!(key(&mut e, HOME, false, 560), (true, vec![]));
    }

    #[test]
    fn stale_remote_key_is_released_there() {
        let mut e = engine();
        to_pc1(&mut e);
        key(&mut e, A, true, 0);
        mv(&mut e, (500, 500), (0, 100));
        let (swallow, acts) = key(&mut e, A, true, 9000);
        assert!(!swallow);
        assert_eq!(acts, vec![Action::Send("pc1".into(), ToClient::Key { key: A, down: false })]);
    }

    /// 三台：例子里的主控和 pc1，再加一台贴在主控右边的 pc3。
    fn three() -> Layout {
        let mut l = example();
        l.machines.push(mach("pc3", 3840.0, 0.0, vec![mon(0, 0, 1920, 1080, 1.0, true)]));
        l
    }
    /// 三台：例子里的主控和 pc1，再加一台贴在 pc1 右边的 pc3。
    fn side_by_side() -> Layout {
        let mut l = example();
        l.machines.push(mach("pc3", 3840.0, -1080.0, vec![mon(0, 0, 1920, 1080, 1.0, true)]));
        l
    }
    fn three_engine() -> Engine {
        let mut e = Engine::default();
        e.update(three(), HashSet::from(["pc1".into(), "pc3".into()]), false);
        e
    }
    /// 在当前的被控电脑上把光标移到像素 `px`。
    fn goto_px(e: &mut Engine, px: (i32, i32)) {
        let id = e.active().unwrap().to_string();
        let i = e.layout.index(&id).unwrap();
        let (x, y) = e.layout.machines[i].to_canvas(px.0, px.1);
        // 主控缩放是 1.0，位移和画布坐标一样
        let d = ((x - e.pos.0).round() as i32, (y - e.pos.1).round() as i32);
        let (swallow, acts) = mv(e, (500, 500), d);
        assert!(swallow);
        assert_eq!(acts, vec![Action::Send(id, ToClient::Move { x: px.0, y: px.1 })]);
    }
    fn drag_name(d: &Drag) -> &'static str {
        match d {
            Drag::Idle => "idle",
            Drag::Probing { .. } => "probing",
            Drag::Refused => "refused",
            Drag::Carrying(_) => "carrying",
        }
    }
    /// 引擎全部状态的快照，用来确认被拒绝的切换什么都没改。
    fn snapshot(e: &Engine) -> String {
        let mut online: Vec<&str> = e.online.iter().map(String::as_str).collect();
        online.sort();
        let mut keys: Vec<_> = e.keys.iter().collect();
        keys.sort_by_key(|(k, _)| **k);
        let keys: Vec<String> = keys.into_iter().map(|(_, h)| format!("{:?} {:?} {}", h.key, h.owner, h.time)).collect();
        format!(
            "{:?}|{:?}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{}|{}|{}|{:?}",
            e.layout, online, e.paused, e.active, e.pos, e.left_at, e.spots, keys, e.buttons, e.push, e.probe_no, drag_name(&e.drag), e.last,
        )
    }

    #[test]
    fn look_from_host_to_client() {
        let mut e = three_engine();
        assert_eq!(
            e.look_at("pc1", (123, 456), 0),
            Some(vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 1920, y: 1080 })])
        );
        assert_eq!(e.active(), Some("pc1"));
        // 之后 Ctrl+Alt+Home 回到 cur
        key(&mut e, CTRL, true, 10);
        key(&mut e, ALT, true, 20);
        let (swallow, acts) = key(&mut e, HOME, true, 30);
        assert!(swallow);
        assert_eq!(acts, vec![Action::Send("pc1".into(), ToClient::ReleaseAll), Action::Restore(123, 456)]);
        assert_eq!(e.active(), None);
    }

    #[test]
    fn look_back_to_host() {
        let mut e = three_engine();
        assert_eq!(
            e.look_at("pc1", (123, 456), 0),
            Some(vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 1920, y: 1080 })])
        );
        // 回主控：不发 ReleaseAll（对方可能正在等文件传完放下），光标回到离开时的位置，不是 cur
        assert_eq!(e.look_at("pc2", (9, 9), 100), Some(vec![Action::Restore(123, 456)]));
        assert_eq!(e.active(), None);
    }

    #[test]
    fn look_between_clients() {
        let mut e = three_engine();
        to_pc1(&mut e);
        // pc1 → pc3：不发 ReleaseAll，把光标发给 pc3，没有 Park
        assert_eq!(
            e.look_at("pc3", (999, 999), 0),
            Some(vec![Action::Send("pc3".into(), ToClient::Move { x: 960, y: 540 })])
        );
        assert_eq!(e.active(), Some("pc3"));
        // 回主控，回到最初离开主控的位置（收进边缘 40 像素），而不是传给 look_at 的 cur
        assert_eq!(e.look_at("pc2", (999, 999), 100), Some(vec![Action::Restore(2880, 40)]));
        assert_eq!(e.active(), None);
    }

    #[test]
    fn old_keys_do_not_reach_either_pc() {
        let mut e = three_engine();
        to_pc1(&mut e);
        assert_eq!(key(&mut e, A, true, 0), sent(ToClient::Key { key: A, down: true }));
        // 11 秒没有重复，当作抬起丢失，可以切走
        let acts = e.look_at("pc3", (1, 1), 11_000).unwrap();
        assert_eq!(
            acts,
            vec![
                Action::Send("pc1".into(), ToClient::Key { key: A, down: false }),
                Action::Send("pc3".into(), ToClient::Move { x: 960, y: 540 }),
            ]
        );
        // 之后真的抬起时两边都不发
        assert_eq!(key(&mut e, A, false, 11_010), (true, vec![]));
    }

    #[test]
    fn returns_where_the_cursor_was() {
        let at = (300, 400);
        let back = Some(vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 300, y: 400 })]);

        // 推边缘离开
        let mut e = three_engine();
        to_pc1(&mut e);
        goto_px(&mut e, at);
        assert!(mv(&mut e, (500, 500), (0, 2000)).0);
        assert_eq!(e.active(), None);
        assert_eq!(e.look_at("pc1", (1, 1), 0), back);

        // 快捷键离开
        let mut e = three_engine();
        to_pc1(&mut e);
        goto_px(&mut e, at);
        key(&mut e, CTRL, true, 0);
        key(&mut e, ALT, true, 1);
        assert!(key(&mut e, HOME, true, 2).0);
        for (k, t) in [(HOME, 3), (ALT, 4), (CTRL, 5)] {
            assert!(key(&mut e, k, false, t).0);
        }
        assert_eq!(e.active(), None);
        assert_eq!(e.look_at("pc1", (1, 1), 6), back);

        // 看着别的电脑离开
        let mut e = three_engine();
        to_pc1(&mut e);
        goto_px(&mut e, at);
        assert!(e.look_at("pc3", (1, 1), 0).is_some());
        assert_eq!(
            e.look_at("pc1", (1, 1), 0),
            Some(vec![Action::Send("pc1".into(), ToClient::Move { x: 300, y: 400 })])
        );

        // 桌面切走
        let mut e = three_engine();
        to_pc1(&mut e);
        goto_px(&mut e, at);
        assert!(e.desktop_switched().contains(&Action::Send("pc1".into(), ToClient::ReleaseAll)));
        assert_eq!(e.active(), None);
        assert_eq!(e.look_at("pc1", (1, 1), 0), back);
    }

    #[test]
    fn remembered_spot_survives_layout_change() {
        let mut e = three_engine();
        to_pc1(&mut e);
        goto_px(&mut e, (2000, 1500));
        assert!(e.look_at("pc2", (1, 1), 0).is_some());
        // pc1 换成 1280×720，原来记的 (2000, 1500) 越界，收回来，再离边 40 像素
        let mut l = three();
        l.machines[1].monitors = vec![mon(0, 0, 1280, 720, 1.0, true)];
        assert!(e.update(l, HashSet::from(["pc1".into(), "pc3".into()]), false).is_empty());
        assert_eq!(
            e.look_at("pc1", (1, 1), 0),
            Some(vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 1239, y: 679 })])
        );
    }

    #[test]
    fn disconnect_remembers_the_old_layout_pixel() {
        let mut e = three_engine();
        to_pc1(&mut e);
        goto_px(&mut e, (300, 400));
        // pc1 断线，同时布局里 pc1 的偏移也变了：记下的必须是换布局之前的像素
        let mut l = three();
        l.machines[1].ox -= 300.0;
        let acts = e.update(l.clone(), HashSet::from(["pc3".into()]), false);
        assert!(acts.contains(&Action::Send("pc1".into(), ToClient::ReleaseAll)));
        assert_eq!(e.active(), None);
        // pc1 回来后，光标还在 (300, 400)
        assert!(e.update(l, HashSet::from(["pc1".into(), "pc3".into()]), false).is_empty());
        assert_eq!(
            e.look_at("pc1", (1, 1), 0),
            Some(vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 300, y: 400 })])
        );
    }

    #[test]
    fn look_is_refused() {
        // 暂停
        let mut e = three_engine();
        e.update(three(), HashSet::from(["pc1".into(), "pc3".into()]), true);
        let before = snapshot(&e);
        assert_eq!(e.look_at("pc1", (1, 1), 0), None);
        assert_eq!(snapshot(&e), before);

        // 按着左键
        let mut e = three_engine();
        assert_eq!(e.handle(DOWN), (false, vec![]));
        let before = snapshot(&e);
        assert_eq!(e.look_at("pc1", (1, 1), 0), None);
        assert_eq!(snapshot(&e), before);

        // 按着 A，还没到 10 秒
        let mut e = three_engine();
        key(&mut e, A, true, 1000);
        let before = snapshot(&e);
        assert_eq!(e.look_at("pc1", (1, 1), 6000), None);
        assert_eq!(snapshot(&e), before);

        // 目标离线
        let mut e = Engine::default();
        e.update(three(), HashSet::from(["pc3".into()]), false);
        let before = snapshot(&e);
        assert_eq!(e.look_at("pc1", (1, 1), 0), None);
        assert_eq!(snapshot(&e), before);

        // 目标不在布局
        let mut e = three_engine();
        let before = snapshot(&e);
        assert_eq!(e.look_at("pc9", (1, 1), 0), None);
        assert_eq!(snapshot(&e), before);

        // 目标就是当前电脑
        let mut e = three_engine();
        let before = snapshot(&e);
        assert_eq!(e.look_at("pc2", (1, 1), 0), None, "就在主控");
        assert_eq!(snapshot(&e), before);
        assert!(e.look_at("pc1", (1, 1), 0).is_some());
        let before = snapshot(&e);
        assert_eq!(e.look_at("pc1", (1, 1), 0), None, "已经在 pc1");
        assert_eq!(snapshot(&e), before);

        // 正在带内容
        let mut e = three_engine();
        carry_to_pc1(&mut e);
        let before = snapshot(&e);
        assert_eq!(e.look_at("pc3", (1, 1), 0), None);
        assert_eq!(snapshot(&e), before);
    }

    #[test]
    fn look_at_unknown_or_empty_name() {
        let mut e = three_engine();
        to_pc1(&mut e);
        let before = snapshot(&e);
        assert_eq!(e.look_at("", (1, 1), 0), None);
        assert_eq!(e.look_at("pc9", (1, 1), 0), None);
        assert_eq!(snapshot(&e), before);
    }

    #[test]
    fn held_key_expires_across_tick_wrap() {
        let mut e = three_engine();
        to_pc1(&mut e);
        let down = u32::MAX - 100;
        assert_eq!(key(&mut e, A, true, down), sent(ToClient::Key { key: A, down: true }));
        assert!(e.keys_held(down.wrapping_add(4000)), "4 秒后还算按着");
        assert!(e.keys_held(down.wrapping_add(9999)), "不到 10 秒");
        assert!(!e.keys_held(down.wrapping_add(10_000)), "满 10 秒就不算");
        assert!(!e.keys_held(down.wrapping_add(11_000)), "11 秒后不算");
        assert!(e.keys_held(down - 16), "查询的时间略早于按下");
    }

    #[test]
    fn pc_without_screens_is_refused() {
        let mut e = three_engine();
        let mut l = three();
        l.machines[2].monitors.clear();
        e.update(l, HashSet::from(["pc1".into(), "pc3".into()]), false);
        let before = snapshot(&e);
        assert_eq!(e.look_at("pc3", (1, 1), 0), None);
        assert_eq!(snapshot(&e), before);
    }

    #[test]
    fn first_visit_lands_on_the_primary_screen() {
        let mut e = three_engine();
        let mut l = three();
        l.machines[2].monitors = vec![mon(0, 0, 1280, 720, 1.0, false), mon(1280, 200, 1920, 1080, 1.0, true)];
        e.update(l, HashSet::from(["pc1".into(), "pc3".into()]), false);
        assert_eq!(
            e.look_at("pc3", (1, 1), 0),
            Some(vec![Action::Park, Action::Send("pc3".into(), ToClient::Move { x: 2240, y: 740 })])
        );
    }

    #[test]
    fn keys_of_other_pcs_keep_their_owner() {
        // A 在 pc1 上按下，B 在主控上按下，都没等到抬起；去 pc3 再回来，只丢弃归 pc3 的键
        let b = Key { vk: 0x42, scan: 0x30, ext: false };
        let c = Key { vk: 0x43, scan: 0x2E, ext: false };
        let mut e = three_engine();
        to_pc1(&mut e);
        key(&mut e, A, true, 0);
        assert!(mv(&mut e, (500, 500), (0, 2000)).0);
        assert_eq!(e.active(), None);
        assert_eq!(key(&mut e, b, true, 100), (false, vec![]));
        assert!(e.look_at("pc3", (1, 1), 11_000).is_some());
        assert!(key(&mut e, c, true, 11_100).0);
        assert!(e.look_at("pc2", (1, 1), 22_000).is_some());
        assert_eq!(key(&mut e, c, false, 22_010), (true, vec![]));
        assert_eq!(key(&mut e, A, false, 22_020), sent(ToClient::Key { key: A, down: false }));
        assert_eq!(key(&mut e, b, false, 22_030), (false, vec![]));
    }

    #[test]
    fn hotkey_home_cancels_the_drag() {
        let mut e = three_engine();
        to_pc1(&mut e);
        goto_px(&mut e, (300, 400));
        e.handle(DOWN);
        mv(&mut e, (500, 500), (0, 2000));
        assert_eq!(drag_name(&e.drag), "probing");
        key(&mut e, CTRL, true, 0);
        key(&mut e, ALT, true, 1);
        assert!(key(&mut e, HOME, true, 2).0);
        assert_eq!((e.active(), drag_name(&e.drag)), (None, "refused"));
    }

    #[test]
    fn mouse_button_never_expires() {
        let mut e = three_engine();
        assert_eq!(e.handle(DOWN), (false, vec![]));
        assert!(e.keys_held(0));
        assert!(e.keys_held(u32::MAX / 2));
        assert!(e.keys_held(u32::MAX));
        assert_eq!(e.handle(UP), (false, vec![]));
        assert!(!e.keys_held(1_000_000));
    }

    #[test]
    fn spots_are_forgotten_with_the_pc() {
        let mut e = three_engine();
        to_pc1(&mut e);
        goto_px(&mut e, (300, 400));
        assert!(e.look_at("pc2", (1, 1), 0).is_some());
        // pc1 从布局里删掉，位置记录也删掉
        let mut l = three();
        l.machines.remove(1);
        assert!(e.update(l, HashSet::from(["pc3".into()]), false).is_empty());
        assert!(e.spots.is_empty());
        // 重新加回来就放在主屏中央
        assert!(e.update(three(), HashSet::from(["pc1".into(), "pc3".into()]), false).is_empty());
        assert_eq!(
            e.look_at("pc1", (1, 1), 0),
            Some(vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 1920, y: 1080 })])
        );
    }

    #[test]
    fn three_way_tour() {
        let mut e = three_engine();
        // 主控 → pc1：主屏中央
        assert_eq!(
            e.look_at("pc1", (300, 200), 0),
            Some(vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 1920, y: 1080 })])
        );
        assert_eq!(e.last.as_deref(), Some("pc1"));
        goto_px(&mut e, (300, 400));
        // pc1 → pc3：无 Park、不发 ReleaseAll，pc3 主屏中央
        assert_eq!(
            e.look_at("pc3", (0, 0), 100),
            Some(vec![Action::Send("pc3".into(), ToClient::Move { x: 960, y: 540 })])
        );
        assert_eq!(e.last.as_deref(), Some("pc3"));
        goto_px(&mut e, (100, 200));
        // pc3 → 主控：回到最初离开主控的位置 (300, 200)
        assert_eq!(e.look_at("pc2", (0, 0), 200), Some(vec![Action::Restore(300, 200)]));
        assert_eq!(e.active(), None);
        assert_eq!(e.last.as_deref(), Some("pc3"), "回主控后 last 不变");
        // 再回去，两台都还记得自己的位置
        assert_eq!(
            e.look_at("pc1", (0, 0), 300),
            Some(vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 300, y: 400 })])
        );
        assert_eq!(e.pos, e.layout.machines[1].to_canvas(300, 400));
        assert_eq!(
            e.look_at("pc3", (0, 0), 400),
            Some(vec![Action::Send("pc3".into(), ToClient::Move { x: 100, y: 200 })])
        );
        assert_eq!(e.pos, e.layout.machines[2].to_canvas(100, 200));
    }

    #[test]
    fn edge_to_other_client_remembers_the_spot() {
        let mut e = Engine::default();
        e.update(side_by_side(), HashSet::from(["pc1".into(), "pc3".into()]), false);
        to_pc1(&mut e);
        goto_px(&mut e, (2000, 1500));
        // 从 pc1 右边推到 pc3
        let (swallow, acts) = mv(&mut e, (500, 500), (2000, 0));
        assert!(swallow);
        assert_eq!(e.active(), Some("pc3"));
        assert!(matches!(&acts[..], [Action::Send(id, ToClient::Move { x: 1, y: 750 })] if id == "pc3"));
        assert_eq!(
            e.look_at("pc1", (1, 1), 0),
            Some(vec![Action::Send("pc1".into(), ToClient::Move { x: 2000, y: 1500 })])
        );
    }

    #[test]
    fn dragging_content_home_remembers_the_spot() {
        let mut e = three_engine();
        to_pc1(&mut e);
        goto_px(&mut e, (300, 400));
        assert!(e.handle(DOWN).0);
        let (_, acts) = mv(&mut e, (500, 500), (0, 1000));
        assert!(matches!(&acts[..], [Action::Send(..), Action::Probe { no: 1, from: Some(_), .. }]));
        let acts = e.probed(Some("pc1"), 1, Some(9));
        assert!(matches!(&acts[..], [Action::Fetch { .. }, Action::Restore(..), Action::Drag(DragOp::Enter(9))]));
        assert_eq!(e.active(), None);
        assert_eq!(e.handle(UP), (true, vec![Action::Drag(DragOp::Drop)]));
        // 拖着内容离开 pc1：记下的是离开时停在下沿的像素，看回去时收进 80 像素（缩放 200%）
        assert_eq!(
            e.look_at("pc1", (1, 1), 0),
            Some(vec![Action::Park, Action::Send("pc1".into(), ToClient::Move { x: 300, y: 2079 })])
        );
    }

    #[test]
    fn dragging_content_to_other_client_remembers_the_spot() {
        let mut e = Engine::default();
        e.update(side_by_side(), HashSet::from(["pc1".into(), "pc3".into()]), false);
        to_pc1(&mut e);
        goto_px(&mut e, (2000, 1500));
        assert!(e.handle(DOWN).0);
        let (_, acts) = mv(&mut e, (500, 500), (2000, 0));
        assert!(matches!(&acts[..], [Action::Send(..), Action::Probe { no: 1, from: Some(_), .. }]));
        let acts = e.probed(Some("pc1"), 1, Some(7));
        assert!(matches!(
            &acts[..],
            [Action::Fetch { .. }, Action::Send(_, ToClient::Move { .. }), Action::Send(_, ToClient::DragEnter { id: 7 })]
        ));
        assert_eq!(e.active(), Some("pc3"));
        assert_eq!(e.handle(UP), (true, vec![Action::Send("pc3".into(), ToClient::Button { button: Button::Left, down: false })]));
        // 从 pc1 拖着内容到 pc3：pc1 记下的是离开时停在右沿的像素，看回去时收进 80 像素（缩放 200%）
        assert_eq!(
            e.look_at("pc1", (1, 1), 0),
            Some(vec![Action::Send("pc1".into(), ToClient::Move { x: 3759, y: 1500 })])
        );
    }

    #[test]
    fn look_away_does_not_cancel_a_waiting_drop() {
        // 拖内容到 pc1 松手：对方正在等文件传完再放下
        let mut e = three_engine();
        carry_to_pc1(&mut e);
        assert_eq!(e.handle(UP), sent(ToClient::Button { button: Button::Left, down: false }));
        // 看回主控：不能发 ReleaseAll（对方收到会放弃放下）
        let home = e.look_at("pc2", (1, 1), 0).unwrap();
        assert!(home.iter().all(|a| !matches!(a, Action::Send(_, ToClient::ReleaseAll))), "{home:?}");
        assert_eq!(e.active(), None);
        // 看到 pc3：同样不能发 ReleaseAll
        let mut e = three_engine();
        carry_to_pc1(&mut e);
        assert_eq!(e.handle(UP), sent(ToClient::Button { button: Button::Left, down: false }));
        let other = e.look_at("pc3", (1, 1), 0).unwrap();
        assert!(other.iter().all(|a| !matches!(a, Action::Send(_, ToClient::ReleaseAll))), "{other:?}");
        assert_eq!(e.active(), Some("pc3"));
    }

    #[test]
    fn can_look_changes_nothing() {
        let e = three_engine();
        let before = snapshot(&e);
        assert!(e.can_look("pc1", 0));
        assert!(!e.can_look("pc2", 0), "就在主控");
        assert!(!e.can_look("pc9", 0));
        assert_eq!(snapshot(&e), before, "只读");
        // 暂停、按着键、目标离线时都不行
        let mut e = three_engine();
        e.update(three(), HashSet::from(["pc1".into(), "pc3".into()]), true);
        assert!(!e.can_look("pc1", 0));
        let mut e = three_engine();
        e.handle(DOWN);
        assert!(!e.can_look("pc1", 0));
        let mut e = Engine::default();
        e.update(three(), HashSet::from(["pc3".into()]), false);
        assert!(!e.can_look("pc1", 0));
    }

    #[test]
    fn inset_stays_inside_its_own_screen() {
        // 两块屏：主屏 1920×1080，左边一块 200×60 的小屏
        let m = mach("x", 0.0, 0.0, vec![mon(0, 0, 1920, 1080, 1.0, true), mon(-200, 100, 200, 60, 1.0, false)]);
        for (at, want) in [
            ((0, 0), (40, 40)),
            ((1919, 1079), (1879, 1039)),
            ((960, 540), (960, 540)),
            ((40, 1039), (40, 1039)),
            ((39, 1040), (40, 1039)),
            // 小屏：左右各留 40；高只有 60，最多收到中线
            ((-1, 159), (-41, 130)),
            ((-200, 100), (-160, 129)),
            // 屏幕外的先收回最近的屏
            ((5000, 500), (1879, 500)),
        ] {
            assert_eq!(inset(&m, at), want, "{at:?}");
        }
        // 左边的屏排在前面，落在主屏左沿 (0, _)：不能算到左屏去
        let l = mach("l", 0.0, 0.0, vec![mon(-800, 0, 800, 600, 1.0, false), mon(0, 0, 1920, 1080, 1.0, true)]);
        assert_eq!(inset(&l, (0, 300)), (40, 300));
        assert_eq!(inset(&l, (-1, 300)), (-41, 300));
        let big = mach("b", 0.0, 0.0, vec![mon(0, 0, 3840, 2160, 2.0, true)]);
        assert_eq!(inset(&big, (3839, 0)), (3759, 80), "缩放 200% 时加倍");
        assert_eq!(inset(&mach("y", 0.0, 0.0, vec![mon(0, 0, 1, 1, 1.0, true)]), (0, 0)), (0, 0));
    }

    #[test]
    fn a_nudge_after_looking_does_not_jump_away() {
        let mut e = three_engine();
        to_pc1(&mut e); // 从主控上沿 (2880, 0) 推过去
        // 看回主控，再看回 pc1：两边都不在边上，往来的方向动 5 像素还留在原地
        assert_eq!(e.look_at("pc2", (0, 0), 0), Some(vec![Action::Restore(2880, 40)]));
        assert!(!mv(&mut e, (2880, 40), (0, -5)).0);
        assert_eq!(e.active(), None);
        assert!(e.look_at("pc1", (2880, 35), 0).is_some());
        assert!(mv(&mut e, (500, 500), (0, 5)).0);
        assert_eq!(e.active(), Some("pc1"));
        // 快捷键照旧回到原来的像素
        key(&mut e, CTRL, true, 0);
        key(&mut e, ALT, true, 0);
        let (_, acts) = key(&mut e, HOME, true, 0);
        assert!(acts.contains(&Action::Restore(2880, 35)), "{acts:?}");
    }

    #[test]
    fn lost_key_up_is_sent_when_the_vk_changed() {
        let mut e = three_engine();
        to_pc1(&mut e);
        let num = Key { vk: 0x64, scan: 0x4B, ext: false };
        let left = Key { vk: 0x25, scan: 0x4B, ext: false };
        key(&mut e, num, true, 0);
        // 抬起丢了；很久以后 NumLock 变了，同一个键变成了方向键
        let acts = key(&mut e, left, true, 60_000);
        let to = |key, down| Action::Send("pc1".into(), ToClient::Key { key, down });
        assert_eq!(acts, (true, vec![to(num, false), to(left, true)]));
        // vk 没变就不用补
        assert_eq!(key(&mut e, left, true, 120_000), (true, vec![to(left, true)]));
    }

    #[test]
    fn old_keys_are_released_in_a_fixed_order() {
        let mut e = three_engine();
        to_pc1(&mut e);
        let keys = [
            Key { vk: 0x5A, scan: 0x2C, ext: false },
            Key { vk: 0x41, scan: 0x1E, ext: false },
            Key { vk: 0x43, scan: 0x2E, ext: false },
            Key { vk: 0x42, scan: 0x30, ext: false },
        ];
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(key(&mut e, *k, true, i as u32), sent(ToClient::Key { key: *k, down: true }));
        }
        // 11 秒没有重复，全当过期的：补发的抬起按 vk 排好序
        let acts = e.look_at("pc3", (1, 1), 11_000).unwrap();
        let ups: Vec<Key> = acts
            .iter()
            .filter_map(|a| match a {
                Action::Send(id, ToClient::Key { key, down: false }) if id == "pc1" => Some(*key),
                _ => None,
            })
            .collect();
        assert_eq!(ups, vec![keys[1], keys[3], keys[2], keys[0]]);
        assert_eq!(acts.last(), Some(&Action::Send("pc3".into(), ToClient::Move { x: 960, y: 540 })));
    }
}
