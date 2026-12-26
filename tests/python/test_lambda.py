"""Lambda and CloudWatch Logs through boto3, with real containers."""
import base64, io, json, subprocess, time, urllib.error, urllib.request, uuid, zipfile
from concurrent.futures import ThreadPoolExecutor

import pytest
from botocore.config import Config
from botocore.exceptions import ClientError
from conftest import client

pytestmark = pytest.mark.skipif(subprocess.run(["docker", "info"], capture_output=True).returncode != 0, reason="needs Docker")
ROLE = "arn:aws:iam::000000000000:role/fn"

CODE = '''
import json, os, sys, time, boto3
count = 0
def handler(event, context):
    global count
    count += 1
    do = event.get("do") if isinstance(event, dict) else None
    if do == "print":
        print("hello from", event["name"]); print("to stderr", file=sys.stderr)
    if do == "fail": raise ValueError("no good")
    if do == "sleep": time.sleep(event["s"])
    if do == "exit": os._exit(3)
    if do == "eat": x = bytearray(400 << 20)
    if do == "big": return "x" * (7 << 20)
    if do == "s3": boto3.client("s3").put_object(Bucket=event["bucket"], Key="made", Body=b"by lambda")
    if do == "who": return boto3.client("sts").get_caller_identity()["Arn"]
    if do == "env": return dict(os.environ)
    if do == "context": return {"name": context.function_name, "version": context.function_version, "arn": context.invoked_function_arn, "memory": context.memory_limit_in_mb,
        "left": context.get_remaining_time_in_millis(), "group": context.log_group_name, "stream": context.log_stream_name, "id": context.aws_request_id, "client": context.client_context and context.client_context.custom}
    return {"event": event, "count": count}
'''


def pack(files):
    b = io.BytesIO()
    with zipfile.ZipFile(b, "w", zipfile.ZIP_DEFLATED) as z:
        for k, v in files.items():
            z.writestr(k, v)
    return b.getvalue()


@pytest.fixture(scope="module")
def url(launch, tmp_path_factory):
    return launch(tmp_path_factory.mktemp("lambda"))[1]


@pytest.fixture(scope="module")
def aws(url):
    made = {}
    return lambda name: made.setdefault(name, client(name, url, config=Config(retries={"total_max_attempts": 1}, read_timeout=120)))


@pytest.fixture(scope="module")
def make(aws):
    def go(code=CODE, name=None, wait=True, **kw):
        name = name or f"f-{uuid.uuid4().hex[:8]}"
        files = code if isinstance(code, dict) else {"app.py": code}
        aws("lambda").create_function(**{"FunctionName": name, "Runtime": "python3.13", "Handler": "app.handler", "Role": ROLE, "Code": {"ZipFile": pack(files)}, "Timeout": 20, **kw})
        if wait:
            aws("lambda").get_waiter("function_active_v2").wait(FunctionName=name)
        return name
    return go


@pytest.fixture(scope="module")
def fn(make):
    return make()


@pytest.fixture(scope="module")
def call(aws):
    def go(name, event=None, **kw):
        r = aws("lambda").invoke(FunctionName=name, Payload=json.dumps(event if event is not None else {}), **kw)
        body = r["Payload"].read()
        return r, json.loads(body) if body else None
    return go


def until(check, seconds=30):
    end = time.time() + seconds
    while time.time() < end:
        if found := check():
            return found
        time.sleep(0.1)
    raise AssertionError("gave up waiting")


def fails(code, match, call, **kw):
    with pytest.raises(ClientError, match=match) as e:
        call(**kw)
    assert e.value.response["Error"]["Code"] == code


def messages(aws, queue, n=1, seconds=30):
    got = []
    def more():
        for m in aws("sqs").receive_message(QueueUrl=queue, MaxNumberOfMessages=10, WaitTimeSeconds=1, MessageAttributeNames=["All"]).get("Messages", []):
            aws("sqs").delete_message(QueueUrl=queue, ReceiptHandle=m["ReceiptHandle"])
            got.append(m)
        return len(got) >= n
    until(more, seconds)
    return got


