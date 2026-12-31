//! 配置文件：%APPDATA%\JoyPass\config.json

use crate::clip::{through, Door};
use crate::layout::Layout;
use crate::net::normalize_code;
use crate::win::helper::own_door;
use serde::{Deserialize, Serialize};
use std::io::{Error, ErrorKind, Result, Write};
use std::path::{Path, PathBuf};

/// 带编号的 .bad 备份最多留几份。没有编号的那份最早，一直留着。
const BACKUPS: usize = 4;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum Role {
    Host,
    Client,
}

/// 界面深浅色。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
pub enum Look {
    #[default]
    System,
    Light,
    Dark,
}

/// 要告诉用户的设置问题，多数是没能保存。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// 原来的设置文件读不到
    Unread,
    /// 原来的设置没能另存一份
    NoCopy,
    /// 启动时没有设置文件，后来又出现了
    Appeared,
    /// 普通的保存失败，下次保存还会再试。前面几种在本次运行中都不再保存
    Save,
    /// 有内容读不懂，已改用默认值；`file` 是原文件的备份。照常保存
    Reset,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub kind: Kind,
    /// 出问题的设置文件；`Reset` 时是原文件的备份
    pub file: PathBuf,
    /// Windows 错误码
    pub code: i32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    pub id: String,
    pub role: Option<Role>,
    /// 作为主控时自己的配对码
    pub host_code: String,
    /// 作为被控时，用户输入的主控配对码
    pub client_code: String,
    /// 被控手动指定的主控地址，空 = 自动查找
    pub host_addr: String,
    pub layout: Layout,
    /// 共用剪贴板
    pub clipboard: bool,
    pub look: Look,
    pub lang: crate::lang::Lang,
    /// 手动启动时申请管理员权限
    pub admin: bool,
    /// 看屏幕切换
    #[serde(deserialize_with = "read_gaze")]
    pub gaze: crate::gaze::Gaze,
    /// 设置没有保存，要告诉用户。每次保存后更新
    #[serde(skip)]
    pub problem: Option<Problem>,
    /// `Reset` 的提示被保存失败盖住时放在这里，保存成功后再显示
    #[serde(skip)]
    told: Option<Problem>,
    /// 读的时候没有文件，还没保存过：第一次保存不许盖掉别的文件。
    #[serde(skip)]
    fresh: bool,
}

impl Default for Config {
    fn default() -> Self {
        let mut b = [0u8; 16];
        getrandom::fill(&mut b).expect("系统随机数不可用");
        Config {
            id: b.iter().map(|v| format!("{v:02x}")).collect(),
            role: None,
            host_code: crate::net::new_code(),
            client_code: String::new(),
            host_addr: String::new(),
            layout: Layout::default(),
            clipboard: true,
            look: Look::System,
            lang: Default::default(),
            admin: true,
            gaze: Default::default(),
            problem: None,
            told: None,
            fresh: false,
        }
    }
}

/// 配置和日志所在的文件夹。
pub fn dir() -> PathBuf {
    std::env::var_os("JOYPASS_DIR").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("APPDATA").unwrap_or_else(|| ".".into())).join("JoyPass")
    })
}

/// 把一段文字写进配置文件夹，写不了就写进临时文件夹。返回写到了哪里。
pub fn put_text(name: &str, text: &str) -> Option<PathBuf> {
    put_text_as(&[dir(), std::env::temp_dir()], name, text, own_door())
}

fn put_text_as(dirs: &[PathBuf], name: &str, text: &str, door: &Option<Door>) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(name)).find(|p| {
        let r = through(door, || std::fs::write(p, text));
        r.inspect_err(|e| log::warn!("{name} 写不出来：{e}")).is_ok()
    })
}

/// 0.5 及更早叫 MyComputer。第一次用新名字启动时，把配对码、布局等设置复制过来。
/// 旧文件留着，万一要退回旧版还能用。
fn copy_old(old: &Path, new: &Path) -> Result<()> {
    let (from, to) = (old.join("config.json"), new.join("config.json"));
    // 有 .bad 说明新名字用过，只是设置坏了。这时再搬会把旧身份带回来
    let used = match backups(&to) {
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        r => !r?.is_empty(),
    };
    if used || !gone(&to) {
        return Ok(());
    }
    let Some(text) = read(&from)? else { return Ok(()) };
    std::fs::create_dir_all(new)?;
    // 先写临时文件再改名，不留半个文件
    let tmp = to.with_extension("tmp");
    let r = write(&tmp, &text).and_then(|_| rename_new(&tmp, &to));
    if r.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    r
}

fn path() -> PathBuf {
    dir().join("config.json")
}

impl Config {
    pub fn load() -> Config {
        let p = path();
        if std::env::var_os("JOYPASS_DIR").is_some() {
            return Config::load_as(&p, own_door());
        }
        Config::load_or_move_as(&dir().with_file_name("MyComputer"), &p, own_door())
    }

    /// 需要时先从旧文件夹 `old` 搬设置。搬不过来就不许保存，下次启动再搬。
    /// 普通程序也能改这些文件夹，所以读写都用 `door` 的身份。换不成时当作读不到，也不保存。
    fn load_or_move_as(old: &Path, p: &Path, door: &Option<Door>) -> Config {
        match retry(|| through(door, || copy_old(old, p.parent().unwrap()))) {
            Ok(()) => Config::load_as(p, door),
            Err(e) => {
                log::warn!("旧设置搬不过来，本次不保存设置: {e}");
                let from = old.join("config.json");
                let kind = if through(door, || read(&from)).is_err() { Kind::Unread } else { Kind::NoCopy };
                Config::unsaved(kind, &from, &e)
            }
        }
    }

