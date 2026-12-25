"""AgentCore Runtime through boto3, with real containers."""
import json, pathlib, subprocess, time, uuid
from concurrent.futures import ThreadPoolExecutor

import pytest
from botocore.exceptions import ClientError
from conftest import client

IMAGE = "stuntstack-test-agent:latest"
pytestmark = pytest.mark.skipif(subprocess.run(["docker", "info"], capture_output=True).returncode != 0, reason="needs Docker")


@pytest.fixture(scope="module")
def cloud(launch, tmp_path_factory):
    subprocess.run(["docker", "build", "-q", "-t", IMAGE, pathlib.Path(__file__).parent / "agent"], check=True, capture_output=True)
    data = tmp_path_factory.mktemp("agentcore")
    process, url = launch(data)
    yield type("Cloud", (), {"data": data, "process": process, "url": url, "launch": staticmethod(launch),
                             "control": client("bedrock-agentcore-control", url), "agent": client("bedrock-agentcore", url)})


def config(image=IMAGE, **kw):
    return {"agentRuntimeArtifact": {"containerConfiguration": {"containerUri": image}}, "roleArn": "arn:aws:iam::000000000000:role/agent",
            "networkConfiguration": {"networkMode": "PUBLIC"}, **kw}


def settle(control, id):
    for _ in range(400):  # Docker itself retries a dead registry for a while
        r = control.get_agent_runtime(agentRuntimeId=id)
        if not r["status"].endswith("ING"):
            return r
        time.sleep(0.1)
    raise AssertionError(r)


def make(cloud, **kw):
    r = cloud.control.create_agent_runtime(agentRuntimeName=f"t{uuid.uuid4().hex[:8]}", **config(**kw))
    assert r["status"] == "CREATING"
    return settle(cloud.control, r["agentRuntimeId"])


def invoke(cloud, arn, payload={}, **kw):
    return cloud.agent.invoke_agent_runtime(agentRuntimeArn=arn, payload=json.dumps(payload), contentType="application/json", **kw)


def containers(name):
    return subprocess.run(["docker", "ps", "-aq", "--filter", f"label=stuntstack.agent={name}"], capture_output=True, text=True).stdout.split()


def test_sessions_keep_their_own_container(cloud):
    r = make(cloud, environmentVariables={"COLOR": "teal"})
    one, two = str(uuid.uuid4()), str(uuid.uuid4())
    first = invoke(cloud, r["agentRuntimeArn"], {"reach": True}, runtimeSessionId=one, runtimeUserId="ann")
    body = json.loads(first["response"].read())
    assert (body["count"], body["env"], body["reach"], first["runtimeSessionId"], first["statusCode"]) == (1, "teal", "running", one, 200)
    assert body["headers"]["x-amzn-bedrock-agentcore-runtime-session-id"] == one
    assert body["headers"]["x-amzn-bedrock-agentcore-runtime-user-id"] == "ann"
    assert "authorization" not in body["headers"]
    assert json.loads(invoke(cloud, r["agentRuntimeArn"], runtimeSessionId=one)["response"].read())["count"] == 2
    assert json.loads(invoke(cloud, r["agentRuntimeArn"], runtimeSessionId=two)["response"].read())["count"] == 1
    assert len(containers(r["agentRuntimeName"])) == 2
    cloud.agent.stop_runtime_session(agentRuntimeArn=r["agentRuntimeArn"], runtimeSessionId=one)
    assert len(containers(r["agentRuntimeName"])) == 1
    with pytest.raises(cloud.agent.exceptions.ResourceNotFoundException):
        cloud.agent.stop_runtime_session(agentRuntimeArn=r["agentRuntimeArn"], runtimeSessionId=one)
    cloud.control.delete_agent_runtime(agentRuntimeId=r["agentRuntimeId"])
    assert containers(r["agentRuntimeName"]) == []


def test_simultaneous_first_calls_share_a_container(cloud):
    r = make(cloud)
    sid = str(uuid.uuid4())
    with ThreadPoolExecutor(6) as pool:
        counts = list(pool.map(lambda _: json.loads(invoke(cloud, r["agentRuntimeArn"], runtimeSessionId=sid)["response"].read())["count"], range(6)))
    assert sorted(counts) == [1, 2, 3, 4, 5, 6] and len(containers(r["agentRuntimeName"])) == 1