def queue(aws, **attributes):
    u = aws("sqs").create_queue(QueueName=f"q-{uuid.uuid4().hex[:8]}", Attributes=attributes)["QueueUrl"]
    return u, aws("sqs").get_queue_attributes(QueueUrl=u, AttributeNames=["QueueArn"])["Attributes"]["QueueArn"]


def test_invoke_reuses_containers(fn, call):
    r, a = call(fn, {"x": [1, "é"]})
    assert r["StatusCode"] == 200 and "FunctionError" not in r and r["ExecutedVersion"] == "$LATEST"
    assert a["event"] == {"x": [1, "é"]}
    assert call(fn)[1]["count"] == a["count"] + 1


def test_context_env_and_role(fn, call, aws):
    ctx = base64.b64encode(json.dumps({"custom": {"k": "v"}}).encode()).decode()
    c = call(fn, {"do": "context"}, ClientContext=ctx)[1]
    # Docker's clock can be a few milliseconds behind, which makes the time left look longer.
    assert (c["name"], c["version"], c["memory"], c["client"]) == (fn, "$LATEST", "128", {"k": "v"})
    assert c["arn"] == f"arn:aws:lambda:us-east-1:000000000000:function:{fn}" and 0 < c["left"] <= 20100 and c["group"] == f"/aws/lambda/{fn}"
    assert call(fn, {"do": "who"})[1] == f"arn:aws:sts::000000000000:assumed-role/fn/{fn}"
    e = call(fn, {"do": "env"})[1]
    assert e["AWS_EXECUTION_ENV"] == "AWS_Lambda_python3.13" and e["_HANDLER"] == "app.handler" and e["AWS_REGION"] == "us-east-1" and "Root=" in e["_X_AMZN_TRACE_ID"]


def test_functions_reach_other_services(fn, call, aws):
    aws("s3").create_bucket(Bucket="from-lambda")
    assert "FunctionError" not in call(fn, {"do": "s3", "bucket": "from-lambda"})[0]
    assert aws("s3").get_object(Bucket="from-lambda", Key="made")["Body"].read() == b"by lambda"


def test_errors(fn, call, make):
    r, e = call(fn, {"do": "fail"})
    assert r["FunctionError"] == "Unhandled" and (e["errorType"], e["errorMessage"]) == ("ValueError", "no good") and e["stackTrace"]
    r, e = call(fn, {"do": "exit"})
    assert r["FunctionError"] == "Unhandled" and e["errorType"] == "Runtime.ExitError" and "exit status 3" in e["errorMessage"]
    r, e = call(fn, {"do": "eat"})
    assert r["FunctionError"] == "Unhandled" and "signal: killed" in e["errorMessage"]
    r, e = call(fn, {"do": "big"})
    assert e["errorType"] == "Function.ResponseSizeTooLarge" or "Exceeded" in json.dumps(e)
    assert call(fn)[1]["event"] == {}  # still works afterwards
    r, e = call(make("import nothing_like_this\n"))
    assert r["FunctionError"] == "Unhandled" and e["errorType"] == "Runtime.ImportModuleError"


def test_timeout(make, call):
    f = make(Timeout=1)
    call(f)
    start = time.time()
    r, e = call(f, {"do": "sleep", "s": 10})
    assert r["FunctionError"] == "Unhandled" and "Task timed out after 1.00 seconds" in e["errorMessage"] and time.time() - start < 4


def test_logs(fn, call, aws):
    r, _ = call(fn, {"do": "print", "name": "me"}, LogType="Tail")
    tail = base64.b64decode(r["LogResult"]).decode()
    id = r["ResponseMetadata"]["RequestId"]
    want = [f"START RequestId: {id} Version: $LATEST", "hello from me", f"END RequestId: {id}", f"REPORT RequestId: {id}"]
    at = [tail.index(w) for w in want]
    assert at == sorted(at) and "to stderr" in tail
    logs = aws("logs")
    found = until(lambda: logs.filter_log_events(logGroupName=f"/aws/lambda/{fn}", filterPattern=f'"REPORT RequestId: {id}"')["events"])
    stream = found[0]["logStreamName"]
    assert "/[$LATEST]" in stream
    lines = [e["message"] for e in logs.get_log_events(logGroupName=f"/aws/lambda/{fn}", logStreamName=stream, startFromHead=True)["events"]]
    assert lines.index("hello from me") > lines.index(want[0])