    fn load_as(p: &Path, door: &Option<Door>) -> Config {
        let text = match retry(|| through(door, || read(p))) {
            Ok(Some(t)) => t,
            Ok(None) => return Config { fresh: true, ..Default::default() },
            Err(e) => {
                log::warn!("配置文件读不到，本次不保存设置: {e}");
                return Config::unsaved(Kind::Unread, p, &e);
            }
        };
        let Some((raw, mut lost)) = Config::parse(&text) else {
            // 保留损坏的文件，方便找回
            return match retry(|| through(door, || keep_bad(p, |to| rename_new(p, to)))) {
                Ok(to) => {
                    log::warn!("配置文件读不懂，已另存，改用默认设置");
                    Config { fresh: true, problem: Some(reset(to)), ..Default::default() }
                }
                Err(e) => {
                    log::warn!("损坏的配置文件无法另存，本次不保存设置: {e}");
                    Config::unsaved(Kind::NoCopy, p, &e)
                }
            };
        };
        let bad_code = |s: &str| !s.is_empty() && normalize_code(s).is_none();
        lost |= bad_code(&raw.host_code) || bad_code(&raw.client_code);
        let machines = raw.layout.machines.len();
        let mut c = raw.checked();
        lost |= c.layout.machines.len() != machines;
        if lost {
            match retry(|| through(door, || back_up(p, &text))) {
                Ok(to) => c.problem = Some(reset(to)),
                Err(e) => {
                    log::warn!("配置有内容读不出来，又无法备份，本次不保存设置: {e}");
                    c.fail(Kind::NoCopy, p, &e);
                }
            }
        }
        c
    }

    /// 默认设置，但不许存盘，免得盖掉磁盘上的原文件。
    fn unsaved(kind: Kind, file: &Path, e: &Error) -> Config {
        let mut c = Config::default();
        c.fail(kind, file, e);
        c
    }

    fn fail(&mut self, kind: Kind, file: &Path, e: &Error) {
        const ACCESS_DENIED: i32 = 5;
        self.problem = Some(Problem { kind, file: file.into(), code: e.raw_os_error().unwrap_or(ACCESS_DENIED) });
    }

    /// 读不懂的字段各自用默认值，不连累别的字段；布局里读不懂的电脑只丢那一台。
    /// 第二个值表示有没有丢东西。整体不是 JSON 对象时返回 None。
    fn parse(text: &[u8]) -> Option<(Config, bool)> {
        use serde_json::{from_value, Map, Value};
        // 有些编辑器会在开头加 BOM
        let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text);
        let mut map: Map<String, Value> = serde_json::from_slice(text).ok()?;
        let mut lost = false;
        if let Some(ms) = map.get_mut("layout").and_then(|l| l.get_mut("machines")).and_then(Value::as_array_mut) {
            let n = ms.len();
            ms.retain(|m| from_value::<crate::layout::Machine>(m.clone()).is_ok());
            if ms.len() < n {
                log::warn!("配置里的 layout 有 {} 台电脑读不出来，已去掉", n - ms.len());
                lost = true;
            }
        }
        // 方向也一样：坏一条只丢一条，开关和别的方向留着
        if let Some(ds) = map.get_mut("gaze").and_then(|g| g.get_mut("dirs")).and_then(Value::as_array_mut) {
            let n = ds.len();
            ds.retain(|d| from_value::<crate::gaze::Dir>(d.clone()).is_ok());
            if ds.len() < n {
                log::warn!("配置里有 {} 条看屏幕的方向读不出来，已去掉", n - ds.len());
                lost = true;
            }
        }
        map.retain(|k, v| {
            // 每次只放一个字段，看它自己能不能读。gaze 读不出来时不报错，要单独看
            let ok = if k == "gaze" {
                from_value::<crate::gaze::Gaze>(v.clone()).is_ok()
            } else {
                from_value::<Config>(Value::Object(Map::from_iter([(k.clone(), v.clone())]))).is_ok()
            };
            if !ok {
                log::warn!("配置里的 {k} 读不出来，用默认值");
                lost = true;
            }
            ok
        });
        Some((from_value(Value::Object(map)).ok()?, lost))
    }

    /// 文件可能被手工改过，非法内容换成默认值。
    fn checked(mut self) -> Config {
        self.host_code = normalize_code(&self.host_code).unwrap_or_else(crate::net::new_code);
        self.client_code = normalize_code(&self.client_code).unwrap_or_default();
        let ok = |m: &crate::layout::Machine| {
            crate::protocol::valid_monitors(&m.monitors) && m.ox.is_finite() && m.oy.is_finite()
        };
        self.layout.machines.retain(ok);
        let ids = protected_ids(&self);
        self.gaze = std::mem::take(&mut self.gaze).checked(&ids);
        self
    }

    /// 存盘用的文本。写之前把 `gaze` 修好：NaN 会存成 null，下次读不出来。
    fn to_text(&self) -> serde_json::Result<Vec<u8>> {
        let mut c = self.clone();
        c.gaze = std::mem::take(&mut c.gaze).checked(&protected_ids(&self));
        serde_json::to_vec_pretty(&c)
    }

    /// 先写临时文件再替换，断电也不会留下半个配置。
    /// 结果记在 `problem` 里，界面会显示。
    pub fn save(&mut self) {
        if let Err(e) = self.save_as(&path(), own_door()) {
            log::warn!("设置保存失败: {e}");
        }
    }

    fn save_as(&mut self, p: &Path, door: &Option<Door>) -> Result<()> {
        if let Some(b) = self.problem.as_ref().filter(|b| !matches!(b.kind, Kind::Save | Kind::Reset)) {
            return Err(Error::from_raw_os_error(b.code));
        }
        let r = self.write_as(p, door);
        match &r {
            // “已改用默认值”要一直显示到重启：启动后马上就会存一次
            Ok(()) if self.problem.as_ref().is_some_and(|b| b.kind == Kind::Reset) => {}
            Ok(()) => self.problem = self.told.take(),
            // 原来的文件又出现了，以它为准
            Err(e) if self.fresh && e.kind() == ErrorKind::AlreadyExists => self.fail(Kind::Appeared, p, e),
            Err(e) => {
                if self.problem.as_ref().is_some_and(|b| b.kind == Kind::Reset) {
                    self.told = self.problem.take();
                }
                self.fail(Kind::Save, p, e)
            }
        }
        r
    }

    fn write_as(&mut self, p: &Path, door: &Option<Door>) -> Result<()> {
        let (text, fresh, tmp) = (self.to_text()?, self.fresh, p.with_extension("tmp"));
        through(door, || {
            std::fs::create_dir_all(p.parent().unwrap())?;
            write(&tmp, &text)?;
            if !fresh {
                return std::fs::rename(&tmp, p);
            }
            rename_new(&tmp, p).inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })
        })?;
        self.fresh = false;
        Ok(())
    }
}

