"""SQS through boto3."""
import json, threading, time, uuid

import pytest
from botocore.exceptions import ClientError
from conftest import client


@pytest.fixture(scope="module")
def url(launch, tmp_path_factory):
    return launch(tmp_path_factory.mktemp("sqs"))[1]


@pytest.fixture
def sqs(url):
    return client("sqs", url)


def make(sqs, fifo=False, **attributes):
    name = "q" + uuid.uuid4().hex[:8] + (".fifo" if fifo else "")
    if fifo:
        attributes["FifoQueue"] = "true"
    return sqs.create_queue(QueueName=name, Attributes=attributes)["QueueUrl"]


def arn(sqs, q):
    return sqs.get_queue_attributes(QueueUrl=q, AttributeNames=["QueueArn"])["Attributes"]["QueueArn"]


def receive(sqs, q, **kw):
    return sqs.receive_message(QueueUrl=q, **{"MaxNumberOfMessages": 10, **kw}).get("Messages", [])


def bodies(sqs, q, **kw):
    return [m["Body"] for m in receive(sqs, q, **kw)]


def code(e):
    return e.value.response["Error"]["Code"]


def test_send_receive_delete(sqs):
    # boto3 itself checks the body and attribute checksums.
    q = make(sqs)
    attributes = {"kind": {"DataType": "String", "StringValue": "héllo"}, "n": {"DataType": "Number.int", "StringValue": "5"}, "raw": {"DataType": "Binary", "BinaryValue": b"\x00\xff"}}
    sent = sqs.send_message(QueueUrl=q, MessageBody="héllo", MessageAttributes=attributes)
    assert "MessageAttributes" not in receive(sqs, q, VisibilityTimeout=0)[0]
    m = receive(sqs, q, MessageAttributeNames=["All"], MessageSystemAttributeNames=["All"])[0]
    assert (m["Body"], m["MessageId"], m["MessageAttributes"]) == ("héllo", sent["MessageId"], attributes)
    assert m["MD5OfMessageAttributes"] == sent["MD5OfMessageAttributes"]
    assert m["Attributes"]["ApproximateReceiveCount"] == "2" and abs(int(m["Attributes"]["SentTimestamp"]) / 1000 - time.time()) < 5
    counts = sqs.get_queue_attributes(QueueUrl=q, AttributeNames=["All"])["Attributes"]
    assert (counts["ApproximateNumberOfMessages"], counts["ApproximateNumberOfMessagesNotVisible"]) == ("0", "1")
    assert receive(sqs, q) == []
    sqs.delete_message(QueueUrl=q, ReceiptHandle=m["ReceiptHandle"])
    assert sqs.get_queue_attributes(QueueUrl=q, AttributeNames=["ApproximateNumberOfMessagesNotVisible"])["Attributes"] == {"ApproximateNumberOfMessagesNotVisible": "0"}


def test_visibility(sqs):
    q = make(sqs, VisibilityTimeout="1")
    sqs.send_message(QueueUrl=q, MessageBody="a")
    first = receive(sqs, q)[0]
    started = time.time()
    # A long poll picks the message up as soon as it reappears.
    second = receive(sqs, q, WaitTimeSeconds=5)[0]
    assert 0.5 < time.time() - started < 2
    sqs.delete_message(QueueUrl=q, ReceiptHandle=first["ReceiptHandle"])  # An old handle does nothing.
    sqs.change_message_visibility(QueueUrl=q, ReceiptHandle=second["ReceiptHandle"], VisibilityTimeout=0)
    assert bodies(sqs, q) == ["a"]
    with pytest.raises(sqs.exceptions.ReceiptHandleIsInvalid):
        sqs.delete_message(QueueUrl=q, ReceiptHandle="junk")


