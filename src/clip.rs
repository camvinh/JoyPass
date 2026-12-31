//! 剪贴板共用：与 Windows 无关的部分。
//!
//! 谁复制，谁就向其他电脑发一条很小的通告（Offer），对方再来取内容（Get / Data）。
//! 主控居中转发，并决定先后：同时复制时，最后到主控的那次生效。
//! 文字、图片等直接传完；文件只先传清单，见 `PREFETCH`。

use crate::lang::tr;
use crate::tf;
use crate::net::{SecureRx, SecureTx};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use crate::image;
use std::fs;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::spawn;
use std::time::{Duration, Instant, SystemTime};

/// 非文件内容的总上限（解压后）。
pub const MAX_BLOBS: u64 = 128 << 20;
/// 文件总大小不超过它就自动传好，任何软件都能粘贴；更大的在粘贴时才传。
pub const PREFETCH: u64 = 200 << 20;
/// Windows 的 SECURITY_IDENTIFICATION
const SECURITY_IDENTIFICATION: u32 = 0x1_0000;
const PREFETCH_COUNT: usize = 2000;
pub const MAX_FILES: usize = 20_000;
const MAX_FORMATS: usize = 64;
const MAX_META: usize = 8 << 20;
/// 一次请求的数据量
pub const CHUNK: u32 = 1 << 20;
/// 一帧里的数据量，必须小于加密帧上限 65535
const PIECE: usize = 60_000;
/// 没收到就先要的后续内容，最多这么多字节、这么多段
const AHEAD_BYTES: u64 = 4 * CHUNK as u64;
const AHEAD_COUNT: usize = 32;
/// 剪贴板连接这么久没有数据才算断开
const LINK_DEAD: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(10);
/// 这段时间内被读过的文件算“还在传”，不会被挤掉
const IN_USE: Duration = Duration::from_secs(60);
/// 断线期间的复制，在这个时间内重新连上仍然有效
const OFFLINE_COPY: Duration = Duration::from_secs(30);

pub mod cf {
    pub const DIB: u16 = 8;
    pub const UNICODETEXT: u16 = 13;
    pub const ENHMETAFILE: u16 = 14;
    pub const DIBV5: u16 = 17;
    /// SYLK、DIF、TIFF、RIFF、WAVE 等都是普通内存块，可以照搬
    pub const ALLOWED: [u16; 9] = [4, 5, 6, DIB, 11, 12, UNICODETEXT, ENHMETAFILE, DIBV5];
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    /// Windows 标准格式编号
    Std(u16),
    /// 软件自己注册的格式，各台电脑编号不同，所以传名字
    Named(String),
}

