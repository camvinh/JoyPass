//! 主题：颜色、字体和自绘控件。
//! 颜色取自 XUI 2.1「Indigo 钛灰钴蓝（深）/ 冷铝钴蓝（浅）」，已按 WCAG AA 校验过对比度。
//! 间距只用 4/8/12/16/24/32，字号只用 24/18/14/12，圆角只用 2/4/6。

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontFamily, FontId, Pos2, Rect, Response, Sense, Shape, Stroke, StrokeKind, Ui,
    WidgetInfo,
};
use joypass::config::Look;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use joypass::lang::{self, Lang};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

pub struct Tokens {
    pub well: Color32,
    pub canvas: Color32,
    pub tray: Color32,
    pub surface: Color32,
    pub keycap: Color32,
    pub keycap_hover: Color32,
    pub keycap_pressed: Color32,
    pub hairline: Color32,
    pub card_top: Color32,
    pub key_top: Color32,
    pub key_bottom: Color32,
    pub well_top: Color32,
    pub key_border: Color32,
    pub ctl_border: Color32,
    pub well_border: Color32,
    pub thumb: Color32,
    pub knurl: Color32,
    pub text: Color32,
    pub text2: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub accent_pressed: Color32,
    pub accent_bevel: Color32,
    pub accent_soft: Color32,
    pub on_accent: Color32,
    pub grid: Color32,
    pub run: Color32,
    pub run_bg: Color32,
    pub warn: Color32,
    pub warn_bg: Color32,
    pub alarm: Color32,
    pub off_bg: Color32,
}

const fn c(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}
fn a(v: u32) -> Color32 {
    Color32::from_rgba_unmultiplied((v >> 16) as u8, (v >> 8) as u8, v as u8, (v >> 24) as u8)
}

static DARK: LazyLock<Tokens> = LazyLock::new(|| Tokens {
    well: c(0x0B0D11), canvas: c(0x111419), tray: c(0x151920), surface: c(0x1A1F27),
    keycap: c(0x222832), keycap_hover: c(0x343942), keycap_pressed: c(0x171B22),
    hairline: a(0x16FFFFFF), card_top: a(0x16FFFFFF), key_top: a(0x28FFFFFF), key_bottom: a(0x77000000),
    well_top: a(0x80000000), key_border: c(0x3E4756), ctl_border: c(0x717C8E), well_border: c(0x2B323E),
    thumb: c(0xDCE2EC), knurl: c(0x7C8698), text: c(0xE6E9EF), text2: c(0xA7B0BF), muted: c(0x909AA9),
    accent: c(0x7CA7FF), accent_hover: c(0x91B5FF), accent_pressed: c(0x688CD6), accent_bevel: c(0xB3CCFF), accent_soft: a(0x227CA7FF), on_accent: c(0x0E1420),
    grid: a(0x0BFFFFFF), run: c(0x58CA8B), run_bg: c(0x1F2D2F), warn: c(0xF0B357), warn_bg: c(0x2B2B2B),
    alarm: c(0xFF766B), off_bg: c(0x232931),
});

static LIGHT: LazyLock<Tokens> = LazyLock::new(|| Tokens {
    well: c(0xE4E7E2), canvas: c(0xF1F3EF), tray: c(0xE7EAE5), surface: c(0xFFFFFF),
    keycap: c(0xFFFFFF), keycap_hover: c(0xF7F7F7), keycap_pressed: c(0xE6E6E6),
    hairline: c(0xE3E3E3), card_top: c(0xFFFFFF), key_top: c(0xFFFFFF), key_bottom: c(0xBDBDBD),
    well_top: a(0x22000000), key_border: c(0xBCC2B8), ctl_border: c(0x737970), well_border: c(0xC5CAC1),
    thumb: c(0xFFFFFF), knurl: c(0x8A9188), text: c(0x151816), text2: c(0x414641), muted: c(0x5E645D),
    accent: c(0x224CE0), accent_hover: c(0x1E43C5), accent_pressed: c(0x1A3AAA), accent_bevel: c(0x6D89EB), accent_soft: a(0x16224CE0), on_accent: c(0xFFFFFF),
    grid: a(0x0D000000), run: c(0x177A46), run_bg: c(0xECF4F0), warn: c(0x8F5800), warn_bg: c(0xF6F2EB),
    alarm: c(0xC62828), off_bg: c(0xF2F3F2),
});

