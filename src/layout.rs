//! 显示屏布局：纯几何，不依赖 Windows。
//!
//! 两套坐标：
//! - 物理像素：每台电脑自己的虚拟桌面坐标，由 Windows 决定。
//! - 画布坐标：所有电脑共用。画布 = 电脑偏移 + 物理像素 / 该电脑主屏缩放。
//!   这样 4K@200% 与 1080p@100% 在画布上一样宽，穿越时位置和速度都不会突变。

use serde::{Deserialize, Serialize};

/// 两条边相距不超过这个值（画布单位）就算相邻。
const TOUCH: f64 = 2.0;
/// 拖动时，边缘差小于这个值就自动对齐。
const ALIGN: f64 = 25.0;
const EPS: f64 = 0.01;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale: f64,
    pub primary: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Machine {
    pub id: String,
    pub name: String,
    pub monitors: Vec<Monitor>,
    pub ox: f64,
    pub oy: f64,
    /// 用户摆放的位置。显示屏临时变化时 ox/oy 会改，它不变。
    #[serde(default)]
    pub home: Option<(f64, f64)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Rect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
    fn overlaps(&self, o: &Rect) -> bool {
        self.x0 + EPS < o.x1 && o.x0 + EPS < self.x1 && self.y0 + EPS < o.y1 && o.y0 + EPS < self.y1
    }
    fn shift(&self, dx: f64, dy: f64) -> Rect {
        Rect { x0: self.x0 + dx, y0: self.y0 + dy, x1: self.x1 + dx, y1: self.y1 + dy }
    }
    /// 与另一块屏的公共边（起点、终点）。鼠标只能从这里穿过。
    pub fn shared_edge(&self, o: &Rect) -> Option<((f64, f64), (f64, f64))> {
        let (x0, x1) = (self.x0.max(o.x0), self.x1.min(o.x1));
        let (y0, y1) = (self.y0.max(o.y0), self.y1.min(o.y1));
        for (a, b) in [(self.y1, o.y0), (o.y1, self.y0)] {
            if (a - b).abs() <= TOUCH && x1 - x0 > TOUCH {
                return Some(((x0, (a + b) / 2.0), (x1, (a + b) / 2.0)));
            }
        }
        for (a, b) in [(self.x1, o.x0), (o.x1, self.x0)] {
            if (a - b).abs() <= TOUCH && y1 - y0 > TOUCH {
                return Some((((a + b) / 2.0, y0), ((a + b) / 2.0, y1)));
            }
        }
        None
    }
    /// 有一段公共边（只碰到角不算）。
    fn touches(&self, o: &Rect) -> bool {
        self.shared_edge(o).is_some()
    }
}

impl Machine {
    pub fn scale(&self) -> f64 {
        let s = self.monitors.iter().find(|m| m.primary).or(self.monitors.first()).map_or(1.0, |m| m.scale);
        if s > 0.0 { s } else { 1.0 }
    }

    pub fn rect(&self, m: &Monitor) -> Rect {
        let (x0, y0) = self.to_canvas(m.x, m.y);
        let (x1, y1) = self.to_canvas(m.x + m.w, m.y + m.h);
        Rect { x0, y0, x1, y1 }
    }

    pub fn rects(&self) -> Vec<Rect> {
        self.monitors.iter().map(|m| self.rect(m)).collect()
    }

    pub fn to_canvas(&self, px: i32, py: i32) -> (f64, f64) {
        let s = self.scale();
        (self.ox + px as f64 / s, self.oy + py as f64 / s)
    }

    /// 画布坐标 → 物理像素，并保证落在某块显示屏内。
    pub fn to_px(&self, x: f64, y: f64) -> (i32, i32) {
        let s = self.scale();
        // 加 1e-6 抵消往返换算的浮点误差，否则 floor 会偶尔少 1 像素
        let px = ((x - self.ox) * s + 1e-6).floor() as i32;
        let py = ((y - self.oy) * s + 1e-6).floor() as i32;
        self.clamp_px(px, py)
    }