impl Format {
    /// 只在原电脑上有意义的格式：COM 对象、文件路径、窗口句柄等。
    pub fn portable(&self) -> bool {
        const LOCAL: [&str; 35] = [
            "DataObject", "Ole Private Data", "Object Descriptor", "Link Source", "Link Source Descriptor", "Embed Source",
            "Embedded Object", "Native", "OwnerLink", "ObjectLink", "Shell IDList Array", "Shell Object Offsets", "FileName",
            "FileNameW", "FileNameMap", "FileNameMapW", "FileContents", "FileGroupDescriptor", "FileGroupDescriptorW",
            "Preferred DropEffect", "Performed DropEffect", "Paste Succeeded", "AsyncFlag", "DragContext",
            // 只在一次拖动内部使用，里面有来源电脑的窗口句柄
            "DragWindow", "DragImageBits", "DragSourceHelperFlags", "InShellDragLoop", "IsShowingLayered", "IsShowingText",
            "UsingDefaultDragImage", "DropDescription", "TargetCLSID", "Logical Performed DropEffect", "DataObjectAttributes",
        ];
        match self {
            Format::Std(n) => cf::ALLOWED.contains(n),
            Format::Named(s) => {
                !s.is_empty()
                    && s.len() <= 128
                    && !s.chars().any(|c| c.is_control())
                    // .NET 的序列化对象：别的软件用不上，还原来路不明的对象也不安全
                    && !s.starts_with("System.")
                    && !s.starts_with("WindowsForms10")
                    && !LOCAL.iter().any(|l| l.eq_ignore_ascii_case(s))
            }
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BlobMeta {
    pub format: Format,
    pub size: u32,
    pub packed: u32,
    /// 用 image::pack 压缩，否则是 LZ4
    pub image: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FileMeta {
    /// 相对路径，用反斜杠分隔
    pub path: String,
    pub size: u64,
    /// Windows FILETIME
    pub mtime: u64,
    pub dir: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Meta {
    pub blobs: Vec<BlobMeta>,
    pub files: Vec<FileMeta>,
}

impl Meta {
    pub fn file_bytes(&self) -> u64 {
        self.files.iter().fold(0, |a, f| a.saturating_add(f.size))
    }
    /// 对方发来的清单不可信：路径不能跳出目录，大小不能撑爆内存。
    fn valid(&self) -> bool {
        let mut seen = HashSet::new();
        self.blobs.len() <= MAX_FORMATS
            && self.files.len() <= MAX_FILES
            && self.blobs.iter().map(|b| b.size as u64).sum::<u64>() <= MAX_BLOBS
            && self.blobs.iter().all(|b| b.format.portable() && b.packed as u64 <= b.size as u64 + b.size as u64 / 100 + 64)
            && self.files.iter().all(|f| safe_path(&f.path) && seen.insert(f.path.to_lowercase()))
            && self.files.iter().try_fold(0u64, |a, f| a.checked_add(f.size)).is_some()
    }
}

/// 相对路径是否安全，并且能放进 Windows 的文件描述（260 字符）。
pub fn safe_path(p: &str) -> bool {
    let reserved = |c: &str| {
        let stem = c.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let port = |s: &str| stem.strip_prefix(s).is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n));
        matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") || port("COM") || port("LPT")
    };
    p.encode_utf16().count() < 260
        && p.split('\\').all(|c| {
            !c.is_empty()
                && !c.ends_with(['.', ' '])
                && !c.chars().any(|c| c.is_control() || "<>:\"/|?*".contains(c))
                && !reserved(c)
        })
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum Item {
    Meta,
    Blob(u32),
    File(u32),
}

/// 剪贴板连接上的消息，两个方向相同。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Msg {
    /// `again`：不是刚复制的，而是重新连上后的补发
    Offer { id: u64, meta: u32, again: bool },
    /// 内容已经收好，或已被更新的复制取代
    Ack { id: u64 },
    Get { req: u32, id: u64, item: Item, offset: u64, len: u32 },
    Data { req: u32, bytes: Vec<u8>, last: bool },
    Fail { req: u32 },
    Ping,
}

fn err(m: impl Into<String>) -> io::Error {
    io::Error::other(m.into())
}

// ---------- 内容 ----------

/// 换一个身份做一件事，用于读写本机文件。只在里面碰文件，不要做别的。返回 false = 换不成，事情没有做。
pub type Door = Arc<dyn Fn(&mut dyn FnMut()) -> bool + Send + Sync>;

/// 向主进程要文件内容：(第几个文件, 起点, 长度)
pub type Fetch = Box<dyn Fn(u32, u64, u32) -> io::Result<Vec<u8>> + Send + Sync>;

/// 经过 `door` 做一件事。没有就直接做。
pub(crate) fn through<T>(door: &Option<Door>, mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let Some(d) = door else { return f() };
    let mut r = None;
    // 不论 `door` 返回什么，没做成就是出错
    d(&mut || r = Some(f()));
    // 5 = 拒绝访问。这样系统会给出用户语言的说明
    r.unwrap_or_else(|| Err(io::Error::from_raw_os_error(5)))
}

enum Files {
    Local(Vec<PathBuf>, Option<Door>),
    Remote(Arc<Link>, u64),
    /// 在拖放小进程里：文件由主进程提供
    Main(Fetch),
}

pub struct Content {
    pub meta: Meta,
    packed_meta: Vec<u8>,
    blobs: Vec<Vec<u8>>,
    files: Files,
}

/// 从本机剪贴板读出的原始内容。
#[derive(Default, Clone)]
pub struct Raw {
    pub blobs: Vec<(Format, Vec<u8>)>,
    pub files: Vec<PathBuf>,
}

impl Content {
    pub fn local(raw: Raw) -> io::Result<Content> {
        Content::local_as(raw, None)
    }

    /// 用 `door` 的身份读文件。
    pub fn local_as(mut raw: Raw, door: Option<Door>) -> io::Result<Content> {
        image::slim(&mut raw);
        let (files, paths) = through(&door, || walk(&raw.files))?;
        let mut meta = Meta { blobs: Vec::new(), files };
        let mut blobs = Vec::new();
        for (format, data) in raw.blobs {
            let dib = matches!(format, Format::Std(cf::DIB | cf::DIBV5));
            let quick = if dib { image::pack(&data) } else { None };
            let image = quick.is_some();
            let packed = quick.unwrap_or_else(|| lz4_flex::block::compress(&data));
            meta.blobs.push(BlobMeta { format, size: data.len() as u32, packed: packed.len() as u32, image });
            blobs.push(packed);
        }
        if !meta.valid() {
            return Err(err(tr("内容太大，或文件名太长")));
        }
        Content::new(meta, blobs, Files::Local(paths, door))
    }

    /// 交给拖放小进程的部分：清单，和压缩好的非文件内容。
    pub fn parts(&self) -> (Vec<u8>, Vec<Vec<u8>>) {
        (self.packed_meta.clone(), self.blobs.clone())
    }

    /// 在拖放小进程里还原。
    pub fn from_parts(meta: &[u8], blobs: Vec<Vec<u8>>, get: Fetch) -> io::Result<Content> {
        let meta: Meta = postcard::from_bytes(meta).map_err(|e| err(e.to_string()))?;
        Content::new(meta, blobs, Files::Main(get))
    }

    fn new(meta: Meta, blobs: Vec<Vec<u8>>, files: Files) -> io::Result<Content> {
        let packed_meta = postcard::to_stdvec(&meta).map_err(|e| err(e.to_string()))?;
        if packed_meta.len() > MAX_META {
            return Err(err(tr("文件太多")));
        }
        Ok(Content { meta, packed_meta, blobs, files })
    }

    /// 解压后的一种格式。
    pub fn blob(&self, i: usize) -> io::Result<Vec<u8>> {
        let (m, b) = self.meta.blobs.get(i).zip(self.blobs.get(i)).ok_or_else(|| err(tr("没有这个格式")))?;
        if m.image {
            return image::unpack(b, m.size as usize);
        }
        let v = lz4_flex::block::decompress(b, m.size as usize).map_err(|e| err(e.to_string()))?;
        if v.len() != m.size as usize {
            return Err(err(tr("数据长度不符")));
        }
        Ok(v)
    }

    /// 读一段。文件可能在本机，也可能要向来源电脑要。
    pub fn read(&self, item: Item, offset: u64, len: u32) -> io::Result<Vec<u8>> {
        let cut = |b: &[u8]| {
            let a = (offset as usize).min(b.len());
            b[a..(a + len as usize).min(b.len())].to_vec()
        };
        match item {
            Item::Meta => Ok(cut(&self.packed_meta)),
            Item::Blob(i) => self.blobs.get(i as usize).map(|b| cut(b)).ok_or_else(|| err(tr("没有这个格式"))),
            Item::File(i) => {
                let m = self.meta.files.get(i as usize).filter(|f| !f.dir).ok_or_else(|| err(tr("没有这个文件")))?;
                let want = m.size.saturating_sub(offset).min(len as u64) as usize;
                let got = match &self.files {
                    Files::Local(paths, door) => through(door, || read_at(&paths[i as usize], offset, want))?,
                    Files::Main(get) => get(i, offset, want as u32)?,
                    Files::Remote(link, id) => link.get(*id, item, offset, want as u32)?,
                };
                if got.len() != want {
                    return Err(err(tr("文件在传输中被改动")));
                }
                Ok(got)
            }
        }
    }

    /// 小到可以自动传好。
    pub fn small(&self) -> bool {
        self.meta.files.len() <= PREFETCH_COUNT && self.meta.file_bytes() <= PREFETCH
    }

    /// 文件就在本机时，最外层的原始路径。
    pub fn own_paths(&self) -> Option<Vec<PathBuf>> {
        let Files::Local(p, _) = &self.files else { return None };
        Some(self.meta.files.iter().zip(p).filter(|(f, _)| !f.path.contains('\\')).map(|(_, p)| p.clone()).collect())
    }

    /// 能不能交给普通权限的程序读。以管理员身份打开的本机文件不能。
    pub fn shareable(&self) -> bool {
        !matches!(self.files, Files::Local(_, None))
    }

    pub fn remote(&self) -> bool {
        matches!(self.files, Files::Remote(..))
    }

    fn text(&self) -> Option<Vec<u8>> {
        let i = self.meta.blobs.iter().position(|b| b.format == Format::Std(cf::UNICODETEXT))?;
        self.blob(i).ok()
    }

    /// `raw` 是不是同一份内容又回来了。远程软件会同步剪贴板，不挡住就会在电脑之间来回弹。
    fn echoes(&self, raw: &Raw) -> bool {
        if !raw.files.is_empty() || !self.meta.files.is_empty() || raw.blobs.is_empty() {
            return false;
        }
        // 与位图重复的 PNG 等在发送前就去掉了，只比对其余的
        let has = |f: &Format| self.meta.blobs.iter().any(|b| b.format == *f);
        let dib = raw.blobs.iter().any(|(f, _)| matches!(f, Format::Std(cf::DIB | cf::DIBV5)) && has(f));
        let blobs: Vec<_> = raw.blobs.iter().filter(|(f, _)| !(dib && image::is_copy(f) && !has(f))).collect();
        if !blobs.iter().all(|(f, _)| self.meta.blobs.iter().any(|b| b.format == *f)) {
            return false;
        }
        let trim = |b: &[u8]| {
            let n = b.as_chunks::<2>().0.iter().position(|c| *c == [0, 0]).map_or(b.len(), |n| n * 2);
            b[..n].to_vec()
        };
        if let Some((_, b)) = raw.blobs.iter().find(|(f, _)| *f == Format::Std(cf::UNICODETEXT)) {
            return self.text().is_some_and(|t| trim(&t) == trim(b));
        }
        blobs.iter().all(|(f, b)| {
            let i = self.meta.blobs.iter().position(|m| m.format == *f);
            i.and_then(|i| self.blob(i).ok()).is_some_and(|v| v == *b)
        })
    }
}

fn read_at(p: &Path, mut offset: u64, want: usize) -> io::Result<Vec<u8>> {
    // 允许别的程序同时读写和删除，免得占住用户的文件
    let f = fs::OpenOptions::new().read(true).share_mode(7).open(p)?;
    let mut v = vec![0; want];
    let mut n = 0;
    while n < want {
        let k = f.seek_read(&mut v[n..], offset)?;
        if k == 0 {
            break;
        }
        n += k;
        offset += k as u64;
    }
    v.truncate(n);
    Ok(v)
}

/// 展开文件夹。不跟随链接和目录联接，免得绕圈或带出别处的内容。
fn walk(top: &[PathBuf]) -> io::Result<(Vec<FileMeta>, Vec<PathBuf>)> {
    let (mut metas, mut paths) = (Vec::new(), Vec::new());
    let mut todo: Vec<(PathBuf, String)> = Vec::new();
    for p in top.iter().rev() {
        let name = p.file_name().and_then(|n| n.to_str()).ok_or_else(|| err(tr("不能复制整个磁盘，或文件名无法识别")))?;
        todo.push((p.clone(), name.to_string()));
    }
    while let Some((p, rel)) = todo.pop() {
        if metas.len() >= MAX_FILES {
            return Err(err(tf!("文件超过 {MAX_FILES} 个", MAX_FILES)));
        }
        if !safe_path(&rel) {
            return Err(err(tf!("路径太长或文件名特殊：{rel}", rel)));
        }
        let m = fs::metadata(&p).map_err(|e| err(tf!("无法读取 {rel}：{e}", rel, e)))?;
        if m.is_dir() {
            for e in fs::read_dir(&p).map_err(|e| err(tf!("无法读取 {rel}：{e}", rel, e)))? {
                let e = e?;
                if e.file_type()?.is_symlink() {
                    continue;
                }
                let n = e.file_name();
                let n = n.to_str().ok_or_else(|| err(tr("文件名无法识别")))?;
                todo.push((e.path(), format!("{rel}\\{n}")));
            }
        }
        let size = if m.is_dir() { 0 } else { m.len() };
        metas.push(FileMeta { path: rel, size, mtime: m.last_write_time(), dir: m.is_dir() });
        paths.push(p);
    }
    Ok((metas, paths))
}

// ---------- 连接 ----------

type Reply = Option<(Vec<u8>, bool)>;

/// 一条剪贴板连接。
pub struct Link {
    q: Sender<Msg>,
    next: AtomicU32,
    /// None = 已断开
    /// 已排队、还没写出去的数据字节数
    queued: AtomicUsize,
    /// 正在为对方的通告取内容的线程数
    fetching: AtomicUsize,
    waits: Mutex<Option<HashMap<u32, Sender<Reply>>>>,
    stream: Arc<TcpStream>,
    /// 对方是主控
    up: bool,
}

impl Link {
    fn send(&self, m: Msg) {
        let _ = self.q.send(m);
    }

    /// 要一段。到末尾时对方可以少给。
    fn get(&self, id: u64, item: Item, offset: u64, len: u32) -> io::Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        self.ask(id, item, offset, len)?.wait()
    }

    /// 发出请求，不等结果。
    fn ask(&self, id: u64, item: Item, offset: u64, len: u32) -> io::Result<Asked<'_>> {
        let req = self.next.fetch_add(1, SeqCst);
        let (tx, rx) = channel();
        match self.waits.lock().unwrap().as_mut() {
            Some(w) => w.insert(req, tx),
            None => return Err(err(tr("连接已断开"))),
        };
        self.send(Msg::Get { req, id, item, offset, len });
        Ok(Asked { link: self, req, len, rx })
    }

    /// 依次取多段。前一段还没到就先要后面的，不在每段之间空等一个来回。
    fn pull(&self, id: u64, parts: impl Iterator<Item = Part>, alive: &dyn Fn() -> bool, sink: &mut dyn FnMut(Part, Vec<u8>) -> io::Result<()>) -> io::Result<()> {
        let mut parts = parts.peekable();
        let mut ahead: VecDeque<(Part, Asked)> = VecDeque::new();
        loop {
            while let Some(p) = parts.peek() {
                let bytes: u64 = ahead.iter().map(|(p, _)| p.2 as u64).sum();
                if !ahead.is_empty() && (ahead.len() >= AHEAD_COUNT || bytes + p.2 as u64 > AHEAD_BYTES) {
                    break;
                }
                ahead.push_back((*p, self.ask(id, p.0, p.1, p.2)?));
                parts.next();
            }
            let Some((p, asked)) = ahead.pop_front() else { return Ok(()) };
            if !alive() {
                return Err(err(tr("已取消，或已有新的复制")));
            }
            let b = asked.wait()?;
            if b.len() != p.2 as usize {
                return Err(err(tr("内容不完整")));
            }
            sink(p, b)?;
        }
    }

    pub fn close(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        // 丢掉等待者的发送端，它们会立刻收到断开
        *self.waits.lock().unwrap() = None;
    }
}

/// 一段内容：哪一项、起点、长度。
type Part = (Item, u64, u32);

fn parts(item: Item, size: u64) -> impl Iterator<Item = Part> {
    (0..size.div_ceil(CHUNK as u64)).map(move |i| {
        let at = i * CHUNK as u64;
        (item, at, (size - at).min(CHUNK as u64) as u32)
    })
}

/// 已经发出的请求。丢弃时不再等它的回应。
struct Asked<'a> {
    link: &'a Link,
    req: u32,
    len: u32,
    rx: Receiver<Reply>,
}
impl Drop for Asked<'_> {
    fn drop(&mut self) {
        if let Some(w) = self.link.waits.lock().unwrap().as_mut() {
            w.remove(&self.req);
        }
    }
}
impl Asked<'_> {
    fn wait(self) -> io::Result<Vec<u8>> {
        let (rx, len) = (&self.rx, self.len);
        let mut out = Vec::with_capacity(len as usize);
        let end = Instant::now() + 6 * IDLE;
        loop {
            match rx.recv_timeout(IDLE) {
                Ok(Some((b, last))) => {
                    if b.is_empty() && !last || Instant::now() > end {
                        break Err(err(tr("对方发送得太慢")));
                    }
                    out.extend_from_slice(&b);
                    if out.len() > len as usize {
                        break Err(err(tr("对方发来的数据过多")));
                    }
                    if last {
                        break Ok(out);
                    }
                }
                Ok(None) => break Err(err(tr("来源电脑无法提供内容"))),
                Err(_) => break Err(err(tr("连接已断开"))),
            }
        }
    }
}

