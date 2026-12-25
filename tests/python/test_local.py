"""The parts that are ours rather than AWS's: seed file, model settings, console."""
import json, threading, urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest
from conftest import client


def call(url, method="GET", body=None, **headers):
    req = urllib.request.Request(url, method=method, data=None if body is None else json.dumps(body).encode(), headers=headers)
    try:
        with urllib.request.urlopen(req) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


@pytest.fixture
def ollama():
    """Stands in for Ollama: same endpoints and response shapes."""
    class H(BaseHTTPRequestHandler):
        def reply(self, v, status=200):
            b = json.dumps(v).encode()
            self.send_response(status)
            self.send_header("content-length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)

        def do_GET(self):
            self.reply({"/api/version": {"version": "9.9"}, "/api/tags": {"models": [{"name": "m:8b", "size": 5}]}}[self.path])

        def do_POST(self):
            req = json.loads(self.rfile.read(int(self.headers["content-length"])))
            if req["model"] == "missing":
                return self.reply({"error": "model 'missing' not found"}, 404)
            calls = [] if req["model"] == "chatty" else [{"function": {"name": "get_weather", "arguments": {"city": "Paris"}}}]
            self.reply({"message": {"role": "assistant", "content": "", "tool_calls": calls}})

        def log_message(self, *a):
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{srv.server_port}"
    srv.shutdown()


def post(endpoint, path, **body):
    return json.loads(call(f"{endpoint}/_console/api/{path}", "POST", body)[1])


def test_ollama_check(endpoint, ollama):
    assert post(endpoint, "model/check", ollama_url=ollama) == {"ok": True, "version": "9.9", "models": [{"name": "m:8b", "size": 5}]}
    dead = post(endpoint, "model/check", ollama_url="http://127.0.0.1:1")
    assert not dead["ok"] and "Is Ollama running?" in dead["error"]
    # Something is alive there, but it is not Ollama.
    assert not post(endpoint, "model/check", ollama_url=endpoint)["ok"]
    assert not post(endpoint, "model/check", ollama_url="nonsense")["ok"]


def test_ollama_tool_test(endpoint, ollama):
    assert post(endpoint, "model/test", ollama_url=ollama, model="m:8b")["tool_call"] is True
    assert post(endpoint, "model/test", ollama_url=ollama, model="chatty")["tool_call"] is False
    assert "not found" in post(endpoint, "model/test", ollama_url=ollama, model="missing")["error"]


def test_model_settings_survive_restart(launch, tmp_path):
    p, url = launch(tmp_path)
    api = f"{url}/_console/api/model"
    assert json.loads(call(api)[1])["provider"] == "ollama"
    choice = {"provider": "bedrock", "ollama_url": "http://gpu.lan:11434", "ollama_model": "m", "aws_profile": "dev", "aws_region": "us-west-2"}
    assert call(api, "PUT", choice)[0] == 200
    assert call(api, "PUT", {**choice, "ollama_url": "bad"})[0] == 400
    assert call(api, "PUT", {**choice, "aws_secret_access_key": "x"})[0] == 400
    assert call(api, "PUT", {"ollama_context": 5})[0] == 400
    p.terminate(), p.wait()
    assert json.loads(call(launch(tmp_path)[1] + "/_console/api/model")[1]) == {**choice, "model_map": {}, "ollama_context": 16384}


def test_seed_creates_missing_things_only(launch, tmp_path):
    (tmp_path / "hello.txt").write_text("from file")
    seed = tmp_path / "seed.json"
    seed.write_text(json.dumps({"s3": {"buckets": [{"name": "seeded", "versioning": True, "objects": [
        {"key": "a b.json", "body": "{}", "content_type": "application/json", "metadata": {"x": "1"}},
        {"key": "f", "file": "hello.txt"}]}]}}))
    p, url = launch(tmp_path / "d", "--seed", seed)
    s3 = client("s3", url)
    got = s3.get_object(Bucket="seeded", Key="a b.json")
    assert (got["ContentType"], got["Metadata"]) == ("application/json", {"x": "1"})
    assert s3.get_object(Bucket="seeded", Key="f")["Body"].read() == b"from file"
    assert s3.get_bucket_versioning(Bucket="seeded")["Status"] == "Enabled"
    s3.put_object(Bucket="seeded", Key="f", Body=b"mine")
    p.terminate(), p.wait()
    s3 = client("s3", launch(tmp_path / "d", "--seed", seed)[1])
    assert s3.get_object(Bucket="seeded", Key="f")["Body"].read() == b"mine"


def test_other_sites_cannot_reach_it(endpoint):
    api = f"{endpoint}/_console/api/model"
    assert call(api, Host="rebind.evil.com")[0] == 403
    assert call(api, "PUT", {"provider": "bedrock"}, Origin="https://evil.example")[0] == 403
