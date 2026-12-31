//! 真机检查摄像头和看的线程。**会打开摄像头。** 只打印数字，不保存、不发送画面。
//!
//! `cargo run --release --example eye_probe -- <秒数>`
//! 每次判断一行：秒数、画面尺寸、左右角度、上下角度、找脸用时；找不到脸写“没有脸”。
//! `eye_probe guide`：按提示做 5 个动作，约 45 秒，每个动作只打印中位数。
//! 结束时先放开摄像头，打印关闭用时和处理器占用，再停 3 秒，供查看指示灯。

use joypass::gaze::eye::{Eyes, Finder, Image, Want};
use joypass::gaze::track::{Frame, Tracker};
use joypass::win::camera;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static T0: OnceLock<Instant> = OnceLock::new();

fn at() -> f32 {
    T0.get_or_init(Instant::now).elapsed().as_secs_f32()
}

/// 分步模式收集的：左右、上下、模型给的左右、方位角、用时。
static GOT: Mutex<Option<Vec<[f32; 5]>>> = Mutex::new(None);

struct Shown(Tracker);

impl Finder for Shown {
    fn see(&mut self, f: &Image, now: Duration) -> Option<(f32, f32)> {
        let t = Instant::now();
        let head = self.0.see(&Frame { w: f.w, h: f.h, rgb: &f.rgb }, now);
        let ms = t.elapsed().as_millis();
        let r = head.as_ref().map(|h| h.facing());
        if let Some(got) = GOT.lock().unwrap().as_mut() {
            if let Some(h) = &head {
                let (x, y) = h.facing();
                let bearing = h.at[0].atan2(-h.at[2]).to_degrees() as f32;
                got.push([x, y, h.yaw as f32, bearing, ms as f32]);
            }
            return r;
        }
        match r {
            Some((x, y)) => println!("{:5.1} {}x{} 左右 {x:6.1} 上下 {y:6.1} {ms} 毫秒", at(), f.w, f.h),
            None => println!("{:5.1} {}x{} 没有脸 {ms} 毫秒", at(), f.w, f.h),
        }
        r
    }
}

/// 本进程用掉的处理器时间。
fn cpu() -> Duration {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut a, mut b, mut k, mut u) = (z, z, z, z);
    // SAFETY: 四个指针都指向本函数的变量；GetCurrentProcess 是伪句柄。
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u) };
    let n = |f: FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
    Duration::from_nanos((n(k) + n(u)) * 100)
}

/// 收 camera.rs 报的画面时刻。画面时刻和真实时间的差若越来越大，就是画面在系统里积压。
struct Times(Mutex<Vec<(f64, f64)>>);
static TIMES: Times = Times(Mutex::new(Vec::new()));

impl log::Log for Times {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.target() == "camera_time"
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            let ts = r.args().to_string().parse::<i64>().unwrap_or(0) as f64 / 1e7;
            self.0.lock().unwrap().push((at() as f64, ts));
        }
    }
    fn flush(&self) {}
}

fn beep(times: u32) {
    for _ in 0..times {
        // SAFETY: 只发声，没有指针
        unsafe { windows_sys::Win32::System::Diagnostics::Debug::Beep(880, 150) };
        std::thread::sleep(Duration::from_millis(80));
    }
}

/// 每步：提示，5 秒准备，响一声，记 3 秒，响两声。
fn guide() {
    const STEPS: [&str; 5] = [
        "坐在正中，脸和眼睛都对着摄像头",
        "身体移到左边（你自己的左手边），脸仍对着摄像头",
        "身体移到右边，脸仍对着摄像头",
        "回到正中，抬头看摄像头上方",
        "正中，低头看键盘",
    ];
    println!("响一声后保持不动，响两声后换下一个动作。");
    let mut out = Vec::new();
    for (i, what) in STEPS.iter().enumerate() {
        println!("\n第 {} 步：{what}", i + 1);
        std::thread::sleep(Duration::from_secs(5));
        beep(1);
        *GOT.lock().unwrap() = Some(Vec::new());
        std::thread::sleep(Duration::from_secs(3));
        let got = GOT.lock().unwrap().replace(Vec::new()).unwrap_or_default();
        beep(2);
        let mid = |k: usize| {
            let mut v: Vec<f32> = got.iter().map(|g| g[k]).collect();
            v.sort_by(f32::total_cmp);
            (v.get(v.len() / 2).copied().unwrap_or(f32::NAN), v.last().copied().unwrap_or(0.0) - v.first().copied().unwrap_or(0.0))
        };
        let (x, y) = (mid(0), mid(1));
        out.push(format!(
            "第 {} 步 {:2} 帧 | 左右 {:6.1}（晃动 {:4.1}） 上下 {:6.1}（晃动 {:4.1}） | 模型左右 {:6.1} 方位 {:6.1} | {:.0} 毫秒",
            i + 1, got.len(), x.0, x.1, y.0, y.1, mid(2).0, mid(3).0, mid(4).0
        ));
    }
    println!("\n结果：");
    for l in out {
        println!("{l}");
    }
}

fn main() {
    let _ = log::set_logger(&TIMES);
    log::set_max_level(log::LevelFilter::Trace);
    let guided = std::env::args().nth(1).is_some_and(|a| a == "guide");
    if guided {
        *GOT.lock().unwrap() = Some(Vec::new());
    }
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(5).min(60);
    at();
    // 只写名字，不写标识
    println!("摄像头：{:?}", camera::list().unwrap_or_default().into_iter().map(|(_, name)| name).collect::<Vec<_>>());
    let last = std::sync::Mutex::new(None);
    let eyes = Eyes::start(
        Box::new(|d, wanted| {
            let t = Instant::now();
            let r = camera::open(d, wanted);
            println!("{:5.1} 打开用时 {} 毫秒：{:?}", at(), t.elapsed().as_millis(), r.as_ref().map(|_| "成功").map_err(|e| *e));
            r
        }),
        || Some(Box::new(Shown(Tracker::load()?))),
        move |v| {
            let now = std::mem::discriminant(&v.eye);
            if last.lock().unwrap().replace(now) != Some(now) {
                println!("{:5.1} 结论 {:?}", at(), v.eye);
            }
        },
    );
    let (c, t) = (cpu(), Instant::now());
    eyes.set(Want { on: true, me: "me".into(), ..Default::default() });
    if guided {
        guide();
    } else {
        std::thread::sleep(Duration::from_secs(secs));
    }
    let v = TIMES.0.lock().unwrap().clone();
    if let (Some(a), Some(b)) = (v.first(), v.last()) {
        let late = |x: &(f64, f64)| (x.0 - a.0) - (x.1 - a.1);
        let most = v.iter().map(late).fold(f64::MIN, f64::max);
        println!("取了 {} 张，每秒 {:.1} 张；比第一张多晚：最后 {:.0} 毫秒，最多 {:.0} 毫秒", v.len(), v.len() as f64 / (b.0 - a.0), late(b) * 1000.0, most * 1000.0);
    }
    println!("处理器占用：一个核的 {:.0}%", (cpu() - c).as_secs_f32() / t.elapsed().as_secs_f32() * 100.0);
    let t = Instant::now();
    drop(eyes);
    println!("关闭用时 {} 毫秒。指示灯现在应该灭了。", t.elapsed().as_millis());
    std::thread::sleep(Duration::from_secs(3));
}
