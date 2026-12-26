use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::thread;
use std::time::Duration;

pub fn hub_shim() -> std::io::Result<()> {
    thread::spawn(lamp);
    gateway()
}

fn lamp() {
    let Ok(socket) = UdpSocket::bind(("127.0.0.1", 9002)) else {
        eprintln!("LAMP: cannot bind udp :9002");
        return;
    };
    println!("LAMP: listening udp :9002");
    let mut buf = [0; 1024];
    while let Ok((count, _)) = socket.recv_from(&mut buf) {
        let text = String::from_utf8_lossy(&buf[..count]).to_string();
        if text.contains("lights on") {
            println!("LAMP: ON  (datagram {})", crate::net::python_repr(&buf[..count]));
        } else if text.contains("lights off") {
            println!("LAMP: OFF (datagram {})", crate::net::python_repr(&buf[..count]));
        } else {
            println!("LAMP: unknown datagram {}", crate::net::python_repr(&buf[..count]));
        }
    }
}

fn gateway() -> std::io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 9001))?;
    println!("GATEWAY: listening tcp :9001");
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        println!("GATEWAY: hub connected");
        let session = session(&mut stream);
        let _ = session;
        println!("GATEWAY: hub disconnected");
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
    Ok(())
}

fn session(stream: &mut TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
    thread::sleep(Duration::from_secs(8));
    for command in ["lights on", "lights off"] {
        stream.write_all(&format!("{command}\n").as_bytes())?;
        println!("GATEWAY: sent {command:?}");
        let reply = read_reply(stream);
        match reply {
            Some(value) => println!("GATEWAY: reply: {value:?}"),
            None => break,
        }
    }
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut data = [0; 256];
    loop {
        match stream.read(&mut data) {
            Ok(0) => return Err(std::io::Error::new(ErrorKind::ConnectionReset, "eof")),
            Ok(_) => continue,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(error) => return Err(error),
        }
    }
}

fn read_reply(stream: &mut TcpStream) -> Option<String> {
    let mut bytes = Vec::new();
    let mut data = [0; 1];
    loop {
        match stream.read(&mut data) {
            Ok(0) => return None,
            Ok(_) => {
                bytes.push(data[0]);
                if data[0] == b'\n' {
                    break;
                }
            }
            Err(_) => return None,
        }
    }
    let end = bytes.iter().position(|byte| *byte == b'\n').unwrap_or(bytes.len());
    Some(String::from_utf8_lossy(&bytes[..end]).to_string())
}
