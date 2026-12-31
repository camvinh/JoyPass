//! 多台 Windows 电脑共用一套鼠标键盘。

pub mod client;
pub mod clip;
pub mod engine;
pub mod gaze;
pub mod host;
pub mod icon;
pub mod image;
pub mod lang;
pub mod layout;
pub mod logfile;
pub mod net;
pub mod protocol;
pub mod win;
pub mod config;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
