"""Step Functions through the real AWS SDK. Only the last test needs Docker."""
import json, socket, subprocess, threading, time, uuid

import boto3, pytest
from botocore.exceptions import ClientError

from conftest import client
from lambdas import function

# Two operations put "sync-" in front of the host name, which an address such as 127.0.0.1 cannot have.
PLAIN = boto3.session.Config(inject_host_prefix=False)
ROLE = "arn:aws:iam::000000000000:role/flow"


@pytest.fixture(scope="module")
def sfn(endpoint):
    return client("stepfunctions", endpoint, config=PLAIN)


def machine(sfn, definition, **kw):
    if "States" not in definition:
        definition = {"StartAt": "S", "States": {"S": {"End": True, **definition}}}
    return sfn.create_state_machine(name=f"m-{uuid.uuid4().hex[:8]}", definition=json.dumps(definition), roleArn=ROLE, **kw)["stateMachineArn"]


def wait(sfn, arn, seconds=30):
    for _ in range(seconds * 20):
        d = sfn.describe_execution(executionArn=arn)
        if d["status"] != "RUNNING":
            return d
        time.sleep(0.05)
    raise AssertionError("still running")


def run(sfn, definition, data=None):
    arn = sfn.start_execution(stateMachineArn=machine(sfn, definition), input=json.dumps(data if data is not None else {}))["executionArn"]
    return wait(sfn, arn)


def out(sfn, definition, data=None):
    d = run(sfn, definition, data)
    assert d["status"] == "SUCCEEDED", (d.get("error"), d.get("cause"))
    return json.loads(d["output"])


def types(sfn, arn):
    return [e["type"] for p in sfn.get_paginator("get_execution_history").paginate(executionArn=arn) for e in p["events"]]


def refused(code, f, **kw):
    with pytest.raises(ClientError) as e:
        f(**kw)
    assert e.value.response["Error"]["Code"] == code, e.value
    return str(e.value)


def test_state_machines(sfn):
    name = f"m-{uuid.uuid4().hex[:8]}"
    d = json.dumps({"StartAt": "A", "States": {"A": {"Type": "Succeed"}}})
    made = sfn.create_state_machine(name=name, definition=d, roleArn=ROLE, tags=[{"key": "team", "value": "a"}])
    arn = made["stateMachineArn"]
    assert arn == f"arn:aws:states:us-east-1:000000000000:stateMachine:{name}"
    assert sfn.create_state_machine(name=name, definition=d, roleArn=ROLE)["creationDate"] == made["creationDate"]
    refused("StateMachineAlreadyExists", sfn.create_state_machine, name=name, definition=d, roleArn=ROLE + "2")
    got = sfn.describe_state_machine(stateMachineArn=arn)
    assert (got["definition"], got["status"], got["type"], got["loggingConfiguration"]["level"]) == (d, "ACTIVE", "STANDARD", "OFF")
    assert arn in [m["stateMachineArn"] for p in sfn.get_paginator("list_state_machines").paginate() for m in p["stateMachines"]]
    sfn.tag_resource(resourceArn=arn, tags=[{"key": "x", "value": "1"}])
    sfn.untag_resource(resourceArn=arn, tagKeys=["team"])
    assert sfn.list_tags_for_resource(resourceArn=arn)["tags"] == [{"key": "x", "value": "1"}]
    sfn.update_state_machine(stateMachineArn=arn, roleArn=ROLE + "3")
    assert sfn.describe_state_machine(stateMachineArn=arn)["roleArn"] == ROLE + "3"
    sfn.delete_state_machine(stateMachineArn=arn)
    refused("StateMachineDoesNotExist", sfn.describe_state_machine, stateMachineArn=arn)
    refused("StateMachineDoesNotExist", sfn.start_execution, stateMachineArn=arn)
    refused("InvalidName", sfn.create_state_machine, name="a b", definition=d, roleArn=ROLE)


def test_mistakes_in_definitions(sfn):
    bad = {"StartAt": "X", "States": {"A": {"Type": "Task", "Next": "B"}}}
    assert "Invalid State Machine Definition" in refused("InvalidDefinition", sfn.create_state_machine, name="bad", definition=json.dumps(bad), roleArn=ROLE)
    refused("InvalidDefinition", sfn.create_state_machine, name="bad", definition="{", roleArn=ROLE)
    v = sfn.validate_state_machine_definition(definition=json.dumps(bad))
    assert v["result"] == "FAIL" and len(v["diagnostics"]) >= 3 and all(d["severity"] == "ERROR" for d in v["diagnostics"])
    assert sfn.validate_state_machine_definition(definition=json.dumps({"StartAt": "A", "States": {"A": {"Type": "Succeed"}}}))["result"] == "OK"
    # A service we cannot do is refused at once, not when the workflow gets there.
    glue = {"StartAt": "A", "States": {"A": {"Type": "Task", "Resource": "arn:aws:states:::glue:startJobRun.sync", "End": True}}}
    refused("NotImplemented", sfn.create_state_machine, name="glue", definition=json.dumps(glue), roleArn=ROLE)


