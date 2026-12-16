#!/usr/bin/env python3
"""Independent DL/T645 1997/2007 peer from original section 7 frame tables.

No gateway code is imported. Reads deliberately require the actual follow-up
service; 2007 replies echo the requested nonzero sequence at the end of data.
"""
import argparse
import json
import signal
import socketserver
import sys
import threading

parser = argparse.ArgumentParser()
parser.add_argument('--port', type=int, default=0)
parser.add_argument('--version', type=int, choices=[1997, 2007], required=True)
parser.add_argument('--control-fault', choices=['normal', 'rejected', 'wrong-function', 'wrong-address', 'nonempty', 'silent'], default='normal')
args = parser.parse_args()
if not sys.flags.isolated or not sys.dont_write_bytecode or sys.prefix == sys.base_prefix:
    raise RuntimeError("The independent peer requires an isolated -I -B virtual environment")
print("NG_REFERENCE", json.dumps({
    "entry": sys.executable, "prefix": sys.prefix, "version": sys.version.split()[0],
    "cacheTag": sys.implementation.cache_tag, "isolated": bool(sys.flags.isolated),
    "noBytecode": sys.dont_write_bytecode, "library": None,
    "modules": [],
}), file=sys.stderr, flush=True)
lock = threading.Lock()
slots = threading.BoundedSemaphore(4)
values = {}
controls = {}
reads = writes = active = 0
width = 2 if args.version == 1997 else 4
read_code, next_code, write_code = (1, 2, 4) if width == 2 else (0x11, 0x12, 0x14)
address = bytes([1, 0, 0, 0, 0, 0])


def emit(record):
    with lock:
        print(json.dumps(record, separators=(',', ':')), flush=True)


def frame(control, data, source_address=address):
    raw = bytes([0x68]) + source_address + bytes([0x68, control, len(data)])
    raw += bytes((byte + 0x33) & 255 for byte in data)
    return raw + bytes([sum(raw) & 255, 0x16])