    /// 移到最近的显示屏内。
    pub fn clamp_px(&self, px: i32, py: i32) -> (i32, i32) {
        self.monitors
            .iter()
            .map(|m| (px.clamp(m.x, m.x + m.w - 1), py.clamp(m.y, m.y + m.h - 1)))
            .min_by_key(|&(x, y)| (x as i64 - px as i64).pow(2) + (y as i64 - py as i64).pow(2))
            .unwrap_or((px, py))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// 仍在原电脑，给出修正后的画布坐标。
    Stay(f64, f64),
    /// 进入另一台电脑（下标）。
    Cross(usize, f64, f64),
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Layout {
    pub machines: Vec<Machine>,
}

#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

impl Layout {
    pub fn index(&self, id: &str) -> Option<usize> {
        self.machines.iter().position(|m| m.id == id)
    }

    /// 鼠标在 `cur` 电脑上从 `from` 移到 `to`（画布坐标），判断是否穿到别的电脑。
    pub fn step(&self, cur: usize, from: (f64, f64), to: (f64, f64), usable: impl Fn(usize) -> bool) -> Step {
        let me = &self.machines[cur];
        let mine = me.rects();
        if mine.iter().any(|r| r.contains(to.0, to.1)) {
            return Step::Stay(to.0, to.1);
        }
        let Some(m) = mine.iter().find(|r| r.contains(from.0, from.1)).copied() else {
            let (px, py) = me.to_px(to.0, to.1);
            let (x, y) = me.to_canvas(px, py);
            return Step::Stay(x, y);
        };

        // 收集被越过的边，按先后顺序检查
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let mut exits: Vec<(f64, Side)> = Vec::with_capacity(2);
        if to.0 >= m.x1 {
            exits.push(((m.x1 - from.0) / dx, Side::Right));
        } else if to.0 < m.x0 {
            exits.push(((m.x0 - from.0) / dx, Side::Left));
        }
        if to.1 >= m.y1 {
            exits.push(((m.y1 - from.1) / dy, Side::Bottom));
        } else if to.1 < m.y0 {
            exits.push(((m.y0 - from.1) / dy, Side::Top));
        }
        exits.sort_by(|a, b| a.0.total_cmp(&b.0));

        for (t, side) in exits {
            let ex = (from.0 + dx * t).clamp(m.x0, m.x1 - EPS);
            let ey = (from.1 + dy * t).clamp(m.y0, m.y1 - EPS);
            // 同一台电脑的相邻屏优先，交给 Windows 自己处理
            if mine.iter().any(|r| adjacent(&m, r, side, ex, ey)) {
                continue;
            }
            for (i, other) in self.machines.iter().enumerate() {
                if i == cur || !usable(i) {
                    continue;
                }
                let inset = 1.0 / other.scale();
                for r in other.rects() {
                    if adjacent(&m, &r, side, ex, ey) {
                        let (x, y) = match side {
                            Side::Right => (r.x0 + inset, ey),
                            Side::Left => (r.x1 - 2.0 * inset, ey),
                            Side::Bottom => (ex, r.y0 + inset),
                            Side::Top => (ex, r.y1 - 2.0 * inset),
                        };
                        return Step::Cross(i, x, y);
                    }
                }
            }
        }

        // 夹到本机所有屏中离目标最近的点，这样贴着上沿斜推也能滑过两屏接缝
        let keep = 1.0 / me.scale();
        let (x, y) = mine
            .iter()
            .map(|r| (to.0.min(r.x1 - keep).max(r.x0), to.1.min(r.y1 - keep).max(r.y0)))
            .min_by(|a, b| dist2(*a, to).total_cmp(&dist2(*b, to)))
            .unwrap_or(from);
        Step::Stay(x, y)
    }

    fn all_except(&self, idx: usize) -> Vec<usize> {
        (0..self.machines.len()).filter(|i| *i != idx).collect()
    }

    /// 用户拖动后吸附：贴着任意一台，且不重叠。
    pub fn snap(&mut self, idx: usize, align: bool) {
        let all = self.all_except(idx);
        self.snap_to(idx, align, &all, &all);
    }

    /// 移到最近的合法位置：贴着 `anchors` 之一，且不与 `avoid` 重叠。
    fn snap_to(&mut self, idx: usize, align: bool, anchors: &[usize], avoid: &[usize]) -> bool {
        let collect = |v: &[usize]| v.iter().flat_map(|i| self.machines[*i].rects()).collect::<Vec<_>>();
        let (near, others) = (collect(anchors), collect(avoid));
        let mine = self.machines[idx].rects();
        let mut best: Option<(f64, f64, f64)> = None;
        for a in &mine {
            for b in &near {
                let (aw, ah) = (a.x1 - a.x0, a.y1 - a.y0);
                let (bw, bh) = (b.x1 - b.x0, b.y1 - b.y0);
                // 至少保留一段公共边，否则鼠标过不去
                let (mx, my) = (aw.min(bw) * 0.2, ah.min(bh) * 0.2);
                let mut cands = Vec::with_capacity(12);
                for dy in slide(a.y0, a.y1, b.y0, b.y1, my, align) {
                    cands.push((b.x1 - a.x0, dy));
                    cands.push((b.x0 - a.x1, dy));
                }
                for dx in slide(a.x0, a.x1, b.x0, b.x1, mx, align) {
                    cands.push((dx, b.y1 - a.y0));
                    cands.push((dx, b.y0 - a.y1));
                }
                for (dx, dy) in cands {
                    let d = dx * dx + dy * dy;
                    if best.is_some_and(|(bd, _, _)| d >= bd - EPS) {
                        continue;
                    }
                    if !mine.iter().any(|r| others.iter().any(|o| r.shift(dx, dy).overlaps(o))) {
                        best = Some((d, dx, dy));
                    }
                }
            }
        }
        if let Some((_, dx, dy)) = best {
            self.machines[idx].ox += dx;
            self.machines[idx].oy += dy;
        }
        best.is_some()
    }

    /// 用户把一台电脑放到某处。吸附后的位置记为“用户想要的位置”。
    pub fn place(&mut self, idx: usize, ox: f64, oy: f64) {
        self.machines[idx].ox = ox;
        self.machines[idx].oy = oy;
        self.snap(idx, true);
        let m = &mut self.machines[idx];
        m.home = Some((m.ox, m.oy));
    }

    /// 加入或更新一台电脑。新电脑优先贴着主控，这样一连上鼠标就能过去。
    pub fn upsert(&mut self, id: &str, name: &str, monitors: Vec<Monitor>) {
        if let Some(i) = self.index(id) {
            let m = &mut self.machines[i];
            m.name = name.to_string();
            if m.monitors != monitors {
                m.monitors = monitors;
                self.relayout();
            }
            return;
        }
        let right = |ms: &[Machine]| ms.iter().flat_map(|m| m.rects()).map(|r| r.x1).fold(0.0, f64::max);
        let start = right(&self.machines[..self.machines.len().min(1)]);
        let far = right(&self.machines);
        let mut m = Machine { id: id.into(), name: name.into(), monitors, ox: 0.0, oy: 0.0, home: None };
        let left = m.rects().iter().map(|r| r.x0).reduce(f64::min).unwrap_or(0.0);
        m.ox = start - left;
        self.machines.push(m);
        let last = self.machines.len() - 1;
        let all = self.all_except(last);
        if last > 0 && !self.snap_to(last, true, &[0], &all) && !self.snap_to(last, true, &all, &all) {
            self.machines[last].ox = far - left;
        }
        let m = &mut self.machines[last];
        m.home = Some((m.ox, m.oy));
    }

    /// 把主控插到 0 号位置。默认位置放不下或谁也不挨着时，移动主控，不动用户摆好的其他电脑。
    pub fn insert_first(&mut self, id: &str, name: &str, monitors: Vec<Monitor>) {
        let mut l = Layout::default();
        l.upsert(id, name, monitors);
        l.machines.append(&mut self.machines);
        *self = l;
        let others = self.all_except(0);
        let hits = |f: fn(&Rect, &Rect) -> bool| {
            let mine = self.machines[0].rects();
            others.iter().flat_map(|i| self.machines[*i].rects()).any(|r| mine.iter().any(|q| f(q, &r)))
        };
        if hits(Rect::overlaps) || !hits(Rect::touches) {
            self.snap_to(0, false, &others, &others);
            let m = &mut self.machines[0];
            m.home = Some((m.ox, m.oy));
        }
    }

    /// 显示屏变化后重排。从用户想要的位置出发，只移动放不下或脱节的电脑。
    /// `home` 不变，所以显示器恢复后（例如休眠唤醒）布局也会恢复。
    fn relayout(&mut self) {
        for m in &mut self.machines {
            if let Some((x, y)) = m.home {
                (m.ox, m.oy) = (x, y);
            }
        }
        let mut done = vec![0usize];
        let mut left: Vec<usize> = (1..self.machines.len()).collect();
        while !left.is_empty() {
            let ok = left.iter().position(|&i| {
                let mine = self.machines[i].rects();
                let placed: Vec<Rect> = done.iter().flat_map(|d| self.machines[*d].rects()).collect();
                let hit = mine.iter().any(|a| placed.iter().any(|b| a.overlaps(b)));
                !hit && mine.iter().any(|a| placed.iter().any(|b| a.touches(b)))
            });
            let i = left.remove(ok.unwrap_or(0));
            if ok.is_none() {
                self.snap_to(i, false, &done, &done);
            }
            done.push(i);
        }
    }

    /// 从 0 号（主控）出发，沿相邻边能走到哪些电脑。
    pub fn reachable(&self, usable: impl Fn(usize) -> bool) -> Vec<bool> {
        let rects: Vec<_> = self.machines.iter().map(|m| m.rects()).collect();
        let mut seen = vec![false; rects.len()];
        let mut todo = vec![0usize];
        while let Some(i) = todo.pop() {
            if i >= seen.len() || seen[i] || !usable(i) {
                continue;
            }
            seen[i] = true;
            for j in 0..rects.len() {
                if !seen[j] && rects[i].iter().any(|a| rects[j].iter().any(|b| a.touches(b))) {
                    todo.push(j);
                }
            }
        }
        seen
    }
}

fn dist2(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)
}

/// 沿一条边滑动的候选位移：尽量不动，并列出与两端对齐的位置，避免被第三块屏挡住时无解。
fn slide(a0: f64, a1: f64, b0: f64, b1: f64, min: f64, align: bool) -> [f64; 3] {
    let len = a1 - a0;
    let mut base = a0.max(b0 - len + min).min(b1 - min);
    if align {
        if let Some(t) = [b0, b1 - len].into_iter().find(|t| (t - base).abs() < ALIGN) {
            base = t;
        }
    }
    [base - a0, b0 - a0, b1 - len - a0]
}

/// `r` 是否贴在 `m` 的 `side` 边外侧，且覆盖出口点。
fn adjacent(m: &Rect, r: &Rect, side: Side, ex: f64, ey: f64) -> bool {
    match side {
        Side::Right => (r.x0 - m.x1).abs() <= TOUCH && ey >= r.y0 && ey < r.y1,
        Side::Left => (m.x0 - r.x1).abs() <= TOUCH && ey >= r.y0 && ey < r.y1,
        Side::Bottom => (r.y0 - m.y1).abs() <= TOUCH && ex >= r.x0 && ex < r.x1,
        Side::Top => (m.y0 - r.y1).abs() <= TOUCH && ex >= r.x0 && ex < r.x1,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn mon(x: i32, y: i32, w: i32, h: i32, scale: f64, primary: bool) -> Monitor {
        Monitor { name: String::new(), x, y, w, h, scale, primary }
    }
    pub fn mach(id: &str, ox: f64, oy: f64, monitors: Vec<Monitor>) -> Machine {
        Machine { id: id.into(), name: id.into(), monitors, ox, oy, home: Some((ox, oy)) }
    }

    /// 用户的例子：电脑2（主控）左右两块屏，电脑1 在屏2 正上方。
    pub fn example() -> Layout {
        Layout {
            machines: vec![
                mach("pc2", 0.0, 0.0, vec![mon(0, 0, 1920, 1080, 1.0, true), mon(1920, 0, 1920, 1080, 1.0, false)]),
                mach("pc1", 1920.0, -1080.0, vec![mon(0, 0, 3840, 2160, 2.0, true)]),
            ],
        }
    }

    #[test]
    fn screen2_top_goes_to_pc1_with_scaled_position() {
        let l = example();
        let Step::Cross(1, x, y) = l.step(0, (2880.0, 0.0), (2880.0, -5.0), |_| true) else { panic!() };
        // 屏2 水平中点 → 4K 屏水平中点，位于最下沿附近
        assert_eq!(l.machines[1].to_px(x, y), (1920, 2158));
    }

    #[test]
    fn screen1_top_is_a_wall() {
        let l = example();
        assert_eq!(l.step(0, (500.0, 0.0), (500.0, -5.0), |_| true), Step::Stay(500.0, 0.0));
    }

    #[test]
    fn offline_machine_is_a_wall() {
        let l = example();
        assert_eq!(l.step(0, (2880.0, 0.0), (2880.0, -5.0), |i| i == 0), Step::Stay(2880.0, 0.0));
    }

    #[test]
    fn pc1_bottom_returns_to_screen2() {
        let l = example();
        let Step::Cross(0, x, y) = l.step(1, (2000.0, -1.0), (2000.0, 3.0), |_| true) else { panic!() };
        assert_eq!(l.machines[0].to_px(x, y), (2000, 1));
    }

    #[test]
    fn moving_between_own_screens_never_crosses() {
        let l = example();
        assert_eq!(l.step(0, (1919.0, 5.0), (1925.0, 5.0), |_| true), Step::Stay(1925.0, 5.0));
    }

    #[test]
    fn all_four_sides_cross() {
        let hub = mach("h", 0.0, 0.0, vec![mon(0, 0, 100, 100, 1.0, true)]);
        for (ox, oy, to, want) in [
            (100.0, 0.0, (105.0, 50.0), (1, 50)),
            (-100.0, 0.0, (-5.0, 50.0), (98, 50)),
            (0.0, 100.0, (50.0, 105.0), (50, 1)),
            (0.0, -100.0, (50.0, -5.0), (50, 98)),
        ] {
            let l = Layout { machines: vec![hub.clone(), mach("o", ox, oy, vec![mon(0, 0, 100, 100, 1.0, true)])] };
            let Step::Cross(1, x, y) = l.step(0, (50.0, 50.0), to, |_| true) else { panic!("{to:?}") };
            assert_eq!(l.machines[1].to_px(x, y), want);
        }
    }

    #[test]
    fn diagonal_exit_uses_the_side_crossed_first_then_slides() {
        let l = example();
        // 右上角斜着冲出：右边没有邻居，仍应从上边进入电脑1
        assert!(matches!(l.step(0, (3830.0, 3.0), (3850.0, -20.0), |_| true), Step::Cross(1, ..)));
    }

    #[test]
    fn negative_coordinates_and_fractional_scale_round_trip() {
        let m = mach("a", 123.4, -77.7, vec![mon(-2560, -300, 2560, 1600, 1.5, true), mon(0, 0, 1920, 1080, 1.25, false)]);
        for p in [(-2560, -300), (-1, 1299), (0, 0), (1919, 1079), (777, 333)] {
            let (x, y) = m.to_canvas(p.0, p.1);
            assert_eq!(m.to_px(x, y), p);
        }
    }

    #[test]
    fn snap_makes_neighbours_touch_without_overlap() {
        for (ox, oy) in [(2000.0, -1200.0), (100.0, 100.0), (-5000.0, 40.0), (900.0, 3000.0), (1900.0, 1000.0)] {
            let mut l = example();
            l.machines[1].ox = ox;
            l.machines[1].oy = oy;
            l.snap(1, true);
            let a = l.machines[1].rects()[0];
            let host = l.machines[0].rects();
            assert!(host.iter().all(|h| !h.overlaps(&a)), "{ox},{oy}");
            assert!(l.reachable(|_| true)[1], "{ox},{oy}");
        }
    }

    #[test]
    fn snap_is_noop_for_valid_layout() {
        let mut l = example();
        l.snap(1, false);
        assert_eq!(l, example());
    }

    #[test]
    fn upsert_places_new_machine_reachable_and_keeps_existing_position() {
        let mut l = example();
        l.upsert("pc3", "三", vec![mon(-1920, 0, 1920, 1080, 1.0, false), mon(0, 0, 1920, 1080, 1.0, true)]);
        assert!(l.reachable(|_| true).iter().all(|b| *b));
        let before = l.clone();
        let m = l.machines[1].monitors.clone();
        l.upsert("pc1", "pc1", m);
        assert_eq!(l, before);
    }

    #[test]
    fn new_machine_sits_next_to_host_even_if_others_are_offline() {
        let mut l = example();
        l.upsert("pc3", "三", vec![mon(0, 0, 1920, 1080, 1.0, true)]);
        assert!(l.reachable(|i| i != 1)[2]);
    }

    #[test]
    fn host_resolution_change_keeps_everyone_attached() {
        let mut l = example();
        l.upsert("pc2", "pc2", vec![mon(0, 0, 1280, 720, 1.0, true)]);
        assert!(l.reachable(|_| true)[1]);
    }

    #[test]
    fn detached_machine_is_unreachable() {
        let mut l = example();
        l.machines[1].oy = -3000.0;
        assert_eq!(l.reachable(|_| true), vec![true, false]);
    }

    fn hd(x: i32) -> Monitor {
        mon(x, 0, 1920, 1080, 1.0, x == 0)
    }

    #[test]
    fn slides_across_seam_of_own_screens_while_pushing_outward() {
        let l = Layout { machines: vec![mach("h", -9999.0, 0.0, vec![hd(0)]), mach("r", 0.0, 0.0, vec![hd(0), hd(1920)])] };
        for (start, dx) in [(1900.0, 15.0), (1940.0, -15.0)] {
            let mut p = (start, 0.0);
            for _ in 0..5 {
                let Step::Stay(x, y) = l.step(1, p, (p.0 + dx, p.1 - 2.0), |_| true) else { panic!() };
                p = (x, y);
            }
            assert_eq!(p, (start + 5.0 * dx, 0.0));
        }
    }

    #[test]
    fn unplugging_a_screen_and_back_restores_the_layout() {
        for (ox, oy) in [(3840.0, 0.0), (1920.0, -1080.0), (1920.0, 1080.0), (-1920.0, 0.0)] {
            let mut l = Layout { machines: vec![mach("h", 0.0, 0.0, vec![hd(0), hd(1920)]), mach("a", ox, oy, vec![hd(0)])] };
            let before = l.clone();
            l.upsert("h", "h", vec![hd(0)]);
            assert!(l.reachable(|_| true)[1]);
            l.upsert("h", "h", vec![hd(0), hd(1920)]);
            assert_eq!(l, before);
        }
    }

    #[test]
    fn chain_of_machines_does_not_become_an_island() {
        let mut l = Layout {
            machines: vec![
                mach("h", 0.0, 0.0, vec![hd(0), hd(1920)]),
                mach("a", 3840.0, 0.0, vec![hd(0)]),
                mach("b", 5760.0, 0.0, vec![hd(0)]),
            ],
        };
        l.upsert("h", "h", vec![hd(0)]);
        assert_eq!(l.reachable(|_| true), vec![true; 3]);
    }

    #[test]
    fn new_machine_avoids_leaning_on_offline_one() {
        let mut l = Layout { machines: vec![mach("h", 0.0, 0.0, vec![hd(0)]), mach("a", 1920.0, 0.0, vec![hd(0)])] };
        l.upsert("b", "b", vec![hd(0)]);
        assert!(l.reachable(|i| i != 1)[2]);
    }

    #[test]
    fn tiny_screen_never_panics() {
        for scale in [0.5, 1.25, 1.5, 1.75, 3.0] {
            for x in -50..50 {
                let l = Layout { machines: vec![mach("h", 0.1, 0.0, vec![mon(x, 0, 1, 1, scale, true)])] };
                let r = l.machines[0].rects()[0];
                l.step(0, (r.x0, r.y0), (r.x0 + 9.0, r.y0 - 9.0), |_| true);
            }
        }
    }

    #[test]
    fn insert_first_keeps_others_and_never_overlaps() {
        let one = |w| vec![mon(0, 0, w, 1080, 1.0, true)];
        // 其他电脑的位置，以及本机应不应该留在默认位置
        for (a, b, w, stay) in [
            ((1920.0, 0.0), (0.0, 1080.0), 1920, true),
            ((1920.0, 0.0), (0.0, 1080.0), 1280, true),
            ((1920.0, 0.0), (0.0, 1080.0), 3840, false),
            // 默认位置被占
            ((0.0, 0.0), (3840.0, 0.0), 1920, false),
            // 默认位置谁也不挨着
            ((9000.0, 0.0), (10920.0, 0.0), 1920, false),
        ] {
            let mut others = vec![mach("a", a.0, a.1, one(1920)), mach("b", b.0, b.1, one(1920))];
            // 临时挪过位置的，也保持原样
            others[1].home = Some((7.0, 7.0));
            let mut l = Layout { machines: others.clone() };
            l.insert_first("me", "me", one(w));
            assert_eq!(l.machines[1..], others, "{a:?} {b:?} {w}：不能挤动别的电脑");
            let me = &l.machines[0];
            assert_eq!((me.id.as_str(), me.home), ("me", Some((me.ox, me.oy))));
            assert_eq!((me.ox, me.oy) == (0.0, 0.0), stay, "{a:?} {b:?} {w}");
            let near = |f: &dyn Fn(&Rect, &Rect) -> bool| others.iter().flat_map(|m| m.rects()).any(|r| me.rects().iter().any(|q| f(q, &r)));
            assert!(!near(&|q, r| q.overlaps(r)), "{a:?} {b:?} {w}：重叠");
            assert!(near(&|q, r| q.touches(r)), "{a:?} {b:?} {w}：不相邻");
        }
        // 没有其他电脑时，和新加入一台一样
        let (mut a, mut b) = (Layout::default(), Layout::default());
        let left = vec![mon(-1920, 0, 1920, 1080, 1.0, false), mon(0, 0, 1920, 1080, 1.0, true)];
        a.insert_first("me", "me", left.clone());
        b.upsert("me", "me", left);
        assert_eq!(a, b);
    }
}
