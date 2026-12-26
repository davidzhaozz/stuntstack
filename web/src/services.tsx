import type { ReactNode } from 'react'
import * as api from './api'
import { lastPart } from './ui'

export type Thing = { id: string; name: string }
export type Service = {
  id: string; name: string; group: string
  /** What it is for, in words someone new to AWS understands. */
  what: string
  /** Other words people search for. */
  also: string
  /** One of its things, and several. */
  one: string; many: string
  list: () => Promise<Thing[]>
  icon: ReactNode
  /** How the server names it in the list of calls. */
  calls: string[]
  python?: string; typescript?: string
}
const same = (names: string[]) => names.map(name => ({ id: name, name }))
const P = ({ d }: { d: string }) => <path d={d} />

export const services: Service[] = [
  { id: 'lambda', name: 'Lambda', group: 'Run code', what: 'Functions that run when called', also: 'function serverless', one: 'function', many: 'functions', calls: ['lambda', 'lambda-url'], icon: <P d="M7 5h2.5l6.2 14H18M11.2 9.5 7 19" />,
    list: async () => same((await api.listFunctions()).map(f => f.FunctionName)) },
  { id: 'states', name: 'Step Functions', group: 'Run code', what: 'Workflows made of steps', also: 'workflow state machine execution', one: 'workflow', many: 'workflows', calls: ['states'], icon: <P d="M9 4h6v4H9zM4 16h6v4H4zM14 16h6v4h-6zM12 8v4M7 16v-4h10v4" />,
    list: async () => same((await api.listMachines()).map(m => m.name)),
    python: `import boto3, json\n\nsfn = boto3.client("stepfunctions")\nsfn.create_state_machine(\n    name="hello",\n    roleArn="arn:aws:iam::000000000000:role/any",\n    definition=json.dumps({"StartAt": "Hi", "States": {"Hi": {"Type": "Pass", "End": True}}}),\n)`,
    typescript: `import { SFN } from '@aws-sdk/client-sfn'\n\nawait new SFN({}).createStateMachine({\n  name: 'hello',\n  roleArn: 'arn:aws:iam::000000000000:role/any',\n  definition: JSON.stringify({ StartAt: 'Hi', States: { Hi: { Type: 'Pass', End: true } } }),\n})` },
  { id: 'ecs', name: 'ECS and Fargate', group: 'Run code', what: 'Containers that keep running', also: 'container cluster task service sidecar docker', one: 'cluster', many: 'clusters', calls: ['ecs'], icon: <P d="M4 8l8-4 8 4v8l-8 4-8-4zM4 8l8 4 8-4M12 12v8" />,
    list: async () => same((await api.listClusters()).map(c => c.clusterName)) },
  { id: 'ecr', name: 'ECR', group: 'Run code', what: 'Container images you pushed', also: 'registry docker image repository', one: 'repository', many: 'repositories', calls: ['ecr'], icon: <P d="M4 4h7v7H4zM13 4h7v7h-7zM4 13h7v7H4zM13 13h7v7h-7z" />,
    list: async () => same((await api.listRepositories()).map(r => r.repositoryName)),
    python: `import boto3\n\necr = boto3.client("ecr")\necr.create_repository(repositoryName="shop")`,
    typescript: `import { ECR } from '@aws-sdk/client-ecr'\n\nawait new ECR({}).createRepository({ repositoryName: 'shop' })` },
  { id: 'apigateway', name: 'API Gateway', group: 'Run code', what: 'Web addresses for your code', also: 'rest http websocket route', one: 'API', many: 'APIs', calls: ['apigateway', 'execute-api'], icon: <P d="M8 7l-5 5 5 5M16 7l5 5-5 5M13.5 5l-3 14" />,
    list: async () => (await api.listApis()).map(a => ({ id: a.id, name: a.name })),
    python: `import boto3\n\napi = boto3.client("apigatewayv2")\napi.create_api(\n    Name="my-api",\n    ProtocolType="HTTP",\n    Target="arn:aws:lambda:us-east-1:000000000000:function:my-function",\n)`,
    typescript: `import { ApiGatewayV2 } from '@aws-sdk/client-apigatewayv2'\n\nawait new ApiGatewayV2({}).createApi({\n  Name: 'my-api',\n  ProtocolType: 'HTTP',\n  Target: 'arn:aws:lambda:us-east-1:000000000000:function:my-function',\n})` },
  { id: 'elb', name: 'Load balancers', group: 'Run code', what: 'Share traffic between containers', also: 'elb alb target group', one: 'load balancer', many: 'load balancers', calls: ['elb'], icon: <P d="M3 12h5M20 5h-5l-7 7 7 7h5M8 12h12" />,
    list: async () => same((await api.listBalancers()).map(b => b.name)),
    python: `import boto3\n\nelb = boto3.client("elbv2")\nelb.create_load_balancer(Name="web", Subnets=["subnet-1", "subnet-2"])`,
    typescript: `import { ElasticLoadBalancingV2 } from '@aws-sdk/client-elastic-load-balancing-v2'\n\nawait new ElasticLoadBalancingV2({}).createLoadBalancer({ Name: 'web', Subnets: ['subnet-1', 'subnet-2'] })` },

  { id: 's3', name: 'S3', group: 'Store data', what: 'Files, kept in buckets', also: 'bucket file object upload', one: 'bucket', many: 'buckets', calls: ['s3'], icon: <P d="M4 6h16l-2 14H6zM4.7 11h14.6" />,
    list: async () => same((await api.listBuckets()).map(b => b.name)),
    python: `import boto3\n\ns3 = boto3.client("s3")\ns3.create_bucket(Bucket="my-app-uploads")\ns3.put_object(Bucket="my-app-uploads", Key="hello.txt", Body=b"Hello")`,
    typescript: `import { S3 } from '@aws-sdk/client-s3'\n\nconst s3 = new S3({})\nawait s3.createBucket({ Bucket: 'my-app-uploads' })\nawait s3.putObject({ Bucket: 'my-app-uploads', Key: 'hello.txt', Body: 'Hello' })` },
  { id: 'dynamodb', name: 'DynamoDB', group: 'Store data', what: 'Tables of items, found by key', also: 'table database nosql item', one: 'table', many: 'tables', calls: ['dynamodb'], icon: <P d="M5 6c0-1.7 3.1-3 7-3s7 1.3 7 3-3.1 3-7 3-7-1.3-7-3zM5 6v12c0 1.7 3.1 3 7 3s7-1.3 7-3V6M5 12c0 1.7 3.1 3 7 3s7-1.3 7-3" />,
    list: async () => same(await api.listTables()),
    python: `import boto3\n\ntable = boto3.resource("dynamodb").create_table(\n    TableName="users",\n    KeySchema=[{"AttributeName": "id", "KeyType": "HASH"}],\n    AttributeDefinitions=[{"AttributeName": "id", "AttributeType": "S"}],\n    BillingMode="PAY_PER_REQUEST",\n)\ntable.wait_until_exists()\ntable.put_item(Item={"id": "ann", "city": "Oslo"})`,
    typescript: `import { DynamoDB } from '@aws-sdk/client-dynamodb'\n\nawait new DynamoDB({}).createTable({\n  TableName: 'users',\n  KeySchema: [{ AttributeName: 'id', KeyType: 'HASH' }],\n  AttributeDefinitions: [{ AttributeName: 'id', AttributeType: 'S' }],\n  BillingMode: 'PAY_PER_REQUEST',\n})` },

  { id: 'sqs', name: 'SQS', group: 'Send messages', what: 'Queues of work to do later', also: 'queue message dead-letter', one: 'queue', many: 'queues', calls: ['sqs'], icon: <P d="M3 8h4v8H3zM10 8h4v8h-4zM17 8h4v8h-4z" />,
    list: async () => same((await api.listQueueNames())),
    python: `import boto3\n\nsqs = boto3.client("sqs")\nurl = sqs.create_queue(QueueName="jobs")["QueueUrl"]\nsqs.send_message(QueueUrl=url, MessageBody="hello")`,
    typescript: `import { SQS } from '@aws-sdk/client-sqs'\n\nconst sqs = new SQS({})\nconst { QueueUrl } = await sqs.createQueue({ QueueName: 'jobs' })\nawait sqs.sendMessage({ QueueUrl, MessageBody: 'hello' })` },
  { id: 'sns', name: 'SNS', group: 'Send messages', what: 'One message to many receivers', also: 'topic subscription publish notification', one: 'topic', many: 'topics', calls: ['sns'], icon: <P d="M4 10v4h3l6 4V6l-6 4zM16.5 9a4.2 4.2 0 0 1 0 6M19 6.5a8 8 0 0 1 0 11" />,
    list: async () => same((await api.listTopics()).map(lastPart)),
    python: `import boto3\n\nsns = boto3.client("sns")\narn = sns.create_topic(Name="alerts")["TopicArn"]\nsns.publish(TopicArn=arn, Message="hello")`,
    typescript: `import { SNS } from '@aws-sdk/client-sns'\n\nconst sns = new SNS({})\nconst { TopicArn } = await sns.createTopic({ Name: 'alerts' })\nawait sns.publish({ TopicArn, Message: 'hello' })` },
  { id: 'events', name: 'EventBridge', group: 'Send messages', what: 'Rules and schedules that react to events', also: 'event bus rule cron schedule', one: 'bus', many: 'buses', calls: ['events'], icon: <P d="M13 3 5 13h6l-1 8 8-10h-6z" />,
    list: async () => same((await api.listBuses()).map(b => b.Name)) },

  { id: 'bedrock', name: 'Bedrock', group: 'AI', what: 'Ask AI models, and see the calls', also: 'model llm chat claude ollama', one: 'call', many: 'calls', calls: ['bedrock'], icon: <P d="M4 5h16v11h-9l-5 4v-4H4zM8 9h8M8 12h5" />, list: async () => [] },
  { id: 'agentcore', name: 'AgentCore Runtime', group: 'AI', what: 'Run your agents in containers', also: 'agent session invoke', one: 'agent', many: 'agents', calls: ['agentcore'], icon: <P d="M5 9h14v10H5zM12 9V5M9.5 13v2M14.5 13v2" />,
    list: async () => (await api.listRuntimes()).map(r => ({ id: r.agentRuntimeId, name: r.agentRuntimeName })) },
  { id: 'memory', name: 'AgentCore Memory', group: 'AI', what: 'What agents remember about users', also: 'conversation event record', one: 'memory', many: 'memories', calls: [], icon: <P d="M6 3h12v18l-6-4.5L6 21z" />,
    list: async () => (await api.listMemories()).map(m => ({ id: m.id, name: m.id.slice(0, -11) })),
    python: `import boto3\n\nagentcore = boto3.client("bedrock-agentcore-control")\nagentcore.create_memory(name="helper", eventExpiryDuration=90)`,
    typescript: `import { BedrockAgentCoreControl } from '@aws-sdk/client-bedrock-agentcore-control'\n\nawait new BedrockAgentCoreControl({}).createMemory({ name: 'helper', eventExpiryDuration: 90 })` },
  { id: 'gateways', name: 'AgentCore Gateway', group: 'AI', what: 'Give agents tools to use', also: 'mcp tool target', one: 'gateway', many: 'gateways', calls: ['gateway'], icon: <P d="M9 3v5M15 3v5M6 8h12v3a6 6 0 0 1-12 0zM12 17v4" />,
    list: async () => (await api.listGateways()).map(g => ({ id: g.gatewayId, name: g.name })) },
  { id: 'identity', name: 'AgentCore Identity', group: 'AI', what: 'Keys and sign-ins agents may use', also: 'oauth api key credential provider workload', one: 'provider', many: 'providers', calls: [], icon: <P d="M3 6h18v12H3zM8.5 12.3a1.8 1.8 0 1 0 0-3.6 1.8 1.8 0 0 0 0 3.6zM5.5 15.6c.7-1.7 5.3-1.7 6 0M14.5 10.5h4M14.5 13.5h4" />,
    list: async () => (await api.listProviders()).map(p => ({ id: '', name: p.name })) },

  { id: 'secrets', name: 'Secrets Manager', group: 'Settings and access', what: 'Passwords and keys, kept safe', also: 'secret password', one: 'secret', many: 'secrets', calls: ['secrets'], icon: <P d="M6 11h12v9H6zM8.5 11V8a3.5 3.5 0 0 1 7 0v3" />,
    list: async () => same((await api.listSecrets()).map(s => s.Name)),
    python: `import boto3\n\nsecrets = boto3.client("secretsmanager")\nsecrets.create_secret(Name="my-app/database", SecretString="hunter2")\nprint(secrets.get_secret_value(SecretId="my-app/database")["SecretString"])`,
    typescript: `import { SecretsManager } from '@aws-sdk/client-secrets-manager'\n\nconst secrets = new SecretsManager({})\nawait secrets.createSecret({ Name: 'my-app/database', SecretString: 'hunter2' })\nconsole.log((await secrets.getSecretValue({ SecretId: 'my-app/database' })).SecretString)` },
  { id: 'parameters', name: 'Parameter Store', group: 'Settings and access', what: 'Settings your code reads', also: 'ssm config parameter', one: 'parameter', many: 'parameters', calls: ['ssm'], icon: <P d="M4 7h8M17 7h3M4 17h3M12 17h8M14.5 4.5v5M9.5 14.5v5" />,
    list: async () => same((await api.listParameters()).map(p => p.Name)),
    python: `import boto3\n\nssm = boto3.client("ssm")\nssm.put_parameter(Name="/my-app/api-url", Value="http://localhost:3000", Type="String")\nprint(ssm.get_parameter(Name="/my-app/api-url")["Parameter"]["Value"])`,
    typescript: `import { SSM } from '@aws-sdk/client-ssm'\n\nconst ssm = new SSM({})\nawait ssm.putParameter({ Name: '/my-app/api-url', Value: 'http://localhost:3000', Type: 'String' })\nconsole.log((await ssm.getParameter({ Name: '/my-app/api-url' })).Parameter?.Value)` },
  { id: 'kms', name: 'KMS', group: 'Settings and access', what: 'Keys to encrypt and sign with', also: 'encrypt decrypt sign key', one: 'key', many: 'keys', calls: ['kms'], icon: <P d="M8 16a4 4 0 1 1 3.8-5.3L20 11v3h-2.5v2.5h-3V14h-3A4 4 0 0 1 8 16z" />,
    list: async () => (await api.listKeys()).map(k => ({ id: k.KeyId, name: k.aliases[0]?.replace('alias/', '') ?? k.KeyId })),
    python: `import boto3\n\nkms = boto3.client("kms")\nkey = kms.create_key()["KeyMetadata"]["KeyId"]\nkms.create_alias(AliasName="alias/my-app", TargetKeyId=key)\nprint(kms.encrypt(KeyId="alias/my-app", Plaintext=b"hello")["CiphertextBlob"])`,
    typescript: `import { KMS } from '@aws-sdk/client-kms'\n\nconst kms = new KMS({})\nconst { KeyMetadata } = await kms.createKey({})\nawait kms.createAlias({ AliasName: 'alias/my-app', TargetKeyId: KeyMetadata!.KeyId })` },
  { id: 'cloudformation', name: 'CloudFormation', group: 'Settings and access', what: 'Many resources from one template', also: 'stack template cdk sam deploy infrastructure', one: 'stack', many: 'stacks', calls: ['cloudformation'], icon: <P d="M12 3v5M5 16v-4h14v4M12 8v4M9 3h6v5H9zM2 16h6v5H2zM16 16h6v5h-6zM9 16h6v5H9zM12 12v4" />,
    list: async () => same((await api.listStacks()).map(s => s.StackName)),
    python: `import boto3, json\n\ncfn = boto3.client("cloudformation")\ncfn.create_stack(\n    StackName="my-stack",\n    TemplateBody=json.dumps({"Resources": {"Jobs": {"Type": "AWS::SQS::Queue"}}}),\n)\ncfn.get_waiter("stack_create_complete").wait(StackName="my-stack")`,
    typescript: `import { CloudFormation } from '@aws-sdk/client-cloudformation'\n\nawait new CloudFormation({}).createStack({\n  StackName: 'my-stack',\n  TemplateBody: JSON.stringify({ Resources: { Jobs: { Type: 'AWS::SQS::Queue' } } }),\n})` },
  { id: 'iam', name: 'IAM', group: 'Settings and access', what: 'Roles and users. Saved, but not enforced', also: 'role user policy permission sts access', one: 'role, user or policy', many: 'roles, users and policies', calls: ['iam', 'sts'], icon: <P d="M12 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8zM4 21c0-4 3.6-7 8-7s8 3 8 7" />,
    list: async () => (await api.listIdentities()).map(i => ({ id: i.arn, name: i.name })) },

  { id: 'logs', name: 'CloudWatch Logs', group: 'Watch', what: 'What your code printed', also: 'log group print output', one: 'log group', many: 'log groups', calls: ['logs'], icon: <P d="M5 5h14M5 10h14M5 15h9M5 20h6" />,
    list: async () => same((await api.listLogGroups()).map(g => g.logGroupName)) },
  { id: 'xray', name: 'X-Ray', group: 'Watch', what: 'Where the time went in a request', also: 'trace timing slow segment', one: 'trace', many: 'traces', calls: ['xray'], icon: <P d="M4 6h10M8 12h9M12 18h8" />,
    list: async () => (await api.listTraces('')).map(t => ({ id: t.Id, name: t.Http?.HttpURL ? `${t.Http.HttpMethod ?? ''} ${t.Http.HttpURL}` : t.Id })) },
]
export const groups = [...new Set(services.map(s => s.group))]
export const service = (id: string) => services.find(s => s.id === id)
export const serviceOfCall = (name: string) => services.find(s => s.calls.includes(name))

export const Icon = ({ s, big }: { s: Service; big?: boolean }) => (
  <span className={`mark${big ? ' big' : ''}`} data-group={s.group}><svg viewBox="0 0 24 24" aria-hidden="true">{s.icon}</svg></span>
)
