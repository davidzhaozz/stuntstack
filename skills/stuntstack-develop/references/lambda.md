# Lambda, queues and HTTP APIs

These examples need Docker. The first function in a language downloads AWS's runtime image, 200 to 700 MB, so allow a few minutes once.

## A function that a queue triggers (Python)

```python
import io, json, time, zipfile

import boto3

CODE = '''
import boto3

def handler(event, context):
    for record in event["Records"]:
        print("got", record["body"])
        boto3.client("s3").put_object(Bucket="results", Key=record["messageId"], Body=record["body"])
'''

package = io.BytesIO()
with zipfile.ZipFile(package, "w") as z:
    z.writestr("app.py", CODE)

lam, sqs, s3 = boto3.client("lambda"), boto3.client("sqs"), boto3.client("s3")
s3.create_bucket(Bucket="results")
url = sqs.create_queue(QueueName="work")["QueueUrl"]
queue_arn = sqs.get_queue_attributes(QueueUrl=url, AttributeNames=["QueueArn"])["Attributes"]["QueueArn"]

lam.create_function(
    FunctionName="worker",
    Runtime="python3.13",
    Handler="app.handler",
    Role="arn:aws:iam::000000000000:role/any",
    Code={"ZipFile": package.getvalue()},
    Timeout=20,
)
lam.get_waiter("function_active_v2").wait(FunctionName="worker")
lam.create_event_source_mapping(FunctionName="worker", EventSourceArn=queue_arn, BatchSize=5)

sent = sqs.send_message(QueueUrl=url, MessageBody="hello")["MessageId"]
s3.get_waiter("object_exists").wait(Bucket="results", Key=sent, WaiterConfig={"Delay": 1, "MaxAttempts": 60})
print(s3.get_object(Bucket="results", Key=sent)["Body"].read())
```

To change the code, call `update_function_code`, then wait with `function_updated_v2`. Packages with compiled parts must be built for Linux, on the processor type the function uses.

## Call it and read its log

```python
import io, json, zipfile

import boto3

package = io.BytesIO()
with zipfile.ZipFile(package, "w") as z:
    z.writestr("app.py", "def handler(event, context):\n    print('adding')\n    return {'sum': event['a'] + event['b']}")

lam = boto3.client("lambda")
lam.create_function(FunctionName="add", Runtime="python3.13", Handler="app.handler", Role="arn:aws:iam::000000000000:role/any", Code={"ZipFile": package.getvalue()})
lam.get_waiter("function_active_v2").wait(FunctionName="add")

answer = lam.invoke(FunctionName="add", Payload=json.dumps({"a": 1, "b": 2}))
assert "FunctionError" not in answer, answer["Payload"].read()
assert json.loads(answer["Payload"].read()) == {"sum": 3}

for event in boto3.client("logs").filter_log_events(logGroupName="/aws/lambda/add")["events"]:
    print(event["message"].rstrip())
```

Always check `FunctionError`: a function that raised still answers with status 200, as on AWS.

## An HTTP API in front of a function (Python)

```python
import io, urllib.request, zipfile

import boto3

package = io.BytesIO()
with zipfile.ZipFile(package, "w") as z:
    z.writestr("app.py", "def handler(event, context):\n    return {'statusCode': 200, 'body': 'path ' + event['rawPath']}")

lam, api = boto3.client("lambda"), boto3.client("apigatewayv2")
arn = lam.create_function(FunctionName="web", Runtime="python3.13", Handler="app.handler", Role="arn:aws:iam::000000000000:role/any", Code={"ZipFile": package.getvalue()})["FunctionArn"]
lam.get_waiter("function_active_v2").wait(FunctionName="web")

made = api.create_api(Name="web", ProtocolType="HTTP", Target=arn)
address = f"{api.meta.endpoint_url}/_api/{made['ApiId']}/hello"
print(address, urllib.request.urlopen(address).read())
```

`ApiEndpoint` has a name such as `http://abc123.execute-api.us-east-1.localhost:4566`. Browsers open it. Where that name does not resolve, use `/_api/<id>/` as above, and `/_url/<id>/` for function URLs.