def test_long_poll_wakes_on_send_and_delays_work(sqs):
    q = make(sqs)
    threading.Timer(0.5, lambda: sqs.send_message(QueueUrl=q, MessageBody="now")).start()
    started = time.time()
    assert bodies(sqs, q, WaitTimeSeconds=10) == ["now"] and time.time() - started < 2
    sqs.send_message(QueueUrl=q, MessageBody="later", DelaySeconds=1)
    assert sqs.get_queue_attributes(QueueUrl=q, AttributeNames=["All"])["Attributes"]["ApproximateNumberOfMessagesDelayed"] == "1"
    assert bodies(sqs, q) == [] and bodies(sqs, q, WaitTimeSeconds=5) == ["later"]
    started = time.time()
    assert receive(sqs, q, WaitTimeSeconds=1) == [] and time.time() - started > 0.9


def test_fifo_order_groups_and_deduplication(sqs):
    q = make(sqs, fifo=True, ContentBasedDeduplication="true")
    send = lambda body, group, **kw: sqs.send_message(QueueUrl=q, MessageBody=body, MessageGroupId=group, **kw)
    one = send("a1", "a")
    assert send("a1", "a")["MessageId"] == one["MessageId"]
    two = send("a2", "a")
    send("b1", "b")
    assert int(two["SequenceNumber"]) > int(one["SequenceNumber"]) and len(one["SequenceNumber"]) == 20
    first = receive(sqs, q, MaxNumberOfMessages=1)
    assert [m["Body"] for m in first] == ["a1"]
    # Group a waits for a1, and group b does not.
    assert bodies(sqs, q) == ["b1"]
    sqs.delete_message(QueueUrl=q, ReceiptHandle=first[0]["ReceiptHandle"])
    assert bodies(sqs, q) == ["a2"]
    with pytest.raises(ClientError) as e:
        sqs.send_message(QueueUrl=q, MessageBody="x")
    assert code(e) == "MissingParameter"


def test_dead_letter_queue_and_redrive(sqs):
    dlq = make(sqs)
    q = make(sqs, VisibilityTimeout="0", RedrivePolicy=json.dumps({"deadLetterTargetArn": arn(sqs, dlq), "maxReceiveCount": 2}))
    sqs.send_message(QueueUrl=q, MessageBody="poison")
    assert [bodies(sqs, q) for _ in range(3)] == [["poison"], ["poison"], []]
    m = receive(sqs, dlq, AttributeNames=["All"], VisibilityTimeout=0)[0]
    assert m["Body"] == "poison" and m["Attributes"]["DeadLetterQueueSourceArn"] == arn(sqs, q)
    assert sqs.list_dead_letter_source_queues(QueueUrl=dlq)["queueUrls"] == [q]
    sqs.start_message_move_task(SourceArn=arn(sqs, dlq))
    task = sqs.list_message_move_tasks(SourceArn=arn(sqs, dlq))["Results"][0]
    assert (task["Status"], task["ApproximateNumberOfMessagesMoved"]) == ("COMPLETED", 1)
    assert bodies(sqs, dlq) == [] and bodies(sqs, q) == ["poison"]


def test_batches(sqs):
    q = make(sqs)
    r = sqs.send_message_batch(QueueUrl=q, Entries=[{"Id": str(i), "MessageBody": f"m{i}"} for i in range(9)] + [{"Id": "bad", "MessageBody": "x", "DelaySeconds": 901}])
    assert len(r["Successful"]) == 9 and r["Failed"][0]["Id"] == "bad" and r["Failed"][0]["SenderFault"]
    got = receive(sqs, q)
    assert sorted(m["Body"] for m in got) == [f"m{i}" for i in range(9)]
    handles = [{"Id": m["MessageId"], "ReceiptHandle": m["ReceiptHandle"]} for m in got]
    assert len(sqs.change_message_visibility_batch(QueueUrl=q, Entries=[{**h, "VisibilityTimeout": 60} for h in handles])["Successful"]) == 9
    assert len(sqs.delete_message_batch(QueueUrl=q, Entries=handles)["Successful"]) == 9
    with pytest.raises(sqs.exceptions.BatchEntryIdsNotDistinct):
        sqs.send_message_batch(QueueUrl=q, Entries=[{"Id": "a", "MessageBody": "1"}, {"Id": "a", "MessageBody": "2"}])
    with pytest.raises(sqs.exceptions.TooManyEntriesInBatchRequest):
        sqs.send_message_batch(QueueUrl=q, Entries=[{"Id": str(i), "MessageBody": "1"} for i in range(11)])


