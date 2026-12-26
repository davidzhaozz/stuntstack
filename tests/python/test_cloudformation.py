"""Stacks that need no Docker: templates, updates, failures, change sets and exports."""
import json, re, time, uuid

import pytest
from botocore.exceptions import ClientError, WaiterError
from conftest import client


@pytest.fixture(scope="module")
def aws(endpoint):
    made = {}
    return lambda n: made.setdefault(n, client(n, endpoint))


@pytest.fixture(scope="module")
def cfn(aws):
    return aws("cloudformation")


def fails(code, why, call, **kw):
    with pytest.raises(ClientError, match=why) as e:
        call(**kw)
    assert e.value.response["Error"]["Code"] == code


def name():
    return "t" + uuid.uuid4().hex[:8]


def text(resources, **more):
    return json.dumps({"Resources": resources, **more})


def wait(cfn, stack):
    """Waits until nothing happens any more, and returns the stack."""
    for _ in range(300):
        s = cfn.describe_stacks(StackName=stack)["Stacks"][0]
        if not s["StackStatus"].endswith("_IN_PROGRESS") or s["StackStatus"] == "REVIEW_IN_PROGRESS":
            return s
        time.sleep(0.05)
    raise AssertionError(s)


def create(cfn, body, n=None, **kw):
    n = n or name()
    i = cfn.create_stack(StackName=n, TemplateBody=body if isinstance(body, str) else text(body), **kw)["StackId"]
    s = wait(cfn, i)
    assert s["StackStatus"] == "CREATE_COMPLETE", reasons(cfn, i)
    return s


def update(cfn, stack, body, **kw):
    cfn.update_stack(StackName=stack, TemplateBody=body if isinstance(body, str) else text(body), **kw)
    return wait(cfn, stack)


def delete(cfn, stack):
    # A deleted stack can only be found by its ID.
    stack = cfn.describe_stacks(StackName=stack)["Stacks"][0]["StackId"]
    cfn.delete_stack(StackName=stack)
    s = wait(cfn, stack)
    assert s["StackStatus"] == "DELETE_COMPLETE", reasons(cfn, stack)


def reasons(cfn, stack):
    return [(e["LogicalResourceId"], e["ResourceStatus"], e.get("ResourceStatusReason")) for e in cfn.describe_stack_events(StackName=stack)["StackEvents"] if "ResourceStatusReason" in e]


def outputs(s):
    return {o["OutputKey"]: o["OutputValue"] for o in s.get("Outputs", [])}


YAML = """
AWSTemplateFormatVersion: 2010-09-09
Description: An app
Parameters:
  Stage: {Type: String, Default: dev, AllowedValues: [dev, prod]}
  Wait: {Type: Number, Default: 30}
Conditions:
  Prod: !Equals [!Ref Stage, prod]
Mappings:
  Keep: {dev: {Days: 1}, prod: {Days: 30}}
Resources:
  Jobs:
    Type: AWS::SQS::Queue
    Properties:
      VisibilityTimeout: !Ref Wait
      RedrivePolicy: {deadLetterTargetArn: !GetAtt Dead.Arn, maxReceiveCount: 3}
      Tags: [{Key: stage, Value: !Ref Stage}]
  Dead: {Type: AWS::SQS::Queue}
  News:
    Type: AWS::SNS::Topic
    Properties: {DisplayName: !Sub '${AWS::StackName}-${Stage}'}
  Link:
    Type: AWS::SNS::Subscription
    Properties: {TopicArn: !Ref News, Protocol: sqs, Endpoint: !GetAtt Jobs.Arn, FilterPolicy: {kind: [a]}}
  Table:
    Type: AWS::DynamoDB::Table
    Properties:
      AttributeDefinitions: [{AttributeName: id, AttributeType: S}]
      KeySchema: [{AttributeName: id, KeyType: HASH}]
      BillingMode: PAY_PER_REQUEST
      TimeToLiveSpecification: {AttributeName: until, Enabled: true}
      StreamSpecification: {StreamViewType: NEW_IMAGE}
  Logs:
    Type: AWS::Logs::LogGroup
    Properties: {RetentionInDays: !FindInMap [Keep, !Ref Stage, Days]}
  Extra: {Type: AWS::SQS::Queue, Condition: Prod}
Outputs:
  Queue: {Value: !Ref Jobs}
  Arn: {Value: !GetAtt Table.Arn, Description: The table}
  Stream: {Value: !GetAtt Table.StreamArn}
  Extra: {Value: !Ref Extra, Condition: Prod}
"""