/// 当前主题的颜色。深浅色由 egui 跟随 Windows。
pub fn tokens(ctx: &egui::Context) -> &'static Tokens {
    match ctx.theme() {
        egui::Theme::Dark => &DARK,
        egui::Theme::Light => &LIGHT,
    }
}

/// 应用用户选的深浅色。
pub fn set_look(ctx: &egui::Context, l: Look) {
    ctx.set_theme(match l {
        Look::System => egui::ThemePreference::System,
        Look::Light => egui::ThemePreference::Light,
        Look::Dark => egui::ThemePreference::Dark,
    });
}

// ---------- 动画 ----------

static MOTION: AtomicBool = AtomicBool::new(true);

/// 用户在 Windows 里关掉动画时，界面直接到位。
pub fn set_motion(on: bool) {
    MOTION.store(on, Relaxed);
}

/// 缓动曲线，与 CSS 的 cubic-bezier 相同。
#[derive(Clone, Copy)]
pub struct Ease(pub f32, pub f32, pub f32, pub f32);
/// 滑钮：快出、略微越过再回来，像卡入定位槽
pub const DETENT: Ease = Ease(0.3, 1.35, 0.6, 1.0);
pub const FOLLOW: Ease = Ease(0.3, 0.9, 0.5, 1.0);
pub const GLIDE: Ease = Ease(0.3, 0.9, 0.3, 1.0);
pub const LINEAR: Ease = Ease(0.0, 0.0, 1.0, 1.0);