def test_data_flow(sfn):
    d = {"StartAt": "A", "States": {
        "A": {"Type": "Pass", "InputPath": "$.order", "Parameters": {"id.$": "$.id", "all.$": "States.Format('{}-{}', $.id, $$.Execution.Name)", "n.$": "States.MathAdd($.n, 2)"}, "ResultPath": "$.made", "Next": "B"},
        "B": {"Type": "Pass", "Result": {"x": [1, 2]}, "ResultPath": "$.b", "OutputPath": "$['made','b']", "Next": "C"},
        "C": {"Type": "Pass", "End": True}}}
    d["States"]["B"]["OutputPath"] = "$"
    arn = machine(sfn, d)
    e = sfn.start_execution(stateMachineArn=arn, name="first", input=json.dumps({"order": {"id": "o1", "n": 3}}))["executionArn"]
    r = wait(sfn, e)
    assert json.loads(r["output"]) == {"order": {"id": "o1", "n": 3}, "made": {"id": "o1", "all": "o1-first", "n": 5}, "b": {"x": [1, 2]}}
    assert types(sfn, e) == ["ExecutionStarted", "PassStateEntered", "PassStateExited", "PassStateEntered", "PassStateExited", "PassStateEntered", "PassStateExited", "ExecutionSucceeded"]
    refused("ExecutionAlreadyExists", sfn.start_execution, stateMachineArn=arn, name="first", input='{"other": 1}')
    refused("InvalidExecutionInput", sfn.start_execution, stateMachineArn=arn, input="{")
    assert out(sfn, {"Type": "Pass", "OutputPath": None}, {"a": 1}) == {}
    bad = run(sfn, {"Type": "Pass", "InputPath": "$.nope"}, {"a": 1})
    assert (bad["status"], bad["error"]) == ("FAILED", "States.Runtime")


def test_choices(sfn):
    d = {"StartAt": "C", "States": {
        "C": {"Type": "Choice", "Default": "Other", "Choices": [
            {"And": [{"Variable": "$.n", "IsNumeric": True}, {"Variable": "$.n", "NumericGreaterThan": 10}], "Next": "Big"},
            {"Variable": "$.s", "IsPresent": True, "Next": "Text"}]},
        "Big": {"Type": "Pass", "Result": "big", "End": True}, "Text": {"Type": "Pass", "Result": "text", "End": True}, "Other": {"Type": "Fail", "Error": "Nope", "CausePath": "$.why"}}}
    arn = machine(sfn, d)
    go = lambda v: wait(sfn, sfn.start_execution(stateMachineArn=arn, input=json.dumps(v))["executionArn"])
    assert go({"n": 11})["output"] == '"big"' and go({"n": 1, "s": ""})["output"] == '"text"'
    f = go({"n": 1, "why": "too small"})
    assert (f["status"], f["error"], f["cause"], f["redriveStatus"]) == ("FAILED", "Nope", "too small", "REDRIVABLE")
    d["States"]["C"].pop("Default")
    d["States"].pop("Other")
    assert run(sfn, d, {"n": 1})["error"] == "States.NoChoiceMatched"


def test_jsonata_and_variables(sfn):
    d = {"QueryLanguage": "JSONata", "StartAt": "A", "States": {
        "A": {"Type": "Pass", "Assign": {"total": "{% $sum($states.input.items.price) %}", "who": "{% $states.context.Execution.Name %}"}, "Next": "C"},
        "C": {"Type": "Choice", "Default": "Small", "Choices": [{"Condition": "{% $total > 10 %}", "Next": "Big", "Assign": {"kind": "big"}}]},
        "Big": {"Type": "Pass", "Output": {"t": "{% $total %}", "kind": "{% $kind %}", "names": "{% $states.input.items[price > 5].name %}"}, "End": True},
        "Small": {"Type": "Succeed", "Output": "{% 'small' %}"}}}
    assert out(sfn, d, {"items": [{"name": "a", "price": 4}, {"name": "b", "price": 9}, {"name": "c", "price": 7}]}) == {"t": 20, "kind": "big", "names": ["b", "c"]}
    assert out(sfn, d, {"items": [{"name": "a", "price": 4}]}) == "small"
    f = run(sfn, {"QueryLanguage": "JSONata", "Type": "Pass", "Output": "{% $states.input.nothing %}"})
    assert f["error"] == "States.QueryEvaluationError" and "undefined" in f["cause"]
    # Variables work with JSONPath as well.
    d = {"StartAt": "A", "States": {"A": {"Type": "Pass", "Result": {"v": 7}, "Assign": {"x.$": "$.v"}, "Next": "B"}, "B": {"Type": "Pass", "Parameters": {"x.$": "$x"}, "End": True}}}
    assert out(sfn, d) == {"x": 7}