def test_concurrency(make, call, aws):
    f = make()
    with ThreadPoolExecutor(6) as pool:
        start = time.time()
        assert [r["StatusCode"] for r, _ in pool.map(lambda _: call(f, {"do": "sleep", "s": 2}), range(6))] == [200] * 6
        assert time.time() - start < 11
    aws("lambda").put_function_concurrency(FunctionName=f, ReservedConcurrentExecutions=1)
    assert aws("lambda").get_function(FunctionName=f)["Concurrency"] == {"ReservedConcurrentExecutions": 1}
    with ThreadPoolExecutor(2) as pool:
        slow = pool.submit(call, f, {"do": "sleep", "s": 3})
        time.sleep(1)
        fails("TooManyRequestsException", "Rate Exceeded", aws("lambda").invoke, FunctionName=f)
        slow.result()


def test_updates_take_effect(make, call, aws):
    f, lam = make(), aws("lambda")
    call(f)
    lam.update_function_code(FunctionName=f, ZipFile=pack({"app.py": "def handler(e, c): return 'new'"}))
    lam.get_waiter("function_updated_v2").wait(FunctionName=f)
    assert call(f)[1] == "new"
    lam.update_function_configuration(FunctionName=f, Handler="other.go", Environment={"Variables": {"A": "1"}})
    lam.get_waiter("function_updated_v2").wait(FunctionName=f)
    assert call(f)[1]["errorType"] == "Runtime.ImportModuleError"
    fails("PreconditionFailedException", "Revision", lam.update_function_configuration, FunctionName=f, RevisionId="old", Timeout=5)


def test_versions_and_aliases(make, call, aws):
    f, lam = make("def handler(e, c): return 1", Publish=True), aws("lambda")
    lam.update_function_code(FunctionName=f, ZipFile=pack({"app.py": "def handler(e, c): return 2"}))
    lam.get_waiter("function_updated_v2").wait(FunctionName=f)
    assert lam.publish_version(FunctionName=f, Description="two")["Version"] == "2" == lam.publish_version(FunctionName=f)["Version"]
    alias = lam.create_alias(FunctionName=f, Name="live", FunctionVersion="1")
    assert call(f, Qualifier="live")[1] == 1 == call(alias["AliasArn"])[1]
    lam.update_alias(FunctionName=f, Name="live", RoutingConfig={"AdditionalVersionWeights": {"2": 0.5}})
    assert {call(f, Qualifier="live")[1] for _ in range(24)} == {1, 2}
    assert [v["Version"] for v in lam.list_versions_by_function(FunctionName=f)["Versions"]] == ["$LATEST", "1", "2"]
    fails("ResourceConflictException", "Alias", lam.delete_function, FunctionName=f, Qualifier="1")
    lam.delete_alias(FunctionName=f, Name="live")
    lam.delete_function(FunctionName=f, Qualifier="1")
    fails("ResourceNotFoundException", "Function not found", lam.invoke, FunctionName=f, Qualifier="1")


def test_layers_and_s3_code(make, call, aws):
    lam = aws("lambda")
    layer = lam.publish_layer_version(LayerName="shared", Content={"ZipFile": pack({"python/shared_code.py": "word = 'shared'"})}, CompatibleRuntimes=["python3.13"])
    assert layer["Version"] == 1
    aws("s3").create_bucket(Bucket="code")
    aws("s3").put_object(Bucket="code", Key="f.zip", Body=pack({"app.py": "import shared_code\ndef handler(e, c): return shared_code.word"}))
    f = make(Code={"S3Bucket": "code", "S3Key": "f.zip"}, Layers=[layer["LayerVersionArn"]])
    assert call(f)[1] == "shared"
    got = lam.get_function(FunctionName=f)
    assert got["Configuration"]["Layers"][0]["Arn"] == layer["LayerVersionArn"]
    assert zipfile.ZipFile(io.BytesIO(urllib.request.urlopen(got["Code"]["Location"].replace("localhost", "127.0.0.1")).read())).namelist() == ["app.py"]
    assert len(lam.list_layers()["Layers"]) == 1