/// 在一条已验证的连接上收发，直到断开。
pub fn run_link(hub: &Arc<Hub>, key: &str, up: bool, stream: Arc<TcpStream>, tx: SecureTx, rx: SecureRx) {
    let (mut tx, mut rx) = (tx.bulk(), rx.bulk());
    let _ = stream.set_write_timeout(Some(LINK_DEAD));
    let (q, out) = channel::<Msg>();
    let link = Arc::new(Link { q, next: AtomicU32::new(0), queued: AtomicUsize::new(0), fetching: AtomicUsize::new(0), waits: Mutex::new(Some(HashMap::new())), stream, up });
    let w = link.clone();
    // 写线程随 Link 的发送端一起结束，所以这里只存弱引用
    let weak = Arc::downgrade(&w);
    drop(w);
    spawn(move || {
        loop {
            let m = match out.recv_timeout(IDLE / 4) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => Msg::Ping,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if tx.send(&m).is_err() {
                break;
            }
            if let Msg::Data { bytes, .. } = &m {
                if let Some(l) = weak.upgrade() {
                    l.queued.fetch_sub(bytes.len(), SeqCst);
                }
            }
        }
        if let Some(l) = weak.upgrade() {
            l.close();
        }
    });
    let (gets, work) = sync_channel::<Msg>(1024);
    let (h, l) = (hub.clone(), link.clone());
    spawn(move || serve_gets(&h, &l, work));

    if hub.attach(key, &link) {
        loop {
            let m = match rx.recv_by::<Msg>(Instant::now() + LINK_DEAD) {
                Ok(m) => m,
                Err(e) => {
                    log::info!("剪贴板连接断开：{e}");
                    break;
                }
            };
            match m {
                Msg::Offer { id, meta, again } => hub.incoming(key, &link, id, meta, again),
                Msg::Ack { id } => hub.acked(id),
                Msg::Get { .. } => {
                    if gets.try_send(m).is_err() {
                        log::warn!("剪贴板连接断开：对方的请求过多");
                        break;
                    }
                }
                Msg::Data { req, bytes, last } => link.reply(req, Some((bytes, last))),
                Msg::Fail { req } => link.reply(req, None),
                Msg::Ping => {}
            }
        }
    }
    link.close();
    hub.detach(key, &link);
}