def test_wait_and_timeouts(sfn):
    t = time.time()
    assert out(sfn, {"Type": "Wait", "SecondsPath": "$.s"}, {"s": 1}) == {"s": 1} and time.time() - t >= 1
    assert out(sfn, {"Type": "Wait", "Timestamp": "2020-01-01T00:00:00Z"}) == {}
    r = run(sfn, {"TimeoutSeconds": 1, "StartAt": "W", "States": {"W": {"Type": "Wait", "Seconds": 60, "End": True}}})
    assert r["status"] == "TIMED_OUT"
    e = sfn.start_execution(stateMachineArn=machine(sfn, {"Type": "Wait", "Seconds": 60}))["executionArn"]
    sfn.stop_execution(executionArn=e, error="Mine", cause="enough")
    r = wait(sfn, e)
    assert (r["status"], r["error"], r["cause"]) == ("ABORTED", "Mine", "enough") and types(sfn, e)[-1] == "ExecutionAborted"


def test_parallel_and_map(sfn):
    branch = lambda v: {"StartAt": "P" + v, "States": {"P" + v: {"Type": "Pass", "Parameters": {v + ".$": "$.n"}, "End": True}}}
    assert out(sfn, {"Type": "Parallel", "Branches": [branch("a"), branch("b")], "ResultPath": "$.r"}, {"n": 1}) == {"n": 1, "r": [{"a": 1}, {"b": 1}]}
    m = {"Type": "Map", "ItemsPath": "$.items", "MaxConcurrency": 2, "ItemSelector": {"v.$": "$$.Map.Item.Value", "i.$": "$$.Map.Item.Index", "k.$": "$.k"},
         "ItemProcessor": {"StartAt": "X", "States": {"X": {"Type": "Pass", "End": True}}}}
    assert out(sfn, m, {"items": ["a", "b", "c"], "k": 9}) == [{"v": v, "i": i, "k": 9} for i, v in enumerate("abc")]
    assert out(sfn, m, {"items": [], "k": 9}) == []
    m = {"QueryLanguage": "JSONata", "Type": "Map", "Items": "{% [1..4] %}", "ItemProcessor": {"StartAt": "X", "States": {"X": {"Type": "Pass", "Output": "{% $states.input * 2 %}", "End": True}}}}
    assert out(sfn, m) == [2, 4, 6, 8]
    # One failing branch ends the others, and can be caught.
    fail = {"StartAt": "F", "States": {"F": {"Type": "Fail", "Error": "Bad", "Cause": "why"}}}
    slow = {"StartAt": "W", "States": {"W": {"Type": "Wait", "Seconds": 60, "End": True}}}
    d = {"StartAt": "P", "States": {"P": {"Type": "Parallel", "Branches": [slow, fail], "Catch": [{"ErrorEquals": ["Bad"], "ResultPath": "$.e", "Next": "Z"}], "End": True}, "Z": {"Type": "Pass", "End": True}}}
    assert out(sfn, d, {"n": 1}) == {"n": 1, "e": {"Error": "Bad", "Cause": "why"}}


def test_retries(sfn, endpoint):
    task = {"Type": "Task", "Resource": "arn:aws:states:::dynamodb:getItem", "Parameters": {"TableName": "missing", "Key": {"id": {"S": "1"}}},
            "Retry": [{"ErrorEquals": ["DynamoDB.ResourceNotFoundException"], "IntervalSeconds": 1, "MaxAttempts": 2, "BackoffRate": 1}]}
    t = time.time()
    r = run(sfn, task)
    assert r["error"] == "DynamoDB.ResourceNotFoundException" and "Status Code: 400" in r["cause"] and time.time() - t >= 2
    assert types(sfn, r["executionArn"]).count("TaskFailed") == 3
    task["Retry"][0]["MaxAttempts"] = 0
    task["Catch"] = [{"ErrorEquals": ["States.ALL"], "Next": "Done"}]
    assert out(sfn, {"StartAt": "S", "States": {"S": {**task, "End": True}, "Done": {"Type": "Pass", "OutputPath": "$.Error", "End": True}}}) == "DynamoDB.ResourceNotFoundException"