impl Ease {
    pub fn at(self, x: f32) -> f32 {
        if x <= 0.0 || x >= 1.0 {
            return x.clamp(0.0, 1.0);
        }
        let b = |a: f32, c: f32, t: f32| 3.0 * (1.0 - t) * (1.0 - t) * t * a + 3.0 * (1.0 - t) * t * t * c + t * t * t;
        let (mut lo, mut hi) = (0.0, 1.0);
        for _ in 0..20 {
            let mid = (lo + hi) / 2.0;
            if b(self.0, self.2, mid) < x {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        b(self.1, self.3, lo)
    }
}

/// 从 `start` 起过了 `dur` 秒的多少（0–1）。没走完就请求继续刷新。
pub fn progress(ctx: &egui::Context, start: f64, dur: f32) -> f32 {
    if !MOTION.load(Relaxed) {
        return 1.0;
    }
    let x = ((ctx.input(|i| i.time) - start) as f32 / dur).clamp(0.0, 1.0);
    if x < 1.0 {
        ctx.request_repaint();
    }
    x
}

#[derive(Clone, Copy)]
struct Tween {
    from: f32,
    to: f32,
    start: f64,
}

/// 滚动换字的状态。
#[derive(Clone)]
struct Roll {
    key: String,
    now: (String, Color32),
    old: (String, Color32),
    start: f64,
}

/// 加载字体并设好两套样式。
pub fn setup(ctx: &egui::Context) {
    fonts(ctx);
    ctx.set_theme(egui::ThemePreference::System);
    for (theme, t) in [(egui::Theme::Dark, &*DARK), (egui::Theme::Light, &*LIGHT)] {
        ctx.style_mut_of(theme, |s| {
            for (k, f) in [
                (egui::TextStyle::Body, ui(14.0)),
                (egui::TextStyle::Button, ui(14.0)),
                (egui::TextStyle::Small, ui(12.0)),
                (egui::TextStyle::Monospace, num(14.0)),
            ] {
                s.text_styles.insert(k, f);
            }
            // 不悬停时也看得见滚动条，提示下面还有内容
            s.spacing.scroll.dormant_handle_opacity = 0.5;
            s.spacing.scroll.floating_width = 4.0;
            let v = &mut s.visuals;
            v.panel_fill = t.canvas;
            v.window_fill = t.surface;
            v.window_stroke = Stroke::new(1.0, t.key_border);
            v.window_shadow = egui::Shadow::NONE;
            v.popup_shadow = egui::Shadow::NONE;
            v.override_text_color = Some(t.text);
            v.selection.bg_fill = t.accent.gamma_multiply(0.35);
            v.selection.stroke = Stroke::new(1.0, t.text);
            v.text_cursor.stroke = Stroke::new(1.5, t.accent);
        });
    }
}

/// 按当前语言换字体。
pub fn fonts(ctx: &egui::Context) {
    let mut f = egui::FontDefinitions::default();
    let dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    // 映射过的文件不重复映射
    type Files = Mutex<HashMap<String, Option<&'static [u8]>>>;
    static FILES: LazyLock<Files> = LazyLock::new(Default::default);
    let mut load = |key: &str, files: &[(&str, u32)]| {
        let mut done = FILES.lock().unwrap_or_else(|e| e.into_inner());
        let hit = files.iter().find_map(|(n, i)| {
            let b = *done.entry(n.to_string()).or_insert_with(|| joypass::win::map_file(&format!(r"{dir}\Fonts\{n}")));
            Some((b?, *i))
        });
        if let Some((b, i)) = hit {
            let mut d = egui::FontData::from_static(b);
            d.index = i;
            if key.starts_with("num") {
                // Consolas 的字面比雅黑高，下移后与中文居中对齐
                d.tweak.y_offset_factor = 0.15;
            }
            f.font_data.insert(key.into(), Arc::new(d));
        }
    };
    // 同一个汉字在各地写法不同，所以每种语言用自己的字体
    let (a, b): (&[_], &[_]) = match lang::now() {
        Lang::Hant => (&[("msjh.ttc", 0)], &[("msjhbd.ttc", 0)]),
        // 第 1 套是界面专用的 Yu Gothic UI，假名较窄
        Lang::Ja => (&[("YuGothM.ttc", 1), ("meiryo.ttc", 0)], &[("YuGothB.ttc", 1), ("meiryob.ttc", 0)]),
        Lang::Ko => (&[("malgun.ttf", 0)], &[("malgunbd.ttf", 0)]),
        Lang::En | Lang::Vi => (&[("segoeui.ttf", 0)], &[("segoeuib.ttf", 0)]),
        _ => (&[], &[]),
    };
    load("ui", a);
    load("bold", b);
    // 电脑名和文件名可能是任何文字，缺字时依次往后找
    load("zh", &[("msyh.ttc", 0), ("simhei.ttf", 0), ("simsun.ttc", 0)]);
    load("zhb", &[("msyhbd.ttc", 0)]);
    load("ko", &[("malgun.ttf", 0)]);
    load("latin", &[("segoeui.ttf", 0)]);
    load("num", &[("consola.ttf", 0)]);
    load("numb", &[("consolab.ttf", 0)]);
    // 自带字体保证任何情况下都能显示
    let spare = f.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    for (family, keys) in [
        (FontFamily::Proportional, &["ui", "zh", "ko", "latin"][..]),
        (FontFamily::Name("bold".into()), &["bold", "zhb", "ui", "zh", "ko", "latin"]),
        (FontFamily::Monospace, &["num", "ui", "zh", "ko"]),
        (FontFamily::Name("numb".into()), &["numb", "num", "bold", "zhb", "zh"]),
    ] {
        let mut v: Vec<String> = keys.iter().filter(|k| f.font_data.contains_key(**k)).map(|k| k.to_string()).collect();
        v.extend(spare.iter().cloned());
        f.families.insert(family, v);
    }
    ctx.set_fonts(f);
}

pub fn ui(s: f32) -> FontId {
    FontId::proportional(s)
}
pub fn bold(s: f32) -> FontId {
    FontId::new(s, FontFamily::Name("bold".into()))
}
pub fn num(s: f32) -> FontId {
    FontId::monospace(s)
}
pub fn numb(s: f32) -> FontId {
    FontId::new(s, FontFamily::Name("numb".into()))
}

#[derive(Clone, Copy, PartialEq)]
pub enum Lamp {
    Run,
    Warn,
    Offline,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Key {
    Normal,
    Primary,
    Danger,
}

/// 画笔：在一个 Ui 上按绝对位置画控件。
pub struct P<'a> {
    pub ui: &'a mut Ui,
    pub t: &'static Tokens,
}

impl P<'_> {
    pub fn fill(&self, r: Rect, rad: u8, col: Color32) {
        self.ui.painter().rect_filled(r, rad, col);
    }
    pub fn stroke(&self, r: Rect, rad: u8, w: f32, col: Color32) {
        self.ui.painter().rect_stroke(r, rad, Stroke::new(w, col), StrokeKind::Inside);
    }
    pub fn hline(&self, x0: f32, x1: f32, y: f32, col: Color32) {
        self.fill(Rect::from_min_max(pos2(x0, y), pos2(x1, y + 1.0)), 0, col);
    }
    /// 单行文字，返回占用范围。
    pub fn text(&self, at: Pos2, al: Align2, s: &str, f: FontId, col: Color32) -> Rect {
        self.ui.painter().text(at, al, s, f, col)
    }
    /// 单行文字，超过 `max` 就截断并加省略号。
    pub fn text_max(&self, at: Pos2, al: Align2, s: &str, f: FontId, col: Color32, max: f32) -> Rect {
        let mut job = egui::text::LayoutJob::simple_singleline(s.into(), f, col);
        job.wrap = egui::text::TextWrapping::truncate_at_width(max.max(0.0));
        let g = self.ui.painter().layout_job(job);
        let r = al.anchor_size(at, g.size());
        self.ui.painter().galley(r.min, g, col);
        r
    }
    /// 电脑名：放不下时省略中间，保留开头和末尾的编号，免得几台看起来一样。
    pub fn name_max(&self, at: Pos2, al: Align2, s: &str, f: FontId, col: Color32, max: f32) -> Rect {
        let n = s.chars().count();
        if n > 6 && self.width(s, f.clone()) > max {
            let tail: String = s.chars().skip(n - 3).collect();
            for keep in (1..n - 3).rev() {
                let t = format!("{}…{tail}", s.chars().take(keep).collect::<String>());
                if self.width(&t, f.clone()) <= max {
                    return self.text(at, al, &t, f, col);
                }
            }
        }
        self.text_max(at, al, s, f, col, max)
    }
    /// 自动换行的文字，返回高度。
    pub fn para(&self, at: Pos2, w: f32, s: &str, f: FontId, col: Color32) -> f32 {
        let g = self.ui.painter().layout(s.into(), f, col, w);
        let h = g.size().y;
        self.ui.painter().galley(at, g, col);
        h
    }
    pub fn para_height(&self, w: f32, s: &str, f: FontId) -> f32 {
        self.ui.painter().layout(s.into(), f, Color32::WHITE, w).size().y
    }
    pub fn width(&self, s: &str, f: FontId) -> f32 {
        self.ui.painter().layout_no_wrap(s.into(), f, Color32::WHITE).size().x
    }
    /// 面板：表面色 + 细边 + 顶缘受光。圆角 6。
    pub fn card(&self, r: Rect) {
        self.fill(r, 6, self.t.surface);
        self.stroke(r, 6, 1.0, self.t.hairline);
        self.hline(r.left() + 6.0, r.right() - 6.0, r.top(), self.t.card_top);
    }
    /// 铣削暗槽：低于面板，顶缘内阴影。圆角 4。
    pub fn well(&self, r: Rect) {
        self.fill(r, 4, self.t.well);
        self.stroke(r, 4, 1.0, self.t.well_border);
        self.hline(r.left() + 4.0, r.right() - 4.0, r.top() + 1.0, self.t.well_top);
    }
    pub fn key_face(&self, r: Rect, fill: Color32, border: Color32, top: Color32, raised: bool) {
        self.fill(r, 4, fill);
        if raised {
            self.hline(r.left() + 3.0, r.right() - 3.0, r.bottom() - 2.0, self.t.key_bottom);
        }
        self.stroke(r, 4, 1.0, border);
        if raised {
            self.hline(r.left() + 3.0, r.right() - 3.0, r.top() + 1.0, top);
        }
    }
    /// 键盘焦点环。只在用键盘操作时出现。
    fn focus(&self, r: Rect, resp: &Response) {
        if resp.gained_focus() {
            // 用 Tab 走到看不见的地方时，滚过去
            self.ui.scroll_to_rect(r.expand(8.0), None);
        }
        if resp.has_focus() {
            self.ui.painter().rect_stroke(r.expand(2.0), 6, Stroke::new(2.0, self.t.accent), StrokeKind::Outside);
        }
    }
    pub fn button(&mut self, r: Rect, id: &str, s: &str, kind: Key, enabled: bool) -> Response {
        self.button_named(r, id, s, s, kind, enabled)
    }
    /// `name` 念给读屏软件听：几个按钮字一样时，要能分清。
    pub fn button_named(&mut self, r: Rect, id: &str, s: &str, name: &str, kind: Key, enabled: bool) -> Response {
        let sense = if enabled { Sense::click() } else { Sense::hover() };
        let resp = self.ui.interact(r, self.ui.scope_id().with(id), sense);
        resp.widget_info(|| WidgetInfo::labeled(egui::Role::Button, enabled, name));
        let t = self.t;
        let (down, over) = (enabled && resp.is_pointer_button_down_on(), enabled && resp.hovered());
        let ink = if !enabled {
            self.fill(r, 4, t.tray);
            self.stroke(r, 4, 1.0, t.hairline);
            t.muted
        } else {
            match kind {
                Key::Primary => {
                    let c = if down { t.accent_pressed } else if over { t.accent_hover } else { t.accent };
                    self.key_face(r, c, c, t.accent_bevel, !down);
                    t.on_accent
                }
                Key::Normal => {
                    let c = if down { t.keycap_pressed } else if over { t.keycap_hover } else { t.keycap };
                    self.key_face(r, c, t.key_border, t.key_top, !down);
                    t.text
                }
                Key::Danger => {
                    self.well(r);
                    if over {
                        self.fill(r, 4, t.alarm.gamma_multiply(0.18));
                    }
                    self.stroke(r, 4, 1.0, t.alarm);
                    self.fill(Rect::from_min_size(r.min, vec2(4.0, r.height())), 1, t.alarm);
                    t.alarm
                }
            }
        };
        // 有些语言的字多，放不下就小一号
        let f = if self.width(s, bold(14.0)) > r.width() - 12.0 { bold(12.0) } else { bold(14.0) };
        self.text_max(r.center() + vec2(0.0, if down { 1.0 } else { 0.0 }), Align2::CENTER_CENTER, s, f, ink, r.width() - 8.0);
        self.focus(r, &resp);
        resp
    }
    pub fn lamp_color(&self, l: Lamp) -> Color32 {
        match l {
            Lamp::Run => self.t.run,
            Lamp::Warn => self.t.warn,
            Lamp::Offline => self.t.muted,
        }
    }
    /// 向 `to` 过渡的数值。第一次出现时直接到位；中途改变目标时从当前位置接着走。
    pub fn tween(&self, id: &str, to: f32, dur: f32, ease: Ease) -> f32 {
        let (ctx, id) = (self.ui.ctx(), self.ui.scope_id().with(("tween", id)));
        let now = ctx.input(|i| i.time);
        let mut s = ctx.data(|d| d.get_temp::<Tween>(id)).unwrap_or(Tween { from: to, to, start: f64::MIN });
        let at = |s: &Tween| match progress(ctx, s.start, dur) {
            // 终点直接取原值，免得留下舍入误差
            x if x >= 1.0 => s.to,
            x => s.from + (s.to - s.from) * ease.at(x),
        };
        if s.to != to {
            s = Tween { from: at(&s), to, start: now };
        }
        ctx.data_mut(|d| d.insert_temp(id, s));
        at(&s)
    }
    /// 单行文字。`key` 改变时，旧字向上滚出、新字从下方滚入；只有内容变（如百分比）时直接更新。
    #[allow(clippy::too_many_arguments)]
    pub fn roll(&self, id: &str, key: &str, at: Pos2, s: &str, f: FontId, col: Color32, max: f32) {
        const H: f32 = 18.0;
        let (ctx, id) = (self.ui.ctx(), self.ui.scope_id().with(("roll", id)));
        let now = (s.to_string(), col);
        let mut st = ctx.data(|d| d.get_temp::<Roll>(id)).unwrap_or_else(|| Roll { key: key.into(), now: now.clone(), old: now.clone(), start: f64::MIN });
        if st.key != key {
            st = Roll { key: key.into(), old: st.now, now: now.clone(), start: ctx.input(|i| i.time) };
        }
        st.now = now;
        ctx.data_mut(|d| d.insert_temp(id, st.clone()));
        let x = progress(ctx, st.start, 0.18);
        if x >= 1.0 {
            self.text_max(at, Align2::LEFT_CENTER, s, f, col, max);
            return;
        }
        let (e, clip) = (GLIDE.at(x), Rect::from_min_size(at - vec2(0.0, H / 2.0), vec2(max.max(0.0), H)));
        let paint = self.ui.painter().with_clip_rect(clip.intersect(self.ui.clip_rect()));
        for ((s, col), dy, a) in [(&st.old, -e * H, 1.0 - x), (&st.now, (1.0 - e) * H, x)] {
            let mut job = egui::text::LayoutJob::simple_singleline(s.clone(), f.clone(), *col);
            job.wrap = egui::text::TextWrapping::truncate_at_width(max.max(0.0));
            let g = paint.layout_job(job);
            let r = Align2::LEFT_CENTER.anchor_size(at + vec2(0.0, dy), g.size());
            paint.add(egui::epaint::TextShape::new(r.min, g, *col).with_opacity_factor(a));
        }
    }
    /// 状态灯：16 灯座 + 几何芯。形状与颜色双重编码。
    pub fn lamp(&self, at: Pos2, l: Lamp) {
        self.ui.painter().circle(at, 8.0, self.t.well, Stroke::new(1.0, self.t.well_border));
        self.lamp_core(at, l, 1.0);
    }
    fn lamp_core(&self, at: Pos2, l: Lamp, a: f32) {
        let p = self.ui.painter();
        let col = self.lamp_color(l).gamma_multiply(a);
        match l {
            Lamp::Run => {
                p.circle_filled(at, 4.0, col);
            }
            Lamp::Offline => {
                p.circle_stroke(at, 3.2, Stroke::new(1.6, col));
            }
            Lamp::Warn => {
                p.add(Shape::convex_polygon(vec![at + vec2(0.0, -4.6), at + vec2(4.6, 3.4), at + vec2(-4.6, 3.4)], col, Stroke::NONE));
            }
        }
    }
    /// 状态徽标，靠右对齐，最宽 `max`。返回左边界。
    pub fn badge_right(&self, right: f32, cy: f32, l: Lamp, s: &str, max: f32) -> f32 {
        let w = self.tween("badge", (self.width(s, bold(12.0)) + 41.0).min(max), 0.18, GLIDE);
        let r = Rect::from_min_size(pos2(right - w, cy - 12.0), vec2(w, 24.0));
        let bg = match l {
            Lamp::Run => self.t.run_bg,
            Lamp::Warn => self.t.warn_bg,
            Lamp::Offline => self.t.off_bg,
        };
        self.fill(r, 2, bg);
        self.stroke(r, 2, 1.0, self.t.hairline);
        let at = pos2(r.left() + 16.0, cy);
        self.ui.painter().circle(at, 8.0, self.t.well, Stroke::new(1.0, self.t.well_border));
        for (id, k) in [("run", Lamp::Run), ("warn", Lamp::Warn), ("off", Lamp::Offline)] {
            let a = self.tween(id, (k == l) as u8 as f32, 0.16, LINEAR);
            if a > 0.0 {
                self.lamp_core(at, k, a);
            }
        }
        self.roll("badge", s, pos2(r.left() + 28.0, cy), s, bold(12.0), self.lamp_color(l), w - 40.0);
        r.left()
    }
    /// 拨杆：48×24 暗槽轨道 + 金属滑钮 + 三道滚花。
    pub fn toggle(&mut self, r: Rect, id: &str, name: &str, on: bool, enabled: bool) -> Response {
        let sense = if enabled { Sense::click() } else { Sense::hover() };
        let dim = if enabled { 1.0 } else { 0.4 };
        let resp = self.ui.interact(r, self.ui.scope_id().with(id), sense);
        resp.widget_info(|| WidgetInfo::selected(egui::Role::CheckBox, enabled, on, name));
        self.well(r);
        let v = on as u8 as f32;
        let ring = 1.0 - self.tween(&format!("{id}-o"), v, 0.09, LINEAR);
        if ring > 0.0 {
            self.ui.painter().circle_stroke(pos2(r.right() - 11.0, r.center().y), 2.0, Stroke::new(1.0, self.t.muted.gamma_multiply(ring)));
        }
        // 蓝色从滑钮底下露出来：右边界始终藏在滑钮后面
        let open = self.tween(&format!("{id}-fill"), v, 0.18, FOLLOW).clamp(0.0, 1.0);
        if open > 0.0 {
            let clip = Rect::from_min_size(r.min, vec2(r.width() * open, r.height())).intersect(self.ui.clip_rect());
            let p = self.ui.painter().with_clip_rect(clip);
            p.rect_filled(r, 4, self.t.accent.gamma_multiply(dim));
            p.rect_stroke(r, 4, Stroke::new(1.0, self.t.accent_bevel.gamma_multiply(dim)), StrokeKind::Inside);
        }
        let x = r.left() + 3.0 + 22.0 * self.tween(&format!("{id}-x"), v, 0.2, DETENT);
        let squeeze = self.tween(&format!("{id}-press"), resp.is_pointer_button_down_on() as u8 as f32, 0.07, LINEAR);
        let k = Rect::from_min_size(pos2(x + squeeze, r.top() + 3.0), vec2(20.0 - 2.0 * squeeze, 18.0));
        self.fill(k, 2, self.t.thumb.gamma_multiply(dim));
        self.stroke(k, 2, 1.0, self.t.key_border);
        for i in 0..3 {
            let x = k.center().x - 3.5 + 3.0 * i as f32;
            self.fill(Rect::from_min_size(pos2(x, k.center().y - 4.0), vec2(1.0, 8.0)), 0, self.t.knurl);
        }
        self.focus(r, &resp);
        resp
    }
    pub fn dashed(&self, r: Rect, w: f32, col: Color32) {
        let pts = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()];
        self.ui.painter().extend(Shape::dashed_line(&pts, Stroke::new(w, col), 6.0, 4.0));
    }
    /// 输入框：暗槽里的单行编辑框。
    pub fn input(&mut self, r: Rect, id: &str, name: &str, value: &mut String, hint: &str, mono: bool) -> Response {
        self.well(r);
        let font = if mono { num(14.0) } else { ui(14.0) };
        let id = self.ui.scope_id().with(id);
        // 点在内边距上也能开始输入
        let pad = self.ui.interact(r, id.with("pad"), Sense::click()).on_hover_cursor(egui::CursorIcon::Text);
        let edit = egui::TextEdit::singleline(value)
            .id(id)
            .font(font)
            .text_color(self.t.text)
            .hint_text(egui::RichText::new(hint).font(ui(14.0)).color(self.t.muted))
            .frame(egui::Frame::NONE)
            .margin(egui::Margin::ZERO)
            .align(Align2::LEFT_CENTER)
            .desired_width(f32::INFINITY);
        let inner = Rect::from_center_size(r.center(), vec2(r.width() - 24.0, 20.0));
        let resp = self.ui.put(inner, edit);
        // 要放在编辑框之后：编辑框见到别处的点击会放弃焦点
        if pad.clicked() {
            resp.request_focus();
        }
        resp.widget_info(|| WidgetInfo::labeled(egui::Role::TextInput, true, name));
        let on = resp.has_focus();
        self.stroke(r, 4, if on { 2.0 } else { 1.0 }, if on { self.t.accent } else { self.t.ctl_border });
        resp
    }
    pub fn keycap_small(&self, x: f32, cy: f32, s: &str) -> f32 {
        let w = self.width(s, num(12.0)) + 16.0;
        let r = Rect::from_min_size(pos2(x, cy - 12.0), vec2(w, 24.0));
        self.key_face(r, self.t.keycap, self.t.key_border, self.t.key_top, true);
        self.text(r.center(), Align2::CENTER_CENTER, s, num(12.0), self.t.text);
        r.right()
    }
}
