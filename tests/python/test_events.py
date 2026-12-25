"""SNS and EventBridge through boto3, delivering to real local queues and web servers."""
import json, queue, threading, time, urllib.request, uuid
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest
from botocore.exceptions import ClientError
from conftest import client
from test_sqs import arn, bodies, make, receive


@pytest.fixture(scope="module")
def url(launch, tmp_path_factory):
    return launch(tmp_path_factory.mktemp("events"))[1]


@pytest.fixture
def sqs(url):
    return client("sqs", url)


@pytest.fixture
def sns(url):
    return client("sns", url)


@pytest.fixture
def events(url):
    return client("events", url)


def name():
    return "n" + uuid.uuid4().hex[:8]


@pytest.fixture
def web():
    """A web server that hands over each request it gets. Set .status to make it fail."""
    class H(BaseHTTPRequestHandler):
        got, status = queue.Queue(), 200

        def do_POST(self):
            H.got.put((dict(self.headers), self.rfile.read(int(self.headers["content-length"])).decode()))
            self.send_response(H.status)
            self.send_header("content-length", "0")
            self.end_headers()

        def log_message(self, *a):
            pass

    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    H.url = f"http://127.0.0.1:{srv.server_port}/hook"
    yield H
    srv.shutdown()


# ---- SNS ----

def test_sns_to_sqs(sns, sqs):
    topic = sns.create_topic(Name=name(), Attributes={"DisplayName": "Orders & <more>"}, Tags=[{"Key": "a", "Value": "1"}])["TopicArn"]
    plain, raw = make(sqs), make(sqs)
    sub = sns.subscribe(TopicArn=topic, Protocol="sqs", Endpoint=arn(sqs, plain))["SubscriptionArn"]
    assert sns.subscribe(TopicArn=topic, Protocol="sqs", Endpoint=arn(sqs, plain))["SubscriptionArn"] == sub
    sns.subscribe(TopicArn=topic, Protocol="sqs", Endpoint=arn(sqs, raw), Attributes={"RawMessageDelivery": "true"})
    attributes = {"n": {"DataType": "Number", "StringValue": "5"}, "b": {"DataType": "Binary", "BinaryValue": b"\x00\xff"}}
    id = sns.publish(TopicArn=topic, Message="héllo <&>", Subject="Hi", MessageAttributes=attributes)["MessageId"]
    got = json.loads(bodies(sqs, plain)[0])
    assert (got["Type"], got["MessageId"], got["TopicArn"], got["Subject"], got["Message"]) == ("Notification", id, topic, "Hi", "héllo <&>")
    assert got["MessageAttributes"] == {"n": {"Type": "Number", "Value": "5"}, "b": {"Type": "Binary", "Value": "AP8="}}
    m = receive(sqs, raw, MessageAttributeNames=["All"])[0]
    assert m["Body"] == "héllo <&>" and m["MessageAttributes"] == attributes
    a = sns.get_topic_attributes(TopicArn=topic)["Attributes"]
    assert (a["DisplayName"], a["SubscriptionsConfirmed"]) == ("Orders & <more>", "2")
    assert sns.list_tags_for_resource(ResourceArn=topic)["Tags"] == [{"Key": "a", "Value": "1"}]
    assert {s["Endpoint"] for s in sns.list_subscriptions_by_topic(TopicArn=topic)["Subscriptions"]} == {arn(sqs, plain), arn(sqs, raw)}
    sns.unsubscribe(SubscriptionArn=sub)
    sns.publish(TopicArn=topic, MessageStructure="json", Message=json.dumps({"default": "d", "sqs": "for queues"}))
    assert bodies(sqs, plain) == [] and bodies(sqs, raw) == ["for queues"]
    sns.delete_topic(TopicArn=topic)
    with pytest.raises(sns.exceptions.NotFoundException):
        sns.publish(TopicArn=topic, Message="x")


def test_sns_filters_and_batches(sns, sqs):
    topic = sns.create_topic(Name=name())["TopicArn"]
    by_attribute, by_body = make(sqs), make(sqs)
    raw = {"RawMessageDelivery": "true"}
    sns.subscribe(TopicArn=topic, Protocol="sqs", Endpoint=arn(sqs, by_attribute), Attributes={**raw, "FilterPolicy": json.dumps({"kind": ["order"], "total": [{"numeric": [">", 10]}]})})
    sns.subscribe(TopicArn=topic, Protocol="sqs", Endpoint=arn(sqs, by_body), Attributes={**raw, "FilterPolicyScope": "MessageBody", "FilterPolicy": json.dumps({"user": {"vip": [True]}})})
    a = lambda kind, total: {"kind": {"DataType": "String", "StringValue": kind}, "total": {"DataType": "Number", "StringValue": str(total)}}
    r = sns.publish_batch(TopicArn=topic, PublishBatchRequestEntries=[
        {"Id": "1", "Message": "yes", "MessageAttributes": a("order", 11)}, {"Id": "2", "Message": "no", "MessageAttributes": a("order", 9)},
        {"Id": "3", "Message": '{"user": {"vip": true}}'}, {"Id": "4", "Message": ""}])
    assert len(r["Successful"]) == 3 and r["Failed"][0]["Id"] == "4"
    assert bodies(sqs, by_attribute) == ["yes"] and bodies(sqs, by_body) == ['{"user": {"vip": true}}']
    with pytest.raises(sns.exceptions.InvalidParameterException):
        sns.subscribe(TopicArn=topic, Protocol="sqs", Endpoint=arn(sqs, by_body), Attributes={"FilterPolicy": '{"a": "b"}'})