def test_custom_runtime(make, call):
    script = '#!/bin/sh\nwhile true; do\n  H=$(mktemp)\n  curl -sS -D "$H" -o /tmp/e "http://$AWS_LAMBDA_RUNTIME_API/2018-06-01/runtime/invocation/next"\n  ID=$(grep -i aws-request-id "$H" | tr -d "[:space:]" | cut -d: -f2)\n  curl -sS -X POST "http://$AWS_LAMBDA_RUNTIME_API/2018-06-01/runtime/invocation/$ID/response" -d "{\\"handler\\":\\"$_HANDLER\\"}" >/dev/null\ndone\n'
    b = io.BytesIO()
    with zipfile.ZipFile(b, "w") as z:
        i = zipfile.ZipInfo("bootstrap")
        i.external_attr = 0o755 << 16
        z.writestr(i, script)
    f = make(Code={"ZipFile": b.getvalue()}, Runtime="provided.al2023", Handler="anything")
    assert call(f)[1] == {"handler": "anything"}


def test_container_image(aws, call, tmp_path):
    (tmp_path / "app.py").write_text("def handler(e, c): return 'from an image'")
    (tmp_path / "Dockerfile").write_text('FROM public.ecr.aws/lambda/python:3.13\nCOPY app.py ${LAMBDA_TASK_ROOT}\nCMD ["app.handler"]\n')
    subprocess.run(["docker", "build", "-q", "-t", "stuntstack-test-lambda", str(tmp_path)], check=True, capture_output=True)
    name = f"image-{uuid.uuid4().hex[:6]}"
    aws("lambda").create_function(FunctionName=name, Code={"ImageUri": "stuntstack-test-lambda"}, PackageType="Image", Role=ROLE, Timeout=20)
    aws("lambda").get_waiter("function_active_v2").wait(FunctionName=name)
    assert call(name)[1] == "from an image"


def test_async_retries_and_destinations(make, aws):
    lam = aws("lambda")
    (good, good_arn), (bad, bad_arn), (dead, dead_arn) = queue(aws), queue(aws), queue(aws)
    f = make(DeadLetterConfig={"TargetArn": dead_arn})
    lam.put_function_event_invoke_config(FunctionName=f, MaximumRetryAttempts=1, DestinationConfig={"OnSuccess": {"Destination": good_arn}, "OnFailure": {"Destination": bad_arn}})
    assert lam.invoke(FunctionName=f, InvocationType="Event", Payload=b'{"a":1}')["StatusCode"] == 202
    m = json.loads(messages(aws, good)[0]["Body"])
    assert m["requestPayload"] == {"a": 1} and m["requestContext"]["condition"] == "Success" and m["responsePayload"]["event"] == {"a": 1}
    lam.invoke(FunctionName=f, InvocationType="Event", Payload=b'{"do":"fail"}')
    m = json.loads(messages(aws, bad)[0]["Body"])
    assert m["requestContext"]["condition"] == "RetriesExhausted" and m["requestContext"]["approximateInvokeCount"] == 2 and m["responsePayload"]["errorType"] == "ValueError"
    d = messages(aws, dead)[0]
    assert json.loads(d["Body"]) == {"do": "fail"} and d["MessageAttributes"]["ErrorMessage"]["StringValue"] == "no good"


WORKER = '''
import json, boto3, os
def handler(event, context):
    bad = []
    for r in event["Records"]:
        b = json.loads(r["body"])
        if b.get("bad"): bad.append({"itemIdentifier": r["messageId"]}); continue
        boto3.client("sqs").send_message(QueueUrl=os.environ["OUT"], MessageBody=json.dumps({"n": b["n"], "of": len(event["Records"]), "from": r["eventSourceARN"]}))
    return {"batchItemFailures": bad}
'''


