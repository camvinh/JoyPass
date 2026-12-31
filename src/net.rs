//! 加密通道与局域网发现。
//!
//! 加密用 Noise NNpsk0：双方持有同一个配对码才能完成握手，之后全部内容加密并防篡改。
//! 配对码是 80 位随机数，录下握手离线穷举不可行。

use serde::{de::DeserializeOwned, Serialize};
use snow::StatelessTransportState;
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

const NOISE: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"mycomputer/3";
pub const ASK: &[u8] = b"MYCOMPUTER?3";
const ANSWER: &[u8] = b"MYCOMPUTER!3";
/// 双方每秒互发心跳；超过这个时间没消息就当断线。
pub const TIMEOUT: Duration = Duration::from_millis(2500);
/// 键鼠连接这么久没有任何数据才算断开。
/// 不能太短：无线网卡住约 1 秒，TCP 按 0.3、0.6、1.2、2.4 秒的间隔重发，恢复就可能超过 4 秒；
/// 内存紧张时程序被换到硬盘上，醒来也要几秒。
pub const DEAD: Duration = Duration::from_secs(15);
/// 从连上到通过验证的总时限，防止对方慢慢发数据占住连接。
pub const AUTH_TIME: Duration = Duration::from_secs(3);
const MAX_HANDSHAKE: usize = 128;
const MAX_CANDIDATES: usize = 8;
const MAX_FRAME: usize = 16 * 1024;
/// Noise 单帧上限，只在传剪贴板等大块内容的连接上使用
const MAX_BULK: usize = 65535;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 16;

pub fn new_code() -> String {
    let mut b = [0u8; CODE_LEN];
    getrandom::fill(&mut b).expect("系统随机数不可用");
    format_code(&b.iter().map(|v| ALPHABET[(v % 32) as usize] as char).collect::<String>())
}

fn format_code(raw: &str) -> String {
    raw.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap_or("")).collect::<Vec<_>>().join("-")
}

/// 统一用户输入的配对码：忽略大小写和分隔符，O→0，I/L→1。长度或字符不对返回 None。
pub fn normalize_code(s: &str) -> Option<String> {
    let raw: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect();
    (raw.len() == CODE_LEN && raw.bytes().all(|b| ALPHABET.contains(&b))).then(|| format_code(&raw))
}

fn bad(m: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

fn write_frame(mut s: &TcpStream, data: &[u8]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(data.len() + 2);
    buf.extend_from_slice(&(data.len() as u16).to_be_bytes());
    buf.extend_from_slice(data);
    s.write_all(&buf)
}

/// 在截止时间前读满，不论对方分多少次发。
fn read_full(mut s: &TcpStream, mut buf: &mut [u8], end: Instant) -> io::Result<()> {
    while !buf.is_empty() {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        s.set_read_timeout(Some(left))?;
        match s.read(buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_frame(s: &TcpStream, max: usize, end: Instant) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 2];
    read_full(s, &mut len, end)?;
    let len = u16::from_be_bytes(len) as usize;
    if len > max {
        return Err(bad("帧过长"));
    }
    let mut buf = vec![0; len];
    read_full(s, &mut buf, end)?;
    Ok(buf)
}

// 收发两端共用同一个套接字，不用 try_clone：
// Windows 上对复制出的句柄调用 shutdown 可能报“未连接”（10057），连接就关不掉。
pub struct SecureTx {
    stream: Arc<TcpStream>,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    max: usize,
}

pub struct SecureRx {
    stream: Arc<TcpStream>,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    max: usize,
}

impl SecureTx {
    pub fn bulk(mut self) -> Self {
        self.max = MAX_BULK;
        self
    }

    pub fn send<T: Serialize>(&mut self, msg: &T) -> io::Result<()> {
        let plain = postcard::to_stdvec(msg).map_err(bad)?;
        if plain.len() + 16 > self.max {
            return Err(bad("消息过长"));
        }
        let mut out = vec![0; plain.len() + 16];
        let n = self.noise.write_message(self.nonce, &plain, &mut out).map_err(bad)?;
        self.nonce += 1;
        write_frame(&self.stream, &out[..n])
    }
}

impl SecureRx {
    pub fn bulk(mut self) -> Self {
        self.max = MAX_BULK;
        self
    }

    /// 等下一条消息。安静期间每 0.2 秒调用一次 `quiet`，参数是已经安静了多久；它返回 false 就停止等待。
    pub fn recv_alive<T: DeserializeOwned>(&mut self, quiet: &mut dyn FnMut(Duration) -> bool) -> io::Result<Option<T>> {
        let t = Instant::now();
        loop {
            // 只看有没有数据，不取走，所以超时不会丢掉半条消息
            self.stream.set_read_timeout(Some(Duration::from_millis(200)))?;
            match self.stream.peek(&mut [0]) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "对方关闭了连接")),
                Ok(_) => return self.recv_by(Instant::now() + DEAD).map(Some),
                Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                Err(e) => return Err(e),
            }
            if !quiet(t.elapsed()) {
                return Ok(None);
            }
            if t.elapsed() > DEAD {
                return Err(io::Error::new(io::ErrorKind::TimedOut, format!("{} 秒没有收到数据", DEAD.as_secs())));
            }
        }
    }

    pub fn recv_by<T: DeserializeOwned>(&mut self, end: Instant) -> io::Result<T> {
        let frame = read_frame(&self.stream, self.max, end)?;
        let mut out = vec![0; frame.len()];
        let n = self.noise.read_message(self.nonce, &frame, &mut out).map_err(bad)?;
        self.nonce += 1;
        postcard::from_bytes(&out[..n]).map_err(bad)
    }
}

