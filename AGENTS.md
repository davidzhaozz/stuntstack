# Working on Stuntstack

Stuntstack is a local emulator compatible with AWS APIs: one Rust program with a React web interface built into it. This file is for changing Stuntstack. To use it in another project, see [docs/ai.md](docs/ai.md).

## Commands

```sh
npm --prefix web ci && npm --prefix web run build    # before the first cargo build: the program contains web/dist
cargo build
cargo run -- --port 4599 --data-dir /tmp/stuntstack-dev

cargo test
npm --prefix tests/e2e ci && npm --prefix tests/e2e test     # needs Google Chrome
python3 -m venv tests/python/.venv
tests/python/.venv/bin/pip install -r tests/python/requirements.txt
tests/python/.venv/bin/pytest tests/python                   # many need Docker
```

The Python and Node tests run `target/debug/stuntstack`, so run `cargo build` first. They start their own copy on a free port with an empty data folder.

**Port 4566 is probably the person's own copy, with their data.** Do not test against it, restart it or delete its volumes. Use another port and data folder.

## Where things are

| Path | What |
|---|---|
| `src/lib.rs` | Start, and which service gets each request |
| `src/<service>.rs`, `src/<service>/` | One per AWS service. `sfn` is Step Functions, `api` is API Gateway, `dynamo` is DynamoDB, `cfn` is CloudFormation |
| `src/console.rs` | What only the web interface needs, under `/_console/api/` |
| `src/docker.rs`, `src/containers.rs` | Containers for functions, tasks and agents |
| `src/own.rs` | Calls from one service to another inside the emulator |
| `src/seed.rs` | The starting data file |
| `web/src/` | The web interface, one file per service. `services.tsx` has the list and the example code |
| `tests/python/`, `tests/e2e/` | Tests through the real AWS SDKs, and the web interface in Chrome |
| `skills/` | Skills for people who use Stuntstack |
| `install.sh`, `compose*.yaml` | Installing and running it |

## Rules

1. **Write our own code.** Never open or copy the source of LocalStack, Moto, Floci, MiniStack or another emulator. Work from AWS's public documentation, the API models in the AWS SDKs, and what the SDKs send.
2. **Refuse, never pretend.** An option that is not built answers `NotImplemented`, or the error AWS gives. Accepting and ignoring it is only allowed if the difference is listed in the README.
3. **Match AWS's errors.** Applications depend on the error code, the status and often the message.
4. **Test through a real SDK.** Every operation needs a test with boto3 or the JavaScript SDK, including how it fails.
5. **Tests never contact AWS.** Always give an endpoint and test credentials.
6. **Listen on 127.0.0.1 only.** Credentials are not checked, so anything else opens it to the network.
7. **Never store or log real credentials.** Only model calls may go to AWS, and only if the person chose Bedrock. Functions, tasks and agents never receive real credentials.
8. **Only permissive licenses.** After adding a dependency, run `python3 docs/licenses.py`. It fails on a license that is not allowed.
9. **AWS names in plain text only**, to say what is compatible. No AWS logos or icons, and nothing that suggests AWS endorses this.

## After changing what works

Change these together, so they agree:

- `README.md`: "What works" and "Differences from AWS"
- `docs/coverage.py`, then run it to write `COVERAGE.md`: `tests/python/.venv/bin/python docs/coverage.py`
- `skills/`: the service list in `stuntstack-develop`, and the example that covers it. `tests/python/test_skills.py` runs every example
- The list of working services at the end of `install.sh`
- `web/src/services.tsx`, if a page or its example code changes

Pictures in `docs/` come from `docs/screenshots.mjs`.

## Style

Short, plain sentences in documentation, messages and the interface, because many readers are not native English speakers. Comments say why, not what. Keep changes small and follow the code around them.
