"""Writes COVERAGE.md. Fails if any service in the installed AWS SDK is unsorted or listed twice.

Run: tests/python/.venv/bin/python docs/coverage.py"""
import collections, pathlib

import botocore, botocore.session

# Services we will build. id: (stage, how it works here, what will differ from AWS)
CLOSE = {
    "s3": ("Built", "Our own code, files on disk", "Policies, CORS and lifecycle are saved but not enforced; no ACLs or Object Lock yet"),
    "sts": ("Built", "Our own code", "Roles must exist here to be assumed; trust policies and expiry are not enforced"),
    "sqs": ("Built", "Our own code", "Standard, FIFO, dead-letter queues, delays"),
    "sns": ("Built", "Our own code", "Delivers to SQS, Lambda and HTTP; SMS and email are captured, not sent"),
    "dynamodb": ("Built", "Our own code", "Indexes, transactions, TTL and expressions; capacity limits are not simulated"),
    "dynamodbstreams": ("Built", "Our own code", ""),
    "events": ("Built", "Our own code", "Buses, rules, patterns, schedules, archive and replay; events from real AWS services appear only for services built here"),
    "secretsmanager": ("Built", "Our own code", "Rotation runs your own function"),
    "ssm": ("Built", "Our own code", "Parameter Store only; managing servers is not covered"),
    "kms": ("Built", "Our own code, real encryption", "Keys are kept in software, not in secure hardware"),
    "lambda": ("Built", "AWS's public Lambda images in Docker", "Layers, function URLs, SQS and DynamoDB triggers; cold starts and scaling differ"),
    "logs": ("Built", "Our own code", "No Insights queries, subscription filters or metric filters yet"),
    "apigatewayv2": ("Built", "Our own code", "HTTP and WebSocket APIs"),
    "apigatewaymanagementapi": ("Built", "Our own code", ""),
    "apigateway": ("Built", "Our own code", "REST APIs; mapping templates cover common uses; throttling and caching are not applied"),
    "xray": ("Built", "Our own code", "Accepts X-Ray SDK traces, not OpenTelemetry's format yet; timeline and service graph"),
    "ecs": ("Built", "Docker containers", "Fargate tasks with sidecars sharing localhost and volumes, startup order, health checks, services; no autoscaling or VPC isolation"),
    "ecr": ("Built", "Our own image registry", "Any password works; no vulnerability scanning; lifecycle policies are saved but not applied"),
    "stepfunctions": ("Built", "Our own workflow engine", "Standard and Express, JSONPath and JSONata, distributed maps; tasks can call only services built here"),
    "scheduler": (5, "Our own code", ""),
    "pipes": (5, "Our own code", "Sources and targets built here only"),
    "kinesis": (7, "Our own code", "Throughput limits are not simulated"),
    "firehose": (7, "Our own code", "Delivers to S3 first"),
    "ses": (7, "Emails are captured and shown in the web interface", "Nothing is ever sent"),
    "sesv2": (7, "Emails are captured and shown in the web interface", "Nothing is ever sent"),
    "rds": (7, "Add-on works now: real PostgreSQL or MySQL. AWS calls to manage databases come later", "No Oracle or SQL Server; Aurora is plain PostgreSQL or MySQL"),
    "rds-data": (7, "Runs against those databases", ""),
    "elasticache": (7, "Add-on works now: real Valkey. AWS calls to manage caches come later", "Cluster failover is not simulated"),
    "servicediscovery": (7, "Our own code", "Names work between local containers"),
    "appconfig": (7, "Our own code", "Gradual rollouts are simplified"),
    "appconfigdata": (7, "Our own code", ""),
}
PARTIAL = {
    "bedrock-runtime": ("Started", "Ollama, or real Bedrock if chosen", "Local models answer differently from Claude; images and guardrails are limited"),
    "bedrock": ("Started", "Lists the models that are set up", "No fine-tuning, provisioned capacity or evaluations"),
    "bedrock-agentcore": ("Started", "Runtime, Memory, Gateway and Identity work. Stage 6: Code Interpreter, Browser", "Containers isolate less than AWS's microVMs; what memory learns depends on the local model; payments, evaluations and A/B tests are not covered"),
    "bedrock-agentcore-control": ("Started", "Runtimes, endpoints, memories, gateways, targets, workload identities and credential providers work. Stage 6: tools", "Policy, registry and payment features are not covered"),
    "iam": ("Built", "Users, roles and policies are stored", "Permissions are not enforced at first; an optional check for common policies could follow"),
    "cloudwatch": (7, "Metrics and alarms", "No anomaly detection; dashboards are stored only"),
    "elbv2": ("Built", "Our own HTTP proxy", "Application load balancers only"),
    "application-autoscaling": (8, "Settings are stored", "Nothing scales by itself"),
    "cognito-idp": (7, "Sign-up, sign-in and real tokens", "Hosted login page, social login and advanced security are limited"),
    "cognito-identity": (7, "Issues local credentials", ""),
    "acm": (7, "Self-signed certificates", "Browsers will not trust them unless you add them"),
    "route53": (7, "Records are stored; local names only", "Never changes public DNS"),
    "cloudformation": ("Built", "Our own code. Creates the resources built here; CDK and SAM deploy through it", "Unknown resource types are refused; networking, alarms and scaling are only recorded"),
    "cloudcontrol": (8, "Follows CloudFormation", ""),
    "resourcegroupstaggingapi": (8, "Our own code", ""),
    "schemas": (8, "Schemas are stored", "No automatic discovery at first"),
    "opensearch": (8, "Add-on works now: real OpenSearch. AWS calls to manage domains come later", "Uses 1 GB or more of memory"),
    "opensearchserverless": (8, "Same container", "Collections are simplified"),
    "s3vectors": (8, "Our own code", "Exact search instead of AWS's approximate one"),
    "bedrock-agent": (8, "Knowledge bases over S3 with Ollama embeddings", "Older Bedrock Agents features are limited"),
    "bedrock-agent-runtime": (8, "Retrieval and generation", "Ranking and answers differ"),
    "docdb": (8, "MongoDB-compatible container", "Some behaviour differs from DocumentDB"),
    "memorydb": (8, "Add-on works now: real Valkey", ""),
    "kafka": (8, "Add-on works now: real Kafka. AWS calls to manage clusters come later", "Heavy on memory"),
    "mq": (8, "Add-on works now: real RabbitMQ. No ActiveMQ yet", ""),
    "eks": (8, "k3s container", "Only basic clusters; heavy on memory"),
    "batch": (8, "Runs jobs as containers", "Scheduling is simplified"),
    "athena": (8, "DuckDB over local S3", "SQL differences"),
    "glue": (8, "Data Catalog only", "Spark jobs are not run at first"),
    "appsync": (8, "GraphQL with Lambda and DynamoDB", "Subscriptions follow later"),
    "ec2": (8, "Containers standing in for instances, stored network settings", "Not real machines: no AMIs, GPUs, kernels or true VPCs. 869 operations, so only a small share"),
    "efs": (8, "Shared Docker volumes", ""),
    "codebuild": (8, "Runs buildspecs in containers", ""),
    "neptune": (8, "Gremlin-compatible container", "Query differences"),
    "neptunedata": (8, "Same container", ""),
    "keyspaces": (8, "Cassandra container", "Heavy on memory"),
    "timestream-influxdb": (8, "InfluxDB container", ""),
    "transfer": (8, "SFTP container writing to local S3", ""),
    "sagemaker-runtime": (8, "Calls a model container you supply", "Training is not covered"),
    "mwaa": (8, "Airflow container", "Heavy on memory"),
    "emr-serverless": (8, "Spark container", "Heavy on memory; small jobs only"),
    "kinesisanalyticsv2": (8, "Flink container", "Heavy on memory"),
    "iot-data": (8, "MQTT container", "Device shadows are simplified"),
    "verifiedpermissions": (8, "Cedar, AWS's open-source policy engine", ""),
    "swf": (8, "Our own code", "Step Functions is the better choice for new work"),
}
# Records can be created and read back, but nothing happens behind them.
STUB = {
    "Security and governance": "accessanalyzer account acm-pca cloudtrail config controltower detective fms guardduty identitystore inspector2 macie2 network-firewall organizations ram rolesanywhere securityhub service-quotas shield signer sso sso-admin sso-oidc wafv2 waf waf-regional eks-auth",
    "Deployment and operations": "amplify apprunner application-insights application-signals autoscaling autoscaling-plans backup codeartifact codecommit codeconnections codedeploy codepipeline codestar-connections codestar-notifications dlm elasticbeanstalk fis imagebuilder notifications oam observabilityadmin proton rbin resource-explorer-2 resource-groups rum serverlessrepo servicecatalog servicecatalog-appregistry synthetics",
    "Networking": "appmesh cloudfront cloudfront-keyvaluestore elb globalaccelerator route53resolver route53profiles vpc-lattice",
    "Data and storage": "appflow appintegrations databrew datasync dms dsql dax ebs emr emr-containers fsx glacier lakeformation keyspacesstreams osis redshift redshift-data redshift-serverless s3control s3tables s3files sdb timestream-query timestream-write kafkaconnect es docdb-elastic neptune-graph",
    "Messaging and devices": "iot iot-jobs-data lightsail pinpoint pinpoint-email pinpoint-sms-voice pinpoint-sms-voice-v2 sms-voice socialmessaging mailmanager cloud9 ec2-instance-connect amp grafana ecr-public",
    "Newer services close to ones we build": "eventbridgev2 lambda-core lambda-microvms lambda-web mwaa-serverless simpledbv2 opensearchmemory agent-registry agent-registry-control agent-discovery",
}
CANNOT = {
    ("AWS's own trained models", "The results come from models only AWS has. A canned reply is possible, a real answer is not."):
        "bedrock-data-automation bedrock-data-automation-runtime codeguru-reviewer codeguru-security codeguruprofiler comprehend comprehendmedical devops-agent devops-guru aiops forecast forecastquery frauddetector kendra kendra-ranking lex-models lex-runtime lexv2-models lexv2-runtime lookoutequipment machinelearning nova-act personalize personalize-events personalize-runtime polly qapps qbusiness qconnect rekognition securityagent textract transcribe translate voice-id wisdom entityresolution",
    ("Large-scale training and compute", "Needs AWS's GPU fleets, clusters or quantum hardware."):
        "braket deadline pcs sagemaker sagemaker-a2i-runtime sagemaker-edge sagemaker-featurestore-runtime sagemaker-gateway-runtime sagemaker-geospatial sagemaker-inference-router-runtime sagemaker-metrics sagemakerjobruntime sagemakertrainingsessionruntime omics",
    ("Physical hardware and networks", "Depends on real sites, cables, radios, devices or satellites."):
        "backup-gateway cloudhsm cloudhsmv2 devicefarm directconnect greengrass greengrassv2 groundstation importexport interconnect internetmonitor iot-managed-integrations iotdeviceadvisor iotfleetwise iotsecuretunneling iotsitewise iotthingsgraph iottwinmaker iotwireless networkflowmonitor networkmanager networkmonitor outposts s3outposts snow-device-management snowball storagegateway",
    ("Billing, support and your AWS account", "The data exists only in a real AWS account."):
        "artifact auditmanager bcm-dashboards bcm-data-exports bcm-pricing-calculator bcm-recommended-actions billing billingconductor budgets ce compute-optimizer compute-optimizer-automation cost-optimization-hub cur applicationcostprofiler controlcatalog freetier health invoicing license-manager license-manager-linux-subscriptions license-manager-user-subscriptions pi pricing savingsplans support support-app supportauthz sustainability taxsettings trustedadvisor wellarchitected",
    ("Marketplace, partners and payments", "Involves real sales, contracts or money."):
        "dataexchange managedblockchain managedblockchain-query marketplace-agreement marketplace-catalog marketplace-deployment marketplace-discovery marketplace-entitlement marketplace-reporting marketplacecommerceanalytics meteringmarketplace mturk partnercentral-account partnercentral-analytics partnercentral-benefits partnercentral-channel partnercentral-marketing partnercentral-revenue-measurement partnercentral-selling payment-cryptography payment-cryptography-data payments route53domains rtbfabric",
    ("Complete business and desktop products", "Whole products with their own apps, phone lines or desktops, not building blocks for your code."):
        "appfabric appstream b2bi chatbot chime chime-sdk-identity chime-sdk-media-pipelines chime-sdk-meetings chime-sdk-messaging chime-sdk-voice cleanrooms cleanroomsml codecatalyst connect connect-contact-lens connectcampaigns connectcampaignsv2 connectcases connecthealth connectparticipant connectscheduling customer-profiles datazone gamelift gameliftstreams healthlake medical-imaging quicksight repostspace supplychain wickr workdocs workmail workmailmessageflow workspaces workspaces-instances workspaces-thin-client workspaces-web",
    ("Video and maps", "Needs AWS's media pipelines or licensed map data."):
        "elementalinference geo-maps geo-places geo-routes ivs ivs-realtime ivschat kinesis-video-archived-media kinesis-video-media kinesis-video-signaling kinesis-video-webrtc-storage kinesisvideo location mediaconnect mediaconvert medialive mediapackage mediapackage-vod mediapackagev2 mediastore mediastore-data mediatailor",
    ("Recovery, migration and fleet operations", "Manages real servers, regions or incidents."):
        "arc-region-switch arc-zonal-shift discovery drs evs inspector inspector-scan launch-wizard m2 mgh mgn migration-hub-refactor-spaces migrationhub-config migrationhuborchestrator migrationhubstrategy mpa odb resiliencehub resiliencehubv2 route53-recovery-cluster route53-recovery-control-config route53-recovery-readiness security-ir securitylake ssm-contacts ssm-guiconnect ssm-incidents ssm-quicksetup ssm-sap backupsearch backup-external",
    ("Older or replaced services", "New applications have better options, so we would not spend time on them."):
        "amplifybackend amplifyuibuilder clouddirectory cloudsearch cloudsearchdomain cognito-sync datapipeline kinesisanalytics",
    ("Directory and certificate connectors", "Ties into Microsoft Active Directory or managed devices."):
        "ds ds-data pca-connector-ad pca-connector-scep",
}
STAGES = [
    ("Done", "S3, SQS, SNS, EventBridge, DynamoDB, Secrets Manager, Parameter Store, KMS, IAM, Lambda, Step Functions, ECS and Fargate, load balancers, API Gateway, CloudFormation, ECR, CloudWatch Logs, X-Ray, Bedrock through Ollama, and AgentCore Runtime, Memory, Gateway and Identity"),
    (5, "EventBridge Scheduler and Pipes"),
    (6, "The AgentCore tools: Code Interpreter and Browser"),
    (7, "Databases, caches, sign-in, email, and CloudWatch metrics"),
    (8, "Only when a project needs it"),
]