/// 握手。配对码不一致时，接收方无法解开第一帧，会直接断开。
pub fn handshake(s: Arc<TcpStream>, code: &str, initiator: bool, end: Instant) -> io::Result<(SecureTx, SecureRx)> {
    s.set_nodelay(true)?;
    s.set_write_timeout(Some(TIMEOUT))?;
    let mut psk = [0u8; 32];
    psk[..code.len().min(32)].copy_from_slice(&code.as_bytes()[..code.len().min(32)]);
    let b = snow::Builder::new(NOISE.parse().map_err(bad)?)
        .prologue(PROLOGUE)
        .and_then(|b| b.psk(0, &psk))
        .map_err(bad)?;
    let mut buf = vec![0; 1024];
    let hs = if initiator {
        let mut hs = b.build_initiator().map_err(bad)?;
        let n = hs.write_message(&[], &mut buf).map_err(bad)?;
        write_frame(&s, &buf[..n])?;
        let f = read_frame(&s, MAX_HANDSHAKE, end)?;
        hs.read_message(&f, &mut buf).map_err(bad)?;
        hs
    } else {
        let mut hs = b.build_responder().map_err(bad)?;
        let f = read_frame(&s, MAX_HANDSHAKE, end)?;
        hs.read_message(&f, &mut buf).map_err(bad)?;
        let n = hs.write_message(&[], &mut buf).map_err(bad)?;
        write_frame(&s, &buf[..n])?;
        hs
    };
    s.set_write_timeout(Some(DEAD))?;
    let noise = Arc::new(hs.into_stateless_transport_mode().map_err(bad)?);
    Ok((
        SecureTx { stream: s.clone(), noise: noise.clone(), nonce: 0, max: MAX_FRAME },
        SecureRx { stream: s, noise, nonce: 0, max: MAX_FRAME },
    ))
}

/// 主控侧：若收到的是查询，回复自己的 TCP 端口。
pub fn answer_discovery(sock: &UdpSocket, tcp_port: u16) {
    let mut buf = [0u8; 64];
    // Windows 上对方关闭端口会让 recv 报 ConnectionReset，忽略即可
    if let Ok((n, from)) = sock.recv_from(&mut buf) {
        if &buf[..n] == ASK {
            let mut r = ANSWER.to_vec();
            r.extend_from_slice(&tcp_port.to_be_bytes());
            let _ = sock.send_to(&r, from);
        }
    }
}

/// 被控侧：在每块网卡上广播，收集主控地址。
pub fn discover(udp_port: u16, wait: Duration) -> Vec<SocketAddr> {
    let mut socks = Vec::new();
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        let if_addrs::IfAddr::V4(v4) = i.addr else { continue };
        if v4.ip.is_loopback() {
            continue;
        }
        let Ok(s) = UdpSocket::bind((v4.ip, 0)) else { continue };
        let _ = s.set_broadcast(true);
        let _ = s.set_nonblocking(true);
        let subnet = Ipv4Addr::from(u32::from(v4.ip) | !u32::from(v4.netmask));
        for dst in BTreeSet::from([subnet, Ipv4Addr::BROADCAST]) {
            let _ = s.send_to(ASK, (dst, udp_port));
        }
        socks.push(s);
    }
    let mut found = Vec::new();
    let end = Instant::now() + wait;
    while Instant::now() < end {
        for s in &socks {
            let mut buf = [0u8; 64];
            while Instant::now() < end {
                let Ok((n, from)) = s.recv_from(&mut buf) else { break };
                if n == ANSWER.len() + 2 && buf.starts_with(ANSWER) {
                    let port = u16::from_be_bytes([buf[n - 2], buf[n - 1]]);
                    let a = SocketAddr::new(from.ip(), port);
                    if !found.contains(&a) {
                        found.push(a);
                    }
                    if found.len() >= MAX_CANDIDATES {
                        return found;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    found
}

/// 本机局域网 IPv4，供用户手动填写。
pub fn local_ips() -> Vec<String> {
    let mut v: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() => Some(ip),
            _ => None,
        })
        .collect();
    v.sort();
    v.iter().map(|i| i.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_round_trip_and_forgiving_input() {
        let c = new_code();
        assert_eq!(normalize_code(&c), Some(c.clone()));
        assert_eq!(normalize_code(&c.to_lowercase().replace('-', " ")), Some(c));
        assert_eq!(normalize_code("oil0-0000-0000-0000").unwrap(), "0110-0000-0000-0000");
        assert_eq!(normalize_code("1234"), None);
        assert_eq!(normalize_code("中文中文中文中文中文中文中文中文"), None);
        assert_ne!(new_code(), new_code());
    }
}
