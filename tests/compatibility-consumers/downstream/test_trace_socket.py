#!/usr/bin/env python3
"""Focused tests for the native Watchman protocol tap."""

import asyncio
import json
from pathlib import Path
import tempfile
import unittest

import pywatchman.bser as bser

import trace_socket


class FrameDecoderTests(unittest.TestCase):
    def test_fragmented_bser_and_json_frames(self):
        decoded = []
        decoder = trace_socket.FrameDecoder(decoded.append)
        bser_frame = bser.dumps(["clock", "/fixture"], version=2)
        for chunk in (bser_frame[:2], bser_frame[2:7], bser_frame[7:]):
            decoder.feed(chunk)
        json_frame = b'["version",{}]\n'
        for chunk in (json_frame[:3], json_frame[3:9], json_frame[9:]):
            decoder.feed(chunk)
        self.assertEqual(decoded, [[b"clock", b"/fixture"], ["version", {}]])

    def test_subscription_ack_and_event_are_distinct_trace_rows(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "trace.jsonl"
            trace = trace_socket.ProtocolTrace(path)
            trace.client_frame([b"subscribe", b"/fixture", b"sub"])
            trace.server_frame({b"subscribe": b"sub"})
            trace.server_frame({b"subscription": b"sub", b"files": [{b"name": b"file"}]})
            rows = [json.loads(line) for line in path.read_text().splitlines()]
        self.assertEqual(rows[0]["command"], ["subscribe", "/fixture", "sub"])
        self.assertEqual(rows[0]["response"]["subscribe"], "sub")
        self.assertEqual(rows[1]["received"]["subscription"], "sub")
        self.assertEqual(rows[1]["received"]["files"][0]["name"], "file")


class SocketTransparencyTests(unittest.IsolatedAsyncioTestCase):
    async def test_fragmented_request_and_response_are_forwarded_unchanged(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            upstream = base / "upstream.sock"
            proxy = base / "proxy.sock"
            trace_path = base / "trace.jsonl"
            request = bser.dumps(["version", {}], version=1)
            response = bser.dumps({"version": "fixture"}, version=1)
            received = bytearray()

            async def upstream_client(reader, writer):
                received.extend(await reader.readexactly(len(request)))
                for chunk in (response[:3], response[3:]):
                    writer.write(chunk)
                    await writer.drain()
                writer.close()
                await writer.wait_closed()

            upstream_server = await asyncio.start_unix_server(upstream_client, path=upstream)
            proxy_server = await asyncio.start_unix_server(
                lambda reader, writer: trace_socket.handle_connection(
                    reader, writer, str(upstream), trace_path
                ),
                path=proxy,
            )
            try:
                reader, writer = await asyncio.open_unix_connection(proxy)
                for chunk in (request[:2], request[2:6], request[6:]):
                    writer.write(chunk)
                    await writer.drain()
                forwarded = await reader.readexactly(len(response))
                writer.close()
                await writer.wait_closed()
                self.assertEqual(bytes(received), request)
                self.assertEqual(forwarded, response)
                for _ in range(100):
                    if trace_path.exists() and trace_path.read_text().count("\n") >= 1:
                        break
                    await asyncio.sleep(0.01)
                rows = [json.loads(line) for line in trace_path.read_text().splitlines()]
                self.assertEqual(rows[0]["command"], ["version", {}])
                self.assertEqual(rows[0]["response"]["version"], "fixture")
            finally:
                proxy_server.close()
                upstream_server.close()
                await proxy_server.wait_closed()
                await upstream_server.wait_closed()

    async def test_fragmented_json_request_and_response_are_forwarded_unchanged(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            upstream = base / "upstream.sock"
            proxy = base / "proxy.sock"
            trace_path = base / "trace.jsonl"
            request = b'["version",{}]\n'
            response = b'{"version":"fixture"}\n'
            received = bytearray()

            async def upstream_client(reader, writer):
                received.extend(await reader.readuntil(b"\n"))
                for chunk in (response[:5], response[5:]):
                    writer.write(chunk)
                    await writer.drain()
                writer.close()
                await writer.wait_closed()

            upstream_server = await asyncio.start_unix_server(upstream_client, path=upstream)
            proxy_server = await asyncio.start_unix_server(
                lambda reader, writer: trace_socket.handle_connection(
                    reader, writer, str(upstream), trace_path
                ),
                path=proxy,
            )
            try:
                reader, writer = await asyncio.open_unix_connection(proxy)
                for chunk in (request[:2], request[2:8], request[8:]):
                    writer.write(chunk)
                    await writer.drain()
                forwarded = await reader.readuntil(b"\n")
                writer.close()
                await writer.wait_closed()
                self.assertEqual(bytes(received), request)
                self.assertEqual(forwarded, response)
                for _ in range(100):
                    if trace_path.exists() and trace_path.read_text().count("\n") >= 1:
                        break
                    await asyncio.sleep(0.01)
                rows = [json.loads(line) for line in trace_path.read_text().splitlines()]
                self.assertEqual(rows[0]["command"], ["version", {}])
                self.assertEqual(rows[0]["response"]["version"], "fixture")
            finally:
                proxy_server.close()
                upstream_server.close()
                await proxy_server.wait_closed()
                await upstream_server.wait_closed()


if __name__ == "__main__":
    unittest.main()
