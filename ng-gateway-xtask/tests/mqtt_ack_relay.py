#!/usr/bin/env python3.13
"""Hold an independent loopback MQTT broker's telemetry PUBACK for a native test."""

import argparse
import asyncio
import json
import signal
from pathlib import Path

MAX_PACKET_BYTES = 1024 * 1024
MAX_CONNECTIONS = 4


async def packet(source):
    first = await source.readexactly(1)
    remaining = 0
    encoded = []
    for offset in range(4):
        byte = await source.readexactly(1)
        encoded.append(byte)
        remaining += (byte[0] & 127) << (7 * offset)
        if byte[0] < 128:
            if remaining > MAX_PACKET_BYTES:
                raise ValueError("The loopback packet exceeds the test frame bound")
            return first + b"".join(encoded), await source.readexactly(remaining)
    raise ValueError("Invalid MQTT Remaining Length")


def telemetry_identifier(header, application):
    if header[0] >> 4 != 3 or (header[0] >> 1) & 3 != 1 or len(application) < 4:
        return None
    topic_end = 2 + int.from_bytes(application[:2], "big")
    if topic_end + 2 > len(application) or not application[2:topic_end].endswith(b"/telemetry"):
        return None
    return application[topic_end : topic_end + 2]


async def copy_packets(source, destination, tracked, *, uplink, seen, release):
    while True:
        header, payload = await packet(source)
        if uplink:
            identifier = telemetry_identifier(header, payload)
            if identifier is not None:
                tracked.add(identifier)
                if len(tracked) > 128:
                    raise ValueError("Too many telemetry packets are awaiting acknowledgement")
        elif header[0] >> 4 == 4 and payload in tracked:
            if not seen.exists():
                seen.write_bytes(payload)
            async with asyncio.timeout(12):
                while not release.is_file():
                    await asyncio.sleep(0.005)
            tracked.remove(payload)
        destination.write(header)
        destination.write(payload)
        await destination.drain()


async def serve(port, seen, release):
    connections = set()
    stopped = asyncio.Event()

    async def connected(reader, writer):
        current = asyncio.current_task()
        if len(connections) >= MAX_CONNECTIONS:
            writer.close()
            return
        connections.add(current)
        broker_writer = None
        try:
            broker_reader, broker_writer = await asyncio.open_connection("127.0.0.1", port)
            tracked = set()
            tasks = [
                asyncio.create_task(
                    copy_packets(reader, broker_writer, tracked, uplink=True, seen=seen, release=release)
                ),
                asyncio.create_task(
                    copy_packets(broker_reader, writer, tracked, uplink=False, seen=seen, release=release)
                ),
            ]
            try:
                done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                for task in done:
                    task.result()
            finally:
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
        except (asyncio.IncompleteReadError, ConnectionError):
            # An owned client can tear down either half after its terminal assertion.
            pass
        finally:
            writer.close()
            if broker_writer is not None:
                broker_writer.close()
            connections.discard(current)

    loop = asyncio.get_running_loop()
    for notification in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(notification, stopped.set)
    async with await asyncio.start_server(connected, "127.0.0.1", 0) as server:
        listen = server.sockets[0].getsockname()[1]
        print(json.dumps({"port": listen, "broker_port": port}), flush=True)
        await stopped.wait()
    pending = list(connections)
    for connection in pending:
        connection.cancel()
    await asyncio.gather(*pending, return_exceptions=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--broker-port", required=True, type=int)
    parser.add_argument("--seen", required=True, type=Path)
    parser.add_argument("--release", required=True, type=Path)
    args = parser.parse_args()
    if not 0 < args.broker_port < 65536 or args.seen.exists() or args.release.exists():
        parser.error("Use the owned loopback broker and unused marker paths")
    asyncio.run(serve(args.broker_port, args.seen, args.release))


if __name__ == "__main__":
    main()
