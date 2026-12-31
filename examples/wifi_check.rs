//! 实测：无线优先级对延迟有没有用。同一时刻往主控各发一个查询包，一路加优先级，一路不加，
//! 两路经历同样的信道波动；另有一路发给路由器，区分停顿出在哪一段。
//! 用法：wifi_check <主控IP> <路由器IP> [秒数]。只用软件自己的“查找主控”小包。
use joypass::win::lan::{local_for, pin, prioritize};
use std::net::{TcpStream, UdpSocket};
use std::time::{Duration, Instant};

/// 来回一次的毫秒数，1 秒没有回音算丢失。
fn ask(s: &UdpSocket) -> f32 {
    let mut b = [0; 64];
    s.set_nonblocking(true).unwrap();
    while s.recv(&mut b).is_ok() {}
    s.set_nonblocking(false).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let t = Instant::now();
    s.send(joypass::net::ASK).unwrap();
    s.recv(&mut b).map_or(1000.0, |_| t.elapsed().as_secs_f32() * 1e3)
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let secs = a.get(3).map_or(50, |s| s.parse().unwrap());
    // 固定网卡有没有用：同一个外网地址，不固定时被 VPN 带走，固定后应从局域网网卡出去
    let (ip, index) = local_for(a[1].parse().unwrap()).expect("主控不在本地网段");
    let far: std::net::SocketAddr = "223.5.5.5:443".parse().unwrap();
    for on in [false, true] {
        let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        let set = on && pin(&s, index);
        let r = s.connect_timeout(&far.into(), Duration::from_secs(3)).map(|_| s.local_addr().unwrap().as_socket().unwrap().ip());
        println!("固定网卡 {set}：从 {r:?} 出去（局域网网卡是 {ip}）");
    }
    let sock = |high: bool| {
        let s = UdpSocket::bind("0.0.0.0:0").unwrap();
        s.connect((a[1].as_str(), joypass::protocol::UDP_PORT)).unwrap();
        if high {
            println!("优先级设置：{}", prioritize(&s));
        }
        s
    };
    let router = format!("{}:80", a[2]).parse().unwrap();
    let end = Instant::now() + Duration::from_secs(secs);
    let run = move |s: Option<UdpSocket>| {
        std::thread::spawn(move || {
            let (mut v, t0) = (Vec::new(), Instant::now());
            while Instant::now() < end {
                let t = Instant::now();
                let ms = match &s {
                    Some(s) => ask(s),
                    None => TcpStream::connect_timeout(&router, Duration::from_secs(1)).map_or(1000.0, |_| t.elapsed().as_secs_f32() * 1e3),
                };
                v.push((t.duration_since(t0).as_secs_f32(), ms));
                std::thread::sleep(Duration::from_millis(40).saturating_sub(t.elapsed()));
            }
            v
        })
    };
    let all = [("主控 普通", run(Some(sock(false)))), ("主控 优先", run(Some(sock(true)))), ("路由器", run(None))];
    let all = all.map(|(s, h)| (s, h.join().unwrap()));
    for (s, v) in &all {
        let mut m: Vec<f32> = v.iter().map(|x| x.1).collect();
        m.sort_by(f32::total_cmp);
        let p = |q: f32| m[((m.len() - 1) as f32 * q) as usize];
        let (slow, lost) = (m.iter().filter(|x| **x > 80.0).count(), m.iter().filter(|x| **x >= 1000.0).count());
        println!("{s}：{} 次，中位 {:.1}，95% {:.1}，99% {:.1}，最大 {:.0}，超过 80 毫秒 {slow} 次，丢失 {lost} 次", m.len(), p(0.5), p(0.95), p(0.99), p(1.0));
    }
    // 主控停顿时，路由器那一路是不是也停顿
    let near = |t: f32| all[2].1.iter().any(|x| (x.0 - t).abs() < 0.3 && x.1 > 40.0);
    let slow: Vec<f32> = all[0].1.iter().filter(|x| x.1 > 80.0).map(|x| x.0).collect();
    println!("主控那一路停顿 {} 次，其中路由器同时也慢 {} 次", slow.len(), slow.iter().filter(|t| near(**t)).count());
}
