// Functions, logs, APIs and traces through the TypeScript SDK.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { CreateEventSourceMappingCommand, CreateFunctionCommand, CreateFunctionUrlConfigCommand, InvokeCommand, InvokeWithResponseStreamCommand, LambdaClient, ResourceNotFoundException, waitUntilFunctionActiveV2 } from '@aws-sdk/client-lambda'
import { CloudWatchLogsClient, FilterLogEventsCommand } from '@aws-sdk/client-cloudwatch-logs'
import { ApiGatewayV2Client, CreateApiCommand, CreateIntegrationCommand, CreateRouteCommand, CreateStageCommand } from '@aws-sdk/client-apigatewayv2'
import { APIGatewayClient, CreateDeploymentCommand, CreateRestApiCommand, PutIntegrationCommand, PutMethodCommand } from '@aws-sdk/client-api-gateway'
import { ApiGatewayManagementApiClient, GoneException, PostToConnectionCommand } from '@aws-sdk/client-apigatewaymanagementapi'
import { BatchGetTracesCommand, GetTraceSummariesCommand, XRayClient } from '@aws-sdk/client-xray'
import { CreateQueueCommand, ReceiveMessageCommand, SendMessageCommand, SQSClient } from '@aws-sdk/client-sqs'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/stuntstack', import.meta.url).pathname
const skip = spawnSync('docker', ['info']).status !== 0 && 'needs Docker'
const data = mkdtempSync(join(tmpdir(), 'stuntstack-fn-'))
let proc, options, endpoint, lambda
before(async () => {
  proc = spawn(BIN, ['--port', '0', '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
  endpoint = await new Promise(r => proc.stdout.on('data', d => { const m = `${d}`.match(/http:\/\/[\d.:]+/); if (m) r(m[0]) }))
  options = { endpoint, region: 'us-east-1', credentials: { accessKeyId: 'test', secretAccessKey: 'test' } }
  lambda = new LambdaClient(options)
})
after(async () => { await new Promise(r => { proc.on('exit', r); proc.kill() }); rmSync(data, { recursive: true }) })

async function make(FunctionName, code, more = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'fn-'))
  writeFileSync(join(dir, 'index.mjs'), code)
  assert.equal(spawnSync('zip', ['-q', 'f.zip', 'index.mjs'], { cwd: dir }).status, 0)
  const { FunctionArn } = await lambda.send(new CreateFunctionCommand({ FunctionName, Runtime: 'nodejs22.x', Handler: 'index.handler', Role: 'arn:aws:iam::000000000000:role/fn', Timeout: 20, Code: { ZipFile: readFileSync(join(dir, 'f.zip')) }, ...more }))
  rmSync(dir, { recursive: true })
  await waitUntilFunctionActiveV2({ client: lambda, maxWaitTime: 90, minDelay: 1 }, { FunctionName })
  return FunctionArn
}
const until = async f => { for (let i = 0; i < 100; i++) { const v = await f(); if (v) return v; await new Promise(r => setTimeout(r, 100)) } assert.fail('it never happened') }

test('Lambda and Logs: run a Node function, read its answer and its log', { skip }, async () => {
  await make('hello', 'export const handler = async (e, c) => { console.log("saw", e.name); if (e.fail) throw new TypeError("no"); return { hi: e.name, fn: c.functionName } }')
  const r = await lambda.send(new InvokeCommand({ FunctionName: 'hello', Payload: JSON.stringify({ name: 'ann' }) }))
  assert.deepEqual(JSON.parse(r.Payload.transformToString()), { hi: 'ann', fn: 'hello' })
  const f = await lambda.send(new InvokeCommand({ FunctionName: 'hello', Payload: '{"fail":true}' }))
  assert.equal(f.FunctionError, 'Unhandled')
  assert.equal(JSON.parse(f.Payload.transformToString()).errorType, 'TypeError')
  await assert.rejects(lambda.send(new InvokeCommand({ FunctionName: 'nope' })), ResourceNotFoundException)
  const logs = new CloudWatchLogsClient(options)
  const { events } = await until(async () => { const l = await logs.send(new FilterLogEventsCommand({ logGroupName: '/aws/lambda/hello', filterPattern: 'saw ann' })); return l.events.length && l })
  assert.match(events[0].message, /INFO\tsaw ann/)
})

test('Lambda: stream an answer through the SDK and a function URL', { skip }, async () => {
  await make('streamer', 'const wait = ms => new Promise(r => setTimeout(r, ms))\nexport const handler = awslambda.streamifyResponse(async (e, out) => { out = awslambda.HttpResponseStream.from(out, { statusCode: 201, headers: { "x-a": "b" } }); out.write("one,"); await wait(400); out.write("two"); out.end() })')
  const { FunctionUrl } = await lambda.send(new CreateFunctionUrlConfigCommand({ FunctionName: 'streamer', AuthType: 'NONE', InvokeMode: 'RESPONSE_STREAM' }))
  const r = await fetch(`${endpoint}/_url/${new URL(FunctionUrl).hostname.split('.')[0]}/`)
  const parts = [], at = []
  for await (const c of r.body) { parts.push(new TextDecoder().decode(c)); at.push(Date.now()) }
  assert.equal(r.status, 201)
  assert.equal(r.headers.get('x-a'), 'b')
  assert.equal(parts.join(''), 'one,two')
  assert.ok(at.at(-1) - at[0] > 200, 'the answer came all at once')
  let done
  const s = await lambda.send(new InvokeWithResponseStreamCommand({ FunctionName: 'streamer' }))
  for await (const e of s.EventStream) if (e.InvokeComplete) done = true
  assert.ok(done)
})

