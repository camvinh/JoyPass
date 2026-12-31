//! 停手时间：钩子记下的用户操作，以及系统的 GetLastInputInfo。
//!
//! 两个问题的实测结果（`examples/idle_probe.rs`，由协调者在用户同意后运行）：
//! 1. 键鼠事件被钩子拦下后，GetLastInputInfo 是否更新：没有核实。
//! 2. 程序自己调用 SetCursorPos 是否更新它：没有核实。
//!    先按“会更新”实现：主控上系统时间只有比钩子看到的任何事件晚 50 毫秒以上
//!    （说明有钩子看不见的输入）才采用；控制别的电脑时只用钩子记下的时间。

use std::sync::atomic::{
    AtomicBool, AtomicU32, AtomicU64,
    Ordering::{Acquire, Release},
};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

/// 1 秒内累计移动超过这么多像素才算一次操作
const SHAKE_PX: i32 = 5;
const SHAKE_MS: i32 = 1000;
/// 系统时间比钩子看到的任何事件晚这么多，才当作钩子看不见的输入
const UNSEEN_MS: i32 = 50;

/// 两个 32 位毫秒时刻相差多久。会回绕，差值按有符号数算，负数（`now` 更早）为 0。
pub fn since(last: u32, now: u32) -> u32 {
    (now.wrapping_sub(last) as i32).max(0) as u32
}

/// 系统记下的最后一次输入的时刻。失败返回 None。
fn system_time() -> Option<u32> {
    let mut i = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe { (GetLastInputInfo(&mut i) != 0).then_some(i.dwTime) }
}

/// 距离系统记下的最后一次输入多久。失败时当作刚操作过（0），宁可不切。
pub fn system_idle() -> u32 {
    system_time().map_or(0, |t| since(t, tick()))
}

/// 1 秒内累计移动超过 5 像素才算操作。桌面震动这类小抖动不该让停手时间永远清零。
#[derive(Default)]
pub struct Moves {
    /// 当前这一秒的起点
    start: u32,
    total: i32,
    on: bool,
}

impl Moves {
    /// 记下一次位移（像素）。用当前时间，不信事件自带的时间戳。
    pub fn add(&mut self, dx: i32, dy: i32) -> bool {
        self.add_at(tick(), dx, dy)
    }

    /// 按给定时刻累计。累计超过 5 像素时返回 true，并开始新的一秒。
    fn add_at(&mut self, time: u32, dx: i32, dy: i32) -> bool {
        if !self.on || time.wrapping_sub(self.start) as i32 >= SHAKE_MS {
            self.start = time;
            self.total = 0;
            self.on = true;
        }
        self.total += dx.abs() + dy.abs();
        if self.total <= SHAKE_PX {
            return false;
        }
        self.total = 0;
        self.start = time;
        true
    }
}

/// 最近一次键鼠操作的时间（GetTickCount 的毫秒数）。钩子线程写，其他线程读。
#[derive(Default)]
pub struct Idle {
    /// 最后一次算操作的时刻
    last: AtomicU32,
    seen: AtomicBool,
    /// 钩子看到的任何键鼠事件的时刻（含小抖动、自己注入的）。0 = 还没见过
    any: AtomicU64,
    /// 最后一次操作鼠标（移动、按键、滚轮）的时刻 + 1。0 = 还没有过
    mouse: AtomicU64,
}

impl Idle {
    /// 钩子收到算操作的键鼠事件时调用。用当前时间，不信事件自带的时间戳。
    pub fn touch(&self) {
        self.last.store(tick(), Release);
        self.seen.store(true, Release);
    }

    /// 操作的是鼠标时，除了 `touch` 还要调用。
    pub fn touch_mouse(&self) {
        self.mouse.store(tick() as u64 + 1, Release);
    }

    /// 多久没动鼠标了（毫秒）。只算钩子看到的；从没动过返回最大值。
    pub fn mouse_ms(&self) -> u32 {
        match self.mouse.load(Acquire) {
            0 => u32::MAX,
            v => since((v - 1) as u32, tick()),
        }
    }

    /// 钩子收到任何键鼠事件时调用：包括小抖动、自己注入的和被吞掉的。
    /// 在回调最前面调用，只写这一个原子量。
    pub fn saw(&self) {
        self.any.store(tick() as u64 + 1, Release);
    }

    #[cfg(test)]
    pub fn touched(&self) -> bool {
        self.seen.load(Acquire)
    }

