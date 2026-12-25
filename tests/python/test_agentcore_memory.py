"""AgentCore Memory through boto3 and AWS's own helper package. A stand-in for Ollama plays the model."""
import json, os, re, subprocess, sys, threading, time, uuid
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest
from botocore.exceptions import ClientError
from conftest import client
from test_local import call

NOW = datetime(2026, 5, 1, 12, tzinfo=timezone.utc)


@pytest.fixture(scope="module")
def ollama():
    class H(BaseHTTPRequestHandler):
        seen, broken, embeds, models = [], False, 0, [{"name": "m:1", "size": 1}]
        log_message = lambda *a: None

        def send(self, v, status=200):
            b = json.dumps(v).encode() + b"\n"
            self.send_response(status)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(b)))
            self.end_headers()
            self.wfile.write(b)

        def do_GET(self):
            self.send({"version": "1"} if "version" in self.path else {"models": H.models})

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["content-length"])))
            if self.path.endswith("/embed"):
                H.embeds += 1
                # Alike only in a way that words do not show.
                return self.send({"embeddings": [[1, 0] if re.search("peanut|allerg|food", t) else [0, 1] for t in body["input"]]})
            H.seen.append(body)
            if H.broken:
                return self.send({"error": "out of memory"}, 500)
            system, prompt = body["messages"][0]["content"], body["messages"][-1]["content"]
            now = prompt.split("<current_conversation")[-1]
            if "lasting facts" in system:
                facts = [f"The user is allergic to {x}." for x in re.findall(r"allergic to (\w+)", now)] + [f"The user lives in {x}." for x in re.findall(r"live in (\w+)", now)]
                out = "Here you go:\n" + json.dumps([{"fact": f} for f in facts])
            elif "free of repetition" in system:
                known = re.search(r"(\d)\. The user lives", prompt.split("<new>")[0])
                new = re.search(r"(\d)\. The user lives", prompt.split("<new>")[1])
                out = json.dumps([{"new": int(new[1]), "operation": "update", "known": int(known[1])}] if known and new else [])
            elif "likes, dislikes" in system:
                out = json.dumps([{"context": "said so", "preference": "Prefers window seats", "categories": ["travel"]}])
            elif "running summary" in system:
                out = f'<topic name="all">Messages so far: {prompt.count("<user>")}</topic>'
            elif "finished piece of work" in system:
                out = json.dumps({"situation": "s", "intent": "book <a> trip", "assessment": "Yes", "justification": "j", "reflection": "r"})
            else:
                out = json.dumps({"id": None, "title": "Trips", "use_cases": "u", "hints": "h", "confidence": 0.7})
            self.send({"model": "m:1", "message": {"role": "assistant", "content": out}, "done": True, "done_reason": "stop", "prompt_eval_count": 1, "eval_count": 1})

    s = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=s.serve_forever, daemon=True).start()
    H.url = f"http://127.0.0.1:{s.server_port}"
    yield H
    s.shutdown()


@pytest.fixture(scope="module")
def aws(launch, tmp_path_factory, ollama):
    data = tmp_path_factory.mktemp("memory")
    process, url = launch(data)
    assert call(f"{url}/_console/api/model", "PUT", {"provider": "ollama", "ollama_url": ollama.url, "ollama_model": "m:1"})[0] == 200
    yield type("Aws", (), {"url": url, "data": data, "process": process, "launch": staticmethod(launch), "control": client("bedrock-agentcore-control", url), "data_plane": client("bedrock-agentcore", url), "client": staticmethod(lambda n: client(n, url))})


def make(aws, *strategies, **kw):
    m = aws.control.create_memory(name=f"m{uuid.uuid4().hex[:8]}", eventExpiryDuration=30, memoryStrategies=list(strategies), **kw)["memory"]
    assert m["status"] == "CREATING"
    aws.control.get_waiter("memory_created").wait(memoryId=m["id"], WaiterConfig={"Delay": 1})
    return m


def say(aws, m, *texts, actor="ann", session="s1", at=NOW, role="USER", **kw):
    return [aws.data_plane.create_event(memoryId=m["id"], actorId=actor, sessionId=session, eventTimestamp=at + timedelta(seconds=i),
                                        payload=[{"conversational": {"role": role, "content": {"text": t}}}], **kw)["event"] for i, t in enumerate(texts)]


def until(check, seconds=20):
    end = time.time() + seconds
    while True:
        v = check()
        if v or time.time() > end:
            assert v
            return v
        time.sleep(0.1)


def fails(code, match, call, **kw):
    with pytest.raises(ClientError, match=match) as e:
        call(**kw)
    assert e.value.response["Error"]["Code"] == code


