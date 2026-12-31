//! 内容与 Windows 数据对象之间的转换。剪贴板和拖放共用。

use crate::lang::tr;
use crate::tf;
use crate::clip::{cf, through, Content, Door, Format, Item, Raw, CHUNK, MAX_BLOBS};

use std::ffi::c_void;
use std::io;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use windows::core::{implement, Interface, Ref, Result, BOOL, HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Globalization::{MultiByteToWideChar, WideCharToMultiByte, CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::Marshal::CoMarshalInterThreadInterfaceInStream;
use windows::Win32::System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::{GetClipboardFormatNameW, RegisterClipboardFormatW};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::ReleaseStgMedium;
use windows::Win32::UI::Shell::*;

const CF_TEXT: u16 = 1;
const CF_BITMAP: u16 = 2;
pub const CF_HDROP: u16 = 15;
/// 压缩包、邮件附件里的“虚拟文件”没有路径，要先取出来。超过这个大小就不取
const MAX_VIRTUAL: u64 = 50 << 20;

pub fn register(name: &str) -> u16 {
    let w = super::wide(name);
    unsafe { RegisterClipboardFormatW(PCWSTR(w.as_ptr())) as u16 }
}

pub fn format_id(f: &Format) -> u16 {
    match f {
        Format::Std(n) => *n,
        Format::Named(s) => register(s),
    }
}

fn format_of(id: u16) -> Option<Format> {
    if id < 0xC000 {
        return Some(Format::Std(id));
    }
    let mut b = [0u16; 256];
    let n = unsafe { GetClipboardFormatNameW(id as u32, &mut b) };
    (n > 0).then(|| Format::Named(String::from_utf16_lossy(&b[..n as usize])))
}

pub fn etc(id: u16, tymed: u32, lindex: i32) -> FORMATETC {
    FORMATETC { cfFormat: id, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0 as _, lindex, tymed }
}

const HGLOBAL_T: u32 = TYMED_HGLOBAL.0 as u32;
const STREAM_T: u32 = TYMED_ISTREAM.0 as u32;
const ENHMF_T: u32 = TYMED_ENHMF.0 as u32;
const GDI_T: u32 = TYMED_GDI.0 as u32;

pub fn global(b: &[u8]) -> Result<HGLOBAL> {
    unsafe {
        // 长度为 0 的内存块会被系统当成已丢弃
        let h = GlobalAlloc(GMEM_MOVEABLE, b.len().max(1))?;
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            return Err(E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping(b.as_ptr(), p, b.len());
        let _ = GlobalUnlock(h);
        Ok(h)
    }
}

/// 一种格式对应的句柄，可直接交给 SetClipboardData。
pub fn handle(f: &Format, b: &[u8]) -> Result<HANDLE> {
    if *f == Format::Std(cf::ENHMETAFILE) {
        let h = unsafe { SetEnhMetaFileBits(b) };
        return if h.is_invalid() { Err(E_FAIL.into()) } else { Ok(HANDLE(h.0)) };
    }
    Ok(HANDLE(global(b)?.0))
}

/// 文件路径列表，资源管理器等软件用它粘贴。
pub fn hdrop(files: &[PathBuf]) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    let mut b = Vec::new();
    // DROPFILES：偏移 20，坐标 0，fWide = 1
    for v in [20u32, 0, 0, 0, 1] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    for f in files {
        b.extend(f.as_os_str().encode_wide().chain(Some(0)).flat_map(|c| c.to_le_bytes()));
    }
    b.extend_from_slice(&[0, 0]);
    b
}

// ---------- 读取 ----------

struct Medium(STGMEDIUM);
impl Drop for Medium {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}

fn read_stream(s: &IStream, max: u64) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let mut n = 0u32;
        unsafe { s.Read(buf.as_mut_ptr() as *mut c_void, buf.len() as u32, Some(&mut n)) }.ok().ok()?;
        if n == 0 {
            return Some(out);
        }
        out.extend_from_slice(&buf[..n as usize]);
        if out.len() as u64 > max {
            return None;
        }
    }
}