def test_a_stack_from_start_to_end(cfn, aws):
    n = name()
    i = cfn.create_stack(StackName=n, TemplateBody=YAML, Parameters=[{"ParameterKey": "Wait", "ParameterValue": "77"}], Tags=[{"Key": "team", "Value": "blue"}])["StackId"]
    assert re.fullmatch(rf"arn:aws:cloudformation:us-east-1:000000000000:stack/{n}/[0-9a-f-]{{36}}", i)
    cfn.get_waiter("stack_create_complete").wait(StackName=n, WaiterConfig={"Delay": 1})
    s = cfn.describe_stacks(StackName=n)["Stacks"][0]
    out = outputs(s)
    assert s["Description"] == "An app" and set(out) == {"Queue", "Arn", "Stream"} and "/stream/" in out["Stream"]
    a = aws("sqs").get_queue_attributes(QueueUrl=out["Queue"], AttributeNames=["All"])["Attributes"]
    assert a["VisibilityTimeout"] == "77" and json.loads(a["RedrivePolicy"])["maxReceiveCount"] == 3
    assert aws("sqs").list_queue_tags(QueueUrl=out["Queue"])["Tags"] == {"stage": "dev", "team": "blue"}
    assert re.search(rf"/{n}-Jobs-[A-Z0-9]{{12}}$", out["Queue"])

    # What was made works together.
    all = {r["LogicalResourceId"]: r for r in cfn.describe_stack_resources(StackName=n)["StackResources"]}
    assert set(all) == {"Jobs", "Dead", "News", "Link", "Table", "Logs"} and all["Jobs"]["ResourceStatus"] == "CREATE_COMPLETE"
    news = all["News"]["PhysicalResourceId"]
    assert aws("sns").get_topic_attributes(TopicArn=news)["Attributes"]["DisplayName"] == f"{n}-dev"
    aws("sns").publish(TopicArn=news, Message="no", MessageAttributes={"kind": {"DataType": "String", "StringValue": "b"}})
    aws("sns").publish(TopicArn=news, Message="yes", MessageAttributes={"kind": {"DataType": "String", "StringValue": "a"}})
    got = aws("sqs").receive_message(QueueUrl=out["Queue"], WaitTimeSeconds=5)["Messages"]
    assert [json.loads(m["Body"])["Message"] for m in got] == ["yes"]
    table = all["Table"]["PhysicalResourceId"]
    assert aws("dynamodb").describe_time_to_live(TableName=table)["TimeToLiveDescription"]["AttributeName"] == "until"
    assert aws("logs").describe_log_groups(logGroupNamePrefix=all["Logs"]["PhysicalResourceId"])["logGroups"][0]["retentionInDays"] == 1

    events = cfn.describe_stack_events(StackName=n)["StackEvents"]
    assert events[0]["ResourceStatus"] == "CREATE_COMPLETE" and events[0]["ResourceType"] == "AWS::CloudFormation::Stack" and events[-1]["ResourceStatusReason"] == "User Initiated"
    order = [e["LogicalResourceId"] for e in reversed(events) if e["ResourceStatus"] == "CREATE_COMPLETE"]
    assert order.index("Dead") < order.index("Jobs") < order.index("Link")
    assert cfn.get_template(StackName=n)["TemplateBody"].strip() == YAML.strip()

    # An update changes what is different and leaves the rest.
    s = update(cfn, n, YAML, Parameters=[{"ParameterKey": "Stage", "ParameterValue": "prod"}, {"ParameterKey": "Wait", "UsePreviousValue": True}])
    assert s["StackStatus"] == "UPDATE_COMPLETE", reasons(cfn, n)
    now = outputs(s)
    assert now["Queue"] == out["Queue"] and "Extra" in now
    assert aws("sqs").list_queue_tags(QueueUrl=out["Queue"])["Tags"] == {"stage": "prod", "team": "blue"}
    assert aws("logs").describe_log_groups(logGroupNamePrefix=all["Logs"]["PhysicalResourceId"])["logGroups"][0]["retentionInDays"] == 30
    changed = {e["LogicalResourceId"] for e in cfn.describe_stack_events(StackName=n)["StackEvents"] if e["ResourceStatus"] == "UPDATE_COMPLETE"}
    assert changed == {n, "Jobs", "News", "Logs"}
    fails("ValidationError", "No updates are to be performed", cfn.update_stack, StackName=n, UsePreviousTemplate=True, Parameters=[{"ParameterKey": "Stage", "UsePreviousValue": True}, {"ParameterKey": "Wait", "UsePreviousValue": True}])

    cfn.delete_stack(StackName=n)
    cfn.get_waiter("stack_delete_complete").wait(StackName=n, WaiterConfig={"Delay": 1})
    fails("ValidationError", f"Stack with id {n} does not exist", cfn.describe_stacks, StackName=n)
    assert cfn.describe_stacks(StackName=i)["Stacks"][0]["StackStatus"] == "DELETE_COMPLETE"
    assert i in [x["StackId"] for x in cfn.list_stacks(StackStatusFilter=["DELETE_COMPLETE"])["StackSummaries"]]
    fails("ResourceNotFoundException", "not found", aws("dynamodb").describe_table, TableName=table)
    # Deleting it again is fine.
    cfn.delete_stack(StackName=n)


def test_a_failed_create_is_rolled_back(cfn, aws):
    aws("s3").create_bucket(Bucket=(taken := name()))
    n = name()
    body = {"First": {"Type": "AWS::SQS::Queue", "Properties": {"QueueName": n}}, "Second": {"Type": "AWS::S3::Bucket", "DependsOn": "First", "Properties": {"BucketName": taken}}, "Third": {"Type": "AWS::SQS::Queue", "DependsOn": "Second"}}
    i = cfn.create_stack(StackName=n, TemplateBody=text(body))["StackId"]
    with pytest.raises(WaiterError):
        cfn.get_waiter("stack_create_complete").wait(StackName=n, WaiterConfig={"Delay": 1})
    s = wait(cfn, n)
    assert s["StackStatus"] == "ROLLBACK_COMPLETE"
    all = reasons(cfn, n)
    assert ("Second", "CREATE_FAILED", f"{taken} already exists") in all
    assert (n, "ROLLBACK_IN_PROGRESS", "The following resource(s) failed to create: [Second]. Rollback requested by user.") in all
    assert not any(e["LogicalResourceId"] == "Third" for e in cfn.describe_stack_events(StackName=n)["StackEvents"])
    fails("AWS.SimpleQueueService.NonExistentQueue", "does not exist", aws("sqs").get_queue_url, QueueName=n)
    # The bucket was there before, so it stays.
    aws("s3").head_bucket(Bucket=taken)
    fails("ValidationError", "ROLLBACK_COMPLETE state and can not be updated", cfn.update_stack, StackName=n, TemplateBody=text({"Q": {"Type": "AWS::SQS::Queue"}}))
    failed = cfn.describe_events(StackName=n, Filters={"FailedEvents": True})["OperationEvents"]
    assert [e["LogicalResourceId"] for e in failed] == ["Second"]
    delete(cfn, i)

    # On request, what worked is kept, or everything is deleted.
    kept = cfn.create_stack(StackName=n, TemplateBody=text(body), OnFailure="DO_NOTHING")["StackId"]
    assert wait(cfn, kept)["StackStatus"] == "CREATE_FAILED"
    aws("sqs").get_queue_url(QueueName=n)
    delete(cfn, kept)
    gone = cfn.create_stack(StackName=n, TemplateBody=text(body), OnFailure="DELETE")["StackId"]
    assert wait(cfn, gone)["StackStatus"] == "DELETE_COMPLETE"


def test_a_failed_update_goes_back(cfn, aws):
    aws("s3").create_bucket(Bucket=(taken := name()))
    n = name()
    s = create(cfn, {"Q": {"Type": "AWS::SQS::Queue", "Properties": {"VisibilityTimeout": 11}}, "P": {"Type": "AWS::SSM::Parameter", "Properties": {"Name": f"/{n}/a", "Type": "String", "Value": "one"}}}, n)
    before = {r["LogicalResourceId"]: r["PhysicalResourceId"] for r in cfn.describe_stack_resources(StackName=n)["StackResources"]}
    s = update(cfn, n, {
        "Q": {"Type": "AWS::SQS::Queue", "Properties": {"VisibilityTimeout": 22}},
        "P": {"Type": "AWS::SSM::Parameter", "Properties": {"Name": f"/{n}/b", "Type": "String", "Value": "two"}},
        "New": {"Type": "AWS::SQS::Queue", "Properties": {"QueueName": f"{n}-new"}},
        "Bad": {"Type": "AWS::S3::Bucket", "DependsOn": ["Q", "P", "New"], "Properties": {"BucketName": taken}},
    })
    assert s["StackStatus"] == "UPDATE_ROLLBACK_COMPLETE", reasons(cfn, n)
    after = {r["LogicalResourceId"]: r["PhysicalResourceId"] for r in cfn.describe_stack_resources(StackName=n)["StackResources"]}
    assert after == before
    assert aws("sqs").get_queue_attributes(QueueUrl=before["Q"], AttributeNames=["VisibilityTimeout"])["Attributes"]["VisibilityTimeout"] == "11"
    assert [p["Name"] for p in aws("ssm").get_parameters_by_path(Path=f"/{n}")["Parameters"]] == [f"/{n}/a"]
    fails("AWS.SimpleQueueService.NonExistentQueue", "does not exist", aws("sqs").get_queue_url, QueueName=f"{n}-new")
    # It can be updated again.
    assert update(cfn, n, {"Q": {"Type": "AWS::SQS::Queue"}})["StackStatus"] == "UPDATE_COMPLETE"
    assert aws("sqs").get_queue_attributes(QueueUrl=before["Q"], AttributeNames=["VisibilityTimeout"])["Attributes"]["VisibilityTimeout"] == "30"
    assert not aws("ssm").get_parameters_by_path(Path=f"/{n}")["Parameters"]
    delete(cfn, n)