class Handler(socketserver.BaseRequestHandler):
    def handle(self):
        global reads, writes, active
        if not slots.acquire(blocking=False):
            return
        with lock:
            active += 1
        self.request.settimeout(30)
        pending = None
        buffer = bytearray()
        try:
            while True:
                chunk = self.request.recv(512)
                if not chunk:
                    return
                buffer.extend(chunk)
                while buffer:
                    if buffer[0] == 0xFE:
                        del buffer[0]
                        continue
                    if len(buffer) < 10:
                        break
                    assert buffer[0] == 0x68 and buffer[7] == 0x68
                    length = 12 + buffer[9]
                    if len(buffer) < length:
                        break
                    raw = bytes(buffer[:length])
                    del buffer[:length]
                    assert length <= 212 and raw[-1] == 0x16
                    assert sum(raw[:-2]) & 255 == raw[-2]
                    assert raw[1:7] == address
                    control = raw[8]
                    data = bytes((byte - 0x33) & 255 for byte in raw[10:-2])
                    assert control in (read_code, next_code, write_code, 0x10, 0x16, 0x19, 0x1A, 0x1B)
                    if control in (read_code, next_code):
                        di = int.from_bytes(data[:width], 'little')
                        if di in (0xFFFF, 0xFFFFFFFF):
                            self.request.sendall(frame(control | 0xC0, b'\x02'))
                            pending = None
                            emit({'state': 'rejected', 'di': di, 'control': control})
                            continue
                        if control == read_code:
                            assert len(data) == width
                            with lock:
                                value = values.get(di, b'\x34\x12\x00\x00')
                                reads += 1
                            assert len(value) == 4
                            pending = (di, value)
                            response = data + value[:2]
                            # Noise and fragmentation are independent of continuation framing.
                            reply = b'\xfe\x00' + frame(control | 0xA0, response)
                            self.request.sendall(reply[:7])
                            self.request.sendall(reply[7:])
                            emit({'state': 'read', 'di': di, 'value': value.hex()})
                        else:
                            assert pending and pending[0] == di
                            assert len(data) == width + (width == 4)
                            sequence = data[-1:] if width == 4 else b''
                            if sequence:
                                assert sequence == b'\x01'
                            self.request.sendall(frame(control | 0x80, data[:width] + pending[1][2:] + sequence))
                            pending = None
                            emit({'state': 'continuation', 'di': di, 'sequence': 1 if sequence else None})
                    elif control == write_code:
                        assert pending is None
                        header = width + (8 if width == 4 else 0)
                        assert len(data) == header + 4 and len(data) <= 50
                        di = int.from_bytes(data[:width], 'little')
                        value = data[header:]
                        if di in (0xFFFF, 0xFFFFFFFF):
                            self.request.sendall(frame(control | 0xC0, b'\x02'))
                            emit({'state': 'rejected', 'di': di, 'control': control})
                            continue
                        with lock:
                            values[di] = value
                            writes += 1
                        self.request.sendall(frame(control | 0x80, b''))
                        emit({'state': 'write', 'di': di, 'value': value.hex()})
                    else:
                        assert pending is None
                        if control == 0x10:
                            assert width == 2 and not data
                            name = 'clearMaximum'
                            acknowledged = False
                        else:
                            assert width == 4
                            name, expected = {0x16: ('freeze', 4), 0x19: ('clearMaximum', 8),
                                              0x1A: ('clearMeter', 8), 0x1B: ('clearEvents', 12)}[control]
                            assert len(data) == expected
                            if control == 0x1B:
                                assert data[8] == 0xFF
                            acknowledged = True
                        # The lab owns only synthetic memory. Faults change response evidence,
                        # never make a rejected command appear to have executed.
                        applied = not acknowledged or args.control_fault != 'rejected'
                        if applied:
                            with lock:
                                controls[name] = controls.get(name, 0) + 1
                                if name == 'clearMeter':
                                    values.clear()
                                    values[0x9010 if width == 2 else 0x100] = bytes(4)
                        if acknowledged:
                            if args.control_fault == 'rejected':
                                self.request.sendall(frame(control | 0xC0, bytes([4])))
                            elif args.control_fault == 'wrong-function':
                                self.request.sendall(frame(0x95, b''))
                            elif args.control_fault == 'wrong-address':
                                self.request.sendall(frame(control | 0x80, b'', bytes([2, 0, 0, 0, 0, 0])))
                            elif args.control_fault == 'nonempty':
                                self.request.sendall(frame(control | 0x80, bytes([0])))
                            elif args.control_fault != 'silent':
                                self.request.sendall(frame(control | 0x80, b''))
                        record = {'state': name, 'control': control, 'dataBytes': len(data),
                                  'acknowledged': acknowledged and args.control_fault == 'normal',
                                  'fault': args.control_fault, 'applied': applied}
                        if name == 'freeze':
                            record['pattern'] = data.hex()
                        if name == 'clearEvents':
                            record['di'] = int.from_bytes(data[8:12], 'little')
                        emit(record)
        except (ConnectionResetError, BrokenPipeError, TimeoutError):
            return
        finally:
            with lock:
                active -= 1
                remaining = active
            slots.release()
            emit({"state": "connectionClosed", "activeConnections": remaining})


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = False
    daemon_threads = True
    request_queue_size = 4


with Server(('127.0.0.1', args.port), Handler) as server:
    signal.signal(signal.SIGTERM, lambda *_: (_ for _ in ()).throw(SystemExit(0)))
    emit({'state': 'ready', 'port': server.server_address[1], 'version': args.version})
    try:
        server.serve_forever(poll_interval=0.1)
    finally:
        emit({'state': 'final', 'reads': reads, 'writes': writes, 'activeConnections': active,
              'controls': controls, 'values': {str(di): value.hex() for di, value in values.items()}})