def test_sqs_trigger(make, aws):
    lam = aws("lambda")
    (out, _), (dlq, dlq_arn) = queue(aws), queue(aws)
    src, src_arn = queue(aws, VisibilityTimeout="4", RedrivePolicy=json.dumps({"deadLetterTargetArn": dlq_arn, "maxReceiveCount": 2}))
    f = make(WORKER, Environment={"Variables": {"OUT": out}})
    m = lam.create_event_source_mapping(FunctionName=f, EventSourceArn=src_arn, BatchSize=5, FunctionResponseTypes=["ReportBatchItemFailures"], FilterCriteria={"Filters": [{"Pattern": '{"body":{"n":[{"numeric":[">",0]}]}}'}]})
    assert m["State"] == "Creating"
    assert lam.get_event_source_mapping(UUID=m["UUID"])["State"] == "Enabled"
    aws("sqs").send_message_batch(QueueUrl=src, Entries=[{"Id": str(i), "MessageBody": json.dumps({"n": i, "bad": i == 3})} for i in range(5)])
    got = [json.loads(x["Body"]) for x in messages(aws, out, 3)]
    assert sorted(x["n"] for x in got) == [1, 2, 4] and got[0]["from"] == src_arn
    assert json.loads(messages(aws, dlq)[0]["Body"])["n"] == 3
    fails("ResourceConflictException", "already exists", lam.create_event_source_mapping, FunctionName=f, EventSourceArn=src_arn)
    lam.update_event_source_mapping(UUID=m["UUID"], Enabled=False)
    time.sleep(2)
    aws("sqs").send_message(QueueUrl=src, MessageBody='{"n": 9}')
    assert "Messages" not in aws("sqs").receive_message(QueueUrl=out, WaitTimeSeconds=2)
    lam.delete_event_source_mapping(UUID=m["UUID"])


STREAMER = '''
import json, boto3, os
def handler(event, context):
    names = [r["dynamodb"]["Keys"]["id"]["S"] for r in event["Records"]]
    boto3.client("sqs").send_message(QueueUrl=os.environ["OUT"], MessageBody=json.dumps([[r["eventName"] for r in event["Records"]], names]))
    if "poison" in names: raise Exception("poison")
'''


def test_dynamodb_trigger(make, aws):
    (out, _), (bad, bad_arn) = queue(aws), queue(aws)
    db, lam = aws("dynamodb"), aws("lambda")
    t = db.create_table(TableName="streamed", KeySchema=[{"AttributeName": "id", "KeyType": "HASH"}], AttributeDefinitions=[{"AttributeName": "id", "AttributeType": "S"}], BillingMode="PAY_PER_REQUEST", StreamSpecification={"StreamEnabled": True, "StreamViewType": "NEW_AND_OLD_IMAGES"})["TableDescription"]
    db.put_item(TableName="streamed", Item={"id": {"S": "early"}})
    f = make(STREAMER, Environment={"Variables": {"OUT": out}})
    lam.create_event_source_mapping(FunctionName=f, EventSourceArn=t["LatestStreamArn"], StartingPosition="TRIM_HORIZON", MaximumRetryAttempts=1, BisectBatchOnFunctionError=True, DestinationConfig={"OnFailure": {"Destination": bad_arn}})
    assert json.loads(messages(aws, out)[0]["Body"]) == [["INSERT"], ["early"]]
    for i in ["poison", "good"]:
        db.put_item(TableName="streamed", Item={"id": {"S": i}})
    info = json.loads(messages(aws, bad)[0]["Body"])
    assert info["DDBStreamBatchInfo"]["batchSize"] == 1
    until(lambda: any(json.loads(m["Body"])[1] == ["good"] for m in messages(aws, out)))


def test_sns_and_eventbridge_targets(make, aws):
    out, _ = queue(aws)
    f = make('import json, boto3, os\ndef handler(e, c): boto3.client("sqs").send_message(QueueUrl=os.environ["OUT"], MessageBody=json.dumps(e))', Environment={"Variables": {"OUT": out}})
    arn = f"arn:aws:lambda:us-east-1:000000000000:function:{f}"
    topic = aws("sns").create_topic(Name="to-lambda")["TopicArn"]
    aws("sns").subscribe(TopicArn=topic, Protocol="lambda", Endpoint=arn)
    aws("sns").publish(TopicArn=topic, Message="hi", MessageAttributes={"a": {"DataType": "String", "StringValue": "b"}})
    r = json.loads(messages(aws, out)[0]["Body"])["Records"][0]
    assert r["EventSource"] == "aws:sns" and r["Sns"]["Message"] == "hi" and r["Sns"]["MessageAttributes"]["a"] == {"Type": "String", "Value": "b"}
    aws("events").put_rule(Name="to-lambda", EventPattern='{"source":["me"]}')
    assert aws("events").put_targets(Rule="to-lambda", Targets=[{"Id": "1", "Arn": arn}])["FailedEntryCount"] == 0
    aws("events").put_events(Entries=[{"Source": "me", "DetailType": "t", "Detail": '{"n":1}'}])
    assert json.loads(messages(aws, out)[0]["Body"])["detail"] == {"n": 1}


