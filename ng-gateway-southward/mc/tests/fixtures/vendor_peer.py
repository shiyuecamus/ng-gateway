#!/usr/bin/env python3
"""Bounded MC reference. VirtualMelsecR owns SLMP, its memory and its binary codec.

SH-080008-AB supplies the A-compatible 1E envelope, bit-head addressing and the
long timer / counter batch layouts missing from the pinned iQ-R simulator.
This loopback input does not represent a physical PLC.
"""
import argparse
import json
import signal
import socket
import socketserver
import struct
import sys
import threading

if not sys.flags.isolated or not sys.dont_write_bytecode or sys.prefix == sys.base_prefix:
    raise RuntimeError("The independent peer requires an isolated -I -B virtual environment")

import virtualmelsecr as vm
from virtualmelsecr import protocol as wire
from virtualmelsecr.memory import MAX_POINTS

FRAME_LIMIT = 4096
POINTS = 4096
LEGACY = {
    0x4420: 'D', 0x4d20: 'M', 0x5820: 'X', 0x5920: 'Y', 0x4220: 'B',
    0x5720: 'W', 0x5220: 'R', 0x5453: 'TS', 0x5443: 'TC', 0x544e: 'TN',
    0x4353: 'CS', 0x4343: 'CC', 0x434e: 'CN', 0x5a20: 'Z',
}
SERVICES = {wire.Command.BATCH_READ, wire.Command.BATCH_WRITE,
            wire.Command.RANDOM_READ, wire.Command.RANDOM_WRITE}
CLIENT_LOCK = threading.Lock()
CLIENTS = set()
PRINT_LOCK = threading.Lock()


def event(kind, value):
    with PRINT_LOCK:
        sys.stdout.write(kind + ' ' + json.dumps(value, separators=(',', ':')) + '\n')
        sys.stdout.flush()


class LabMemory(vm.DeviceMemory):
    """Bit heads denote the first addressed device, including word access to M100."""

    def read_words_as_bytes(self, name, head, count):
        if name in self.bits:
            return self.bits[name].pack_words_from_bits(head, count)
        return super().read_words_as_bytes(name, head, count)

    def read_words(self, name, head, count):
        if name in self.bits:
            return wire.unpack_words_le(self.read_words_as_bytes(name, head, count), count)
        return super().read_words(name, head, count)

    def write_words(self, name, head, values):
        if name in self.bits:
            self.write_bits(name, head, [bool(value & (1 << bit)) for value in values for bit in range(16)])
        else:
            super().write_words(name, head, values)

    def timer(self, head):
        # LTN occupies four words. Only the two named status bits are operator-writable.
        payload = self.read_words_as_bytes('LTN', head, 2)
        flags = int(self.bits['LTC'].get(head)) | (int(self.bits['LTS'].get(head)) << 1)
        reserved = 0x9bad6aa0 if head == 0 else 0
        return payload + (reserved | flags).to_bytes(4, 'little')


