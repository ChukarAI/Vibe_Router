#!/usr/bin/env python3
"""Bounds tests for the demo mock upstream (stdlib unittest).

Run: python3 -m unittest examples/demo/test_mock_upstream.py
or:  python3 examples/demo/test_mock_upstream.py
"""
import http.client
import json
from http.server import BaseHTTPRequestHandler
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

    def _post_body(self, path, body):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)
        conn.request(
            "POST", path, body=body,
            headers={"Content-Type": "application/json"},
        )
        resp = conn.getresponse()
        payload = resp.read()
        conn.close()
        return resp.status, payload

    def test_invalid_json_rejected_400(self):
        # Wave 92 batch C: invalid JSON used to be
        # swallowed into `{}` and served a completion.
        for body in (b"{not json", b"", b"\xff\xfe"):
            status, payload = self._post_body("/v1/chat/completions", body)
            self.assertEqual(status, 400, body)
            self.assertIn(b"invalid JSON", payload)

    def test_non_object_json_rejected_400(self):
        # A JSON array used to crash the handler on
        # `req.get`; scalars are not requests either.
        for body in (b"[]", b'"hello"', b"42", b"null", b"true"):
            status, payload = self._post_body("/v1/chat/completions", body)
            self.assertEqual(status, 400, body)
            self.assertIn(b"must be an object", payload)
        status, _ = self._post_body("/v1/embeddings", b"[]")
        self.assertEqual(status, 400)

    def test_unknown_post_path_404(self):
        # An unknown POST used to fall through to a chat
        # completion, reading as a healthy upstream.
        for path in ("/v1/unknown", "/v1/chat", "/nope"):
            status, payload = self._post_body(
                path, json.dumps({"model": "demo-model"}).encode())
            self.assertEqual(status, 404, path)
            self.assertNotIn(b"choices", payload)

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


REPO_ROOT = os.path.abspath(
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))


def _script_env(**extra):
    env = dict(os.environ)
    for name in ("http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY",
                 "all_proxy", "ALL_PROXY"):
        env.pop(name, None)
    env["no_proxy"] = "127.0.0.1,localhost"
    env["NO_PROXY"] = env["no_proxy"]
    env.update(extra)
    return env


class ScriptArgumentContractTest(unittest.TestCase):
    """demo.sh / proof.sh argument contracts (wave 92 C).

    `--help` used to run the proof with the model named
    "--help" (real requests) and be treated as a binary
    path by the demo; extra arguments were silently
    ignored by both while they ran.
    """

    def _run(self, script, args, **env):
        return subprocess.run(
            ["bash", os.path.join(REPO_ROOT, script), *args],
            capture_output=True, text=True, timeout=30,
            env=_script_env(**env))

    def test_demo_help_and_extra_args(self):
        out = self._run("examples/demo/demo.sh", ["--help"])
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("Usage:", out.stdout)
        for args in (["a", "b"], ["--bogus"], ["--help", "x"]):
            out = self._run("examples/demo/demo.sh", args)
            self.assertEqual(out.returncode, 2, args)
            self.assertIn("Usage:", out.stderr)

    def test_proof_help_and_extra_args_make_no_requests(self):
        hits = []

        class Counting(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def do_GET(self):
                hits.append(self.path)
                self.send_response(200)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"{}")

            do_POST = do_GET

        server = ThreadingHTTPServer(("127.0.0.1", 0), Counting)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            url = f"http://127.0.0.1:{server.server_address[1]}"
            out = self._run("scripts/proof.sh", ["--help"],
                            VIBE_ROUTER_URL=url)
            self.assertEqual(out.returncode, 0, out.stderr)
            self.assertIn("Usage:", out.stdout)
            for args in (["a", "b"], ["--bogus"], ["--help", "x"]):
                out = self._run("scripts/proof.sh", args,
                                VIBE_ROUTER_URL=url)
                self.assertEqual(out.returncode, 2, args)
                self.assertIn("Usage:", out.stderr)
            self.assertEqual(hits, [], "usage paths must not request")
        finally:
            server.shutdown()
            server.server_close()


