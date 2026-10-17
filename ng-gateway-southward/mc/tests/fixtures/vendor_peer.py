#!/usr/bin/env python3
"""Bounded independent MC binary peer from Mitsubishi SH-080008-AB service tables.

This fixture imports no gateway code. It models allocated device memory, complete command
acceptance and original error responses. It does not represent a physical PLC qualification.
"""
import argparse
import json
import signal
import socket
import socketserver
import struct
import threading

BITS = {0x91, 0x9c, 0x9d, 0x90, 0x92, 0x93, 0x94, 0xa0, 0xc1, 0xc0, 0xc7, 0xc6, 0xc4, 0xc3, 0xa1, 0x98, 0xa2, 0xa3, 0x51, 0x50, 0x59, 0x58, 0x55, 0x54}
WORDS = {0xa9, 0xa8, 0xb4, 0xc2, 0xc8, 0xc5, 0xb5, 0xcc, 0xaf, 0xb0, 0x2c}
LONG_TIMERS = {0x52, 0x5a}
LONG_CONTACTS = {0x51: (0x52, 1), 0x50: (0x52, 0), 0x59: (0x5a, 1), 0x58: (0x5a, 0)}
DWORDS = LONG_TIMERS | {0x56, 0x62}
LEGACY = {0x4420: 0xa8, 0x4d20: 0x90, 0x5820: 0x9c, 0x5920: 0x9d, 0x4220: 0xa0, 0x5720: 0xb4, 0x5220: 0xaf, 0x5453: 0xc1, 0x5443: 0xc0, 0x544e: 0xc2, 0x4353: 0xc4, 0x4343: 0xc3, 0x434e: 0xc5, 0x5a20: 0xcc}
LOCK = threading.Lock()
CLIENT_LOCK = threading.Lock()
CLIENTS = set()
MEMORY = {}
PRINT_LOCK = threading.Lock()

class WireError(Exception):
    """Original peer rejection, without applying an incomplete write."""
    def __init__(self, code=0xc051):
        self.code = code

def event(kind, value):
    """Serialize bounded trace records from independent socket owners."""
    with PRINT_LOCK:
        print(kind + ' ' + json.dumps(value, separators=(',', ':')), flush=True)

def exact(stream, length):
    """Read only the original declared boundary, retaining at most one admitted frame."""
    data = bytearray()
    while len(data) < length:
        part = stream.recv(length - len(data))
        if not part:
            raise EOFError('original transport ended')
        data.extend(part)
    return bytes(data)

def qualify(code, head, count):
    """Explicit allocated memory replaces invented target hardware address ranges."""
    if code not in BITS | WORDS | DWORDS or count <= 0 or head + count > 4096:
        raise WireError()

def bit_value(code, head):
    """Long timer status aliases share the original coupled eight-byte record."""
    if code in LONG_CONTACTS:
        timer, bit = LONG_CONTACTS[code]
        return (MEMORY.get((timer, head), bytes(8))[4] >> bit) & 1
    return MEMORY.get((code, head), 0)

