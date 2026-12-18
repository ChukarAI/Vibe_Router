#!/usr/bin/env python3
"""Bounds tests for the demo mock upstream (stdlib unittest).

Run: python3 -m unittest examples/demo/test_mock_upstream.py
or:  python3 examples/demo/test_mock_upstream.py
"""
import http.client
import json
import os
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

    def test_handler_has_socket_timeout(self):
        handler = make_handler("mock-backup", True)
        self.assertIsNotNone(handler.timeout)
        self.assertGreater(handler.timeout, 0)


if __name__ == "__main__":
    unittest.main()