def test_queues_and_errors(sqs):
    q = make(sqs, VisibilityTimeout="5")
    name = q.rsplit("/", 1)[1]
    assert sqs.create_queue(QueueName=name, Attributes={"VisibilityTimeout": "5"})["QueueUrl"] == q == sqs.get_queue_url(QueueName=name)["QueueUrl"]
    with pytest.raises(sqs.exceptions.QueueNameExists):
        sqs.create_queue(QueueName=name, Attributes={"VisibilityTimeout": "6"})
    sqs.set_queue_attributes(QueueUrl=q, Attributes={"DelaySeconds": "3"})
    assert sqs.get_queue_attributes(QueueUrl=q, AttributeNames=["DelaySeconds"])["Attributes"] == {"DelaySeconds": "3"}
    sqs.tag_queue(QueueUrl=q, Tags={"a": "1", "b": "2"})
    sqs.untag_queue(QueueUrl=q, TagKeys=["a"])
    assert sqs.list_queue_tags(QueueUrl=q)["Tags"] == {"b": "2"}
    pages = list(sqs.get_paginator("list_queues").paginate(PaginationConfig={"PageSize": 1}))
    assert q in [u for p in pages for u in p.get("QueueUrls", [])]
    for attributes in ({"VisibilityTimeout": "99999"}, {"Nope": "1"}, {"RedrivePolicy": '{"deadLetterTargetArn":"arn:aws:sqs:us-east-1:000000000000:none","maxReceiveCount":1}'}):
        with pytest.raises(ClientError):
            sqs.set_queue_attributes(QueueUrl=q, Attributes=attributes)
    with pytest.raises(ClientError) as e:
        sqs.send_message(QueueUrl=q, MessageBody="x" * (1024 * 1024 + 1))
    assert code(e) == "InvalidParameterValue"
    sqs.delete_queue(QueueUrl=q)
    with pytest.raises(sqs.exceptions.QueueDoesNotExist) as e:
        sqs.get_queue_url(QueueName=name)
    assert code(e) == "AWS.SimpleQueueService.NonExistentQueue"


def test_regions_and_accounts_are_separate(sqs, url):
    q = make(sqs)
    name = q.rsplit("/", 1)[1]
    with pytest.raises(ClientError):
        client("sqs", url, region="eu-west-1").get_queue_url(QueueName=name)


def test_no_message_is_lost_or_given_twice_under_load(sqs, url):
    from concurrent.futures import ThreadPoolExecutor
    q = make(sqs)

    def produce(n):
        c = client("sqs", url)
        for i in range(10):
            c.send_message_batch(QueueUrl=q, Entries=[{"Id": str(j), "MessageBody": f"{n}-{i}-{j}"} for j in range(10)])

    def consume(_):
        c, seen = client("sqs", url), []
        while got := receive(c, q, WaitTimeSeconds=1):
            seen += [m["Body"] for m in got]
            c.delete_message_batch(QueueUrl=q, Entries=[{"Id": str(i), "ReceiptHandle": m["ReceiptHandle"]} for i, m in enumerate(got)])
        return seen

    with ThreadPoolExecutor(8) as pool:
        consumers = [pool.submit(consume, i) for i in range(4)]
        list(pool.map(produce, range(4)))
        seen = [b for c in consumers for b in c.result()]
    assert len(seen) == 400 == len(set(seen))


def test_restart_keeps_messages(launch, tmp_path):
    process, url = launch(tmp_path)
    q = make(client("sqs", url))
    client("sqs", url).send_message(QueueUrl=q, MessageBody="kept")
    process.kill(), process.wait()
    # The queue URL holds the old port, as a saved setting might.
    assert bodies(client("sqs", launch(tmp_path)[1]), q) == ["kept"]


def test_changes_at_the_same_time_are_all_kept(sqs):
    q = make(sqs)
    threads = [threading.Thread(target=lambda n=n: sqs.tag_queue(QueueUrl=q, Tags={f"t{n}": "x"})) for n in range(30)]
    [t.start() for t in threads], [t.join() for t in threads]
    assert len(sqs.list_queue_tags(QueueUrl=q)["Tags"]) == 30
