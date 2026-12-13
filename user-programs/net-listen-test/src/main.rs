//! net-listen-test.elf — std-net acceptance test: TcpListener + UdpSocket.
//!
//! The first SemOS program that ACCEPTS an inbound connection (the kernel
//! stack was client-only before std-net). Spawn at tier 1 (the Ring-3
//! network gate requires a human-granted tier).
//!
//! Flow (driven by tools/run-netlisten-qemu.sh's host driver):
//!   1. TcpListener::bind(9000) → accept → read → reply "pong\n"
//!   2. UdpSocket::bind(9001) → recv one datagram → echo it to the peer
//!
//! Exit codes (read by the harness):
//!   0     — full pass (accepted+replied, UDP echoed)
//!   0x71  — TCP accept failed
//!   0x72  — TCP read failed
//!   0x73  — TCP write failed
//!   0x74  — UDP bind failed
//!   0x75  — UDP recv failed
//!   0x76  — UDP echo failed

#![no_std]
#![no_main]

use semos_std::{main, println};
use semos_std::net::{TcpListener, UdpSocket};
use semos_std::io::{Read, Write};

main!(fn main() {
    println!("net-listen-test: started");

    // --- 1. Inbound TCP: accept, read, reply --------------------------------
    let listener = match TcpListener::bind(9000) {
        Ok(l) => l,
        Err(_) => {
            println!("net-listen-test: FAIL tcp listen");
            semos_std::process::exit(0x71);
        }
    };
    println!("net-listen-test: listening on :9000");
    let mut stream = match listener.accept() {
        Ok(s) => s,
        Err(_) => {
            println!("net-listen-test: FAIL tcp accept");
            semos_std::process::exit(0x71);
        }
    };
    println!("net-listen-test: peer accepted");
    let mut buf = [0u8; 64];
    let n = match stream.read(&mut buf) {
        Ok(n) => n,
        Err(_) => {
            println!("net-listen-test: FAIL tcp read");
            semos_std::process::exit(0x72);
        }
    };
    if stream.write_all(b"pong\n").is_err() {
        println!("net-listen-test: FAIL tcp write");
        semos_std::process::exit(0x73);
    }
    println!("net-listen-test: replied pong");
    drop(stream);
    listener.close();

    // --- 2. UDP echo ---------------------------------------------------------
    let mut sock = match UdpSocket::bind(9001) {
        Ok(s) => s,
        Err(_) => {
            println!("net-listen-test: FAIL udp bind");
            semos_std::process::exit(0x74);
        }
    };
    let (n, peer, peer_port) = match sock.recv_from(&mut buf) {
        Ok(t) => t,
        Err(_) => {
            println!("net-listen-test: FAIL udp recv");
            semos_std::process::exit(0x75);
        }
    };
    if sock.send_to(peer, peer_port, &buf[..n]).is_err() {
        println!("net-listen-test: FAIL udp echo");
        semos_std::process::exit(0x76);
    }
    println!("net-listen-test: udp echoed");
    sock.close();

    println!("net-listen-test: PASS");
    semos_std::process::exit(0);
});