    /// 测试用：钩子最后一次看到事件在 `any` 毫秒前，最后一次操作在 `op` 毫秒前。
    #[cfg(test)]
    pub fn pretend(&self, op: u32, any: u32) {
        self.last.store(tick().wrapping_sub(op), Release);
        self.seen.store(true, Release);
        self.any.store(tick().wrapping_sub(any) as u64 + 1, Release);
    }

    #[cfg(test)]
    pub fn forget(&self) {
        self.seen.store(false, Release);
        self.mouse.store(0, Release);
    }

    /// 停手多久了（毫秒）。`on_host` = 当前在主控上。
    pub fn ms(&self, on_host: bool) -> u32 {
        let hook = self.seen.load(Acquire).then(|| self.last.load(Acquire));
        let any = match self.any.load(Acquire) {
            0 => None,
            v => Some((v - 1) as u32),
        };
        merged(hook, any, system_time(), tick(), on_host)
    }
}

/// 合并各来源的最后操作时刻，算出停手多久（毫秒）。
/// - `hook`：钩子记下的最后一次算操作的时刻
/// - `any`：钩子看到的任何键鼠事件的时刻
/// - `sys`：系统 GetLastInputInfo 记下的最后输入时刻
///
/// 钩子还没记录过操作时退回系统时间（连系统时间也没有就当作刚操作过）。
/// 主控上系统时间只有比 `any` 晚 50 毫秒以上，才说明有钩子看不见的输入，才采用；
/// 否则只用钩子时间。控制别的电脑时只用钩子时间。
fn merged(hook: Option<u32>, any: Option<u32>, sys: Option<u32>, now: u32, on_host: bool) -> u32 {
    let Some(h) = hook else {
        return sys.map_or(0, |s| since(s, now));
    };
    let unseen = on_host
        && match (sys, any) {
            (Some(s), Some(a)) => s.wrapping_sub(a) as i32 >= UNSEEN_MS,
            (Some(_), None) => true,
            _ => false,
        };
    let last = match sys {
        Some(s) if unseen && s.wrapping_sub(h) as i32 > 0 => s,
        _ => h,
    };
    since(last, now)
}

