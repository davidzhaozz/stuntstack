# What AWS has, and what we can copy

This sorts all 459 services in the AWS SDK (botocore 1.45.8, 20,956 operations). SDK entries are not the same as products: some products have several.

| Group | Services | Meaning |
|---|---|---|
| Close match | 31 | Your code should behave the same for common use |
| Partial | 45 | Useful locally, with clear gaps |
| Records only | 118 | Could be created and read back, but nothing happens behind them. Built only if a project needs it |
| Cannot copy | 237 | Depends on something only AWS has, or is not worth copying |
| Not reviewed | 28 | Recent or unfamiliar services that need research first |

**S3, DynamoDB, SQS, SNS, EventBridge, Secrets Manager, Parameter Store, KMS, IAM, STS, Lambda, Step Functions, ECS and Fargate, load balancers, API Gateway, CloudFormation, ECR, CloudWatch Logs, X-Ray, Bedrock model calls and AgentCore Runtime, Memory, Gateway and Identity work through the AWS SDK today.** Six add-on servers (Kafka, OpenSearch, PostgreSQL, MySQL, Valkey, RabbitMQ) can also be used directly. Everything else is a plan, and answers `NotImplemented` until it is built. "Close match" never means every operation.

## Build order

- **Done:** S3, SQS, SNS, EventBridge, DynamoDB, Secrets Manager, Parameter Store, KMS, IAM, Lambda, Step Functions, ECS and Fargate, load balancers, API Gateway, CloudFormation, ECR, CloudWatch Logs, X-Ray, Bedrock through Ollama, and AgentCore Runtime, Memory, Gateway and Identity
- **Stage 5:** EventBridge Scheduler and Pipes
- **Stage 6:** The AgentCore tools: Code Interpreter and Browser
- **Stage 7:** Databases, caches, sign-in, email, and CloudWatch metrics
- **Stage 8:** Only when a project needs it

## Close match

| Service | Stage | How it works here | What to know |
|---|---|---|---|
| S3 | Built | Our own code, files on disk | Policies, CORS and lifecycle are saved but not enforced; no ACLs or Object Lock yet |
| STS | Built | Our own code | Roles must exist here to be assumed; trust policies and expiry are not enforced |
| SQS | Built | Our own code | Standard, FIFO, dead-letter queues, delays |
| SNS | Built | Our own code | Delivers to SQS, Lambda and HTTP; SMS and email are captured, not sent |
| DynamoDB | Built | Our own code | Indexes, transactions, TTL and expressions; capacity limits are not simulated |
| DynamoDB Streams | Built | Our own code |  |
| EventBridge | Built | Our own code | Buses, rules, patterns, schedules, archive and replay; events from real AWS services appear only for services built here |
| Secrets Manager | Built | Our own code | Rotation runs your own function |
| SSM | Built | Our own code | Parameter Store only; managing servers is not covered |
| KMS | Built | Our own code, real encryption | Keys are kept in software, not in secure hardware |
| Lambda | Built | AWS's public Lambda images in Docker | Layers, function URLs, SQS and DynamoDB triggers; cold starts and scaling differ |
| CloudWatch Logs | Built | Our own code | No Insights queries, subscription filters or metric filters yet |
| ApiGatewayV2 | Built | Our own code | HTTP and WebSocket APIs |
| ApiGatewayManagementApi | Built | Our own code |  |
| API Gateway | Built | Our own code | REST APIs; mapping templates cover common uses; throttling and caching are not applied |
| XRay | Built | Our own code | Accepts X-Ray SDK traces, not OpenTelemetry's format yet; timeline and service graph |
| ECS | Built | Docker containers | Fargate tasks with sidecars sharing localhost and volumes, startup order, health checks, services; no autoscaling or VPC isolation |
| ECR | Built | Our own image registry | Any password works; no vulnerability scanning; lifecycle policies are saved but not applied |
| Step Functions | Built | Our own workflow engine | Standard and Express, JSONPath and JSONata, distributed maps; tasks can call only services built here |
| Scheduler | 5 | Our own code |  |
| Pipes | 5 | Our own code | Sources and targets built here only |
| Kinesis | 7 | Our own code | Throughput limits are not simulated |
| Firehose | 7 | Our own code | Delivers to S3 first |
| SES | 7 | Emails are captured and shown in the web interface | Nothing is ever sent |
| SESv2 | 7 | Emails are captured and shown in the web interface | Nothing is ever sent |
| RDS | 7 | Add-on works now: real PostgreSQL or MySQL. AWS calls to manage databases come later | No Oracle or SQL Server; Aurora is plain PostgreSQL or MySQL |
| RDS Data | 7 | Runs against those databases |  |
| ElastiCache | 7 | Add-on works now: real Valkey. AWS calls to manage caches come later | Cluster failover is not simulated |
| ServiceDiscovery | 7 | Our own code | Names work between local containers |
| AppConfig | 7 | Our own code | Gradual rollouts are simplified |
| AppConfigData | 7 | Our own code |  |

