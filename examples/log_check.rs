//! 检查日志和进程设置是否生效。先把环境变量 JOYPASS_DIR 设成临时目录。
use windows_sys::Win32::System::Threading::*;
fn main() {
    assert!(std::env::var_os("JOYPASS_DIR").is_some(), "先设置 JOYPASS_DIR");
    joypass::logfile::start();
    joypass::win::stay_responsive();
    let (mut a, mut b) = (0, 0);
    unsafe { GetProcessWorkingSetSize(GetCurrentProcess(), &mut a, &mut b) };
    println!("优先级 {:#x}，最少保留 {} MB，内存占用 {}%", unsafe { GetPriorityClass(GetCurrentProcess()) }, a >> 20, joypass::win::memory_load());
    println!("{}", std::fs::read_to_string(joypass::logfile::path()).unwrap());
}