def test_calls_to_services(sfn, endpoint, s3, bucket):
    db, sqs, sns, sm = (client(n, endpoint) for n in ("dynamodb", "sqs", "sns", "secretsmanager"))
    db.create_table(TableName="flow", KeySchema=[{"AttributeName": "id", "KeyType": "HASH"}], AttributeDefinitions=[{"AttributeName": "id", "AttributeType": "S"}], BillingMode="PAY_PER_REQUEST")
    q = sqs.create_queue(QueueName="flow")["QueueUrl"]
    topic = sns.create_topic(Name="flow")["TopicArn"]
    sns.subscribe(TopicArn=topic, Protocol="sqs", Endpoint="arn:aws:sqs:us-east-1:000000000000:flow", Attributes={"RawMessageDelivery": "true"})
    sm.create_secret(Name="flow", SecretString="s3cret")
    s = lambda r, p, **k: {"Type": "Task", "Resource": "arn:aws:states:::" + r, "Parameters": p, **k}
    steps = [
        s("dynamodb:putItem", {"TableName": "flow", "Item": {"id": {"S.$": "$.id"}}}, ResultPath=None),
        s("dynamodb:getItem", {"TableName": "flow", "Key": {"id": {"S.$": "$.id"}}}, ResultPath="$.got", ResultSelector={"id.$": "$.Item.id.S"}),
        s("aws-sdk:dynamodb:scan", {"TableName": "flow"}, ResultPath="$.scan", ResultSelector={"n.$": "$.Count"}),
        s("sqs:sendMessage", {"QueueUrl": q, "MessageBody": {"id.$": "$.id"}}, ResultPath="$.sqs"),
        s("sns:publish", {"TopicArn": topic, "Message": "from sns"}, ResultPath="$.sns"),
        s("events:putEvents", {"Entries": [{"Source": "me", "DetailType": "t", "Detail": {"a": 1}}]}, ResultPath="$.ev"),
        s("aws-sdk:secretsmanager:getSecretValue", {"SecretId": "flow"}, ResultPath="$.secret", ResultSelector={"v.$": "$.SecretString"}),
        s("aws-sdk:s3:putObject", {"Bucket": bucket, "Key": "a b/x.json", "Body": {"z": 1}}, ResultPath=None),
        s("aws-sdk:s3:getObject", {"Bucket": bucket, "Key": "a b/x.json"}, ResultPath="$.file", ResultSelector={"body.$": "States.StringToJson($.Body)"}),
        s("aws-sdk:s3:listObjectsV2", {"Bucket": bucket}, ResultPath="$.list", ResultSelector={"keys.$": "$.Contents[*].Key"}),
        s("aws-sdk:sfn:listStateMachines", {"MaxResults": 1}, ResultPath="$.sfn", ResultSelector={"name.$": "$.StateMachines[0].Name"}),
    ]
    states = {f"S{i}": {**v, **({"End": True} if i == len(steps) - 1 else {"Next": f"S{i + 1}"})} for i, v in enumerate(steps)}
    r = out(sfn, {"StartAt": "S0", "States": states}, {"id": "k1"})
    assert r["got"] == {"id": "k1"} and r["scan"] == {"n": 1} and r["secret"] == {"v": "s3cret"} and r["file"] == {"body": {"z": 1}} and r["list"] == {"keys": ["a b/x.json"]}
    assert r["sqs"]["MessageId"] and r["sqs"]["SdkHttpMetadata"]["HttpStatusCode"] == 200 and r["ev"]["FailedEntryCount"] == 0 and r["sfn"]["name"]
    got = [m["Body"] for _ in range(3) for m in sqs.receive_message(QueueUrl=q, MaxNumberOfMessages=10, WaitTimeSeconds=1).get("Messages", [])]
    assert {"from sns", '{"id":"k1"}'} <= set(got)
    f = run(sfn, s("aws-sdk:s3:getObject", {"Bucket": bucket, "Key": "none"}))
    assert f["error"] == "S3.NoSuchKeyException" and "Status Code: 404" in f["cause"]


def test_nested_executions(sfn):
    inner = machine(sfn, {"Type": "Pass", "Parameters": {"twice.$": "States.MathAdd($.n, $.n)"}})
    call = lambda how, arn=inner: {"Type": "Task", "Resource": "arn:aws:states:::states:startExecution" + how, "Parameters": {"StateMachineArn": arn, "Input": {"n.$": "$.n"}}}
    assert out(sfn, call(""), {"n": 2})["ExecutionArn"].startswith(inner.replace(":stateMachine:", ":execution:"))
    assert json.loads(out(sfn, call(".sync"), {"n": 2})["Output"]) == {"twice": 4}
    assert out(sfn, call(".sync:2"), {"n": 2})["Output"] == {"twice": 4}
    f = run(sfn, call(".sync:2", machine(sfn, {"StartAt": "F", "States": {"F": {"Type": "Fail", "Error": "Deep"}}})), {"n": 1})
    assert f["error"] == "States.TaskFailed" and "Deep" in f["cause"]
    # Stopping the outer one stops the inner one.
    slow = machine(sfn, {"Type": "Wait", "Seconds": 60})
    e = sfn.start_execution(stateMachineArn=machine(sfn, call(".sync", slow)), input='{"n": 1}')["executionArn"]
    for _ in range(100):
        inside = sfn.list_executions(stateMachineArn=slow)["executions"]
        if inside:
            break
        time.sleep(0.05)
    sfn.stop_execution(executionArn=e)
    assert wait(sfn, inside[0]["executionArn"])["status"] == "ABORTED"