def test_a_change_that_needs_a_new_resource(cfn, aws):
    def body(key):
        return {"T": {"Type": "AWS::DynamoDB::Table", "Properties": {"AttributeDefinitions": [{"AttributeName": key, "AttributeType": "S"}], "KeySchema": [{"AttributeName": key, "KeyType": "HASH"}], "BillingMode": "PAY_PER_REQUEST"}},
                "P": {"Type": "AWS::SSM::Parameter", "Properties": {"Type": "String", "Value": {"Ref": "T"}}}}
    n = name()
    create(cfn, body("a"), n)
    at = lambda: {r["LogicalResourceId"]: r["PhysicalResourceId"] for r in cfn.describe_stack_resources(StackName=n)["StackResources"]}
    old = at()
    assert update(cfn, n, body("b"))["StackStatus"] == "UPDATE_COMPLETE", reasons(cfn, n)
    new = at()
    assert new["T"] != old["T"] and new["P"] == old["P"]
    assert aws("ssm").get_parameter(Name=new["P"])["Parameter"]["Value"] == new["T"]
    assert aws("dynamodb").describe_table(TableName=new["T"])["Table"]["KeySchema"][0]["AttributeName"] == "b"
    fails("ResourceNotFoundException", "not found", aws("dynamodb").describe_table, TableName=old["T"])
    delete(cfn, n)


def test_change_sets(cfn, aws):
    n = name()
    one = {"Q": {"Type": "AWS::SQS::Queue"}, "T": {"Type": "AWS::SNS::Topic"}}
    c = cfn.create_change_set(StackName=n, ChangeSetName="first", ChangeSetType="CREATE", TemplateBody=text(one))
    assert cfn.describe_stacks(StackName=n)["Stacks"][0]["StackStatus"] == "REVIEW_IN_PROGRESS"
    cfn.get_waiter("change_set_create_complete").wait(StackName=n, ChangeSetName="first")
    d = cfn.describe_change_set(ChangeSetName=c["Id"])
    assert d["ExecutionStatus"] == "AVAILABLE" and {(x["ResourceChange"]["Action"], x["ResourceChange"]["LogicalResourceId"]) for x in d["Changes"]} == {("Add", "Q"), ("Add", "T")}
    cfn.execute_change_set(StackName=n, ChangeSetName="first")
    assert wait(cfn, n)["StackStatus"] == "CREATE_COMPLETE", reasons(cfn, n)

    cfn.create_change_set(StackName=n, ChangeSetName="second", TemplateBody=text({"Q": {"Type": "AWS::SQS::Queue", "Properties": {"DelaySeconds": 5}}, "S": {"Type": "AWS::SQS::Queue"}}))
    d = {x["ResourceChange"]["LogicalResourceId"]: x["ResourceChange"] for x in cfn.describe_change_set(StackName=n, ChangeSetName="second")["Changes"]}
    assert (d["Q"]["Action"], d["Q"]["Replacement"], d["S"]["Action"], d["T"]["Action"]) == ("Modify", "False", "Add", "Remove")
    assert d["Q"]["Details"][0]["Target"]["Name"] == "DelaySeconds"
    cfn.create_change_set(StackName=n, ChangeSetName="other", TemplateBody=text({"Q": {"Type": "AWS::SQS::Queue", "Properties": {"QueueName": "other"}}}))
    assert cfn.describe_change_set(StackName=n, ChangeSetName="other")["Changes"][0]["ResourceChange"]["Replacement"] == "True"
    assert {x["ChangeSetName"] for x in cfn.list_change_sets(StackName=n)["Summaries"]} == {"first", "second", "other"}
    fails("AlreadyExistsException", "second", cfn.create_change_set, StackName=n, ChangeSetName="second", TemplateBody=text(one))
    cfn.execute_change_set(StackName=n, ChangeSetName="second")
    assert wait(cfn, n)["StackStatus"] == "UPDATE_COMPLETE", reasons(cfn, n)
    fails("ChangeSetNotFound", "does not exist", cfn.describe_change_set, StackName=n, ChangeSetName="other")

    cfn.create_change_set(StackName=n, ChangeSetName="same", UsePreviousTemplate=True)
    d = cfn.describe_change_set(StackName=n, ChangeSetName="same")
    assert d["Status"] == "FAILED" and "didn't contain changes" in d["StatusReason"]
    fails("InvalidChangeSetStatus", "cannot be executed", cfn.execute_change_set, StackName=n, ChangeSetName="same")
    cfn.delete_change_set(StackName=n, ChangeSetName="same")
    fails("ValidationError", "already exists", cfn.create_change_set, StackName=n, ChangeSetName="x", ChangeSetType="CREATE", TemplateBody=text(one))
    fails("ValidationError", "does not exist", cfn.create_change_set, StackName=name(), ChangeSetName="x", TemplateBody=text(one))
    delete(cfn, n)