def test_memories(aws):
    m = make(aws, {"semanticMemoryStrategy": {"name": "facts", "description": "d"}}, tags={"a": "1"})
    assert re.fullmatch(rf"{m['name']}-\w{{10}}", m["id"]) and m["arn"].endswith(f":memory/{m['id']}")
    [s] = aws.control.get_memory(memoryId=m["arn"])["memory"]["strategies"]
    assert s["type"] == "SEMANTIC" and s["namespaces"] == ["/strategies/{memoryStrategyId}/actors/{actorId}/"] and s["status"] == "ACTIVE"
    new = aws.control.update_memory(memoryId=m["id"], description="x", memoryStrategies={
        "addMemoryStrategies": [{"summaryMemoryStrategy": {"name": "sum", "namespaces": ["/{actorId}/{sessionId}/"]}}],
        "modifyMemoryStrategies": [{"memoryStrategyId": s["strategyId"], "namespaces": ["/f/{actorId}/"]}]})["memory"]
    assert [x["namespaces"] for x in new["strategies"]] == [["/f/{actorId}/"], ["/{actorId}/{sessionId}/"]] and new["description"] == "x"
    new = aws.control.update_memory(memoryId=m["id"], memoryStrategies={"deleteMemoryStrategies": [{"memoryStrategyId": s["strategyId"]}]})["memory"]
    assert [x["name"] for x in new["strategies"]] == ["sum"]
    assert aws.control.list_tags_for_resource(resourceArn=m["arn"])["tags"] == {"a": "1"}
    assert m["id"] in [x["id"] for p in aws.control.get_paginator("list_memories").paginate(PaginationConfig={"PageSize": 1}) for x in p["memories"]]
    fails("ValidationException", "already exists", aws.control.create_memory, name=m["name"], eventExpiryDuration=30)
    fails("ValidationException", "3650", aws.control.create_memory, name="x", eventExpiryDuration=9999)
    fails("ValidationException", "sessionId", aws.control.create_memory, name="x", eventExpiryDuration=9, memoryStrategies=[{"summaryMemoryStrategy": {"name": "s", "namespaces": ["/x/"]}}])
    fails("NotImplemented", "encryptionKeyArn", aws.control.create_memory, name="x", eventExpiryDuration=9, encryptionKeyArn="arn:aws:kms:us-east-1:000000000000:key/x")
    assert aws.control.delete_memory(memoryId=m["id"])["status"] == "DELETING"
    fails("ResourceNotFoundException", "not found", aws.control.get_memory, memoryId=m["id"])


def test_events(aws):
    m, d = make(aws), aws.data_plane
    first, second, third = say(aws, m, "one", "two", "three", metadata={"mood": {"stringValue": "good"}})
    assert re.fullmatch(r"\d+#[a-f0-9]+", first["eventId"]) and first["eventTimestamp"] == NOW
    late = say(aws, m, "zero", at=NOW - timedelta(hours=1))[0]
    where = dict(memoryId=m["id"], actorId="ann", sessionId="s1")
    texts = lambda r: [e["payload"][0]["conversational"]["content"]["text"] for e in r["events"]]
    assert texts(d.list_events(**where)) == ["three", "two", "one", "zero"]
    page = d.list_events(**where, maxResults=3)
    assert len(page["events"]) == 3 and texts(d.list_events(**where, nextToken=page["nextToken"])) == ["zero"]
    assert d.list_events(**where, includePayloads=False)["events"][0]["payload"] == []
    fits = lambda op, **right: texts(d.list_events(**where, filter={"eventMetadata": [{"left": {"metadataKey": "mood"}, "operator": op, **right}]}))
    assert fits("NOT_EXISTS") == ["zero"] and len(fits("EQUALS_TO", right={"metadataValue": {"stringValue": "good"}})) == 3
    assert d.get_event(**where, eventId=first["eventId"])["event"]["payload"] == first["payload"]

    # A second attempt from the second message, beside the first.
    side = say(aws, m, "other two", branch={"name": "retry", "rootEventId": first["eventId"]}, at=NOW + timedelta(minutes=1))[0]
    say(aws, m, "other three", branch={"name": "retry"}, at=NOW + timedelta(minutes=2))
    assert side["branch"] == {"name": "retry", "rootEventId": first["eventId"]}
    assert texts(d.list_events(**where, filter={"branch": {"name": "retry"}})) == ["other three", "other two"]
    assert texts(d.list_events(**where, filter={"branch": {"name": "retry", "includeParentBranches": True}})) == ["other three", "other two", "one", "zero"]
    fails("ValidationException", "does not exist", d.create_event, **where, eventTimestamp=NOW, payload=[], branch={"name": "x", "rootEventId": "0000001#ab"})

    say(aws, m, "hi", actor="bob", session="s2")
    d.create_event(memoryId=m["id"], actorId="bob", eventTimestamp=NOW, payload=[{"blob": {"any": [1, "x"]}}])
    assert [a["actorId"] for a in d.list_actors(memoryId=m["id"])["actorSummaries"]] == ["ann", "bob"]
    assert len(d.list_sessions(memoryId=m["id"], actorId="bob")["sessionSummaries"]) == 2
    same = dict(memoryId=m["id"], actorId="eve", sessionId="s", eventTimestamp=NOW, payload=[], clientToken="t" * 33)
    assert d.create_event(**same)["event"]["eventId"] == d.create_event(**same)["event"]["eventId"]
    d.delete_event(**where, eventId=late["eventId"])
    fails("ResourceNotFoundException", "not found", d.get_event, **where, eventId=late["eventId"])