## Partial

| Service | Stage | How it works here | What to know |
|---|---|---|---|
| IAM | Built | Users, roles and policies are stored | Permissions are not enforced at first; an optional check for common policies could follow |
| Elastic Load Balancing v2 | Built | Our own HTTP proxy | Application load balancers only |
| CloudFormation | Built | Our own code. Creates the resources built here; CDK and SAM deploy through it | Unknown resource types are refused; networking, alarms and scaling are only recorded |
| Bedrock Runtime | Started | Ollama, or real Bedrock if chosen | Local models answer differently from Claude; images and guardrails are limited |
| Bedrock | Started | Lists the models that are set up | No fine-tuning, provisioned capacity or evaluations |
| Bedrock AgentCore | Started | Runtime, Memory, Gateway and Identity work. Stage 6: Code Interpreter, Browser | Containers isolate less than AWS's microVMs; what memory learns depends on the local model; payments, evaluations and A/B tests are not covered |
| Bedrock AgentCore Control | Started | Runtimes, endpoints, memories, gateways, targets, workload identities and credential providers work. Stage 6: tools | Policy, registry and payment features are not covered |
| CloudWatch | 7 | Metrics and alarms | No anomaly detection; dashboards are stored only |
| Cognito Identity Provider | 7 | Sign-up, sign-in and real tokens | Hosted login page, social login and advanced security are limited |
| Cognito Identity | 7 | Issues local credentials |  |
| ACM | 7 | Self-signed certificates | Browsers will not trust them unless you add them |
| Route 53 | 7 | Records are stored; local names only | Never changes public DNS |
| Application Auto Scaling | 8 | Settings are stored | Nothing scales by itself |
| CloudControl | 8 | Follows CloudFormation |  |
| Resource Groups Tagging API | 8 | Our own code |  |
| schemas | 8 | Schemas are stored | No automatic discovery at first |
| OpenSearch | 8 | Add-on works now: real OpenSearch. AWS calls to manage domains come later | Uses 1 GB or more of memory |
| OpenSearchServerless | 8 | Same container | Collections are simplified |
| S3Vectors | 8 | Our own code | Exact search instead of AWS's approximate one |
| Bedrock Agent | 8 | Knowledge bases over S3 with Ollama embeddings | Older Bedrock Agents features are limited |
| Bedrock Agent Runtime | 8 | Retrieval and generation | Ranking and answers differ |
| DocDB | 8 | MongoDB-compatible container | Some behaviour differs from DocumentDB |
| MemoryDB | 8 | Add-on works now: real Valkey |  |
| MSK (Kafka) | 8 | Add-on works now: real Kafka. AWS calls to manage clusters come later | Heavy on memory |
| mq | 8 | Add-on works now: real RabbitMQ. No ActiveMQ yet |  |
| EKS | 8 | k3s container | Only basic clusters; heavy on memory |
| Batch | 8 | Runs jobs as containers | Scheduling is simplified |
| Athena | 8 | DuckDB over local S3 | SQL differences |
| Glue | 8 | Data Catalog only | Spark jobs are not run at first |
| AppSync | 8 | GraphQL with Lambda and DynamoDB | Subscriptions follow later |
| EC2 | 8 | Containers standing in for instances, stored network settings | Not real machines: no AMIs, GPUs, kernels or true VPCs. 869 operations, so only a small share |
| EFS | 8 | Shared Docker volumes |  |
| CodeBuild | 8 | Runs buildspecs in containers |  |
| Neptune | 8 | Gremlin-compatible container | Query differences |
| neptunedata | 8 | Same container |  |
| Keyspaces | 8 | Cassandra container | Heavy on memory |
| Timestream InfluxDB | 8 | InfluxDB container |  |
| Transfer | 8 | SFTP container writing to local S3 |  |
| SageMaker Runtime | 8 | Calls a model container you supply | Training is not covered |
| MWAA | 8 | Airflow container | Heavy on memory |
| EMR Serverless | 8 | Spark container | Heavy on memory; small jobs only |
| Kinesis Analytics V2 | 8 | Flink container | Heavy on memory |
| IoT Data Plane | 8 | MQTT container | Device shadows are simplified |
| VerifiedPermissions | 8 | Cedar, AWS's open-source policy engine |  |
| SWF | 8 | Our own code | Step Functions is the better choice for new work |