def test_exports(cfn):
    e = name()
    a = create(cfn, text({"Q": {"Type": "AWS::SQS::Queue"}}, Outputs={"X": {"Value": {"Fn::GetAtt": ["Q", "Arn"]}, "Export": {"Name": e}}}))
    b = create(cfn, {"P": {"Type": "AWS::SSM::Parameter", "Properties": {"Type": "String", "Value": {"Fn::ImportValue": e}}}})
    assert [x["Value"] for x in cfn.list_exports()["Exports"] if x["Name"] == e] == [outputs(a)["X"]]
    assert cfn.list_imports(ExportName=e)["Imports"] == [b["StackName"]]
    fails("ValidationError", f"cannot be deleted as it is in use by {b['StackName']}", cfn.delete_stack, StackName=a["StackName"])
    s = update(cfn, a["StackName"], {"Q": {"Type": "AWS::SQS::Queue"}})
    assert s["StackStatus"] == "UPDATE_ROLLBACK_COMPLETE" and f"Export {e} cannot be updated as it is in use" in str(reasons(cfn, a["StackId"]))
    i = cfn.create_stack(StackName=name(), TemplateBody=text({"Q": {"Type": "AWS::SQS::Queue"}}, Outputs={"X": {"Value": "1", "Export": {"Name": e}}}))["StackId"]
    assert wait(cfn, i)["StackStatus"] == "ROLLBACK_COMPLETE" and f"Export with name {e} is already exported by stack {a['StackName']}" in str(reasons(cfn, i))
    delete(cfn, b["StackId"])
    fails("ValidationError", "not imported", cfn.list_imports, ExportName=e)
    delete(cfn, a["StackId"])
    i = cfn.create_stack(StackName=name(), TemplateBody=text({"P": {"Type": "AWS::SSM::Parameter", "Properties": {"Type": "String", "Value": "x"}}, "Q": {"Type": "AWS::SQS::Queue"}}))["StackId"]
    wait(cfn, i)
    delete(cfn, i)


