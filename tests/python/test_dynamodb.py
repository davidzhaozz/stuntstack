"""DynamoDB through boto3.

Set DYNAMODB_TEST_URL to run the same tests against another server, such as Amazon's
DynamoDB Local, to check that these expectations match the real behaviour."""
import json, os, time, uuid
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal

import boto3, pytest
from boto3.dynamodb.conditions import Attr, Key
from boto3.dynamodb.types import Binary
from botocore.exceptions import ClientError
from conftest import client

OTHER = os.environ.get("DYNAMODB_TEST_URL")
ours_only = pytest.mark.skipif(bool(OTHER), reason="specific to this emulator")


@pytest.fixture(scope="module")
def url(launch, tmp_path_factory):
    return OTHER or launch(tmp_path_factory.mktemp("dynamodb"))[1]


@pytest.fixture(scope="module")
def db(url):
    return boto3.resource("dynamodb", endpoint_url=url, region_name="us-east-1", aws_access_key_id="test", aws_secret_access_key="test")


@pytest.fixture(scope="module")
def raw(url):
    return client("dynamodb", url)


def make(db, sort="N", indexes=(), local=(), **kw):
    """indexes and local: (name, hash, range or None, projection)"""
    kinds = {"pk": "S", **({"sk": sort} if sort else {})}
    schema = lambda h, r: [{"AttributeName": h, "KeyType": "HASH"}] + ([{"AttributeName": r, "KeyType": "RANGE"}] if r else [])
    for name, h, r, p in [*indexes, *local]:
        kinds.update({k: kinds.get(k, "S") for k in (h, r) if k})
    wrap = lambda many: [{"IndexName": n, "KeySchema": schema(h, r), "Projection": p} for n, h, r, p in many]
    if indexes:
        kw["GlobalSecondaryIndexes"] = wrap(indexes)
    if local:
        kw["LocalSecondaryIndexes"] = wrap(local)
    return db.create_table(TableName="t" + uuid.uuid4().hex[:8], KeySchema=schema("pk", "sk" if sort else None), BillingMode="PAY_PER_REQUEST",
                           AttributeDefinitions=[{"AttributeName": k, "AttributeType": v} for k, v in kinds.items()], **kw)


@pytest.fixture(scope="module")
def table(db):
    return make(db)


def pk():
    return uuid.uuid4().hex


def fails(code, match, call, **kw):
    with pytest.raises(ClientError, match=match) as e:
        call(**kw)
    assert e.value.response["Error"]["Code"] == code
    return e.value.response


def test_every_type_comes_back_the_same(table):
    item = {"pk": pk(), "sk": 1, "s": "héllo", "empty": "", "n": Decimal("-12345678901234567890.123456789"), "b": Binary(b"\x00\xff"), "t": True, "z": None,
            "l": [1, "a", {"x": [None]}], "m": {"a": {"b": Decimal("1.5")}}, "ss": {"a", "b"}, "ns": {Decimal(1), Decimal("2.5")}, "bs": {Binary(b"1"), Binary(b"2")}, "el": [], "em": {}}
    table.put_item(Item=item)
    assert table.get_item(Key={"pk": item["pk"], "sk": 1})["Item"] == item
    assert "Item" not in table.get_item(Key={"pk": "none", "sk": 1})
    assert table.get_item(Key={"pk": item["pk"], "sk": 1}, ProjectionExpression="#l[2].x, m.a, nope", ExpressionAttributeNames={"#l": "l"})["Item"] == {"l": [{"x": [None]}], "m": {"a": {"b": Decimal("1.5")}}}


def test_numbers_are_exact_and_in_one_form(raw, table):
    p = pk()
    for i, (sent, stored) in enumerate([("1.10", "1.1"), ("1E3", "1000"), ("-0.0", "0"), ("0.00001", "0.00001"), ("12345678901234567890123456789012345678", "12345678901234567890123456789012345678")]):
        raw.put_item(TableName=table.name, Item={"pk": {"S": p}, "sk": {"N": str(i)}, "v": {"N": sent}})
        assert raw.get_item(TableName=table.name, Key={"pk": {"S": p}, "sk": {"N": f"{i}.0"}})["Item"]["v"] == {"N": stored}
    r = table.update_item(Key={"pk": p, "sk": 9}, UpdateExpression="SET a = :a + :b", ExpressionAttributeValues={":a": Decimal("0.1"), ":b": Decimal("0.2")}, ReturnValues="ALL_NEW")
    assert r["Attributes"]["a"] == Decimal("0.3")
    fails("ValidationException", "38 (significant )?digits", raw.put_item, TableName=table.name, Item={"pk": {"S": p}, "sk": {"N": "1"}, "v": {"N": "1" * 39}})


