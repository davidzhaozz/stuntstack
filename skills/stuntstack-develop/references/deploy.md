# CloudFormation, CDK and SAM

Stacks create real resources in the emulator. A resource type or property that is not built is refused before anything is created, and the message names it.

## CDK

With the environment of Stuntstack set, deploy as on AWS. No `cdklocal` or other wrapper is needed.

```sh
npx cdk bootstrap        # once per emulator
npx cdk deploy --all --require-approval never
npx cdk destroy --all --force
```

If the app sets `env`, use account `000000000000`, or leave the account out. Lookups such as `Vpc.fromLookup` and `HostedZone.fromLookup` do not work here.

## SAM

```sh
sam build
sam deploy --stack-name shop --resolve-s3 --capabilities CAPABILITY_IAM --no-confirm-changeset
sam delete --stack-name shop --no-prompts
```

## A template (Python)

```python
import boto3

template = """
Parameters:
  Stage: {Type: String, Default: dev}
Resources:
  Failed:
    Type: AWS::SQS::Queue
  Jobs:
    Type: AWS::SQS::Queue
    Properties:
      RedrivePolicy: {deadLetterTargetArn: !GetAtt Failed.Arn, maxReceiveCount: 3}
  Address:
    Type: AWS::SSM::Parameter
    Properties: {Name: !Sub "/shop/${Stage}/jobs", Type: String, Value: !Ref Jobs}
Outputs:
  Jobs: {Value: !Ref Jobs}
"""

cfn = boto3.client("cloudformation")
cfn.create_stack(StackName="shop", TemplateBody=template, Parameters=[{"ParameterKey": "Stage", "ParameterValue": "test"}])
cfn.get_waiter("stack_create_complete").wait(StackName="shop", WaiterConfig={"Delay": 1})
outputs = {o["OutputKey"]: o["OutputValue"] for o in cfn.describe_stacks(StackName="shop")["Stacks"][0]["Outputs"]}

boto3.client("sqs").send_message(QueueUrl=outputs["Jobs"], MessageBody="hello")
assert boto3.client("ssm").get_parameter(Name="/shop/test/jobs")["Parameter"]["Value"] == outputs["Jobs"]

cfn.delete_stack(StackName="shop")
cfn.get_waiter("stack_delete_complete").wait(StackName="shop", WaiterConfig={"Delay": 1})
```

## When a stack fails

The first `CREATE_FAILED` or `UPDATE_FAILED` event has the reason:

```sh
aws cloudformation describe-stack-events --stack-name shop --query "StackEvents[?contains(ResourceStatus,'FAILED')].[LogicalResourceId,ResourceStatusReason]" --output table
```

A stack in `ROLLBACK_COMPLETE` cannot be updated. Delete it, then create it again, as on AWS.

**Only recorded, does nothing:** VPCs, subnets, security groups and other EC2 networking, CloudWatch alarms and dashboards, metric filters, automatic scaling. Do not test those here.
