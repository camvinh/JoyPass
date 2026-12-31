#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod gaze_ctl;
mod gaze_view;
mod theme;
mod view;

use joypass::config::Config;
use joypass::lang::tr;
use joypass::tf;
use eframe::egui;
use joypass::win;
use std::time::Duration;

fn main() {
    if win::helper::run_if_asked() || win::logon::run_if_asked() {
        return;
    }
    win::init_dpi();
    // 切换到管理员身份时，新进程要等旧进程退出：它停网络和摄像头最多要好几秒
    let again = std::env::args().any(|a| a == "--wait");
    let tries = if again { 150 } else { 1 };
    let ok = (0..tries).any(|i| {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        win::single_instance()
    });
    let silent = std::env::args().any(|a| a == win::autostart::SILENT);
    if !ok {
        if silent {
            return;
        }
        joypass::lang::set(joypass::config::saved_lang());
        win::message_box(tr("欣越已在运行。请点击任务栏右下角的托盘图标打开它。如果 Windows 正在询问是否允许，请先回答。"));
        return;
    }

    // 要在读设置之前：读的时候可能会另存坏文件，新进程就不知道要告诉用户了。
    // 用户点了“否”就用普通身份继续。开机启动时没人点，不申请
    let trial = std::env::var_os("JOYPASS_DIR").is_some();
    if may_ask(silent, again, trial) && win::can_elevate() && joypass::config::saved_admin() && win::relaunch_admin() {
        return;
    }

    if win::is_admin() {
        win::task::hold_exe();
    }
    // 只读一次。要等旧进程退出后再读，否则会漏掉它最后保存的改动
    let cfg = joypass::logfile::start_after(Config::load);
    joypass::lang::set(cfg.lang);
    win::stay_responsive();
    let icon = egui::IconData { rgba: joypass::icon::rgba(256), width: 256, height: 256 };
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 680.0])
            .with_min_inner_size([620.0, 480.0])
            .with_active(!silent)
            .with_icon(icon),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native(tr("欣越 JoyPass"), opts, Box::new(move |cc| Ok(Box::new(app::App::new(cc, silent, cfg))))) {
        win::message_box(&tf!("窗口启动失败：{e}", e));
    }
}

/// 这样启动时，可以申请管理员权限吗。
fn may_ask(silent: bool, again: bool, trial: bool) -> bool {
    !silent && !again && !trial
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_normal_start_asks() {
        for i in 0..8 {
            assert_eq!(super::may_ask(i & 1 > 0, i & 2 > 0, i & 4 > 0), i == 0);
        }
    }
}
