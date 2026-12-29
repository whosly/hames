#!/usr/bin/env python3
"""Fake OpenAI-compatible chat completions server for offline verification.

Runs on 127.0.0.1:8787. Prints every request body it receives, answers the first
request with a bash tool call and the second with final text.
"""
import json
from http.server import BaseHTTPRequestHandler, HTTPServer

state = {"n": 0}


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        body = json.loads(self.rfile.read(length))
        state["n"] += 1
        print("\n=== REQUEST", state["n"], "===", flush=True)
        print(json.dumps(body, ensure_ascii=False, indent=2), flush=True)

        if state["n"] == 1:
            message = {
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "mock-1",
                    "type": "function",
                    "function": {
                        "name": "bash",
                        "arguments": json.dumps({"command": "echo from mock server"}),
                    },
                }],
            }
            finish = "tool_calls"
        else:
            message = {"role": "assistant", "content": "done: mock server saw the tool result"}
            finish = "stop"

        payload = {
            "choices": [{"message": message, "finish_reason": finish}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5},
        }
        data = json.dumps(payload).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, fmt, *args):
        pass


HTTPServer(("127.0.0.1", 8787), Handler).serve_forever()