def test_records(aws):
    m, d = make(aws), aws.data_plane
    r = d.batch_create_memory_records(memoryId=m["id"], records=[
        {"requestIdentifier": str(i), "namespaces": [ns], "content": {"text": t}, "timestamp": NOW} for i, (ns, t) in enumerate([
            ("/a/ann/", "Ann orders tea every morning"), ("/a/ann/", "Ann has two dogs"), ("/a/anna/", "Anna drinks coffee"), ("/b/", "The office opens at nine")])])
    assert len(r["successfulRecords"]) == 4 and re.fullmatch(r"mem-[\w-]{36}", r["successfulRecords"][0]["memoryRecordId"])
    ids = [x["memoryRecordId"] for x in r["successfulRecords"]]
    find = lambda q, **kw: [x["content"]["text"] for x in d.retrieve_memory_records(memoryId=m["id"], searchCriteria={"searchQuery": q, "topK": 1}, **kw)["memoryRecordSummaries"]]
    assert find("what did she order this morning?", namespace="/a/ann/") == ["Ann orders tea every morning"]
    assert find("any dog?", namespacePath="/a") == ["Ann has two dogs"]
    assert len(d.list_memory_records(memoryId=m["id"], namespacePath="/a/ann")["memoryRecordSummaries"]) == 2
    assert d.list_memory_records(memoryId=m["id"], namespace="/a/")["memoryRecordSummaries"] == []
    d.batch_update_memory_records(memoryId=m["id"], records=[{"memoryRecordId": ids[0], "timestamp": NOW, "content": {"text": "Ann drinks water"}}])
    assert d.get_memory_record(memoryId=m["id"], memoryRecordId=ids[0])["memoryRecord"]["content"]["text"] == "Ann drinks water"
    d.delete_memory_record(memoryId=m["id"], memoryRecordId=ids[0])
    r = d.batch_delete_memory_records(memoryId=m["id"], records=[{"memoryRecordId": ids[0]}, {"memoryRecordId": ids[1]}])
    assert len(r["successfulRecords"]) == 1 and r["failedRecords"][0]["errorCode"] == 404


def test_learning(aws, ollama):
    m, d = make(aws, {"semanticMemoryStrategy": {"name": "facts"}}, {"userPreferenceMemoryStrategy": {"name": "likes"}}, {"summaryMemoryStrategy": {"name": "sums"}}, {"episodicMemoryStrategy": {"name": "work"}}), aws.data_plane
    ids = {s["name"]: s["strategyId"] for s in m["strategies"]}
    of = lambda n, tail="": [r["content"]["text"] for r in d.list_memory_records(memoryId=m["id"], namespace=f"/strategies/{ids[n]}/actors/ann/{tail}")["memoryRecordSummaries"]]
    say(aws, m, "I live in Oslo", "I am allergic to peanuts")
    until(lambda: len(of("facts")) == 2 and of("likes") and of("sums", "sessions/s1/") and of("work", "sessions/s1/") and of("work"))
    assert set(of("facts")) == {"The user lives in Oslo.", "The user is allergic to peanuts."}
    assert json.loads(of("likes")[0]) == {"context": "said so", "preference": "Prefers window seats", "categories": ["travel"]}
    assert of("sums", "sessions/s1/") == ['<topic name="all">Messages so far: 2</topic>']
    assert "<intent>book &lt;a&gt; trip</intent>" in of("work", "sessions/s1/")[0] and json.loads(of("work")[0])["title"] == "Trips"
    # Something that changed replaces what was known, and what is repeated is not kept twice.
    say(aws, m, "Now I live in Rome", at=NOW + timedelta(hours=1))
    until(lambda: "The user lives in Rome." in of("facts"))
    assert len(of("facts")) == 2 and len(of("likes")) == 1
    # Tool output and skipped events teach nothing.
    asked = len(ollama.seen)
    say(aws, m, "I live in Lima", at=NOW + timedelta(hours=2), extractionMode="SKIP")
    time.sleep(3)
    assert len(ollama.seen) == asked