/// 杀毒、备份软件可能短暂占用文件，所以失败后多试几次，最多等约半秒。
fn retry<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    for _ in 0..10 {
        if let Ok(v) = f() {
            return Ok(v);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    f()
}

/// None = 确实没有这个文件。文件夹所在的地方不可用时是错误，不能当成没有文件。
fn read(p: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(p) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let p = std::path::absolute(p)?;
            let dir = p.parent().unwrap();
            let up = dir.parent().is_some_and(|d| d.is_dir());
            if gone(&p) && (dir.is_dir() || gone(dir) && up) { Ok(None) } else { Err(e) }
        }
        r => r.map(Some),
    }
}

fn gone(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

fn write(p: &Path, text: &[u8]) -> Result<()> {
    let mut f = std::fs::File::create(p)?;
    f.write_all(text)?;
    f.sync_all()
}

/// 改名，目标已存在就失败。标准库的 rename 会直接盖掉目标。
fn rename_new(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
    let wide = |p: &Path| p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let (from, to) = (wide(from), wide(to));
    // 两个指针都指向以 0 结尾的文字，调用期间一直有效
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

/// `p` 旁边的 .bad 备份，从旧到新：config.bad 是 0 号，之后是 config.1.bad、config.2.bad……
fn backups(p: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(p.parent().unwrap())? {
        let f = e?.path();
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let no = match name.strip_prefix("config.").and_then(|n| n.strip_suffix("bad")) {
            Some("") => Some(0),
            Some(n) => n.strip_suffix('.').and_then(|n| n.parse::<u32>().ok()).map(u64::from),
            None => None,
        };
        v.extend(no.map(|n| (n, f)));
    }
    v.sort();
    Ok(v)
}

/// 有内容读不懂、已改用默认值的提示。`to` 是原文件的备份。
fn reset(to: PathBuf) -> Problem {
    Problem { kind: Kind::Reset, file: to, code: 0 }
}

/// 用 `put` 在新的编号下放一份备份，再删掉多余的旧备份。返回备份的位置。
fn keep_bad(p: &Path, put: impl Fn(&Path) -> Result<()>) -> Result<PathBuf> {
    let old = backups(p)?;
    let to = match old.last() {
        None => p.with_extension("bad"),
        Some((n, _)) => p.with_extension(format!("{}.bad", n + 1)),
    };
    put(&to)?;
    let numbered: Vec<_> = old.iter().filter(|b| b.0 > 0).collect();
    for (_, f) in numbered.iter().take((numbered.len() + 1).saturating_sub(BACKUPS)) {
        let _ = std::fs::remove_file(f);
    }
    Ok(to)
}

/// 把读到的原文另存一份。已有同样内容的备份就不再存，免得反复启动把旧备份挤掉。
fn back_up(p: &Path, text: &[u8]) -> Result<PathBuf> {
    if let Some((_, f)) = backups(p)?.into_iter().find(|(_, f)| std::fs::read(f).is_ok_and(|t| t == text)) {
        return Ok(f);
    }
    keep_bad(p, |to| {
        let tmp = p.with_extension("tmp");
        write(&tmp, text).and_then(|_| rename_new(&tmp, to))
    })
}

/// 只读出界面语言，不改动任何文件。读不到就跟随系统。
pub fn saved_lang() -> crate::lang::Lang {
    lang_from(&path(), own_door())
}

/// 只读出“以管理员身份运行”，不改动任何文件。读不到就是默认的打开。
pub fn saved_admin() -> bool {
    admin_from(&path(), own_door())
}

fn admin_from(p: &Path, door: &Option<Door>) -> bool {
    retry(|| through(door, || read(p))).ok().flatten().and_then(|t| Config::parse(&t)).is_none_or(|(c, _)| c.admin)
}

fn lang_from(p: &Path, door: &Option<Door>) -> crate::lang::Lang {
    through(door, || read(p)).ok().flatten().and_then(|t| Config::parse(&t)).map(|(c, _)| c.lang).unwrap_or_default()
}

/// 布局里的电脑编号。
fn machine_ids(layout: &Layout) -> Vec<String> {
    layout.machines.iter().map(|m| m.id.clone()).collect()
}

/// `gaze` 里受保护的电脑编号：布局里的，加上本机。
fn protected_ids(c: &Config) -> Vec<String> {
    let mut ids = machine_ids(&c.layout);
    ids.push(c.id.clone());
    ids
}

/// `gaze` 自己坏掉不连累整份配置：读不出来就用默认值。
fn read_gaze<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<crate::gaze::Gaze, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(v).unwrap_or_else(|_| {
        log::warn!("配置里的 gaze 读不出来，用默认值");
        crate::gaze::Gaze::default()
    }))
}

pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| crate::lang::tr("未命名电脑").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::helper::tests::{junction, low, Place};

    /// 不换身份的写法，多数测试用
    impl Config {
        fn load_from(p: &Path) -> Config {
            Config::load_as(p, &None)
        }
        fn load_or_move(old: &Path, p: &Path) -> Config {
            Config::load_or_move_as(old, p, &None)
        }
        fn save_to(&mut self, p: &Path) -> Result<()> {
            self.save_as(p, &None)
        }
    }

    /// 普通程序把设置文件夹换成指向受保护目录的联接。
    #[test]
    fn a_junction_cannot_redirect_saving() {
        for door in [None, Some(low())] {
            let p = Place::new();
            let guarded = door.is_some();
            junction(&p.at(r"open\JoyPass"), &p.at("safe"));
            let f = p.at(r"open\JoyPass\config.json");
            // 新建
            let mut c = Config::load_as(&f, &door);
            assert_eq!(c.save_as(&f, &door).is_err(), guarded);
            assert_eq!(p.safe().is_empty(), guarded, "{:?}", p.safe());
            // 盖掉已有的
            std::fs::write(p.at(r"safe\config.json"), GOOD).unwrap();
            let mut c = Config { look: Look::Dark, ..Default::default() };
            assert_eq!(c.save_as(&f, &door).is_err(), guarded);
            assert_eq!(std::fs::read_to_string(p.at(r"safe\config.json")).unwrap() == GOOD, guarded);
            assert_eq!(c.problem.map(|b| b.kind), guarded.then_some(Kind::Save), "要告诉用户没有保存");
        }
    }

    /// 启动时另存坏文件：整份损坏时改名，部分损坏时另写一份。
    #[test]
    fn a_junction_cannot_redirect_bad_copies() {
        for text in ["{broken", r#"{"id":"abc","look":0}"#] {
            for door in [None, Some(low())] {
                let p = Place::new();
                let guarded = door.is_some();
                junction(&p.at(r"open\JoyPass"), &p.at("safe"));
                std::fs::write(p.at(r"safe\config.json"), text).unwrap();
                let c = Config::load_as(&p.at(r"open\JoyPass\config.json"), &door);
                assert_eq!(p.safe() == ["config.json"], guarded, "{text}: {:?}", p.safe());
                assert_eq!(c.problem.map(|b| b.kind), Some(if guarded { Kind::NoCopy } else { Kind::Reset }));
            }
        }
    }

    /// 从旧文件夹搬设置：不能写进受保护的目录。
    #[test]
    fn a_junction_cannot_redirect_moving() {
        for door in [None, Some(low())] {
            let p = Place::new();
            let guarded = door.is_some();
            std::fs::create_dir(p.at(r"open\MyComputer")).unwrap();
            std::fs::write(p.at(r"open\MyComputer\config.json"), GOOD).unwrap();
            junction(&p.at(r"open\JoyPass"), &p.at("safe"));
            let c = Config::load_or_move_as(&p.at(r"open\MyComputer"), &p.at(r"open\JoyPass\config.json"), &door);
            assert_eq!(p.safe().is_empty(), guarded, "{:?}", p.safe());
            assert_eq!(c.id == "abc", !guarded);
        }
    }

    #[test]
    fn a_junction_cannot_redirect_the_licenses() {
        for door in [None, Some(low())] {
            let p = Place::new();
            let guarded = door.is_some();
            std::fs::write(p.at(r"safe\LICENSES.txt"), "precious").unwrap();
            std::fs::create_dir(p.at(r"open\temp")).unwrap();
            junction(&p.at(r"open\JoyPass"), &p.at("safe"));
            let to = put_text_as(&[p.at(r"open\JoyPass"), p.at(r"open\temp")], "LICENSES.txt", "text", &door);
            assert_eq!(std::fs::read_to_string(p.at(r"safe\LICENSES.txt")).unwrap() == "precious", guarded);
            let dir = if guarded { "temp" } else { "JoyPass" };
            assert_eq!(to, Some(p.at("open").join(dir).join("LICENSES.txt")));
            // 临时文件夹也被换掉时，两处都不写
            junction(&p.at(r"open\temp2"), &p.at("safe"));
            let to = put_text_as(&[p.at(r"open\JoyPass"), p.at(r"open\temp2")], "LICENSES.txt", "text", &door);
            assert_eq!(to.is_none(), guarded);
        }
    }

    #[test]
    fn settings_work_through_the_door() {
        let p = Place::new();
        let door = Some(low());
        let (old, f) = (p.at(r"open\MyComputer"), p.at(r"open\JoyPass\config.json"));
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("config.json"), r#"{"id":"abc","look":0}"#).unwrap();
        let mut c = Config::load_or_move_as(&old, &f, &door);
        assert_eq!((c.id.as_str(), c.problem.as_ref().map(|b| b.kind)), ("abc", Some(Kind::Reset)));
        c.look = Look::Dark;
        c.save_as(&f, &door).unwrap();
        assert_eq!(Config::load_as(&f, &door).look, Look::Dark);
    }

    /// 取不到普通身份：不改用自己的身份读写，磁盘上的设置原样留着，并告诉用户。
    #[test]
    fn a_closed_door_leaves_the_settings_alone() {
        let p = temp_file("closed", GOOD.as_bytes());
        let door: Option<Door> = Some(std::sync::Arc::new(|_| false));
        let mut c = Config::load_or_move_as(&p.with_file_name("old"), &p, &door);
        assert_eq!(c.problem.as_ref().map(|b| (b.kind, b.code)), Some((Kind::Unread, 5)));
        assert!(c.save_as(&p, &door).is_err());
        assert!(c.save_to(&p).is_err(), "这次运行里都不再保存，免得用默认值盖掉");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), GOOD);
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn settings_move_from_the_old_name() {
        let p = temp_file("migrate", b"");
        let d = p.parent().unwrap();
        let (old, new) = (d.join("old"), d.join("new"));
        copy_old(&old, &new).unwrap();
        assert!(!new.exists(), "没有旧设置时什么也不做");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("config.json"), r#"{"id":"abc","look":"Dark"}"#).unwrap();
        copy_old(&old, &new).unwrap();
        let c: Config = serde_json::from_str(&std::fs::read_to_string(new.join("config.json")).unwrap()).unwrap();
        assert_eq!((c.id.as_str(), c.look, c.lang), ("abc", Look::Dark, crate::lang::Lang::System));
        std::fs::write(new.join("config.json"), "{}").unwrap();
        copy_old(&old, &new).unwrap();
        assert_eq!(std::fs::read_to_string(new.join("config.json")).unwrap(), "{}", "不能盖掉新设置");
        assert!(old.join("config.json").exists());
    }

    #[test]
    fn old_config_loads_and_nan_never_reaches_disk() {
        let c: Config = serde_json::from_str(r#"{"id":"abc"}"#).unwrap();
        assert_eq!(c.gaze, crate::gaze::Gaze::default(), "旧配置里没有 gaze，用默认值");
        let mut c = Config { id: "abc".into(), host_code: "123456".into(), ..Default::default() };
        c.gaze.dirs = vec![crate::gaze::Dir {
            pc: "a".into(),
            device: "c".into(),
            at: vec![(f32::NAN, 0.0), (1.0, 2.0)],
        }];
        let text = c.to_text().unwrap();
        let back: Config = serde_json::from_slice(&text).unwrap();
        assert_eq!((back.id.as_str(), back.host_code.as_str()), ("abc", "123456"));
        assert!(c.gaze.dirs[0].at[0].0.is_nan(), "to_text 不能改动自己");
        let raw = serde_json::to_vec(&c).unwrap();
        let lost: Config = serde_json::from_slice(&raw).unwrap();
        assert_eq!(lost.gaze, crate::gaze::Gaze::default(), "不修正就写，NaN 存成 null，方向全丢");
    }

    #[test]
    fn bad_gaze_does_not_reset_the_rest() {
        for bad in [
            "null",
            "\"x\"",
            "{\"secs\":\"2\"}",
            "{\"switch\":1}",
            "{\"dirs\":null}",
            "{\"dirs\":[{\"pc\":5}]}",
            "{\"dirs\":[{\"at\":[[1]]}]}",
            "{\"dirs\":[{\"at\":[[null,1]]}]}",
        ] {
            let text = format!("{{\"id\":\"abc\",\"host_code\":\"123456\",\"look\":\"Dark\",\"gaze\":{bad}}}");
            let c: Config = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{bad}: {e}"));
            assert_eq!((c.id.as_str(), c.host_code.as_str(), c.look), ("abc", "123456", Look::Dark), "{bad}");
            assert_eq!(c.gaze, crate::gaze::Gaze::default(), "{bad}");
        }
    }

    #[test]
    fn gaze_settings_survive_saving() {
        let mut c = Config { id: "me".into(), ..Default::default() };
        c.gaze = crate::gaze::Gaze {
            switch: true,
            secs: 3.5,
            camera: true,
            device: "d".into(),
            dirs: vec![crate::gaze::Dir { pc: "p".into(), device: "c".into(), at: vec![(1.0, 2.0)] }],
        };
        let back: Config = serde_json::from_slice(&c.to_text().unwrap()).unwrap();
        assert_eq!(back.gaze, c.gaze, "写出去再读回来，gaze 不能变");
    }

    #[test]
    fn checked_repairs_gaze() {
        use crate::layout::tests::{mach, mon};
        let mut c = Config { id: "me".into(), host_code: "0123-4567-89AB-CDEF".into(), ..Default::default() };
        c.layout.machines.push(mach("known", 0.0, 0.0, vec![mon(0, 0, 1920, 1080, 1.0, true)]));
        c.gaze.secs = 99.0;
        c.gaze.dirs = [c.id.clone(), "known".to_string()]
            .into_iter()
            .chain((0..20).map(|i| format!("old{i}")))
            .map(|pc| crate::gaze::Dir { pc, device: "c".into(), at: vec![(1.0, 2.0)] })
            .collect();
        let fixed = c.clone().checked();
        assert_eq!((fixed.gaze.secs, fixed.host_code.as_str(), fixed.layout.machines.len()), (5.0, "0123-4567-89AB-CDEF", 1));
        assert_eq!(fixed.gaze.dirs.len(), 16);
        assert_eq!(fixed.gaze.dirs[0].pc, "me", "本机的方向受保护");
        assert_eq!(fixed.gaze.dirs[1].pc, "known", "布局里的方向受保护");
        let back: Config = serde_json::from_slice(&c.to_text().unwrap()).unwrap();
        assert_eq!(back.gaze, fixed.gaze, "存盘的 gaze 和修正过的一致");
    }

    #[test]
    fn broken_layout_is_reset_before_gaze() {
        use crate::layout::tests::{mach, mon};
        let mut c = Config { id: "me".into(), ..Default::default() };
        c.layout.machines.push(mach("known", f64::NAN, 0.0, vec![mon(0, 0, 1920, 1080, 1.0, true)]));
        c.gaze.dirs = std::iter::once("known".to_string())
            .chain((0..16).map(|i| format!("old{i}")))
            .map(|pc| crate::gaze::Dir { pc, device: "c".into(), at: vec![(1.0, 2.0)] })
            .collect();
        let c = c.checked();
        assert!(c.layout.machines.is_empty(), "坏布局先被重置");
        assert_eq!(c.gaze.dirs.len(), 16);
        assert!(c.gaze.dirs.iter().all(|d| d.pc != "known"), "known 不再受保护，第一个被删");
    }

    /// 每个测试用自己的临时文件夹，不碰真实的设置。用起来就是里面 config.json 的路径，测试失败也会删掉。
    struct Temp(PathBuf);

    impl std::ops::Deref for Temp {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for Temp {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    impl Temp {
        /// 文件夹里全部 .bad 文件的内容，按文件名排序
        fn bad(&self) -> Vec<(String, Vec<u8>)> {
            let mut v: Vec<_> = std::fs::read_dir(self.0.parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|f| f.extension().is_some_and(|x| x == "bad"))
                .map(|f| (f.file_name().unwrap().to_str().unwrap().to_string(), std::fs::read(&f).unwrap()))
                .collect();
            v.sort();
            v
        }
    }

    fn temp_file(name: &str, text: &[u8]) -> Temp {
        let d = std::env::temp_dir().join(format!("joypass-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = Temp(d.join("config.json"));
        std::fs::write(&p, text).unwrap();
        p
    }

    /// 打开文件，只允许别人做 `share` 里的事（0 = 独占，1 = 可读，不可改名）。
    fn hold(p: &Path, share: u32) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).share_mode(share).open(p).unwrap()
    }

    const GOOD: &str = r#"{"id":"abc","host_code":"0123-4567-89AB-CDEF"}"#;

    #[test]
    fn one_bad_field_does_not_reset_the_rest() {
        use crate::layout::tests::{mach, mon};
        let mut c = Config {
            id: "abc".into(),
            role: Some(Role::Host),
            host_code: "0123-4567-89AB-CDEF".into(),
            client_code: "FEDC-BA98-7654-3210".into(),
            host_addr: "10.0.0.2".into(),
            clipboard: false,
            look: Look::Dark,
            lang: crate::lang::Lang::Ja,
            ..Default::default()
        };
        c.layout.machines.push(mach("pc", 0.0, 0.0, vec![mon(0, 0, 1920, 1080, 1.0, true)]));
        c.gaze.secs = 3.5;
        let good = serde_json::to_value(&c).unwrap();
        let fallback = serde_json::to_value(Config::default()).unwrap();
        for (key, bad) in [
            ("role", "\"Boss\""),
            ("client_code", "5"),
            ("host_addr", "null"),
            ("layout", "null"),
            ("layout", "{\"machines\":[{\"id\":5}]}"),
            ("clipboard", "null"),
            ("look", "\"Pink\""),
            ("lang", "\"Xx\""),
            ("gaze", "null"),
        ] {
            let mut v = good.clone();
            v[key] = serde_json::from_str(bad).unwrap();
            let p = temp_file("field", v.to_string().as_bytes());
            let got = serde_json::to_value(Config::load_from(&p)).unwrap();
            let mut want = good.clone();
            want[key] = fallback[key].clone();
            assert_eq!(got, want, "{key} = {bad}");
            assert_eq!(p.bad(), [("config.bad".to_string(), v.to_string().into_bytes())], "{key} = {bad}：丢了内容就要留原文");
        }
    }

    #[test]
    fn bad_id_or_code_gets_a_new_one_only_for_itself() {
        let p = temp_file("id", br#"{"id":null,"host_code":"0123-4567-89AB-CDEF"}"#);
        let c = Config::load_from(&p);
        assert_eq!((c.id.len(), c.host_code.as_str()), (32, "0123-4567-89AB-CDEF"));
        std::fs::write(&p, br#"{"id":"abc","host_code":7}"#).unwrap();
        let c = Config::load_from(&p);
        assert_eq!(c.id, "abc");
        assert!(normalize_code(&c.host_code).is_some());
    }

    #[test]
    fn several_bad_fields_are_reset_together() {
        let p = temp_file("several", br#"{"id":"abc","look":"Pink","lang":1,"clipboard":null,"new":{}}"#);
        let c = Config::load_from(&p);
        assert_eq!((c.id.as_str(), c.look, c.clipboard), ("abc", Look::System, true));
    }

    #[test]
    fn bom_is_ignored() {
        let p = temp_file("bom", format!("\u{feff}{GOOD}").as_bytes());
        assert_eq!(Config::load_from(&p).id, "abc");
        assert!(!p.with_extension("bad").exists());
    }

    #[test]
    fn broken_file_is_kept_as_bad() {
        for text in [&b"{\"id\":\"abc\""[..], b"", b"[]", b"null", b"{\"id\":\"\xff\"}"] {
            let p = temp_file("broken", text);
            let mut c = Config::load_from(&p);
            assert_ne!(c.id, "abc");
            assert_eq!(std::fs::read(p.with_extension("bad")).unwrap(), text);
            c.save_to(&p).unwrap();
            assert_eq!(Config::load_from(&p).id, c.id, "损坏的文件已另存，新设置可以保存");
        }
    }

    #[test]
    fn missing_file_starts_fresh_and_saves() {
        let p = temp_file("missing", b"");
        std::fs::remove_file(&p).unwrap();
        let mut c = Config::load_from(&p);
        c.save_to(&p).unwrap();
        c.look = Look::Dark;
        c.save_to(&p).unwrap();
        let back = Config::load_from(&p);
        assert_eq!((back.id, back.look), (c.id, Look::Dark));
    }

    #[test]
    fn briefly_locked_file_is_read_after_a_retry() {
        let p = temp_file("brief", GOOD.as_bytes());
        let f = hold(&p, 0);
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(120));
            drop(f);
        });
        let mut c = Config::load_from(&p);
        t.join().unwrap();
        assert_eq!(c.id, "abc");
        c.save_to(&p).unwrap();
    }

    /// 0：一直读不到。1：读得到但内容损坏，又不能改名成 .bad。
    #[test]
    fn file_that_could_not_be_kept_is_never_overwritten() {
        for (share, text) in [(0, GOOD), (1, "{broken")] {
            let p = temp_file("locked", text.as_bytes());
            let f = hold(&p, share);
            let mut c = Config::load_from(&p);
            drop(f);
            let e = c.save_to(&p).expect_err("占用解除后也不能保存");
            assert_eq!(e.raw_os_error(), Some(32), "要保留真实错误码，share = {share}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
            assert!(!p.with_extension("bad").exists());
        }
    }

    #[test]
    fn one_bad_machine_does_not_reset_the_layout() {
        use crate::layout::tests::{mach, mon};
        let mut c = Config { id: "abc".into(), ..Default::default() };
        for id in ["a", "b", "c"] {
            c.layout.machines.push(mach(id, 0.0, 0.0, vec![mon(0, 0, 1920, 1080, 1.0, true)]));
        }
        // 前一个读不出来，后一个读得出来但没有显示屏
        for (key, bad) in [("ox", "null"), ("monitors", "[]")] {
            let mut v = serde_json::to_value(&c).unwrap();
            v["layout"]["machines"][1][key] = serde_json::from_str(bad).unwrap();
            let p = temp_file("machine", v.to_string().as_bytes());
            let got = Config::load_from(&p);
            assert_eq!(got.layout.machines, [c.layout.machines[0].clone(), c.layout.machines[2].clone()], "{key}");
            assert_eq!(p.bad(), [("config.bad".to_string(), v.to_string().into_bytes())], "{key}");
        }
    }

    #[test]
    fn invalid_code_is_backed_up_but_good_or_empty_is_not() {
        for (code, n) in [("12", 1), ("", 0), ("fedcba9876543210", 0)] {
            let text = format!(r#"{{"id":"abc","client_code":"{code}"}}"#);
            let p = temp_file("code", text.as_bytes());
            Config::load_from(&p);
            assert_eq!(p.bad().len(), n, "{code}");
        }
    }

    #[test]
    fn backups_are_limited_and_never_overwritten() {
        let p = temp_file("limit", b"");
        std::fs::write(p.with_extension("bad"), "old").unwrap();
        // 丢字段和整份损坏轮流来，两种备份共用编号
        let text = |i: usize| if i % 2 == 0 { format!("{{\"id\":\"{i}\",\"look\":0}}") } else { format!("{{{i}") };
        for i in 0..12 {
            std::fs::write(&p, text(i)).unwrap();
            Config::load_from(&p);
        }
        let mut got: Vec<_> = p.bad().into_iter().map(|b| String::from_utf8(b.1).unwrap()).collect();
        got.sort();
        let mut want = vec!["old".to_string(), text(8), text(9), text(10), text(11)];
        want.sort();
        assert_eq!(got, want, "最早的一份一直留着，其余只留最新 4 份");
    }

    #[test]
    fn same_text_is_backed_up_once() {
        let p = temp_file("same", br#"{"id":"abc","look":0}"#);
        for _ in 0..3 {
            Config::load_from(&p);
        }
        assert_eq!(p.bad().len(), 1);
    }

    #[test]
    fn no_saving_when_the_backup_fails() {
        let text = r#"{"id":"abc","look":0}"#;
        let p = temp_file("nobackup", text.as_bytes());
        // 不许任何人在文件夹里新建文件
        let acl = |args: &[&str]| {
            let r = std::process::Command::new("icacls").arg(p.parent().unwrap()).args(args).output().unwrap();
            assert!(r.status.success(), "{r:?}");
        };
        acl(&["/deny", "*S-1-1-0:(WD)"]);
        let mut c = Config::load_from(&p);
        acl(&["/remove:d", "*S-1-1-0"]);
        assert_eq!(c.id, "abc", "读得懂的照样用");
        assert_eq!(c.save_to(&p).expect_err("没有备份，不能保存").raw_os_error(), Some(5));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
    }

    #[test]
    fn loading_repairs_values() {
        let p = temp_file("checked", br#"{"id":"abc","host_code":"0123456789abcdef","gaze":{"secs":99.0}}"#);
        let c = Config::load_from(&p);
        assert_eq!((c.host_code.as_str(), c.gaze.secs), ("0123-4567-89AB-CDEF", 5.0));
    }

    #[test]
    fn first_run_creates_the_folder() {
        let t = temp_file("folder", b"");
        let p = t.with_file_name("JoyPass").join("config.json");
        let mut c = Config::load_from(&p);
        c.save_to(&p).unwrap();
        assert_eq!(Config::load_from(&p).id, c.id);
    }

    #[test]
    fn unavailable_folder_is_not_a_first_run() {
        let t = temp_file("offline", b"");
        let p = t.with_file_name("drive").join("JoyPass").join("config.json");
        let mut c = Config::load_from(&p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        assert_eq!(c.save_to(&p).expect_err("不能确认没有文件，不能保存").raw_os_error(), Some(3));
        assert!(!p.exists());
    }

    #[test]
    fn first_save_never_replaces_a_file_that_appeared() {
        let p = temp_file("appeared", b"");
        std::fs::remove_file(&p).unwrap();
        let mut c = Config::load_from(&p);
        std::fs::write(&p, GOOD).unwrap();
        for _ in 0..2 {
            assert_eq!(c.save_to(&p).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read_to_string(&p).unwrap(), GOOD);
        }
        assert!(!p.with_extension("tmp").exists());
    }

    #[test]
    fn locked_old_settings_are_moved_later() {
        let t = temp_file("oldlock", GOOD.as_bytes());
        let old = t.parent().unwrap();
        let p = old.join("new").join("config.json");
        let f = hold(&t, 0);
        let mut c = Config::load_or_move(old, &p);
        assert_eq!(c.save_to(&p).expect_err("旧设置没搬过来，不能保存").raw_os_error(), Some(32));
        assert!(!p.exists());
        // 短暂占用时自己重试
        let h = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(120));
            drop(f);
        });
        let mut c = Config::load_or_move(old, &p);
        h.join().unwrap();
        assert_eq!(c.id, "abc");
        c.save_to(&p).unwrap();
        assert!(!p.with_extension("tmp").exists());
        assert_eq!(std::fs::read_to_string(&t).unwrap(), GOOD, "旧文件留着");
    }

    fn problem(kind: Kind, file: &Path, code: i32) -> Option<Problem> {
        Some(Problem { kind, file: file.into(), code })
    }

    #[test]
    fn losing_the_host_itself_keeps_the_other_machines() {
        use crate::layout::tests::{example, mach, mon};
        let screens = || vec![mon(0, 0, 1920, 1080, 1.0, true), mon(1920, 0, 1920, 1080, 1.0, false)];
        let mut c = Config { id: "pc2".into(), layout: example(), ..Default::default() };
        c.layout.machines.push(mach("pc3", -1920.0, 0.0, vec![mon(0, 0, 1920, 1080, 1.0, true)]));
        let mut v = serde_json::to_value(&c).unwrap();
        v["layout"]["machines"][0]["ox"] = "x".into();
        let p = temp_file("host", v.to_string().as_bytes());
        let got = Config::load_from(&p);
        assert_eq!(got.layout.machines.len(), 2);
        let cfg = crate::host::HostCfg {
            id: got.id,
            name: "pc2".into(),
            code: got.host_code,
            layout: got.layout,
            bind: "127.0.0.1:0".parse().unwrap(),
            udp_port: None,
            hub: None,
            on_drag: None,
            look: None,
        };
        let h = crate::host::Host::start(cfg, screens, |_| {}).unwrap();
        assert_eq!(h.view().0, c.layout, "本机回到 0 号，其他电脑的位置不变");
    }

    #[test]
    fn unreadable_file_is_named_as_the_problem() {
        let p = temp_file("named", GOOD.as_bytes());
        let _f = hold(&p, 0);
        let mut c = Config::load_from(&p);
        assert_eq!(c.problem, problem(Kind::Unread, &p, 32));
        let _ = c.save_to(&p);
        assert_eq!(c.problem, problem(Kind::Unread, &p, 32), "保存不能清掉它");
    }

    #[test]
    fn failed_copies_are_a_different_problem() {
        let p = temp_file("nocopy", b"{broken");
        let _f = hold(&p, 1);
        assert_eq!(Config::load_from(&p).problem, problem(Kind::NoCopy, &p, 32));
    }

    #[test]
    fn unreadable_old_settings_name_the_old_file() {
        let t = temp_file("oldname", GOOD.as_bytes());
        let _f = hold(&t, 0);
        let c = Config::load_or_move(t.parent().unwrap(), &t.with_file_name("new").join("config.json"));
        assert_eq!(c.problem, problem(Kind::Unread, &t, 32));
    }

    /// 临时文件写不了时，目标处不能出现任何东西。直接写目标会留下半个文件。
    #[test]
    fn moving_settings_goes_through_a_temporary_file() {
        let t = temp_file("oldtmp", GOOD.as_bytes());
        let p = t.with_file_name("new").join("config.json");
        std::fs::create_dir_all(p.with_extension("tmp")).unwrap();
        let c = Config::load_or_move(t.parent().unwrap(), &p);
        assert!(!p.exists());
        assert_eq!(c.problem, problem(Kind::NoCopy, &t, 5));
    }

    #[test]
    fn every_save_updates_the_problem() {
        let p = temp_file("problem", GOOD.as_bytes());
        let mut c = Config::load_from(&p);
        assert_eq!(c.problem, None);
        let tmp = p.with_extension("tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(c.save_to(&p).is_err());
        assert_eq!(c.problem, problem(Kind::Save, &p, 5));
        std::fs::remove_dir(&tmp).unwrap();
        c.save_to(&p).unwrap();
        assert_eq!(c.problem, None, "保存成功后提示消失");
    }

    /// 有内容读不懂：说出备份在哪，照常保存，提示留到重启
    #[test]
    fn unreadable_content_is_told_and_saving_goes_on() {
        for (name, text) in [("told-all", "\0\0\0\0"), ("told-part", r#"{"host_code":5}"#)] {
            let p = temp_file(name, text.as_bytes());
            let mut c = Config::load_from(&p);
            let bad = p.with_extension("bad");
            assert_eq!(c.problem, problem(Kind::Reset, &bad, 0), "{name}");
            assert_eq!(std::fs::read(&bad).unwrap(), text.as_bytes());
            c.save_to(&p).unwrap();
            assert_eq!(c.problem, problem(Kind::Reset, &bad, 0), "存过一次提示还在");
            // 中间失败一次，成功后还要说
            let tmp = p.with_extension("tmp");
            std::fs::create_dir(&tmp).unwrap();
            assert!(c.save_to(&p).is_err());
            assert_eq!(c.problem.as_ref().map(|b| b.kind), Some(Kind::Save));
            std::fs::remove_dir(&tmp).unwrap();
            c.save_to(&p).unwrap();
            assert_eq!(c.problem, problem(Kind::Reset, &bad, 0), "失败过一次提示还在");
            assert_eq!(Config::load_from(&p).problem, None, "重启后就没有了");
        }
    }

    /// 一条方向写坏，只丢那一条
    #[test]
    fn one_bad_direction_does_not_reset_the_others() {
        let text = r#"{"gaze":{"switch":true,"secs":3.0,"camera":true,"device":"cam","dirs":[
            {"pc":"a","device":"cam","at":[[1.0,null]]},{"pc":"b","device":"cam","at":[[2.0,3.0]]}]}}"#;
        let p = temp_file("one-dir", text.as_bytes());
        let c = Config::load_from(&p);
        assert!(c.gaze.switch && c.gaze.camera && c.gaze.secs == 3.0);
        assert_eq!(c.gaze.dirs.iter().map(|d| d.pc.as_str()).collect::<Vec<_>>(), ["b"]);
        assert_eq!(c.problem.map(|p| p.kind), Some(Kind::Reset));
    }

    #[test]
    fn running_as_admin_is_the_default() {
        for (name, text, want) in [("adm-old", r#"{"lang":"En"}"#, true), ("adm-off", r#"{"admin":false}"#, false), ("adm-bad", "\0\0", true), ("adm-part", r#"{"host_code":5,"admin":false}"#, false)] {
            let p = temp_file(name, text.as_bytes());
            assert_eq!(admin_from(&p, &None), want, "{name}");
            assert_eq!(std::fs::read(&p).unwrap(), text.as_bytes(), "不能改动文件");
            assert!(!p.with_extension("bad").exists());
            assert_eq!(Config::load_from(&p).admin, want, "{name}");
        }
        assert!(admin_from(Path::new(r"C:\no-such-joypass\config.json"), &None));
    }

    #[test]
    fn file_that_appeared_is_a_problem() {
        let p = temp_file("appeared2", b"");
        std::fs::remove_file(&p).unwrap();
        let mut c = Config::load_from(&p);
        std::fs::write(&p, GOOD).unwrap();
        for _ in 0..2 {
            assert!(c.save_to(&p).is_err());
            assert_eq!(c.problem, problem(Kind::Appeared, &p, 183));
        }
    }

    #[test]
    fn reading_the_language_changes_no_files() {
        use crate::lang::Lang;
        for (text, lang) in [(r#"{"lang":"Ja","look":0}"#, Lang::Ja), ("{broken", Lang::System), (r#"{"lang":0}"#, Lang::System)] {
            let p = temp_file("lang", text.as_bytes());
            assert_eq!(lang_from(&p, &None), lang, "{text}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
            assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1, "{text}");
        }
    }

    #[test]
    fn old_identity_does_not_return_after_a_broken_file() {
        for name in ["config.bad", "config.3.bad"] {
            let t = temp_file("oldback", GOOD.as_bytes());
            let p = t.with_file_name("new").join("config.json");
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p.with_file_name(name), "{broken").unwrap();
            let mut c = Config::load_or_move(t.parent().unwrap(), &p);
            assert_ne!(c.id, "abc", "{name}");
            c.save_to(&p).unwrap();
        }
    }

    /// 照提示把读不到的文件改名为 config.bad，就是重新开始，不会搬回更旧的设置。
    #[test]
    fn renaming_the_unreadable_file_starts_over() {
        let t = temp_file("startover", GOOD.as_bytes());
        let p = t.with_file_name("new").join("config.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, r#"{"id":"newer"}"#).unwrap();
        let f = hold(&p, 0);
        let c = Config::load_or_move(t.parent().unwrap(), &p);
        assert_eq!(c.problem, problem(Kind::Unread, &p, 32));
        drop(f);
        std::fs::rename(&p, p.with_file_name("config.bad")).unwrap();
        let mut c = Config::load_or_move(t.parent().unwrap(), &p);
        assert_eq!((c.id.len(), c.role, c.problem.clone()), (32, None, None), "是全新设置，不是旧身份");
        c.save_to(&p).unwrap();
        assert_eq!(Config::load_or_move(t.parent().unwrap(), &p).id, c.id);
    }
}