fn get(o: &IDataObject, id: u16, tymed: u32, lindex: i32, max: u64) -> Option<Vec<u8>> {
    unsafe {
        let m = Medium(o.GetData(&etc(id, tymed, lindex)).ok()?);
        match m.0.tymed {
            HGLOBAL_T => {
                let h = m.0.u.hGlobal;
                let n = GlobalSize(h);
                if n == 0 || n as u64 > max {
                    return None;
                }
                let p = GlobalLock(h) as *const u8;
                if p.is_null() {
                    return None;
                }
                let v = std::slice::from_raw_parts(p, n).to_vec();
                let _ = GlobalUnlock(h);
                Some(v)
            }
            STREAM_T => {
                let s = (*m.0.u.pstm).as_ref()?;
                // 有的软件交出流时指针停在末尾
                let _ = s.Seek(0, STREAM_SEEK_SET, None);
                read_stream(s, max)
            }
            ENHMF_T => {
                let h: HENHMETAFILE = m.0.u.hEnhMetaFile;
                let n = GetEnhMetaFileBits(h, None);
                if n == 0 || n as u64 > max {
                    return None;
                }
                let mut v = vec![0; n as usize];
                GetEnhMetaFileBits(h, Some(&mut v));
                Some(v)
            }
            GDI_T => dib(m.0.u.hBitmap, max),
            _ => None,
        }
    }
}

/// 位图句柄 → 可以传输的 32 位 DIB。
fn dib(h: HBITMAP, max: u64) -> Option<Vec<u8>> {
    unsafe {
        let mut b = BITMAP::default();
        if GetObjectW(h.into(), size_of::<BITMAP>() as i32, Some(&mut b as *mut _ as _)) == 0 || b.bmWidth <= 0 || b.bmHeight <= 0 {
            return None;
        }
        let size = (b.bmWidth as u64).checked_mul(b.bmHeight as u64)?.checked_mul(4)?;
        if size > max {
            return None;
        }
        let head = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: b.bmWidth,
            biHeight: b.bmHeight,
            biPlanes: 1,
            biBitCount: 32,
            biSizeImage: size as u32,
            ..Default::default()
        };
        let mut info = BITMAPINFO { bmiHeader: head, ..Default::default() };
        let mut v = vec![0u8; size as usize];
        let dc = GetDC(None);
        let n = GetDIBits(dc, h, 0, b.bmHeight as u32, Some(v.as_mut_ptr() as _), &mut info, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        if n != b.bmHeight {
            return None;
        }
        let mut out = std::slice::from_raw_parts(&head as *const _ as *const u8, size_of::<BITMAPINFOHEADER>()).to_vec();
        out.extend_from_slice(&v);
        Some(out)
    }
}

/// UTF-16 字节 → 编码单元，到结尾的 0 为止。
fn units(b: &[u8]) -> Vec<u16> {
    b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|c| *c != 0).collect()
}

/// 老软件只给系统代码页的文字，转成 Unicode。
fn widen(b: &[u8]) -> Vec<u8> {
    let b = &b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())];
    if b.is_empty() {
        return Vec::new();
    }
    let f = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
    let mut w = vec![0u16; unsafe { MultiByteToWideChar(CP_ACP, f, b, None) } as usize];
    unsafe { MultiByteToWideChar(CP_ACP, f, b, Some(&mut w)) };
    w.into_iter().chain(Some(0)).flat_map(|c| c.to_le_bytes()).collect()
}

fn formats(o: &IDataObject) -> Vec<FORMATETC> {
    let mut v: Vec<FORMATETC> = Vec::new();
    unsafe {
        let Ok(e) = o.EnumFormatEtc(DATADIR_GET.0 as u32) else { return v };
        while v.len() < 256 {
            let mut f = [FORMATETC::default()];
            let mut n = 0;
            let r = e.Next(&mut f, Some(&mut n));
            if r != S_OK || n == 0 {
                break;
            }
            if !f[0].ptd.is_null() {
                CoTaskMemFree(Some(f[0].ptd as _));
                f[0].ptd = std::ptr::null_mut();
            }
            if !v.iter().any(|x| x.cfFormat == f[0].cfFormat) {
                v.push(f[0]);
            }
        }
    }
    v
}

/// 复制方要求保密（密码管理器、浏览器无痕窗口等），不能传到别的电脑。
fn is_private(o: &IDataObject, fs: &[FORMATETC]) -> bool {
    let has = |n: &str| {
        let id = register(n);
        fs.iter().any(|f| f.cfFormat == id)
    };
    let zero = |n: &str| has(n) && get(o, register(n), HGLOBAL_T, -1, 64).is_none_or(|b| b.iter().take(4).all(|b| *b == 0));
    has("ExcludeClipboardContentFromMonitorProcessing")
        || has("Clipboard Viewer Ignore")
        || zero("CanIncludeInClipboardHistory")
        || zero("CanUploadToCloudClipboard")
}