impl Link {
    fn reply(&self, req: u32, r: Reply) {
        if let Some(tx) = self.waits.lock().unwrap().as_ref().and_then(|w| w.get(&req)) {
            let _ = tx.send(r);
        }
    }
}

fn serve_gets(hub: &Arc<Hub>, link: &Arc<Link>, work: Receiver<Msg>) {
    while let Ok(m) = work.recv() {
        let Msg::Get { req, id, item, offset, len } = m else { continue };
        // 对方收得慢时先等，免得内容堆在内存里
        while link.queued.load(SeqCst) > 4 * CHUNK as usize {
            if link.waits.lock().unwrap().is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let r = hub.find(id).ok_or_else(|| err(tr("内容已过期"))).and_then(|c| c.read(item, offset, len.min(CHUNK)));
        match r {
            Ok(b) => {
                let n = b.len().div_ceil(PIECE).max(1);
                for i in 0..n {
                    let bytes = b[i * PIECE..((i + 1) * PIECE).min(b.len())].to_vec();
                    link.queued.fetch_add(bytes.len(), SeqCst);
                    link.send(Msg::Data { req, bytes, last: i + 1 == n });
                }
            }
            Err(e) => {
                hub.note(tf!("传送失败：{e}", e));
                link.send(Msg::Fail { req });
            }
        }
    }
}

// ---------- 中枢 ----------

pub type Fresh = Arc<dyn Fn() -> bool + Send + Sync>;

/// 本机剪贴板。真实实现在 win::clipboard，测试里只记录。
pub trait Board: Send + Sync {
    /// 放上内容。文件以“粘贴时再取”的方式提供。`fresh` 返回 false 说明已经过时，应放弃。
    fn show(&self, c: Arc<Content>, fresh: Fresh);
    /// 文件已经传好，换成真实路径。
    fn paths(&self, c: Arc<Content>, files: Vec<PathBuf>, fresh: Fresh);
    /// 撤下还没传完的文件。
    fn clear(&self);
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Progress {
    pub name: String,
    pub done: u64,
    pub total: u64,
}

#[derive(Clone)]
enum Slot {
    /// 正在准备或传输
    Pending,
    Ready(Arc<Content>),
    Failed,
}

#[derive(Default)]
struct State {
    on: bool,
    /// 最新一次复制的编号，不论内容是否已到齐
    latest: u64,
    /// 剪贴板里不是来自其他电脑的内容（包括没有共用的）。补发的旧内容不能盖掉它
    mine: bool,
    /// `current` 何时就位
    since: Option<Instant>,
    current: Option<(u64, Arc<Content>)>,
    /// 最近几次的内容：对方可能还在粘贴上一次的文件
    recent: VecDeque<(u64, Arc<Content>, Instant)>,
    links: HashMap<String, Arc<Link>>,
    /// 本机复制、主控还没确认的，重连后补发
    own: Option<(u64, Instant)>,
    /// 等主控确认的通告。与 `own` 不同，本机再次复制时不清：确认之前收到的通告都比它旧
    unacked: Option<u64>,
    /// 近来收过的编号。被控没等到确认就断线时会补发，不能当成新的复制
    seen: VecDeque<u64>,
    /// 自动传好、已放上剪贴板的文件，清理时跳过
    placed: Vec<PathBuf>,
    /// 最近几次跨屏拖动的内容
    drags: VecDeque<(u64, Slot, Instant)>,
    times: VecDeque<Instant>,
}

pub struct Hub {
    st: Mutex<State>,
    board: OnceLock<Box<dyn Board>>,
    dir: PathBuf,
    /// 在 `dir` 里写和删时用的身份。普通程序也能改那里，把文件夹换成目录联接就能指到别处，
    /// 所以管理员身份不能直接写
    door: Option<Door>,
    status: Mutex<(Option<Progress>, Option<String>)>,
    changed: Box<dyn Fn() + Send + Sync>,
}

impl Hub {
    /// `dir` 存放自动传好的文件；`changed` 在进度或提示变化时调用。
    pub fn new(on: bool, dir: PathBuf, changed: impl Fn() + Send + Sync + 'static) -> Arc<Hub> {
        Hub::new_as(on, dir, None, changed)
    }

    /// 同上，用 `door` 的身份在 `dir` 里写和删。换不成身份时不自动传好，粘贴或放下时才传。
    pub fn new_as(on: bool, dir: PathBuf, door: Option<Door>, changed: impl Fn() + Send + Sync + 'static) -> Arc<Hub> {
        clean_as(&door, &dir, &[]);
        Arc::new(Hub {
            st: Mutex::new(State { on, mine: true, ..Default::default() }),
            board: OnceLock::new(),
            dir,
            door,
            status: Mutex::new((None, None)),
            changed: Box::new(changed),
        })
    }

    pub fn set_board(&self, b: Box<dyn Board>) {
        let _ = self.board.set(b);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn on(&self) -> bool {
        self.lock().on
    }

    pub fn set_on(&self, on: bool) {
        self.lock().on = on;
        if !on {
            self.reset();
        }
        self.set_status(None, None);
    }

    /// 断开所有连接并忘掉内容。关闭功能或更换角色时用。
    pub fn reset(&self) {
        let links: Vec<_> = {
            let mut s = self.lock();
            let on = s.on;
            let old = std::mem::replace(&mut *s, State { on, mine: true, ..Default::default() });
            old.links.into_values().collect()
        };
        links.iter().for_each(|l| l.close());
        if let Some(b) = self.board.get() {
            b.clear();
        }
    }

    pub fn status(&self) -> (Option<Progress>, Option<String>) {
        self.status.lock().unwrap().clone()
    }

    fn set_status(&self, p: Option<Progress>, note: Option<String>) {
        *self.status.lock().unwrap() = (p, note);
        (self.changed)();
    }

    /// 传输结束，收起进度。
    pub fn idle(&self) {
        self.status.lock().unwrap().0 = None;
        (self.changed)();
    }

    pub fn note(&self, s: String) {
        log::warn!("剪贴板: {s}");
        self.status.lock().unwrap().1 = Some(s);
        (self.changed)();
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 主进程自己接收的拖动用什么身份读：来自管理员窗口的文件照旧；
    /// 从压缩包、附件里取出的文件放在 `dir` 里，等对方来要时才读，中间可能被换成联接，也要换身份。
    fn door_for(&self, raw: &Raw) -> Option<Door> {
        self.door.clone().filter(|_| raw.files.iter().any(|f| f.starts_with(&self.dir)))
    }

    /// 在 `dir` 里写东西时用的身份。
    pub fn door(&self) -> &Option<Door> {
        &self.door
    }

    /// 已连上的剪贴板连接数。
    pub fn peers(&self) -> usize {
        self.lock().links.len()
    }

    /// 最近一次复制的编号。
    pub fn latest(&self) -> u64 {
        self.lock().latest
    }

    fn is_latest(&self, id: u64) -> bool {
        self.lock().latest == id
    }

    fn fresh(self: &Arc<Self>, id: u64) -> Fresh {
        let h = Arc::downgrade(self);
        Arc::new(move || h.upgrade().is_some_and(|h| h.is_latest(id)))
    }

    fn find(&self, id: u64) -> Option<Arc<Content>> {
        {
            let mut s = self.lock();
            if let Some((_, c, used)) = s.recent.iter_mut().find(|x| x.0 == id) {
                *used = Instant::now();
                return Some(c.clone());
            }
        }
        self.drag_content(id, IDLE - Duration::from_secs(2), &|| true).ok()
    }

    /// 关闭某台电脑的剪贴板连接。
    pub fn drop_link(&self, key: &str) {
        let l = self.lock().links.remove(key);
        if let Some(l) = l {
            l.close();
        }
    }

    fn attach(&self, key: &str, link: &Arc<Link>) -> bool {
        let mut s = self.lock();
        if !s.on {
            return false;
        }
        let old = s.links.insert(key.to_string(), link.clone());
        if link.up {
            // 断线时复制的内容，刚连上就补发；太久以前的作废
            match s.own.filter(|(_, at)| at.elapsed() < OFFLINE_COPY) {
                Some((id, _)) => {
                    offer(&s, id, link, true);
                    s.unacked = s.current.as_ref().map(|c| c.0).filter(|c| *c == id);
                }
                None => s.own = None,
            }
        } else if let Some((id, _)) = s.current {
            offer(&s, id, link, true);
        }
        drop(s);
        if let Some(o) = old {
            o.close();
        }
        true
    }

    fn detach(&self, key: &str, link: &Arc<Link>) {
        let mut s = self.lock();
        if s.links.get(key).is_some_and(|l| Arc::ptr_eq(l, link)) {
            s.links.remove(key);
            if link.up {
                s.unacked = None;
            }
            // 对方还没收完就断了：从现在起再保留一会儿，重连后补发
            if let (true, Some(o)) = (link.up, &mut s.own) {
                o.1 = Instant::now();
            }
        }
    }

    fn acked(&self, id: u64) {
        let mut s = self.lock();
        if s.own.is_some_and(|(i, _)| i == id) {
            s.own = None;
        }
        if s.unacked == Some(id) {
            s.unacked = None;
        }
    }

    /// 测试用：当作主控的确认没有送到。
    #[doc(hidden)]
    pub fn lose_ack(&self) {
        let mut s = self.lock();
        s.own = s.current.as_ref().map(|c| (c.0, Instant::now()));
    }

    /// 本机剪贴板换成了不共用的内容。还在路上的远程内容作废。
    pub fn touch(&self) {
        let mut s = self.lock();
        if s.on {
            s.latest = new_id();
            s.mine = true;
            s.own = None;
        }
    }

    /// 本机剪贴板变了。
    pub fn local(self: &Arc<Self>, raw: Raw) {
        if raw.blobs.is_empty() && raw.files.is_empty() {
            return self.touch();
        }
        // 刚放上的内容又回来了。隔久了再复制同样的内容，按新的复制处理
        let now = {
            let s = self.lock();
            let fresh = s.since.is_some_and(|t| t.elapsed() < Duration::from_secs(5));
            s.current.clone().filter(|(i, _)| fresh && *i == s.latest)
        };
        // 比对要解压，不能占着锁：键鼠钩子也要用它
        if now.is_some_and(|(_, c)| c.echoes(&raw)) {
            return;
        }
        let id = {
            let mut s = self.lock();
            if !s.on {
                return;
            }
            s.latest = new_id();
            s.mine = true;
            s.own = None;
            // 兜底：万一别的同步软件和我们互相触发，也不会无休止地来回传
            let now = Instant::now();
            s.times.retain(|t| now - *t < Duration::from_secs(10));
            if s.times.len() >= 12 {
                drop(s);
                return self.note(tr("复制得太频繁，已暂停几秒。可能有其他软件也在同步剪贴板").into());
            }
            s.times.push_back(now);
            s.latest
        };
        self.set_status(None, None);
        let hub = self.clone();
        // 压缩和展开文件夹可能较慢，不占用剪贴板线程
        // 普通程序能把任何路径放上剪贴板，不能替它读管理员才能读的文件。没有文件时不需要身份
        let door = self.door.clone().filter(|_| !raw.files.is_empty());
        spawn(move || match Content::local_as(raw, door) {
            Ok(c) => {
                hub.commit(id, Arc::new(c), None);
            }
            Err(e) if hub.is_latest(id) => hub.note(tf!("没有共用这次复制：{e}", e)),
            Err(_) => {}
        });
    }

    /// 内容已就绪：若仍是最新，就记下并通告其他电脑。
    fn commit(&self, id: u64, c: Arc<Content>, from: Option<&str>) -> bool {
        let mut s = self.lock();
        if !s.on || s.latest != id {
            return false;
        }
        s.current = Some((id, c.clone()));
        s.since = Some(Instant::now());
        s.mine = from.is_none();
        // 旧内容只为“还在粘贴的文件”保留，图片等大块数据不留
        let n = s.recent.len();
        let mut i = 0;
        s.recent.retain(|(old, c, used)| {
            i += 1;
            *old != id && !c.meta.files.is_empty() && (i + 3 > n || used.elapsed() < IN_USE)
        });
        s.recent.push_back((id, c, Instant::now()));
        if from.is_none() {
            s.own = Some((id, Instant::now()));
            s.unacked = s.links.values().any(|l| l.up).then_some(id);
        }
        s.seen.push_back(id);
        while s.seen.len() > 64 {
            s.seen.pop_front();
        }
        for (k, l) in &s.links {
            if Some(k.as_str()) != from {
                offer(&s, id, l, false);
            } else {
                // 与通告在同一次加锁内排队，对方据此判断之后的通告更新
                l.send(Msg::Ack { id });
            }
        }
        true
    }

    /// 收到通告。
    fn incoming(self: &Arc<Self>, key: &str, link: &Arc<Link>, id: u64, meta: u32, again: bool) {
        {
            let mut s = self.lock();
            if !s.on {
                return;
            }
            if s.latest == id && s.current.as_ref().is_some_and(|(i, _)| *i == id) {
                // 已经有了，只是上次的确认没送到
                return link.send(Msg::Ack { id });
            }
            // - 本机的复制还没得到主控确认，说明主控的这条通告比它旧
            // - 主控补发的旧内容，不能盖掉用户自己复制的。编号相同说明上次没传完，可以接着收
            if link.up && (s.unacked.is_some() || (again && s.mine && s.latest != id)) {
                return;
            }
            if !link.up && again && s.seen.contains(&id) {
                // 早已收过，之后又有更新的复制，只是对方没等到确认
                return refuse(&s, id, link);
            }
            // 正常不会有这么多：新通告会让旧的停下，本机复制也有频率限制
            if meta as usize > MAX_META || link.fetching.load(SeqCst) >= 64 {
                return refuse(&s, id, link);
            }
            link.fetching.fetch_add(1, SeqCst);
            s.latest = id;
        }
        let (hub, link, key) = (self.clone(), link.clone(), key.to_string());
        spawn(move || {
            let r = hub.fetch(&key, &link, id, meta);
            link.fetching.fetch_sub(1, SeqCst);
            let Err(e) = r else { return };
            refuse(&hub.lock(), id, &link);
            if hub.is_latest(id) {
                hub.set_status(None, Some(tf!("没有收到复制的内容：{e}", e)));
            }
        });
    }

    fn pull(&self, link: &Link, id: u64, item: Item, size: u32, alive: &dyn Fn() -> bool, step: &mut dyn FnMut(u64)) -> io::Result<Vec<u8>> {
        let mut v = Vec::new();
        link.pull(id, parts(item, size as u64), alive, &mut |_, b| {
            step(b.len() as u64);
            v.extend_from_slice(&b);
            Ok(())
        })?;
        Ok(v)
    }

    fn fetch(self: &Arc<Self>, key: &str, link: &Arc<Link>, id: u64, meta: u32) -> io::Result<()> {
        let c = self.pull_content(link, id, meta, &|| self.is_latest(id))?;
        if !self.commit(id, c.clone(), Some(key)) {
            return Err(err(tr("已有新的复制")));
        }
        self.set_status(None, None);
        let Some(board) = self.board.get() else { return Ok(()) };
        board.show(c.clone(), self.fresh(id));
        if !c.meta.files.is_empty() && self.fits(&c) {
            // 清单已经收好，对方也已得到确认。文件没传完不影响剪贴板的先后，粘贴时还会再取
            match self.prefetch(&c, &|| self.is_latest(id)) {
                Ok(files) => {
                    self.lock().placed = files.clone();
                    self.set_status(None, None);
                    board.paths(c, files, self.fresh(id));
                }
                Err(e) if self.is_latest(id) => self.set_status(None, Some(tf!("复制的文件没有传完：{e}", e))),
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// 取清单和全部非文件内容。
    fn pull_content(&self, link: &Arc<Link>, id: u64, meta: u32, alive: &dyn Fn() -> bool) -> io::Result<Arc<Content>> {
        let bytes = self.pull(link, id, Item::Meta, meta, alive, &mut |_| {})?;
        let meta: Meta = postcard::from_bytes(&bytes).map_err(|e| err(e.to_string()))?;
        if !meta.valid() {
            return Err(err(tr("清单无效")));
        }
        let mut meter = Meter::new(self, tr("剪贴板内容").into(), meta.blobs.iter().map(|b| b.packed as u64).sum());
        let mut blobs = Vec::new();
        for (i, b) in meta.blobs.iter().enumerate() {
            blobs.push(self.pull(link, id, Item::Blob(i as u32), b.packed, alive, &mut |n| meter.add(n))?);
        }
        Ok(Arc::new(Content::new(meta, blobs, Files::Remote(link.clone(), id))?))
    }

    // ---- 跨屏拖动 ----

    fn set_drag(&self, id: u64, slot: Slot) {
        let mut s = self.lock();
        // 重置或功能关闭后才到的结果不要
        let Some(d) = s.drags.iter_mut().find(|d| d.0 == id) else { return };
        d.1 = slot;
    }

    fn add_drag(&self, id: u64) -> bool {
        let mut s = self.lock();
        // 上次失败的可以重来
        s.drags.retain(|d| d.0 != id || !matches!(d.1, Slot::Failed));
        if !s.on || s.drags.iter().any(|d| d.0 == id) {
            return false;
        }
        // 只多留一份，给刚放下、对方还没取完的；正在传的文件一直留到传完
        let n = s.drags.len();
        let mut i = 0;
        s.drags.retain(|(_, slot, used)| {
            i += 1;
            i == n || matches!(slot, Slot::Ready(c) if !c.meta.files.is_empty() && (i + 3 > n || used.elapsed() < IN_USE))
        });
        s.drags.push_back((id, Slot::Pending, Instant::now()));
        true
    }

    fn finish_drag(&self, id: u64, r: io::Result<Arc<Content>>) {
        match r {
            Ok(c) => {
                self.set_status(None, None);
                self.set_drag(id, Slot::Ready(c));
            }
            Err(e) => {
                self.set_drag(id, Slot::Failed);
                self.set_status(None, Some(tf!("拖动的内容没有送到：{e}", e)));
            }
        }
    }

    /// 登记从本机拖出去的内容，立即返回编号，内容在后台准备。
    pub fn publish_drag(self: &Arc<Self>, raw: Raw) -> Option<u64> {
        let door = self.door_for(&raw);
        self.publish_drag_as(raw, door)
    }

    /// 同上，用 `door` 的身份读文件。
    pub fn publish_drag_as(self: &Arc<Self>, raw: Raw, door: Option<Door>) -> Option<u64> {
        let id = new_id();
        if !self.add_drag(id) {
            return None;
        }
        let hub = self.clone();
        spawn(move || {
            let r = Content::local_as(raw, door).map(Arc::new);
            hub.finish_drag(id, r);
        });
        Some(id)
    }

    /// 从 `key` 那台取拖动的内容。已经有的（例如拖回原来的电脑）不重复取。
    pub fn pull_drag(self: &Arc<Self>, key: &str, id: u64) {
        if !self.add_drag(id) {
            return;
        }
        let link = self.lock().links.get(key).cloned();
        let hub = self.clone();
        spawn(move || {
            let r = link.ok_or_else(|| err(tr("剪贴板连接没有建立"))).and_then(|l| {
                // 对方可能还在准备，第一次请求会等到准备好
                let mut tries = 0;
                let head = loop {
                    let t = Instant::now();
                    match l.get(id, Item::Meta, 0, CHUNK) {
                        // 等到超时才失败，说明对方还在从来源电脑取，接着等
                        Err(_) if t.elapsed() > IDLE / 2 && tries < 6 && hub.on() => tries += 1,
                        r => break r?,
                    }
                };
                let mut size = head.len();
                while size > 0 && size % CHUNK as usize == 0 && size <= MAX_META {
                    let n = l.get(id, Item::Meta, size as u64, CHUNK)?.len();
                    size += n;
                    if n == 0 {
                        break;
                    }
                }
                if size == 0 || size > MAX_META {
                    return Err(err(tr("清单无效")));
                }
                hub.pull_content(&l, id, size as u32, &|| hub.on())
            });
            hub.finish_drag(id, r);
        });
    }

    /// 等到内容就绪，最多等 `wait`。`alive` 返回 false 时放弃。
    pub fn drag_content(&self, id: u64, wait: Duration, alive: &dyn Fn() -> bool) -> io::Result<Arc<Content>> {
        let end = Instant::now() + wait;
        loop {
            let slot = self.lock().drags.iter_mut().find(|d| d.0 == id).map(|d| {
                d.2 = Instant::now();
                d.1.clone()
            });
            match slot {
                Some(Slot::Ready(c)) => return Ok(c),
                Some(Slot::Pending) if alive() && Instant::now() < end => std::thread::sleep(Duration::from_millis(3)),
                _ => return Err(err(tr("内容没有就绪"))),
            }
        }
    }

    /// 那台电脑的共用功能是否连着。
    pub fn linked(&self, key: &str) -> bool {
        self.lock().links.contains_key(key)
    }

    /// 把文件传到临时目录，返回最外层的路径。
    fn prefetch(self: &Arc<Self>, c: &Content, alive: &dyn Fn() -> bool) -> io::Result<Vec<PathBuf>> {
        let (root, top) = self.prepare(c)?;
        self.fill(c, &root, alive).map(|_| top)
    }

    /// 能不能自动传好：不太大，放到临时目录后路径不会长得让别的软件打不开，并且现在能写那里。
    pub fn fits(&self, c: &Content) -> bool {
        let base = self.dir.as_os_str().len() + 18;
        c.small() && c.meta.files.iter().all(|f| base + f.path.encode_utf16().count() < 259) && through(&self.door, || Ok(())).is_ok()
    }

    /// 先建好全部目录和空文件，路径立即可用。返回 (目录, 最外层路径)。
    pub fn prepare(&self, c: &Content) -> io::Result<(PathBuf, Vec<PathBuf>)> {
        let keep = {
            let s = self.lock();
            let mut v = s.placed.clone();
            v.extend(s.recent.iter().filter_map(|r| r.1.own_paths()).flatten());
            v.extend(s.drags.iter().filter_map(|d| if let Slot::Ready(c) = &d.1 { c.own_paths() } else { None }).flatten());
            v
        };
        clean_as(&self.door, &self.dir, &keep);
        let root = self.dir.join(new_dir_name());
        let r = through(&self.door, || self.layout(c, &root));
        if r.is_err() {
            let _ = through(&self.door, || fs::remove_dir_all(&root));
        }
        r.map(|top| (root, top))
    }

    fn layout(&self, c: &Content, root: &Path) -> io::Result<Vec<PathBuf>> {
        let mut top = Vec::new();
        for f in &c.meta.files {
            let to = root.join(&f.path);
            if !f.path.contains('\\') {
                top.push(to.clone());
            }
            if f.dir {
                fs::create_dir_all(&to)?;
            } else {
                fs::create_dir_all(to.parent().unwrap_or(root))?;
                fs::OpenOptions::new().write(true).create_new(true).open(&to)?;
            }
        }
        Ok(top)
    }

    /// 传输文件内容。失败时删掉整个目录，不留下残缺的文件。
    pub fn fill(self: &Arc<Self>, c: &Content, root: &Path, alive: &dyn Fn() -> bool) -> io::Result<()> {
        let r = self.download(c, root, alive);
        if r.is_err() {
            // 只会是 prepare 刚建的目录
            let _ = through(&self.door, || fs::remove_dir_all(root));
        }
        r
    }

    fn download(self: &Arc<Self>, c: &Content, root: &Path, alive: &dyn Fn() -> bool) -> io::Result<()> {
        let first = c.meta.files[0].path.clone();
        let mut meter = Meter::new(self, first, c.meta.file_bytes());
        let files = &c.meta.files;
        // 权限在打开时核对，之后写入用的是同一个句柄，不必再换身份。
        // 万一打开的是别的程序的管道，只让它知道我们是谁，不能借用我们的身份
        let open = |i: usize| through(&self.door, || fs::OpenOptions::new().write(true).security_qos_flags(SECURITY_IDENTIFICATION).open(root.join(&files[i].path)));
        let stamp = |i: usize, out: &fs::File| {
            // 1601 → 1970
            let unix = Duration::from_nanos(files[i].mtime.saturating_sub(116_444_736_000_000_000).saturating_mul(100));
            let _ = out.set_modified(SystemTime::UNIX_EPOCH + unix);
        };
        for (i, _) in files.iter().enumerate().filter(|(_, f)| !f.dir && f.size == 0) {
            stamp(i, &open(i)?);
        }
        let mut cur: Option<(usize, fs::File)> = None;
        let mut write = |(item, at, _): Part, b: Vec<u8>| {
            let Item::File(i) = item else { return Ok(()) };
            let i = i as usize;
            if cur.as_ref().is_none_or(|(n, _)| *n != i) {
                cur = Some((i, open(i)?));
            }
            let out = &cur.as_ref().unwrap().1;
            let mut n = 0;
            while n < b.len() {
                n += out.seek_write(&b[n..], at + n as u64)?;
            }
            if at + b.len() as u64 == files[i].size {
                stamp(i, out);
            }
            meter.add(b.len() as u64);
            Ok(())
        };
        let mut all = files.iter().enumerate().filter(|(_, f)| !f.dir).flat_map(|(i, f)| parts(Item::File(i as u32), f.size));
        match &c.files {
            Files::Remote(link, id) => link.pull(*id, all, alive, &mut write)?,
            Files::Local(..) | Files::Main(_) => all.try_for_each(|p| write(p, c.read(p.0, p.1, p.2)?))?,
        }
        // 封条放在目录外面，免得被当成收到的文件
        through(&self.door, || fs::write(seal_path(root), seal(root)))
    }
}

/// 向一条连接通告当前内容。
fn offer(s: &State, id: u64, link: &Link, again: bool) {
    if let Some((_, c)) = s.current.as_ref().filter(|(i, _)| *i == id) {
        link.send(Msg::Offer { id, meta: c.packed_meta.len() as u32, again });
    }
}

/// 不收这次复制。必须答复，否则对方会一直忽略后来的通告；它忽略过的由主控重发。
fn refuse(s: &State, id: u64, link: &Link) {
    link.send(Msg::Ack { id });
    if !link.up && s.current.as_ref().is_some_and(|(i, _)| *i == s.latest) {
        offer(s, s.latest, link, false);
    }
}

/// 传输目录下的子目录名，`clean` 只认这种名字。
pub fn new_dir_name() -> String {
    format!("{:016x}", new_id())
}

fn new_id() -> u64 {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("系统随机数不可用");
    u64::from_le_bytes(b).max(1)
}

/// 进度。很快完成的不显示，也不频繁刷新界面。
struct Meter<'a> {
    hub: &'a Hub,
    p: Progress,
    next: Instant,
}

impl<'a> Meter<'a> {
    fn new(hub: &'a Hub, name: String, total: u64) -> Self {
        Meter { hub, p: Progress { name, done: 0, total }, next: Instant::now() + Duration::from_millis(400) }
    }
    fn add(&mut self, n: u64) {
        self.p.done += n;
        if Instant::now() >= self.next {
            self.next = Instant::now() + Duration::from_millis(200);
            self.hub.set_status(Some(self.p.clone()), None);
        }
    }
}

/// 清理改名前留下的临时副本，规则与现在的相同。换不成身份时返回 false，没有清理。
pub fn clean_old(door: &Option<Door>) -> bool {
    clean_as(door, &std::env::temp_dir().join("MyComputer").join("received"), &[])
}

/// 用 `door` 的身份清理。换不成身份时这次不清理。
fn clean_as(door: &Option<Door>, dir: &Path, keep: &[PathBuf]) -> bool {
    let done = through(door, || {
        clean(dir, keep);
        Ok(())
    });
    done.is_ok()
}

/// 清理以前传好的文件：一天内的保留；超过 20 次的只保留 10 分钟。用户改过的永不删除。
/// 只动本软件建的目录（16 位十六进制名），并跳过包含 `keep` 的。
fn clean(dir: &Path, keep: &[PathBuf]) {
    let ours = |n: &str| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit());
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let (p, name) = (e.path(), e.file_name());
        let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
        match name.to_str().and_then(|n| n.split_once('.')) {
            // 上次没删完的
            Some((n, "del")) if ours(n) && is_dir => {
                let _ = fs::remove_dir_all(p);
            }
            // 目录已经不在了的封条
            Some((n, "seal")) if ours(n) && !is_dir && !dir.join(n).exists() => {
                let _ = fs::remove_file(p);
            }
            _ => {}
        }
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut v: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| e.file_name().to_str().is_some_and(ours))
        .filter(|e| !keep.iter().any(|k| k.starts_with(e.path())))
        .filter_map(|e| Some((e.metadata().ok()?.created().ok()?, e.path())))
        .collect();
    v.sort_by_key(|x| std::cmp::Reverse(x.0));
    for (i, (t, p)) in v.into_iter().enumerate() {
        let age = Duration::from_secs(if i < 20 { 24 * 3600 } else { 600 });
        if t.elapsed().is_ok_and(|e| e > age) && !edited(&p) {
            // 先改名：里面有文件正被打开时会失败，整个留下，不会只删一半
            let gone = p.with_extension("del");
            if fs::rename(&p, &gone).is_ok() {
                let _ = fs::remove_file(seal_path(&p));
                let _ = fs::remove_dir_all(gone);
            }
        }
    }
}

/// 用户是否直接在收到的文件上做过修改。传好时盖上了封条，之后有任何增减改动都算。
fn edited(root: &Path) -> bool {
    match fs::read(seal_path(root)) {
        Ok(s) => seal(root) != s,
        // 封条在但读不出来，按改过处理
        Err(e) if e.kind() != io::ErrorKind::NotFound => true,
        // 没传完的残留
        Err(_) => fs::read_dir(root).is_ok_and(|mut d| d.next().is_some()) && !unfinished(root),
    }
}

fn seal_path(root: &Path) -> PathBuf {
    root.with_extension("seal")
}

/// 传输中途退出时，文件的修改时间不会晚于目录建立后很久。
fn unfinished(root: &Path) -> bool {
    let made = fs::metadata(root).and_then(|m| m.created()).unwrap_or(SystemTime::UNIX_EPOCH);
    !newer(root, made + Duration::from_secs(900))
}

fn newer(dir: &Path, than: SystemTime) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().any(|e| match e.file_type() {
        Ok(t) if t.is_dir() => newer(&e.path(), than),
        _ => e.metadata().and_then(|m| m.modified()).is_ok_and(|m| m > than),
    })
}

/// 目录里全部文件的名字、大小和修改时间。
fn seal(root: &Path) -> Vec<u8> {
    fn add(dir: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                add(&e.path(), out);
            } else {
                out.push(format!("{}|{}|{}", e.path().display(), m.len(), m.last_write_time()));
            }
        }
    }
    let mut v = Vec::new();
    add(root, &mut v);
    v.sort();
    v.join("\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::FileTimesExt;

    #[test]
    fn paths_cannot_escape() {
        for ok in ["a.txt", "文件夹\\报告 (1).docx", "a\\b\\c", ".gitignore", "com.txt", "COM10"] {
            assert!(safe_path(ok), "{ok}");
        }
        let long = "x".repeat(260);
        for bad in [
            "", "..", ".", "..\\a", "a\\..\\b", "\\a", "C:\\a", "C:a", "a/b", "a\\\\b", "a\\", "a.", "a ", "a:b", "nul", "NUL.txt",
            "a\\con", "com1.log", "a\u{0}b", "a\nb", "a*", &long,
        ] {
            assert!(!safe_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn hostile_meta_rejected() {
        let f = |p: &str, size| FileMeta { path: p.into(), size, mtime: 0, dir: false };
        let b = |n: &str, size, packed| BlobMeta { format: Format::Named(n.into()), size, packed, image: false };
        assert!(Meta { blobs: vec![b("HTML Format", 100, 50)], files: vec![f("a", 1), f("b", 2)] }.valid());
        assert!(!Meta { blobs: vec![], files: vec![f("a", 1), f("A", 2)] }.valid(), "重名");
        assert!(!Meta { blobs: vec![], files: vec![f("a", u64::MAX), f("b", 2)] }.valid(), "溢出");
        assert!(!Meta { blobs: vec![b("x", 200 << 20, 1)], files: vec![] }.valid(), "解压炸弹");
        assert!(!Meta { blobs: vec![b("x", 1, 1000)], files: vec![] }.valid());
        assert!(!Meta { blobs: vec![b("Ole Private Data", 1, 1)], files: vec![] }.valid());
        assert!(!Meta { blobs: vec![BlobMeta { format: Format::Std(2), size: 1, packed: 1, image: false }], files: vec![] }.valid(), "位图句柄");
    }

    fn text(s: &str) -> Raw {
        let b = s.encode_utf16().chain(Some(0)).flat_map(|c| c.to_le_bytes()).collect();
        Raw { blobs: vec![(Format::Std(cf::UNICODETEXT), b)], files: vec![] }
    }

    #[test]
    fn echo_detection() {
        let mut rich = text("你好");
        rich.blobs.push((Format::Named("HTML Format".into()), b"<b>x</b>".to_vec()));
        let c = Content::local(rich.clone()).unwrap();
        assert!(c.echoes(&text("你好")), "远程软件只带回纯文字");
        assert!(c.echoes(&rich));
        assert!(!c.echoes(&text("你好2")));
        let plain = Content::local(text("你好")).unwrap();
        assert!(!plain.echoes(&rich), "多了格式，是新的复制");
    }

    #[test]
    fn cleaning_spares_edited_files() {
        let d = std::env::temp_dir().join(format!("mc-clean-{:x}", new_id()));
        let hub = Hub::new(true, d.clone(), || {});
        let src = d.join("源");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.docx"), b"old").unwrap();
        let c = Content::local(Raw { blobs: vec![], files: vec![src.join("a.docx")] }).unwrap();
        let mut roots = Vec::new();
        for _ in 0..3 {
            let (root, _) = hub.prepare(&c).unwrap();
            hub.fill(&c, &root, &|| true).unwrap();
            roots.push(root);
        }
        fs::write(roots[0].join("a.docx"), b"edited").unwrap();
        fs::write(roots[1].join("~$new.tmp"), b"x").unwrap();
        // 目录建立时间改成 25 小时前
        for r in &roots {
            let f = fs::OpenOptions::new().access_mode(0x100).custom_flags(0x0200_0000).open(r).unwrap();
            let old = SystemTime::now() - Duration::from_secs(25 * 3600);
            f.set_times(fs::FileTimes::new().set_created(old)).unwrap();
        }
        clean(&d, &[roots[2].join("a.docx")]);
        assert!(roots[2].exists(), "还在剪贴板上的不能删");
        let open = fs::File::open(roots[2].join("a.docx")).unwrap();
        clean(&d, &[]);
        assert!(roots[2].join("a.docx").exists() && seal_path(&roots[2]).exists(), "正被打开的不能删，封条也要留着");
        drop(open);
        clean(&d, &[]);
        assert_eq!(roots.iter().map(|r| r.exists()).collect::<Vec<_>>(), [true, true, false]);
        assert!(src.exists(), "别的目录不能动");
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn walk_folder() {
        let d = std::env::temp_dir().join(format!("mc-walk-{:x}", new_id()));
        fs::create_dir_all(d.join("夹\\空")).unwrap();
        fs::write(d.join("夹\\a.txt"), b"hello").unwrap();
        let c = Content::local(Raw { blobs: vec![], files: vec![d.join("夹")] }).unwrap();
        let mut names: Vec<_> = c.meta.files.iter().map(|f| (f.path.as_str(), f.dir, f.size)).collect();
        names.sort();
        assert_eq!(names, [("夹", true, 0), ("夹\\a.txt", false, 5), ("夹\\空", true, 0)]);
        let i = c.meta.files.iter().position(|f| !f.dir).unwrap() as u32;
        assert_eq!(c.read(Item::File(i), 1, 3).unwrap(), b"ell");
        assert_eq!(c.read(Item::File(i), 5, 3).unwrap(), b"");
        fs::write(d.join("夹\\a.txt"), b"x").unwrap();
        assert!(c.read(Item::File(i), 0, 5).is_err(), "传输中变短要报错，不能悄悄截断");
        assert!(Content::local(Raw { blobs: vec![], files: vec!["C:\\".into()] }).is_err());
        fs::remove_dir_all(d).unwrap();
    }
}
