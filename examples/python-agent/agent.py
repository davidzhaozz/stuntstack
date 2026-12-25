"""A small agent that can list and read files in S3.

Nothing here is specific to the local emulator: the same image runs on AWS."""
import os

import boto3
from bedrock_agentcore import BedrockAgentCoreApp
from strands import Agent, tool
from strands.models import BedrockModel

app = BedrockAgentCoreApp()
s3 = boto3.client("s3")
BUCKET = os.environ.get("BUCKET", "my-app-uploads")


@tool
def list_files() -> list[str]:
    """List the names of the files that are available."""
    return [o["Key"] for o in s3.list_objects_v2(Bucket=BUCKET).get("Contents", [])]


@tool
def read_file(name: str) -> str:
    """Read one file and return its text.

    Args:
        name: The file's name, exactly as list_files returned it.
    """
    return s3.get_object(Bucket=BUCKET, Key=name)["Body"].read().decode()


model = BedrockModel(model_id=os.environ.get("MODEL_ID", "us.anthropic.claude-sonnet-4-20250514-v1:0"))
# AgentCore gives every session its own container, so this remembers one conversation.
agent = Agent(model=model, tools=[list_files, read_file], system_prompt="Answer briefly. Use the tools to look at files.")


@app.entrypoint
def invoke(payload):
    result = agent(payload.get("prompt", "Hello"))
    return {"answer": str(result).strip()}


if __name__ == "__main__":
    app.run()
