import { StrictMode, useEffect, useState } from 'react'
import { createRoot } from 'react-dom/client'
import * as api from './api'
import { Addons } from './Addons'
import { AgentCore } from './AgentCore'
import { Bedrock } from './Bedrock'
import { Dynamo } from './Dynamo'
import { Ecs } from './Ecs'
import { Elb } from './Elb'
import { Sfn } from './Sfn'
import { Events } from './Events'
import { Sns } from './Sns'
import { Sqs } from './Sqs'
import { Gateway } from './Gateway'
import { Lambda } from './Lambda'
import { Logs } from './Logs'
import { Xray } from './Xray'
import { Iam } from './Iam'
import { Identity } from './Identity'
import { Kms } from './Kms'
import { Parameters, Secrets } from './Secrets'
import { Memory } from './Memory'
import { Models } from './Models'
import { S3 } from './S3'
import { Tools } from './Tools'
import { Copy, Link, message } from './ui'
import './style.css'

function Connect() {
  const url = location.origin.replace('localhost', '127.0.0.1')
  const env = `export AWS_ENDPOINT_URL=${url}\nexport AWS_REGION=us-east-1 AWS_DEFAULT_REGION=us-east-1\nexport AWS_ACCESS_KEY_ID=test\nexport AWS_SECRET_ACCESS_KEY=test`
  const samples = [
    ['Set once in your terminal or .env', env],
    ['Python', `import boto3\n\ns3 = boto3.client("s3")\nprint(s3.list_buckets()["Buckets"])`],
    ['TypeScript', `import { ListBucketsCommand, S3Client } from '@aws-sdk/client-s3'\n\nconst s3 = new S3Client({})\nconsole.log((await s3.send(new ListBucketsCommand({}))).Buckets)`],
  ]
  return (
    <div className="page">
      <h1>Connect your application</h1>
      <p className="lede">Your code stays as you would write it for AWS. These settings send it here instead.</p>
      {samples.map(([title, code]) => (
        <section className="sample" key={title}><header><h2>{title}</h2><Copy text={code} /></header><pre>{code}</pre></section>
      ))}
    </div>
  )
}

function App() {
  const [path, setPath] = useState(location.pathname)
  const [settings, setSettings] = useState<api.Settings | null>(null)
  const [error, setError] = useState('')
  useEffect(() => {
    const move = () => setPath(location.pathname)
    addEventListener('popstate', move)
    api.getSettings().then(setSettings, e => setError(message(e)))
    return () => removeEventListener('popstate', move)
  }, [])
  const [page = '', raw = ''] = path.replace(/^\/_console\/?/, '').split('/')
  const arg = decodeURIComponent(raw)
  const current = (p: string) => (page === p ? 'page' as const : undefined)
  const cloud = settings?.provider === 'bedrock'
  return (
    <>
      <nav className="side" aria-label="Services">
        <Link to="" className="brand">Homecloud</Link>
        <Link to="models" className={`where${cloud ? ' cloud' : ''}`}>
          <strong>{cloud ? 'Models use AWS' : 'Everything is local'}</strong>
          <span>{cloud ? 'Model calls are set to go to Bedrock and cost money. All else stays here.' : 'Nothing here reaches AWS.'}</span>
        </Link>
        <Link to="" aria-current={current('')}>Connect</Link>
        <Link to="models" aria-current={current('models')}>Models</Link>
        <Link to="addons" aria-current={current('addons')}>Add-ons</Link>
        <Link to="lambda" aria-current={current('lambda')}>Lambda</Link>
        <Link to="states" aria-current={current('states')}>Step Functions</Link>
        <Link to="ecs" aria-current={current('ecs')}>ECS and Fargate</Link>
        <Link to="elb" aria-current={current('elb')}>Load balancers</Link>
        <Link to="apigateway" aria-current={current('apigateway')}>API Gateway</Link>
        <Link to="logs" aria-current={current('logs')}>CloudWatch Logs</Link>
        <Link to="xray" aria-current={current('xray')}>X-Ray</Link>
        <Link to="s3" aria-current={current('s3')}>S3</Link>
        <Link to="dynamodb" aria-current={current('dynamodb')}>DynamoDB</Link>
        <Link to="sqs" aria-current={current('sqs')}>SQS</Link>
        <Link to="sns" aria-current={current('sns')}>SNS</Link>
        <Link to="events" aria-current={current('events')}>EventBridge</Link>
        <Link to="secrets" aria-current={current('secrets')}>Secrets Manager</Link>
        <Link to="parameters" aria-current={current('parameters')}>Parameter Store</Link>
        <Link to="kms" aria-current={current('kms')}>KMS</Link>
        <Link to="iam" aria-current={current('iam')}>IAM</Link>
        <Link to="bedrock" aria-current={current('bedrock')}>Bedrock</Link>
        <Link to="agentcore" aria-current={current('agentcore')}>AgentCore Runtime</Link>
        <Link to="memory" aria-current={current('memory')}>AgentCore Memory</Link>
        <Link to="gateways" aria-current={current('gateways')}>AgentCore Gateway</Link>
        <Link to="identity" aria-current={current('identity')}>AgentCore Identity</Link>
      </nav>
      <main>
        {error && <p className="error pad" role="alert">{error}</p>}
        {page === '' && <Connect />}
        {page === 'addons' && <Addons />}
        {page === 'lambda' && <Lambda name={arg} />}
        {page === 'ecs' && <Ecs name={arg} />}
        {page === 'states' && <Sfn name={arg} />}
        {page === 'elb' && <Elb name={arg} />}
        {page === 'apigateway' && <Gateway id={arg} />}
        {page === 'logs' && <Logs name={arg} />}
        {page === 'xray' && <Xray id={arg} />}
        {page === 's3' && <S3 bucket={arg} />}
        {page === 'bedrock' && settings && <Bedrock settings={settings} />}
        {page === 'sqs' && <Sqs name={arg} />}
        {page === 'dynamodb' && <Dynamo name={arg} />}
        {page === 'secrets' && <Secrets name={arg} />}
        {page === 'parameters' && <Parameters name={arg} />}
        {page === 'kms' && <Kms id={arg} />}
        {page === 'iam' && <Iam arn={arg} />}
        {page === 'sns' && <Sns name={arg} />}
        {page === 'events' && <Events name={arg} />}
        {page === 'agentcore' && <AgentCore id={arg} />}
        {page === 'memory' && <Memory id={arg} />}
        {page === 'gateways' && <Tools id={arg} />}
        {page === 'identity' && <Identity />}
        {page === 'models' && settings && <Models settings={settings} onSaved={setSettings} />}
        {!['', 's3', 'models', 'addons', 'bedrock', 'agentcore', 'sqs', 'sns', 'events', 'dynamodb', 'secrets', 'parameters', 'kms', 'iam', 'lambda', 'apigateway', 'logs', 'xray', 'ecs', 'elb', 'states', 'memory', 'gateways', 'identity'].includes(page) && <div className="page"><h1>Page not found</h1><p><Link to="">Go to Connect</Link></p></div>}
      </main>
    </>
  )
}

createRoot(document.getElementById('root')!).render(<StrictMode><App /></StrictMode>)
