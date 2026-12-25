// ECS, Fargate and load balancers through the TypeScript SDK.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { ClusterNotFoundException, CreateClusterCommand, CreateServiceCommand, DescribeTasksCommand, ECSClient, RegisterTaskDefinitionCommand, RunTaskCommand, UpdateServiceCommand, waitUntilServicesStable, waitUntilTasksStopped } from '@aws-sdk/client-ecs'
import { CreateListenerCommand, CreateLoadBalancerCommand, CreateRuleCommand, CreateTargetGroupCommand, ElasticLoadBalancingV2Client, TargetGroupNotFoundException, DescribeTargetGroupsCommand, waitUntilTargetInService } from '@aws-sdk/client-elastic-load-balancing-v2'
import { CloudWatchLogsClient, CreateLogGroupCommand, GetLogEventsCommand } from '@aws-sdk/client-cloudwatch-logs'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/stuntstack', import.meta.url).pathname
const skip = spawnSync('docker', ['info']).status !== 0 && 'needs Docker'
const image = 'public.ecr.aws/lambda/nodejs:22' // already here for the Lambda tests, and it has Node
const data = mkdtempSync(join(tmpdir(), 'stuntstack-ecs-'))
const networkConfiguration = { awsvpcConfiguration: { subnets: ['subnet-1'] } }
let proc, options, endpoint, ecs
before(async () => {
  proc = spawn(BIN, ['--port', '0', '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
  endpoint = await new Promise(r => proc.stdout.on('data', d => { const m = `${d}`.match(/http:\/\/[\d.:]+/); if (m) r(m[0]) }))
  options = { endpoint, region: 'us-east-1', credentials: { accessKeyId: 'test', secretAccessKey: 'test' } }
  ecs = new ECSClient(options)
  await ecs.send(new CreateClusterCommand({ clusterName: 'main' }))
})
after(async () => { await new Promise(r => { proc.on('exit', r); proc.kill() }); rmSync(data, { recursive: true }) })
const node = (name, code, more) => ({ name, image, entryPoint: ['node', '-e'], command: [code], stopTimeout: 2, ...more })
const define = (family, ...containerDefinitions) => ecs.send(new RegisterTaskDefinitionCommand({ family, requiresCompatibilities: ['FARGATE'], networkMode: 'awsvpc', cpu: '256', memory: '512', executionRoleArn: 'arn:aws:iam::000000000000:role/run', containerDefinitions }))

test('ECS: a Fargate task talks to its sidecar and writes to Logs', { skip }, async () => {
  const logs = new CloudWatchLogsClient(options)
  await logs.send(new CreateLogGroupCommand({ logGroupName: '/ecs/ts' }))
  await define('pair',
    node('side', 'require("http").createServer((q, r) => r.end("from the sidecar")).listen(3000)', { essential: false, healthCheck: { command: ['CMD-SHELL', 'curl -f http://localhost:3000/'] } }),
    node('app', 'fetch("http://localhost:3000").then(r => r.text()).then(console.log)', { dependsOn: [{ containerName: 'side', condition: 'HEALTHY' }], logConfiguration: { logDriver: 'awslogs', options: { 'awslogs-group': '/ecs/ts', 'awslogs-region': 'us-east-1', 'awslogs-stream-prefix': 'x' } } }))
  const { tasks: [{ taskArn }] } = await ecs.send(new RunTaskCommand({ cluster: 'main', taskDefinition: 'pair', launchType: 'FARGATE', networkConfiguration }))
  await waitUntilTasksStopped({ client: ecs, maxWaitTime: 60, minDelay: 1, maxDelay: 1 }, { cluster: 'main', tasks: [taskArn] })
  const { tasks: [t] } = await ecs.send(new DescribeTasksCommand({ cluster: 'main', tasks: [taskArn] }))
  assert.equal(t.stopCode, 'EssentialContainerExited')
  assert.equal(t.containers.find(c => c.name === 'app').exitCode, 0)
  assert.ok(t.stoppedAt instanceof Date)
  const { events } = await logs.send(new GetLogEventsCommand({ logGroupName: '/ecs/ts', logStreamName: `x/app/${taskArn.split('/').pop()}` }))
  assert.deepEqual(events.map(e => e.message), ['from the sidecar'])
  await assert.rejects(ecs.send(new RunTaskCommand({ cluster: 'none', taskDefinition: 'pair' })), ClusterNotFoundException)
})

test('Load balancer: a service, a rule, a stream and a WebSocket', { skip }, async () => {
  const elb = new ElasticLoadBalancingV2Client(options)
  const { LoadBalancers: [lb] } = await elb.send(new CreateLoadBalancerCommand({ Name: 'ts', Subnets: ['a', 'b'] }))
  const { TargetGroups: [{ TargetGroupArn }] } = await elb.send(new CreateTargetGroupCommand({ Name: 'ts', Protocol: 'HTTP', Port: 3000, VpcId: 'v', TargetType: 'ip' }))
  const { Listeners: [{ ListenerArn }] } = await elb.send(new CreateListenerCommand({ LoadBalancerArn: lb.LoadBalancerArn, Protocol: 'HTTP', Port: 80, DefaultActions: [{ Type: 'forward', TargetGroupArn }] }))
  await elb.send(new CreateRuleCommand({ ListenerArn, Priority: 1, Conditions: [{ Field: 'path-pattern', Values: ['/fixed'] }], Actions: [{ Type: 'fixed-response', FixedResponseConfig: { StatusCode: '202', ContentType: 'text/plain', MessageBody: 'fixed' } }] }))
  // A small server: a slow stream, and a WebSocket that says hello and then repeats one short text.
  await define('server', node('app', `
const crypto = require("crypto"), s = require("http").createServer((q, r) => { if (q.url === "/stream") { r.write("one,"); setTimeout(() => r.end("two"), 400) } else r.end(q.headers["x-forwarded-for"] + " " + q.url) })
s.on("upgrade", (q, k) => {
  k.write("HTTP/1.1 101 Switching Protocols\\r\\nUpgrade: websocket\\r\\nConnection: Upgrade\\r\\nSec-WebSocket-Accept: " + crypto.createHash("sha1").update(q.headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest("base64") + "\\r\\n\\r\\n")
  k.on("data", b => { const n = b[1] & 127, m = b.subarray(2, 6), t = Buffer.from(b.subarray(6, 6 + n).map((c, i) => c ^ m[i % 4])); if ((b[0] & 15) === 1) k.write(Buffer.concat([Buffer.from([0x81, n]), t])) })
  k.on("error", () => {})
})
s.listen(3000)`.replaceAll('\\\\', '\\'), { portMappings: [{ containerPort: 3000 }] }))
  await ecs.send(new CreateServiceCommand({ cluster: 'main', serviceName: 'server', taskDefinition: 'server', desiredCount: 1, launchType: 'FARGATE', networkConfiguration, loadBalancers: [{ targetGroupArn: TargetGroupArn, containerName: 'app', containerPort: 3000 }] }))
  await waitUntilServicesStable({ client: ecs, maxWaitTime: 60, minDelay: 1, maxDelay: 1 }, { cluster: 'main', services: ['server'] })
  await waitUntilTargetInService({ client: elb, maxWaitTime: 60, minDelay: 1, maxDelay: 1 }, { TargetGroupArn })
  const url = `${endpoint}/_elb/ts`
  assert.equal(await (await fetch(`${url}/a?b=c`)).text(), '127.0.0.1 /a?b=c')
  const fixed = await fetch(`${url}/fixed`)
  assert.deepEqual([fixed.status, await fixed.text()], [202, 'fixed'])
  const at = []
  for await (const _ of (await fetch(`${url}/stream`)).body) at.push(Date.now())
  assert.ok(at.at(-1) - at[0] > 250, 'the answer was held back')
  const socket = new WebSocket(`${url.replace('http', 'ws')}/live`)
  const said = await new Promise((ok, no) => { socket.onopen = () => socket.send('ping me'); socket.onmessage = m => ok(m.data); socket.onerror = () => no(new Error('socket failed')) })
  assert.equal(said, 'ping me')
  socket.close()
  await ecs.send(new UpdateServiceCommand({ cluster: 'main', service: 'server', desiredCount: 0 }))
  await waitUntilServicesStable({ client: ecs, maxWaitTime: 60, minDelay: 1, maxDelay: 1 }, { cluster: 'main', services: ['server'] })
  assert.equal((await fetch(`${url}/`)).status, 503)
  await assert.rejects(elb.send(new DescribeTargetGroupsCommand({ Names: ['none'] })), TargetGroupNotFoundException)
})