def test_task_tokens(sfn, endpoint):
    sqs = client("sqs", endpoint)
    q = sqs.create_queue(QueueName="tokens")["QueueUrl"]
    task = {"Type": "Task", "Resource": "arn:aws:states:::sqs:sendMessage.waitForTaskToken", "HeartbeatSeconds": 2, "Parameters": {"QueueUrl": q, "MessageBody": {"token.$": "$$.Task.Token"}}}
    arn = machine(sfn, task)

    def begin():
        e = sfn.start_execution(stateMachineArn=arn)["executionArn"]
        m = sqs.receive_message(QueueUrl=q, WaitTimeSeconds=10)["Messages"][0]
        sqs.delete_message(QueueUrl=q, ReceiptHandle=m["ReceiptHandle"])
        return e, json.loads(m["Body"])["token"]

    e, token = begin()
    for _ in range(3):
        time.sleep(1)
        sfn.send_task_heartbeat(taskToken=token)
    refused("InvalidOutput", sfn.send_task_success, taskToken=token, output="{")
    sfn.send_task_success(taskToken=token, output='{"ok": true}')
    assert json.loads(wait(sfn, e)["output"]) == {"ok": True} and "TaskSubmitted" in types(sfn, e)
    refused("TaskTimedOut", sfn.send_task_success, taskToken=token, output="{}")
    e, token = begin()
    sfn.send_task_failure(taskToken=token, error="No", cause="because")
    assert (lambda r: (r["error"], r["cause"]))(wait(sfn, e)) == ("No", "because")
    e, token = begin()
    r = wait(sfn, e)
    assert r["error"] == "States.HeartbeatTimeout" and "TaskTimedOut" in types(sfn, e)


def test_activities(sfn):
    a = sfn.create_activity(name="work")["activityArn"]
    assert sfn.create_activity(name="work")["activityArn"] == a and sfn.describe_activity(activityArn=a)["name"] == "work"
    got = []
    w = threading.Thread(target=lambda: got.append(sfn.get_activity_task(activityArn=a, workerName="w1")))
    w.start()
    time.sleep(0.3)
    e = sfn.start_execution(stateMachineArn=machine(sfn, {"Type": "Task", "Resource": a}), input='{"n": 1}')["executionArn"]
    w.join(10)
    assert json.loads(got[0]["input"]) == {"n": 1}
    sfn.send_task_success(taskToken=got[0]["taskToken"], output='"done"')
    assert wait(sfn, e)["output"] == '"done"'
    assert [t for t in types(sfn, e) if "Activity" in t] == ["ActivityScheduled", "ActivityStarted", "ActivitySucceeded"]
    sfn.delete_activity(activityArn=a)
    refused("ActivityDoesNotExist", sfn.describe_activity, activityArn=a)


def test_express(sfn, endpoint):
    logs = client("logs", endpoint)
    logs.create_log_group(logGroupName="/flows")
    arn = machine(sfn, {"Type": "Pass", "Result": {"v": 1}}, type="EXPRESS", loggingConfiguration={"level": "ALL", "includeExecutionData": True, "destinations": [{"cloudWatchLogsLogGroup": {"logGroupArn": "arn:aws:logs:us-east-1:000000000000:log-group:/flows:*"}}]})
    r = sfn.start_sync_execution(stateMachineArn=arn, input="{}")
    assert (r["status"], r["output"]) == ("SUCCEEDED", '{"v":1}') and r["billingDetails"]["billedDurationInMilliseconds"] >= 100
    lines = [json.loads(e["message"]) for e in logs.filter_log_events(logGroupName="/flows")["events"]]
    assert [l["type"] for l in lines] == ["ExecutionStarted", "PassStateEntered", "PassStateExited", "ExecutionSucceeded"]
    refused("StateMachineTypeNotSupported", sfn.list_executions, stateMachineArn=arn)
    refused("StateMachineTypeNotSupported", sfn.start_sync_execution, stateMachineArn=machine(sfn, {"Type": "Pass"}))
    token = {"StartAt": "S", "States": {"S": {"Type": "Task", "Resource": "arn:aws:states:::sqs:sendMessage.waitForTaskToken", "Parameters": {"QueueUrl": "q", "MessageBody": "x"}, "End": True}}}
    refused("InvalidDefinition", sfn.create_state_machine, name="x", type="EXPRESS", definition=json.dumps(token), roleArn=ROLE)


