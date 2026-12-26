# ECS, Fargate and load balancers

Tasks run as real containers, so this needs Docker. Images you built on this computer are used as they are: `docker build -t shop:1 .`, then `"image": "shop:1"`. Nothing has to be pushed. If the project pushes to ECR, that works too: create the repository and push to its `repositoryUri`. A name in a private ECR registry, such as `123456789012.dkr.ecr.us-east-1.amazonaws.com/shop:1`, uses the local image `shop:1`.

## A Fargate service with a sidecar, behind a load balancer (Python)

```python
import time, urllib.error, urllib.request

import boto3

ecs, elb, logs = boto3.client("ecs"), boto3.client("elbv2"), boto3.client("logs")
network = {"awsvpcConfiguration": {"subnets": ["subnet-1"], "assignPublicIp": "ENABLED"}}
log = {"logDriver": "awslogs", "options": {"awslogs-group": "/ecs/shop", "awslogs-region": "us-east-1", "awslogs-stream-prefix": "shop"}}

logs.create_log_group(logGroupName="/ecs/shop")
ecs.create_cluster(clusterName="main")
ecs.register_task_definition(
    family="shop",
    requiresCompatibilities=["FARGATE"],
    networkMode="awsvpc",
    cpu="256",
    memory="512",
    executionRoleArn="arn:aws:iam::000000000000:role/any",
    containerDefinitions=[
        {
            "name": "web",
            "image": "python:3.13-alpine",
            "command": ["python", "-m", "http.server", "8080"],
            "portMappings": [{"containerPort": 8080}],
            "logConfiguration": log,
        },
        # Containers of one task share localhost, as on Fargate.
        {
            "name": "sidecar",
            "image": "python:3.13-alpine",
            "command": ["sh", "-c", "until wget -qO /dev/null http://localhost:8080; do sleep 1; done; echo web is up; sleep 3600"],
            "logConfiguration": log,
        },
    ],
)

balancer = elb.create_load_balancer(Name="shop", Subnets=["subnet-1", "subnet-2"])["LoadBalancers"][0]
group = elb.create_target_group(Name="shop", Protocol="HTTP", Port=8080, VpcId="vpc-1", TargetType="ip")["TargetGroups"][0]["TargetGroupArn"]
elb.create_listener(LoadBalancerArn=balancer["LoadBalancerArn"], Protocol="HTTP", Port=80, DefaultActions=[{"Type": "forward", "TargetGroupArn": group}])

ecs.create_service(
    cluster="main",
    serviceName="shop",
    taskDefinition="shop",
    desiredCount=1,
    launchType="FARGATE",
    networkConfiguration=network,
    loadBalancers=[{"targetGroupArn": group, "containerName": "web", "containerPort": 8080}],
)

address = f"{elb.meta.endpoint_url}/_elb/shop/"
for _ in range(90):
    try:
        print(address, urllib.request.urlopen(address).status)
        break
    except urllib.error.HTTPError:  # 503 until the first task is healthy
        time.sleep(1)
else:
    raise SystemExit("the service did not become healthy")
```

## Good to know

- Every listener answers on the emulator's own port, under `/_elb/<name>/`. `/_elb/<name>:<port>/` picks one listener.
- Subnets, security groups and roles are accepted, not enforced. Any ID works.
- A task's own ports are on 127.0.0.1 under a free port, listed in `networkBindings` of `describe_tasks`.
- A task that stopped says why in `stoppedReason` and in each container's `exitCode` and `reason`.
- Tasks stop when the emulator restarts. Services start new ones.
- Services keep running and use memory. Afterwards: `ecs.delete_service(cluster="main", service="shop", force=True)`.
- Refused: automatic scaling, `ecs:ExecuteCommand` (use `docker exec`), FireLens, blue/green deployments.
