// Makes the pictures in the README: fills a throwaway emulator with a small shop and photographs it.
// Run from the repository after `cargo build`: node docs/screenshots.mjs (needs Docker and Google Chrome)
import { spawn, spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const need = createRequire(new URL('../tests/e2e/package.json', import.meta.url))
const { chromium } = need('playwright-core')
const out = new URL('.', import.meta.url).pathname
const port = 4599, data = mkdtempSync(join(tmpdir(), 'stuntstack-docs-'))
const proc = spawn(new URL('../target/debug/stuntstack', import.meta.url).pathname, ['--port', port, '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
const wait = ms => new Promise(r => setTimeout(r, ms))
const until = async check => { for (let i = 0; i < 300; i++) { const v = await check(); if (v) return v; await wait(200) } throw new Error('waited too long') }
await new Promise(r => proc.stdout.on('data', d => /http:/.test(d) && r()))

const settings = { region: 'us-east-1', endpoint: `http://127.0.0.1:${port}`, credentials: { accessKeyId: 'test', secretAccessKey: 'test' } }
const client = (pkg, name) => new (need(`@aws-sdk/client-${pkg}`)[name])(settings)
const s3 = client('s3', 'S3'), db = client('dynamodb', 'DynamoDB'), sqs = client('sqs', 'SQS'), sns = client('sns', 'SNS'), events = client('eventbridge', 'EventBridge')
const lambda = client('lambda', 'Lambda'), sfn = client('sfn', 'SFN'), ecs = client('ecs', 'ECS'), xray = client('xray', 'XRay'), secrets = client('secrets-manager', 'SecretsManager'), ssm = client('ssm', 'SSM')
const role = 'arn:aws:iam::000000000000:role/shop'
let browser

try {
  for (const Bucket of ['shop-invoices', 'shop-product-photos']) await s3.createBucket({ Bucket })
  for (const n of [1041, 1042, 1043]) await s3.putObject({ Bucket: 'shop-invoices', Key: `2026/${n}.txt`, Body: `Invoice ${n}` })
  for (const [TableName, id] of [['orders', 'orderId'], ['customers', 'email']])
    await db.createTable({ TableName, BillingMode: 'PAY_PER_REQUEST', KeySchema: [{ AttributeName: id, KeyType: 'HASH' }], AttributeDefinitions: [{ AttributeName: id, AttributeType: 'S' }] })
  const dead = await sqs.createQueue({ QueueName: 'orders-failed' })
  const { QueueUrl } = await sqs.createQueue({ QueueName: 'orders' })
  await sns.createTopic({ Name: 'order-shipped' })
  await events.putRule({ Name: 'nightly-report', ScheduleExpression: 'cron(0 3 * * ? *)' })
  await secrets.createSecret({ Name: 'shop/payments', SecretString: '{"key":"example"}' })
  await ssm.putParameter({ Name: '/shop/currency', Value: 'EUR', Type: 'String' })

  writeFileSync(join(data, 'app.py'), `import json

def handler(event, context):
    total = sum(i["price"] * i["quantity"] for i in event["items"])
    print(f"Order {event['orderId']}: {len(event['items'])} products, total {total:.2f}")
    return {"orderId": event["orderId"], "total": round(total, 2), "currency": "EUR"}
`)
  spawnSync('zip', ['-qj', join(data, 'app.zip'), join(data, 'app.py')])
  const { FunctionArn } = await lambda.createFunction({ FunctionName: 'price-order', Runtime: 'python3.13', Handler: 'app.handler', Role: role, Timeout: 20, Code: { ZipFile: readFileSync(join(data, 'app.zip')) } })
  await until(async () => (await lambda.getFunction({ FunctionName: 'price-order' })).Configuration.State === 'Active')
  const order = { orderId: 'A-1042', items: [{ sku: 'mug', price: 12.5, quantity: 2 }, { sku: 'poster', price: 24, quantity: 1 }] }

  const { stateMachineArn } = await sfn.createStateMachine({ name: 'fulfil-order', roleArn: role, definition: JSON.stringify({ StartAt: 'Price the order', States: {
    'Price the order': { Type: 'Task', Resource: FunctionArn, ResultPath: '$.price', Retry: [{ ErrorEquals: ['States.TaskFailed'], MaxAttempts: 2 }], Next: 'Large order?' },
    'Large order?': { Type: 'Choice', Choices: [{ Variable: '$.price.total', NumericGreaterThan: 500, Next: 'Wait for approval' }], Default: 'Prepare' },
    'Wait for approval': { Type: 'Wait', Seconds: 3600, Next: 'Prepare' },
    Prepare: { Type: 'Parallel', ResultPath: null, Next: 'Wait for the courier', Branches: [
      { StartAt: 'Save order', States: { 'Save order': { Type: 'Task', Resource: 'arn:aws:states:::dynamodb:putItem', Parameters: { TableName: 'orders', Item: { orderId: { 'S.$': '$.orderId' } } }, End: true } } },
      { StartAt: 'Queue for packing', States: { 'Queue for packing': { Type: 'Task', Resource: 'arn:aws:states:::sqs:sendMessage', Parameters: { QueueUrl, 'MessageBody.$': '$' }, End: true } } }] },
    'Wait for the courier': { Type: 'Wait', Seconds: 600, Next: 'Shipped' }, Shipped: { Type: 'Succeed' } } }) })
  const run = await sfn.startExecution({ stateMachineArn, name: 'order-A-1042', input: JSON.stringify(order) })
  await until(async () => (await db.scan({ TableName: 'orders' })).Count === 1)

  const now = Date.now() / 1000, trace = `1-${Math.floor(now).toString(16)}-0123456789abcdef01234567`, at = (id, name, from, to, more = {}) => ({ id, name, start_time: now - 2 + from, end_time: now - 2 + to, ...more })
  await xray.putTraceSegments({ TraceSegmentDocuments: [JSON.stringify({ ...at('00000000000000a1', 'shop-website', 0, 0.42, { trace_id: trace, http: { request: { method: 'POST', url: 'http://shop.localhost/orders' }, response: { status: 200 } } }), subsegments: [
    at('00000000000000a2', 'price-order', 0.02, 0.19, { namespace: 'remote' }), at('00000000000000a3', 'DynamoDB', 0.2, 0.26, { namespace: 'aws', aws: { operation: 'PutItem', table_name: 'orders' } }),
    at('00000000000000a4', 'SQS', 0.27, 0.3, { namespace: 'aws', aws: { operation: 'SendMessage' } }), at('00000000000000a5', 'render page', 0.31, 0.41)] })] })

  await ecs.createCluster({ clusterName: 'shop' })
  const js = code => ['node', '-e', code]
  await ecs.registerTaskDefinition({ family: 'website', requiresCompatibilities: ['FARGATE'], networkMode: 'awsvpc', cpu: '512', memory: '1024', containerDefinitions: [
    { name: 'web', image: 'node:24-slim', command: js('fetch("http://localhost:9000").then(r => r.text()).then(t => console.log("Settings from the sidecar:", t)); require("http").createServer((q, r) => r.end("ok")).listen(8080, () => console.log("Website listening on 8080"))'), portMappings: [{ containerPort: 8080 }], dependsOn: [{ containerName: 'config-sidecar', condition: 'HEALTHY' }] },
    { name: 'config-sidecar', image: 'node:24-slim', essential: false, command: js('require("http").createServer((q, r) => r.end("currency=EUR")).listen(9000, () => console.log("Sidecar ready"))'), healthCheck: { command: ['CMD-SHELL', 'node -e "fetch(\'http://localhost:9000\').catch(() => process.exit(1))"'], interval: 5, retries: 5 } }] })
  await ecs.createService({ cluster: 'shop', serviceName: 'website', taskDefinition: 'website', desiredCount: 1, launchType: 'FARGATE', networkConfiguration: { awsvpcConfiguration: { subnets: ['subnet-1'] } } })
  await until(async () => (await ecs.describeServices({ cluster: 'shop', services: ['website'] })).services[0].runningCount === 1)

  // The calls that the home page shows.
  await sqs.sendMessage({ QueueUrl: dead.QueueUrl, MessageBody: 'A-1039' })
  await db.getItem({ TableName: 'order', Key: { orderId: { S: 'A-1042' } } }).catch(() => {})
  await s3.getObject({ Bucket: 'shop-invoices', Key: '2026/1042.txt' })
  await lambda.invoke({ FunctionName: 'price-order', Payload: JSON.stringify(order) })
  await sqs.receiveMessage({ QueueUrl })
  await db.putItem({ TableName: 'orders', Item: { orderId: { S: 'A-1043' }, total: { N: '18' } } })

  // Shown at the usual address, although this copy listens on another port.
  browser = await chromium.launch({ channel: 'chrome' })
  const page = await browser.newPage({ viewport: { width: 1360, height: 850 }, deviceScaleFactor: 2 })
  const base = 'http://127.0.0.1:4566/_console'
  await page.route('http://127.0.0.1:4566/**', async route => route.fulfill({ response: await route.fetch({ url: route.request().url().replace(':4566', `:${port}`), headers: { ...route.request().headers(), host: '127.0.0.1:4566' } }) }).catch(() => {}))
  const shot = async name => { await wait(700); await page.screenshot({ path: join(out, `${name}.png`) }) }
  await page.goto(base); await page.getByText('2 buckets').waitFor(); await shot('home')
  await page.goto(`${base}/lambda/price-order`)
  await page.getByLabel(/Event|Payload/).first().fill(JSON.stringify(order, null, 2))
  await page.getByRole('button', { name: /^(Run|Run function|Test|Invoke)$/ }).first().click()
  await page.getByText('49').first().waitFor(); await shot('lambda')
  await page.goto(`${base}/states/fulfil-order`); await page.getByText('order-A-1042').first().click(); await shot('workflow')
  await page.goto(`${base}/ecs/shop`); await page.locator('table button, table a').first().click(); await page.getByText('config-sidecar').first().waitFor(); await shot('fargate')
  await page.goto(`${base}/xray`); await page.getByText('shop-website').first().waitFor(); await page.getByText('shop-website').last().click().catch(() => {}); await shot('trace')
  await sfn.stopExecution({ executionArn: run.executionArn })
  await ecs.deleteService({ cluster: 'shop', service: 'website', force: true })
  await until(async () => !(await ecs.listTasks({ cluster: 'shop' })).taskArns.length)
  await lambda.deleteFunction({ FunctionName: 'price-order' })
} catch (e) {
  await browser?.contexts()[0]?.pages()[0]?.screenshot({ path: join(tmpdir(), 'stuntstack-docs-failed.png') }); throw e
} finally {
  await browser?.close(); await new Promise(r => { proc.on('exit', r); proc.kill() }); rmSync(data, { recursive: true })
}
