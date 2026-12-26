# Bedrock and AgentCore

Bedrock calls are answered by the model chosen on the Models page: usually a local one in Ollama, or real Bedrock if the person chose that. **Real Bedrock costs money.** See which it is before running many calls:

```sh
curl -s http://127.0.0.1:4566/_console/api/model
```

`"provider":"ollama"` is local. If `ollama_model` is `null`, no model is set up: ask the person to run `ollama pull qwen3:4b` and choose it on the Models page. Never switch the provider to `bedrock` yourself.

## Call a model

Keep the Bedrock model ID that the application uses on AWS. The local model answers to any ID.

```python needs-model
import boto3

bedrock = boto3.client("bedrock-runtime")
reply = bedrock.converse(
    modelId="us.anthropic.claude-sonnet-4-20250514-v1:0",
    messages=[{"role": "user", "content": [{"text": "Say hello in French."}]}],
)
print(reply["output"]["message"]["content"][0]["text"])
```

`converse`, `converse_stream`, tools, and `invoke_model` in Anthropic's format work. Embeddings, guardrails and other vendors' `invoke_model` formats do not work with Ollama. Small local models sometimes skip a tool and make up its result, so do not judge a prompt by them.

## Run an agent

An agent is a container image that answers on port 8080. Build it locally; nothing has to be pushed. A complete one, with AWS's AgentCore SDK and Strands, is in https://github.com/davidzhaozz/stuntstack/tree/main/examples/python-agent

```python needs-image
import json, time, uuid

import boto3

control, runtime = boto3.client("bedrock-agentcore-control"), boto3.client("bedrock-agentcore")
made = control.create_agent_runtime(
    agentRuntimeName="helper",
    agentRuntimeArtifact={"containerConfiguration": {"containerUri": "my-agent:latest"}},
    roleArn="arn:aws:iam::000000000000:role/any",
    networkConfiguration={"networkMode": "PUBLIC"},
)
while (state := control.get_agent_runtime(agentRuntimeId=made["agentRuntimeId"]))["status"] == "CREATING":
    time.sleep(1)
assert state["status"] == "READY", state.get("failureReason")

reply = runtime.invoke_agent_runtime(
    agentRuntimeArn=made["agentRuntimeArn"],
    runtimeSessionId=str(uuid.uuid4()),
    payload=json.dumps({"prompt": "Hello"}),
)
print(reply["response"].read().decode())
```

- Every session gets its own container. Use the same `runtimeSessionId` to continue a conversation. It needs at least 33 characters.
- After building the image again, new sessions use it. Existing sessions keep the old one.
- Refused: code uploads from S3, WebSockets and file systems for agents, and the Code Interpreter and Browser tools.
