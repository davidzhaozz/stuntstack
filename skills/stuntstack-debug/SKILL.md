---
name: stuntstack-debug
description: Find out why AWS code fails or does nothing on Stuntstack, the local AWS emulator. Use for connection errors, NotImplemented, credentials errors, calls that reached real AWS, a Lambda trigger, event or queue that delivers nothing, and ECS tasks, workflows or agents that do not start.
license: MIT
---

# Find out why a call failed

Look at what the emulator received before changing any code. These commands only read.

## 1. Did the call arrive?

```sh
curl -s -m 3 http://127.0.0.1:4566/_health
curl -s http://127.0.0.1:4566/_console/api/calls
```

The second one lists the last 200 calls, newest first, with `service`, `operation`, `status` and `error`.

**The call is not in the list:** it went somewhere else, maybe to real AWS. Stop running the program until you know where. In the environment the program really runs in, check:

- `AWS_ENDPOINT_URL` is set. A `.env` file only counts if something loads it.
- nothing overrides it: `AWS_PROFILE`, `AWS_ENDPOINT_URL_<SERVICE>`, `AWS_IGNORE_CONFIGURED_ENDPOINT_URLS`, or an endpoint or profile in the code
- the SDK is from 2024 or later. Older ones ignore the setting
- in a container of the person's own, the address is `http://stuntstack:4566` on the network `stuntstack_default`, not `127.0.0.1`

**The call is in the list with an error:** `error` is the reason. Continue with step 2.

**The call succeeded, but nothing happened afterwards:** go to step 3.

The list is empty after the emulator restarts, and calls made by its own web pages are not in it.

## 2. What the error means

| Error | Reason and what to do |
|---|---|
| Could not connect | It is not running. `docker compose up -d` in the stuntstack folder |
| `NotImplemented` | That service or option is not built. Do not retry or work around it in application code. Tell the person, and check https://github.com/davidzhaozz/stuntstack/blob/main/COVERAGE.md |
| `UnrecognizedClientException`, `InvalidClientTokenId`, `ExpiredToken` | Usually an answer from **real AWS**, not from here. Go back to step 1 |
| `ResourceNotFoundException`, `NoSuchBucket`, `QueueDoesNotExist` | Create it first. Also compare the region: most things exist in one region only |
| Host name with `sync-` not found | `StartSyncExecution` or `TestState`. Use `Config(inject_host_prefix=False)`, or `disableHostPrefix: true` |
| Unknown host `...localhost` | Use `/_api/<id>/`, `/_url/<id>/` or `/_elb/<name>/` on `http://127.0.0.1:4566` |

Permissions are not enforced here, so a failure is never caused by an IAM policy. Changing policies will not help.

## 3. Look inside

| Problem with | Look at |
|---|---|
| Lambda | `aws --profile local logs tail /aws/lambda/<name> --since 10m`. In the answer to `invoke`, check `FunctionError` |
| A queue trigger | `aws --profile local lambda list-event-source-mappings`: is it `Enabled`, and does `LastProcessingResult` show a problem? Then the dead-letter queue |
| EventBridge | `curl -s http://127.0.0.1:4566/_console/api/events/recent`. Empty `deliveries` means that no rule matched |
| SNS | `curl -s http://127.0.0.1:4566/_console/api/sns/recent`. Email and SMS are shown there, never sent |
| Step Functions | `describe-execution` for `error` and `cause`, then `get-execution-history` |
| ECS | `describe-tasks` for `stoppedReason`, and each container's `exitCode` and `reason`. Services: `describe-services`, `events` |
| Load balancer | `describe-target-health`. 503 means that no target is healthy |
| Agents | `get-agent-runtime` for `failureReason`, then `docker logs` of its container |
| Bedrock | `curl -s http://127.0.0.1:4566/_console/api/model/calls`, and `.../api/model` for the model in use |
| The emulator itself | `docker compose logs --tail 100 stuntstack` in the stuntstack folder |

The `local` profile is added by the installer. Without it, set the five variables from the `stuntstack-setup` skill. The person can see all of this at http://127.0.0.1:4566/_console/, where every service has a page.

Two frequent causes:

- **`127.0.0.1` inside a function or task** is that container. A database on the person's computer is at `host.docker.internal`.
- **The first function in a language** downloads 200 to 700 MB. A time-out there is usually the download, so try again after it finishes.

## 4. Limits of your own

- Do not run `docker compose down --volumes`: it deletes all of the person's data. A restart (`docker compose restart stuntstack`) keeps it. Ask before both, since a restart stops running tasks and workflows.
- Do not switch to real AWS to see if it works there, unless the person asks for it.
- If the emulator behaves differently from AWS, it may be a bug. Offer to write a report for https://github.com/davidzhaozz/stuntstack/issues with the shortest code that shows it. Leave out names, keys and data from the project.