def test_custom_prompts(aws, ollama):
    m = make(aws, {"customMemoryStrategy": {"name": "own", "configuration": {"semanticOverride": {"extraction": {"appendToPrompt": "Only about food.", "modelId": "any.model"}, "consolidation": {"appendToPrompt": "Never skip.", "modelId": "any.model"}}}, "namespaces": ["/food/{actorId}/"]}}, memoryExecutionRoleArn="arn:aws:iam::000000000000:role/m")
    c = m["strategies"][0]["configuration"]
    assert c["type"] == "SEMANTIC_OVERRIDE" and c["extraction"]["customExtractionConfiguration"]["semanticExtractionOverride"]["appendToPrompt"] == "Only about food."
    say(aws, m, "I am allergic to milk")
    until(lambda: aws.data_plane.list_memory_records(memoryId=m["id"], namespace="/food/ann/")["memoryRecordSummaries"])
    assert any(b["messages"][0]["content"].endswith("Only about food.") for b in ollama.seen)


def test_failed_learning_can_be_repeated(aws, ollama):
    m, d = make(aws, {"semanticMemoryStrategy": {"name": "facts", "namespaces": ["/f/"]}}), aws.data_plane
    ollama.broken = True
    try:
        say(aws, m, "I am allergic to eggs")
        [job] = until(lambda: d.list_memory_extraction_jobs(memoryId=m["id"])["jobs"])
    finally:
        ollama.broken = False
    assert job["status"] == "FAILED" and "out of memory" in job["failureReason"]
    d.start_memory_extraction_job(memoryId=m["id"], extractionJob={"jobId": job["jobID"]})
    until(lambda: d.list_memory_records(memoryId=m["id"], namespace="/f/")["memoryRecordSummaries"])
    assert d.list_memory_extraction_jobs(memoryId=m["id"])["jobs"] == []


def test_search_by_meaning(aws, ollama):
    m, d = make(aws), aws.data_plane
    d.batch_create_memory_records(memoryId=m["id"], records=[{"requestIdentifier": t, "namespaces": ["/x/"], "content": {"text": t}, "timestamp": NOW} for t in ["Bob must avoid peanuts", "Bob likes chess"]])
    ollama.models.append({"name": "nomic-embed-text:latest", "size": 1})
    try:
        r = d.retrieve_memory_records(memoryId=m["id"], namespace="/x/", searchCriteria={"searchQuery": "food"})["memoryRecordSummaries"]
        assert r[0]["content"]["text"] == "Bob must avoid peanuts" and r[0]["score"] == 1 and r[1]["score"] == 0
    finally:
        ollama.models.pop()


def test_self_managed(aws):
    s3, sns, sqs = aws.client("s3"), aws.client("sns"), aws.client("sqs")
    s3.create_bucket(Bucket="memory-payloads")
    topic = sns.create_topic(Name="memory")["TopicArn"]
    queue = sqs.create_queue(QueueName="memory")["QueueUrl"]
    sns.subscribe(TopicArn=topic, Protocol="sqs", Endpoint=sqs.get_queue_attributes(QueueUrl=queue, AttributeNames=["QueueArn"])["Attributes"]["QueueArn"], Attributes={"RawMessageDelivery": "true"})
    m = make(aws, {"customMemoryStrategy": {"name": "mine", "configuration": {"selfManagedConfiguration": {"triggerConditions": [{"messageBasedTrigger": {"messageCount": 2}}], "invocationConfiguration": {"topicArn": topic, "payloadDeliveryBucketName": "memory-payloads"}, "historicalContextWindowSize": 1}}}}, memoryExecutionRoleArn="arn:aws:iam::000000000000:role/m")
    say(aws, m, "one")
    assert "Messages" not in sqs.receive_message(QueueUrl=queue, WaitTimeSeconds=3)
    say(aws, m, "two", "three", at=NOW + timedelta(minutes=1))
    note = json.loads(sqs.receive_message(QueueUrl=queue, WaitTimeSeconds=15)["Messages"][0]["Body"])
    bucket, key = note["s3PayloadLocation"][5:].split("/", 1)
    body = json.loads(s3.get_object(Bucket=bucket, Key=key)["Body"].read())
    assert [c["content"]["text"] for c in body["currentContext"]] == ["one", "two", "three"] and body["sessionId"] == "s1" and note["memoryId"] == m["id"]