def test_put_and_delete_with_conditions(table):
    key = {"pk": pk(), "sk": 1}
    assert "Attributes" not in table.put_item(Item={**key, "v": 1}, ConditionExpression=Attr("pk").not_exists())
    r = fails("ConditionalCheckFailedException", "The conditional request failed", table.put_item, Item={**key, "v": 2}, ConditionExpression=Attr("pk").not_exists(), ReturnValuesOnConditionCheckFailure="ALL_OLD")
    assert r["Item"]["v"] == {"N": "1"}
    assert table.put_item(Item={**key, "v": 3}, ReturnValues="ALL_OLD")["Attributes"]["v"] == 1
    fails("ConditionalCheckFailedException", "conditional request failed", table.delete_item, Key=key, ConditionExpression=Attr("v").lt(3))
    # A missing attribute is different from any value.
    assert table.delete_item(Key=key, ConditionExpression=Attr("v").gte(3) & Attr("nope").ne("x"), ReturnValues="ALL_OLD")["Attributes"]["v"] == 3
    assert "Attributes" not in table.delete_item(Key=key, ReturnValues="ALL_OLD")


def test_update_expressions(table):
    key = {"pk": pk(), "sk": 1}
    up = lambda e, returns="ALL_NEW", names={}, **v: table.update_item(Key=key, UpdateExpression=e, ReturnValues=returns, **({"ExpressionAttributeNames": names} if names else {}),
                                                                       **({"ExpressionAttributeValues": {f":{k}": x for k, x in v.items()}} if v else {})).get("Attributes")
    assert up("SET n = if_not_exists(n, :zero) + :one, m = :m, l = :l", zero=0, one=1, m={"a": 1}, l=[1, 2, 3]) == {**key, "n": 1, "m": {"a": 1}, "l": [1, 2, 3]}
    # DynamoDB Local returns the whole of m and l here. Which one AWS returns has not been confirmed.
    new = up("SET n = n + :one, m.#b = :one, l[1] = :one", "UPDATED_NEW", {"#b": "b"}, one=1)
    assert new == ({"n": 2, "m": {"a": 1, "b": 1}, "l": [1, 1, 3]} if OTHER else {"n": 2, "m": {"b": 1}, "l": [1]})
    assert up("SET l = list_append(l, :x)", "UPDATED_OLD", x=[4]) == {"l": [1, 1, 3]}
    up("REMOVE m.a")
    assert up("ADD tags :t, n :five", t={"a", "b"}, five=5)["n"] == 7
    assert up("DELETE tags :t", t={"a"})["tags"] == {"b"}
    assert "tags" not in up("DELETE tags :t", t={"b"})
    assert up("REMOVE l[0], l[1]")["l"] == [3, 4]
    assert up("SET n = l, l = n", "UPDATED_NEW") == {"n": [3, 4], "l": 7}
    for e, match, v in [("SET sk = :x", "part of the key", {"x": 5}), ("SET a.b = :x", "invalid for update", {"x": 5}), ("SET q = nope", "does not exist in the item", {}), ("SET #m = :x, m.b = :x", "overlap", {"x": 1}),
                        ("SET status = :x", "reserved keyword: status", {"x": 1}), ("SET a = :y", "not defined; attribute value: :y", {"x": 1}), ("SET a = :x", r"unused in expressions: keys: \{:z\}", {"x": 1, "z": 1}), ("SET a = = :x", "Syntax error", {"x": 1}), ("SET pk = pk + :x", "part of the key|incorrect", {"x": 1})]:
        with pytest.raises(ClientError, match=match):
            up(e, names={"#m": "m"} if "#m" in e else {}, **v)
    fails("ValidationException", "does not match the schema|conditions on the keys is invalid", table.update_item, Key={"pk": "a"})