/// 读出数据对象里能传到别的电脑的全部内容。`tmp` 用来放虚拟文件，用 `door` 的身份写。
/// Ok(None) = 要求保密。
pub fn read(o: &IDataObject, tmp: &Path, door: &Option<Door>) -> io::Result<Option<Raw>> {
    let fs = formats(o);
    if is_private(o, &fs) {
        return Ok(None);
    }
    let mut raw = Raw::default();
    let mut trouble = None;
    if let Some(b) = fs.iter().find(|f| f.cfFormat == CF_HDROP).and_then(|_| get(o, CF_HDROP, HGLOBAL_T, -1, 16 << 20)) {
        raw.files = parse_hdrop(&b);
    } else if fs.iter().any(|f| f.cfFormat == register("FileGroupDescriptorW")) {
        // 取不出文件时，文字和图片照样能用
        match virtual_files(o, tmp, door) {
            Ok(v) => raw.files = v,
            Err(e) => trouble = Some(e),
        }
    }
    let (mut left, mut dib, mut skipped) = (MAX_BLOBS, false, false);
    for f in &fs {
        let Some(name) = format_of(f.cfFormat).filter(|n| n.portable()) else { continue };
        // 两种位图系统会互相转换，只传排在前面的原始那种
        if matches!(name, Format::Std(cf::DIB | cf::DIBV5)) && std::mem::replace(&mut dib, true) {
            continue;
        }
        let want = if name == Format::Std(cf::ENHMETAFILE) { ENHMF_T } else { f.tymed & (HGLOBAL_T | STREAM_T) };
        if want == 0 {
            continue;
        }
        match get(o, f.cfFormat, want, -1, left) {
            Some(mut b) => {
                if name == Format::Std(cf::UNICODETEXT) {
                    // 内存块常比文字长，后面是无意义的数据
                    let n = b.as_chunks::<2>().0.iter().position(|c| *c == [0, 0]).map_or(b.len() & !1, |n| n * 2);
                    b.truncate(n);
                    b.extend_from_slice(&[0, 0]);
                }
                left = left.saturating_sub(b.len() as u64);
                raw.blobs.push((name, b));
            }
            None => skipped = true,
        }
    }
    // 系统会自动转换的老格式，只在没有对应的新格式时才用
    let offers = |id: u16| fs.iter().any(|f| f.cfFormat == id);
    if !dib && offers(CF_BITMAP) {
        match get(o, CF_BITMAP, GDI_T, -1, left) {
            Some(b) => raw.blobs.push((Format::Std(cf::DIB), b)),
            None => skipped = true,
        }
    }
    if !offers(cf::UNICODETEXT) && offers(CF_TEXT) {
        let b = get(o, CF_TEXT, HGLOBAL_T, -1, 16 << 20).map(|b| widen(&b)).unwrap_or_default();
        if !b.is_empty() {
            raw.blobs.push((Format::Std(cf::UNICODETEXT), b));
        }
    }
    if let (true, Some(e)) = (raw.blobs.is_empty() && raw.files.is_empty(), trouble) {
        return Err(e);
    }
    if raw.blobs.is_empty() && raw.files.is_empty() && skipped {
        return Err(io::Error::other(tr("内容太大，或软件没有交出内容")));
    }
    Ok(Some(raw))
}

fn parse_hdrop(b: &[u8]) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    if b.len() < 20 {
        return Vec::new();
    }
    let at = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
    let wide = b[16..20] != [0; 4];
    let Some(b) = b.get(at..) else { return Vec::new() };
    if !wide {
        return b.split(|c| *c == 0).take_while(|s| !s.is_empty()).map(|s| std::ffi::OsString::from_wide(&units(&widen(s))).into()).collect();
    }
    let w: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    w.split(|c| *c == 0).take_while(|s| !s.is_empty()).map(|s| std::ffi::OsString::from_wide(s).into()).collect()
}

const DESC: usize = size_of::<FILEDESCRIPTORW>();