def test_streaming_arrives_in_pieces(cloud):
    r = make(cloud)
    res = invoke(cloud, r["agentRuntimeArn"], {"stream": True})
    assert res["contentType"] == "text/event-stream"
    seen = [(time.time(), line) for line in res["response"].iter_lines(chunk_size=1) if line]
    assert [l for _, l in seen] == [b"data: 0", b"data: 1", b"data: 2"]
    assert seen[-1][0] - seen[0][0] > 0.5


def test_failures_are_explained(cloud):
    r = make(cloud)
    sid = str(uuid.uuid4())
    with pytest.raises(cloud.agent.exceptions.RuntimeClientError, match=r"\(500\).*bad thing"):
        invoke(cloud, r["agentRuntimeArn"], {"fail": True}, runtimeSessionId=sid)
    with pytest.raises(cloud.agent.exceptions.RuntimeClientError):
        invoke(cloud, r["agentRuntimeArn"], {"exit": True}, runtimeSessionId=sid)
    # A crashed agent is replaced on the next call.
    assert json.loads(invoke(cloud, r["agentRuntimeArn"], runtimeSessionId=sid)["response"].read())["count"] == 1
    crash = make(cloud, environmentVariables={"CRASH": "1"})
    with pytest.raises(cloud.agent.exceptions.RuntimeClientError, match="cannot find my settings"):
        invoke(cloud, crash["agentRuntimeArn"])
    assert containers(crash["agentRuntimeName"]) == []
    with pytest.raises(ClientError, match="between 33 and 256"):
        invoke(cloud, r["agentRuntimeArn"], runtimeSessionId="s" * 300)


def test_missing_image_and_unsupported_settings(cloud):
    r = make(cloud, image="localhost:1/nope:1")
    assert r["status"] == "CREATE_FAILED" and "docker build" in r["failureReason"]
    with pytest.raises(ClientError, match="not usable"):
        invoke(cloud, r["agentRuntimeArn"])
    with pytest.raises(ClientError, match="codeConfiguration|from S3"):
        cloud.control.create_agent_runtime(agentRuntimeName="code", roleArn="arn:aws:iam::000000000000:role/agent", networkConfiguration={"networkMode": "PUBLIC"}, agentRuntimeArtifact={"codeConfiguration": {"code": {"s3": {"bucket": "bucket", "prefix": "x"}}, "runtime": "PYTHON_3_13", "entryPoint": ["main.py"]}})


def test_versions_and_endpoints(cloud):
    c = cloud.control
    r = make(cloud, environmentVariables={"COLOR": "one"})
    id, arn = r["agentRuntimeId"], r["agentRuntimeArn"]
    c.create_agent_runtime_endpoint(agentRuntimeId=id, name="prod", agentRuntimeVersion="1")
    assert c.update_agent_runtime(agentRuntimeId=id, **config(environmentVariables={"COLOR": "two"}))["agentRuntimeVersion"] == "2"
    settle(c, id)
    color = lambda **kw: json.loads(invoke(cloud, arn, **kw)["response"].read())["env"]
    assert (color(), color(qualifier="prod")) == ("two", "one")
    c.update_agent_runtime_endpoint(agentRuntimeId=id, endpointName="prod", agentRuntimeVersion="2")
    assert color(qualifier="prod") == "two"
    assert [v["agentRuntimeVersion"] for v in c.list_agent_runtime_versions(agentRuntimeId=id)["agentRuntimes"]] == ["2", "1"]
    assert {e["name"] for e in c.list_agent_runtime_endpoints(agentRuntimeId=id)["runtimeEndpoints"]} == {"DEFAULT", "prod"}
    c.delete_agent_runtime_endpoint(agentRuntimeId=id, endpointName="prod")
    with pytest.raises(ClientError, match="endpoint prod"):
        invoke(cloud, arn, qualifier="prod")
    assert c.get_agent_runtime(agentRuntimeId=id, agentRuntimeVersion="1")["environmentVariables"] == {"COLOR": "one"}


def test_restart_keeps_runtimes_and_removes_containers(cloud):
    r = make(cloud)
    invoke(cloud, r["agentRuntimeArn"])["response"].read()
    cloud.process.kill(), cloud.process.wait()
    assert len(containers(r["agentRuntimeName"])) == 1
    process, url = cloud.launch(cloud.data)
    assert containers(r["agentRuntimeName"]) == []
    invoke(type("C", (), {"agent": client("bedrock-agentcore", url)}), r["agentRuntimeArn"])["response"].read()
    process.terminate(), process.wait()
    assert containers(r["agentRuntimeName"]) == []
