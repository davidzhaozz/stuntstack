# Homecloud

A local emulator compatible with AWS APIs, written in Rust. Point the AWS SDK at it and develop without an AWS account.

"Homecloud" is a working name. This project is not affiliated with or endorsed by Amazon Web Services.

## Install

```sh
bash install.sh
```

This installs Docker if it is missing, starts it, builds and starts the emulator, asks whether agents should use Ollama or AWS Bedrock, and opens the web interface at <http://127.0.0.1:4566/_console/>. Run it again to update or change settings. See `bash install.sh --help` for unattended use and `--uninstall`.

macOS and Linux are supported. On Windows, use WSL 2 (not tested yet).

## Connect your code

```sh
export AWS_ENDPOINT_URL=http://127.0.0.1:4566
export AWS_REGION=us-east-1 AWS_DEFAULT_REGION=us-east-1
export AWS_ACCESS_KEY_ID=test
export AWS_SECRET_ACCESS_KEY=test
```

Current AWS SDKs read these, so code needs no changes.

## What works

| Service | Status |
|---|---|
| S3 | Buckets, objects, listing, multipart, versioning, copies, checksums, presigned URLs, tags, storage classes, Glacier restore |
| DynamoDB | Tables, all expression types, global and local indexes, transactions, batches, parallel scans, expiry (TTL) and change streams |
| SQS | Standard and FIFO queues, long polling, delays, dead-letter queues, returning messages from them, batches |
| SNS | Topics to SQS and web addresses, filters, FIFO topics, batches, retries and dead-letter queues. Email and SMS are shown in the web interface, not sent |
| EventBridge | Buses, rules with every pattern type, schedules, input transformers, archives and replays. Targets: SQS, SNS and other buses |
| Secrets Manager | Versions and their labels, recovery window, batches, random passwords. No rotation yet |
| Parameter Store | All three types, versions, labels, paths, and links to secrets |
| KMS | Encryption, data keys, signatures and message codes with real cryptography; aliases and rotation |
| IAM | Users, groups, roles, policies and their versions, access keys, instance profiles. Permissions are not enforced |
| STS | `AssumeRole`, also with a web identity, `GetSessionToken`, `GetCallerIdentity` |
| Bedrock | `Converse`, `ConverseStream` and tools for any model ID; `InvokeModel` in Anthropic's format; listing models. Answered by Ollama, or by real Bedrock if you choose it |
| AgentCore Runtime | Create, update, version, invoke, stream and stop agents. Runs your container image, one container per session, with HTTP, MCP, A2A and AG-UI ports |
| Everything else | Answers `NotImplemented` |

Planned next: Lambda, API Gateway, CloudWatch Logs, X-Ray, ECS and Fargate, Step Functions, and the rest of AgentCore.

### Differences from AWS

- Credentials, signatures and permissions are not checked. It listens on 127.0.0.1 only; keep it that way.
- Bucket CORS, policy, lifecycle, encryption and public access settings are saved and returned, but have no effect.
- Glacier restores finish at once.
- Object Lock, object ACLs, event notifications, replication, website hosting and browser form uploads are not implemented.
- SQS needs an SDK from 2024 or later. Older ones use an XML format that is not supported.
- SNS messages carry a placeholder signature, so code that verifies signatures will reject them.
- EventBridge schedules that were due while the emulator was off are skipped. Events for a bus that does not exist are accepted and marked as undelivered in the web interface.
- DynamoDB does not support PartiQL, backups, global tables, vector indexes or the old pre-expression parameters (`KeyConditions`, `Expected` and so on). Scans return items in key order; on AWS the order is not predictable.
- Every request is allowed, whatever the IAM policies say. To assume a role it has to exist here; its trust policy is not checked, and expired credentials keep working.
- KMS keys are stored unprotected in the data folder. Use them for test data only.
- Limits on speed, such as provisioned capacity, are never applied.
- Local models are weaker than the ones in Bedrock. Small ones sometimes skip a tool and make up its result, so test prompts on real Bedrock before relying on them.
- Bedrock embeddings, guardrails, token counting and other providers' `InvokeModel` formats are not implemented with Ollama.
- AgentCore agents run as ordinary containers, not in AWS's isolated micro virtual machines. IAM roles are accepted but not applied.
- AgentCore code uploads from S3, JWT sign-in, WebSockets and file systems are not implemented. They are refused, not ignored.

### What it can reach

- **Docker:** it starts your agents through Docker's control socket. Anything with that access can control the whole computer, so only run images you trust.
- **AWS:** nothing goes to AWS unless you choose Bedrock in the installer. Then your `~/.aws` folder is shared with it, read-only, and only model calls are sent. Agents never receive your real credentials.

## Example

[examples/python-agent](examples/python-agent) is a small agent built with AWS's AgentCore SDK and Strands that reads files from S3.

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

## Starting data

`seed/seed.json` lists buckets and files to create at startup. Existing ones are never changed. To use a project's own file:

```sh
HOMECLOUD_SEED_DIR=/path/to/project/seed bash install.sh
```

## Develop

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

## License

MIT