/// 把虚拟文件取到 `tmp` 下，返回最外层路径。
fn virtual_files(o: &IDataObject, tmp: &Path, door: &Option<Door>) -> io::Result<Vec<PathBuf>> {
    let e = |m: &str| io::Error::other(m.to_string());
    let b = get(o, register("FileGroupDescriptorW"), HGLOBAL_T, -1, 16 << 20).ok_or_else(|| e(tr("读不到文件清单")))?;
    let n = b.get(..4).map_or(0, |c| u32::from_le_bytes(c.try_into().unwrap())) as usize;
    if n == 0 || b.len() < 4 + n.saturating_mul(DESC) {
        return Err(e(tr("文件清单无效")));
    }
    let root = tmp.join(crate::clip::new_dir_name());
    let contents = register("FileContents");
    let (mut top, mut left) = (Vec::new(), MAX_VIRTUAL);
    for i in 0..n {
        let d: FILEDESCRIPTORW = unsafe { std::ptr::read_unaligned(b[4 + i * DESC..].as_ptr() as *const _) };
        let name = d.cFileName;
        let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        let name = String::from_utf16_lossy(&name[..len]).replace('/', "\\");
        if !crate::clip::safe_path(&name) {
            return Err(e(&tf!("文件名特殊：{name}", name)));
        }
        let to = root.join(&name);
        // 有的软件只列出“文件夹\文件”，不单独列文件夹
        let first = root.join(name.split('\\').next().unwrap_or(&name));
        if !top.contains(&first) {
            top.push(first);
        }
        if d.dwFlags & FD_ATTRIBUTES.0 as u32 != 0 && d.dwFileAttributes & 0x10 != 0 {
            through(door, || std::fs::create_dir_all(&to))?;
            continue;
        }
        let size = (d.nFileSizeHigh as u64) << 32 | d.nFileSizeLow as u64;
        let sized = d.dwFlags & FD_FILESIZE.0 as u32 != 0;
        if sized && size > left {
            return Err(e(tr("压缩包或附件里的文件超过 50 MB，请先另存到文件夹再复制")));
        }
        let data = match get(o, contents, STREAM_T | HGLOBAL_T, i as i32, left + 4096) {
            Some(b) => b,
            None if sized && size == 0 => Vec::new(),
            None => return Err(e(&tf!("软件没有交出 {name} 的内容", name))),
        };
        left = left.saturating_sub(data.len() as u64);
        // 内存块会比文件略长，按清单里的大小截断
        let known = sized && size < data.len() as u64;
        let data = if known { &data[..size as usize] } else { &data };
        // 只在写文件时换身份：向来源软件要内容必须用原来的
        through(door, || {
            std::fs::create_dir_all(to.parent().unwrap_or(&root))?;
            std::fs::write(&to, data)
        })?;
    }
    Ok(top)
}

// ---------- 提供 ----------

/// DIB 里像素数据的起点。内容来自网络，长度全部核对，不合法返回 None。
pub fn dib_bits(b: &[u8]) -> Option<usize> {
    let u32_at = |i: usize| Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let head = u32_at(0)? as usize;
    // 只认正规的文件头。其他长度曾让系统图形库崩溃
    if !matches!(head, 40 | 52 | 56 | 108 | 124) || b.len() < head {
        return None;
    }
    let (w, h) = (u32_at(4)? as i32, u32_at(8)? as i32);
    let (planes, bpp) = (u32_at(12)? & 0xFFFF, u32_at(12)? >> 16);
    let (comp, used) = (u32_at(16)?, u32_at(32)?);
    if w <= 0 || h == 0 || !matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32) || planes != 1 || !(comp == 0 || comp == 3 && bpp >= 16 && bpp != 24) {
        return None;
    }
    let colors = match (used, bpp) {
        (0, 1..=8) => 1 << bpp,
        (n, 1..=8) if n > 1 << bpp => return None,
        (n, _) if n > 256 => return None,
        (n, _) => n,
    };
    let masks = if comp == 3 && head == 40 { 12 } else { 0 };
    let at = head + masks + colors as usize * 4;
    let row = (w as u64 * bpp as u64).div_ceil(32) * 4;
    let need = row.checked_mul(h.unsigned_abs() as u64)?.checked_add(at as u64)?;
    (b.len() as u64 >= need).then_some(at)
}

