//! 摄像头：列出设备、打开、按需取一张画面。
//!
//! 媒体 DLL 全部运行时加载：没有媒体组件的 Windows 上程序也要能启动。
//! 写法照 `spikes/camera`（真机验证过的结论见那里的 README）。

use crate::gaze::eye::{Camera, Image, Wanted};
use crate::gaze::Why;
use std::ffi::c_void;
use std::mem::transmute_copy;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{implement, s, GUID, HRESULT, Interface, PCSTR, PCWSTR, Ref};
use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL, HMODULE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

/// dll 的顺序：mfplat、mf、mfreadwrite。
const DLLS: [&str; 3] = ["mfplat.dll", "mf.dll", "mfreadwrite.dll"];

/// 库里没有这个 GUID，值抄自 mfidl.h，出处见 spikes/camera/README.md。
const SHARE_MODE: GUID = GUID::from_u128(0x44d1a9bc_2999_4238_ae43_0730ceb2ab1b);

/// 共享方式要求 Windows 11 build 26100，更低的版本不用共享。
const SHARE_BUILD: u32 = 26100;

/// 没枚举到摄像头：ERROR_NOT_FOUND 的 HRESULT。
const E_NO_CAMERA: HRESULT = HRESULT(0x8007_0490u32 as i32);
/// 缓冲区和 stride 对不上：ERROR_INVALID_DATA 的 HRESULT。
const E_BAD_SIZE: HRESULT = HRESULT(0x8007_000Du32 as i32);
/// 打开到一半不要了：ERROR_CANCELLED 的 HRESULT。
const E_CALLED_OFF: HRESULT = HRESULT(0x8007_04C7u32 as i32);
/// 首帧等太久：ERROR_TIMEOUT 的 HRESULT。
const E_TIMEOUT: HRESULT = HRESULT(0x8007_05B4u32 as i32);

/// 摄像头被别的程序占着时的一类 HRESULT。实测 0xC00D3704 在打开“成功”之后由回调报出。
const BUSY: [HRESULT; 5] = [
    MF_E_HW_MFT_FAILED_START_STREAMING,    // 0xC00D3704，实测
    MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED, // 0xC00D3EA3，被别的程序抢走
    HRESULT(0x8007_00AAu32 as i32),        // ERROR_BUSY
    HRESULT(0x8007_0020u32 as i32),        // ERROR_SHARING_VIOLATION
    HRESULT(0x8007_0964u32 as i32),        // ERROR_DEVICE_IN_USE
];

/// 第一路视频流（MF_SOURCE_READER_FIRST_VIDEO_STREAM）。
const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
/// MF_SOURCE_READERF_* 是 i32 的 newtype，回调给的 flags 是 u32。
const FLAG_ERROR: u32 = MF_SOURCE_READERF_ERROR.0 as u32;
const FLAG_EOS: u32 = MF_SOURCE_READERF_ENDOFSTREAM.0 as u32;
const FLAG_NATIVE: u32 = MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED.0 as u32;
const FLAG_CURRENT: u32 = MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32;

/// next 一次最多等这么久，没新画面就 Ok(None)。
const NEXT_WAIT: Duration = Duration::from_secs(1);
/// open 等首帧最多这么久，超时算 Missing。
const FIRST_WAIT: Duration = Duration::from_secs(5);
/// 关闭时先 Flush 并等 OnFlush，最多这么久。
const FLUSH_WAIT: Duration = Duration::from_secs(1);
/// 给出一张以后隔这么久才要下一张：不要的画面系统就不解码、不转换。一秒只看 5 张，
/// 30 张全要，实测多占一个核的约 20%。
const GAP: Duration = Duration::from_millis(120);
/// 列出摄像头最多等这么久。
const LIST_WAIT: Duration = Duration::from_secs(3);
/// 连续这么多帧长度不对就报错。
const BAD_RUN: u32 = 30;

/// 按一组 HRESULT 认原因，不绑定在哪一步出错。其余都算 Missing。
fn classify(hr: HRESULT) -> Why {
    if hr == E_ACCESSDENIED {
        Why::Denied
    } else if BUSY.contains(&hr) {
        Why::Busy
    } else {
        Why::Missing
    }
}

/// 一种原生格式。
#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape {
    w: u32,
    h: u32,
    num: u32,
    den: u32,
    kind: u8,
}

/// 帧率取整到 0.1 帧再比：30.00003 和 30 算一样。None = 没报帧率。
fn tenths(s: &Shape) -> Option<i64> {
    if s.num == 0 || s.den == 0 {
        return None;
    }
    Some((s.num as f64 / s.den as f64 * 10.0).round() as i64)
}

/// 档：0 = 10..=30.5 帧，1 = 低于 10 帧，2 = 没报帧率；超过 30.5 帧的不要（None）。
fn rank(s: &Shape) -> Option<u8> {
    match tenths(s) {
        None => Some(2),
        Some(t) if t > 305 => None,
        Some(t) if t < 100 => Some(1),
        Some(_) => Some(0),
    }
}

/// 离 640×480 多远。
fn distance(s: &Shape) -> i64 {
    (s.w as i64 - 640).abs() + (s.h as i64 - 480).abs()
}

/// 按优先顺序排好的下标：先看档，再选离 640×480 近的，再选帧率高的；同分时未压缩优先。
fn order(formats: &[Shape]) -> Vec<usize> {
    let mut v: Vec<usize> = (0..formats.len())
        .filter(|&i| formats[i].w > 0 && formats[i].h > 0 && rank(&formats[i]).is_some())
        .collect();
    v.sort_by(|&a, &b| {
        let (x, y) = (&formats[a], &formats[b]);
        rank(x)
            .cmp(&rank(y))
            .then(distance(x).cmp(&distance(y)))
            .then(tenths(y).cmp(&tenths(x)))
            .then(x.kind.cmp(&y.kind))
            .then(a.cmp(&b))
    });
    v
}

/// RGB32 没报 stride 或算不出来时，按自下而上（负数）算：颠倒会让上下角度全错，而且不报错。
fn stride_for(default: Option<i32>, header: Option<i32>, w: u32) -> i32 {
    // 0 不是有效的 stride
    default.filter(|s| *s != 0).or(header.filter(|s| *s != 0)).unwrap_or_else(|| -(w.min(i32::MAX as u32 / 4) as i32 * 4))
}

/// 选中的摄像头：标识为空或找不到就用第一个。
fn pick(ids: &[String], device: &str) -> usize {
    if device.is_empty() {
        return 0;
    }
    ids.iter().position(|x| x == device).unwrap_or(0)
}

/// 共享方式要求 Windows 11 build 26100。
fn share_ok(build: u32) -> bool {
    build >= SHARE_BUILD
}

/// 运行时取到的 mf 函数。签名抄 windows 0.101 里的 link! 行。
struct Mf {
    startup: unsafe extern "system" fn(u32, u32) -> HRESULT,
    shutdown: unsafe extern "system" fn() -> HRESULT,
    create_attributes: unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT,
    create_media_type: unsafe extern "system" fn(*mut *mut c_void) -> HRESULT,
    enum_sources: unsafe extern "system" fn(*mut c_void, *mut *mut *mut c_void, *mut u32) -> HRESULT,
    create_reader: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    /// 缺这个符号不算加载失败：stride 还有别的办法拿。
    stride_for_header: Option<unsafe extern "system" fn(u32, u32, *mut i32) -> HRESULT>,
    /// 一直不卸载：卸载可能让回调落进已卸掉的代码。
    _dlls: [usize; 3],
}