def test_query(table):
    p = pk()
    for n in (-10, -2, -1.5, 0, 1, 2, 10, 100):
        table.put_item(Item={"pk": p, "sk": Decimal(str(n)), "even": n % 2 == 0, "big": "x" * 10})
    sks = lambda **kw: [float(i["sk"]) for i in table.query(**kw)["Items"]]
    assert sks(KeyConditionExpression=Key("pk").eq(p)) == [-10, -2, -1.5, 0, 1, 2, 10, 100]
    assert sks(KeyConditionExpression=Key("pk").eq(p) & Key("sk").between(-2, 2), ScanIndexForward=False) == [2, 1, 0, -1.5, -2]
    assert sks(KeyConditionExpression=Key("pk").eq(p) & Key("sk").gt(2)) == [10, 100]
    r = table.query(KeyConditionExpression=Key("pk").eq(p), FilterExpression=Attr("even").eq(True), Limit=4)
    assert (r["Count"], r["ScannedCount"], r["LastEvaluatedKey"]) == (3, 4, {"pk": p, "sk": 0})
    r = table.query(KeyConditionExpression=Key("pk").eq(p), ExclusiveStartKey=r["LastEvaluatedKey"], ProjectionExpression="sk")
    assert r["Items"] == [{"sk": 1}, {"sk": 2}, {"sk": 10}, {"sk": 100}] and "LastEvaluatedKey" not in r
    r = table.query(KeyConditionExpression=Key("pk").eq(p), Select="COUNT")
    assert r["Count"] == 8 and "Items" not in r
    fails("ValidationException", "missed key schema element", table.query, KeyConditionExpression=Key("sk").eq(1))
    fails("ValidationException", "non-primary key attributes", table.query, KeyConditionExpression=Key("pk").eq(p), FilterExpression=Attr("sk").eq(1))


def test_query_text_sort_keys_and_big_pages(db):
    t = make(db, sort="S")
    with t.batch_writer() as w:
        for i in range(30):
            w.put_item(Item={"pk": "a", "sk": f"order#{i:03}", "data": "x" * 100_000})
        w.put_item(Item={"pk": "a", "sk": "user#1"})
        w.put_item(Item={"pk": "a", "sk": "É"})
    first = t.query(KeyConditionExpression=Key("pk").eq("a") & Key("sk").begins_with("order#"))
    assert 9 <= first["Count"] <= 12 and "LastEvaluatedKey" in first
    pages = db.meta.client.get_paginator("query").paginate(TableName=t.name, KeyConditionExpression=Key("pk").eq("a"))
    assert [i["sk"] for p in pages for i in p["Items"]] == [f"order#{i:03}" for i in range(30)] + ["user#1", "É"]


def test_indexes(db):
    t = make(db, indexes=[("by_owner", "owner", "sk", {"ProjectionType": "ALL"}), ("small", "owner", None, {"ProjectionType": "INCLUDE", "NonKeyAttributes": ["a"]})], local=[("by_color", "pk", "color", {"ProjectionType": "KEYS_ONLY"})])
    for i in range(4):
        t.put_item(Item={"pk": f"p{i}", "sk": 10 - i, "owner": "ann", "a": i, "b": i, "color": "red"})
    t.put_item(Item={"pk": "p9", "sk": 1, "a": 9})
    q = lambda index, k, **kw: t.query(IndexName=index, KeyConditionExpression=k, **kw)
    assert [i["pk"] for i in q("by_owner", Key("owner").eq("ann"))["Items"]] == ["p3", "p2", "p1", "p0"]
    first = q("by_owner", Key("owner").eq("ann"), Limit=2)
    assert set(first["LastEvaluatedKey"]) == {"pk", "sk", "owner"}
    assert [i["pk"] for i in q("by_owner", Key("owner").eq("ann"), ExclusiveStartKey=first["LastEvaluatedKey"])["Items"]] == ["p1", "p0"]
    assert set(q("small", Key("owner").eq("ann"))["Items"][0]) == {"pk", "sk", "owner", "a"}
    assert set(q("by_color", Key("pk").eq("p1") & Key("color").eq("red"))["Items"][0]) == {"pk", "sk", "color"}
    assert q("by_color", Key("pk").eq("p1"), ProjectionExpression="b")["Items"] == [{"b": 1}]
    fails("ValidationException", "does not project", t.query, IndexName="small", KeyConditionExpression=Key("owner").eq("ann"), ProjectionExpression="b")
    fails("ValidationException", "Consistent reads are not supported", t.query, IndexName="small", KeyConditionExpression=Key("owner").eq("ann"), ConsistentRead=True)
    fails("ValidationException", "Type mismatch for Index Key", t.put_item, Item={"pk": "x", "sk": 1, "owner": 5})
    t.update_item(Key={"pk": "p0", "sk": 10}, UpdateExpression="REMOVE #o", ExpressionAttributeNames={"#o": "owner"})
    t.delete_item(Key={"pk": "p1", "sk": 9})
    assert t.scan(IndexName="by_owner")["Count"] == 2


def test_scan_in_segments(db):
    t = make(db, sort=None)
    with t.batch_writer() as w:
        for i in range(60):
            w.put_item(Item={"pk": str(i), "n": i})
    parts = [[i["pk"] for i in t.scan(Segment=s, TotalSegments=3)["Items"]] for s in range(3)]
    assert sorted(sum(parts, []), key=int) == [str(i) for i in range(60)] and all(parts)
    r = t.scan(FilterExpression=Attr("n").gte(50))
    assert (r["Count"], r["ScannedCount"]) == (10, 60)