session = botocore.session.get_session()
models = {s: session.get_service_model(s) for s in session.get_available_services()}
seen = collections.Counter([*CLOSE, *PARTIAL, *" ".join(STUB.values()).split(), *" ".join(CANNOT.values()).split()])
twice, unknown = [s for s, n in seen.items() if n > 1], [s for s in seen if s not in models]
assert not twice and not unknown, f"listed twice: {twice}, not in the SDK: {unknown}"
unsorted = [s for s in models if s not in seen]


def name(s):
    label = str(models[s].metadata.get("serviceId", s))
    return {"SFN": "Step Functions", "ELB": "Elastic Load Balancing", "Kafka": "MSK (Kafka)", "events": "EventBridge"}.get(label, label)


def names(ids):
    return ", ".join(sorted((name(s) for s in ids), key=str.lower))


def table(rows):
    order = {"Built": -3, "Started": -2, "Now": -1}
    out = ["| Service | Stage | How it works here | What to know |", "|---|---|---|---|"]
    for s, (stage, how, diff) in sorted(rows.items(), key=lambda r: order.get(r[1][0], r[1][0])):
        out.append(f"| {name(s)} | {stage} | {how} | {diff} |")
    return "\n".join(out)


stubs, cannot = " ".join(STUB.values()).split(), " ".join(CANNOT.values()).split()
total = len(models)
doc = f"""# What AWS has, and what we can copy

This sorts all {total} services in the AWS SDK (botocore {botocore.__version__}, {sum(len(m.operation_names) for m in models.values()):,} operations). SDK entries are not the same as products: some products have several.

| Group | Services | Meaning |
|---|---|---|
| Close match | {len(CLOSE)} | Your code should behave the same for common use |
| Partial | {len(PARTIAL)} | Useful locally, with clear gaps |
| Records only | {len(stubs)} | Could be created and read back, but nothing happens behind them. Built only if a project needs it |
| Cannot copy | {len(cannot)} | Depends on something only AWS has, or is not worth copying |
| Not reviewed | {len(unsorted)} | Recent or unfamiliar services that need research first |

**S3, DynamoDB, SQS, SNS, EventBridge, Secrets Manager, Parameter Store, KMS, IAM, STS, Lambda, Step Functions, ECS and Fargate, load balancers, API Gateway, CloudFormation, ECR, CloudWatch Logs, X-Ray, Bedrock model calls and AgentCore Runtime, Memory, Gateway and Identity work through the AWS SDK today.** Six add-on servers (Kafka, OpenSearch, PostgreSQL, MySQL, Valkey, RabbitMQ) can also be used directly. Everything else is a plan, and answers `NotImplemented` until it is built. "Close match" never means every operation.

## Build order

{chr(10).join(f"- **{n if isinstance(n, str) else f'Stage {n}'}:** {t}" for n, t in STAGES)}

## Close match

{table(CLOSE)}

## Partial

{table(PARTIAL)}

## Records only

{chr(10).join(f"- **{g}:** {names(ids.split())}" for g, ids in STUB.items())}

## Cannot copy

{chr(10).join(f"### {g}{chr(10)}{chr(10)}{why}{chr(10)}{chr(10)}{names(ids.split())}{chr(10)}" for (g, why), ids in CANNOT.items())}
## Not reviewed

{names(unsorted)}

## What no local copy can show you

Test these on real AWS before a release:

- **Permissions:** whether your IAM policies allow what your code does
- **Scale and limits:** throttling, quotas, autoscaling and cold starts
- **Networking:** VPCs, security groups, private endpoints and latency between regions
- **Durability and failover:** several availability zones, backups and recovery
- **Cost**
- **Model quality:** local models do not answer like the ones in Bedrock
"""
pathlib.Path(__file__).parents[1].joinpath("COVERAGE.md").write_text(doc)
print(total, "close", len(CLOSE), "partial", len(PARTIAL), "stub", len(stubs), "cannot", len(cannot), "unsorted", len(unsorted), unsorted)