def test_sns_fifo(sns, sqs):
    topic = sns.create_topic(Name=name() + ".fifo", Attributes={"FifoTopic": "true", "ContentBasedDeduplication": "true"})["TopicArn"]
    q = make(sqs, fifo=True)
    sns.subscribe(TopicArn=topic, Protocol="sqs", Endpoint=arn(sqs, q), Attributes={"RawMessageDelivery": "true"})
    for text in ("one", "one", "two"):
        last = sns.publish(TopicArn=topic, Message=text, MessageGroupId="g")
    assert len(last["SequenceNumber"]) == 20 and bodies(sqs, q) == ["one", "two"]


def test_sns_to_the_web(sns, sqs, web):
    topic = sns.create_topic(Name=name())["TopicArn"]
    assert sns.subscribe(TopicArn=topic, Protocol="http", Endpoint=web.url)["SubscriptionArn"] == "pending confirmation"
    headers, body = web.got.get(timeout=5)
    ask = json.loads(body)
    assert headers["x-amz-sns-message-type"] == ask["Type"] == "SubscriptionConfirmation"
    sns.publish(TopicArn=topic, Message="too early")
    urllib.request.urlopen(ask["SubscribeURL"]).read()
    sub = sns.list_subscriptions_by_topic(TopicArn=topic)["Subscriptions"][0]["SubscriptionArn"]
    assert sns.confirm_subscription(TopicArn=topic, Token=ask["Token"])["SubscriptionArn"] == sub
    dlq = make(sqs)
    sns.set_subscription_attributes(SubscriptionArn=sub, AttributeName="RedrivePolicy", AttributeValue=json.dumps({"deadLetterTargetArn": arn(sqs, dlq)}))
    web.status = 500
    sns.publish(TopicArn=topic, Message="hello")
    assert json.loads(web.got.get(timeout=5)[1])["Message"] == "hello"
    # It is tried four times over seven seconds, then goes to the dead-letter queue.
    assert json.loads(bodies(sqs, dlq, WaitTimeSeconds=12)[0])["Message"] == "hello"
    assert web.got.qsize() == 3


# ---- EventBridge ----

def rule(events, sqs, pattern=None, bus="default", target={}, **kw):
    q, n = make(sqs), name()
    events.put_rule(Name=n, EventBusName=bus, **({"EventPattern": json.dumps(pattern)} if pattern else {}), **kw)
    events.put_targets(Rule=n, EventBusName=bus, Targets=[{"Id": "1", "Arn": arn(sqs, q), **target}])
    return n, q


def put(events, detail, source="shop", kind="Order", **kw):
    r = events.put_events(Entries=[{"Source": source, "DetailType": kind, "Detail": json.dumps(detail), **kw}])
    assert r["FailedEntryCount"] == 0
    return r["Entries"][0]["EventId"]


def test_events_reach_matching_rules(events, sqs):
    source = name()
    n, yes = rule(events, sqs, {"source": [source], "detail": {"total": [{"numeric": [">=", 10]}]}})
    _, no = rule(events, sqs, {"source": [source], "detail": {"total": [{"numeric": ["<", 10]}]}})
    when = datetime(2026, 1, 2, 3, 4, 5, tzinfo=timezone.utc)
    id = put(events, {"total": 12, "b": 1, "a": 2}, source, Resources=["arn:x"], Time=when)
    got = bodies(sqs, yes)[0]
    assert json.loads(got) == {"version": "0", "id": id, "detail-type": "Order", "source": source, "account": "000000000000", "time": "2026-01-02T03:04:05Z", "region": "us-east-1", "resources": ["arn:x"], "detail": {"total": 12, "b": 1, "a": 2}}
    assert got.index('"b"') < got.index('"a"')
    assert bodies(sqs, no) == []
    events.disable_rule(Name=n)
    put(events, {"total": 12}, source)
    assert bodies(sqs, yes) == [] and events.describe_rule(Name=n)["State"] == "DISABLED"


def test_events_input_transformer_and_sns_target(events, sqs, sns):
    source, topic = name(), sns.create_topic(Name=name())["TopicArn"]
    n, q = rule(events, sqs, {"source": [source]}, target={"InputTransformer": {"InputPathsMap": {"who": "$.detail.who"}, "InputTemplate": '{"text": "Hi <who>", "rule": <aws.events.rule-name>}'}})
    inbox = make(sqs)
    sns.subscribe(TopicArn=topic, Protocol="sqs", Endpoint=arn(sqs, inbox), Attributes={"RawMessageDelivery": "true"})
    events.put_targets(Rule=n, Targets=[{"Id": "2", "Arn": topic, "InputPath": "$.detail"}])
    put(events, {"who": "Ann"}, source)
    assert json.loads(bodies(sqs, q)[0]) == {"text": "Hi Ann", "rule": n} and json.loads(bodies(sqs, inbox)[0]) == {"who": "Ann"}