## Records only

- **Security and governance:** AccessAnalyzer, Account, ACM PCA, CloudTrail, Config Service, ControlTower, Detective, EKS Auth, FMS, GuardDuty, identitystore, Inspector2, Macie2, Network Firewall, Organizations, RAM, RolesAnywhere, SecurityHub, Service Quotas, Shield, signer, SSO, SSO Admin, SSO OIDC, WAF, WAF Regional, WAFV2
- **Deployment and operations:** Amplify, Application Insights, Application Signals, AppRunner, Auto Scaling, Auto Scaling Plans, Backup, codeartifact, CodeCommit, CodeConnections, CodeDeploy, CodePipeline, CodeStar connections, codestar notifications, DLM, Elastic Beanstalk, fis, imagebuilder, Notifications, OAM, ObservabilityAdmin, Proton, rbin, Resource Explorer 2, Resource Groups, RUM, ServerlessApplicationRepository, Service Catalog, Service Catalog AppRegistry, synthetics
- **Networking:** App Mesh, CloudFront, CloudFront KeyValueStore, Elastic Load Balancing, Global Accelerator, Route53Profiles, Route53Resolver, VPC Lattice
- **Data and storage:** Appflow, AppIntegrations, Database Migration Service, DataBrew, DataSync, DAX, DocDB Elastic, DSQL, EBS, Elasticsearch Service, EMR, EMR containers, FSx, Glacier, KafkaConnect, KeyspacesStreams, LakeFormation, Neptune Graph, OSIS, Redshift, Redshift Data, Redshift Serverless, S3 Control, S3Files, S3Tables, SimpleDB, Timestream Query, Timestream Write
- **Messaging and devices:** amp, Cloud9, EC2 Instance Connect, ECR PUBLIC, grafana, IoT, IoT Jobs Data Plane, Lightsail, MailManager, Pinpoint, Pinpoint Email, Pinpoint SMS Voice, Pinpoint SMS Voice, Pinpoint SMS Voice V2, SocialMessaging
- **Newer services close to ones we build:** Agent Discovery, Agent Registry, Agent Registry Control, EventBridgeV2, Lambda Core, Lambda Microvms, Lambda Web, MWAA Serverless, OpenSearchMemory, SimpleDBv2

## Cannot copy

### AWS's own trained models

The results come from models only AWS has. A canned reply is possible, a real answer is not.

AIOps, Bedrock Data Automation, Bedrock Data Automation Runtime, CodeGuru Reviewer, CodeGuru Security, CodeGuruProfiler, Comprehend, ComprehendMedical, DevOps Agent, DevOps Guru, EntityResolution, forecast, forecastquery, FraudDetector, kendra, Kendra Ranking, Lex Model Building Service, Lex Models V2, Lex Runtime Service, Lex Runtime V2, LookoutEquipment, Machine Learning, Nova Act, Personalize, Personalize Events, Personalize Runtime, Polly, QApps, QBusiness, QConnect, Rekognition, SecurityAgent, Textract, Transcribe, Translate, Voice ID, Wisdom

### Large-scale training and compute

Needs AWS's GPU fleets, clusters or quantum hardware.

Braket, deadline, Omics, PCS, SageMaker, SageMaker A2I Runtime, Sagemaker Edge, SageMaker FeatureStore Runtime, SageMaker Gateway Runtime, SageMaker Geospatial, SageMaker Inference Router Runtime, SageMaker Metrics, SagemakerJobRuntime, SageMakerTrainingSessionRuntime

### Physical hardware and networks

Depends on real sites, cables, radios, devices or satellites.

Backup Gateway, CloudHSM, CloudHSM V2, Device Farm, Direct Connect, Greengrass, GreengrassV2, GroundStation, ImportExport, Interconnect, InternetMonitor, IoT Managed Integrations, IoT Wireless, IotDeviceAdvisor, IoTFleetWise, IoTSecureTunneling, IoTSiteWise, IoTThingsGraph, IoTTwinMaker, NetworkFlowMonitor, NetworkManager, NetworkMonitor, Outposts, S3Outposts, Snow Device Management, Snowball, Storage Gateway

### Billing, support and your AWS account

The data exists only in a real AWS account.

