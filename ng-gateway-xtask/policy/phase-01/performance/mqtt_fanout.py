#!/usr/bin/env python3.13
"""Observe an independent broker's original PUBACK on the registered fan-out routes."""

import argparse
import asyncio
from contextlib import AsyncExitStack, ExitStack
import json
from os import getpid
from pathlib import Path
import signal
import sys
from time import monotonic_ns

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tests"))
from mqtt_ack_relay import packet, telemetry_identifier

MAX_PENDING = 16
MAX_PAYLOAD_BYTES = 64 * 1024
MAX_CONNECTIONS_PER_LANE = 2
MAX_LANE_RECORDS = 1024
SCALED_LANE_RECORDS = 32_768
SCALED_PENDING_PACKETS = 256
MAX_LANE_BYTES = 64 * 1024 * 1024


async def relay(broker_port, destination, lanes, slow_ms, max_records, max_pending):
    """Keep independent loopback connections and bound the observation buffers."""
    active = set()
    stopped = asyncio.Event()
    counts = [0] * lanes
    bytes_written = [0] * lanes
    next_connection = 0
    failure = None

    async def connected(lane, reader, writer, samples):
        """Preserve original packets; hold only the registered slow route's acknowledgements."""
        nonlocal failure, next_connection
        connection = next_connection
        next_connection += 1
        owner = asyncio.current_task(), lane
        upstream = None
        active.add(owner)
        try:
            if sum(1 for _, existing in active if existing == lane) > MAX_CONNECTIONS_PER_LANE:
                raise ValueError("A loopback MQTT lane exceeded its connection bound")
            broker, upstream = await asyncio.open_connection("127.0.0.1", broker_port)
            pending = {}

            async def send():
                while True:
                    header, body = await packet(reader)
                    identifier = telemetry_identifier(header, body)
                    if identifier is not None:
                        payload = body[4 + int.from_bytes(body[:2], "big"):]
                        if identifier in pending:
                            raise ValueError("A live MQTT packet ID was repeated before acknowledgement")
                        if len(pending) >= max_pending:
                            raise ValueError(f"The MQTT trace exceeded {max_pending} pending packets")
                        if len(payload) > MAX_PAYLOAD_BYTES:
                            raise ValueError(f"The actual MQTT payload exceeded {MAX_PAYLOAD_BYTES} bytes")
                        pending[identifier] = {"connection": connection, "lane": lane,
                                               "packet": int.from_bytes(identifier, "big"),
                                               "sent_ns": monotonic_ns(), "payload": payload.decode()}
                    upstream.write(header + body)
                    await upstream.drain()

            async def receive():
                while True:
                    header, body = await packet(broker)
                    record = None
                    if header[0] >> 4 == 4:
                        record = pending.pop(body, None)
                        if record is not None:
                            record["broker_ack_ns"] = monotonic_ns()
                            if lane == 1 and slow_ms:
                                await asyncio.sleep(slow_ms / 1000)
                    writer.write(header + body)
                    await writer.drain()
                    if record is not None:
                        record["ack_ns"] = monotonic_ns()
                        line = json.dumps(record, separators=(",", ":")) + "\n"
                        if counts[lane] >= max_records or bytes_written[lane] + len(line) > MAX_LANE_BYTES:
                            raise ValueError("The original broker acknowledgement trace exceeded its bound")
                        samples.write(line)
                        samples.flush()
                        counts[lane] += 1
                        bytes_written[lane] += len(line)

            tasks = [asyncio.create_task(send()), asyncio.create_task(receive())]
            try:
                done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                for task in done:
                    task.result()
            finally:
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
        except (asyncio.IncompleteReadError, ConnectionError):
            # The test stops the installed apps after their original deliveries retire.
            pass
        except ValueError as error:
            failure = failure or error
            stopped.set()
        finally:
            writer.close()
            if upstream is not None:
                upstream.close()
            active.remove(owner)

    loop = asyncio.get_running_loop()
    for notification in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(notification, stopped.set)
    with ExitStack() as files:
        async with AsyncExitStack() as sockets:
            ports = []
            for lane in range(lanes):
                output = files.enter_context((destination / f"lane-{lane}.jsonl").open("x"))
                server = await asyncio.start_server(
                    lambda reader, writer, lane=lane, output=output: connected(lane, reader, writer, output),
                    "127.0.0.1", 0,
                )
                await sockets.enter_async_context(server)
                ports.append(server.sockets[0].getsockname()[1])
            print(json.dumps({"ports": ports, "pid": getpid(), "broker_port": broker_port,
                              "slow_ack_delay_ms": slow_ms, "max_lane_records": max_records,
                              "max_pending_packets": max_pending}), flush=True)
            await stopped.wait()
            tasks = [task for task, _ in active]
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
    if failure is not None:
        raise failure


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--broker-port", required=True, type=int)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--lanes", type=int, choices=(1, 2, 4, 16), required=True)
    parser.add_argument("--slow-ack-delay-ms", type=int, choices=(0, 500), required=True)
    parser.add_argument("--max-lane-records", type=int, choices=(MAX_LANE_RECORDS, SCALED_LANE_RECORDS),
                        default=MAX_LANE_RECORDS)
    parser.add_argument("--max-pending-packets", type=int, choices=(MAX_PENDING, SCALED_PENDING_PACKETS),
                        default=MAX_PENDING)
    args = parser.parse_args()
    if args.lanes != 1 and (args.max_lane_records != MAX_LANE_RECORDS or args.max_pending_packets != MAX_PENDING):
        parser.error("The scaled acknowledgement recorder is for one independent destination")
    if not 0 < args.broker_port < 65536 or (args.lanes == 2) != (args.slow_ack_delay_ms == 500):
        parser.error("The loopback address or delivery schedule does not match the registered workload")
    asyncio.run(relay(args.broker_port, args.output, args.lanes, args.slow_ack_delay_ms,
                      args.max_lane_records, args.max_pending_packets))


if __name__ == "__main__":
    main()