def test_versions_and_aliases(sfn):
    arn = machine(sfn, {"Type": "Pass", "Result": 1})
    v1 = sfn.publish_state_machine_version(stateMachineArn=arn, description="one")["stateMachineVersionArn"]
    assert v1 == arn + ":1" and sfn.publish_state_machine_version(stateMachineArn=arn)["stateMachineVersionArn"] == v1
    two = json.dumps({"StartAt": "S", "States": {"S": {"Type": "Pass", "Result": 2, "End": True}}})
    v2 = sfn.update_state_machine(stateMachineArn=arn, definition=two, publish=True)["stateMachineVersionArn"]
    route = lambda v: [{"stateMachineVersionArn": v, "weight": 100}]
    live = sfn.create_state_machine_alias(name="live", routingConfiguration=route(v1))["stateMachineAliasArn"]
    go = lambda a: wait(sfn, sfn.start_execution(stateMachineArn=a)["executionArn"])
    assert (go(live)["output"], go(v2)["output"], go(arn)["output"]) == ("1", "2", "2")
    sfn.update_state_machine_alias(stateMachineAliasArn=live, routingConfiguration=route(v2))
    r = go(live)
    assert (r["output"], r["stateMachineAliasArn"], r["stateMachineVersionArn"]) == ("2", live, v2)
    refused("ConflictException", sfn.delete_state_machine_version, stateMachineVersionArn=v2)
    sfn.delete_state_machine_version(stateMachineVersionArn=v1)
    assert [v["stateMachineVersionArn"] for v in sfn.list_state_machine_versions(stateMachineArn=arn)["stateMachineVersions"]] == [v2]
    assert sfn.describe_state_machine_alias(stateMachineAliasArn=live)["name"] == "live" and len(sfn.list_state_machine_aliases(stateMachineArn=arn)["stateMachineAliases"]) == 1
    sfn.delete_state_machine_alias(stateMachineAliasArn=live)
    refused("ResourceNotFound", sfn.describe_state_machine_alias, stateMachineAliasArn=live)


def test_redrive(sfn, endpoint):
    db = client("dynamodb", endpoint)
    d = {"StartAt": "A", "States": {"A": {"Type": "Pass", "Assign": {"id": "z"}, "Next": "B"}, "B": {"Type": "Task", "Resource": "arn:aws:states:::dynamodb:putItem", "Parameters": {"TableName": "later", "Item": {"id": {"S.$": "$id"}}}, "ResultPath": None, "End": True}}}
    e = sfn.start_execution(stateMachineArn=machine(sfn, d), input='{"k": 1}')["executionArn"]
    assert wait(sfn, e)["status"] == "FAILED"
    db.create_table(TableName="later", KeySchema=[{"AttributeName": "id", "KeyType": "HASH"}], AttributeDefinitions=[{"AttributeName": "id", "AttributeType": "S"}], BillingMode="PAY_PER_REQUEST")
    sfn.redrive_execution(executionArn=e)
    r = wait(sfn, e)
    assert (r["status"], r["redriveCount"], r["output"]) == ("SUCCEEDED", 1, '{"k":1}')
    t = types(sfn, e)
    # It goes on from the state that failed, not from the start.
    assert t.count("PassStateEntered") == 1 and t.count("TaskStateEntered") == 2 and "ExecutionRedriven" in t
    refused("ExecutionNotRedrivable", sfn.redrive_execution, executionArn=e)


def test_distributed_map(sfn, s3, bucket):
    s3.put_object(Bucket=bucket, Key="in/rows.csv", Body='id,name\n1,"a, b"\n2,c\n3,d\n')
    proc = lambda **s: {"ProcessorConfig": {"Mode": "DISTRIBUTED", "ExecutionType": "STANDARD"}, "StartAt": "X", "States": {"X": {"Type": "Pass", "End": True, **s}}}
    m = {"Type": "Map", "Label": "Rows", "ItemReader": {"Resource": "arn:aws:states:::s3:getObject", "ReaderConfig": {"InputType": "CSV", "CSVHeaderLocation": "FIRST_ROW"}, "Parameters": {"Bucket": bucket, "Key": "in/rows.csv"}}, "ItemProcessor": proc()}
    r = run(sfn, m)
    assert json.loads(r["output"]) == [{"id": "1", "name": "a, b"}, {"id": "2", "name": "c"}, {"id": "3", "name": "d"}]
    mr = sfn.list_map_runs(executionArn=r["executionArn"])["mapRuns"][0]["mapRunArn"]
    d = sfn.describe_map_run(mapRunArn=mr)
    assert (d["status"], d["itemCounts"]["succeeded"], d["executionCounts"]["total"]) == ("SUCCEEDED", 3, 3)
    assert len(sfn.list_executions(mapRunArn=mr)["executions"]) == 3
    # Batches, and results in S3.
    m["ItemBatcher"] = {"MaxItemsPerBatch": 2, "BatchInput": {"day": "mon"}}
    assert out(sfn, m) == [{"Items": [{"id": "1", "name": "a, b"}, {"id": "2", "name": "c"}], "BatchInput": {"day": "mon"}}, {"Items": [{"id": "3", "name": "d"}], "BatchInput": {"day": "mon"}}]
    m["ResultWriter"] = {"Resource": "arn:aws:states:::s3:putObject", "Parameters": {"Bucket": bucket, "Prefix": "out"}}
    w = out(sfn, m)["ResultWriterDetails"]
    manifest = json.loads(s3.get_object(Bucket=bucket, Key=w["Key"])["Body"].read())
    results = json.loads(s3.get_object(Bucket=bucket, Key=manifest["ResultFiles"]["SUCCEEDED"][0]["Key"])["Body"].read())
    assert len(results) == 2 and results[0]["Status"] == "SUCCEEDED"
    # Objects in a bucket as items.
    listed = {"Type": "Map", "ItemReader": {"Resource": "arn:aws:states:::s3:listObjectsV2", "Parameters": {"Bucket": bucket, "Prefix": "in/"}}, "ItemProcessor": proc(OutputPath="$.Key")}
    assert out(sfn, listed) == ["in/rows.csv"]
    # Some failures are allowed, too many are not.
    p = {"ProcessorConfig": {"Mode": "DISTRIBUTED", "ExecutionType": "EXPRESS"}, "StartAt": "C", "States": {"C": {"Type": "Choice", "Choices": [{"Variable": "$", "NumericEquals": 2, "Next": "F"}], "Default": "OK"}, "F": {"Type": "Fail", "Error": "Two"}, "OK": {"Type": "Succeed"}}}
    assert out(sfn, {"Type": "Map", "ToleratedFailureCount": 1, "ItemProcessor": p}, [1, 2, 3]) == [1, 3]
    f = run(sfn, {"Type": "Map", "ItemProcessor": p}, [1, 2, 3])
    assert f["error"] == "States.ExceedToleratedFailureThreshold"


