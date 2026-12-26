# Stuntstack

**Develop for AWS on your own computer. Free for everyone, including companies.**

Stuntstack is a local emulator compatible with 21 AWS services, written in Rust. Your code uses the normal AWS SDK, in any language, and needs no AWS account.

Think of it as a stunt double for your cloud stack: it takes the falls while you build.

![The home page: every service, what you have in it, and the latest calls from your code](https://davidzhao.net/stuntstack/home.png)

- **Free, also at work.** MIT license: no paid plan, no sign-up, no license key, no limit on people or computers. Every feature is in this repository.
- **Real behavior.** Lambda, Fargate and agents run as real containers, with sidecars, triggers, retries and logs.
- **Your code stays the same.** Set a few environment variables; there is nothing to change before you deploy to AWS.
- **A page for every service.** Look inside queues, run functions, watch workflows, follow traces.
- **AI included.** Bedrock and AgentCore calls are answered by a local model in Ollama, or by real Bedrock if you prefer.

**Contents:** [Free for commercial use](#free-for-commercial-use) · [Install](#install) · [First program](#first-program) · [The web interface](#the-web-interface) · [AI models](#ai-models) · [Use it with your AI coding tool](#use-it-with-your-ai-coding-tool) · [Everyday commands](#everyday-commands) · [Problems](#problems) · [What works](#what-works) · [Differences from AWS](#differences-from-aws) · [Add-ons](#add-ons) · [Develop](#develop)

## Free for commercial use

You may use Stuntstack at work, on every developer's computer and in your build pipeline, change it, and ship it inside your own product. The only condition of the [MIT license](LICENSE) is to keep its copyright notice. There is no paid edition.

How that compares with LocalStack, the best-known tool of this kind:

| | Stuntstack | LocalStack |
|---|---|---|
| Use at a company | Free | Paid plan, from $39 per license a month |
| ECS and Fargate, load balancers, HTTP and WebSocket APIs | Free | Paid plan |
| X-Ray, Bedrock | Free | Ultimate plan, $89 per license a month |
| Keeps your data after a restart | Free | Paid plan |
| Number of AWS services | 21 | Many more |
| Maturity | New | In wide use for years |

From LocalStack's [pricing](https://www.localstack.cloud/pricing) and [licensing](https://docs.localstack.cloud/aws/licensing/) pages, read on December 25, 2026, with yearly billing. Its free Hobby plan is for non-commercial use. If you need the services that only LocalStack has, it is the better choice.

## Install

You need macOS or Linux, and Git. On Windows, use WSL 2 (not tested yet).

```sh
git clone https://github.com/davidzhaozz/stuntstack.git
cd stuntstack
bash install.sh
```

The installer:

1. installs Docker if it is missing, and starts it
2. builds and starts Stuntstack; the first build takes a few minutes
3. asks where AI models should run: Ollama on your computer (the default) or your AWS Bedrock account
4. offers [add-ons](#add-ons) such as Kafka or PostgreSQL, and says how much disk space they need. The default is none
5. adds a profile called `local` to the AWS CLI, if you have it
6. opens the web interface at <http://127.0.0.1:4566>

To install without questions: `bash install.sh --yes`. If Ollama is not running, it finishes without a model. All options: `bash install.sh --help`.

## First program

Set these in the terminal, or in the environment settings of your project. They work for every AWS SDK from 2024 or later.

```sh
export AWS_ENDPOINT_URL=http://127.0.0.1:4566
export AWS_REGION=us-east-1 AWS_DEFAULT_REGION=us-east-1
export AWS_ACCESS_KEY_ID=test
export AWS_SECRET_ACCESS_KEY=test
unset AWS_PROFILE
```

**Python** (`pip install boto3`)

```python
import boto3

s3 = boto3.client("s3")
s3.create_bucket(Bucket="photos")
s3.put_object(Bucket="photos", Key="hello.txt", Body=b"Hello")
print(s3.get_object(Bucket="photos", Key="hello.txt")["Body"].read())
```

**TypeScript** (`npm install @aws-sdk/client-sqs`)

```typescript
import { SQS } from '@aws-sdk/client-sqs'

const sqs = new SQS({})
const { QueueUrl } = await sqs.createQueue({ QueueName: 'jobs' })
await sqs.sendMessage({ QueueUrl, MessageBody: 'hello' })
const { Messages } = await sqs.receiveMessage({ QueueUrl })
console.log(Messages?.[0].Body)
```

**AWS CLI**

```sh
aws --profile local s3 ls
```

**From a container of your own**, join Stuntstack's network and use its name as the address:

```sh
docker run --network stuntstack_default -e AWS_ENDPOINT_URL=http://stuntstack:4566 -e AWS_REGION=us-east-1 -e AWS_ACCESS_KEY_ID=test -e AWS_SECRET_ACCESS_KEY=test my-image
```

**Back to real AWS:** open a new terminal, or `unset AWS_ENDPOINT_URL AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY`. Your code does not change.

**CDK and SAM** use the same settings. Deploy as you would to AWS:

```sh
npx cdk bootstrap && npx cdk deploy        # CDK
sam build && sam deploy --resolve-s3       # SAM
```

You can also create what you need with a [starting data](#starting-data) file.

## The web interface

| | |
|---|---|
| ![A workflow while it runs](https://davidzhao.net/stuntstack/workflow.png) Step Functions: watch a workflow run | ![A function with its result and log](https://davidzhao.net/stuntstack/lambda.png) Lambda: run a function, see its result and log |
| ![A Fargate task with its sidecar](https://davidzhao.net/stuntstack/fargate.png) Fargate: a task and its sidecar, as real containers | ![The timeline of one request](https://davidzhao.net/stuntstack/trace.png) X-Ray: where the time of a request went |

Open <http://127.0.0.1:4566>. Every service has a page where you can look at things, create them and try them.

- **Home** shows what you have, and the latest calls your code made. A call that failed shows the reason.
- **Cmd+K** or **Ctrl+K** finds any service, bucket, queue or function by name.
- A page with nothing in it yet shows Python and TypeScript code to get started.

The list of calls holds only their names, not what was sent, and is gone when Stuntstack stops.

## AI models

Bedrock, agents and AgentCore Memory need a model. With [Ollama](https://ollama.com):

```sh
ollama pull qwen3:4b
bash install.sh
```

Choose Ollama and the model. You can change both later on the Models page, which also tests whether the model can use tools. Your code keeps asking for its normal Bedrock model ID; the local model answers.

To use real Bedrock, choose it in the installer and name an AWS profile. Only model calls go to AWS, and they cost money. Your keys are not stored.

[examples/python-agent](examples/python-agent) is a small agent built with AWS's AgentCore SDK and Strands that reads files from S3.

## Use it with your AI coding tool

Three skills teach Claude Code, Codex, Cursor, GitHub Copilot and Gemini CLI to set up Stuntstack, write AWS code for it, and find out why a call failed.

For Claude Code:

```sh
claude plugin marketplace add davidzhaozz/stuntstack
claude plugin install stuntstack@stuntstack
```

For the others, run this in your project:

```sh
git clone --depth 1 https://github.com/davidzhaozz/stuntstack.git /tmp/stuntstack
mkdir -p .agents/skills && cp -R /tmp/stuntstack/skills/stuntstack-* .agents/skills/
```

Then ask, for example: "Set up Stuntstack for this project, so I can run it without an AWS account." [docs/ai.md](docs/ai.md) has more examples, and how to keep an AI away from your real AWS account.

## Everyday commands

Run these in the `stuntstack` folder.

| To | Run |
|---|---|
| Stop | `docker compose stop` |
| Start again, with your data | `docker compose start` |
| See its log | `docker compose logs -f stuntstack` |
| Update | `git pull && bash install.sh` |
| Change models, add-ons or the port | `bash install.sh`, or for example `bash install.sh --port 4600` |
| Delete all data and start fresh | `docker compose down --volumes && bash install.sh` |
| Remove it | `bash install.sh --uninstall` |

Your data stays until you delete it, also after a restart or an update. If you chose another port, give `--port` again each time you run the installer.

### Starting data

`seed/seed.json` lists buckets, files, queues, tables and secrets to create at startup. Existing ones are never changed. To use a project's own file:

```sh
STUNTSTACK_SEED_DIR=/path/to/project/seed bash install.sh
```

## Problems

| You see | Do this |
|---|---|
| Could not connect to the endpoint | Is it running? `docker compose ps`, then `docker compose start` |
| Your code reaches real AWS, or "credentials" errors | The settings above are missing in that terminal. An `AWS_PROFILE` can override them: `unset AWS_PROFILE` |
| Nothing under "Calls from your code" | The call went somewhere else. Check `echo $AWS_ENDPOINT_URL` |
| `NotImplemented` | This service or option is not built. [COVERAGE.md](COVERAGE.md) lists what is |
| The port is in use | `bash install.sh --port 4600`, and use that port in `AWS_ENDPOINT_URL` |
| The first Lambda call is slow | It downloads that language's runtime image once, 200 to 700 MB |
| An agent makes up answers | Small local models do this. Try a larger one, or real Bedrock |

## What works

| Service | Status |
|---|---|
| Lambda | Python, Node.js, Java, .NET, Ruby, custom runtimes and container images, in AWS's own runtime images. Versions, aliases, layers, URLs, streamed answers, asynchronous calls with retries and destinations, and triggers from SQS and DynamoDB streams |
| ECS and Fargate | Clusters, task definitions, tasks and services as real containers: sidecars that share `localhost` and volumes, start order, health checks, secrets, restart policies, rolling deployments with rollback, Service Connect names, and starts from EventBridge rules |
| Step Functions | Standard and Express workflows in JSONPath and JSONata: every state type, variables, retries and catchers, distributed maps with S3 files, task tokens, activities, versions and aliases, redrive, `TestState`, and a live drawing of each run. Calls Lambda, ECS, SQS, SNS, DynamoDB, EventBridge, API Gateway, Bedrock, S3, Secrets Manager and other workflows |
| Load balancers | Application load balancers with listeners, rules, weights, redirects, health checks, WebSockets, and targets in ECS, Lambda or at an IP address |
| API Gateway | HTTP, REST and WebSocket APIs: Lambda, HTTP, mock and AWS service integrations, mapping templates, validation, API keys, CORS, and JWT and Lambda authorizers |
| CloudFormation | Stacks from JSON and YAML templates: every common function, conditions, mappings, change sets, updates and replacements, rollback, outputs and exports, nested stacks, custom resources, links to parameters and secrets, and SAM templates. 72 resource types of the services here. CDK and SAM deploy through it |
| ECR | Repositories, and a real registry to push to and pull from. Lambda and ECS run images from it |
| CloudWatch Logs | Groups, streams, retention and filter patterns. Functions write here by themselves |
| X-Ray | Segments from X-Ray SDKs (UDP port 2000) or the API, search, service graph, sampling rules, and a timeline of every trace |
| S3 | Buckets, objects, listing, multipart, versioning, copies, checksums, presigned URLs, tags, storage classes, Glacier restore, and events to SQS, SNS, Lambda and EventBridge |
| DynamoDB | Tables, all expression types, global and local indexes, transactions, batches, parallel scans, expiry (TTL) and change streams |
| SQS | Standard and FIFO queues, long polling, delays, dead-letter queues, returning messages from them, batches |
| SNS | Topics to SQS and web addresses, filters, FIFO topics, batches, retries and dead-letter queues. Also sends to Lambda. Email and SMS are shown in the web interface, not sent |
| EventBridge | Buses, rules with every pattern type, schedules, input transformers, archives and replays. Targets: SQS, SNS, Lambda, ECS tasks, state machines and other buses |
| Secrets Manager | Versions and their labels, recovery window, batches, random passwords, and rotation with your own function |
| Parameter Store | All three types, versions, labels, paths, and links to secrets |
| KMS | Encryption, data keys, signatures and message codes with real cryptography; aliases and rotation |
| IAM | Users, groups, roles, policies and their versions, access keys, instance profiles. Permissions are not enforced |
| STS | `AssumeRole`, also with a web identity, `GetSessionToken`, `GetCallerIdentity` |
| Bedrock | `Converse`, `ConverseStream` and tools for any model ID; `InvokeModel` in Anthropic's format; listing models. Answered by Ollama, or by real Bedrock if you choose it |
| AgentCore Runtime | Create, update, version, invoke, stream and stop agents. Runs your container image, one container per session, with HTTP, MCP, A2A and AG-UI ports. Callers use AWS credentials, or tokens from your sign-in provider |
| AgentCore Memory | Events, branches, sessions and metadata filters; facts, preferences, summaries and episodes that your chosen model learns from conversations; your own prompts, or your own code through S3 and SNS; records and search |
| AgentCore Gateway | An MCP server whose tools are Lambda functions, OpenAPI descriptions, REST APIs in API Gateway, other MCP servers, or AgentCore agents. Tool search, interceptors, tokens or AWS credentials for callers, and API keys or OAuth for targets |
| AgentCore Identity | Workload identities, API keys and OAuth providers. Tokens for the agent itself, for a user who signs in with a browser, and in exchange for a user's token. Secrets are kept in the local Secrets Manager |
| Everything else | Answers `NotImplemented` |

Planned next: EventBridge Scheduler and Pipes, and the Code Interpreter and Browser tools of AgentCore. [COVERAGE.md](COVERAGE.md) has the whole list.

### Differences from AWS

- Credentials, signatures and permissions are not checked. It listens on 127.0.0.1 only; keep it that way.
- Bucket CORS, policy, lifecycle, encryption and public access settings are saved and returned, but have no effect.
- Glacier restores finish at once.
- Object Lock, object ACLs, replication, website hosting and browser form uploads are not implemented.
- SQS needs an SDK from 2024 or later. Older ones use an XML format that is not supported.
- SNS messages carry a placeholder signature, so code that verifies signatures will reject them.
- EventBridge schedules that were due while the emulator was off are skipped. Events for a bus that does not exist are accepted and marked as undelivered in the web interface.
- DynamoDB does not support PartiQL, backups, global tables, vector indexes or the old pre-expression parameters (`KeyConditions`, `Expected` and so on). Scans return items in key order; on AWS the order is not predictable.
- Every request is allowed, whatever the IAM policies say. To assume a role it has to exist here; its trust policy is not checked, and expired credentials keep working.
- KMS keys are stored unprotected in the data folder. Use them for test data only.
- Limits on speed, such as provisioned capacity, are never applied.
- Lambda: the first use of a language downloads its runtime image, 200 to 700 MB. Failed asynchronous calls are retried after seconds, not minutes, and waiting ones are lost when the emulator stops. Triggers handle one batch at a time. Kinesis, Kafka and MQ triggers, SnapStart, VPC settings and file systems are refused. Node.js functions get a small helper through `NODE_OPTIONS`, so that bucket names in host names work; your own value is kept.
- ECS: tasks run on this computer whatever their launch type. Task roles, security groups and subnets are accepted but not enforced. All tasks share one network and can reach each other. Restarting the emulator stops all tasks; services then start new ones. Automatic scaling, FireLens, daemon services, blue/green deployments, managed EBS volumes and `ecs:ExecuteCommand` are refused. EFS volumes are kept as ordinary Docker volumes.
- Step Functions: a workflow that uses a service which is not built here is refused when you create it. `http:invoke`, encryption settings, and changing a map run while it runs are refused as well. Restarting the emulator stops running executions; redrive them to go on from the step they were in. The last 1,000 executions of each workflow are kept.
- Load balancers: every listener answers on the emulator's own port, and HTTPS listeners answer over plain HTTP. New targets are checked every second or so, not at the interval you set. Sticky sessions, sign-in actions, and network, gateway and classic load balancers are refused.
- API Gateway: throttling, quotas and caching are saved but not applied. Importing OpenAPI files, private integrations, custom domains and Cognito authorizers are refused.
- CloudFormation: a template with a resource type or property that is not known here is refused before anything is created. Permissions, `RoleARN`, stack policies and timeouts are not applied, and notifications are not sent. `UpdatePolicy` is ignored. Drift detection, StackSets, importing resources, macros other than SAM, `Fn::ForEach` and `CreationPolicy` are refused.
- CloudFormation records some resources without building them, so that common templates deploy: VPCs, subnets, security groups and other EC2 networking, CloudWatch alarms and dashboards, metric filters, and automatic scaling. They get an ID and do nothing. Some properties of other resources also have no effect, such as `AccessControl` of a bucket and `ProvisionedConcurrencyConfig` of a function; they are the third column of the list in [catalog.rs](src/cfn/catalog.rs).
- CloudFormation turns the address of an API, `https://<id>.execute-api.<region>.amazonaws.com`, into its local address, so outputs can be opened.
- SAM: `DefinitionBody`, `DefinitionUri`, `AWS::Serverless::Application`, `GraphQLApi`, `Connector` and Cognito sign-in are refused.
- EC2 only lists availability zones, which CDK asks for. Everything else in it is refused.
- ECR accepts any password. Images are not scanned, and lifecycle policies are saved but not applied.
- CloudWatch Logs has no Insights queries, subscription filters or metric filters. CloudWatch metrics and alarms are not built.
- X-Ray does not accept OpenTelemetry's own format, and has no groups or insights.
- Local models are weaker than the ones in Bedrock. Small ones sometimes skip a tool and make up its result, so test prompts on real Bedrock before relying on them.
- Bedrock embeddings, guardrails, token counting and other providers' `InvokeModel` formats are not implemented with Ollama.
- AgentCore agents run as ordinary containers, not in AWS's isolated micro virtual machines. IAM roles are accepted but not applied.
- AgentCore Runtime code uploads from S3, WebSockets and file systems are not implemented. They are refused, not ignored.
- AgentCore Memory learns with the model you chose on the Models page, so what it learns depends on that model and differs from AWS. It starts about two seconds after the last message; AWS takes a minute or so. If the model fails, the memory's page says why and lets you try again. Search compares meanings if Ollama has an embedding model, such as `nomic-embed-text`; otherwise it compares words. Record schemas, streaming of records and your own encryption key are refused.
- AgentCore Gateway: all listed MCP versions work, but only for tools, not for prompts or resources. Smithy models, connectors, model targets, policy engines, private endpoints and rate limits are refused. The body fields of an OpenAPI operation become arguments of the tool next to its parameters. Without `exceptionLevel` set to `DEBUG`, callers see only a general error, as on AWS; the reason is in the emulator's log and in the web interface.
- AgentCore Identity: a workload access token is not signed. Certificates and private keys instead of a client secret are refused.

### What it can reach

- **Docker:** it starts your functions, tasks and agents through Docker's control socket. Anything with that access can control the whole computer, so only run images you trust.
- **AWS:** nothing goes to AWS unless you choose Bedrock in the installer. Then your `~/.aws` folder is shared with it, read-only, and only model calls are sent. Functions, tasks and agents never receive your real credentials.
- **Other services:** gateways call the web APIs and MCP servers you add, and Identity contacts the sign-in providers you add, such as Google or GitHub. Addresses on AWS are refused, except those of AgentCore, which mean the emulator itself.

## Functions and containers

Code in Lambda, ECS and AgentCore gets `AWS_ENDPOINT_URL` set, so its AWS SDK finds the emulator. A few things to know:

- Inside a container `127.0.0.1` is the container itself. Settings that contain the emulator's address, such as a queue URL, are changed for you. To reach something else on your computer, use `host.docker.internal`.
- If your code sets an SDK `endpoint` by hand, let `AWS_ENDPOINT_URL` win. WebSocket code often does this: `new ApiGatewayManagementApiClient(process.env.AWS_ENDPOINT_URL ? {} : { endpoint: ... })`.
- ECS uses images you built on this computer as they are. An image name in your private ECR registry, such as `123456789012.dkr.ecr.us-east-1.amazonaws.com/shop:1`, uses your local image `shop:1`. The emulator never signs in to AWS to download one.
- To use the local registry instead, create a repository and push to its `repositoryUri`. The address starts with `localhost:4566`, or `registry.localhost:4566` where Docker runs in its own virtual machine, as Docker Desktop does.
- The ports of a task are open on 127.0.0.1 under a free port, listed in `networkBindings` and in the web interface. To open a shell in a container, use the `docker exec` command shown there.
- Load balancers get names such as `http://web-1a2b3c4d.elb.us-east-1.localhost:4566`, or use `http://127.0.0.1:4566/_elb/web/`. With several listeners, HTTPS comes first; `/_elb/web:8080/` picks one by its port.
- `StartSyncExecution` and `TestState` put `sync-` in front of the host name, which `127.0.0.1` cannot have. In containers this just works. On your computer, turn it off in the client: `Config(inject_host_prefix=False)` in Python, `disableHostPrefix: true` in TypeScript. Or use `http://aws.localhost:4566` as the endpoint, if your system resolves such names (macOS does).
- APIs and function URLs get addresses such as `http://abc123.execute-api.us-east-1.localhost:4566`. Browsers open these. Where the name does not resolve, use `http://127.0.0.1:4566/_api/abc123/` or `/_url/abc123/`.
- A gateway's address is `http://127.0.0.1:4566/_gateway/<id>/mcp`. Read it from `gatewayUrl`, which has the right host name inside containers too.
- OAuth sign-ins come back to `http://localhost:4566/identities/oauth2/callback/...`. Register the provider's `callbackUrl` with your sign-in service. After `CompleteResourceTokenAuth`, the agent gets the token, as on AWS.

## Add-ons

The installer can also run real servers next to the emulator, for applications that need them. All are off unless chosen.

| Add-on | Stands in for | Disk | Memory | Address |
|---|---|---|---|---|
| `kafka` | Amazon MSK | 0.7 GB | 0.7 GB | `127.0.0.1:19092` |
| `opensearch` | OpenSearch Service | 2.0 GB | 1.2 GB | `http://127.0.0.1:19200` |
| `postgres` | RDS, Aurora | 0.4 GB | 0.1 GB | `postgresql://test:test@127.0.0.1:15432/app` |
| `mysql` | RDS, Aurora | 1.1 GB | 0.5 GB | `mysql://test:test@127.0.0.1:13306/app` |
| `valkey` | ElastiCache, MemoryDB | 0.1 GB | under 0.1 GB | `redis://127.0.0.1:16379` |
| `rabbitmq` | Amazon MQ | 0.3 GB | 0.2 GB | `amqp://test:test@127.0.0.1:25672` |

**All six take about 4.5 GB of disk before storing any data, and grow from there.** Sizes are approximate. The installer shows the total and asks before downloading. Turning an add-on off keeps its data; `--uninstall` offers to delete it.

Your code connects to these directly. AWS calls that manage clusters, such as `kafka:CreateCluster`, are not built yet.

```sh
bash install.sh --with kafka,opensearch
```

[COVERAGE.md](COVERAGE.md) lists every AWS service and whether it can be copied.

## Develop

Using an AI tool to change Stuntstack? It reads [AGENTS.md](AGENTS.md).

```sh
npm --prefix web ci && npm --prefix web run build
cargo run

cargo test
npm --prefix tests/e2e ci && npm --prefix tests/e2e test     # needs Google Chrome
python3 -m venv tests/python/.venv
tests/python/.venv/bin/pip install -r tests/python/requirements.txt
tests/python/.venv/bin/pytest tests/python
```

Tests start their own emulator with a fixed local address and never contact AWS.

On Linux, containers cannot reach a program that listens on 127.0.0.1. So with `cargo run`, functions, tasks and agents do not work there, and their tests fail. [test.yml](.github/workflows/test.yml) shows how our build gets around that. The installed version runs in Docker and has no such problem.

## License and origin

Stuntstack is under the [MIT license](LICENSE).

- **The code is our own.** It contains no source code from LocalStack, Moto, Floci, MiniStack or AWS. Error messages match those of AWS on purpose, because SDKs and applications depend on them.
- **Components** such as the web server and SQLite are listed with their licenses in [THIRD_PARTY.md](THIRD_PARTY.md). All of them allow commercial use.
- **Downloaded, not included:** AWS's public Lambda images, the servers offered as add-ons, Docker and Ollama come from their own publishers, under their own licenses. AI models have licenses too; check the one you choose.

Stuntstack is an independent project. It is not affiliated with, sponsored by or endorsed by Amazon Web Services or LocalStack. AWS and the names of its services are trademarks of Amazon.com, Inc. or its affiliates, and are used here only to say what Stuntstack is compatible with.