def test_deleting_can_fail_and_keep_things(cfn, aws):
    n = name()
    s = create(cfn, {"B": {"Type": "AWS::S3::Bucket", "Properties": {"BucketName": n}}, "Kept": {"Type": "AWS::SQS::Queue", "DeletionPolicy": "Retain", "Properties": {"QueueName": n}}, "Policy": {"Type": "AWS::S3::BucketPolicy", "Properties": {"Bucket": {"Ref": "B"}, "PolicyDocument": {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": "*", "Action": "s3:GetObject", "Resource": {"Fn::Sub": "${B.Arn}/*"}}]}}}}, n)
    aws("s3").put_object(Bucket=n, Key="a", Body=b"1")
    cfn.update_termination_protection(StackName=n, EnableTerminationProtection=True)
    fails("ValidationError", "TerminationProtection is enabled", cfn.delete_stack, StackName=n)
    cfn.update_termination_protection(StackName=n, EnableTerminationProtection=False)
    fails("ValidationError", "DELETE_FAILED state can retain", cfn.delete_stack, StackName=n, RetainResources=["B"])
    cfn.delete_stack(StackName=n)
    assert wait(cfn, n)["StackStatus"] == "DELETE_FAILED"
    assert "not empty" in str(reasons(cfn, n))
    aws("sqs").get_queue_url(QueueName=n)
    cfn.delete_stack(StackName=n, RetainResources=["B"])
    assert wait(cfn, s["StackId"])["StackStatus"] == "DELETE_COMPLETE"
    assert aws("s3").get_object(Bucket=n, Key="a")["Body"].read() == b"1"
    # Protection works with a new stack too.
    s = create(cfn, {"Q": {"Type": "AWS::SQS::Queue"}}, EnableTerminationProtection=True)
    assert s["EnableTerminationProtection"] is True


def test_parameters_and_secrets(cfn, aws):
    n = name()
    aws("ssm").put_parameter(Name=f"/{n}/size", Type="String", Value="42")
    secret = aws("secretsmanager").create_secret(Name=n, SecretString='{"pw": "hush"}')["ARN"]
    body = text({
        "Q": {"Type": "AWS::SQS::Queue", "Properties": {"VisibilityTimeout": {"Ref": "Size"}}},
        "A": {"Type": "AWS::SSM::Parameter", "Properties": {"Type": "String", "Value": f"x-{{{{resolve:secretsmanager:{n}:SecretString:pw}}}}-{{{{resolve:ssm:/{n}/size}}}}"}},
        "B": {"Type": "AWS::SSM::Parameter", "Properties": {"Type": "String", "Value": {"Fn::Join": ["", ["{{resolve:secretsmanager:", {"Ref": "Secret"}, ":SecretString:pw}}"]]}}},
        "Made": {"Type": "AWS::SecretsManager::Secret", "Properties": {"GenerateSecretString": {"SecretStringTemplate": '{"user": "me"}', "GenerateStringKey": "pw", "PasswordLength": 20, "ExcludePunctuation": True}}},
    }, Parameters={"Size": {"Type": "AWS::SSM::Parameter::Value<String>"}, "Secret": {"Type": "String", "NoEcho": True}, "Zones": {"Type": "CommaDelimitedList", "Default": "a, b"}},
        Outputs={"Z": {"Value": {"Fn::Select": [1, {"Ref": "Zones"}]}}, "Made": {"Value": {"Ref": "Made"}}})
    s = create(cfn, body, n, Parameters=[{"ParameterKey": "Size", "ParameterValue": f"/{n}/size"}, {"ParameterKey": "Secret", "ParameterValue": secret}])
    ps = {p["ParameterKey"]: p for p in s["Parameters"]}
    assert ps["Size"]["ResolvedValue"] == "42" and ps["Secret"]["ParameterValue"] == "****" and outputs(s)["Z"] == "b"
    r = {r["LogicalResourceId"]: r["PhysicalResourceId"] for r in cfn.describe_stack_resources(StackName=n)["StackResources"]}
    assert aws("ssm").get_parameter(Name=r["A"])["Parameter"]["Value"] == "x-hush-42" and aws("ssm").get_parameter(Name=r["B"])["Parameter"]["Value"] == "hush"
    made = json.loads(aws("secretsmanager").get_secret_value(SecretId=outputs(s)["Made"])["SecretString"])
    assert made["user"] == "me" and len(made["pw"]) == 20
    # Secret values are not kept with the stack.
    assert "hush" not in str(cfn.describe_stack_events(StackName=n)) + cfn.get_template(StackName=n, TemplateStage="Processed")["TemplateBody"].__str__()
    delete(cfn, n)

    fails("ValidationError", r"Parameters: \[Size, Secret\] must have values", cfn.create_stack, StackName=n, TemplateBody=body)
    fails("ValidationError", r"Parameters: \[Nope\] do not exist in the template", cfn.create_stack, StackName=n, TemplateBody=YAML, Parameters=[{"ParameterKey": "Nope", "ParameterValue": "1"}])
    fails("ValidationError", "Parameter 'Stage' must be one of AllowedValues", cfn.create_stack, StackName=n, TemplateBody=YAML, Parameters=[{"ParameterKey": "Stage", "ParameterValue": "x"}])
    fails("ValidationError", "from parameter store", cfn.create_stack, StackName=n, TemplateBody=body, Parameters=[{"ParameterKey": "Size", "ParameterValue": "/none"}, {"ParameterKey": "Secret", "ParameterValue": "x"}])


def test_templates_that_are_refused(cfn):
    q = {"Type": "AWS::SQS::Queue"}
    for body, code, why in [
        ("{", "ValidationError", "JSON not well-formed"),
        ("a: [", "ValidationError", "YAML not well-formed"),
        ("{}", "ValidationError", "At least one Resources member must be defined"),
        (text({"Q": q}, Strange=1), "ValidationError", r"Invalid template property or properties \[Strange\]"),
        (text({"a-b": q}), "ValidationError", "non alphanumeric"),
        (text({"Q": {}}), "ValidationError", "must contain a Type member"),
        (text({"Q": {**q, "Properties": {"DelaySeconds": {"Ref": "Nope"}}}}), "ValidationError", r"Unresolved resource dependencies \[Nope\]"),
        (text({"A": {**q, "DependsOn": "B"}, "B": {**q, "DependsOn": "A"}}), "ValidationError", r"Circular dependency between resources: \[A, B\]"),
        (text({"C": {"Type": "AWS::EKS::Cluster"}}), "NotImplemented", "AWS::EKS::Cluster is not implemented"),
        (text({"Q": {**q, "Properties": {"Strange": 1}}}), "NotImplemented", r"The property Strange of AWS::SQS::Queue \(Q\)"),
        (text({"Q": q}, Transform="AWS::Include"), "NotImplemented", "AWS::Include"),
        (text({"Q": q}, Outputs={"X": {"Value": {"Ref": "Nope"}}}), "ValidationError", r"\[Nope\] in the Outputs block"),
    ]:
        fails(code, why, cfn.create_stack, StackName=(n := name()), TemplateBody=body)
        fails("ValidationError", "does not exist", cfn.describe_stacks, StackName=n)
    role = {"Type": "AWS::IAM::Role", "Properties": {"AssumeRolePolicyDocument": {"Version": "2012-10-17", "Statement": []}}}
    fails("InsufficientCapabilitiesException", r"Requires capabilities : \[CAPABILITY_IAM\]", cfn.create_stack, StackName=name(), TemplateBody=text({"R": role}))
    role["Properties"]["RoleName"] = "r"
    fails("InsufficientCapabilitiesException", r"\[CAPABILITY_NAMED_IAM\]", cfn.create_stack, StackName=name(), TemplateBody=text({"R": role}), Capabilities=["CAPABILITY_IAM"])
    fails("ValidationError", "Template URL or Template Body", cfn.create_stack, StackName=name())
    fails("ValidationError", "from its own S3", cfn.create_stack, StackName=name(), TemplateURL="https://example.com/t.json")
    fails("ValidationError", "at 'stackName' failed to satisfy", cfn.create_stack, StackName="1 a", TemplateBody=text({"Q": q}))
    fails("NotImplemented", "StackPolicyBody", cfn.create_stack, StackName=name(), TemplateBody=text({"Q": q}), StackPolicyBody="{}")
    fails("NotImplemented", "ListStackSets", cfn.list_stack_sets)
    fails("ValidationError", "does not exist", cfn.update_stack, StackName=name(), TemplateBody=text({"Q": q}))
    fails("ValidationError", "cannot be called from current stack status", cfn.cancel_update_stack, StackName=(s := create(cfn, {"Q": q}))["StackName"])
    fails("AlreadyExistsException", "already exists", cfn.create_stack, StackName=s["StackName"], TemplateBody=text({"Q": q}))
    fails("ValidationError", "Resource Z does not exist", cfn.describe_stack_resource, StackName=s["StackName"], LogicalResourceId="Z")
    fails("ValidationError", "can not continue update rollback", cfn.continue_update_rollback, StackName=s["StackName"])
    fails("ValidationError", "can not be rolled back", cfn.rollback_stack, StackName=s["StackName"])


def test_checking_a_template(cfn):
    v = cfn.validate_template(TemplateBody=YAML)
    assert {p["ParameterKey"]: p["DefaultValue"] for p in v["Parameters"]} == {"Stage": "dev", "Wait": "30"} and v["Description"] == "An app"
    s = cfn.get_template_summary(TemplateBody=YAML)
    assert "AWS::DynamoDB::Table" in s["ResourceTypes"] and s["Parameters"][0]["ParameterConstraints"]["AllowedValues"] == ["dev", "prod"]
    fails("ValidationError", "well-formed", cfn.validate_template, TemplateBody="{")
    fails("ValidationError", "well-formed", cfn.get_template_summary, TemplateBody="{")


def test_stacks_in_stacks_from_s3(cfn, aws, bucket):
    child = {"Parameters": {"Delay": {"Type": "Number"}}, "Resources": {"Q": {"Type": "AWS::SQS::Queue", "Properties": {"DelaySeconds": {"Ref": "Delay"}}}}, "Outputs": {"Url": {"Value": {"Ref": "Q"}}}}
    aws("s3").put_object(Bucket=bucket, Key="c/child.json", Body=json.dumps(child))
    parent = lambda d: json.dumps({"Resources": {"Child": {"Type": "AWS::CloudFormation::Stack", "Properties": {"TemplateURL": f"https://s3.us-east-1.amazonaws.com/{bucket}/c/child.json", "Parameters": {"Delay": d}}}}, "Outputs": {"Url": {"Value": {"Fn::GetAtt": ["Child", "Outputs.Url"]}}}})
    aws("s3").put_object(Bucket=bucket, Key="parent.json", Body=parent(3))
    n = name()
    i = cfn.create_stack(StackName=n, TemplateURL=f"https://{bucket}.s3.amazonaws.com/parent.json")["StackId"]
    s = wait(cfn, i)
    assert s["StackStatus"] == "CREATE_COMPLETE", reasons(cfn, i)
    url = outputs(s)["Url"]
    delay = lambda: aws("sqs").get_queue_attributes(QueueUrl=url, AttributeNames=["DelaySeconds"])["Attributes"]["DelaySeconds"]
    assert delay() == "3"
    child = cfn.describe_stack_resource(StackName=n, LogicalResourceId="Child")["StackResourceDetail"]["PhysicalResourceId"]
    assert cfn.describe_stacks(StackName=child)["Stacks"][0]["ParentId"] == i
    assert update(cfn, n, parent(4))["StackStatus"] == "UPDATE_COMPLETE", reasons(cfn, n)
    assert delay() == "4"
    # A problem in the child is a problem of the parent.
    s = update(cfn, n, parent(100000))
    assert s["StackStatus"] == "UPDATE_ROLLBACK_COMPLETE" and "Embedded stack" in str(reasons(cfn, n))
    assert delay() == "4"
    delete(cfn, i)
    assert cfn.describe_stacks(StackName=child)["Stacks"][0]["StackStatus"] == "DELETE_COMPLETE"


ALLOW = {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": "sts:AssumeRole", "Principal": {"Service": "events.amazonaws.com"}}]}
SEND = {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": "sqs:SendMessage", "Resource": "*"}]}
MANY = {
    "Key": {"Type": "AWS::KMS::Key", "Properties": {"Description": "k", "EnableKeyRotation": True}},
    "KeyName": {"Type": "AWS::KMS::Alias", "Properties": {"AliasName": {"Fn::Sub": "alias/${AWS::StackName}"}, "TargetKeyId": {"Ref": "Key"}}},
    "Bucket": {"Type": "AWS::S3::Bucket", "DependsOn": "Allow", "Properties": {
        "VersioningConfiguration": {"Status": "Enabled"}, "PublicAccessBlockConfiguration": {"BlockPublicAcls": True, "IgnorePublicAcls": True, "BlockPublicPolicy": True, "RestrictPublicBuckets": True},
        "BucketEncryption": {"ServerSideEncryptionConfiguration": [{"ServerSideEncryptionByDefault": {"SSEAlgorithm": "aws:kms", "KMSMasterKeyID": {"Fn::GetAtt": ["Key", "Arn"]}}}]},
        "CorsConfiguration": {"CorsRules": [{"AllowedMethods": ["GET"], "AllowedOrigins": ["*"], "MaxAge": 9}]},
        "LifecycleConfiguration": {"Rules": [{"Id": "old", "Status": "Enabled", "Prefix": "tmp/", "ExpirationInDays": 3, "NoncurrentVersionExpiration": {"NoncurrentDays": 1}}]},
        "NotificationConfiguration": {"QueueConfigurations": [{"Event": "s3:ObjectCreated:*", "Queue": {"Fn::GetAtt": ["Queue", "Arn"]}, "Filter": {"S3Key": {"Rules": [{"Name": "prefix", "Value": "in/"}]}}}]}}},
    "Queue": {"Type": "AWS::SQS::Queue", "Properties": {"FifoQueue": False}},
    "Fifo": {"Type": "AWS::SQS::Queue", "Properties": {"FifoQueue": True, "ContentBasedDeduplication": True}},
    "Allow": {"Type": "AWS::SQS::QueuePolicy", "Properties": {"Queues": [{"Ref": "Queue"}], "PolicyDocument": {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"Service": "s3.amazonaws.com"}, "Action": "sqs:SendMessage", "Resource": {"Fn::GetAtt": ["Queue", "Arn"]}}]}}},
    "Role": {"Type": "AWS::IAM::Role", "Properties": {"AssumeRolePolicyDocument": ALLOW, "ManagedPolicyArns": [{"Ref": "Managed"}], "Policies": [{"PolicyName": "own", "PolicyDocument": SEND}]}},
    "Managed": {"Type": "AWS::IAM::ManagedPolicy", "Properties": {"PolicyDocument": {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": "s3:*", "Resource": "*"}]}}},
    "Policy": {"Type": "AWS::IAM::Policy", "Properties": {"PolicyName": "more", "PolicyDocument": SEND, "Roles": [{"Ref": "Role"}]}},
    "Group": {"Type": "AWS::IAM::Group"}, "User": {"Type": "AWS::IAM::User", "Properties": {"Groups": [{"Ref": "Group"}]}}, "Access": {"Type": "AWS::IAM::AccessKey", "Properties": {"UserName": {"Ref": "User"}}},
    "Profile": {"Type": "AWS::IAM::InstanceProfile", "Properties": {"Roles": [{"Ref": "Role"}]}},
    "Bus": {"Type": "AWS::Events::EventBus", "Properties": {"Name": {"Fn::Sub": "${AWS::StackName}-bus"}}},
    "Rule": {"Type": "AWS::Events::Rule", "Properties": {"EventBusName": {"Ref": "Bus"}, "EventPattern": {"source": ["me"]}, "Targets": [{"Id": "q", "Arn": {"Fn::GetAtt": ["Queue", "Arn"]}}, {"Id": "m", "Arn": {"Ref": "Machine"}, "RoleArn": {"Fn::GetAtt": ["Role", "Arn"]}}]}},
    "Archive": {"Type": "AWS::Events::Archive", "Properties": {"SourceArn": {"Fn::GetAtt": ["Bus", "Arn"]}, "RetentionDays": 3}},
    "Machine": {"Type": "AWS::StepFunctions::StateMachine", "Properties": {"RoleArn": {"Fn::GetAtt": ["Role", "Arn"]}, "DefinitionString": '{"StartAt": "A", "States": {"A": {"Type": "Pass", "Result": "${word}", "End": true}}}', "DefinitionSubstitutions": {"word": "hello"}}},
    "Activity": {"Type": "AWS::StepFunctions::Activity", "Properties": {"Name": {"Fn::Sub": "${AWS::StackName}-act"}}},
    "Repo": {"Type": "AWS::ECR::Repository", "Properties": {"LifecyclePolicy": {"LifecyclePolicyText": '{"rules": []}'}}},
    "Cluster": {"Type": "AWS::ECS::Cluster"},
    "Task": {"Type": "AWS::ECS::TaskDefinition", "Properties": {"Cpu": "256", "Memory": "512", "NetworkMode": "awsvpc", "RequiresCompatibilities": ["FARGATE"], "ExecutionRoleArn": {"Fn::GetAtt": ["Role", "Arn"]}, "ContainerDefinitions": [{"Name": "a", "Image": "alpine", "PortMappings": [{"ContainerPort": "80"}], "LogConfiguration": {"LogDriver": "awslogs", "Options": {"awslogs-group": {"Ref": "Logs"}, "awslogs-region": "us-east-1", "awslogs-stream-prefix": "a"}}}]}},
    "Logs": {"Type": "AWS::Logs::LogGroup"}, "Stream": {"Type": "AWS::Logs::LogStream", "Properties": {"LogGroupName": {"Ref": "Logs"}}},
    "Vpc": {"Type": "AWS::EC2::VPC", "Properties": {"CidrBlock": "10.0.0.0/16"}},
    "SubnetA": {"Type": "AWS::EC2::Subnet", "Properties": {"VpcId": {"Ref": "Vpc"}, "CidrBlock": {"Fn::Select": [0, {"Fn::Cidr": ["10.0.0.0/16", 2, 8]}]}, "AvailabilityZone": {"Fn::Select": [0, {"Fn::GetAZs": ""}]}}},
    "Balancer": {"Type": "AWS::ElasticLoadBalancingV2::LoadBalancer", "Properties": {"Subnets": [{"Ref": "SubnetA"}], "LoadBalancerAttributes": [{"Key": "idle_timeout.timeout_seconds", "Value": "50"}]}},
    "Targets": {"Type": "AWS::ElasticLoadBalancingV2::TargetGroup", "Properties": {"Port": 80, "Protocol": "HTTP", "VpcId": {"Ref": "Vpc"}, "TargetType": "ip"}},
    "Listener": {"Type": "AWS::ElasticLoadBalancingV2::Listener", "Properties": {"LoadBalancerArn": {"Ref": "Balancer"}, "Port": 80, "Protocol": "HTTP", "DefaultActions": [{"Type": "forward", "TargetGroupArn": {"Ref": "Targets"}}]}},
    "Path": {"Type": "AWS::ElasticLoadBalancingV2::ListenerRule", "Properties": {"ListenerArn": {"Ref": "Listener"}, "Priority": 5, "Conditions": [{"Field": "path-pattern", "Values": ["/a"]}], "Actions": [{"Type": "fixed-response", "FixedResponseConfig": {"StatusCode": "200", "ContentType": "text/plain", "MessageBody": "hi"}}]}},
    "Rest": {"Type": "AWS::ApiGateway::RestApi", "Properties": {"Name": "r"}},
    "Items": {"Type": "AWS::ApiGateway::Resource", "Properties": {"RestApiId": {"Ref": "Rest"}, "ParentId": {"Fn::GetAtt": ["Rest", "RootResourceId"]}, "PathPart": "items"}},
    "Get": {"Type": "AWS::ApiGateway::Method", "Properties": {"RestApiId": {"Ref": "Rest"}, "ResourceId": {"Ref": "Items"}, "HttpMethod": "GET", "AuthorizationType": "NONE", "MethodResponses": [{"StatusCode": 200}], "Integration": {"Type": "MOCK", "RequestTemplates": {"application/json": '{"statusCode": 200}'}, "IntegrationResponses": [{"StatusCode": 200, "ResponseTemplates": {"application/json": '{"ok": true}'}}]}}},
    "Release": {"Type": "AWS::ApiGateway::Deployment", "DependsOn": "Get", "Properties": {"RestApiId": {"Ref": "Rest"}}},
    "Stage": {"Type": "AWS::ApiGateway::Stage", "Properties": {"RestApiId": {"Ref": "Rest"}, "DeploymentId": {"Ref": "Release"}, "StageName": "v1", "Variables": {"a": "1"}}},
    "ApiKey": {"Type": "AWS::ApiGateway::ApiKey", "Properties": {"Enabled": True}},
    "Plan": {"Type": "AWS::ApiGateway::UsagePlan", "DependsOn": "Stage", "Properties": {"ApiStages": [{"ApiId": {"Ref": "Rest"}, "Stage": "v1"}], "Quota": {"Limit": 5, "Period": "DAY"}}},
    "PlanKey": {"Type": "AWS::ApiGateway::UsagePlanKey", "Properties": {"KeyId": {"Ref": "ApiKey"}, "KeyType": "API_KEY", "UsagePlanId": {"Ref": "Plan"}}},
    "Http": {"Type": "AWS::ApiGatewayV2::Api", "Properties": {"Name": "h", "ProtocolType": "HTTP", "CorsConfiguration": {"AllowOrigins": ["*"]}}},
    "Alarm": {"Type": "AWS::CloudWatch::Alarm", "Properties": {"ComparisonOperator": "GreaterThanThreshold", "EvaluationPeriods": 1}},
}


def test_many_kinds_of_resources(cfn, aws):
    n = name()
    tags = [{"Key": "team", "Value": "blue"}]
    s = create(cfn, text(MANY, Outputs={"Rest": {"Value": {"Fn::Sub": "${Rest}"}}, "Dns": {"Value": {"Fn::GetAtt": ["Balancer", "DNSName"]}}, "Repo": {"Value": {"Fn::GetAtt": ["Repo", "RepositoryUri"]}}}), n, Capabilities=["CAPABILITY_IAM"], Tags=tags)
    r = {x["LogicalResourceId"]: x["PhysicalResourceId"] for x in cfn.list_stack_resources(StackName=n)["StackResourceSummaries"]}
    assert set(r) == set(MANY)
    s3, b = aws("s3"), r["Bucket"]
    assert s3.get_bucket_versioning(Bucket=b)["Status"] == "Enabled" and s3.get_bucket_cors(Bucket=b)["CORSRules"][0]["MaxAgeSeconds"] == 9
    assert s3.get_bucket_lifecycle_configuration(Bucket=b)["Rules"][0]["Expiration"]["Days"] == 3 and s3.get_bucket_encryption(Bucket=b)["ServerSideEncryptionConfiguration"]["Rules"][0]["ApplyServerSideEncryptionByDefault"]["SSEAlgorithm"] == "aws:kms"
    assert s3.get_bucket_tagging(Bucket=b)["TagSet"] == tags
    s3.put_object(Bucket=b, Key="in/a", Body=b"1")
    got = aws("sqs").receive_message(QueueUrl=r["Queue"], WaitTimeSeconds=5)["Messages"][0]["Body"]
    assert "in/a" in got or "s3:TestEvent" in got
    v = s3.list_object_versions(Bucket=b)["Versions"][0]
    s3.delete_object(Bucket=b, Key="in/a", VersionId=v["VersionId"])
    iam = aws("iam")
    assert iam.list_attached_role_policies(RoleName=r["Role"])["AttachedPolicies"][0]["PolicyArn"] == r["Managed"] and set(iam.list_role_policies(RoleName=r["Role"])["PolicyNames"]) == {"own", "more"}
    assert iam.get_group(GroupName=r["Group"])["Users"][0]["UserName"] == r["User"]
    e = aws("stepfunctions").start_execution(stateMachineArn=r["Machine"])["executionArn"]
    for _ in range(50):
        d = aws("stepfunctions").describe_execution(executionArn=e)
        if d["status"] != "RUNNING": break
        time.sleep(0.05)
    assert d["output"] == '"hello"'
    assert aws("kms").get_key_rotation_status(KeyId=r["Key"])["KeyRotationEnabled"] is True
    task = aws("ecs").describe_task_definition(taskDefinition=r["Task"], include=["TAGS"])
    assert task["taskDefinition"]["containerDefinitions"][0]["portMappings"][0]["containerPort"] == 80 and task["tags"] == [{"key": "team", "value": "blue"}]
    assert task["taskDefinition"]["containerDefinitions"][0]["logConfiguration"]["options"]["awslogs-group"] == r["Logs"]
    assert len(aws("events").list_targets_by_rule(Rule=r["Rule"].split("|")[1], EventBusName=r["Bus"])["Targets"]) == 2
    assert aws("apigateway").get_stage(restApiId=r["Rest"], stageName="v1")["variables"] == {"a": "1"}
    import urllib.request
    base = aws("apigateway").meta.endpoint_url
    assert urllib.request.urlopen(f"{base}/_api/{r['Rest']}/v1/items").read() == b'{"ok": true}'
    out = outputs(s)
    assert out["Dns"].endswith(f"localhost:{base.rsplit(':')[-1]}") and "localhost:" in out["Repo"]

    # Everything takes new tags, and only those that have them change.
    s = update(cfn, n, text(MANY), Capabilities=["CAPABILITY_IAM"], Tags=[{"Key": "owner", "Value": "me"}])
    assert s["StackStatus"] == "UPDATE_COMPLETE" and not [x for x in reasons(cfn, n) if "FAILED" in x[1]], reasons(cfn, n)
    after = {x["LogicalResourceId"]: x["PhysicalResourceId"] for x in cfn.list_stack_resources(StackName=n)["StackResourceSummaries"]}
    assert {k for k in r if after[k] != r[k]} <= {"Task", "Plan", "PlanKey"}
    want = [{"Key": "owner", "Value": "me"}]
    assert iam.list_role_tags(RoleName=r["Role"])["Tags"] == want and aws("sqs").list_queue_tags(QueueUrl=r["Queue"])["Tags"] == {"owner": "me"}
    assert aws("ecr").list_tags_for_resource(resourceArn=f"arn:aws:ecr:us-east-1:000000000000:repository/{r['Repo']}")["tags"] == want
    assert aws("elbv2").describe_tags(ResourceArns=[r["Balancer"]])["TagDescriptions"][0]["Tags"] == want
    assert aws("apigatewayv2").get_api(ApiId=r["Http"])["Tags"] == {"owner": "me"}
    assert aws("apigateway").get_api_key(apiKey=r["ApiKey"])["tags"] == {"owner": "me"} and aws("apigateway").get_stage(restApiId=r["Rest"], stageName="v1")["tags"] == {"owner": "me"}
    assert aws("kms").list_resource_tags(KeyId=r["Key"])["Tags"] == [{"TagKey": "owner", "TagValue": "me"}]
    delete(cfn, s["StackId"])
    fails("NoSuchEntity", "cannot be found", iam.get_role, RoleName=r["Role"])
    assert not aws("elbv2").describe_load_balancers()["LoadBalancers"] and not aws("apigateway").get_rest_apis()["items"]


def test_a_stop_in_the_middle(launch, tmp_path):
    p, at = launch(tmp_path)
    c, sns = client("cloudformation", at), client("sns", at)
    topic = sns.create_topic(Name="t")["TopicArn"]
    q = {"Type": "AWS::SQS::Queue"}
    # Nobody answers on the topic, so the stack waits.
    i = c.create_stack(StackName="s", TemplateBody=text({"Q": q, "W": {"Type": "Custom::Wait", "DependsOn": "Q", "Properties": {"ServiceToken": topic}}}))["StackId"]
    for _ in range(100):
        if any(e["LogicalResourceId"] == "W" for e in c.describe_stack_events(StackName=i)["StackEvents"]): break
        time.sleep(0.05)
    p.terminate(); p.wait(15)
    c = client("cloudformation", launch(tmp_path)[1])
    s = c.describe_stacks(StackName="s")["Stacks"][0]
    assert s["StackStatus"] == "CREATE_FAILED" and "stopped" in s["StackStatusReason"]
    delete(c, i)


def test_waiting_for_an_answer_can_be_cancelled(cfn, aws):
    topic, q = aws("sns").create_topic(Name=name())["TopicArn"], aws("sqs").create_queue(QueueName=name())["QueueUrl"]
    arn = aws("sqs").get_queue_attributes(QueueUrl=q, AttributeNames=["QueueArn"])["Attributes"]["QueueArn"]
    aws("sns").subscribe(TopicArn=topic, Protocol="sqs", Endpoint=arn)
    import urllib.request
    def answer(**kw):
        for _ in range(10):
            got = aws("sqs").receive_message(QueueUrl=q, WaitTimeSeconds=2).get("Messages")
            if got: break
        aws("sqs").delete_message(QueueUrl=q, ReceiptHandle=got[0]["ReceiptHandle"])
        e = json.loads(json.loads(got[0]["Body"])["Message"])
        if kw:
            urllib.request.urlopen(urllib.request.Request(e["ResponseURL"], json.dumps({"RequestId": e["RequestId"], "StackId": e["StackId"], "LogicalResourceId": e["LogicalResourceId"], **kw}).encode(), method="PUT"))
        return e
    n = name()
    body = lambda v: {"W": {"Type": "Custom::Thing", "Properties": {"ServiceToken": topic, "Size": v}}}
    i = cfn.create_stack(StackName=n, TemplateBody=text(body(1), Outputs={"A": {"Value": {"Fn::GetAtt": ["W", "Answer"]}}}))["StackId"]
    e = answer(Status="SUCCESS", PhysicalResourceId="thing-1", Data={"Answer": "42"})
    assert (e["RequestType"], e["ResourceType"], e["ResourceProperties"]["Size"]) == ("Create", "Custom::Thing", "1")
    assert outputs(wait(cfn, i)) == {"A": "42"}
    cfn.update_stack(StackName=n, TemplateBody=text(body(2)))
    answer()
    cfn.cancel_update_stack(StackName=n)
    e = answer(Status="SUCCESS", PhysicalResourceId="thing-1")
    assert (e["RequestType"], e["ResourceProperties"]["Size"], e["OldResourceProperties"]["Size"]) == ("Update", "1", "2")
    assert wait(cfn, i)["StackStatus"] == "UPDATE_ROLLBACK_COMPLETE", reasons(cfn, i)
    # An update whose undoing fails as well can be tried again.
    cfn.update_stack(StackName=n, TemplateBody=text(body(3)))
    answer(Status="FAILED", Reason="no", PhysicalResourceId="thing-1")
    answer(Status="FAILED", Reason="still no", PhysicalResourceId="thing-1")
    assert wait(cfn, i)["StackStatus"] == "UPDATE_ROLLBACK_FAILED"
    cfn.continue_update_rollback(StackName=n)
    answer(Status="SUCCESS", PhysicalResourceId="thing-1")
    assert wait(cfn, i)["StackStatus"] == "UPDATE_ROLLBACK_COMPLETE"
    cfn.delete_stack(StackName=n)
    assert answer(Status="SUCCESS")["RequestType"] == "Delete"
    assert wait(cfn, i)["StackStatus"] == "DELETE_COMPLETE", reasons(cfn, i)


def test_the_zones_that_cdk_asks_for(aws):
    ec2 = aws("ec2")
    assert [z["ZoneName"] for z in ec2.describe_availability_zones()["AvailabilityZones"]] == ["us-east-1a", "us-east-1b", "us-east-1c"]
    fails("NotImplemented", "Choosing zones", ec2.describe_availability_zones, ZoneNames=["us-east-1a"])
    fails("NotImplemented", "ec2:DescribeVpcs", ec2.describe_vpcs)