def test_events_custom_bus_and_forwarding(events, sqs):
    a, b = name(), name()
    arns = [events.create_event_bus(Name=x)["EventBusArn"] for x in (a, b)]
    _, q = rule(events, sqs, {"source": ["shop"]}, bus=b)
    events.put_rule(Name="forward", EventBusName=a, EventPattern='{"source": ["shop"]}')
    events.put_targets(Rule="forward", EventBusName=a, Targets=[{"Id": "1", "Arn": arns[1]}])
    # A circle of buses has to come to an end.
    events.put_rule(Name="back", EventBusName=b, EventPattern='{"source": ["shop"]}')
    events.put_targets(Rule="back", EventBusName=b, Targets=[{"Id": "1", "Arn": arns[0]}])
    put(events, {"x": 1}, EventBusName=a)
    assert 1 <= len(bodies(sqs, q)) <= 3
    assert {a, b, "default"} <= {x["Name"] for x in events.list_event_buses()["EventBuses"]}
    with pytest.raises(ClientError, match="has rules"):
        events.delete_event_bus(Name=a)


def test_events_failed_delivery_goes_to_dead_letter_queue(events, sqs):
    dlq, source = make(sqs), name()
    _, q = rule(events, sqs, {"source": [source]}, target={"DeadLetterConfig": {"Arn": arn(sqs, dlq)}})
    sqs.delete_queue(QueueUrl=q)
    put(events, {"x": 1}, source)
    m = receive(sqs, dlq, MessageAttributeNames=["All"])[0]
    assert json.loads(m["Body"])["detail"] == {"x": 1} and "ERROR_MESSAGE" in m["MessageAttributes"]


def test_events_errors(events, sqs):
    r = events.put_events(Entries=[{"Source": "a", "DetailType": "b", "Detail": "not json"}, {"Source": "a", "Detail": "{}"}, {"Source": "a", "DetailType": "b", "Detail": "{}"}])
    assert [e.get("ErrorCode") for e in r["Entries"]] == ["MalformedDetail", "InvalidArgument", None] and r["FailedEntryCount"] == 2
    with pytest.raises(events.exceptions.InvalidEventPatternException):
        events.put_rule(Name="x", EventPattern='{"source": "shop"}')
    with pytest.raises(ClientError, match="ScheduleExpression is not valid"):
        events.put_rule(Name="x", ScheduleExpression="rate(1 minutes)")
    with pytest.raises(events.exceptions.ResourceNotFoundException):
        events.describe_rule(Name="none")
    n, _ = rule(events, sqs, {"source": ["z"]})
    with pytest.raises(ClientError, match="has targets"):
        events.delete_rule(Name=n)
    with pytest.raises(ClientError, match="not implemented"):
        events.put_targets(Rule=n, Targets=[{"Id": "9", "Arn": "arn:aws:firehose:us-east-1:000000000000:deliverystream/f"}])
    assert events.remove_targets(Rule=n, Ids=["1"])["FailedEntryCount"] == 0
    events.delete_rule(Name=n)
    e = {"id": "1", "detail-type": "t", "source": "s", "account": "1", "time": "2026-01-01T00:00:00Z", "region": "r"}
    assert events.test_event_pattern(EventPattern='{"source": ["s"]}', Event=json.dumps(e))["Result"] is True


def test_events_archive_and_replay(events, sqs):
    bus = name()
    bus_arn = events.create_event_bus(Name=bus)["EventBusArn"]
    archive = events.create_archive(ArchiveName=name(), EventSourceArn=bus_arn, EventPattern='{"detail": {"keep": [true]}}')["ArchiveArn"]
    put(events, {"keep": True}, EventBusName=bus)
    put(events, {"keep": False}, EventBusName=bus)
    _, q = rule(events, sqs, {"source": ["shop"]}, bus=bus)
    now = datetime.now(timezone.utc)
    n = name()
    events.start_replay(ReplayName=n, EventSourceArn=archive, EventStartTime=now - timedelta(minutes=5), EventEndTime=now + timedelta(minutes=5), Destination={"Arn": bus_arn})
    got = [json.loads(b) for b in bodies(sqs, q)]
    assert [(g["detail"], g["replay-name"]) for g in got] == [({"keep": True}, n)]
    assert events.describe_replay(ReplayName=n)["State"] == "COMPLETED"
    assert events.describe_archive(ArchiveName=archive.split("/")[-1])["EventCount"] == 1


def test_events_schedule_runs_every_minute(events, sqs):
    n, q = rule(events, sqs, ScheduleExpression="cron(* * * * ? *)")
    end = time.time() + 65
    got = []
    while not got and time.time() < end:
        got = bodies(sqs, q, WaitTimeSeconds=20)
    e = json.loads(got[0])
    assert (e["source"], e["detail-type"], e["detail"]) == ("aws.events", "Scheduled Event", {}) and e["resources"][0].endswith(f"rule/{n}")
