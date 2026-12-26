use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::thread::sleep;
use std::time::Duration;

pub fn netlisten_host() -> std::io::Result<()> {
    sleep(Duration::from_secs(8));
    let tcp_ok = tcp_test();
    let udp_ok = udp_test();
    println!("HOST-RESULT: {}", if tcp_ok && udp_ok { "PASS" } else { "FAIL" });
    if tcp_ok && udp_ok { Ok(()) } else { Err(std::io::Error::new(ErrorKind::Other, "host network test failed")) }
}

fn tcp_test() -> bool {
    let mut stream = None;
    for _ in 0..60 {
        match TcpStream::connect(("127.0.0.1", 9000)) {
            Ok(connection) => match connection.set_read_timeout(Some(Duration::from_secs(15))) {
                Ok(()) => {
                    stream = Some(connection);
                    break;
                }
                Err(_) => sleep(Duration::from_secs(2)),
            },
            Err(_) => sleep(Duration::from_secs(2)),
        }
    }
    let Some(mut stream) = stream else {
        println!("HOST-TCP-FAIL: never connected");
        return false;
    };
    if stream.write_all(b"ping").is_err() || stream.flush().is_err() {
        println!("HOST-TCP-FAIL: reply=None");
        return false;
    }
    let mut data = [0; 64];
    let count = stream.read(&mut data).unwrap_or(0);
    let reply = data[..count].to_vec();
    let ok = reply == b"pong\n";
    println!("HOST-TCP-{}: reply={}", if ok { "OK" } else { "FAIL" }, python_repr(&reply));
    ok
}

fn udp_test() -> bool {
    let Ok(socket) = UdpSocket::bind(("127.0.0.1", 0)) else {
        println!("HOST-UDP-FAIL: no echo after retries");
        return false;
    };
    socket.set_read_timeout(Some(Duration::from_secs(4))).ok();
    for _ in 0..12 {
        let _ = socket.send_to(b"echo", ("127.0.0.1", 9001));
        let mut data = [0; 64];
        if let Ok((count, _)) = socket.recv_from(&mut data) {
            let echo = data[..count].to_vec();
            let ok = echo == b"echo";
            println!("HOST-UDP-{}: echo={}", if ok { "OK" } else { "FAIL" }, python_repr(&echo));
            return ok;
        }
    }
    println!("HOST-UDP-FAIL: no echo after retries");
    false
}

pub fn python_repr(data: &[u8]) -> String {
    let mut result = String::from("b'");
    for byte in data {
        match byte {
            b'\'' => result.push_str("\\'"),
            b'\\' => result.push_str("\\\\"),
            b'\n' => result.push_str("\\n"),
            b'\r' => result.push_str("\\r"),
            b'\t' => result.push_str("\\t"),
            0x20..=0x7e => result.push(*byte as char),
            _ => result.push_str(&format!("\\x{byte:02x}")),
        }
    }
    result.push('\'');
    result
}
