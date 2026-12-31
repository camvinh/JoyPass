//! 让键鼠连接不受 VPN 和其他流量影响：
//! - 从局域网网卡出发，VPN 改了路由也不会被带走；
//! - 在 Wi-Fi 上用最高优先级（WMM 语音级），不和 VPN、下载一起排队。
//!
//! 都是尽力而为：设置失败时只是没有这项好处，不影响使用。
//! 试过让 Wi-Fi 停止后台扫描（WlanSetInterface），交替实测 10 对只有 4 对更好，所以没有采用。

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::ffi::c_void;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::time::Duration;
use windows_sys::core::{s, w};
use windows_sys::Win32::Networking::WinSock::{setsockopt, IPPROTO_IP, IP_UNICAST_IF};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

/// 与 `to` 在同一网段的本机网卡：(本机地址, 网卡编号)。
pub fn local_for(to: Ipv4Addr) -> Option<(Ipv4Addr, u32)> {
    let all = if_addrs::get_if_addrs().ok()?;
    pick(to, all.into_iter().filter(|i| !i.is_loopback()).filter_map(|i| match i.addr {
        if_addrs::IfAddr::V4(a) => Some((a.ip, a.netmask, i.index?)),
        _ => None,
    }))
}

fn pick(to: Ipv4Addr, all: impl Iterator<Item = (Ipv4Addr, Ipv4Addr, u32)>) -> Option<(Ipv4Addr, u32)> {
    all.filter(|(ip, mask, _)| {
        let m = u32::from(*mask);
        // 太大的网段多半是 VPN 用来接管全部流量的
        m.count_ones() >= 16 && u32::from(*ip) & m == u32::from(to) & m
    })
    // 几块网卡都符合时，取网段最具体的
    .max_by_key(|x| u32::from(x.1))
    .map(|x| (x.0, x.2))
}

/// 固定从编号为 `index` 的网卡发出，不看路由表里别的网卡。
pub fn pin(s: &impl AsRawSocket, index: u32) -> bool {
    // 这个选项要求网络字节序
    let v = index.to_be();
    unsafe { setsockopt(s.as_raw_socket() as _, IPPROTO_IP, IP_UNICAST_IF, &v as *const _ as _, 4) == 0 }
}

/// 连接主控。对方在本机某个网段里时，固定走那块网卡；否则按系统路由走。
pub fn connect(to: SocketAddr, wait: Duration) -> io::Result<TcpStream> {
    let local = match to {
        SocketAddr::V4(a) => local_for(*a.ip()),
        _ => None,
    };
    let Some((_, index)) = local else { return TcpStream::connect_timeout(&to, wait) };
    let s = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    pin(&s, index);
    s.connect_timeout(&SockAddr::from(to), wait)?;
    Ok(s.into())
}

/// 主控侧：回程也固定走收到连接的那块网卡。
pub fn pin_back(s: &TcpStream) {
    if let Ok(SocketAddr::V4(a)) = s.peer_addr() {
        if let Some((_, index)) = local_for(*a.ip()) {
            pin(s, index);
        }
    }
}

unsafe fn load(dll: *const u16) -> *mut c_void {
    LoadLibraryExW(dll, null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
}

macro_rules! func {
    ($dll:expr, $name:expr, $t:ty) => {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, $t>(GetProcAddress($dll, $name)?)
    };
}

type QosCreate = unsafe extern "system" fn(*const u32, *mut isize) -> i32;
type QosAdd = unsafe extern "system" fn(isize, usize, *const c_void, i32, u32, *mut u32) -> i32;

/// 给键鼠连接最高的无线优先级。连接关闭时自动取消。
pub fn prioritize(s: &impl AsRawSocket) -> bool {
    static QOS: OnceLock<Option<(isize, QosAdd)>> = OnceLock::new();
    let q = QOS.get_or_init(|| unsafe {
        let dll = load(w!("qwave.dll"));
        let (create, add) = (func!(dll, s!("QOSCreateHandle"), QosCreate), func!(dll, s!("QOSAddSocketToFlow"), QosAdd));
        let mut h = 0;
        // 版本 1.0
        (create(&1u32, &mut h) != 0).then_some((h, add))
    });
    let Some((h, add)) = q else { return false };
    const VOICE: i32 = 4;
    const NON_ADAPTIVE: u32 = 2;
    let mut flow = 0;
    unsafe { add(*h, s.as_raw_socket() as usize, null(), VOICE, NON_ADAPTIVE, &mut flow) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn best_effort_calls_never_break_a_connection() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut a = connect(l.local_addr().unwrap(), Duration::from_secs(2)).unwrap();
        let mut b = l.accept().unwrap().0;
        for s in [&a, &b] {
            pin_back(s);
            prioritize(s);
        }
        a.write_all(b"ok").unwrap();
        let mut v = [0; 2];
        b.read_exact(&mut v).unwrap();
        assert_eq!(&v, b"ok");
    }

    #[test]
    fn picks_the_lan_card_not_the_vpn() {
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        let all = [("198.18.0.1", "255.255.255.252", 3), ("10.0.0.2", "0.0.0.0", 9), ("192.168.101.11", "255.255.255.0", 13), ("192.168.5.5", "255.255.0.0", 20)];
        let to = |s: &str| pick(ip(s), all.iter().map(|x| (ip(x.0), ip(x.1), x.2))).map(|x| x.1);
        assert_eq!(to("192.168.101.102"), Some(13), "两块都符合时取更具体的网段");
        assert_eq!(to("192.168.7.1"), Some(20));
        assert_eq!(to("8.8.8.8"), None, "不在本地网段就不固定，也不能选中接管全部流量的网卡");
    }
}