test('Lambda: a queue starts a function, which writes to another queue with its own SDK', { skip }, async () => {
  const sqs = new SQSClient(options)
  const [from, to] = await Promise.all(['from', 'to'].map(async QueueName => (await sqs.send(new CreateQueueCommand({ QueueName }))).QueueUrl))
  await make('mover', 'import { SQSClient, SendMessageCommand } from "@aws-sdk/client-sqs"\nconst c = new SQSClient({})\nexport const handler = async e => { for (const r of e.Records) await c.send(new SendMessageCommand({ QueueUrl: process.env.TO, MessageBody: r.body.toUpperCase() })) }', { Environment: { Variables: { TO: to } } })
  await lambda.send(new CreateEventSourceMappingCommand({ FunctionName: 'mover', EventSourceArn: 'arn:aws:sqs:us-east-1:000000000000:from' }))
  await sqs.send(new SendMessageCommand({ QueueUrl: from, MessageBody: 'abc' }))
  const { Messages } = await sqs.send(new ReceiveMessageCommand({ QueueUrl: to, WaitTimeSeconds: 20 }))
  assert.equal(Messages[0].Body, 'ABC')
})

test('API Gateway and X-Ray: HTTP, REST and WebSocket APIs', { skip }, async () => {
  const arn = await make('api', `import { ApiGatewayManagementApiClient, PostToConnectionCommand } from "@aws-sdk/client-apigatewaymanagementapi"
export const handler = async e => {
  const c = e.requestContext
  if (c.eventType === "MESSAGE") {
    const back = new ApiGatewayManagementApiClient(process.env.AWS_ENDPOINT_URL ? {} : { endpoint: "https://" + c.domainName + "/" + c.stage })
    await back.send(new PostToConnectionCommand({ ConnectionId: c.connectionId, Data: "echo " + e.body + " " + c.connectionId }))
  }
  return { statusCode: 200, body: e.rawPath ?? e.path ?? "" }
}`)
  const v2 = new ApiGatewayV2Client(options)
  const http = await v2.send(new CreateApiCommand({ Name: 'web', ProtocolType: 'HTTP', Target: arn }))
  assert.equal(await (await fetch(`${endpoint}/_api/${http.ApiId}/a/b`)).text(), '/a/b')

  const v1 = new APIGatewayClient(options)
  const { id: restApiId, rootResourceId: resourceId } = await v1.send(new CreateRestApiCommand({ name: 'rest' }))
  const at = { restApiId, resourceId, httpMethod: 'GET' }
  await v1.send(new PutMethodCommand({ ...at, authorizationType: 'NONE' }))
  await v1.send(new PutIntegrationCommand({ ...at, type: 'AWS_PROXY', integrationHttpMethod: 'POST', uri: `arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/${arn}/invocations` }))
  await v1.send(new CreateDeploymentCommand({ restApiId, stageName: 'dev', tracingEnabled: true }))
  assert.equal(await (await fetch(`${endpoint}/_api/${restApiId}/dev`)).text(), '/')
  const xray = new XRayClient(options)
  const { TraceSummaries: [t] } = await xray.send(new GetTraceSummariesCommand({ StartTime: new Date(Date.now() - 60000), EndTime: new Date(Date.now() + 1000), FilterExpression: 'service("rest/dev")' }))
  const { Traces } = await xray.send(new BatchGetTracesCommand({ TraceIds: [t.Id] }))
  assert.ok(Traces[0].Segments.length >= 1)

  const { ApiId } = await v2.send(new CreateApiCommand({ Name: 'chat', ProtocolType: 'WEBSOCKET', RouteSelectionExpression: '$request.body.action' }))
  const { IntegrationId } = await v2.send(new CreateIntegrationCommand({ ApiId, IntegrationType: 'AWS_PROXY', IntegrationUri: `arn:aws:apigateway:us-east-1:lambda:path/2015-03-31/functions/${arn}/invocations` }))
  for (const RouteKey of ['$connect', '$default']) await v2.send(new CreateRouteCommand({ ApiId, RouteKey, Target: `integrations/${IntegrationId}` }))
  await v2.send(new CreateStageCommand({ ApiId, StageName: 'dev', AutoDeploy: true }))
  const url = `${endpoint}/_api/${ApiId}/dev`
  const ws = new WebSocket(url.replace('http', 'ws'))
  await new Promise((r, no) => { ws.onopen = r; ws.onerror = no })
  const next = () => new Promise(r => { ws.onmessage = m => r(m.data) })
  let got = next()
  ws.send('hello')
  const [, said, ConnectionId] = (await got).split(' ')
  assert.equal(said, 'hello')
  const out = new ApiGatewayManagementApiClient({ ...options, endpoint: url })
  got = next()
  await out.send(new PostToConnectionCommand({ ConnectionId, Data: 'direct' }))
  assert.equal(await got, 'direct')
  ws.close()
  await until(() => out.send(new PostToConnectionCommand({ ConnectionId, Data: 'x' })).then(() => false, e => e instanceof GoneException))
})