fn bitmap(b: &[u8]) -> Result<HBITMAP> {
    let at = dib_bits(b).ok_or(DV_E_FORMATETC)?;
    // Vec 按 1 字节对齐，GDI 只要求可读
    unsafe {
        let dc = GetDC(None);
        let h = CreateDIBitmap(dc, Some(b.as_ptr() as _), CBM_INIT as u32, Some(b[at..].as_ptr() as _), Some(b.as_ptr() as _), DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        if h.is_invalid() { Err(E_FAIL.into()) } else { Ok(h) }
    }
}

/// Unicode 文字 → 老软件用的系统代码页文字。
fn narrow(b: &[u8]) -> Vec<u8> {
    let w = units(b);
    let mut out = vec![0u8; w.len() * 4 + 1];
    let n = if w.is_empty() { 0 } else { unsafe { WideCharToMultiByte(CP_ACP, 0, &w, Some(&mut out), None, None) } };
    out.truncate(n as usize);
    out.push(0);
    out
}

fn descriptor(c: &Content) -> Vec<u8> {
    let mut b = (c.meta.files.len() as u32).to_le_bytes().to_vec();
    for f in &c.meta.files {
        let mut d = FILEDESCRIPTORW {
            dwFlags: (FD_ATTRIBUTES.0 | FD_WRITESTIME.0 | FD_FILESIZE.0 | FD_PROGRESSUI.0 | FD_UNICODE.0) as u32,
            dwFileAttributes: if f.dir { 0x10 } else { 0x80 },
            ftLastWriteTime: FILETIME { dwLowDateTime: f.mtime as u32, dwHighDateTime: (f.mtime >> 32) as u32 },
            nFileSizeHigh: (f.size >> 32) as u32,
            nFileSizeLow: f.size as u32,
            ..Default::default()
        };
        let mut name = [0u16; 260];
        for (a, c) in name.iter_mut().zip(f.path.encode_utf16().take(259)) {
            *a = c;
        }
        d.cFileName = name;
        b.extend_from_slice(unsafe { std::slice::from_raw_parts(&d as *const _ as *const u8, DESC) });
    }
    b
}

/// 粘贴或放下时才取内容的数据对象。
#[implement(IDataObject, IDataObjectAsyncCapability, Agile = false)]
struct Object {
    c: Arc<Content>,
    /// (格式编号, 内容序号)
    blobs: Vec<(u16, usize)>,
    /// 有真实路径时直接给路径，不给虚拟文件
    paths: Option<Vec<PathBuf>>,
    desc: u16,
    contents: u16,
    effect: u16,
    busy: Arc<AtomicUsize>,
    asynch: AtomicBool,
    running: AtomicBool,
}

/// 位图来自网络，结构不对的不能交给别的软件。
pub fn sound(c: &Content, i: usize) -> bool {
    !matches!(c.meta.blobs[i].format, Format::Std(cf::DIB | cf::DIBV5)) || c.blob(i).is_ok_and(|b| dib_bits(&b).is_some())
}

/// `paths` 是已经在本机磁盘上的路径；`busy` 是正在被读取的文件数。
pub fn object(c: Arc<Content>, paths: Option<Vec<PathBuf>>, busy: Arc<AtomicUsize>) -> IDataObject {
    let blobs = c.meta.blobs.iter().enumerate().filter(|(i, _)| sound(&c, *i)).map(|(i, b)| (format_id(&b.format), i)).collect();
    Object {
        c,
        blobs,
        paths,
        desc: register("FileGroupDescriptorW"),
        contents: register("FileContents"),
        effect: register("Preferred DropEffect"),
        busy,
        asynch: AtomicBool::new(true),
        running: AtomicBool::new(false),
    }
    .into()
}

impl Object {
    fn list(&self) -> Vec<FORMATETC> {
        let mut v = Vec::new();
        if !self.c.meta.files.is_empty() {
            if self.paths.is_some() {
                v.push(etc(CF_HDROP, HGLOBAL_T, -1));
            } else {
                v.push(etc(self.desc, HGLOBAL_T, -1));
                v.push(etc(self.contents, STREAM_T, -1));
            }
            v.push(etc(self.effect, HGLOBAL_T, -1));
        }
        for (id, _) in &self.blobs {
            v.push(etc(*id, if *id == cf::ENHMETAFILE { ENHMF_T } else { HGLOBAL_T }, -1));
        }
        // 剪贴板会自动换算这两种老格式，拖放不会，要自己提供
        if self.dib().is_some() {
            v.push(etc(CF_BITMAP, GDI_T, -1));
        }
        if self.blob(cf::UNICODETEXT).is_some() && self.blob(CF_TEXT).is_none() {
            v.push(etc(CF_TEXT, HGLOBAL_T, -1));
        }
        v
    }

    fn blob(&self, id: u16) -> Option<usize> {
        self.blobs.iter().find(|(i, _)| *i == id).map(|(_, n)| *n)
    }

    fn dib(&self) -> Option<usize> {
        self.blob(cf::DIB).or_else(|| self.blob(cf::DIBV5))
    }

    fn find(&self, f: &FORMATETC) -> Result<FORMATETC> {
        let m = self.list().into_iter().find(|x| x.cfFormat == f.cfFormat).ok_or(DV_E_FORMATETC)?;
        if m.tymed & f.tymed == 0 {
            return Err(DV_E_TYMED.into());
        }
        Ok(m)
    }
}

fn fail(e: impl std::fmt::Display) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, e.to_string())
}