WEB = '''
import json
def handler(e, c):
    if e["rawPath"] == "/plain": return {"ok": True}
    return {"statusCode": 201, "headers": {"X-Test": "1"}, "cookies": ["a=1", "b=2"], "body": json.dumps(e)}
'''


def fetch(url, path="", method="GET", data=None, headers={}):
    req = urllib.request.Request(url + path, method=method, data=data, headers=headers)
    try:
        r = urllib.request.urlopen(req)
    except urllib.error.HTTPError as e:
        r = e
    return r.status, r.headers, r.read()


def test_function_url(make, aws, url):
    f = make(WEB)
    lam = aws("lambda")
    made = lam.create_function_url_config(FunctionName=f, AuthType="NONE", Cors={"AllowOrigins": ["http://localhost:3000"], "AllowMethods": ["GET"]})["FunctionUrl"]
    host = made.split("/")[2]
    s, h, body = fetch(url, "/a%20b?x=1&x=2", "POST", b"\xff\x00", {"Host": host, "Content-Type": "application/octet-stream", "Cookie": "c=3; d=4", "Origin": "http://localhost:3000"})
    e = json.loads(body)
    assert s == 201 and h["X-Test"] == "1" and h.get_all("set-cookie") == ["a=1", "b=2"] and h["Access-Control-Allow-Origin"] == "http://localhost:3000"
    assert e["version"] == "2.0" and e["queryStringParameters"] == {"x": "1,2"} and e["cookies"] == ["c=3", "d=4"] and base64.b64decode(e["body"]) == b"\xff\x00" and e["isBase64Encoded"]
    assert e["requestContext"]["http"]["method"] == "POST"
    s, h, body = fetch(url, f"/_url/{host.split('.')[0]}/plain")
    assert (s, json.loads(body), h["Content-Type"]) == (200, {"ok": True}, "application/json")
    s, h, _ = fetch(url, "/", "OPTIONS", headers={"Host": host, "Origin": "http://localhost:9", "Access-Control-Request-Method": "GET"})
    assert "Access-Control-Allow-Origin" not in h  # not on the function's list
    lam.update_function_url_config(FunctionName=f, AuthType="AWS_IAM")
    assert fetch(url, "/", headers={"Host": host})[0] == 403


def test_refusals(make, fn, aws):
    lam = aws("lambda")
    base = {"Role": ROLE, "Runtime": "python3.13", "Handler": "a.b", "Code": {"ZipFile": pack({"a.py": ""})}}
    fails("ResourceConflictException", "already exist", lam.create_function, FunctionName=fn, **base)
    fails("InvalidParameterValueException", "unzip", lam.create_function, FunctionName="x", **{**base, "Code": {"ZipFile": b"no"}})
    fails("InvalidParameterValueException", "reserved keys", lam.create_function, FunctionName="x", Environment={"Variables": {"AWS_REGION": "x"}}, **base)
    fails("InvalidParameterValueException", "enum", lam.create_function, FunctionName="x", **{**base, "Runtime": "cobol85"})
    fails("ResourceNotFoundException", "Function not found", lam.invoke, FunctionName="nope")
    fails("InvalidRequestContentException", "parse", lam.invoke, FunctionName=fn, Payload=b"{no")
    fails("NotImplemented", "SnapStart", lam.create_function, FunctionName="x", SnapStart={"ApplyOn": "PublishedVersions"}, **base)
    fails("ResourceNotFoundException", "you requested does not exist", lam.get_policy, FunctionName=fn)
    lam.add_permission(FunctionName=fn, StatementId="s", Action="lambda:InvokeFunction", Principal="s3.amazonaws.com", SourceArn="arn:aws:s3:::b")
    assert json.loads(lam.get_policy(FunctionName=fn)["Policy"])["Statement"][0]["Principal"] == {"Service": "s3.amazonaws.com"}
    lam.tag_resource(Resource=f"arn:aws:lambda:us-east-1:000000000000:function:{fn}", Tags={"a": "1", "b": "2", "c": "3"})
    lam.untag_resource(Resource=f"arn:aws:lambda:us-east-1:000000000000:function:{fn}", TagKeys=["a", "b"])
    assert lam.list_tags(Resource=f"arn:aws:lambda:us-east-1:000000000000:function:{fn}")["Tags"] == {"c": "3"}


