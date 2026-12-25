"""A tiny agent with no dependencies that follows the AgentCore Runtime container contract."""
import json, os, time, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

count = 0


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def send(self, v, status=200):
        b = json.dumps(v).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        self.send({"status": "Healthy", "time_of_last_update": int(time.time())})

    def do_POST(self):
        global count
        p = json.loads(self.rfile.read(int(self.headers["content-length"])))
        count += 1
        print("handling", p, flush=True)
        if p.get("fail"):
            return self.send({"error": "bad thing"}, 500)
        if p.get("exit"):
            os._exit(1)
        if p.get("stream"):
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("connection", "close")
            self.end_headers()
            for i in range(3):
                self.wfile.write(f"data: {i}\n\n".encode())
                self.wfile.flush()
                time.sleep(0.4)
            self.close_connection = True
            return
        reach = None
        if p.get("reach"):
            reach = json.load(urllib.request.urlopen(os.environ["AWS_ENDPOINT_URL"] + "/_health"))["status"]
        self.send({"count": count, "env": os.environ.get("COLOR"), "reach": reach, "headers": {k.lower(): v for k, v in self.headers.items()}})


if os.environ.get("CRASH"):
    raise SystemExit("cannot find my settings")
time.sleep(0.5)
ThreadingHTTPServer(("0.0.0.0", 8080), H).serve_forever()