def test_ingest(aws):
    m, d = make(aws, {"semanticMemoryStrategy": {"name": "facts", "namespaces": ["/{team}/{actorId}/"]}}, namespaceKeys=[{"key": "team", "validation": {"allowedValues": ["red"]}}]), aws.data_plane
    send = lambda team: d.ingest_data(memoryId=m["id"], actorId="ann", contentTimestamp=NOW, source={"inline": {"payload": [{"conversational": {"role": "USER", "content": {"text": "I live in Oslo"}}}]}}, extractionConfig={"namespaceVariables": {"team": team}})
    session = send("red")["sessionId"]
    until(lambda: d.list_memory_records(memoryId=m["id"], namespace="/red/ann/")["memoryRecordSummaries"])
    assert d.list_events(memoryId=m["id"], actorId="ann", sessionId=session)["events"] == [], "ingested data is no event"
    fails("ValidationException", "team", send, team="blue")


def test_survives_restart(aws, launch, tmp_path_factory, ollama):
    data = tmp_path_factory.mktemp("again")
    p, url = launch(data)
    call(f"{url}/_console/api/model", "PUT", {"provider": "ollama", "ollama_url": ollama.url, "ollama_model": "m:1"})
    one = type("Aws", (), {"control": client("bedrock-agentcore-control", url), "data_plane": client("bedrock-agentcore", url)})
    m = make(one, {"semanticMemoryStrategy": {"name": "facts", "namespaces": ["/f/"]}})
    say(one, m, "I live in Kyiv")
    p.kill()  # before the model was asked
    p.wait()
    d = client("bedrock-agentcore", launch(data)[1])
    assert until(lambda: d.list_memory_records(memoryId=m["id"], namespace="/f/")["memoryRecordSummaries"])[0]["content"]["text"] == "The user lives in Kyiv."


HELPER = """
from bedrock_agentcore.memory import MemoryClient, MemorySessionManager
from bedrock_agentcore.memory.constants import ConversationalMessage, MessageRole
c = MemoryClient(region_name="us-east-1")
m = c.create_memory_and_wait(name="helper", strategies=[{"semanticMemoryStrategy": {"name": "facts", "namespaces": ["/f/{actorId}/"]}}], poll_interval=1)
id = m["id"]
assert c.create_or_get_memory(name="helper")["id"] == id
e = c.create_event(memory_id=id, actor_id="ann", session_id="s", messages=[("I live in Bonn", "USER"), ("Nice", "ASSISTANT")])
c.create_event(memory_id=id, actor_id="ann", session_id="s", messages=[("I am allergic to nuts", "USER")])
c.fork_conversation(memory_id=id, actor_id="ann", session_id="s", root_event_id=e["eventId"], branch_name="b", new_messages=[("Other", "USER")])
assert [b["name"] for b in c.list_branches(id, "ann", "s")] == ["main", "b"], c.list_branches(id, "ann", "s")
turns = c.get_last_k_turns(memory_id=id, actor_id="ann", session_id="s", k=1)
assert len(turns) == 1, turns
assert c.wait_for_memories(id, "/f/ann/", max_wait=20, poll_interval=1)
assert "Bonn" in c.retrieve_memories(memory_id=id, namespace="/f/ann/", query="where does she live?")[0]["content"]["text"]
s = MemorySessionManager(memory_id=id, region_name="us-east-1").create_memory_session(actor_id="eve", session_id="t")
s.add_turns([ConversationalMessage("Hello", MessageRole.USER), ConversationalMessage("Hi", MessageRole.ASSISTANT)])
assert len(s.get_last_k_turns(k=5)[0]) == 2
assert [a["actorId"] for a in s.list_actors()] == ["ann", "eve"], s.list_actors()
assert s.search_long_term_memories(query="x", namespace_prefix="/f/ann/", top_k=3) is not None
c.delete_memory_and_wait(id, poll_interval=1)
print("done")
"""


def test_aws_helper_package(aws):
    env = {**os.environ, "AWS_ACCESS_KEY_ID": "test", "AWS_SECRET_ACCESS_KEY": "test", "AWS_DEFAULT_REGION": "us-east-1", "AWS_ENDPOINT_URL": aws.url, "BEDROCK_AGENTCORE_DP_ENDPOINT": aws.url, "BEDROCK_AGENTCORE_CP_ENDPOINT": aws.url}
    r = subprocess.run([sys.executable, "-c", HELPER], env=env, capture_output=True, text=True, timeout=120)
    assert r.stdout.strip().endswith("done"), r.stderr[-3000:]
