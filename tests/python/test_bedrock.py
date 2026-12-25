"""Bedrock calls through boto3, answered by a stand-in that replies the way Ollama does.

Set OLLAMA_TEST_URL and OLLAMA_TEST_MODEL to run the last test against a real Ollama."""
import base64, json, os, threading, urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import boto3, pytest
from botocore.auth import SigV4Auth
from botocore.awsrequest import AWSRequest
from botocore.credentials import Credentials
from botocore.exceptions import ClientError
from conftest import client
from test_local import call

CLAUDE = "us.anthropic.claude-sonnet-4-20250514-v1:0"


@pytest.fixture(scope="module")
def fake():
    class H(BaseHTTPRequestHandler):
        seen, script, headers_seen, status = [], [], [], 200

        def do_GET(self):
            self.answer(json.dumps({"version": "1"} if "version" in self.path else {"models": [{"name": "m:1", "size": 1}]}).encode())

        def do_POST(self):
            body = self.rfile.read(int(self.headers["content-length"]))
            H.seen.append(json.loads(body))
            H.headers_seen.append((self.path, dict(self.headers), body))
            self.answer(b"".join(json.dumps(x).encode() + b"\n" for x in H.script), H.status)

        def answer(self, b, status=200):
            self.send_response(status)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)

        def log_message(self, *a):
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    H.url = f"http://127.0.0.1:{srv.server_port}"
    yield H
    srv.shutdown()


@pytest.fixture(scope="module")
def url(launch, tmp_path_factory, fake):
    url = launch(tmp_path_factory.mktemp("bedrock"))[1]
    save(url, ollama_url=fake.url, ollama_model="m:1", model_map={"amazon.nova-lite-v1:0": "other:1"})
    return url


def save(url, **settings):
    status, body = call(f"{url}/_console/api/model", "PUT", {"provider": "ollama", **settings})
    assert status == 200, body


@pytest.fixture
def rt(url, fake):
    fake.seen.clear()
    fake.status = 200
    fake.script = [msg(thinking="hm"), msg("Hel"), msg("lo"), done()]
    return client("bedrock-runtime", url)


def msg(content="", **kw):
    return {"message": {"role": "assistant", "content": content, **kw}, "done": False}


def done(reason="stop"):
    return {"message": {"content": ""}, "done": True, "done_reason": reason, "prompt_eval_count": 7, "eval_count": 3}


TOOL = [msg("Checking."), msg(tool_calls=[{"function": {"name": "f", "arguments": {"a": 1}}}, {"function": {"name": "g", "arguments": {}}}]), done()]
USER = [{"role": "user", "content": [{"text": "hi"}]}]


def test_converse(rt, fake):
    r = rt.converse(modelId=CLAUDE, messages=USER, system=[{"text": "Be brief"}], inferenceConfig={"maxTokens": 50, "temperature": 0.5, "stopSequences": ["X"]},
                    toolConfig={"tools": [{"toolSpec": {"name": "f", "description": "d", "inputSchema": {"json": {"type": "object"}}}}]})
    assert r["output"]["message"]["content"] == [{"reasoningContent": {"reasoningText": {"text": "hm"}}}, {"text": "Hello"}]
    assert (r["stopReason"], r["usage"]["inputTokens"], r["usage"]["outputTokens"]) == ("end_turn", 7, 3)
    sent = fake.seen[0]
    assert sent["model"] == "m:1" and sent["messages"][0] == {"role": "system", "content": "Be brief"}
    assert sent["options"] == {"num_predict": 50, "temperature": 0.5, "stop": ["X"], "num_ctx": 16384}
    assert sent["tools"][0]["function"] == {"name": "f", "description": "d", "parameters": {"type": "object"}}


def test_converse_tools(rt, fake):
    fake.script = TOOL
    r = rt.converse(modelId="amazon.nova-lite-v1:0", messages=USER)
    text, one, two = r["output"]["message"]["content"]
    assert r["stopReason"] == "tool_use" and one["toolUse"]["input"] == {"a": 1} and two["toolUse"]["name"] == "g"
    assert one["toolUse"]["toolUseId"] != two["toolUse"]["toolUseId"]
    assert fake.seen[0]["model"] == "other:1"


def test_converse_stream(rt, fake):
    events = list(rt.converse_stream(modelId=CLAUDE, messages=USER)["stream"])
    assert [next(iter(e)) for e in events] == ["messageStart", "contentBlockDelta", "contentBlockStop", "contentBlockDelta", "contentBlockDelta", "contentBlockStop", "messageStop", "metadata"]
    fake.script = TOOL
    events = list(rt.converse_stream(modelId=CLAUDE, messages=USER)["stream"])
    starts = [e["contentBlockStart"] for e in events if "contentBlockStart" in e]
    assert [(s["contentBlockIndex"], s["start"]["toolUse"]["name"]) for s in starts] == [(1, "f"), (2, "g")]
    assert json.loads(events[4]["contentBlockDelta"]["delta"]["toolUse"]["input"]) == {"a": 1}


def test_stream_that_breaks_raises(rt, fake):
    fake.script = [msg("Hel"), {"error": "out of memory"}]
    with pytest.raises(Exception, match="out of memory"):
        list(rt.converse_stream(modelId=CLAUDE, messages=USER)["stream"])


