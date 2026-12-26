---
name: stuntstack-setup
description: Install Stuntstack, the free local AWS emulator, and connect a project to it. Use when someone wants to run or test their AWS application locally, without an AWS account, asks to set up Stuntstack, or wants to move a project from LocalStack or real AWS to a local environment.
license: MIT
---

# Set up Stuntstack in a project

Stuntstack answers AWS SDK calls on `http://127.0.0.1:4566`. The project keeps using the normal AWS SDK. Only environment variables change.

## 1. Is it already running?

```sh
curl -s -m 3 http://127.0.0.1:4566/_health
```

`"status":"running"` means yes: go to step 3. If the port does not answer, look for a stopped copy with `docker ps -a --filter name=stuntstack`. Start one with `docker start <name>`, which keeps its data.

## 2. Install it

Ask first. Tell the person that this:

- needs macOS, Linux or WSL 2, and Git
- installs Docker if it is missing
- takes a few minutes the first time

```sh
git clone https://github.com/davidzhaozz/stuntstack.git ~/stuntstack
cd ~/stuntstack && bash install.sh --yes --no-open
```

Clone it outside the project. Allow at least 10 minutes, or run it in the background. `--yes` is required, because without it the installer waits for answers.

- **Models.** Without Ollama it finishes without a model. Only Bedrock and agents need one.
- **Real Bedrock** costs money and uses the person's AWS account. Never choose it for them.
- **Real databases and brokers** are optional: `--with postgres,valkey` (also `kafka`, `opensearch`, `mysql`, `rabbitmq`). They take 0.1 to 2 GB each, so ask first.

## 3. Connect the project

Put these where the project already keeps its development settings, such as `.env`, `.envrc` or the `environment` of its Compose file:

```sh
AWS_ENDPOINT_URL=http://127.0.0.1:4566
AWS_REGION=us-east-1
AWS_DEFAULT_REGION=us-east-1
AWS_ACCESS_KEY_ID=test
AWS_SECRET_ACCESS_KEY=test
```

- A `.env` file does nothing unless something loads it. Check that the project does.
- Never write the endpoint into application code. The same code has to run on AWS.
- Search the project for things that bypass these settings: `AWS_PROFILE`, `profile_name=`, `fromIni`, `endpoint_url=`, `endpoint:`, `AWS_ENDPOINT_URL_` and fixed regions.
- A profile named in the code or in `AWS_PROFILE` wins over the two keys, and fails if it does not exist. If the code always uses one, let `AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE` point to files in the project that define that profile with the keys `test`.
- The SDK must be from 2024 or later. Older ones ignore `AWS_ENDPOINT_URL` and **would call real AWS**.
- If the application runs in a container, `127.0.0.1` is that container. Join the network `stuntstack_default` and use `http://stuntstack:4566`.

## 4. Prove that it is local

Do this before running anything that creates or deletes. Run it the way the application runs, with the same settings:

```python
import boto3

account = boto3.client("sts").get_caller_identity()["Account"]
assert account == "000000000000", "This is a real AWS account. Stop."
```

```typescript
import { STS } from '@aws-sdk/client-sts'

const { Account } = await new STS({}).getCallerIdentity({})
if (Account !== '000000000000') throw new Error('This is a real AWS account. Stop.')
```

## 5. Create what the project needs

Read the project's code and infrastructure files for the buckets, queues, tables, secrets and parameters it expects. Put them in `seed/seed.json` in the project:

```json
{
  "s3": { "buckets": [{ "name": "uploads", "objects": [{ "key": "hello.txt", "body": "Hello" }] }] },
  "sqs": { "queues": [{ "name": "jobs-dlq" }, { "name": "jobs", "attributes": { "VisibilityTimeout": "60" } }] },
  "dynamodb": {
    "tables": [
      {
        "TableName": "users",
        "BillingMode": "PAY_PER_REQUEST",
        "AttributeDefinitions": [{ "AttributeName": "id", "AttributeType": "S" }],
        "KeySchema": [{ "AttributeName": "id", "KeyType": "HASH" }],
        "Items": [{ "id": { "S": "ann" } }]
      }
    ]
  },
  "secretsmanager": [{ "Name": "app/database", "SecretString": "{\"password\":\"local-only\"}" }],
  "ssm": [{ "Name": "/app/log-level", "Type": "String", "Value": "debug" }],
  "iam": { "roles": [{ "RoleName": "app" }] }
}
```

These six sections are the only ones; any other name is refused. List a dead-letter queue before the queue that uses it. Never copy real secrets into this file.

Everything in it is created in `us-east-1`. If the project uses another region, write a small setup script with the AWS SDK instead.

To load it, name its folder in Stuntstack's own `.env` file and start again:

```sh
cd ~/stuntstack
echo "STUNTSTACK_SEED_DIR=/full/path/to/project/seed" >> .env
docker compose up -d
```

The file is read at each start and never changes something that exists. If Stuntstack uses another port than 4566, add `STUNTSTACK_PORT=<port>` to that `.env` too. After editing the seed file, run `docker compose restart stuntstack`. If it does not start, `docker compose logs stuntstack` says why.

Everything else, such as functions, topics and workflows, needs a CloudFormation template, or a small script that uses the AWS SDK. If the project already uses CDK or SAM, deploy that instead: `cdk bootstrap && cdk deploy`, or `sam build && sam deploy --resolve-s3`. See the `stuntstack-develop` skill.

## 6. Leave a note for the next person, or AI

Add this to the project's `AGENTS.md` or `CLAUDE.md`:

```markdown
## Local AWS

Development uses Stuntstack, a local AWS emulator, at http://127.0.0.1:4566.
Check it with `curl -s http://127.0.0.1:4566/_health`. Start it with `docker compose up -d` in ~/stuntstack.
AWS settings are in <file>. Never put an endpoint in application code, and never run development scripts with real AWS credentials.
Recent calls and their errors: `curl -s http://127.0.0.1:4566/_console/api/calls`
```

Then run the application, and look at `curl -s http://127.0.0.1:4566/_console/api/calls`. Its calls should be listed. If they are not, they went somewhere else: use the `stuntstack-debug` skill.
