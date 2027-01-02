#!/usr/bin/env python3
"""Stands in for llama-server in tests: takes its arguments and speaks its HTTP API, without a model.

Embeddings are word counts, so texts with the same words are close to each other. Every chat
answer is the same. With STAND_IN_NO_GPU set, it exits at once if it is told to use one, as
llama-server does when the graphics driver doesn't work.
"""
import hashlib
import json
import os
import re
import socketserver
import sys
from http.server import BaseHTTPRequestHandler

ANSWER = "It is in your notes [1]."


def argument(name):
    return sys.argv[sys.argv.index(name) + 1]


def embedding(text):
    vector = [0.0] * 1024
    for word in re.findall(r"\w+", text.lower()):
        vector[int(hashlib.md5(word.encode()).hexdigest(), 16) % 1024] += 1.0
    length = sum(x * x for x in vector) ** 0.5 or 1.0
    return [x / length for x in vector]


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, body, kind="application/json"):
        body = body.encode()
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.reply('{"status": "ok"}')

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/v1/embeddings":
            # A real one answers chat or embeddings, depending on how it was started.
            assert "--embedding" in sys.argv
            texts = request["input"] if isinstance(request["input"], list) else [request["input"]]
            self.reply(json.dumps({"data": [{"index": i, "embedding": embedding(t)} for i, t in enumerate(texts)]}))
        elif request.get("stream"):
            delta = json.dumps({"choices": [{"index": 0, "delta": {"content": ANSWER}}]})
            self.reply(f"data: {delta}\n\ndata: [DONE]\n\n", "text/event-stream")
        else:
            message = {"role": "assistant", "content": ANSWER}
            self.reply(json.dumps({"choices": [{"index": 0, "message": message, "finish_reason": "stop"}]}))


class Server(socketserver.ThreadingTCPServer):  # HTTPServer looks up the host's name, which can take seconds on a Mac
    allow_reuse_address = True
    daemon_threads = True


if os.environ.get("STAND_IN_NO_GPU") and argument("-ngl") != "0":
    sys.exit("no usable GPU")
Server(("127.0.0.1", int(argument("--port"))), Handler).serve_forever()
