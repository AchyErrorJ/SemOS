#!/usr/bin/env python3
# std-net host driver: connect to the guest through slirp hostfwd and drive
# both protocols. Run while the guest (net-listen-test) is up.
#
#   TCP  127.0.0.1:9000 → send "ping", expect "pong"
#   UDP  127.0.0.1:9001 → send "echo", expect it echoed back
#
# Prints HOST-TCP-OK / HOST-UDP-OK lines for the harness verdict.
import socket
import sys
import time


def tcp_test():
    for attempt in range(60):
        try:
            s = socket.create_connection(("127.0.0.1", 9000), timeout=5)
            break
        except OSError:
            time.sleep(2)
    else:
        print("HOST-TCP-FAIL: never connected")
        return False
    s.sendall(b"ping")
    s.settimeout(15)
    data = s.recv(64)
    s.close()
    ok = data == b"pong\n"
    print(f"HOST-TCP-{'OK' if ok else 'FAIL'}: reply={data!r}", flush=True)
    return ok


def udp_test():
    # The guest binds UDP right after the TCP leg closes — the first
    # datagram can arrive before the bind, so keep re-sending.
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    for attempt in range(12):
        s.settimeout(4)
        s.sendto(b"echo", ("127.0.0.1", 9001))
        try:
            data, _ = s.recvfrom(64)
        except socket.timeout:
            continue
        s.close()
        ok = data == b"echo"
        print(f"HOST-UDP-{'OK' if ok else 'FAIL'}: echo={data!r}", flush=True)
        return ok
    print("HOST-UDP-FAIL: no echo after retries", flush=True)
    return False


if __name__ == "__main__":
    # Give the guest time to bind the listener (it starts after the shell).
    time.sleep(8)
    tcp_ok = tcp_test()
    udp_ok = udp_test()
    print(f"HOST-RESULT: {'PASS' if tcp_ok and udp_ok else 'FAIL'}", flush=True)
    sys.exit(0 if tcp_ok and udp_ok else 1)