def test_batches(db, table):
    p = pk()
    items = [{"PutRequest": {"Item": {"pk": p, "sk": i}}} for i in range(25)]
    assert db.batch_write_item(RequestItems={table.name: items})["UnprocessedItems"] == {}
    r = db.batch_get_item(RequestItems={table.name: {"Keys": [{"pk": p, "sk": i} for i in range(30)]}})
    assert len(r["Responses"][table.name]) == 25 and r["UnprocessedKeys"] == {}
    fails("ValidationException", "Too many items|less than or equal to 25", db.batch_write_item, RequestItems={table.name: items + [{"PutRequest": {"Item": {"pk": p, "sk": 99}}}]})
    fails("ValidationException", "duplicates", db.batch_write_item, RequestItems={table.name: items[:1] * 2})


def test_transactions(raw, table):
    a, b = pk(), pk()
    put = lambda p, **kw: {"Put": {"TableName": table.name, "Item": {"pk": {"S": p}, "sk": {"N": "1"}, "n": {"N": "1"}}, **kw}}
    raw.transact_write_items(TransactItems=[put(a), put(b)])
    add = lambda p, n: {"Update": {"TableName": table.name, "Key": {"pk": {"S": p}, "sk": {"N": "1"}}, "UpdateExpression": "SET n = n + :n", "ConditionExpression": "n >= :min", "ExpressionAttributeValues": {":n": {"N": str(n)}, ":min": {"N": str(max(-n, 0))}}}}
    raw.transact_write_items(TransactItems=[add(a, -1), add(b, 1)], ClientRequestToken="same" + a)
    raw.transact_write_items(TransactItems=[add(a, -1), add(b, 1)], ClientRequestToken="same" + a)
    with pytest.raises(raw.exceptions.TransactionCanceledException) as e:
        raw.transact_write_items(TransactItems=[add(b, 1), add(a, -1)])
    assert [r["Code"] for r in e.value.response["CancellationReasons"]] == ["None", "ConditionalCheckFailed"]
    get = lambda p: {"Get": {"TableName": table.name, "Key": {"pk": {"S": p}, "sk": {"N": "1"}}}}
    r = raw.transact_get_items(TransactItems=[get(a), get(b), get("none")])["Responses"]
    assert [x.get("Item", {}).get("n") for x in r] == [{"N": "0"}, {"N": "2"}, None]
    fails("ValidationException", "multiple operations on one item", raw.transact_write_items, TransactItems=[put(a), add(a, 1)])


def test_counter_is_correct_with_many_writers(url, table):
    p = pk()

    def work(_):
        c = client("dynamodb", url)
        for _ in range(25):
            c.update_item(TableName=table.name, Key={"pk": {"S": p}, "sk": {"N": "1"}}, UpdateExpression="ADD n :one", ExpressionAttributeValues={":one": {"N": "1"}})

    with ThreadPoolExecutor(8) as pool:
        list(pool.map(work, range(8)))
    assert table.get_item(Key={"pk": p, "sk": 1})["Item"]["n"] == 200


def test_mistakes(table, raw):
    for item, match in [({"pk": "a"}, "Missing the key sk|required keys was not given"), ({"pk": 1, "sk": 1}, "Type mismatch for key"), ({"pk": "", "sk": 1}, "empty string value"), ({"pk": "a", "sk": 1, "v": "x" * 410_000}, "Item size has exceeded")]:
        fails("ValidationException", match, table.put_item, Item=item)
    fails("ResourceNotFoundException", "resource not found|non-existent table", raw.get_item, TableName="missing", Key={"pk": {"S": "a"}})