class ProofStubTest(unittest.TestCase):
    """proof.sh against a stub router (wave 92 batch C):
    a query-carrying BASE refused by name with the
    pasted secret never printed, and a per-choice
    error or finish_reason "error" is a stream
    failure, not a clean finish. Wave 151 batch C:
    the stub states the honest shapes proof.sh now
    judges (four ready roles, closed header
    vocabulary with no Server/Date, full inference
    bodies), so the clean run is a real 9/9.
    """

    stream_mode = "clean"

    @classmethod
    def setUpClass(cls):
        outer = cls

        class Stub(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _send(self, obj, headers=(),
                      ctype="application/json"):
                body = obj if isinstance(obj, bytes) else json.dumps(obj).encode()
                # send_response_only: the Server/Date
                # pair send_response adds is outside
                # the closed header vocabulary proof.sh
                # judges (wave 139/140 batch C).
                self.send_response_only(200)
                self.send_header("Content-Type", ctype)
                for name, value in headers:
                    self.send_header(name, value)
                if ctype == "text/event-stream":
                    # The stream states chunked framing;
                    # a content-length on it is judged
                    # malformed (wave 139 batch C).
                    self.send_header("Transfer-Encoding",
                                     "chunked")
                    self.end_headers()
                    self.wfile.write(
                        b"%x\r\n%s\r\n0\r\n\r\n"
                        % (len(body), body))
                else:
                    self.send_header("Content-Length",
                                     str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)

            @staticmethod
            def _inference_headers():
                return [("x-vibe-request-id", "vr_stub"),
                        ("x-request-id", "vr_stub"),
                        ("x-vibe-router-provider", "stub"),
                        ("x-vr-provider", "stub")]

            def do_GET(self):
                path = self.path
                if "/health/live" in path or "/health/ready" in path:
                    self._send({"status": "ok"})
                elif "/v1/assignment" in path:
                    role = {"model": "m", "status": "ready",
                            "readiness": {
                                "basis": "observed_success"}}
                    self._send({"roles": {
                        r: dict(role) for r in
                        ("boss", "code", "debug", "chat")}})
                elif "/v1/models" in path:
                    self._send({"object": "list", "data": [{
                        "id": "m", "object": "model",
                        "tier": "strong",
                        "latency_p50_ms": 10}]})
                elif "/api/usage/recent" in path:
                    self._send({"rows": [{
                        "request_id": "vr_stub",
                        "status": 200, "error_code": None,
                        "requested_model": "m",
                        "operation": "chat",
                        "provider": "stub",
                        "prompt_tokens": 5,
                        "completion_tokens": 1}]})
                else:
                    self._send({})

            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                req = json.loads(self.rfile.read(length) or b"{}")
                path = self.path
                if "/v1/responses" in path:
                    self._send({
                        "id": "resp_1", "object": "response",
                        "model": "m", "status": "completed",
                        "incomplete_details": None,
                        "output": [{
                            "id": "msg_0", "type": "message",
                            "role": "assistant",
                            "status": "completed",
                            "content": [{
                                "type": "output_text",
                                "text": "OK",
                                "annotations": [],
                                "logprobs": []}]}],
                        "output_text": "OK",
                        "usage": {"input_tokens": 5,
                                  "output_tokens": 1,
                                  "total_tokens": 6,
                                  "cost_micros": 0,
                                  "cost": 0}},
                        headers=self._inference_headers())
                elif "/v1/messages" in path:
                    self._send({
                        "id": "msg_1", "type": "message",
                        "role": "assistant", "model": "m",
                        "stop_reason": "end_turn",
                        "stop_sequence": None,
                        "content": [{"type": "text",
                                     "text": "OK"}],
                        "usage": {"input_tokens": 5,
                                  "output_tokens": 1}},
                        headers=self._inference_headers())
                elif req.get("stream"):
                    def frame(delta, finish, **extra):
                        choice = {"index": 0, "delta": delta,
                                  "finish_reason": finish}
                        choice.update(extra)
                        return {"id": "chatcmpl-1",
                                "object":
                                    "chat.completion.chunk",
                                "model": "m",
                                "choices": [choice]}

                    frames = {
                        "clean": [
                            frame({"role": "assistant",
                                   "content": "OK"}, None),
                            frame({}, "stop"),
                        ],
                        "choice_error": [
                            frame({"content": "OK"}, "stop",
                                  error={"message": "boom"}),
                        ],
                        "finish_error": [
                            frame({"content": "OK"}, "error"),
                        ],
                    }[outer.stream_mode]
                    body = "".join(
                        f"data: {json.dumps(f)}\n\n" for f in frames
                    ) + "data: [DONE]\n\n"
                    self._send(body.encode(),
                               headers=self._inference_headers(),
                               ctype="text/event-stream")
                else:
                    self._send(
                        {"id": "chatcmpl-1",
                         "object": "chat.completion",
                         "model": "m",
                         "choices": [{
                             "index": 0,
                             "message": {
                                 "role": "assistant",
                                 "content": "OK"},
                             "finish_reason": "stop"}],
                         "usage": {"prompt_tokens": 5,
                                   "completion_tokens": 1,
                                   "total_tokens": 6,
                                   "cost_micros": 0,
                                   "cost": 0}},
                        headers=self._inference_headers())

        cls.server = ThreadingHTTPServer(("127.0.0.1", 0), Stub)
        cls.port = cls.server.server_address[1]
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def _proof(self, base):
        return subprocess.run(
            ["bash", os.path.join(REPO_ROOT, "scripts/proof.sh"), "m"],
            capture_output=True, text=True, timeout=60,
            env=_script_env(VIBE_ROUTER_URL=base, PROOF_TIMEOUT="10"))

    def test_clean_stream_passes_and_query_base_refused(self):
        # Wave 151 batch C: this test still expected a
        # query-carrying base URL to be accepted and
        # redacted, but proof.sh has refused a query or
        # fragment by name since wave 94 (it mangles
        # every request path), so the suite was red on
        # main. The clean stream passes on the bare
        # base; the query base is refused before any
        # request and the pasted secret never prints.
        type(self).stream_mode = "clean"
        out = self._proof(f"http://127.0.0.1:{self.port}")
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        self.assertIn("PASS stream", out.stdout)
        self.assertIn(f"http://127.0.0.1:{self.port}", out.stdout)
        base = (f"http://user:s3cr3t@127.0.0.1:{self.port}"
                "?token=s3cr3t")
        out = self._proof(base)
        self.assertEqual(out.returncode, 1, out.stdout + out.stderr)
        self.assertIn("must not contain a query string",
                      out.stdout + out.stderr)
        self.assertNotIn("s3cr3t", out.stdout + out.stderr)

    def test_choice_error_is_stream_failure(self):
        type(self).stream_mode = "choice_error"
        out = self._proof(f"http://127.0.0.1:{self.port}")
        self.assertEqual(out.returncode, 1, out.stdout)
        self.assertIn("FAIL stream", out.stdout)
        self.assertIn("error-frame", out.stdout)

    def test_finish_reason_error_is_stream_failure(self):
        type(self).stream_mode = "finish_error"
        out = self._proof(f"http://127.0.0.1:{self.port}")
        self.assertEqual(out.returncode, 1, out.stdout)
        self.assertIn("FAIL stream", out.stdout)
        self.assertIn("error-frame", out.stdout)


if __name__ == "__main__":
    unittest.main()