/// 载入三个 DLL，顺序见 DLLS；缺任何一个就整组不要。
fn load_from(dlls: [&str; 3]) -> Option<Mf> {
    // 前提：DLL 名字写死在本文件里；只从 System32 加载。
    unsafe {
        let h = [load_one(&dlls[0])?, load_one(&dlls[1])?, load_one(&dlls[2])?];
        Some(Mf {
            startup: sym(h[0], s!("MFStartup"))?,
            shutdown: sym(h[0], s!("MFShutdown"))?,
            create_attributes: sym(h[0], s!("MFCreateAttributes"))?,
            create_media_type: sym(h[0], s!("MFCreateMediaType"))?,
            enum_sources: sym(h[1], s!("MFEnumDeviceSources"))?,
            create_reader: sym(h[2], s!("MFCreateSourceReaderFromMediaSource"))?,
            stride_for_header: sym(h[0], s!("MFGetStrideForBitmapInfoHeader")),
            _dlls: [h[0].0 as usize, h[1].0 as usize, h[2].0 as usize],
        })
    }
}

/// 只从 System32 找，不去当前目录和 PATH 里捞。
unsafe fn load_one(name: &str) -> Option<HMODULE> {
    let w: Vec<u16> = name.encode_utf16().chain([0u16]).collect();
    // w 以 0 结尾，在整个调用期间有效；LOAD_LIBRARY_SEARCH_SYSTEM32 只查 System32。
    unsafe { LoadLibraryExW(PCWSTR::from_raw(w.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok() }
}

/// 取不到就用 None。
unsafe fn sym<T: Copy>(m: HMODULE, name: PCSTR) -> Option<T> {
    let p = unsafe { GetProcAddress(m, name) }?;
    // 调用方按这个符号的真实签名使用 p；函数指针和 FARPROC 一样大。
    Some(unsafe { transmute_copy(&p) })
}

/// 这个线程上的 COM 和 Media Foundation 初始化。创建和释放要在同一个线程里配对。
struct Init<'a> {
    mf: &'a Mf,
    com: bool,
    mf_on: bool,
}

impl<'a> Init<'a> {
    fn new(mf: &'a Mf) -> Result<Init<'a>, HRESULT> {
        let mut i = Init { mf, com: false, mf_on: false };
        // 取帧线程是新建的，这时还没初始化过 COM；多线程套间不需要消息循环。
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() {
            return Err(hr);
        }
        i.com = true;
        // 没有媒体组件时 MFStartup 给 E_NOTIMPL，调用方当作 Missing。
        let hr = unsafe { (mf.startup)(MF_VERSION, MFSTARTUP_FULL) };
        if hr.is_err() {
            return Err(hr);
        }
        i.mf_on = true;
        Ok(i)
    }

    /// 不关了。
    fn leak(&mut self) {
        self.mf_on = false;
        self.com = false;
    }

    /// 先 MFShutdown 再 CoUninitialize。调用时所有媒体对象都必须已经释放。
    fn finish(&mut self) {
        if self.mf_on {
            // 前提：调用方已经释放所有媒体对象；函数指针来自常驻的 mfplat.dll。
            unsafe { let _ = (self.mf.shutdown)(); }
            self.mf_on = false;
        }
        if self.com {
            // 前提：和本对象的 CoInitializeEx 在同一个线程里配对调用。
            unsafe { CoUninitialize() };
            self.com = false;
        }
    }
}

impl Drop for Init<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// 回调线程放进通道的东西。
enum Got {
    Sample(Msg),
    Flush,
}

/// 一次异步读取的结果。IMFSample 是 COM 接口，windows-rs 没标 Send；
/// 样本的所有权只从回调线程转到取帧线程，所以手动声明可以跨线程。
struct Msg {
    hr: HRESULT,
    flags: u32,
    /// 画面的时刻，单位 100 纳秒
    at: i64,
    sample: Option<IMFSample>,
}

unsafe impl Send for Msg {}

/// 只把回调结果放进通道，不做别的，也不能 panic。
#[implement(IMFSourceReaderCallback)]
struct Callback {
    tx: Sender<Got>,
}

impl IMFSourceReaderCallback_Impl for Callback_Impl {
    fn OnReadSample(&self, hr: HRESULT, _: u32, flags: u32, at: i64, sample: Ref<IMFSample>) -> windows::core::Result<()> {
        let _ = self.tx.send(Got::Sample(Msg { hr, flags, at, sample: sample.cloned() }));
        Ok(())
    }

    fn OnFlush(&self, _: u32) -> windows::core::Result<()> {
        let _ = self.tx.send(Got::Flush);
        Ok(())
    }

    fn OnEvent(&self, _: u32, _: Ref<IMFMediaEvent>) -> windows::core::Result<()> {
        Ok(())
    }
}

/// 当前输出画面的形状。stride 为负表示自下而上。
#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    w: usize,
    h: usize,
    stride: i32,
}

/// 一个打开着的摄像头。一次只发一个异步读取，所以通道里最多等着一张画面。
struct Cam {
    init: Init<'static>,
    reader: Option<IMFSourceReader>,
    source: Option<IMFMediaSource>,
    callback: Option<IMFSourceReaderCallback>,
    rx: Option<Receiver<Got>>,
    lay: Layout,
    /// 已经发了 ReadSample，还没收到回调
    pending: bool,
    /// 连续长度不对的帧数
    bad_run: u32,
    /// 上一张给出的时刻
    given: Option<Instant>,
    /// 写日志用
    name: String,
}

impl Camera for Cam {
    fn next(&mut self) -> Result<Option<Image>, Why> {
        self.pull(NEXT_WAIT).map_err(|hr| {
            note(hr, &self.name);
            classify(hr)
        })
    }
}

impl Drop for Cam {
    fn drop(&mut self) {
        self.close();
    }
}

impl Cam {
    /// 等一张新画面，最多 `wait`；没有新画面给 `Ok(None)`。
    fn pull(&mut self, wait: Duration) -> Result<Option<Image>, HRESULT> {
        let deadline = Instant::now() + wait;
        loop {
            if !self.pending {
                let rest = self.given.map_or(Duration::ZERO, |t| GAP.saturating_sub(t.elapsed()));
                if !rest.is_zero() {
                    let left = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(rest.min(left));
                    if rest >= left {
                        return Ok(None);
                    }
                    continue;
                }
                let r = self.reader.as_ref().ok_or(E_FAIL)?;
                // 前提：r 是本对象持有的 reader，STREAM 是固定常量。一次只发一个异步读取，
                // 回调线程把样本放进通道，这里只等通道。
                unsafe { r.ReadSample(STREAM, 0, None, None, None, None) }.map_err(|e| e.code())?;
                self.pending = true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let got = match self.rx.as_ref().ok_or(E_FAIL)?.recv_timeout(left) {
                Ok(g) => g,
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => return Err(E_FAIL),
            };
            let Got::Sample(m) = got else { continue };
            self.pending = false;
            if m.flags & FLAG_ERROR != 0 || m.hr.is_err() {
                return Err(if m.hr.is_err() { m.hr } else { E_FAIL });
            }
            if m.flags & (FLAG_NATIVE | FLAG_CURRENT) != 0 {
                // 格式变了：以回读的实际格式为准
                let lay = {
                    let r = self.reader.as_ref().ok_or(E_FAIL)?;
                    current(self.init.mf, r)?
                };
                self.lay = lay;
            }
            if m.flags & FLAG_EOS != 0 {
                // 摄像头断开
                return Err(E_FAIL);
            }
            let Some(sample) = m.sample else { continue };
            // 只给真机检查用：看画面有没有在系统里越积越旧
            log::trace!(target: "camera_time", "{}", m.at);
            match frame_of(&sample, &self.lay)? {
                Some(rgb) => {
                    self.bad_run = 0;
                    self.given = Some(Instant::now());
                    return Ok(Some(Image { w: self.lay.w, h: self.lay.h, rgb }));
                }
                None => {
                    self.bad_run += 1;
                    if self.bad_run >= BAD_RUN {
                        return Err(E_BAD_SIZE);
                    }
                }
            }
        }
    }

    /// 先 Flush 并等 OnFlush（最多 1 秒），再按顺序释放 reader、媒体源、通道里的样本，最后 MFShutdown。
    fn close(&mut self) {
        let mut quiet = !self.pending;
        if let Some(r) = self.reader.as_ref() {
            if self.pending {
                // 前提：r 是本对象持有的 reader；Flush 要求建 reader 时设了异步回调。
                // 正在等的 ReadSample 不取消，释放 reader 可能卡住。
                let flushed = unsafe { r.Flush(STREAM) }.is_ok();
                if flushed {
                    if let Some(rx) = self.rx.as_ref() {
                        let deadline = Instant::now() + FLUSH_WAIT;
                        loop {
                            let left = deadline.saturating_duration_since(Instant::now());
                            if left.is_zero() {
                                break;
                            }
                            match rx.recv_timeout(left) {
                                Ok(Got::Sample(_)) => {}
                                Ok(Got::Flush) => {
                                    quiet = true;
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                    }
                }
            }
        }
        self.pending = false;
        self.reader = None;
        self.callback = None;
        if let Some(s) = self.source.take() {
            // 必须 Shutdown 媒体源，否则摄像头指示灯不灭
            unsafe { let _ = s.Shutdown(); }
        }
        if let Some(rx) = self.rx.take() {
            // 通道里剩下的样本在这里释放
            while rx.try_recv().is_ok() {}
        }
        if !quiet {
            // 没等到 OnFlush：可能还有媒体对象在别的线程上没放掉，这时 MFShutdown 不安全。
            // 宁可少关一次（下次打开照样能用），上面的 Shutdown 已经放掉摄像头
            self.init.leak();
        }
        self.init.finish();
    }
}

/// 锁住样本转成 RGB；长度和格式对不上给 None（跳过这帧）。
fn frame_of(sample: &IMFSample, lay: &Layout) -> Result<Option<Vec<u8>>, HRESULT> {
    // 前提：sample 是回调交来的样本，调用期间有效。
    unsafe {
        let buf = sample.ConvertToContiguousBuffer().map_err(|e| e.code())?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        // Lock 给出的指针在 Unlock 前有效，长度是 len 字节。
        buf.Lock(&mut ptr, None, Some(&mut len)).map_err(|e| e.code())?;
        let got = if ptr.is_null() {
            None
        } else {
            to_rgb(slice::from_raw_parts(ptr as *const u8, len as usize), lay.w, lay.h, lay.stride)
        };
        // 不管成不成都解锁
        let _ = buf.Unlock();
        Ok(got)
    }
}

/// BGRX → RGB，自上而下，每像素 3 字节。stride 为负表示内存里自下而上；
/// 行尾填充不算；尺寸离谱或 src 不够给 None。
fn to_rgb(src: &[u8], w: usize, h: usize, stride: i32) -> Option<Vec<u8>> {
    if w == 0 || h == 0 {
        return None;
    }
    let step = stride.unsigned_abs() as usize;
    let row = w.checked_mul(4)?;
    if step < row {
        return None;
    }
    // 末行不需要行尾填充
    let need = (h - 1).checked_mul(step)?.checked_add(row)?;
    if src.len() < need {
        return None;
    }
    let n = w.checked_mul(h)?.checked_mul(3)?;
    let mut out = vec![0u8; n];
    for y in 0..h {
        let at = y * step;
        // 内存第 0 行是显示的最下一行（stride 为负时）
        let disp = if stride < 0 { h - 1 - y } else { y };
        let d = &mut out[disp * w * 3..][..w * 3];
        for x in 0..w {
            let p = &src[at + x * 4..at + x * 4 + 3];
            d[x * 3] = p[2];
            d[x * 3 + 1] = p[1];
            d[x * 3 + 2] = p[0];
        }
    }
    Some(out)
}

/// RtlGetVersion 用的结构，和 OSVERSIONINFOW 布局一致。
#[repr(C)]
struct OsVersionInfoW {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform: u32,
    csd: [u16; 128],
}

/// 当前 Windows 的 build 号。取不到返回 0。
fn windows_build() -> u32 {
    static BUILD: OnceLock<u32> = OnceLock::new();
    // 前提：RtlGetVersion 从 ntdll.dll 运行时取；v 的 size 按它的要求填写。
    *BUILD.get_or_init(|| unsafe {
        let Some(nt) = load_one("ntdll.dll") else { return 0 };
        let Some(f) = sym::<unsafe extern "system" fn(*mut OsVersionInfoW) -> i32>(nt, s!("RtlGetVersion")) else {
            return 0;
        };
        let mut v = OsVersionInfoW {
            size: std::mem::size_of::<OsVersionInfoW>() as u32,
            major: 0,
            minor: 0,
            build: 0,
            platform: 0,
            csd: [0; 128],
        };
        // v 的 size 按 RtlGetVersion 的要求填好；成功返回 0。
        if f(&mut v) == 0 {
            v.build
        } else {
            0
        }
    })
}

/// 当前输出类型的宽高和 stride。
fn current(mf: &Mf, reader: &IMFSourceReader) -> Result<Layout, HRESULT> {
    // 前提：reader 是调用方持有的 COM 对象，STREAM 是固定常量。
    let t = unsafe { reader.GetCurrentMediaType(STREAM) }.map_err(|e| e.code())?;
    Ok(layout(mf, &t))
}

/// 宽高和 stride 都在输出类型里；缺 stride 时按自下而上算。
fn layout(mf: &Mf, t: &IMFMediaType) -> Layout {
    let (w, h) = frame_size(t);
    // 前提：t 是调用方持有的媒体类型。
    let default = unsafe { t.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.ok().map(|v| v as i32);
    let stride = stride_for(default, header_stride(mf, w), w);
    Layout { w: w as usize, h: h as usize, stride }
}

/// RGB32 在 MFGetStrideForBitmapInfoHeader 里的 FourCC/D3DFORMAT 值是 22。
fn header_stride(mf: &Mf, w: u32) -> Option<i32> {
    let f = mf.stride_for_header?;
    let mut s = 0i32;
    // f 是运行时取到的函数；22 是 D3DFMT_X8R8G8B8，s 指向本栈上的变量。
    let hr = unsafe { f(22, w, &mut s) };
    hr.is_ok().then_some(s)
}

/// 宽高挤在 MF_MT_FRAME_SIZE 里：高 32 位是宽，低 32 位是高。
fn frame_size(t: &IMFMediaType) -> (u32, u32) {
    // 前提：t 是调用方持有的媒体类型。
    let v = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
    ((v >> 32) as u32, (v & 0xffff_ffff) as u32)
}

/// MF_MT_FRAME_RATE：高 32 位是分子，低 32 位是分母。
fn frame_rate(t: &IMFMediaType) -> (u32, u32) {
    // 前提：t 是调用方持有的媒体类型。
    let v = unsafe { t.GetUINT64(&MF_MT_FRAME_RATE) }.unwrap_or(0);
    ((v >> 32) as u32, (v & 0xffff_ffff) as u32)
}

/// 0 = NV12/YUY2 等未压缩，1 = MJPG，2 = 其他（如 H264）。
fn subtype_kind(t: &IMFMediaType) -> u8 {
    // 前提：t 是调用方持有的媒体类型。
    let Ok(g) = (unsafe { t.GetGUID(&MF_MT_SUBTYPE) }) else {
        return 2;
    };
    if g == MFVideoFormat_MJPG {
        1
    } else if [
        MFVideoFormat_NV12,
        MFVideoFormat_YUY2,
        MFVideoFormat_RGB24,
        MFVideoFormat_RGB32,
        MFVideoFormat_I420,
        MFVideoFormat_IYUV,
        MFVideoFormat_UYVY,
        MFVideoFormat_NV11,
        MFVideoFormat_YV12,
        MFVideoFormat_YVYU,
    ]
    .contains(&g)
    {
        0
    } else {
        2
    }
}

/// 列出原生格式，到 MF_E_NO_MORE_TYPES 就停。
fn formats(reader: &IMFSourceReader) -> Result<Vec<(Shape, IMFMediaType)>, HRESULT> {
    let mut out = Vec::new();
    let mut last = E_FAIL;
    for i in 0..512 {
        // 前提：reader 是调用方持有的 COM 对象；没有更多类型时它返回错误，循环就停。
        match unsafe { reader.GetNativeMediaType(STREAM, i) } {
            Ok(t) => {
                let (w, h) = frame_size(&t);
                let (num, den) = frame_rate(&t);
                let kind = subtype_kind(&t);
                out.push((Shape { w, h, num, den, kind }, t));
            }
            Err(e) => {
                last = e.code();
                break;
            }
        }
    }
    if out.is_empty() {
        return Err(last);
    }
    Ok(out)
}

/// 空指针当作没拿到对象。
unsafe fn take<T: Interface>(p: *mut c_void) -> Option<T> {
    if p.is_null() {
        None
    } else {
        // p 是新对象的所有权，交给 T 接管引用计数。
        Some(unsafe { T::from_raw(p) })
    }
}

/// HRESULT 不是成功就把它当错误返回。
fn check(hr: HRESULT) -> Result<(), HRESULT> {
    hr.ok().map_err(|_| hr)
}

/// 建带异步回调的 SourceReader；打开视频处理，让驱动把原生格式转成 RGB32。
fn make_reader(mf: &Mf, src: &IMFMediaSource) -> Result<(IMFSourceReader, IMFSourceReaderCallback, Receiver<Got>), HRESULT> {
    // 前提：src 是刚 ActivateObject 得到的媒体源；create_* 是运行时从 mfplat.dll 取到的函数。
    unsafe {
        let mut raw: *mut c_void = std::ptr::null_mut();
        check((mf.create_attributes)(&mut raw, 2))?;
        let attr = take::<IMFAttributes>(raw).ok_or(E_FAIL)?;
        attr.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1).map_err(|e| e.code())?;
        let (tx, rx) = channel();
        let cb: IMFSourceReaderCallback = Callback { tx }.into();
        attr.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &cb).map_err(|e| e.code())?;
        let mut r: *mut c_void = std::ptr::null_mut();
        check((mf.create_reader)(src.as_raw(), attr.as_raw(), &mut r))?;
        let reader = take::<IMFSourceReader>(r).ok_or(E_FAIL)?;
        Ok((reader, cb, rx))
    }
}

/// 先设原生格式，再把输出设成同尺寸的 RGB32。
fn configure(mf: &Mf, reader: &IMFSourceReader, w: u32, h: u32, native: &IMFMediaType) -> Result<Layout, HRESULT> {
    // native 是 GetNativeMediaType 拿到的，归调用者所有，调用期间有效。
    unsafe { reader.SetCurrentMediaType(STREAM, None, native) }.map_err(|e| e.code())?;
    set_rgb32(mf, reader, w, h)
}

/// 不改原生格式（共享方式不许改）：只设同尺寸的 RGB32 输出。
fn shared_configure(mf: &Mf, reader: &IMFSourceReader) -> Result<Layout, HRESULT> {
    // 前提：reader 是调用方持有的 COM 对象。
    let t = unsafe { reader.GetCurrentMediaType(STREAM) }.map_err(|e| e.code())?;
    let (w, h) = frame_size(&t);
    if w == 0 || h == 0 {
        return Err(E_BAD_SIZE);
    }
    set_rgb32(mf, reader, w, h)
}

/// 设 RGB32 输出类型，并回读实际生效的宽高和 stride。
fn set_rgb32(mf: &Mf, reader: &IMFSourceReader, w: u32, h: u32) -> Result<Layout, HRESULT> {
    // 前提：reader 是本对象持有的 COM 对象；create_media_type 来自常驻的 mfplat.dll。
    unsafe {
        let mut raw: *mut c_void = std::ptr::null_mut();
        check((mf.create_media_type)(&mut raw))?;
        let out = take::<IMFMediaType>(raw).ok_or(E_FAIL)?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.code())?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(|e| e.code())?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64).map_err(|e| e.code())?;
        reader.SetCurrentMediaType(STREAM, None, &out).map_err(|e| e.code())?;
    }
    current(mf, reader)
}

/// 非共享方式：按 order 最多试 6 个格式，前一个失败就试下一个。
fn pick_configure(mf: &Mf, reader: &IMFSourceReader) -> Result<Layout, HRESULT> {
    let list = formats(reader)?;
    let shapes: Vec<Shape> = list.iter().map(|(s, _)| *s).collect();
    let ord = order(&shapes);
    if ord.is_empty() {
        // 只有 60 帧之类的格式：用它现在的格式，总比打不开好
        return shared_configure(mf, reader);
    }
    let mut last = E_FAIL;
    for &i in ord.iter().take(6) {
        let (shape, native) = &list[i];
        match configure(mf, reader, shape.w, shape.h, native) {
            Ok(lay) => return Ok(lay),
            Err(hr) => last = hr,
        }
    }
    Err(last)
}

/// 枚举摄像头。拿到的每个 IMFActivate 都归调用者。
fn cameras(mf: &Mf) -> Result<Vec<IMFActivate>, HRESULT> {
    // 前提：create_attributes / enum_sources 是运行时从已加载的 DLL 取到的函数。
    unsafe {
        let mut raw: *mut c_void = std::ptr::null_mut();
        check((mf.create_attributes)(&mut raw, 1))?;
        let attr = take::<IMFAttributes>(raw).ok_or(E_FAIL)?;
        attr.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)
            .map_err(|e| e.code())?;
        let mut arr: *mut *mut c_void = std::ptr::null_mut();
        let mut n = 0u32;
        check((mf.enum_sources)(attr.as_raw(), &mut arr, &mut n))?;
        let mut out = Vec::new();
        if !arr.is_null() {
            // MFEnumDeviceSources 给出 n 个指针，元素的所有权转给 IMFActivate，数组用 CoTaskMemFree 释放。
            for &p in slice::from_raw_parts(arr, n as usize) {
                if let Some(a) = take::<IMFActivate>(p) {
                    out.push(a);
                }
            }
            CoTaskMemFree(Some(arr as *const c_void));
        }
        Ok(out)
    }
}

/// 取字符串属性，没有就给空串。
fn text(a: &IMFActivate, key: &GUID) -> String {
    // 前提：a 是调用方持有的 IMFActivate，key 是本模块的常量 GUID。
    unsafe {
        let Ok(len) = a.GetStringLength(key) else {
            return String::new();
        };
        let mut buf = vec![0u16; len as usize + 1];
        if a.GetString(key, &mut buf, None).is_err() {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

/// 列出摄像头：每项是（标识, 名字）。没装媒体组件给空表；出错给 None，不能说成没有摄像头。
fn list_with(mf: Option<&Mf>) -> Option<Vec<(String, String)>> {
    let Some(mf) = mf else { return Some(Vec::new()) };
    let _init = Init::new(mf).ok()?;
    let acts = cameras(mf).ok()?;
    let link = &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK;
    let name = &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME;
    Some(acts.iter().map(|a| (text(a, link), text(a, name))).collect())
}

/// 三个 DLL 只在第一次用时加载。
fn media() -> Option<&'static Mf> {
    static MF: OnceLock<Option<Mf>> = OnceLock::new();
    MF.get_or_init(|| load_from(DLLS)).as_ref()
}

/// 打开失败时往外传的：原因、原始错误码、摄像头名字、是不是已经开始取画面。
type OpenErr = (Why, HRESULT, String, bool);

/// 共享打不开时，值不值得改用独占。独占会挡住会议软件，所以只在设备不认共享时用：
/// 不允许、正被占用、不要了，换方式都没用。`started`：格式已经设好、开始取画面了，说明设备认共享。
fn worth_exclusive(why: Why, hr: HRESULT, started: bool) -> bool {
    !started && why == Why::Missing && ![E_TIMEOUT, E_NO_CAMERA, E_CALLED_OFF].contains(&hr)
}

/// 同一个错误隔这么久才再记一行。
const NOTE_GAP: Duration = Duration::from_secs(600);

/// 记一行摄像头的错误。每 5 秒重试一次，所以同一个错误不重复记，免得冲掉别的日志。
/// 只写名字和错误码，不写符号链接全文。
fn note(hr: HRESULT, name: &str) {
    static LAST: Mutex<Option<(HRESULT, String, Instant)>> = Mutex::new(None);
    if worth_noting(&mut LAST.lock().unwrap_or_else(|e| e.into_inner()), hr, name, Instant::now()) {
        log::warn!("摄像头出错：{name} 0x{:08x}", hr.0 as u32);
    }
}

fn worth_noting(last: &mut Option<(HRESULT, String, Instant)>, hr: HRESULT, name: &str, now: Instant) -> bool {
    let same = last.as_ref().is_some_and(|(h, n, at)| *h == hr && n == name && now.saturating_duration_since(*at) < NOTE_GAP);
    if !same {
        *last = Some((hr, name.to_string(), now));
    }
    !same
}

/// 空或找不到标识就用第一个；返回实际标识。
fn open_with(mf: Option<&'static Mf>, device: &str, wanted: Wanted) -> Result<(Box<dyn Camera>, String), Why> {
    let Some(mf) = mf else { return Err(Why::Missing) };
    let shared = share_ok(windows_build());
    // 支持共享时先按共享方式打开，设备不认共享再按独占来一次
    let mut bad = match open_one(mf, device, shared, wanted) {
        Ok(x) => return Ok(x),
        Err(e) => e,
    };
    if shared && worth_exclusive(bad.0, bad.1, bad.3) && wanted() {
        bad = match open_one(mf, device, false, wanted) {
            Ok(x) => return Ok(x),
            Err(e) => e,
        };
    }
    let (why, hr, name, _) = bad;
    if hr != E_CALLED_OFF {
        note(hr, &name);
    }
    Err(why)
}

/// 按指定的方式（共享或独占）打开一个摄像头，并等到首帧。
fn open_one(mf: &'static Mf, device: &str, shared: bool, wanted: Wanted) -> Result<(Box<dyn Camera>, String), OpenErr> {
    let init = Init::new(mf).map_err(|hr| (classify(hr), hr, String::new(), false))?;
    let acts = cameras(mf).map_err(|hr| (classify(hr), hr, String::new(), false))?;
    if acts.is_empty() {
        return Err((Why::Missing, E_NO_CAMERA, String::new(), false));
    }
    let link = &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK;
    let ids: Vec<String> = acts.iter().map(|a| text(a, link)).collect();
    // 选中的标识为空或找不到就用第一个；返回实际标识
    let i = pick(&ids, device);
    let id = ids[i].clone();
    let name = text(&acts[i], &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
    let err = |hr: HRESULT| (classify(hr), hr, name.clone(), false);

    if shared {
        // 共享打开：不独占，Windows“相机”和会议软件还能同时用；老驱动不认这个属性就退到独占
        unsafe { acts[i].SetUINT32(&SHARE_MODE, 1) }.map_err(|e| err(e.code()))?;
    }
    // ActivateObject 得到媒体源；隐私设置不允许时这里报 0x80070005
    let src: IMFMediaSource = unsafe { acts[i].ActivateObject() }.map_err(|e| err(e.code()))?;
    // 必须在 cam 之前放掉：cam 关闭时会 MFShutdown 和 CoUninitialize，那以后不能再释放媒体对象
    drop(acts);
    let (reader, cb, rx) = match make_reader(mf, &src) {
        Ok(x) => x,
        Err(hr) => {
            // 已经激活，不 Shutdown 指示灯可能不灭。前提：src 是本函数持有的媒体源
            unsafe { let _ = src.Shutdown(); }
            return Err(err(hr));
        }
    };
    let mut cam = Cam {
        init,
        reader: Some(reader),
        source: Some(src),
        callback: Some(cb),
        rx: Some(rx),
        lay: Layout { w: 0, h: 0, stride: 0 },
        pending: false,
        bad_run: 0,
        given: None,
        name: name.clone(),
    };
    let lay = {
        let r = cam.reader.as_ref().ok_or_else(|| (Why::Missing, E_FAIL, name.clone(), false))?;
        if shared {
            shared_configure(mf, r)
        } else {
            pick_configure(mf, r)
        }
    };
    cam.lay = lay.map_err(err)?;
    // 收到首帧才算打开成功：类型设好不代表有画面，Busy 也到这时才报出来
    let end = Instant::now() + FIRST_WAIT;
    let first = loop {
        if !wanted() {
            break Err(E_CALLED_OFF);
        }
        match cam.pull(Duration::from_millis(100)) {
            Ok(None) if Instant::now() < end => {}
            r => break r,
        }
    };
    match first {
        Ok(Some(_)) => {
            let cam: Box<dyn Camera> = Box::new(cam);
            Ok((cam, id))
        }
        Ok(None) => {
            drop(cam);
            Err((Why::Missing, E_TIMEOUT, name.clone(), true))
        }
        Err(hr) => {
            drop(cam);
            Err((classify(hr), hr, name.clone(), true))
        }
    }
}

/// 列出摄像头：每项是（标识, 名字）。可以在任何线程调用，最多等 3 秒。
/// None = 出错或没等到；上一次还卡着时也是 None，不会越积越多。
/// 单独开线程：界面线程的 COM 是单线程套间，在那里初始化会失败。
pub fn list() -> Option<Vec<(String, String)>> {
    static BUSY: AtomicBool = AtomicBool::new(false);
    one_at_a_time(&BUSY, || list_with(media())).flatten()
}

/// 上一次还没做完就给 None。等不到也是 None，但要到它真的做完才能再来。
fn one_at_a_time<T: Send + 'static>(busy: &'static AtomicBool, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    struct Done(&'static AtomicBool);
    impl Drop for Done {
        fn drop(&mut self) {
            self.0.store(false, SeqCst);
        }
    }
    if busy.swap(true, SeqCst) {
        return None;
    }
    let done = Done(busy);
    on_own_thread(move || {
        let _done = done;
        f()
    })
}

fn on_own_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = channel();
    let made = std::thread::Builder::new().name("camera-list".into()).spawn(move || {
        let _ = tx.send(f());
    });
    made.ok().and_then(|_| rx.recv_timeout(LIST_WAIT).ok())
}

/// 打开摄像头：空或找不到就用第一个；返回实际标识。
/// `wanted` 变假时尽快放掉摄像头并返回。
pub fn open(device: &str, wanted: Wanted) -> Result<(Box<dyn Camera>, String), Why> {
    open_with(media(), device, wanted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::{OutRef, BOOL};
    use windows::Win32::Foundation::E_NOTIMPL;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use std::sync::{Arc, Mutex as M};

    fn sh(w: u32, h: u32, num: u32, den: u32) -> Shape {
        Shape { w, h, num, den, kind: 0 }
    }

    fn shk(w: u32, h: u32, num: u32, den: u32, kind: u8) -> Shape {
        Shape { w, h, num, den, kind }
    }

    /// 缺 DLL：load_from 给 None，list 路径给空表，open 路径给 Missing。
    #[test]
    fn missing_dll_is_missing_camera() {
        let mf = load_from(["no-such-1.dll", "no-such-2.dll", "no-such-3.dll"]);
        assert!(mf.is_none());
        assert_eq!(list_with(mf.as_ref()), Some(Vec::new()));
        assert_eq!(open_with(None, "any", &|| true).err(), Some(Why::Missing));
    }

    /// BGRX → RGB；行尾填充不读；负 stride 时行序翻转；src 太短给 None。
    #[test]
    fn stride_and_flip() {
        // 3×2、stride 16：每行 3 个像素共 12 字节，行尾 4 字节填充。内存顺序 B、G、R、X。
        let px: [[u8; 4]; 6] = [
            [10, 20, 30, 0],
            [40, 50, 60, 0],
            [70, 80, 90, 0],
            [1, 2, 3, 0],
            [4, 5, 6, 0],
            [7, 8, 9, 0],
        ];
        let mut src = Vec::new();
        for row in px.chunks(3) {
            for p in row {
                src.extend_from_slice(p);
            }
            src.extend_from_slice(&[0xFF; 4]);
        }
        let top: [u8; 9] = [30, 20, 10, 60, 50, 40, 90, 80, 70];
        let bottom: [u8; 9] = [3, 2, 1, 6, 5, 4, 9, 8, 7];
        let mut want = top.to_vec();
        want.extend_from_slice(&bottom);
        assert_eq!(to_rgb(&src, 3, 2, 16).as_deref(), Some(&want[..]));
        let mut flipped = bottom.to_vec();
        flipped.extend_from_slice(&top);
        assert_eq!(to_rgb(&src, 3, 2, -16).as_deref(), Some(&flipped[..]));
        // 末行不需要行尾填充：需要 16 + 12 = 28 字节
        assert!(to_rgb(&src[..28], 3, 2, 16).is_some());
        assert!(to_rgb(&src[..27], 3, 2, 16).is_none());
        // 0 宽高、stride 为 0、stride 比一行还短都不行
        assert!(to_rgb(&src, 0, 2, 16).is_none());
        assert!(to_rgb(&src, 3, 0, 16).is_none());
        assert!(to_rgb(&src, 3, 2, 0).is_none());
        assert!(to_rgb(&src, 3, 2, 8).is_none());
        assert!(to_rgb(&[], 0, 0, 0).is_none());
    }

    /// 奇数宽带行尾填充；1920×1080（共享方式实测出现过）也行，负 stride 翻转正确。
    #[test]
    fn to_rgb_odd_width_and_hd() {
        // 5×3、stride 24（5×4=20 加 4 字节行尾填充）
        let mut src = Vec::new();
        for y in 0..3u32 {
            for x in 0..5u32 {
                src.extend_from_slice(&[x as u8, y as u8, (x + y) as u8, 0xEE]);
            }
            src.extend_from_slice(&[0xEE; 4]);
        }
        let out = to_rgb(&src, 5, 3, 24).expect("5×3");
        assert_eq!(out.len(), 5 * 3 * 3);
        for y in 0..3usize {
            for x in 0..5usize {
                let i = (y * 5 + x) * 3;
                assert_eq!(&out[i..i + 3], &[(x + y) as u8, y as u8, x as u8], "{x},{y}");
            }
        }
        // 1920×1080，stride 7680；内存里 B = x % 256、G = y % 256、R = 0xA5
        let (w, h) = (1920usize, 1080usize);
        let mut hd = vec![0u8; w * h * 4];
        for (i, p) in hd.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % w, i / w);
            p[0] = (x % 256) as u8;
            p[1] = (y % 256) as u8;
            p[2] = 0xA5;
            p[3] = 0;
        }
        let rgb = to_rgb(&hd, w, h, (w * 4) as i32).expect("1920×1080");
        assert_eq!(rgb.len(), w * h * 3);
        assert_eq!(&rgb[0..3], &[0xA5, 0, 0], "左上角");
        let row0_end = (w - 1) * 3;
        assert_eq!(&rgb[row0_end..row0_end + 3], &[0xA5, 0, 127], "第 0 行最后一个像素");
        let tail = (w * h - 1) * 3;
        assert_eq!(&rgb[tail..tail + 3], &[0xA5, 55, 127], "右下角");
        // 负 stride：最下面一行先出
        let flipped = to_rgb(&hd, w, h, -((w * 4) as i32)).expect("1920×1080 翻转");
        assert_eq!(&flipped[0..3], &[0xA5, 55, 0], "左下角");
        assert_eq!(&flipped[tail..tail + 3], &[0xA5, 0, 127], "右上角");
    }

    /// w*h*stride 会溢出的输入不能 panic，也不能分配。
    #[test]
    fn to_rgb_overflow_is_none() {
        assert!(to_rgb(&[0u8; 16], usize::MAX / 2, 4, 16).is_none());
        assert!(to_rgb(&[0u8; 16], 1 << 32, 1 << 32, 16).is_none());
        assert!(to_rgb(&[0u8; 16], usize::MAX, 2, i32::MAX).is_none());
        assert!(to_rgb(&[0u8; 16], 4, usize::MAX, 16).is_none());
        assert!(to_rgb(&[0u8; 16], 2, 2, i32::MIN).is_none());
        assert!(to_rgb(&[0u8; 16], 1 << 31, 1, i32::MAX).is_none());
        assert!(to_rgb(&[0u8; 16], 1 << 40, 1, i32::MAX).is_none());
    }

    /// 帧率取整到 0.1：30.00003 帧的 MJPG 不能排在 30 帧的 NV12 前面。
    #[test]
    fn fps_rounds_before_comparing() {
        let v = [shk(640, 480, 30_000_030, 1_000_000, 1), shk(640, 480, 30, 1, 0)];
        assert_eq!(order(&v), vec![1, 0]);
        // 都是 NV12 时取整后相同，保持原顺序
        let v = [sh(640, 480, 30_000_030, 1_000_000), sh(640, 480, 30, 1)];
        assert_eq!(order(&v), vec![0, 1]);
    }

    /// 档、尺寸、帧率、类型的优先顺序。
    #[test]
    fn format_order_rules() {
        // 低于 10 帧靠后
        let v = [sh(640, 480, 5, 1), sh(1280, 720, 30, 1)];
        assert_eq!(order(&v), vec![1, 0]);
        // 超过 30.5 帧排除；30.5 本身可以
        let v = [sh(640, 480, 60, 1), sh(1280, 720, 30, 1)];
        assert_eq!(order(&v), vec![1]);
        let v = [sh(640, 480, 61, 2), sh(1280, 720, 30, 1)];
        assert_eq!(order(&v), vec![0, 1]);
        // 同档先看离 640×480 的距离，再看帧率高的
        let v = [sh(1920, 1080, 30, 1), sh(640, 480, 30, 1), sh(800, 600, 30, 1)];
        assert_eq!(order(&v), vec![1, 2, 0]);
        let v = [sh(640, 480, 30, 1), sh(640, 480, 25, 1)];
        assert_eq!(order(&v), vec![0, 1]);
        // 同分时未压缩在 MJPG 和其他前面
        let v = [shk(640, 480, 30, 1, 2), shk(640, 480, 30, 1, 1), shk(640, 480, 30, 1, 0)];
        assert_eq!(order(&v), vec![2, 1, 0]);
        // 没报帧率的排最后；宽高为 0 的去掉
        let v = [sh(640, 480, 30, 0), sh(1920, 1080, 30, 1), sh(0, 0, 30, 1)];
        assert_eq!(order(&v), vec![1, 0]);
        assert_eq!(order(&[]), Vec::<usize>::new());
    }

    /// 按一组 HRESULT 认原因，不绑定在哪一步出错。
    #[test]
    fn hresult_classification() {
        assert_eq!(classify(E_ACCESSDENIED), Why::Denied);
        assert_eq!(classify(MF_E_HW_MFT_FAILED_START_STREAMING), Why::Busy);
        assert_eq!(classify(MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED), Why::Busy);
        assert_eq!(classify(HRESULT(0x8007_00AAu32 as i32)), Why::Busy);
        assert_eq!(classify(HRESULT(0x8007_0020u32 as i32)), Why::Busy);
        assert_eq!(classify(HRESULT(0x8007_0964u32 as i32)), Why::Busy);
        // 拔掉、超时、没实现和其他都算 Missing
        assert_eq!(classify(MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED), Why::Missing);
        assert_eq!(classify(E_FAIL), Why::Missing);
        assert_eq!(classify(E_NOTIMPL), Why::Missing);
        assert_eq!(classify(E_NO_CAMERA), Why::Missing);
        assert_eq!(classify(E_BAD_SIZE), Why::Missing);
        assert_eq!(classify(E_TIMEOUT), Why::Missing);
    }

    /// 缺 stride 时按自下而上（负数）算；类型里的和算出来的优先。
    #[test]
    fn missing_stride_is_bottom_up() {
        assert_eq!(stride_for(None, None, 640), -2560);
        assert_eq!(stride_for(None, None, 1920), -7680);
        assert_eq!(stride_for(Some(2560), None, 640), 2560);
        assert_eq!(stride_for(Some(-2560), Some(2560), 640), -2560);
        assert_eq!(stride_for(None, Some(-2560), 640), -2560);
        assert!(stride_for(None, None, u32::MAX) < 0, "宽度离谱也不能溢出成 0 或正数");
    }

    /// 共享方式要求 Windows 11 build 26100。
    #[test]
    fn share_needs_windows_11_26100() {
        assert!(!share_ok(0));
        assert!(!share_ok(22631));
        assert!(!share_ok(26099));
        assert!(share_ok(26100));
        assert!(share_ok(26300));
    }

    /// 选中的标识找不到（或为空）就用第一个。
    #[test]
    fn unknown_device_picks_first() {
        let ids = vec!["\\\\?\\usb#vid_1".to_string(), "\\\\?\\usb#vid_2".to_string()];
        assert_eq!(pick(&ids, ""), 0);
        assert_eq!(pick(&ids, "\\\\?\\usb#vid_2"), 1);
        assert_eq!(pick(&ids, "\\\\?\\usb#vid_1"), 0);
        assert_eq!(pick(&ids, "gone"), 0);
    }

    /// 写死的真实数值（起文档作用）。
    #[test]
    fn fixed_numbers_are_pinned() {
        assert_eq!(NEXT_WAIT, Duration::from_secs(1));
        assert_eq!(FIRST_WAIT, Duration::from_secs(5));
        assert_eq!(FLUSH_WAIT, Duration::from_secs(1));
        assert_eq!(BAD_RUN, 30);
        assert_eq!(SHARE_BUILD, 26100);
    }

    /// 假设备按顺序记下发生的事。
    type Log = Arc<M<Vec<&'static str>>>;

    /// 测试里只在一个线程用。
    struct Shared(IMFSourceReaderCallback);
    // 前提：Callback 里只有 Sender，本来就能跨线程
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    #[implement(IMFSourceReader)]
    struct Reader {
        log: Log,
        cb: Shared,
        /// 每次 ReadSample 立即回这个；None = 不回
        reply: Option<(HRESULT, u32)>,
        flushes: bool,
    }
    impl Drop for Reader {
        fn drop(&mut self) {
            self.log.lock().unwrap().push("放 reader");
        }
    }
    impl IMFSourceReader_Impl for Reader_Impl {
        fn GetStreamSelection(&self, _: u32) -> windows::core::Result<BOOL> { Err(E_NOTIMPL.into()) }
        fn SetStreamSelection(&self, _: u32, _: BOOL) -> windows::core::Result<()> { Err(E_NOTIMPL.into()) }
        fn GetNativeMediaType(&self, _: u32, _: u32) -> windows::core::Result<IMFMediaType> { Err(E_NOTIMPL.into()) }
        fn GetCurrentMediaType(&self, _: u32) -> windows::core::Result<IMFMediaType> { Err(E_NOTIMPL.into()) }
        fn SetCurrentMediaType(&self, _: u32, _: *const u32, _: Ref<IMFMediaType>) -> windows::core::Result<()> { Err(E_NOTIMPL.into()) }
        fn SetCurrentPosition(&self, _: *const GUID, _: *const PROPVARIANT) -> windows::core::Result<()> { Err(E_NOTIMPL.into()) }
        fn ReadSample(&self, _: u32, _: u32, _: *mut u32, _: *mut u32, _: *mut i64, _: OutRef<IMFSample>) -> windows::core::Result<()> {
            self.log.lock().unwrap().push("读");
            if let Some((hr, flags)) = self.reply {
                // 前提：cb 是测试自己建的回调对象
                unsafe { self.cb.0.OnReadSample(hr, 0, flags, 0, None)? };
            }
            Ok(())
        }
        fn Flush(&self, _: u32) -> windows::core::Result<()> {
            self.log.lock().unwrap().push("Flush");
            if self.flushes {
                // 前提：同上
                unsafe { self.cb.0.OnFlush(0)? };
            }
            Ok(())
        }
        fn GetServiceForStream(&self, _: u32, _: *const GUID, _: *const GUID, _: *mut *mut c_void) -> windows::core::Result<()> { Err(E_NOTIMPL.into()) }
        fn GetPresentationAttribute(&self, _: u32, _: *const GUID) -> windows::core::Result<PROPVARIANT> { Err(E_NOTIMPL.into()) }
    }

    #[implement(IMFMediaSource)]
    struct Source(Log);
    impl IMFMediaEventGenerator_Impl for Source_Impl {
        fn GetEvent(&self, _: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> windows::core::Result<IMFMediaEvent> { Err(E_NOTIMPL.into()) }
        fn BeginGetEvent(&self, _: Ref<IMFAsyncCallback>, _: Ref<windows::core::IUnknown>) -> windows::core::Result<()> { Err(E_NOTIMPL.into()) }
        fn EndGetEvent(&self, _: Ref<IMFAsyncResult>) -> windows::core::Result<IMFMediaEvent> { Err(E_NOTIMPL.into()) }
        fn QueueEvent(&self, _: u32, _: *const GUID, _: HRESULT, _: *const PROPVARIANT) -> windows::core::Result<()> { Err(E_NOTIMPL.into()) }
    }
    impl IMFMediaSource_Impl for Source_Impl {
        fn GetCharacteristics(&self) -> windows::core::Result<u32> { Err(E_NOTIMPL.into()) }
        fn CreatePresentationDescriptor(&self) -> windows::core::Result<IMFPresentationDescriptor> { Err(E_NOTIMPL.into()) }
        fn Start(&self, _: Ref<IMFPresentationDescriptor>, _: *const GUID, _: *const PROPVARIANT) -> windows::core::Result<()> { Err(E_NOTIMPL.into()) }
        fn Stop(&self) -> windows::core::Result<()> { Err(E_NOTIMPL.into()) }
        fn Pause(&self) -> windows::core::Result<()> { Err(E_NOTIMPL.into()) }
        fn Shutdown(&self) -> windows::core::Result<()> {
            self.0.lock().unwrap().push("关媒体源");
            Ok(())
        }
    }

    thread_local! {
        static DOWN: std::cell::RefCell<Option<Log>> = const { std::cell::RefCell::new(None) };
    }

    /// 不碰系统组件的假函数表；只有 shutdown 会被调用。
    fn fake_mf() -> &'static Mf {
        unsafe extern "system" fn two(_: u32, _: u32) -> HRESULT { E_NOTIMPL }
        unsafe extern "system" fn down() -> HRESULT {
            DOWN.with(|d| d.borrow().as_ref().unwrap().lock().unwrap().push("MFShutdown"));
            HRESULT(0)
        }
        unsafe extern "system" fn attrs(_: *mut *mut c_void, _: u32) -> HRESULT { E_NOTIMPL }
        unsafe extern "system" fn one(_: *mut *mut c_void) -> HRESULT { E_NOTIMPL }
        unsafe extern "system" fn enums(_: *mut c_void, _: *mut *mut *mut c_void, _: *mut u32) -> HRESULT { E_NOTIMPL }
        unsafe extern "system" fn reader(_: *mut c_void, _: *mut c_void, _: *mut *mut c_void) -> HRESULT { E_NOTIMPL }
        Box::leak(Box::new(Mf {
            startup: two,
            shutdown: down,
            create_attributes: attrs,
            create_media_type: one,
            enum_sources: enums,
            create_reader: reader,
            stride_for_header: None,
            _dlls: [0; 3],
        }))
    }

    fn fake_cam(reply: Option<(HRESULT, u32)>, flushes: bool) -> (Cam, Log) {
        let log = Log::default();
        DOWN.with(|d| *d.borrow_mut() = Some(log.clone()));
        let (tx, rx) = channel();
        let cb: IMFSourceReaderCallback = Callback { tx }.into();
        let cam = Cam {
            init: Init { mf: fake_mf(), com: false, mf_on: true },
            reader: Some(Reader { log: log.clone(), cb: Shared(cb.clone()), reply, flushes }.into()),
            source: Some(Source(log.clone()).into()),
            callback: Some(cb),
            rx: Some(rx),
            lay: Layout { w: 1, h: 1, stride: 4 },
            pending: false,
            bad_run: 0,
            given: None,
            name: String::new(),
        };
        (cam, log)
    }

    #[test]
    fn closing_goes_in_order() {
        let (mut cam, log) = fake_cam(None, true);
        // 没有画面：等满就回来；再等一次也只有一个读取在外面
        assert!(cam.pull(Duration::from_millis(20)).unwrap().is_none());
        assert!(cam.pull(Duration::from_millis(20)).unwrap().is_none());
        drop(cam);
        assert_eq!(*log.lock().unwrap(), ["读", "Flush", "放 reader", "关媒体源", "MFShutdown"]);
    }

    #[test]
    fn frames_are_not_asked_for_too_often() {
        let (mut cam, log) = fake_cam(None, true);
        cam.given = Some(Instant::now());
        assert!(cam.pull(Duration::from_millis(1)).unwrap().is_none());
        // 电脑忙时上面那一次可能睡过头，那就不能断定还没到时候
        if cam.given.unwrap().elapsed() < GAP {
            assert!(log.lock().unwrap().is_empty(), "刚给过，还不该再要");
        }
        assert!(cam.pull(GAP * 2).unwrap().is_none());
        assert_eq!(*log.lock().unwrap(), ["读"]);
    }

    #[test]
    fn a_camera_that_will_not_flush_is_still_released() {
        let (mut cam, log) = fake_cam(None, false);
        assert!(cam.pull(Duration::from_millis(5)).unwrap().is_none());
        let t = Instant::now();
        drop(cam);
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        // 指示灯要灭；但不再 MFShutdown
        assert_eq!(*log.lock().unwrap(), ["读", "Flush", "放 reader", "关媒体源"]);
    }

    #[test]
    fn errors_come_out_of_the_callback() {
        for (reply, want) in [
            ((HRESULT(0xC00D_3704u32 as i32), 0), Why::Busy),
            ((HRESULT(0xC00D_3704u32 as i32), FLAG_ERROR), Why::Busy),
            ((E_ACCESSDENIED, 0), Why::Denied),
            ((HRESULT(0), FLAG_ERROR), Why::Missing),
            ((HRESULT(0), FLAG_EOS), Why::Missing),
            // 格式变了却读不到新格式：不能照旧尺寸硬转
            ((HRESULT(0), FLAG_CURRENT), Why::Missing),
            ((HRESULT(0), FLAG_NATIVE), Why::Missing),
        ] {
            let (mut cam, _log) = fake_cam(Some(reply), true);
            assert_eq!(cam.next().err(), Some(want), "{reply:?}");
        }
    }

    #[test]
    fn exclusive_only_when_sharing_is_not_supported() {
        let hr = |n: u32| HRESULT(n as i32);
        assert!(worth_exclusive(Why::Missing, hr(0xC00D_36E6), false));
        assert!(!worth_exclusive(Why::Missing, E_FAIL, true));
        assert!(!worth_exclusive(Why::Denied, E_ACCESSDENIED, false));
        assert!(!worth_exclusive(Why::Busy, hr(0xC00D_3704), false));
        for h in [E_TIMEOUT, E_NO_CAMERA, E_CALLED_OFF] {
            assert!(!worth_exclusive(Why::Missing, h, false));
        }
    }

    #[test]
    fn zero_stride_falls_back() {
        assert_eq!(stride_for(Some(0), Some(-2560), 640), -2560);
        assert_eq!(stride_for(Some(0), Some(0), 640), -2560);
        assert_eq!(stride_for(None, Some(0), 2), -8);
    }

    #[test]
    fn listing_works_from_any_thread_and_gives_up() {
        let me = std::thread::current().id();
        assert_eq!(on_own_thread(move || std::thread::current().id() != me), Some(true));
        assert_eq!(on_own_thread(|| -> bool { panic!("故意出错") }), None);
        // 卡住时：等 3 秒放弃；它没做完之前不再开新的，做完了又能用
        static BUSY: AtomicBool = AtomicBool::new(false);
        let (tx, rx) = channel::<()>();
        let t = Instant::now();
        assert_eq!(one_at_a_time(&BUSY, move || rx.recv().is_ok()), None);
        assert!(t.elapsed() >= LIST_WAIT);
        let t = Instant::now();
        assert_eq!(one_at_a_time(&BUSY, || true), None);
        assert!(t.elapsed() < LIST_WAIT / 2, "上一次还卡着，不该再等");
        tx.send(()).unwrap();
        let t = Instant::now();
        while one_at_a_time(&BUSY, || true).is_none() {
            assert!(t.elapsed() < LIST_WAIT * 3);
            std::thread::sleep(Duration::from_millis(5));
        }
        // 出错也要能再来
        assert!(one_at_a_time(&BUSY, || -> bool { panic!("故意出错") }).is_none());
        let t = Instant::now();
        while one_at_a_time(&BUSY, || true).is_none() {
            assert!(t.elapsed() < LIST_WAIT * 3);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_same_error_is_noted_once() {
        let (mut last, t) = (None, Instant::now());
        let mut n = |hr, name, s| worth_noting(&mut last, hr, name, t + Duration::from_secs(s));
        assert!(n(E_FAIL, "a", 0));
        assert!(!n(E_FAIL, "a", 5));
        assert!(!n(E_FAIL, "a", 599));
        assert!(n(E_FAIL, "a", 601));
        assert!(n(E_TIMEOUT, "a", 602));
        assert!(n(E_TIMEOUT, "b", 603));
    }
}
