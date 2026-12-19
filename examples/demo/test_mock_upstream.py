#!/usr/bin/env python3
"""Bounds tests for the demo mock upstream (stdlib unittest).

Run: python3 -m unittest examples/demo/test_mock_upstream.py
or:  python3 examples/demo/test_mock_upstream.py
"""
import http.client
import json
import os
import re
import socket
import subprocess
import sys
import threading
import unittest
from http.server import ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mock_upstream import MAX_BODY_BYTES, make_handler  # noqa: E402


class MockUpstreamBoundsTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = ThreadingHTTPServer(
            ("127.0.0.1", 0), make_handler("mock-backup", True)
        )
        cls.port = cls.server.server_address[1]
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def _post_raw(self, content_length):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)
        conn.putrequest("POST", "/v1/chat/completions")
        conn.putheader("Content-Type", "application/json")
        conn.putheader("Content-Length", str(content_length))
        conn.endheaders()
        resp = conn.getresponse()
        body = resp.read()
        conn.close()
        return resp.status, body

    def test_oversized_content_length_rejected_without_reading(self):
        status, _ = self._post_raw(MAX_BODY_BYTES + 1)
        self.assertEqual(status, 413)

    def test_negative_content_length_rejected(self):
        status, _ = self._post_raw(-1)
        self.assertEqual(status, 413)

    def test_invalid_content_length_rejected(self):
        status, _ = self._post_raw("not-a-number")
        self.assertEqual(status, 400)

    def test_normal_request_still_served(self):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)
        payload = json.dumps({"model": "demo-model", "messages": []})
        conn.request(
            "POST",
            "/v1/chat/completions",
            body=payload,
            headers={"Content-Type": "application/json"},
        )
        resp = conn.getresponse()
        body = json.loads(resp.read())
        conn.close()
        self.assertEqual(resp.status, 200)
        self.assertIn("choices", body)

    def test_embeddings_request_served_with_usage(self):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)
        payload = json.dumps({"model": "demo-model", "input": "hello"})
        conn.request(
            "POST",
            "/v1/embeddings",
            body=payload,
            headers={"Content-Type": "application/json"},
        )
        resp = conn.getresponse()
        body = json.loads(resp.read())
        conn.close()
        self.assertEqual(resp.status, 200)
        self.assertEqual(body["data"][0]["embedding"], [0.1, 0.2, 0.3])
        self.assertEqual(body["usage"]["prompt_tokens"], 3)

    def test_handler_has_socket_timeout(self):
        handler = make_handler("mock-backup", True)
        self.assertIsNotNone(handler.timeout)
        self.assertGreater(handler.timeout, 0)


class DemoPreflightPortFreeTest(unittest.TestCase):
    """demo.sh preflight must not false-positive on TIME_WAIT.

    Regression (wave 31): running demo.sh, then immediately
    DEMO_KEEP_RUNNING=1 demo.sh, failed for ~90s because the
    bind check lacked SO_REUSEADDR while the previous run's
    sockets sat in TIME_WAIT. A live listener must still be
    reported busy.
    """

    @classmethod
    def setUpClass(cls):
        demo = os.path.join(os.path.dirname(os.path.abspath(__file__)), "demo.sh")
        with open(demo, encoding="utf-8") as fh:
            script = fh.read()
        match = re.search(r"port_free\(\) \{.*?<<'PYEOF'\n(.*?)\nPYEOF", script, re.S)
        assert match, "port_free heredoc not found in demo.sh"
        cls.snippet = match.group(1)

    def _port_free(self, port):
        return subprocess.run(
            [sys.executable, "-", str(port)],
            input=self.snippet,
            text=True,
            capture_output=True,
            timeout=10,
        ).returncode

    def test_time_wait_port_is_free_but_live_listener_is_not(self):
        server = socket.socket()
        server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        server.bind(("127.0.0.1", 0))
        server.listen(1)
        port = server.getsockname()[1]
        # Live listener: preflight must refuse.
        self.assertNotEqual(self._port_free(port), 0)
        client = socket.create_connection(("127.0.0.1", port), timeout=5)
        accepted, _ = server.accept()
        # Server side closes first -> its socket enters TIME_WAIT
        # on this port, exactly like a finished demo run.
        accepted.close()
        client.close()
        server.close()
        self.assertEqual(self._port_free(port), 0, "TIME_WAIT is not busy")


if __name__ == "__main__":
    unittest.main()
