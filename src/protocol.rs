//! 主控与被控之间的消息。

use crate::layout::Monitor;
use serde::{Deserialize, Serialize};

pub const TCP_PORT: u16 = 24850;
pub const UDP_PORT: u16 = 24850;
pub const MAX_MONITORS: usize = 8;
pub const MAX_MACHINES: usize = 16;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub vk: u16,
    pub scan: u16,
    pub ext: bool,
}

/// 主控 → 被控
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum ToClient {
    Welcome { host: String },
    /// 物理像素，被控自己的虚拟桌面坐标
    Move { x: i32, y: i32 },
    Button { button: Button, down: bool },
    Wheel { horizontal: bool, delta: i32 },
    Key { key: Key, down: bool },
    ReleaseAll,
    /// 用户按着左键往屏幕外推：看看是不是在拖内容
    DragProbe { no: u32 },
    /// 带着内容进来了：用这份内容在光标处开始拖动
    DragEnter { id: u64 },
    /// 带着内容离开了：撤销拖动，不放下
    DragLeave,
    Ping,
}

/// 被控 → 主控
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum ToHost {
    Hello { id: String, name: String, monitors: Vec<Monitor> },
    Monitors(Vec<Monitor>),
    /// 另开的一条连接，专传剪贴板内容，免得大文件拖慢键鼠
    Clip { id: String },
    /// DragProbe 的答复。None = 不是在拖内容
    Drag { no: u32, id: Option<u64> },
    Ping,
    /// 另开的一条连接，专传看屏幕的结论
    Look { id: String, ver: u16 },
}

/// 对方发来的显示屏数据不可信，先检查再用于几何计算。
pub fn valid_monitors(ms: &[Monitor]) -> bool {
    const LIM: i32 = 200_000;
    // 过小的屏没有意义，只可能是恶意数据
    const MIN: i32 = 100;
    !ms.is_empty()
        && ms.len() <= MAX_MONITORS
        && ms.iter().all(|m| {
            m.name.len() <= 64
                && (-LIM..=LIM).contains(&m.x)
                && (-LIM..=LIM).contains(&m.y)
                && (MIN..=LIM).contains(&m.w)
                && (MIN..=LIM).contains(&m.h)
                && (0.5..=10.0).contains(&m.scale)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::mon;

    #[test]
    fn rejects_hostile_monitors() {
        let ok = mon(0, 0, 1920, 1080, 1.0, true);
        assert!(valid_monitors(std::slice::from_ref(&ok)));
        assert!(!valid_monitors(&[]));
        assert!(!valid_monitors(&vec![ok.clone(); 9]));
        for bad in [
            Monitor { w: 0, ..ok.clone() },
            Monitor { h: -5, ..ok.clone() },
            Monitor { x: i32::MIN, ..ok.clone() },
            Monitor { scale: f64::NAN, ..ok.clone() },
            Monitor { scale: 0.0, ..ok.clone() },
        ] {
            assert!(!valid_monitors(&[bad]));
        }
    }
}