def test_invoke_model_in_anthropic_format(rt, fake):
    fake.script = TOOL
    body = {"anthropic_version": "bedrock-2023-05-31", "max_tokens": 9, "system": "s", "messages": [
        {"role": "user", "content": "q"}, {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "f", "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "42"}]}]}
    r = json.loads(rt.invoke_model(modelId=CLAUDE, body=json.dumps(body))["body"].read())
    assert (r["type"], r["stop_reason"], [c["type"] for c in r["content"]]) == ("message", "tool_use", ["text", "tool_use", "tool_use"])
    assert fake.seen[0]["messages"][-1] == {"role": "tool", "content": "42", "tool_name": "f", "tool_call_id": "t"}
    events = [json.loads(e["chunk"]["bytes"]) for e in rt.invoke_model_with_response_stream(modelId=CLAUDE, body=json.dumps(body))["body"]]
    assert [e["type"] for e in events][:4] == ["message_start", "content_block_start", "content_block_delta", "content_block_stop"]
    assert events[-1]["type"] == "message_stop"


def test_errors(rt, fake, url):
    with pytest.raises(ClientError, match="video"):
        rt.converse(modelId=CLAUDE, messages=[{"role": "user", "content": [{"video": {"format": "mp4", "source": {"bytes": b"x"}}}]}])
    fake.status, fake.script = 404, [{"error": "model 'm:1' not found"}]
    with pytest.raises(rt.exceptions.ResourceNotFoundException, match="ollama pull m:1"):
        rt.converse(modelId=CLAUDE, messages=USER)
    assert json.loads(call(f"{url}/_console/api/model/calls")[1])[0]["error"]
    assert "ollama.m:1" in [m["modelId"] for m in client("bedrock", url).list_foundation_models()["modelSummaries"]]


def test_images_and_documents(rt, fake):
    rt.converse(modelId=CLAUDE, messages=[{"role": "user", "content": [
        {"image": {"format": "png", "source": {"bytes": b"\x89PNG"}}}, {"document": {"name": "n", "format": "txt", "source": {"bytes": b"words"}}}, {"text": "?"}]}])
    m = fake.seen[0]["messages"][0]
    assert m["images"] == [base64.b64encode(b"\x89PNG").decode()] and "words" in m["content"]


def test_real_bedrock_gets_a_correctly_signed_request(launch, tmp_path, fake):
    """Checks the signature with botocore's own signer, against a stand-in for AWS."""
    config = tmp_path / "aws"
    config.write_text("[profile dev]\naws_access_key_id = AKIDEXAMPLE\naws_secret_access_key = secret\n")
    # The emulator's own fake credentials must not be picked up instead of the profile.
    url = launch(tmp_path / "d", STUNTSTACK_BEDROCK_ENDPOINT=fake.url, AWS_CONFIG_FILE=str(config), AWS_SHARED_CREDENTIALS_FILE=str(tmp_path / "none"),
                 AWS_ACCESS_KEY_ID="test", AWS_SECRET_ACCESS_KEY="test")[1]
    save(url, provider="bedrock", aws_profile="dev", aws_region="us-west-2")
    fake.status, fake.script = 200, [{"output": {"message": {"role": "assistant", "content": [{"text": "from aws"}]}}, "stopReason": "end_turn",
                                      "usage": {"inputTokens": 1, "outputTokens": 1, "totalTokens": 2}, "metrics": {"latencyMs": 1}}]
    r = client("bedrock-runtime", url).converse(modelId=CLAUDE, messages=USER)
    assert r["output"]["message"]["content"][0]["text"] == "from aws"
    path, got, body = fake.headers_seen[-1]
    got = {k.lower(): v for k, v in got.items()}
    signed = got["authorization"].split("SignedHeaders=")[1].split(",")[0].split(";")
    req = AWSRequest("POST", fake.url + path, headers={h: got[h] for h in signed if h != "host"}, data=body)
    req.context["timestamp"] = got["x-amz-date"]
    signer = SigV4Auth(Credentials("AKIDEXAMPLE", "secret"), "bedrock", "us-west-2")
    want = signer.signature(signer.string_to_sign(req, signer.canonical_request(req)), req)
    assert "Credential=AKIDEXAMPLE/" in got["authorization"] and got["authorization"].endswith(want)
    save(url, provider="bedrock", aws_profile="missing")
    with pytest.raises(ClientError, match="profile 'missing'"):
        client("bedrock-runtime", url).converse(modelId=CLAUDE, messages=USER)


@pytest.mark.skipif("OLLAMA_TEST_URL" not in os.environ, reason="needs a real Ollama")
def test_with_real_ollama(launch, tmp_path):
    url = launch(tmp_path)[1]
    save(url, ollama_url=os.environ["OLLAMA_TEST_URL"], ollama_model=os.environ["OLLAMA_TEST_MODEL"], ollama_context=4096)
    rt = client("bedrock-runtime", url)
    tools = {"tools": [{"toolSpec": {"name": "get_weather", "description": "Get the weather", "inputSchema": {"json": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}}}]}
    ask = [{"role": "user", "content": [{"text": "What is the weather in Paris? Use the tool."}]}]
    r = rt.converse(modelId=CLAUDE, messages=ask, toolConfig=tools, inferenceConfig={"temperature": 0})
    assert r["stopReason"] == "tool_use"
    use = next(c["toolUse"] for c in r["output"]["message"]["content"] if "toolUse" in c)
    ask += [r["output"]["message"], {"role": "user", "content": [{"toolResult": {"toolUseId": use["toolUseId"], "content": [{"text": "It is 31 degrees and sunny"}]}}]}]
    text = "".join(e["contentBlockDelta"]["delta"].get("text", "") for e in rt.converse_stream(modelId=CLAUDE, messages=ask, toolConfig=tools, inferenceConfig={"temperature": 0})["stream"] if "contentBlockDelta" in e)
    assert "31" in text
