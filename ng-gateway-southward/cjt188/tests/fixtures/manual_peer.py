#!/usr/bin/env python3
"""Independent CJ/T188 plaintext peer from original tables and Yidu optical-water V1.2.

This fixture imports no gateway/kernel code. It bounds sockets/frames and records
actual requests and connection withdrawal, never claiming host ingress acceptance.
"""
import argparse
import json
import signal
import sys
import socket
import threading

p = argparse.ArgumentParser()
p.add_argument('--profile', choices=['standard2004', 'standard2018', 'yiduWaterV12'], required=True)
p.add_argument('--stdio-stop', action='store_true')
p.add_argument('--fault', choices=['normal', 'exception', 'sequence', 'cipher', 'field-bcd', 'trailing', 'markers'], default='normal')
a = p.parse_args()
if not sys.flags.isolated or not sys.dont_write_bytecode or sys.prefix == sys.base_prefix:
    raise RuntimeError("The independent peer requires an isolated -I -B virtual environment")
print("NG_REFERENCE", json.dumps({
    "entry": sys.executable, "prefix": sys.prefix, "version": sys.version.split()[0],
    "cacheTag": sys.implementation.cache_tag, "isolated": bool(sys.flags.isolated),
    "noBytecode": sys.dont_write_bytecode, "library": None,
    "modules": [],
}), file=sys.stderr, flush=True)
stop = threading.Event()
lock = threading.Lock()
stats = {'reads': 0, 'writes': 0, 'active': 0, 'requests': [], 'profile': a.profile, 'fault': a.fault}
slots = threading.BoundedSemaphore(4)
server = socket.socket()
server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
server.bind(('127.0.0.1', 0))
server.listen(4)
server.settimeout(0.1)
connections = set()
workers = []

def ending(*_):
    stop.set()
    with lock:
        for conn in list(connections):
            try:
                conn.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

signal.signal(signal.SIGTERM, ending)
signal.signal(signal.SIGINT, ending)
if a.stdio_stop:
    threading.Thread(target=lambda: (sys.stdin.readline(), ending()), daemon=True).start()
print(json.dumps({'port': server.getsockname()[1]}), flush=True)

def exact(conn, n):
    data = bytearray()
    while len(data) < n:
        chunk = conn.recv(n - len(data))
        if not chunk:
            raise EOFError()
        data.extend(chunk)
    return bytes(data)

def serve(conn):
    with lock:
        connections.add(conn)
        stats['active'] += 1
    try:
        conn.settimeout(3)
        while not stop.is_set():
            first = exact(conn, 1)
            wakeup = 0
            while first == b'\xfe':
                wakeup += 1
                if wakeup > 4:
                    raise ValueError('unbounded preamble')
                first = exact(conn, 1)
            header = first + exact(conn, 10)
            tail = exact(conn, header[10] + 2)
            raw = header + tail
            if header[0] != 0x68 or raw[-1] != 0x16 or sum(raw[:-2]) % 256 != raw[-2]:
                raise ValueError('bad original frame')
            if header[9] != 1:
                with lock:
                    stats['writes'] += 1
                raise ValueError('unsupported control')
            if a.profile == 'standard2004' and not 2 <= wakeup <= 4:
                raise ValueError('2004 read requires two to four preamble bytes')
            di = b'\x1f\x90' if a.profile == 'standard2018' else b'\x90\x1f'
            if header[1] != 0x10 or header[2:9] != b'\x01\0\0\0\0\0\0' or header[10] != 3 or tail[:2] != di:
                raise ValueError('wrong qualified request')
            serial = tail[2]
            with lock:
                stats['reads'] += 1
                if len(stats['requests']) < 32:
                    stats['requests'].append(raw.hex())
            payload = bytes.fromhex('341200002C000000002C000000010126203412')
            if a.profile == 'yiduWaterV12':
                payload = payload[:10] + b'\0' * 7 + b'\0\0'
            if a.fault == 'markers':
                payload = b'\xff' * 5 + b'\xee' * 5 + payload[10:]
            elif a.fault == 'field-bcd':
                payload = b'\xfa' + payload[1:]
            elif a.fault == 'trailing':
                payload += b'\0'
            control = 0x81
            if a.fault == 'sequence':
                serial = (serial + 1) % 256
            data = di + bytes([serial]) + payload
            if a.fault == 'exception':
                control, data = 0xc1, bytes([serial, 0x34, 0x12])
            if a.fault == 'cipher':
                control = 0x89
            out = bytes([0x68, 0x10]) + header[2:9] + bytes([control, len(data)]) + data
            out += bytes([sum(out) % 256, 0x16])
            # Exercise real partial reception at every boundary without a shared codec.
            conn.sendall(b'\xfe\xfe' + out[:11])
            conn.sendall(out[11:14])
            conn.sendall(out[14:])
    except (EOFError, OSError, ValueError) as exc:
        if not isinstance(exc, EOFError) and not stop.is_set():
            with lock:
                stats.setdefault('disconnects', []).append(str(exc))
    finally:
        conn.close()
        with lock:
            connections.discard(conn)
            stats['active'] -= 1
        slots.release()

try:
    while not stop.is_set():
        try:
            conn, _ = server.accept()
        except socket.timeout:
            continue
        if not slots.acquire(blocking=False):
            conn.close()
            continue
        workers = [worker for worker in workers if worker.is_alive()]
        worker = threading.Thread(target=serve, args=(conn,))
        worker.start()
        workers.append(worker)
finally:
    ending()
    server.close()
    for worker in workers:
        worker.join(timeout=4)
    print(json.dumps(stats), flush=True)
