//! 假被控：连到主控，只打印收到的输入，不注入。
//! 用法：cargo run --example fake_client -- <地址> <配对码> [名字]

use joypass::client::{Client, ClientCfg, Sink};
use joypass::layout::Monitor;
use joypass::protocol::ToClient;

struct Print;
impl Sink for Print {
    fn handle(&mut self, m: &ToClient) {
        if *m != ToClient::Ping {
            println!("{m:?}");
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let name = a.get(3).cloned().unwrap_or("假电脑".into());
    let cfg = ClientCfg { id: format!("fake-{name}"), name, code: a[2].clone(), addr: a[1].clone(), udp_port: 0, hub: None, look: None };
    let ms = || vec![Monitor { name: "1".into(), x: 0, y: 0, w: 1920, h: 1080, scale: 1.0, primary: true }];
    let c = Client::start(cfg, ms, Box::new(Print), || {});
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        println!("{:?}", c.status());
    }
}