def test_delete_removes_containers(make, call, aws):
    f = make()
    call(f)
    running = lambda: subprocess.run(["docker", "ps", "-q", "--filter", f"label=stuntstack.function={f}"], capture_output=True, text=True).stdout.split()
    assert len(running()) == 1
    aws("lambda").delete_function(FunctionName=f)
    until(lambda: not running())
    fails("ResourceNotFoundException", "Function not found", aws("lambda").get_function, FunctionName=f)


def test_log_groups(aws):
    logs = aws("logs")
    logs.create_log_group(logGroupName="/my/app", tags={"a": "b"})
    fails("ResourceAlreadyExistsException", "already exists", logs.create_log_group, logGroupName="/my/app")
    logs.create_log_stream(logGroupName="/my/app", logStreamName="s1")
    now = int(time.time() * 1000)
    logs.put_log_events(logGroupName="/my/app", logStreamName="s1", logEvents=[{"timestamp": now + i, "message": json.dumps({"n": i, "level": "ERROR" if i % 2 else "INFO"})} for i in range(10)])
    r = logs.put_log_events(logGroupName="/my/app", logStreamName="s1", logEvents=[{"timestamp": 1000, "message": "ancient"}])
    assert r["rejectedLogEventsInfo"]["tooOldLogEventEndIndex"] == 1
    fails("InvalidParameterException", "chronological", logs.put_log_events, logGroupName="/my/app", logStreamName="s1", logEvents=[{"timestamp": now, "message": "b"}, {"timestamp": now - 1, "message": "a"}])
    kw = {"logGroupName": "/my/app", "logStreamName": "s1", "limit": 4}
    seen, token = [], {}
    while True:  # the way tools follow a log
        p = logs.get_log_events(startFromHead=True, **kw, **token)
        if token.get("nextToken") == p["nextForwardToken"]:
            break
        seen += p["events"]
        token = {"nextToken": p["nextForwardToken"]}
    assert [json.loads(e["message"])["n"] for e in seen] == list(range(10))
    assert [json.loads(e["message"])["n"] for e in logs.get_log_events(**kw)["events"]] == [6, 7, 8, 9]
    pages = logs.get_paginator("filter_log_events").paginate(logGroupName="/my/app", filterPattern='{ $.level = "ERROR" && $.n > 2 }', PaginationConfig={"PageSize": 2})
    assert [json.loads(e["message"])["n"] for p in pages for e in p["events"]] == [3, 5, 7, 9]
    logs.put_retention_policy(logGroupName="/my/app", retentionInDays=7)
    g = logs.describe_log_groups(logGroupNamePrefix="/my")["logGroups"][0]
    assert g["retentionInDays"] == 7 and g["storedBytes"] > 0 and logs.list_tags_for_resource(resourceArn=g["logGroupArn"])["tags"] == {"a": "b"}
    logs.delete_log_group(logGroupName="/my/app")
    fails("ResourceNotFoundException", "log group does not exist", logs.describe_log_streams, logGroupName="/my/app")


