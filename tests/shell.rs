//! 用系统自己的文件夹接口验证数据对象。不碰剪贴板，也不动鼠标。

use joypass::clip::*;
use joypass::win::data;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::HSTRING;
use windows::Win32::Foundation::POINTL;
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::Ole::*;
use windows::Win32::System::SystemServices::MK_LBUTTON;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

fn pump(what: &str, secs: u64, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(secs), "超时: {what}");
        let mut m = MSG::default();
        while unsafe { PeekMessageW(&mut m, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&m) };
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn item(p: &str) -> IShellItem {
    unsafe { SHCreateItemFromParsingName(&HSTRING::from(p), None) }.unwrap()
}

/// 像鼠标松手一样，把对象放进文件夹。
fn drop_into(o: &IDataObject, dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    unsafe {
        let t: IDropTarget = item(dir.to_str().unwrap()).BindToHandler(None, &BHID_SFUIObject).unwrap();
        let mut e = DROPEFFECT_COPY;
        t.DragEnter(o, MK_LBUTTON, POINTL::default(), &mut e).unwrap();
        assert!(e.contains(DROPEFFECT_COPY), "文件夹不接受: {e:?}");
        t.Drop(o, MK_LBUTTON, POINTL::default(), &mut e).unwrap();
    }
}

struct Dir(std::path::PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn dir() -> Dir {
    unsafe { OleInitialize(None).unwrap() };
    let d = std::env::temp_dir().join(format!("mc-shell-{}", new_dir_name()));
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

#[test]
fn explorer_accepts_virtual_files() {
    let d = dir();
    let src = d.0.join("资料");
    std::fs::create_dir_all(src.join("子\\空")).unwrap();
    let big: Vec<u8> = (0..60_000_001u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    std::fs::write(src.join("子\\大.bin"), &big).unwrap();
    std::fs::write(src.join("零.txt"), b"").unwrap();
    let c = Arc::new(Content::local(Raw { blobs: vec![], files: vec![src] }).unwrap());
    let busy = Arc::new(AtomicUsize::new(0));
    let o = data::object(c, None, busy.clone());
    let to = d.0.join("目标");
    let t = Instant::now();
    drop_into(&o, &to);
    pump("复制完成", 40, || std::fs::read(to.join("资料\\子\\大.bin")).is_ok_and(|b| b == big) && to.join("资料\\零.txt").exists());
    println!("60 MB 用时 {:?}", t.elapsed());
    pump("空文件夹", 5, || to.join("资料\\子\\空").is_dir());
    drop(o);
    pump("读取计数归零", 10, || busy.load(SeqCst) == 0);
}

#[test]
fn files_inside_a_zip_are_extracted() {
    let d = dir();
    std::fs::write(d.0.join("内容.txt"), "压缩包里的文字".repeat(1000)).unwrap();
    let ok = std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", "Compress-Archive -LiteralPath $env:P\\内容.txt $env:P\\a.zip"])
        .env("P", &d.0)
        .status()
        .unwrap();
    assert!(ok.success());
    let o: IDataObject = unsafe { item(d.0.join("a.zip\\内容.txt").to_str().unwrap()).BindToHandler(None, &BHID_DataObject) }.unwrap();
    let raw = data::read(&o, &d.0.join("取出"), &None).unwrap().unwrap();
    assert_eq!(raw.files.len(), 1, "{:?}", raw.files);
    assert_eq!(std::fs::read_to_string(&raw.files[0]).unwrap(), "压缩包里的文字".repeat(1000));
}
