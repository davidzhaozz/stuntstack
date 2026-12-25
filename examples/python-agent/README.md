# Example agent

Uses AWS's AgentCore SDK, Strands, Bedrock and S3. With the emulator running and a model chosen:

```sh
docker build -t example-agent .
export AWS_ENDPOINT_URL=http://127.0.0.1:4566 AWS_REGION=us-east-1 AWS_DEFAULT_REGION=us-east-1 AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test
pip install boto3
python run.py "What files are there?"
```

It reads the `my-app-uploads` bucket from the starting data. After changing `agent.py`, build again; sessions started after that use the new image.
