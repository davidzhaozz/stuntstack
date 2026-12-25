"""Creates the agent if needed, then asks it something: python run.py "What files are there?" """
import json, sys, time, uuid

import boto3

NAME, IMAGE = "example_agent", "example-agent:latest"
control, runtime = boto3.client("bedrock-agentcore-control"), boto3.client("bedrock-agentcore")

found = [r for r in control.list_agent_runtimes()["agentRuntimes"] if r["agentRuntimeName"] == NAME]
arn = found[0]["agentRuntimeArn"] if found else control.create_agent_runtime(
    agentRuntimeName=NAME,
    agentRuntimeArtifact={"containerConfiguration": {"containerUri": IMAGE}},
    roleArn="arn:aws:iam::000000000000:role/example",
    networkConfiguration={"networkMode": "PUBLIC"},
)["agentRuntimeArn"]
while (r := control.get_agent_runtime(agentRuntimeId=arn.split("/")[-1]))["status"] in ("CREATING", "UPDATING"):
    time.sleep(1)
if r["status"] != "READY":
    sys.exit(r.get("failureReason", r["status"]))

prompt = " ".join(sys.argv[1:]) or "What files are there, and what does the first one say?"
reply = runtime.invoke_agent_runtime(agentRuntimeArn=arn, runtimeSessionId=str(uuid.uuid4()), payload=json.dumps({"prompt": prompt}))
print(json.loads(reply["response"].read())["answer"])
