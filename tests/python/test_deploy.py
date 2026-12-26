"""Stacks with functions, custom resources, SAM templates and pushed images. These need Docker."""
import json, os, subprocess, time, urllib.error, urllib.request

import pytest
from conftest import client
from test_cloudformation import create, delete, fails, name, outputs, reasons, text, update, wait

pytestmark = pytest.mark.skipif(subprocess.run(["docker", "info"], capture_output=True).returncode != 0, reason="needs Docker")


@pytest.fixture(scope="module")
def aws(endpoint):
    made = {}
    return lambda n: made.setdefault(n, client(n, endpoint))


@pytest.fixture(scope="module")
def cfn(aws):
    return aws("cloudformation")


ROLE = {"Type": "AWS::IAM::Role", "Properties": {"AssumeRolePolicyDocument": {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": "sts:AssumeRole", "Principal": {"Service": "lambda.amazonaws.com"}}]}}}


def function(code, runtime="python3.13", **more):
    return {"Type": "AWS::Lambda::Function", "Properties": {"Runtime": runtime, "Handler": "index.handler", "Role": {"Fn::GetAtt": ["Role", "Arn"]}, "Code": {"ZipFile": code}, "Timeout": 30, **more}}


def get(url, **headers):
    try:
        r = urllib.request.urlopen(urllib.request.Request(url, headers=headers))
    except urllib.error.HTTPError as e:
        r = e
    return r.status, r.read().decode()


def call(aws, fn, event=None):
    return json.loads(aws("lambda").invoke(FunctionName=fn, Payload=json.dumps(event or {}))["Payload"].read())


def test_a_function_and_its_settings(cfn, aws):
    code = "import os\ndef handler(e, c): return os.environ['WORD'] + '%s'"
    body = lambda mark, word: text({
        "Role": ROLE, "F": function(code % mark, Environment={"Variables": {"WORD": word}}, MemorySize="256"),
        "V": {"Type": "AWS::Lambda::Version", "Properties": {"FunctionName": {"Ref": "F"}}},
        "Live": {"Type": "AWS::Lambda::Alias", "Properties": {"FunctionName": {"Ref": "F"}, "Name": "live", "FunctionVersion": {"Fn::GetAtt": ["V", "Version"]}}},
        "Url": {"Type": "AWS::Lambda::Url", "Properties": {"TargetFunctionArn": {"Ref": "F"}, "AuthType": "NONE"}},
        "Open": {"Type": "AWS::Lambda::Permission", "Properties": {"FunctionName": {"Ref": "F"}, "Action": "lambda:InvokeFunctionUrl", "Principal": "*", "FunctionUrlAuthType": "NONE"}},
        "Q": {"Type": "AWS::SQS::Queue"}, "Read": {"Type": "AWS::Lambda::EventSourceMapping", "Properties": {"FunctionName": {"Ref": "F"}, "EventSourceArn": {"Fn::GetAtt": ["Q", "Arn"]}, "BatchSize": 2}},
        "Retry": {"Type": "AWS::Lambda::EventInvokeConfig", "Properties": {"FunctionName": {"Ref": "F"}, "Qualifier": "$LATEST", "MaximumRetryAttempts": 0}},
    }, Outputs={"F": {"Value": {"Ref": "F"}}, "Url": {"Value": {"Fn::GetAtt": ["Url", "FunctionUrl"]}}, "Live": {"Value": {"Ref": "Live"}}})
    n = name()
    s = create(cfn, body(1, "a"), n, Capabilities=["CAPABILITY_IAM"])
    out = outputs(s)
    assert call(aws, out["F"]) == "a1" and call(aws, out["Live"]) == "a1" and get(out["Url"]) == (200, "a1")
    assert aws("lambda").get_function_configuration(FunctionName=out["F"])["MemorySize"] == 256
    assert aws("lambda").list_event_source_mappings(FunctionName=out["F"])["EventSourceMappings"][0]["BatchSize"] == 2
    s = update(cfn, n, body(2, "b"), Capabilities=["CAPABILITY_IAM"])
    assert s["StackStatus"] == "UPDATE_COMPLETE" and outputs(s) == out, reasons(cfn, n)
    assert call(aws, out["F"]) == "b2" and call(aws, out["Live"]) == "a1"
    # A function whose settings are refused leaves nothing behind.
    i = cfn.create_stack(StackName=name(), Capabilities=["CAPABILITY_IAM"], TemplateBody=text({"Role": ROLE, "F": function("x", FunctionName="refused", MemorySize=1)}))["StackId"]
    assert wait(cfn, i)["StackStatus"] == "ROLLBACK_COMPLETE" and "Service: lambda" in str(reasons(cfn, i))
    fails("ResourceNotFoundException", "not found", aws("lambda").get_function, FunctionName="refused")
    delete(cfn, n)
    fails("ResourceNotFoundException", "not found", aws("lambda").get_function, FunctionName=out["F"])


# The first uses the module that AWS gives to inline functions. The second does what most published handlers do.
PY = "import cfnresponse\ndef handler(e, c):\n    p = e['ResourceProperties']\n    if p.get('Fail') == e['RequestType']: raise Exception('told to fail')\n    cfnresponse.send(e, c, 'SUCCESS', {'Twice': p['Word'] * 2}, 'py-' + p['Word'])"
JS = """const https = require('https'), url = require('url')
exports.handler = event => new Promise((ok, no) => {
  const to = url.parse(event.ResponseURL), body = JSON.stringify({ Status: 'SUCCESS', PhysicalResourceId: 'js', StackId: event.StackId, RequestId: event.RequestId, LogicalResourceId: event.LogicalResourceId, Data: { Type: event.RequestType } })
  const req = https.request({ hostname: to.hostname, path: to.path, method: 'PUT', headers: { 'content-type': '', 'content-length': body.length } }, r => { r.resume(); ok() })
  req.on('error', no); req.write(body); req.end()
})"""
MODULE = "const r = require('cfn-response'); exports.handler = (event, context) => { r.send(event, context, r.SUCCESS, { Said: 'hi' }) }"


def test_custom_resources(cfn, aws):
    def body(word, **more):
        return text({"Role": ROLE, "Py": function(PY), "Js": function(JS, "nodejs22.x"), "Module": function(MODULE, "nodejs22.x"),
            "A": {"Type": "Custom::A", "Properties": {"ServiceToken": {"Fn::GetAtt": ["Py", "Arn"]}, "Word": word, **more}},
            "B": {"Type": "AWS::CloudFormation::CustomResource", "Properties": {"ServiceToken": {"Fn::GetAtt": ["Js", "Arn"]}, "Of": {"Ref": "A"}}},
            "C": {"Type": "Custom::C", "Properties": {"ServiceToken": {"Fn::GetAtt": ["Module", "Arn"]}}}},
            Outputs={"A": {"Value": {"Fn::Sub": "${A} ${A.Twice}"}}, "B": {"Value": {"Fn::Sub": "${B} ${B.Type}"}}, "C": {"Value": {"Fn::GetAtt": ["C", "Said"]}}})
    n, can = name(), {"Capabilities": ["CAPABILITY_IAM"]}
    assert outputs(create(cfn, body("ab"), n, **can)) == {"A": "py-ab abab", "B": "js Create", "C": "hi"}
    s = update(cfn, n, body("cd"), **can)
    assert outputs(s) == {"A": "py-cd cdcd", "B": "js Update", "C": "hi"}, reasons(cfn, n)
    # A handler that breaks fails at once, not after an hour, and the change is undone.
    s = update(cfn, n, body("ef", Fail="Update"), **can)
    assert s["StackStatus"] == "UPDATE_ROLLBACK_COMPLETE" and "told to fail" in str(reasons(cfn, n))
    assert outputs(s)["A"] == "py-cd cdcd"
    delete(cfn, n)


SAM = """
Transform: AWS::Serverless-2016-10-31
Globals:
  Function: {Runtime: python3.13, Handler: index.handler, Timeout: 20, Environment: {Variables: {TABLE: !Ref Notes}}}
Resources:
  Notes: {Type: AWS::Serverless::SimpleTable}
  Uploads: {Type: AWS::S3::Bucket}
  Jobs: {Type: AWS::SQS::Queue}
  App:
    Type: AWS::Serverless::Function
    Properties:
      AutoPublishAlias: live
      Policies: [{DynamoDBCrudPolicy: {TableName: !Ref Notes}}]
      InlineCode: |
        import boto3, json, os
        def handler(e, c):
            t = boto3.resource('dynamodb').Table(os.environ['TABLE'])
            for r in e.get('Records', []): t.put_item(Item={'id': r.get('body') or r['s3']['object']['key']})
            if 'Records' in e: return
            path = e.get('rawPath') or e['path']
            return {'statusCode': 200, 'headers': {'Access-Control-Allow-Origin': '*'}, 'body': json.dumps([path, e.get('pathParameters'), sorted(i['id'] for i in t.scan()['Items'])])}
      Events:
        One: {Type: Api, Properties: {Path: '/notes/{id}', Method: get}}
        Locked: {Type: Api, Properties: {Path: /locked, Method: get, Auth: {ApiKeyRequired: true}}}
        Web: {Type: HttpApi, Properties: {Path: /web, Method: GET}}
        Queue: {Type: SQS, Properties: {Queue: !GetAtt Jobs.Arn}}
        File: {Type: S3, Properties: {Bucket: !Ref Uploads, Events: 's3:ObjectCreated:*'}}
        Tick: {Type: Schedule, Properties: {Schedule: rate(1 day)}}
  Flow:
    Type: AWS::Serverless::StateMachine
    Properties:
      Definition: {StartAt: Do, States: {Do: {Type: Task, Resource: !GetAtt App.Arn, Parameters: {path: /flow}, End: true}}}
      Policies: [{LambdaInvokePolicy: {FunctionName: !Ref App}}]
Outputs:
  Rest: {Value: !Sub 'https://${ServerlessRestApi}.execute-api.${AWS::Region}.amazonaws.com/Prod/'}
  RestId: {Value: !Ref ServerlessRestApi}
  HttpId: {Value: !Ref ServerlessHttpApi}
  Bucket: {Value: !Ref Uploads}
  Jobs: {Value: !Ref Jobs}
  Version: {Value: !Ref App.Version}
  Flow: {Value: !Ref Flow}
"""


def test_a_sam_template(cfn, aws, endpoint):
    n = name()
    fails("InsufficientCapabilitiesException", r"CAPABILITY_IAM, CAPABILITY_AUTO_EXPAND", cfn.create_stack, StackName=n, TemplateBody=SAM)
    out = outputs(create(cfn, SAM, n, Capabilities=["CAPABILITY_IAM", "CAPABILITY_AUTO_EXPAND"]))
    # On AWS's domain this address would lead to AWS.
    assert out["Rest"] == f"http://{out['RestId']}.execute-api.us-east-1.localhost:{endpoint.rsplit(':')[-1]}/Prod/"
    at = f"{endpoint}/_api/{out['RestId']}/Prod"
    assert get(f"{at}/notes/7") == (200, '["/notes/7", {"id": "7"}, []]')
    assert get(f"{at}/locked")[0] == 403
    assert json.loads(get(f"{endpoint}/_api/{out['HttpId']}/web")[1])[0] == "/web"
    aws("sqs").send_message(QueueUrl=out["Jobs"], MessageBody="job")
    aws("s3").put_object(Bucket=out["Bucket"], Key="file", Body=b"1")
    for _ in range(100):
        seen = json.loads(get(f"{at}/notes/7")[1])[2]
        if len(seen) == 2: break
        time.sleep(0.1)
    assert seen == ["file", "job"]
    e = aws("stepfunctions").start_execution(stateMachineArn=out["Flow"])["executionArn"]
    for _ in range(100):
        d = aws("stepfunctions").describe_execution(executionArn=e)
        if d["status"] != "RUNNING": break
        time.sleep(0.1)
    assert d["status"] == "SUCCEEDED" and "/flow" in d["output"]
    assert out["Version"].endswith(":1")

    # A new route needs a new deployment, which the transform sees to. New code gets a new version.
    more = SAM.replace("        Locked:", "        Two: {Type: Api, Properties: {Path: /more, Method: post}}\n        Locked:").replace("import boto3, json, os", "import boto3, json, os # new")
    s = update(cfn, n, more, Capabilities=["CAPABILITY_IAM", "CAPABILITY_AUTO_EXPAND"])
    assert s["StackStatus"] == "UPDATE_COMPLETE", reasons(cfn, n)
    assert outputs(s)["Version"].endswith(":2")
    assert urllib.request.urlopen(urllib.request.Request(f"{at}/more", b"{}", method="POST")).status == 200
    aws("s3").delete_object(Bucket=out["Bucket"], Key="file")
    delete(cfn, n)
    fails("ValidationError", "AWS::Serverless::GraphQLApi is not implemented", cfn.create_stack, StackName=n, Capabilities=["CAPABILITY_AUTO_EXPAND"], TemplateBody=text({"G": {"Type": "AWS::Serverless::GraphQLApi"}}, Transform="AWS::Serverless-2016-10-31"))


def test_a_pushed_image(cfn, aws, tmp_path):
    """Pushes to the local registry with the real Docker, then runs the image in a function and a task."""
    # A folder of its own, so the person's Docker settings are not touched.
    host = subprocess.run(["docker", "context", "inspect", "-f", "{{.Endpoints.docker.Host}}"], capture_output=True, text=True).stdout.strip()
    env = {**os.environ, "DOCKER_CONFIG": str(tmp_path / "config"), "DOCKER_HOST": os.environ.get("DOCKER_HOST", host), "DOCKER_BUILDKIT": "0"}
    docker = lambda *a, **kw: subprocess.run(["docker", *a], env=env, check=True, capture_output=True, text=True, **kw).stdout
    n = name()
    uri = aws("ecr").create_repository(repositoryName=n)["repository"]["repositoryUri"]
    (tmp_path / "index.py").write_text("def handler(e, c): return 'from an image'")
    (tmp_path / "Dockerfile").write_text('FROM public.ecr.aws/lambda/python:3.13\nCOPY index.py ./\nCMD ["index.handler"]\n')
    try:
        docker("build", "-t", f"{uri}:1", str(tmp_path))
        docker("login", "-u", "AWS", "--password-stdin", uri.split("/")[0], input="any")
        docker("push", f"{uri}:1")
        assert aws("ecr").describe_images(repositoryName=n)["imageDetails"][0]["imageTags"] == ["1"]
        docker("rmi", f"{uri}:1")
        image = {"Fn::Sub": f"${{AWS::AccountId}}.dkr.ecr.${{AWS::Region}}.${{AWS::URLSuffix}}/{n}:1"}
        s = create(cfn, text({"Role": ROLE, "F": {"Type": "AWS::Lambda::Function", "Properties": {"PackageType": "Image", "Code": {"ImageUri": image}, "Role": {"Fn::GetAtt": ["Role", "Arn"]}, "Timeout": 30}},
            "Cluster": {"Type": "AWS::ECS::Cluster"}, "Task": {"Type": "AWS::ECS::TaskDefinition", "Properties": {"ContainerDefinitions": [{"Name": "a", "Image": image, "Memory": 128, "EntryPoint": ["sh", "-c", "trap exit TERM; sleep 300 & wait"]}]}},
            "Service": {"Type": "AWS::ECS::Service", "Properties": {"Cluster": {"Ref": "Cluster"}, "TaskDefinition": {"Ref": "Task"}, "DesiredCount": 1}}},
            Outputs={"F": {"Value": {"Ref": "F"}}, "C": {"Value": {"Ref": "Cluster"}}, "S": {"Value": {"Fn::GetAtt": ["Service", "Name"]}}}), Capabilities=["CAPABILITY_IAM"])
        out = outputs(s)
        assert call(aws, out["F"]) == "from an image"
        assert aws("ecs").describe_services(cluster=out["C"], services=[out["S"]])["services"][0]["runningCount"] == 1
        delete(cfn, s["StackId"])
    finally:
        subprocess.run(["docker", "rmi", "-f", f"{uri}:1"], env=env, capture_output=True)


def test_s3_in_a_node_function(cfn, aws):
    """The JavaScript SDK puts the bucket in front of the host name, which must work without any settings."""
    code = "const { S3Client, PutObjectCommand } = require('@aws-sdk/client-s3')\nexports.handler = async () => { await new S3Client({}).send(new PutObjectCommand({ Bucket: process.env.BUCKET, Key: 'a', Body: 'b' })); return process.env.NODE_OPTIONS }"
    s = create(cfn, text({"Role": ROLE, "B": {"Type": "AWS::S3::Bucket"}, "F": function(code, "nodejs22.x", Environment={"Variables": {"BUCKET": {"Ref": "B"}, "NODE_OPTIONS": "--no-warnings"}})}, Outputs={"F": {"Value": {"Ref": "F"}}, "B": {"Value": {"Ref": "B"}}}), Capabilities=["CAPABILITY_IAM"])
    out = outputs(s)
    assert "--no-warnings" in call(aws, out["F"])
    assert aws("s3").get_object(Bucket=out["B"], Key="a")["Body"].read() == b"b"
    aws("s3").delete_object(Bucket=out["B"], Key="a")
    delete(cfn, s["StackId"])