ApplicationCostProfiler, Artifact, AuditManager, BCM Dashboards, BCM Data Exports, BCM Pricing Calculator, BCM Recommended Actions, Billing, billingconductor, Budgets, Compute Optimizer, Compute Optimizer Automation, ControlCatalog, Cost and Usage Report Service, Cost Explorer, Cost Optimization Hub, FreeTier, Health, Invoicing, License Manager, License Manager Linux Subscriptions, License Manager User Subscriptions, PI, Pricing, savingsplans, Support, Support App, SupportAuthZ, Sustainability, TaxSettings, TrustedAdvisor, WellArchitected

### Marketplace, partners and payments

Involves real sales, contracts or money.

DataExchange, ManagedBlockchain, ManagedBlockchain Query, Marketplace Agreement, Marketplace Catalog, Marketplace Commerce Analytics, Marketplace Deployment, Marketplace Discovery, Marketplace Entitlement Service, Marketplace Metering, Marketplace Reporting, MTurk, PartnerCentral Account, PartnerCentral Analytics, PartnerCentral Benefits, PartnerCentral Channel, PartnerCentral Marketing, PartnerCentral Revenue Measurement, PartnerCentral Selling, Payment Cryptography, Payment Cryptography Data, Payments, Route 53 Domains, RTBFabric

### Complete business and desktop products

Whole products with their own apps, phone lines or desktops, not building blocks for your code.

AppFabric, AppStream, b2bi, chatbot, Chime, Chime SDK Identity, Chime SDK Media Pipelines, Chime SDK Meetings, Chime SDK Messaging, Chime SDK Voice, CleanRooms, CleanRoomsML, CodeCatalyst, Connect, Connect Contact Lens, ConnectCampaigns, ConnectCampaignsV2, ConnectCases, ConnectHealth, ConnectParticipant, ConnectScheduling, Customer Profiles, DataZone, GameLift, GameLiftStreams, HealthLake, Medical Imaging, QuickSight, repostspace, SupplyChain, Wickr, WorkDocs, WorkMail, WorkMailMessageFlow, WorkSpaces, Workspaces Instances, WorkSpaces Thin Client, WorkSpaces Web

### Video and maps

Needs AWS's media pipelines or licensed map data.

ElementalInference, Geo Maps, Geo Places, Geo Routes, ivs, IVS RealTime, ivschat, Kinesis Video, Kinesis Video Archived Media, Kinesis Video Media, Kinesis Video Signaling, Kinesis Video WebRTC Storage, Location, MediaConnect, MediaConvert, MediaLive, MediaPackage, MediaPackage Vod, MediaPackageV2, MediaStore, MediaStore Data, MediaTailor

### Recovery, migration and fleet operations

Manages real servers, regions or incidents.

Application Discovery Service, ARC Region switch, ARC Zonal Shift, Backup External, BackupSearch, drs, evs, Inspector, Inspector Scan, Launch Wizard, m2, mgn, Migration Hub, Migration Hub Refactor Spaces, MigrationHub Config, MigrationHubOrchestrator, MigrationHubStrategy, MPA, odb, resiliencehub, resiliencehubv2, Route53 Recovery Cluster, Route53 Recovery Control Config, Route53 Recovery Readiness, Security IR, SecurityLake, SSM Contacts, SSM GuiConnect, SSM Incidents, SSM QuickSetup, Ssm Sap

### Older or replaced services

New applications have better options, so we would not spend time on them.

AmplifyBackend, AmplifyUIBuilder, CloudDirectory, CloudSearch, CloudSearch Domain, Cognito Sync, Data Pipeline, Kinesis Analytics

### Directory and certificate connectors

Ties into Microsoft Active Directory or managed devices.

Directory Service, Directory Service Data, Pca Connector Ad, Pca Connector Scep

## Not reviewed

Abuse Signal, Account Access, Account Access Runtime, AmplifyGen3, APIPortal, AppConfigCloudExtension, AppMonetization, Assurance, CloudExtensions, CloudTrail Data, CloudWatchOmni, CODA, CODA Access, Context, Continuum, CredentialBroker, CredentialBroker Control, ELB Proxy, EndUserMessaging, IAM Toolbox, Network Security Manager, NotificationsContacts, Pricing Plan Manager, Route53GlobalResolver, Signer Data, Signin, Startups, uxc

## What no local copy can show you

Test these on real AWS before a release:

- **Permissions:** whether your IAM policies allow what your code does
- **Scale and limits:** throttling, quotas, autoscaling and cold starts
- **Networking:** VPCs, security groups, private endpoints and latency between regions
- **Durability and failover:** several availability zones, backups and recovery
- **Cost**
- **Model quality:** local models do not answer like the ones in Bedrock