def test_events_start_workflows_and_hear_of_them(sfn, endpoint):
    ev, sqs = client("events", endpoint), client("sqs", endpoint)
    arn = machine(sfn, {"Type": "Pass", "OutputPath": "$.detail"})
    q = sqs.create_queue(QueueName="ends")["QueueUrl"]
    ev.put_rule(Name="go", EventPattern='{"source": ["shop"]}')
    assert ev.put_targets(Rule="go", Targets=[{"Id": "1", "Arn": arn, "RoleArn": ROLE}])["FailedEntryCount"] == 0
    ev.put_rule(Name="ended", EventPattern=json.dumps({"source": ["aws.states"], "detail": {"status": ["SUCCEEDED"], "stateMachineArn": [arn]}}))
    ev.put_targets(Rule="ended", Targets=[{"Id": "1", "Arn": "arn:aws:sqs:us-east-1:000000000000:ends"}])
    ev.put_events(Entries=[{"Source": "shop", "DetailType": "order", "Detail": '{"id": 5}'}])
    m = json.loads(sqs.receive_message(QueueUrl=q, WaitTimeSeconds=10)["Messages"][0]["Body"])
    assert m["detail-type"] == "Step Functions Execution Status Change" and m["detail"]["output"] == '{"id":5}' and isinstance(m["detail"]["startDate"], int)


def test_test_state(sfn):
    d = {"Type": "Pass", "Parameters": {"a.$": "$.x"}, "ResultPath": "$.r", "Next": "Go"}
    r = sfn.test_state(definition=json.dumps(d), roleArn=ROLE, input='{"x": 1}', inspectionLevel="DEBUG")
    assert (r["status"], json.loads(r["output"]), r["nextState"]) == ("SUCCEEDED", {"x": 1, "r": {"a": 1}}, "Go")
    assert r["inspectionData"]["afterParameters"] == '{"a":1}'
    t = {"Type": "Task", "Resource": "arn:aws:states:::lambda:invoke", "Parameters": {"FunctionName": "f"}, "Retry": [{"ErrorEquals": ["Busy"], "MaxAttempts": 1}], "Catch": [{"ErrorEquals": ["States.ALL"], "Next": "Oops"}], "End": True}
    ok = sfn.test_state(definition=json.dumps(t), roleArn=ROLE, mock={"result": '{"StatusCode": 200}'})
    assert (ok["status"], ok["output"]) == ("SUCCEEDED", '{"StatusCode":200}')
    busy = {"errorOutput": {"error": "Busy", "cause": "x"}}
    assert sfn.test_state(definition=json.dumps(t), roleArn=ROLE, mock=busy)["status"] == "RETRIABLE"
    c = sfn.test_state(definition=json.dumps(t), roleArn=ROLE, mock=busy, stateConfiguration={"retrierRetryCount": 1})
    assert (c["status"], c["nextState"]) == ("CAUGHT_ERROR", "Oops")


