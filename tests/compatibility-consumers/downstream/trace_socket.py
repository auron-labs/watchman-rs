"""Byte-transparent Watchman socket observer for native protocol clients."""

import asyncio
from collections import deque
import json
from pathlib import Path
import signal
import sys

import pywatchman.bser as bser

sys.path.insert(0, str(Path(__file__).resolve().parent))
import trace_clients


class FrameDecoder:
    """Decode complete BSER or newline-delimited JSON frames from chunks."""

    def __init__(self, on_frame):
        self.buffer = bytearray()
        self.on_frame = on_frame

    def feed(self, data):
        self.buffer.extend(data)
        while self.buffer:
            if self.buffer[0] == 0:
                if len(self.buffer) < 2:
                    return
                if self.buffer[1] in (1, 2):
                    try:
                        _, _, frame_length = bser.pdu_info(bytes(self.buffer))
                    except ValueError:
                        # pdu_info reports incomplete BSER headers as ValueError.
                        # A valid header is at most 16 bytes; beyond that it is
                        # malformed, not a fragment that can become valid.
                        if len(self.buffer) <= 16:
                            return
                        raise
                    if len(self.buffer) < frame_length:
                        return
                    frame = bytes(self.buffer[:frame_length])
                    del self.buffer[:frame_length]
                    self.on_frame(bser.loads(frame, mutable=True))
                    continue

            newline = self.buffer.find(b"\n")
            if newline < 0:
                return
            frame = bytes(self.buffer[:newline])
            del self.buffer[: newline + 1]
            self.on_frame(json.loads(frame))


class ProtocolTrace:
    """Pair request/reply frames and distinguish Watchman subscription pushes."""

    def __init__(self, trace_path):
        self.trace_path = Path(trace_path)
        self.pending = deque()

    def _record(self, value):
        row = trace_clients.clean(value)
        with self.trace_path.open("a") as output:
            output.write(json.dumps(row, default=repr) + "\n")

    def client_frame(self, value):
        self.pending.append(trace_clients.clean(value))

    def server_frame(self, value):
        response = trace_clients.clean(value)
        if isinstance(response, dict) and ("subscription" in response or "log" in response):
            self._record({"received": response})
        elif self.pending:
            command = self.pending.popleft()
            error = response.get("error") if isinstance(response, dict) else None
            self._record({"command": command, "response": response,
                          "exit_code": int(error is not None), **({"error": error} if error else {})})


def log_event(event, **details):
    print(json.dumps({"event": event, **details}, default=str), flush=True)


async def relay(reader, writer, peer, decoder):
    while True:
        chunk = await reader.read(65536)
        if not chunk:
            return "eof"
        peer.write(chunk)
        await peer.drain()
        try:
            decoder.feed(chunk)
        except Exception as error:
            # Observation must never rewrite or stall bytes sent to either peer.
            log_event("decode_error", error=repr(error))


async def handle_connection(client_reader, client_writer, upstream_path, trace_path):
    peer_writer = None
    trace = ProtocolTrace(trace_path)
    try:
        try:
            peer_reader, peer_writer = await asyncio.open_unix_connection(upstream_path)
        except OSError as error:
            log_event("upstream_connect_error", error=repr(error))
            return

        log_event("connected", upstream=upstream_path)
        client_decoder = FrameDecoder(trace.client_frame)
        server_decoder = FrameDecoder(trace.server_frame)
        tasks = {
            asyncio.create_task(relay(client_reader, client_writer, peer_writer, client_decoder)),
            asyncio.create_task(relay(peer_reader, peer_writer, client_writer, server_decoder)),
        }
        done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
        reason = next((task.result() for task in done if not task.cancelled()), "closed")
        for task in pending:
            task.cancel()
        await asyncio.gather(*pending, return_exceptions=True)
        log_event("disconnected", reason=reason)
    except (OSError, asyncio.CancelledError) as error:
        log_event("connection_closed", error=repr(error))
        if isinstance(error, asyncio.CancelledError):
            raise
    finally:
        client_writer.close()
        await client_writer.wait_closed()
        if peer_writer is not None:
            peer_writer.close()
            await peer_writer.wait_closed()


async def serve(proxy_path, upstream_path, trace_path):
    proxy_path = Path(proxy_path)
    proxy_path.parent.mkdir(parents=True, exist_ok=True)
    server = await asyncio.start_unix_server(
        lambda reader, writer: handle_connection(reader, writer, upstream_path, trace_path),
        path=proxy_path,
    )
    stopping = asyncio.Event()
    loop = asyncio.get_running_loop()
    loop.add_signal_handler(signal.SIGTERM, stopping.set)
    log_event("ready", proxy=str(proxy_path), upstream=upstream_path)
    async with server:
        await stopping.wait()
    proxy_path.unlink(missing_ok=True)


if __name__ == "__main__":
    asyncio.run(serve(sys.argv[1], sys.argv[2], sys.argv[3]))