impl IDataObject_Impl for Object_Impl {
    fn GetData(&self, f: *const FORMATETC) -> Result<STGMEDIUM> {
        let f = unsafe { f.as_ref() }.ok_or(E_POINTER)?;
        let m = self.find(f);
        log::debug!("取数据 {:?} lindex={} tymed={} -> {:?}", format_of(f.cfFormat), f.lindex, f.tymed, m.as_ref().err());
        let m = m?;
        let mut u = STGMEDIUM_0::default();
        if f.cfFormat == self.contents {
            let i = usize::try_from(f.lindex).ok().filter(|i| self.c.meta.files.get(*i).is_some_and(|f| !f.dir));
            let s = stream(self.c.clone(), i.ok_or(DV_E_LINDEX)?, self.busy.clone())?;
            u.pstm = ManuallyDrop::new(Some(s));
        } else if f.cfFormat == self.desc {
            u.hGlobal = global(&descriptor(&self.c))?;
        } else if let (CF_HDROP, Some(p)) = (f.cfFormat, &self.paths) {
            u.hGlobal = global(&hdrop(p))?;
        } else if f.cfFormat == self.effect {
            // DROPEFFECT_COPY：原文件不动
            u.hGlobal = global(&1u32.to_le_bytes())?;
        } else if f.cfFormat == CF_BITMAP {
            u.hBitmap = bitmap(&self.c.blob(self.dib().ok_or(DV_E_FORMATETC)?).map_err(fail)?)?;
        } else if let (CF_TEXT, Some(i)) = (f.cfFormat, self.blob(cf::UNICODETEXT)) {
            u.hGlobal = global(&narrow(&self.c.blob(i).map_err(fail)?))?;
        } else {
            let (_, i) = self.blobs.iter().find(|(id, _)| *id == f.cfFormat).ok_or(DV_E_FORMATETC)?;
            u.hGlobal = HGLOBAL(handle(&self.c.meta.blobs[*i].format, &self.c.blob(*i).map_err(fail)?)?.0);
        }
        Ok(STGMEDIUM { tymed: m.tymed, u, pUnkForRelease: ManuallyDrop::new(None) })
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn QueryGetData(&self, f: *const FORMATETC) -> HRESULT {
        match unsafe { f.as_ref() } {
            Some(f) => self.find(f).map_or_else(|e| e.code(), |_| S_OK),
            None => E_POINTER,
        }
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if let Some(o) = unsafe { out.as_mut() } {
            o.ptd = std::ptr::null_mut();
        }
        E_NOTIMPL
    }
    fn SetData(&self, _: *const FORMATETC, _: *const STGMEDIUM, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn EnumFormatEtc(&self, dir: u32) -> Result<IEnumFORMATETC> {
        if dir != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe { SHCreateStdEnumFmtEtc(&self.list()) }
    }
    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

// 让资源管理器在后台取文件，窗口不会卡住
impl IDataObjectAsyncCapability_Impl for Object_Impl {
    fn SetAsyncMode(&self, on: BOOL) -> Result<()> {
        self.asynch.store(on.as_bool(), SeqCst);
        Ok(())
    }
    fn GetAsyncMode(&self) -> Result<BOOL> {
        Ok(self.asynch.load(SeqCst).into())
    }
    fn StartOperation(&self, _: Ref<IBindCtx>) -> Result<()> {
        log::debug!("开始后台粘贴");
        if !self.running.swap(true, SeqCst) {
            self.busy.fetch_add(1, SeqCst);
        }
        Ok(())
    }
    fn InOperation(&self) -> Result<BOOL> {
        Ok(self.running.load(SeqCst).into())
    }
    fn EndOperation(&self, r: HRESULT, _: Ref<IBindCtx>, _: u32) -> Result<()> {
        log::debug!("后台粘贴结束 {r:?}");
        if self.running.swap(false, SeqCst) {
            self.busy.fetch_sub(1, SeqCst);
        }
        Ok(())
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        // 粘贴方崩溃时不会来通知结束
        if self.running.load(SeqCst) {
            self.busy.fetch_sub(1, SeqCst);
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// 多线程套间里的工作线程。流在这里创建，读取就不经过剪贴板线程，
/// 网络慢时不会让整个剪贴板跟着卡住。
fn worker() -> &'static Sender<Job> {
    static W: OnceLock<Sender<Job>> = OnceLock::new();
    W.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        std::thread::spawn(move || {
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            while let Ok(j) = rx.recv() {
                j();
            }
        });
        tx
    })
}

fn stream(c: Arc<Content>, file: usize, busy: Arc<AtomicUsize>) -> Result<IStream> {
    let (tx, rx) = channel();
    let job = Box::new(move || {
        busy.fetch_add(1, SeqCst);
        let s: IStream = FileStream { c, file, busy, at: Mutex::new(Cursor::default()) }.into();
        let r = unsafe { CoMarshalInterThreadInterfaceInStream(&IStream::IID, &s) };
        // 系统的内存流可以跨线程交接
        let _ = tx.send(r.map(|m| m.into_raw() as usize));
    });
    worker().send(job).map_err(fail)?;
    let p = rx.recv().map_err(fail)??;
    // 得到的是代理；交给别的进程后，对方直接连到工作线程所在的套间
    // 这个函数会释放内存流，我们不能再释放一次
    let m = ManuallyDrop::new(unsafe { IStream::from_raw(p as *mut c_void) });
    unsafe { CoGetInterfaceAndReleaseStream(&*m) }
}

#[derive(Default)]
struct Cursor {
    pos: u64,
    start: u64,
    buf: Vec<u8>,
}

#[implement(IStream, Agile = false)]
struct FileStream {
    c: Arc<Content>,
    file: usize,
    busy: Arc<AtomicUsize>,
    at: Mutex<Cursor>,
}

impl Drop for FileStream {
    fn drop(&mut self) {
        self.busy.fetch_sub(1, SeqCst);
    }
}

impl FileStream {
    fn size(&self) -> u64 {
        self.c.meta.files[self.file].size
    }

    /// 从当前位置取最多 `max` 字节，空 = 到末尾。
    fn next(&self, max: usize, mut f: impl FnMut(&[u8])) -> io::Result<usize> {
        let mut a = self.at.lock().unwrap_or_else(|e| e.into_inner());
        if a.pos >= self.size() {
            return Ok(0);
        }
        if a.pos < a.start || a.pos >= a.start + a.buf.len() as u64 {
            a.buf = self.c.read(Item::File(self.file as u32), a.pos, CHUNK)?;
            a.start = a.pos;
        }
        let i = (a.pos - a.start) as usize;
        let n = (a.buf.len() - i).min(max);
        f(&a.buf[i..i + n]);
        a.pos += n as u64;
        Ok(n)
    }
}

impl ISequentialStream_Impl for FileStream_Impl {
    fn Read(&self, out: *mut c_void, cb: u32, read: *mut u32) -> HRESULT {
        let mut done = 0;
        let mut r = S_OK;
        while done < cb as usize {
            let to = unsafe { (out as *mut u8).add(done) };
            match self.next(cb as usize - done, |b| unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), to, b.len()) }) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) => {
                    log::warn!("读取远程文件失败: {e}");
                    r = STG_E_READFAULT;
                    break;
                }
            }
        }
        if !read.is_null() {
            unsafe { *read = done as u32 };
        }
        r
    }
    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for FileStream_Impl {
    fn Seek(&self, d: i64, from: STREAM_SEEK, new: *mut u64) -> Result<()> {
        let mut a = self.at.lock().unwrap_or_else(|e| e.into_inner());
        let base = match from {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => a.pos,
            STREAM_SEEK_END => self.size(),
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        a.pos = base.checked_add_signed(d).ok_or(STG_E_INVALIDFUNCTION)?;
        if !new.is_null() {
            unsafe { *new = a.pos };
        }
        Ok(())
    }
    fn SetSize(&self, _: u64) -> Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }
    fn CopyTo(&self, to: Ref<IStream>, cb: u64, read: *mut u64, written: *mut u64) -> Result<()> {
        let to = to.ok()?;
        let mut total = 0u64;
        while total < cb {
            let mut part = Vec::new();
            let n = self.next((cb - total).min(CHUNK as u64) as usize, |b| part = b.to_vec()).map_err(|_| STG_E_READFAULT)?;
            if n == 0 {
                break;
            }
            let mut at = 0;
            while at < n {
                let mut w = 0;
                unsafe { to.Write(part[at..].as_ptr() as _, (n - at) as u32, Some(&mut w)) }.ok()?;
                if w == 0 {
                    return Err(STG_E_MEDIUMFULL.into());
                }
                at += w as usize;
            }
            total += n as u64;
        }
        for p in [read, written] {
            if !p.is_null() {
                unsafe { *p = total };
            }
        }
        Ok(())
    }
    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }
    fn Revert(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }
    fn Stat(&self, out: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        let o = unsafe { out.as_mut() }.ok_or(E_POINTER)?;
        *o = STATSTG { pwcsName: PWSTR::null(), r#type: STGTY_STREAM.0 as u32, cbSize: self.size(), ..Default::default() };
        Ok(())
    }
    fn Clone(&self) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(w: i32, h: i32, bpp: u16, comp: u32, used: u32) -> Vec<u8> {
        let i = BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: h, biPlanes: 1, biBitCount: bpp, biCompression: comp, biClrUsed: used, ..Default::default() };
        unsafe { std::slice::from_raw_parts(&i as *const _ as *const u8, 40) }.to_vec()
    }

    #[test]
    fn hostile_bitmaps_are_rejected() {
        let ok = |mut h: Vec<u8>, n: usize| {
            h.extend(vec![0; n]);
            dib_bits(&h)
        };
        assert_eq!(ok(head(2, 2, 32, 0, 0), 16), Some(40));
        assert_eq!(ok(head(3, -2, 24, 0, 0), 24), Some(40), "每行补齐到 4 字节");
        assert_eq!(ok(head(2, 2, 8, 0, 0), 1024 + 8), Some(40 + 1024));
        assert_eq!(ok(head(2, 2, 32, 3, 0), 12 + 16), Some(52));
        assert_eq!(ok(head(2, 2, 32, 0, 0), 15), None, "像素不够");
        assert_eq!(ok(head(i32::MAX, i32::MIN, 32, 0, 0), 100), None);
        assert_eq!(ok(head(2, 2, 8, 0, 9999), 100_000), None);
        assert_eq!(ok(head(2, 2, 32, 1, 0), 100), None);
        assert_eq!(ok(head(2, 2, 24, 3, 0), 100), None);
        let mut odd = head(2, 2, 32, 0, 0);
        odd[0] = 41;
        assert_eq!(ok(odd, 100), None, "不正规的头长度会让系统崩溃");
        let mut planes = head(2, 2, 32, 0, 0);
        planes[12] = 2;
        assert_eq!(ok(planes, 100), None);
        assert_eq!(dib_bits(&[]), None);
        assert_eq!(dib_bits(&[40, 0, 0, 0, 1]), None);
    }

    #[test]
    fn old_formats_round_trip() {
        let mut d = head(2, 1, 32, 0, 0);
        d.extend([1, 2, 3, 0, 4, 5, 6, 0]);
        let h = bitmap(&d).unwrap();
        let back = dib(h, 1 << 20).unwrap();
        unsafe {
            let _ = DeleteObject(h.into());
        }
        assert_eq!((&back[40..43], &back[44..47]), (&[1u8, 2, 3][..], &[4u8, 5, 6][..]));
        let w: Vec<u8> = "abc 1".encode_utf16().chain(Some(0)).flat_map(|c| c.to_le_bytes()).collect();
        assert_eq!(narrow(&w), b"abc 1\0");
        assert_eq!(widen(&narrow(&w)), w);
    }
}