def test_restart(launch, tmp_path):
    p, at = launch(tmp_path)
    sfn = client("stepfunctions", at)
    done = run(sfn, {"Type": "Pass"}, {"a": 1})["executionArn"]
    e = sfn.start_execution(stateMachineArn=machine(sfn, {"Type": "Wait", "Seconds": 2}))["executionArn"]
    time.sleep(0.3)
    p.terminate()
    p.wait(10)
    sfn = client("stepfunctions", launch(tmp_path)[1])
    assert wait(sfn, done)["output"] == '{"a":1}' and types(sfn, done)[-1] == "ExecutionSucceeded"
    r = wait(sfn, e)
    assert r["status"] == "ABORTED" and "restarted" in r["cause"]
    sfn.redrive_execution(executionArn=e)
    assert wait(sfn, e)["status"] == "SUCCEEDED"


def test_names_that_take_a_prefix(sfn, endpoint):
    at = endpoint.replace("127.0.0.1", "aws.localhost")
    try:
        socket.getaddrinfo("sync-aws.localhost", 80)
    except OSError:
        pytest.skip("this system does not resolve names below localhost")
    arn = machine(sfn, {"Type": "Pass", "Result": 5}, type="EXPRESS")
    assert client("stepfunctions", at).start_sync_execution(stateMachineArn=arn)["output"] == "5"


@pytest.mark.skipif(subprocess.run(["docker", "info"], capture_output=True).returncode != 0, reason="needs Docker")
def test_functions_and_containers(sfn, endpoint):
    lam, ecs, xray = (client(n, endpoint) for n in ("lambda", "ecs", "xray"))
    f = function(lam, """
import boto3, os
class TooSmall(Exception): pass
def handler(e, c):
    if e.get("n", 9) < 2: raise TooSmall("n is %s" % e["n"])
    if "run" in e: return boto3.client("stepfunctions").start_sync_execution(stateMachineArn=e["run"], input="{}")["output"]
    return {"n": e["n"] * 2}
""")
    assert out(sfn, {"Type": "Task", "Resource": f}, {"n": 4}) == {"n": 8}
    r = out(sfn, {"Type": "Task", "Resource": "arn:aws:states:::lambda:invoke", "Parameters": {"FunctionName": f, "Payload.$": "$"}}, {"n": 4})
    assert r["Payload"] == {"n": 8} and r["StatusCode"] == 200 and r["ExecutedVersion"] == "$LATEST"
    d = {"StartAt": "A", "States": {"A": {"Type": "Task", "Resource": f, "Retry": [{"ErrorEquals": ["TooSmall"], "MaxAttempts": 1}], "Catch": [{"ErrorEquals": ["TooSmall"], "ResultPath": "$.e", "Next": "B"}], "End": True}, "B": {"Type": "Pass", "Parameters": {"why.$": "States.StringToJson($.e.Cause)"}, "End": True}}}
    arn = machine(sfn, d, tracingConfiguration={"enabled": True})
    r = wait(sfn, sfn.start_execution(stateMachineArn=arn, input='{"n": 1}')["executionArn"])
    assert json.loads(r["output"])["why"]["errorMessage"] == "n is 1" and types(sfn, r["executionArn"]).count("LambdaFunctionFailed") == 2
    segments = [json.loads(s["Document"]) for t in xray.batch_get_traces(TraceIds=[r["traceHeader"].split(";")[0][5:]])["Traces"] for s in t["Segments"]]
    flow = next(s for s in segments if s["origin"] == "AWS::StepFunctions::StateMachine")
    assert flow["subsegments"][0]["name"] == "A" and any(s.get("parent_id") == flow["subsegments"][0]["id"] for s in segments)
    # From inside a function, with nothing set up in its client.
    inner = machine(sfn, {"Type": "Pass", "Result": 5}, type="EXPRESS")
    assert out(sfn, {"Type": "Task", "Resource": f}, {"run": inner}) == "5"

    ecs.create_cluster(clusterName="flow")
    ecs.register_task_definition(family="flow", requiresCompatibilities=["FARGATE"], networkMode="awsvpc", cpu="256", memory="512", containerDefinitions=[{"name": "job", "image": "public.ecr.aws/lambda/python:3.13", "entryPoint": ["sh", "-c"], "command": ["exit ${CODE:-0}"]}])
    task = lambda code: {"Type": "Task", "Resource": "arn:aws:states:::ecs:runTask.sync", "Parameters": {"Cluster": "flow", "TaskDefinition": "flow", "LaunchType": "FARGATE", "NetworkConfiguration": {"AwsvpcConfiguration": {"Subnets": ["a"]}}, "Overrides": {"ContainerOverrides": [{"Name": "job", "Environment": [{"Name": "CODE", "Value": code}]}]}}}
    r = out(sfn, task("0"))
    assert r["LastStatus"] == "STOPPED" and r["Containers"][0]["ExitCode"] == 0
    f = run(sfn, task("3"))
    assert f["error"] == "States.TaskFailed" and json.loads(f["cause"])["Containers"][0]["ExitCode"] == 3