def read_words(code, head, count):
    """Transfer counts retain vendor bit, WORD, long-counter and long-timer units."""
    if code in LONG_CONTACTS or code == 0x62:
        raise WireError(0xc059)
    if code in LONG_TIMERS:
        if count % 4:
            raise WireError()
        qualify(code, head, count // 4)
        return b''.join(MEMORY.get((code, head + index), bytes(8)) for index in range(count // 4))
    if code == 0x56:
        if count % 2:
            raise WireError()
        qualify(code, head, count // 2)
        return b''.join(MEMORY.get((code, head + index), bytes(4)) for index in range(count // 2))
    if code in BITS:
        qualify(code, head, count * 16)
        return b''.join(sum(bit_value(code, head + word * 16 + bit) << bit for bit in range(16)).to_bytes(2, 'little') for word in range(count))
    qualify(code, head, count)
    return b''.join(MEMORY.get((code, head + index), 0).to_bytes(2, 'little') for index in range(count))

def random_value(code, head, width):
    """A native DWORD device consumes one device index, not two device indices."""
    if code in LONG_CONTACTS or code in DWORDS and width != 4:
        raise WireError(0xc059)
    if code in DWORDS:
        qualify(code, head, 1)
        return MEMORY.get((code, head), bytes(8) if code in LONG_TIMERS else bytes(4))[:4]
    return read_words(code, head, width // 2)

def store_bit(code, head, value):
    """Preserve all system-owned long timer status bits during a qualified bit write."""
    if code in LONG_CONTACTS:
        timer, bit = LONG_CONTACTS[code]
        record = bytearray(MEMORY.get((timer, head), bytes(8)))
        record[4] = (record[4] & ~(1 << bit)) | (value << bit)
        MEMORY[(timer, head)] = bytes(record)
    else:
        MEMORY[(code, head)] = value

def store_words(code, head, value, random=False):
    """Apply complete original scalar words only after the whole command validates."""
    if code in DWORDS:
        if code in LONG_TIMERS:
            if not random or len(value) != 4:
                raise WireError(0xc059)
            record = MEMORY.get((code, head), bytes(8))
            MEMORY[(code, head)] = value + record[4:]
        else:
            for index in range(len(value) // 4):
                MEMORY[(code, head + index)] = value[index * 4:index * 4 + 4]
    elif code in BITS:
        for index in range(len(value) * 8):
            store_bit(code, head + index, (value[index // 8] >> (index % 8)) & 1)
    else:
        for index in range(len(value) // 2):
            MEMORY[(code, head + index)] = int.from_bytes(value[index * 2:index * 2 + 2], 'little')

def address(data, offset, extended):
    """Decode explicit subcommand-selected classic or iQ-R address fields."""
    size = 6 if extended else 4
    if offset + size > len(data):
        raise WireError(0xc050)
    if extended:
        head, code = struct.unpack_from('<IH', data, offset)
    else:
        head = int.from_bytes(data[offset:offset + 3], 'little')
        code = data[offset + 3]
    return code, head, offset + size

def service(data, command, subcommand, legacy=False):
    """Validate full command/cardinality before reading or modifying independent memory."""
    extended = subcommand in (2, 3)
    bits = bool(subcommand & 1)
    if subcommand not in (0, 1, 2, 3):
        raise WireError(0xc059)
    writes = []
    if command in (0x0401, 0x1401):
        if legacy:
            if len(data) < 8 or data[7] != 0:
                raise WireError(0xc050)
            head, legacy_code = struct.unpack_from('<IH', data)
            if legacy_code not in LEGACY:
                raise WireError(0xc059)
            code, count, offset = LEGACY[legacy_code], data[6] or 256, 8
        else:
            code, head, offset = address(data, 0, extended)
            if len(data) < offset + 2:
                raise WireError(0xc050)
            count = int.from_bytes(data[offset:offset + 2], 'little')
            offset += 2
        if count == 0 or count > (256 if legacy else 7168 if bits else 960):
            raise WireError()
        if bits:
            if code not in BITS or code in LONG_CONTACTS:
                raise WireError(0xc059)
            qualify(code, head, count)
            if command == 0x0401:
                if len(data) != offset:
                    raise WireError(0xc050)
                return bytes((bit_value(code, head + index) << 4) | (bit_value(code, head + index + 1) if index + 1 < count else 0) for index in range(0, count, 2))
            value = data[offset:]
            if len(value) != (count + 1) // 2 or any(byte >> 4 > 1 or byte & 15 > 1 for byte in value) or count % 2 and value[-1] & 15:
                raise WireError(0xc050)
            writes = [('bit', code, head + index, (value[index // 2] >> (4 if index % 2 == 0 else 0)) & 15) for index in range(count)]
        else:
            observed = read_words(code, head, count)
            if command == 0x0401:
                if len(data) != offset:
                    raise WireError(0xc050)
                return observed
            value = data[offset:]
            if len(value) != len(observed) or code in LONG_TIMERS:
                raise WireError(0xc050)
            writes = [('word', code, head, value)]
    elif command == 0x0403 or command == 0x1402 and not bits:
        if legacy or len(data) < 2:
            raise WireError(0xc059)
        word_count, dword_count = data[:2]
        if word_count + dword_count == 0 or command == 0x0403 and word_count + dword_count > (96 if extended else 192):
            raise WireError()
        if command == 0x1402 and word_count * 12 + dword_count * 14 > (960 if extended else 1920):
            raise WireError()
        offset, result = 2, bytearray()
        for count, width in [(word_count, 2), (dword_count, 4)]:
            for _ in range(count):
                code, head, offset = address(data, offset, extended)
                observed = random_value(code, head, width)
                if command == 0x0403:
                    result.extend(observed)
                else:
                    if offset + width > len(data):
                        raise WireError(0xc050)
                    writes.append(('random', code, head, data[offset:offset + width]))
                    offset += width
        if offset != len(data):
            raise WireError(0xc050)
        if command == 0x0403:
            return bytes(result)
    elif command == 0x1402 and bits:
        if legacy or not data or not 0 < data[0] <= (94 if extended else 188):
            raise WireError()
        offset = 1
        for _ in range(data[0]):
            code, head, offset = address(data, offset, extended)
            qualify(code, head, 1)
            size = 2 if extended else 1
            if code not in BITS or code == 0x98 or offset + size > len(data):
                raise WireError(0xc050)
            value = int.from_bytes(data[offset:offset + size], 'little')
            if value > 1:
                raise WireError(0xc050)
            writes.append(('bit', code, head, value))
            offset += size
        if offset != len(data):
            raise WireError(0xc050)
    else:
        raise WireError(0xc059)
    for kind, code, head, value in writes:
        if kind == 'bit':
            store_bit(code, head, value)
        else:
            store_words(code, head, value, random=kind == 'random')
    return b''

class Handler(socketserver.BaseRequestHandler):
    """One bounded actual TCP association; no request shares decoder state with another."""
    def handle(self):
        self.request.settimeout(5)
        with CLIENT_LOCK:
            CLIENTS.add(self.request)
        try:
            while True:
                first = exact(self.request, 1)
                if first[0] in range(4):
                    header = first + exact(self.request, 3)
                    command = 0x1401 if first[0] >= 2 else 0x0401
                    subcommand = 1 if first[0] % 2 == 0 else 0
                    payload = exact(self.request, 8)
                    points = payload[6] or 256
                    if first[0] >= 2:
                        payload += exact(self.request, (points + 1) // 2 if subcommand == 1 else points * 2)
                    raw, family = header + payload, '1e'
                elif first[0] in (0x50, 0x54):
                    header = first + exact(self.request, 8 if first[0] == 0x50 else 12)
                    if header[1] or first[0] == 0x54 and header[4:6] != bytes(2):
                        raise WireError(0xc050)
                    length = int.from_bytes(header[-2:], 'little')
                    if not 6 <= length <= 4096 - len(header):
                        raise WireError(0xc050)
                    body = exact(self.request, length)
                    command, subcommand = struct.unpack_from('<HH', body, 2)
                    payload, raw = body[6:], header + body
                    family = '3e' if first[0] == 0x50 else '4e'
                else:
                    raise WireError(0xc050)
                with LOCK:
                    try:
                        result = service(payload, command, subcommand, legacy=family == '1e')
                        status = 0
                    except WireError as error:
                        result, status = b'', error.code
                if family == '1e':
                    reply = bytes([first[0] + 0x80, 0]) + result if status == 0 else bytes([first[0] + 0x80, 0x5b, status & 255])
                else:
                    prefix = bytes([0xd0, 0]) if family == '3e' else bytes([0xd4, 0]) + header[2:6]
                    route = header[2:7] if family == '3e' else header[6:11]
                    reply = prefix + route + (len(result) + 2).to_bytes(2, 'little') + status.to_bytes(2, 'little') + result
                event('EVENT', {'family': family, 'command': command, 'subcommand': subcommand, 'requestHex': raw.hex(), 'responseHex': reply.hex(), 'status': status})
                self.request.sendall(reply)
        except (EOFError, OSError) as error:
            event('CLOSED', {'reason': type(error).__name__})
        except WireError as error:
            event('INVALID', {'endCode': error.code})
        finally:
            with CLIENT_LOCK:
                CLIENTS.discard(self.request)

class Server(socketserver.ThreadingMixIn, socketserver.TCPServer):
    """At most sixteen independent lab connections own sockets and parser buffers."""
    allow_reuse_address = True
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

# Initial independently owned wire values; word D100 is the Core scaling/control probe.
MEMORY[(0xa8, 100)] = 0x1234
MEMORY[(0xa8, 110)] = 0
MEMORY[(0xa8, 111)] = 0x4148
MEMORY[(0xa8, 120)] = 0xfffe
MEMORY[(0xa8, 121)] = 0x00fe
MEMORY[(0xa8, 130)] = 0x6261
MEMORY[(0xa8, 131)] = 0x0063
MEMORY[(0x90, 100)] = 1
MEMORY[(0x90, 102)] = 1
MEMORY[(0x52, 0)] = bytes.fromhex('78563412a36a ad9b'.replace(' ', ''))
MEMORY[(0x56, 0)] = bytes.fromhex('e0ac6824')
MEMORY[(0x62, 0)] = bytes.fromhex('04030201')
parser = argparse.ArgumentParser()
parser.add_argument('--port', type=int, default=0)
args = parser.parse_args()
with Server(('127.0.0.1', args.port), Handler) as server:
    stopping = threading.Event()
    def stop(_signum, _frame):
        """Wake the server and all owned readers, then join before the final memory proof."""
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
with LOCK:
    event('FINAL', {'d100': MEMORY.get((0xa8, 100)), 'd120': MEMORY.get((0xa8, 120)), 'd121': MEMORY.get((0xa8, 121)), 'lt0': MEMORY[(0x52, 0)].hex(), 'activeConnections': len(CLIENTS)})