def test_s3_events(make, aws):
    (out, _), (q, q_arn), (bus, bus_arn) = queue(aws), queue(aws), queue(aws)
    f = make('import json, boto3, os\ndef handler(e, c): boto3.client("sqs").send_message(QueueUrl=os.environ["OUT"], MessageBody=json.dumps(e))', Environment={"Variables": {"OUT": out}})
    s3 = aws("s3")
    s3.create_bucket(Bucket="watched")
    fails("InvalidArgument", "validate", s3.put_bucket_notification_configuration, Bucket="watched", NotificationConfiguration={"QueueConfigurations": [{"QueueArn": "arn:aws:sqs:us-east-1:000000000000:nope", "Events": ["s3:ObjectCreated:*"]}]})
    aws("events").put_rule(Name="s3", EventPattern='{"source":["aws.s3"],"detail":{"bucket":{"name":["watched"]}}}')
    aws("events").put_targets(Rule="s3", Targets=[{"Id": "1", "Arn": bus_arn}])
    config = {"QueueConfigurations": [{"QueueArn": q_arn, "Events": ["s3:ObjectRemoved:*"]}], "EventBridgeConfiguration": {},
              "LambdaFunctionConfigurations": [{"LambdaFunctionArn": f"arn:aws:lambda:us-east-1:000000000000:function:{f}", "Events": ["s3:ObjectCreated:Put"], "Filter": {"Key": {"FilterRules": [{"Name": "prefix", "Value": "in/"}, {"Name": "suffix", "Value": ".txt"}]}}}]}
    s3.put_bucket_notification_configuration(Bucket="watched", NotificationConfiguration=config)
    assert s3.get_bucket_notification_configuration(Bucket="watched")["LambdaFunctionConfigurations"][0]["Events"] == ["s3:ObjectCreated:Put"]
    assert json.loads(messages(aws, q)[0]["Body"])["Event"] == "s3:TestEvent"
    s3.put_object(Bucket="watched", Key="out/a.txt", Body=b"x")
    s3.put_object(Bucket="watched", Key="in/a b+é.txt", Body=b"hello")
    r = json.loads(messages(aws, out)[0]["Body"])["Records"][0]
    assert r["eventName"] == "ObjectCreated:Put" and r["s3"]["object"]["key"] == "in/a+b%2B%C3%A9.txt" and r["s3"]["object"]["size"] == 5 and r["s3"]["bucket"]["name"] == "watched"
    s3.delete_object(Bucket="watched", Key="out/a.txt")
    assert json.loads(messages(aws, q)[0]["Body"])["Records"][0]["eventName"] == "ObjectRemoved:Delete"
    kinds = [json.loads(m["Body"]) for m in messages(aws, bus, 3)]
    assert sorted(k["detail-type"] for k in kinds) == ["Object Created", "Object Created", "Object Deleted"] and {k["detail"]["object"]["key"] for k in kinds} == {"out/a.txt", "in/a b+é.txt"}


ROTATE = '''
import boto3
def handler(e, c):
    sm = boto3.client("secretsmanager"); id, token = e["SecretId"], e["ClientRequestToken"]
    stages = sm.describe_secret(SecretId=id)["VersionIdsToStages"]
    assert "AWSPENDING" in stages[token]
    if e["Step"] == "createSecret":
        try: sm.get_secret_value(SecretId=id, VersionId=token, VersionStage="AWSPENDING"); raise Exception("too early")
        except sm.exceptions.ResourceNotFoundException: pass
        sm.put_secret_value(SecretId=id, ClientRequestToken=token, SecretString="fresh", VersionStages=["AWSPENDING"])
    if e["Step"] == "finishSecret":
        old = next(v for v, s in stages.items() if "AWSCURRENT" in s)
        sm.update_secret_version_stage(SecretId=id, VersionStage="AWSCURRENT", MoveToVersionId=token, RemoveFromVersionId=old)
'''


def test_secret_rotation(make, aws):
    f, sm = make(ROTATE), aws("secretsmanager")
    sm.create_secret(Name="turning", SecretString="stale")
    fails("InvalidRequestException", "No Lambda rotation", sm.rotate_secret, SecretId="turning")
    sm.rotate_secret(SecretId="turning", RotationLambdaARN=f"arn:aws:lambda:us-east-1:000000000000:function:{f}", RotationRules={"AutomaticallyAfterDays": 30})
    until(lambda: sm.describe_secret(SecretId="turning").get("LastRotatedDate"))
    assert sm.get_secret_value(SecretId="turning")["SecretString"] == "fresh" and sm.get_secret_value(SecretId="turning", VersionStage="AWSPREVIOUS")["SecretString"] == "stale"
    d = sm.describe_secret(SecretId="turning")
    assert d["RotationEnabled"] and 29 < (d["NextRotationDate"] - d["LastRotatedDate"]).days + 1 <= 31
    sm.cancel_rotate_secret(SecretId="turning")
    assert not sm.describe_secret(SecretId="turning")["RotationEnabled"]