def test_tables(db, raw):
    t = make(db, DeletionProtectionEnabled=False)
    raw.get_waiter("table_exists").wait(TableName=t.name)
    d = raw.describe_table(TableName=t.name)["Table"]
    assert (d["TableStatus"], d["BillingModeSummary"]["BillingMode"], d["ItemCount"]) == ("ACTIVE", "PAY_PER_REQUEST", 0)
    fails("ResourceInUseException", "Table already exists", raw.create_table, TableName=t.name, KeySchema=d["KeySchema"], AttributeDefinitions=d["AttributeDefinitions"], BillingMode="PAY_PER_REQUEST")
    assert t.name in [n for p in raw.get_paginator("list_tables").paginate(PaginationConfig={"PageSize": 2}) for n in p["TableNames"]]
    t.put_item(Item={"pk": "a", "sk": 1, "kind": "x"})
    raw.update_table(TableName=t.name, AttributeDefinitions=[*d["AttributeDefinitions"], {"AttributeName": "kind", "AttributeType": "S"}],
                     GlobalSecondaryIndexUpdates=[{"Create": {"IndexName": "late", "KeySchema": [{"AttributeName": "kind", "KeyType": "HASH"}], "Projection": {"ProjectionType": "ALL"}}}])
    for _ in range(50):
        if raw.describe_table(TableName=t.name)["Table"]["GlobalSecondaryIndexes"][0]["IndexStatus"] == "ACTIVE":
            break
        time.sleep(0.1)
    assert t.query(IndexName="late", KeyConditionExpression=Key("kind").eq("x"))["Count"] == 1
    raw.update_time_to_live(TableName=t.name, TimeToLiveSpecification={"Enabled": True, "AttributeName": "expires"})
    assert raw.describe_time_to_live(TableName=t.name)["TimeToLiveDescription"] == {"TimeToLiveStatus": "ENABLED", "AttributeName": "expires"}
    t.delete()
    raw.get_waiter("table_not_exists").wait(TableName=t.name)


def test_streams(db, url):
    t = make(db, StreamSpecification={"StreamEnabled": True, "StreamViewType": "NEW_AND_OLD_IMAGES"})
    s = client("dynamodbstreams", url)
    arn = s.list_streams(TableName=t.name)["Streams"][0]["StreamArn"]
    shard = s.describe_stream(StreamArn=arn)["StreamDescription"]["Shards"][0]["ShardId"]
    key = {"pk": "a", "sk": 1}
    t.put_item(Item={**key, "v": 1})
    t.put_item(Item={**key, "v": 1})  # Nothing changed, so there is no record.
    t.update_item(Key=key, UpdateExpression="SET v = :v", ExpressionAttributeValues={":v": 2})
    t.delete_item(Key=key)
    it = s.get_shard_iterator(StreamArn=arn, ShardId=shard, ShardIteratorType="TRIM_HORIZON")["ShardIterator"]
    r = s.get_records(ShardIterator=it)
    seen = [(x["eventName"], x["dynamodb"].get("OldImage", {}).get("v"), x["dynamodb"].get("NewImage", {}).get("v")) for x in r["Records"]]
    assert seen == [("INSERT", None, {"N": "1"}), ("MODIFY", {"N": "1"}, {"N": "2"}), ("REMOVE", {"N": "2"}, None)]
    assert s.get_records(ShardIterator=r["NextShardIterator"])["Records"] == []
    it = s.get_shard_iterator(StreamArn=arn, ShardId=shard, ShardIteratorType="AFTER_SEQUENCE_NUMBER", SequenceNumber=r["Records"][0]["dynamodb"]["SequenceNumber"])["ShardIterator"]
    assert [x["eventName"] for x in s.get_records(ShardIterator=it, Limit=1)["Records"]] == ["MODIFY"]


@ours_only
def test_expired_items_are_deleted(db, raw, url):
    t = make(db, StreamSpecification={"StreamEnabled": True, "StreamViewType": "KEYS_ONLY"})
    raw.update_time_to_live(TableName=t.name, TimeToLiveSpecification={"Enabled": True, "AttributeName": "expires"})
    now = int(time.time())
    for i, at in enumerate((now - 10, now + 1000, 5)):
        t.put_item(Item={"pk": str(i), "sk": 1, "expires": at})
    end = time.time() + 15
    while t.scan()["Count"] == 3 and time.time() < end:
        time.sleep(0.3)
    assert sorted(i["pk"] for i in t.scan()["Items"]) == ["1", "2"]


@ours_only
def test_restart_keeps_items_and_old_parameters_are_refused(launch, tmp_path):
    process, url = launch(tmp_path)
    c = client("dynamodb", url)
    c.create_table(TableName="kept", KeySchema=[{"AttributeName": "a", "KeyType": "HASH"}], AttributeDefinitions=[{"AttributeName": "a", "AttributeType": "S"}], BillingMode="PAY_PER_REQUEST")
    c.put_item(TableName="kept", Item={"a": {"S": "1"}})
    with pytest.raises(ClientError, match="KeyConditions"):
        c.query(TableName="kept", KeyConditions={"a": {"ComparisonOperator": "EQ", "AttributeValueList": [{"S": "1"}]}})
    process.kill(), process.wait()
    assert client("dynamodb", launch(tmp_path)[1]).scan(TableName="kept")["Items"] == [{"a": {"S": "1"}}]