fn tick() -> u32 {
    unsafe { GetTickCount() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_handles_order_and_wrap() {
        assert_eq!(since(100, 50), 0, "now 更早算 0");
        assert_eq!(since(u32::MAX - 9, 10), 20, "回绕");
        assert_eq!(since(5, 1005), 1000);
    }

    #[test]
    fn small_shakes_do_not_count() {
        let mut m = Moves::default();
        // 每 100 毫秒 1 像素，共 1 秒内 4 像素：不算操作
        for i in 0..4 {
            assert!(!m.add_at(10_000 + i * 100, 1, 0), "{i}");
        }
        // 同一秒再加 2 像素：超过 5，算操作
        assert!(m.add_at(10_400, 2, 0));
        // 刚好 5 像素还不算，第 6 像素才算
        assert!(!m.add_at(12_000, 3, 0));
        assert!(!m.add_at(12_100, 2, 0));
        assert!(m.add_at(12_200, 1, 0), "5 + 1 = 6");
        // 隔 1.1 秒后重新累计：旧的那几像素不带过来
        assert!(!m.add_at(13_400, 1, 0));
        assert!(!m.add_at(13_500, 1, 0));
        assert!(!m.add_at(13_600, 1, 0));
        assert!(!m.add_at(13_700, 1, 0));
        assert!(!m.add_at(13_800, 1, 0), "5 像素还不算");
        assert!(m.add_at(13_900, 1, 0), "第 6 像素才算");
        // 一秒内刚好 5 像素不算；隔一秒后旧的 5 像素不带过来
        let mut m = Moves::default();
        assert!(!m.add_at(1000, 2, 0));
        assert!(!m.add_at(1100, 3, 0));
        assert!(!m.add_at(2500, 1, 0), "新的一秒重新累计");
        assert!(m.add_at(2600, 5, 0), "1 + 5 = 6");
        // 上下也照算
        assert!(!m.add_at(20_000, 0, 3));
        assert!(m.add_at(20_100, 0, 3), "3 + 3 = 6 > 5");
    }

    #[test]
    fn tiny_shakes_do_not_reset_idle() {
        // 5 秒前按过键，之后只有 1 像素小抖动：钩子看到了（any 跟着更新），系统时间也更新
        assert_eq!(merged(Some(5_000), Some(9_950), Some(9_960), 10_000, true), 5_000, "抖动不算操作");
        // 系统时间比 any 晚 49 毫秒：还不够，只用钩子时间
        assert_eq!(merged(Some(5_000), Some(9_000), Some(9_049), 10_000, true), 5_000);
    }

    #[test]
    fn unseen_input_counts_on_host() {
        // 管理员窗口在前台时按了键：钩子没看见，系统时间比 any 晚得多
        assert_eq!(merged(Some(5_000), Some(6_000), Some(9_500), 10_000, true), 500);
        // 刚好晚 50 毫秒也算
        assert_eq!(merged(Some(5_000), Some(9_000), Some(9_050), 10_000, true), 950);
        // 系统时间更早：仍用钩子记下的
        assert_eq!(merged(Some(5_000), Some(6_000), Some(4_000), 10_000, true), 5_000);
        // 控制别的电脑时不用系统时间
        assert_eq!(merged(Some(5_000), Some(6_000), Some(9_500), 10_000, false), 5_000);
    }

    #[test]
    fn own_cursor_moves_do_not_count() {
        // 自己 SetCursorPos 产生的事件带 TAG/MOVING：any 也更新，系统时间不比 any 晚
        assert_eq!(merged(Some(4_000), Some(9_980), Some(9_970), 10_000, true), 6_000);
        // 自己注入的事件之后系统时间只比 any 晚 39 毫秒，不采用
        assert_eq!(merged(Some(4_000), Some(9_960), Some(9_999), 10_000, true), 6_000);
    }

    #[test]
    fn wraps_around() {
        // 刚好跨过 u32 回绕
        assert_eq!(since(u32::MAX - 99, 100), 200);
        // 系统时间跨回绕后比 any 晚 111 毫秒：采用
        assert_eq!(merged(Some(u32::MAX - 100), Some(u32::MAX - 10), Some(100), 1_000, true), 900);
        // 系统时间比 any 更早（差为负）：不采用
        assert_eq!(merged(Some(u32::MAX - 100), Some(u32::MAX - 10), Some(u32::MAX - 200), 1_000, true), 1_101);
        // 跨回绕算差值：49 毫秒不够，50 毫秒才采用
        assert_eq!(merged(Some(10), Some(u32::MAX - 10), Some(38), 5_000, true), 4_990);
        assert_eq!(merged(Some(10), Some(u32::MAX - 10), Some(39), 5_000, true), 4_961);
    }

    #[test]
    fn no_hook_record_uses_system_time() {
        // 钩子还没记过操作：退回系统时间
        assert_eq!(merged(None, None, Some(9_000), 10_000, true), 1_000);
        // 控制别的电脑时也一样退回系统时间
        assert_eq!(merged(None, Some(9_900), Some(9_900), 10_000, false), 100);
        // 系统时间也没有：当作刚操作过，宁可不切
        assert_eq!(merged(None, None, None, 10_000, true), 0);
    }

    #[test]
    fn saw_notes_events_without_counting_them() {
        use std::sync::atomic::Ordering::Acquire;
        let i = Idle::default();
        assert_eq!(i.any.load(Acquire), 0, "还没见过事件");
        i.saw();
        assert_ne!(i.any.load(Acquire), 0, "看到了事件");
        assert!(!i.seen.load(Acquire), "小抖动和注入的事件不算操作");
        i.touch();
        assert!(i.seen.load(Acquire), "算操作");
        // 刚操作过：不管在不在主控，停手时间都很短
        assert!(i.ms(true) < 500);
        assert!(i.ms(false) < 500);
    }

    /// 在主控上要看系统时间，控制别的电脑时不看：两种都要传到 `merged`
    #[test]
    fn ms_tells_host_from_remote() {
        let i = Idle::default();
        // 假装钩子一天没见过事件；系统记下的最后输入一定更晚
        i.pretend(86_400_000, 86_400_000);
        assert!(i.ms(false) >= 86_400_000);
        if system_idle() < 80_000_000 {
            assert!(i.ms(true) < 80_000_000, "主控上要采用系统时间");
        }
    }

    #[test]
    fn moves_add_counts_on_current_time() {
        let mut m = Moves::default();
        for i in 0..5 {
            assert!(!m.add(1, 0), "{i}");
        }
        assert!(m.add(1, 0), "1 秒内加起来超过 5 像素");
    }
}