class Reference(vm.SLMPServer):
    """The upstream server refuses batch reads of LTN and LCN. Only these records need an adapter."""

    def _handle_batch_read(self, req):
        spec, end = wire.parse_device_spec(req.payload, 0, req.subcommand)
        if spec.name not in ('LTN', 'LCN') or req.subcommand != 2:
            return super()._handle_batch_read(req)
        count = int.from_bytes(req.payload[end:], 'little')
        width = 4 if spec.name == 'LTN' else 2
        if len(req.payload) != end + 2 or not 0 < count <= 960 or count % width:
            return wire.build_error(req, wire.EndCode.WORD_POINTS_OUT_OF_RANGE)
        if spec.name == 'LTN':
            data = b''.join(self.memory.timer(i) for i in range(spec.head_number, spec.head_number + count // width))
        else:
            data = self.memory.read_words_as_bytes(spec.name, spec.head_number, count)
        return wire.build_response(req, wire.EndCode.OK, data)


def check_write(request):
    """The simulator applies random writes sequentially. Reject partial commands before the first store."""
    data, sub = request.payload, request.subcommand
    bits = sub & 1
    if request.command == wire.Command.BATCH_WRITE:
        spec, pos = wire.parse_device_spec(data, 0, sub)
        if len(data) < pos + 2:
            raise ValueError('missing count')
        count = int.from_bytes(data[pos:pos + 2], 'little')
        payload = data[pos + 2:]
        if not count or len(payload) != ((count + 1) // 2 if bits else 2 * count):
            raise ValueError('wrong batch size')
        if bits:
            if spec.name not in MEMORY.bits or spec.name in ('LTS', 'LTC') or count % 2 and payload[-1] & 15:
                raise ValueError('wrong bit address or padding')
        elif spec.name in MEMORY.bits:
            MEMORY.read_words_as_bytes(spec.name, spec.head_number, count)
        return
    if len(data) < (1 if bits else 2):
        raise ValueError('missing random count')
    if bits:
        widths = [2 if sub == 3 else 1] * data[0]
        pos = 1
    else:
        widths = [2] * data[0] + [4] * data[1]
        pos = 2
    for width in widths:
        spec, pos = wire.parse_device_spec(data, pos, sub)
        if pos + width > len(data):
            raise ValueError('short random entry')
        if bits:
            if spec.name not in MEMORY.bits or int.from_bytes(data[pos:pos + width], 'little') not in (0, 1):
                raise ValueError('invalid bit write')
            MEMORY.read_bits(spec.name, spec.head_number, 1)
        else:
            if spec.name in wire.LONG_VALUE_DEVICES and width != 4:
                raise ValueError('wrong dword service')
            MEMORY.read_words(spec.name, spec.head_number, width // 2)
        pos += width
    if not widths or pos != len(data):
        raise ValueError('invalid random write length')


def dispatch(request):
    if request.command not in SERVICES or request.subcommand not in range(4):
        return wire.build_error(request, wire.EndCode.INVALID_COMMAND)
    if request.command in (wire.Command.BATCH_WRITE, wire.Command.RANDOM_WRITE):
        try:
            check_write(request)
        except ValueError:
            return wire.build_error(request, wire.EndCode.INVALID_REQUEST)
        except IndexError:
            return wire.build_error(request, wire.EndCode.OUT_OF_RANGE)
        except wire.UnknownDeviceCode:
            return wire.build_error(request, wire.EndCode.INVALID_DEVICE_CODE)
    return PLC._dispatch(request)


def exact(stream, length):
    data = bytearray()
    while len(data) < length:
        part = stream.recv(length - len(data))
        if not part:
            raise EOFError('original transport ended')
        data.extend(part)
    return bytes(data)


def legacy(stream):
    """A-compatible 1E has no SLMP header. Use the same device memory and word/bit packers."""
    frame = exact(stream, 12)
    opcode = frame[0]
    if opcode not in range(4) or frame[11]:
        raise ValueError('unsupported 1E frame')
    head, code = struct.unpack_from('<IH', frame, 4)
    count = frame[10] or 256
    bits, writing = not (opcode & 1), opcode >= 2
    command = wire.Command.BATCH_WRITE if writing else wire.Command.BATCH_READ
    payload = exact(stream, (count + 1) // 2 if bits else count * 2) if writing else b''
    result, status = b'', 0
    with MEMORY.lock:
        try:
            device = LEGACY[code]
            if bits and device not in MEMORY.bits:
                raise KeyError(device)
            if not writing:
                result = (wire.pack_bit_response(MEMORY.read_bits(device, head, count)) if bits
                          else MEMORY.read_words_as_bytes(device, head, count))
            elif bits:
                wire.validate_bit_payload_nibbles(payload, count)
                if count % 2 and payload[-1] & 15:
                    raise ValueError('invalid 1E bit padding')
                MEMORY.write_bits(device, head, wire.unpack_bit_payload(payload, count))
            else:
                MEMORY.write_words(device, head, wire.unpack_words_le(payload, count))
        except KeyError:
            status = wire.EndCode.INVALID_COMMAND
        except ValueError:
            status = wire.EndCode.INVALID_REQUEST
        except IndexError:
            status = wire.EndCode.WORD_POINTS_OUT_OF_RANGE
    response = bytes([opcode + 0x80, 0x5b, status & 255]) if status else bytes([opcode + 0x80, 0]) + result
    return frame + payload, command, int(bits), response, status, 'manual-1e'


class Handler(socketserver.BaseRequestHandler):
    """Bound input, record both directions and consume exactly one frame per dispatch."""

    def handle(self):
        self.request.settimeout(5)
        with CLIENT_LOCK:
            CLIENTS.add(self.request)
        try:
            buffer = b''
            while True:
                if args.frame == '1e':
                    raw, command, subcommand, reply, status, implementation = legacy(self.request)
                else:
                    parsed = wire.parse_request(buffer)
                    if parsed is None:
                        if len(buffer) >= FRAME_LIMIT:
                            raise ValueError('oversized SLMP request')
                        data = self.request.recv(FRAME_LIMIT - len(buffer))
                        if not data:
                            raise EOFError('original transport ended')
                        buffer += data
                        continue
                    request, consumed = parsed
                    raw, buffer = buffer[:consumed], buffer[consumed:]
                    if args.frame != f'{int(request.frame_type)}e':
                        raise ValueError('wrong SLMP frame type')
                    command, subcommand = request.command, request.subcommand
                    with MEMORY.lock:
                        reply = dispatch(request)
                    offset = 9 if args.frame == '3e' else 13
                    status = int.from_bytes(reply[offset:offset + 2], 'little')
                    implementation = 'virtualmelsecr'
                    if command == wire.Command.BATCH_READ and subcommand == 2:
                        spec, _ = wire.parse_device_spec(request.payload, 0, subcommand)
                        if spec.name in ('LTN', 'LCN'):
                            implementation = 'manual-long-batch'
                event('EVENT', {'family': args.frame, 'command': command, 'subcommand': subcommand,
                                'requestHex': raw.hex(), 'responseHex': reply.hex(), 'status': status,
                                'implementation': implementation})
                self.request.sendall(reply)
        except (EOFError, OSError) as error:
            event('CLOSED', {'reason': type(error).__name__})
        except (ValueError, wire.UnknownDeviceCode) as error:
            event('INVALID', {'reason': type(error).__name__})
        finally:
            with CLIENT_LOCK:
                CLIENTS.discard(self.request)


class Server(socketserver.ThreadingMixIn, socketserver.TCPServer):
    """At most sixteen independent lab connections own sockets and parser buffers."""
    daemon_threads = False
    block_on_close = True

    def __init__(self, *args, **kwargs):
        self.capacity = threading.BoundedSemaphore(16)
        super().__init__(*args, **kwargs)

    def process_request(self, request, client_address):
        if not self.capacity.acquire(blocking=False):
            self.shutdown_request(request)
            return
        super().process_request(request, client_address)

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.capacity.release()


parser = argparse.ArgumentParser()
parser.add_argument('--port', type=int, default=0)
parser.add_argument('--frame', choices=['1e', '3e', '4e'], required=True)
args = parser.parse_args()
MEMORY = LabMemory({key: min(limit, POINTS) for key, limit in MAX_POINTS.items()})
PLC = Reference(MEMORY, host='127.0.0.1', port=0)
MEMORY.write_words('D', 100, [0x1234])
MEMORY.write_words('D', 110, [0, 0x4148])
MEMORY.write_words('D', 120, [0xfffe, 0x00fe])
MEMORY.write_words('D', 130, [0x6261, 0x0063])
MEMORY.write_bits('M', 100, [True, False, True])
MEMORY.write_words('LTN', 0, [0x5678, 0x1234])
MEMORY.write_bits('LTC', 0, [True])
MEMORY.write_bits('LTS', 0, [True])
MEMORY.write_words('LCN', 0, [0xace0, 0x2468])
MEMORY.write_words('LZ', 0, [0x0304, 0x0102])

print("NG_REFERENCE", json.dumps({
    "entry": sys.executable, "prefix": sys.prefix, "version": sys.version.split()[0],
    "cacheTag": sys.implementation.cache_tag, "isolated": bool(sys.flags.isolated),
    "noBytecode": sys.dont_write_bytecode, "library": vm.__version__,
    "modules": sorted(module.__file__ for name, module in sys.modules.items()
                      if name == "virtualmelsecr" or name.startswith("virtualmelsecr.")),
}), file=sys.stderr, flush=True)

with Server(('127.0.0.1', args.port), Handler) as server:
    stopping = threading.Event()

    def stop(_signum, _frame):
        """Retire the listener and all clients before reading terminal memory."""
        if stopping.is_set():
            return
        stopping.set()
        with CLIENT_LOCK:
            for client in tuple(CLIENTS):
                try:
                    client.shutdown(socket.SHUT_RDWR)
                except OSError as error:
                    event('STOP_SOCKET', {'reason': type(error).__name__})
        threading.Thread(target=server.shutdown, name='mc-peer-stop', daemon=False).start()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    event('READY', {'port': server.server_address[1]})
    server.serve_forever(poll_interval=0.05)

with MEMORY.lock:
    event('FINAL', {'d100': MEMORY.words['D'].get_unsigned(100),
                    'd120': MEMORY.words['D'].get_unsigned(120),
                    'd121': MEMORY.words['D'].get_unsigned(121),
                    'lt0': MEMORY.timer(0).hex(), 'activeConnections': len(CLIENTS)})
