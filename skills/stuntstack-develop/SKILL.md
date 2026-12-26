---
name: stuntstack-develop
description: Write, run and test AWS code against Stuntstack, the local AWS emulator. Use when building with S3, SQS, SNS, DynamoDB, EventBridge, Lambda, Step Functions, ECS or Fargate, API Gateway, load balancers, CloudFormation, CDK, SAM, Bedrock or AgentCore in a project that uses Stuntstack or an AWS endpoint on port 4566.
license: MIT
---

# Build AWS applications on Stuntstack

Write the code as you would for AWS, with the official SDK. Create real resources and make real calls instead of mocking the SDK: functions, tasks and agents run as real containers here.

## Before you run anything

```sh
curl -s -m 3 http://127.0.0.1:4566/_health   # is it running?
echo "$AWS_ENDPOINT_URL"                     # must be the local address
```

**If `AWS_ENDPOINT_URL` is empty, calls go to real AWS.** Do not run code that creates or deletes until `sts get-caller-identity` returns account `000000000000`. If either check fails, use the `stuntstack-setup` skill.

## Rules

1. **No endpoint in application code.** `boto3.client("s3")` and `new S3({})` read it from the environment.
2. **No special cases for local.** No `if local:` branches. If something needs one, it is a gap: say so.
3. **Use account `000000000000`** in ARNs, and any role name: `arn:aws:iam::000000000000:role/any`. Lambda, ECS and Step Functions do not check that the role exists.
4. **Check that a service exists here** before designing around it. The list is below.
5. **Give test resources unique names** and delete them afterwards. The person's data in the emulator is kept between restarts.
6. **Wait with the SDK's waiters**, not with fixed sleeps. Functions and tasks take a moment to start, as on AWS.

## What is here

**Works:** S3, DynamoDB and its streams, SQS, SNS, EventBridge, Lambda, Step Functions, ECS and Fargate, application load balancers, API Gateway (HTTP, REST, WebSocket), CloudFormation (so CDK and SAM deploy), ECR, CloudWatch Logs, X-Ray, Secrets Manager, Parameter Store, KMS, IAM, STS, Bedrock `Converse`, and AgentCore Runtime, Memory, Gateway and Identity.

**Not built, answers `NotImplemented`:** everything else. That includes Cognito, SES, Kinesis, CloudWatch metrics and alarms, EventBridge Scheduler and Pipes, and the AWS calls that manage RDS, ElastiCache, MSK and OpenSearch. For those last four, the installer can run a real PostgreSQL, MySQL, Valkey, Kafka or OpenSearch to connect to directly.

Current list: https://github.com/davidzhaozz/stuntstack/blob/main/COVERAGE.md

**Cannot be tested here, so tell the person to test it on AWS:** whether IAM policies allow a call (everything is allowed), throttling and quotas, scaling, VPC rules, cost, and the quality of Bedrock's models (a local model answers).

## Working examples

Each of these runs as it is. Read the one you need:

- [references/lambda.md](references/lambda.md): functions, a queue that triggers one, HTTP APIs, logs
- [references/containers.md](references/containers.md): Fargate tasks with sidecars, load balancers
- [references/workflows.md](references/workflows.md): Step Functions, EventBridge rules
- [references/deploy.md](references/deploy.md): CloudFormation templates, CDK, SAM
- [references/agents.md](references/agents.md): Bedrock calls, AgentCore agents
- [references/testing.md](references/testing.md): automated tests, and build pipelines

## Inside containers

Code in Lambda, ECS and AgentCore gets `AWS_ENDPOINT_URL` and test credentials set for it. There, `127.0.0.1` is the container itself. To reach a program on the person's computer, use `host.docker.internal`.

## When you are done

Run the application and check `curl -s http://127.0.0.1:4566/_console/api/calls`: the calls should be there, with status 200 and no error. If something fails, use the `stuntstack-debug` skill.
