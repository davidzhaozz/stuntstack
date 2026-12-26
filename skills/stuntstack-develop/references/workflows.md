# Step Functions and EventBridge

## A workflow (Python)

```python
import json, time

import boto3

sfn, sqs = boto3.client("stepfunctions"), boto3.client("sqs")
queue = sqs.create_queue(QueueName="orders")["QueueUrl"]

definition = {
    "StartAt": "Check",
    "States": {
        "Check": {
            "Type": "Choice",
            "Choices": [{"Variable": "$.total", "NumericGreaterThan": 0, "Next": "Send"}],
            "Default": "Refuse",
        },
        "Send": {
            "Type": "Task",
            "Resource": "arn:aws:states:::sqs:sendMessage",
            "Parameters": {"QueueUrl": queue, "MessageBody.$": "States.JsonToString($)"},
            "Retry": [{"ErrorEquals": ["States.ALL"], "MaxAttempts": 2}],
            "End": True,
        },
        "Refuse": {"Type": "Fail", "Error": "NothingToPay"},
    },
}
machine = sfn.create_state_machine(name="order", roleArn="arn:aws:iam::000000000000:role/any", definition=json.dumps(definition))["stateMachineArn"]
run = sfn.start_execution(stateMachineArn=machine, input=json.dumps({"total": 5}))["executionArn"]

while (result := sfn.describe_execution(executionArn=run))["status"] == "RUNNING":
    time.sleep(0.2)
assert result["status"] == "SUCCEEDED", (result.get("error"), result.get("cause"))
print(sqs.receive_message(QueueUrl=queue, WaitTimeSeconds=5)["Messages"][0]["Body"])
```

- A workflow that uses a service which is not built here is refused when you create it. The message names the state.
- `start_sync_execution` and `test_state` put `sync-` in front of the host name, which `127.0.0.1` cannot have. On the person's computer, create that client with `Config(inject_host_prefix=False)` in Python, or `disableHostPrefix: true` in TypeScript.
- To see a run drawn step by step, open the Step Functions page at http://127.0.0.1:4566/_console/.

## An event rule that sends to a queue (Python)

```python
import json

import boto3

events, sqs = boto3.client("events"), boto3.client("sqs")
url = sqs.create_queue(QueueName="big-orders")["QueueUrl"]
arn = sqs.get_queue_attributes(QueueUrl=url, AttributeNames=["QueueArn"])["Attributes"]["QueueArn"]

events.put_rule(Name="big-orders", EventPattern=json.dumps({"source": ["shop"], "detail": {"total": [{"numeric": [">", 100]}]}}))
failed = events.put_targets(Rule="big-orders", Targets=[{"Id": "queue", "Arn": arn}])["FailedEntryCount"]
assert failed == 0

events.put_events(Entries=[{"Source": "shop", "DetailType": "order", "Detail": json.dumps({"total": 250})}])
print(sqs.receive_message(QueueUrl=url, WaitTimeSeconds=5)["Messages"][0]["Body"])
```

`curl -s http://127.0.0.1:4566/_console/api/events/recent` shows each event and where it was delivered. An event that matched no rule has an empty `deliveries` list.
