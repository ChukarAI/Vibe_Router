#!/usr/bin/env python3
"""Mock OpenAI-compatible upstreams for the Vibe Router demo.

Stdlib only, no keys, no network beyond loopback:

  127.0.0.1:20151  mock-primary  -- always answers 503
  127.0.0.1:20152  mock-backup   -- healthy JSON + SSE streaming
  127.0.0.1:20153  mock-peer     -- healthy; second round-robin member

Handles POST */chat/completions, POST */embeddings, and GET */models. Run directly, or
let demo.sh start it. Optional argv: primary_port backup_port peer_port.
"""
import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

def text_for(name):
    return f"Hello from the {name} upstream, routed by Vibe Router."

# Demo requests are tiny; anything larger is a client bug (or a
# probe). Reject instead of buffering unbounded input.
MAX_BODY_BYTES = 1024 * 1024
# Per-connection socket timeout: a client that stalls mid-body
# must not pin a handler thread forever.
SOCKET_TIMEOUT_SECS = 10


def make_handler(name, healthy):
    class Handler(BaseHTTPRequestHandler):
        timeout = SOCKET_TIMEOUT_SECS

        def log_message(self, fmt, *args):
            print(f"[{name}] {self.command} {self.path}", flush=True)

        def _json(self, code, obj):
            body = json.dumps(obj).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            if self.path.endswith("/models"):
                self._json(200, {"object": "list", "data": [
                    {"id": "demo-model", "object": "model", "owned_by": name}]})
            else:
                self._json(404, {"error": {"message": "not found",
                                            "type": "invalid_request_error"}})

        def do_POST(self):
            # Only the two documented endpoints exist
            # (wave 92 batch C): an unknown POST path used
            # to fall through to a chat completion, so a
            # mistyped route read as a healthy upstream.
            if not (self.path.endswith("/chat/completions")
                    or self.path.endswith("/embeddings")):
                self._json(404, {"error": {"message": "not found",
                                            "type": "invalid_request_error"}})
                return
            raw_length = self.headers.get("Content-Length")
            try:
                n = int(raw_length) if raw_length is not None else 0
            except ValueError:
                self._json(400, {"error": {"message": "invalid Content-Length",
                                            "type": "invalid_request_error"}})
                return
            if n < 0 or n > MAX_BODY_BYTES:
                self._json(413, {"error": {"message": "request body too large",
                                            "type": "invalid_request_error"}})
                return
            # Invalid or non-object JSON is a client error,
            # not an empty request (wave 92 batch C): it
            # used to be swallowed into `{}` and served a
            # completion, and a JSON array crashed the
            # handler on `req.get`.
            try:
                req = json.loads(self.rfile.read(n))
            except (json.JSONDecodeError, UnicodeDecodeError):
                self._json(400, {"error": {"message": "invalid JSON body",
                                            "type": "invalid_request_error"}})
                return
            if not isinstance(req, dict):
                self._json(400, {"error": {
                    "message": "JSON body must be an object",
                    "type": "invalid_request_error"}})
                return
            if not healthy:
                self._json(503, {"error": {
                    "message": "mock primary is down (demo failover)",
                    "type": "server_error", "code": "overloaded"}})
                return
            model = req.get("model", "demo-model")
            if self.path.endswith("/embeddings"):
                self._json(200, {"object": "list", "model": model,
                                 "data": [{"object": "embedding", "index": 0,
                                           "embedding": [0.1, 0.2, 0.3]}],
                                 "usage": {"prompt_tokens": 3,
                                           "total_tokens": 3}})
                return
            words = text_for(name).split(" ")
            usage = {"prompt_tokens": 12, "completion_tokens": len(words),
                     "total_tokens": 12 + len(words)}
            if req.get("stream"):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.end_headers()
                for i, word in enumerate(words):
                    # First chunk carries role AND its content word:
                    # a role-only first chunk would silently drop
                    # "Hello" from the reassembled stream.
                    delta = {"content": word + (" " if i < len(words) - 1 else "")}
                    if i == 0:
                        delta = {"role": "assistant", **delta}
                    chunk = {"id": "chatcmpl-demo",
                             "object": "chat.completion.chunk",
                             "created": int(time.time()), "model": model,
                             "choices": [{"index": 0, "finish_reason": None,
                                          "delta": delta}]}
                    self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
                    self.wfile.flush()
                    time.sleep(0.05)
                done = {"id": "chatcmpl-demo",
                        "object": "chat.completion.chunk",
                        "created": int(time.time()), "model": model,
                        "choices": [{"index": 0, "finish_reason": "stop",
                                     "delta": {}}],
                        "usage": usage}
                self.wfile.write(
                    f"data: {json.dumps(done)}\n\ndata: [DONE]\n\n".encode())
                self.wfile.flush()
            else:
                self._json(200, {"id": "chatcmpl-demo",
                                 "object": "chat.completion",
                                 "created": int(time.time()), "model": model,
                                 "choices": [{"index": 0,
                                              "finish_reason": "stop",
                                              "message": {"role": "assistant",
                                                          "content": text_for(name)}}],
                                 "usage": usage})

    return Handler


if __name__ == "__main__":
    primary_port = int(sys.argv[1]) if len(sys.argv) > 1 else 20151
    backup_port = int(sys.argv[2]) if len(sys.argv) > 2 else 20152
    peer_port = int(sys.argv[3]) if len(sys.argv) > 3 else 20153
    for port, name, healthy in [(primary_port, "mock-primary", False),
                                (backup_port, "mock-backup", True),
                                (peer_port, "mock-peer", True)]:
        server = ThreadingHTTPServer(("127.0.0.1", port),
                                     make_handler(name, healthy))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        print(f"{name} on 127.0.0.1:{port} healthy={healthy}", flush=True)
    threading.Event().wait()
