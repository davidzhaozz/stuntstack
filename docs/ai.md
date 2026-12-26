# Use Stuntstack with your AI coding tool

This repository has three skills: short instructions that teach an AI coding tool how to use Stuntstack. With them, it knows which services exist here, checks that it is not talking to real AWS, and reads the emulator's own list of calls when something fails.

| Skill | What your AI can do with it |
|---|---|
| [stuntstack-setup](../skills/stuntstack-setup/SKILL.md) | Install Stuntstack, connect your project to it, and create the buckets, queues and tables it needs |
| [stuntstack-develop](../skills/stuntstack-develop/SKILL.md) | Write and test AWS code, with working examples for functions, containers, workflows and agents |
| [stuntstack-debug](../skills/stuntstack-debug/SKILL.md) | Find out why a call failed, or why nothing happened |

You do not have to call them by name. Your AI picks one when your request fits.

## Install the skills

### Claude Code

In a terminal:

```sh
claude plugin marketplace add davidzhaozz/stuntstack
claude plugin install stuntstack@stuntstack
```

Or inside Claude Code: `/plugin marketplace add davidzhaozz/stuntstack`, then `/plugin install stuntstack@stuntstack`.

Get later changes with `claude plugin marketplace update stuntstack` and `claude plugin update stuntstack@stuntstack`.

### Codex, Cursor, GitHub Copilot, Gemini CLI

These all read the folder `.agents/skills`. In your project:

```sh
git clone --depth 1 https://github.com/davidzhaozz/stuntstack.git /tmp/stuntstack
mkdir -p .agents/skills
cp -R /tmp/stuntstack/skills/stuntstack-* .agents/skills/
```

Commit the folder, and everyone on your team has them. To have them in all your projects instead, copy them to `~/.agents/skills`.

### Any other tool

Give it this address, or paste the file: <https://github.com/davidzhaozz/stuntstack/blob/main/skills/stuntstack-develop/SKILL.md>

## What to ask

Start a new session after installing, then ask in your own words:

- "Set up Stuntstack for this project, so I can run it without an AWS account."
- "Look at our code, find every AWS resource it needs, and create them locally."
- "Write a Lambda function that resizes images when they arrive in the uploads bucket, and test it locally."
- "Run our API as a Fargate service with a sidecar behind a load balancer, and show me that it works."
- "Replace the mocked AWS calls in our tests with real ones to Stuntstack."
- "The worker never gets messages from the queue. Find out why."
- "Which AWS services in this project will not work on Stuntstack?"

## Tell your AI about it in every session

Skills are read when they are needed. For a short reminder that is always there, add this to the `AGENTS.md` or `CLAUDE.md` of your project:

```markdown
## Local AWS

Development uses Stuntstack, a local AWS emulator, at http://127.0.0.1:4566.
Check it with `curl -s http://127.0.0.1:4566/_health`. Start it with `docker compose up -d` in ~/stuntstack.
AWS settings are in .env. Never put an endpoint in application code, and never run development scripts with real AWS credentials.
Recent calls and their errors: `curl -s http://127.0.0.1:4566/_console/api/calls`
```

## Keep it safe

The skills tell your AI to check that it is working locally, but they cannot force it. An AI that can run commands can also use the AWS credentials on your computer.

- **Start it with the local settings.** Set the five variables from [First program](../README.md#first-program) in the terminal before you start your AI tool. Its commands then use them too.
- **Block real AWS if you want to be sure.** With `AWS_CONFIG_FILE=/dev/null` and `AWS_SHARED_CREDENTIALS_FILE=/dev/null` as well, the AWS SDKs do not see your saved profiles. The `local` profile is then hidden too, but the five variables are enough.
- **Local models only by default.** Stuntstack uses real Bedrock, which costs money, only if you choose it. The skills tell your AI not to do that by itself.

## What your AI can read

Addresses that help an AI, or a script, see what is going on. They only read:

| Address on `http://127.0.0.1:4566` | What it shows |
|---|---|
| `/_health` | Whether it runs, its version, and its services |
| `/_console/api/calls` | The last 200 calls: service, operation, status, error |
| `/_console/api/events/recent` | EventBridge events, and where each was delivered |
| `/_console/api/sns/recent` | SNS messages, with the email and SMS that were not sent |
| `/_console/api/model` | Which AI model answers |
| `/_console/api/model/calls` | Recent calls to that model |

The ones under `/_console/api` belong to the web interface and may change between versions.

## Working on Stuntstack itself

[AGENTS.md](../AGENTS.md) has the instructions for AI tools that change this repository. Codex, Cursor and others read it by themselves, and `CLAUDE.md` points Claude Code to it.
