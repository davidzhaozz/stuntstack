// Drives the web interface in a real browser, using the installed Google Chrome.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { chromium } from 'playwright-core'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/homecloud', import.meta.url).pathname
const data = mkdtempSync(join(tmpdir(), 'homecloud-ui-'))
const shots = process.env.SHOTS
let proc, browser, page, base
const problems = []

before(async () => {
  proc = spawn(BIN, ['--port', '0', '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
  base = await new Promise(r => proc.stdout.on('data', d => { const m = `${d}`.match(/http:\/\/[\d.:]+/); if (m) r(m[0]) }))
  browser = await chromium.launch({ channel: 'chrome' })
  page = await browser.newPage({ viewport: { width: 1360, height: 820 } })
  page.on('pageerror', e => problems.push(e.message))
})
after(async () => { await browser?.close(); proc.kill(); rmSync(data, { recursive: true }) })
const shot = name => shots && page.screenshot({ path: join(shots, `${name}.png`) })
const button = name => page.getByRole('button', { name, exact: true })
const file = (name, body) => ({ name, mimeType: 'text/plain', buffer: Buffer.from(body) })

test('manage a bucket from start to finish', async () => {
  await page.goto(base)
  assert.match(page.url(), /_console\/$/)
  await page.getByRole('heading', { name: 'Connect your application' }).waitFor()
  await shot('connect')
  await page.getByRole('link', { name: 'S3', exact: true }).click()
  await button('Create bucket').first().click()
  await page.getByLabel('Name').fill('Bad_Name')
  await page.getByRole('dialog').getByRole('button', { name: 'Create bucket' }).click()
  await page.getByText('The specified bucket is not valid.').waitFor()
  await shot('dialog')
  await page.getByLabel('Name').fill('ui-bucket')
  await page.getByRole('dialog').getByRole('button', { name: 'Create bucket' }).click()
  await page.getByText('This bucket is empty.').waitFor()

  await page.getByLabel('Keep old versions').click()
  const input = page.locator('input[type=file]')
  await input.setInputFiles([file('notes & <b>.txt', 'one'), file('other.txt', 'x'.repeat(5000))])
  await page.getByText('Uploaded 2 files').waitFor()
  await input.setInputFiles([file('notes & <b>.txt', 'second')])
  await fetch(`${base}/ui-bucket/photos/2026/cat.jpg`, { method: 'PUT', body: 'cat' })
  await page.reload()
  await button('photos/').click()
  await button('2026/').click()
  await button('cat.jpg').waitFor()
  await button('ui-bucket').click()

  await button('notes & <b>.txt').click()
  await page.getByRole('heading', { name: 'Versions' }).waitFor()
  await shot('s3')
  const [table, panel] = await Promise.all([page.locator('.scroll').boundingBox(), page.locator('aside').boundingBox()])
  assert.ok(table.x + table.width <= panel.x + 1, 'the details panel covers the list')
  const [download] = await Promise.all([page.waitForEvent('download'), page.getByRole('link', { name: 'Download' }).first().click()])
  assert.equal(readFileSync(await download.path(), 'utf8'), 'second')

  await button('Delete object').click()
  await page.getByRole('dialog').getByRole('button', { name: 'Delete object' }).click()
  await button('notes & <b>.txt').waitFor({ state: 'detached' })
  await button('Delete bucket').click()
  await page.getByRole('dialog').getByRole('button', { name: 'Delete bucket' }).click()
  await page.getByText('is not empty').waitFor()
  await button('Cancel').click()
})

test('model settings', async () => {
  await page.goto(`${base}/_console/models`)
  await page.getByLabel('Ollama address').fill('http://127.0.0.1:1')
  await button('Check connection').click()
  await page.getByText('Is Ollama running?').waitFor()
  await page.getByText('Real models, billed').click()
  await page.getByLabel('AWS profile').fill('dev')
  await button('Save').click()
  await page.getByText('Models use AWS').waitFor()
  await shot('models')
  assert.equal((await (await fetch(`${base}/_console/api/model`)).json()).aws_profile, 'dev')
})

test('add-ons page lists what can be turned on', async () => {
  await page.goto(`${base}/_console/addons`)
  await page.getByRole('heading', { name: 'OpenSearch' }).waitFor()
  assert.equal(await page.locator('.addons li').count(), 6)
})

test('create a queue, send a message and see it', async () => {
  await page.goto(`${base}/_console/sqs`)
  for (const [name, dlq] of [['ui-dlq', ''], ['ui-jobs', 'ui-dlq']]) {
    await button('Create queue').click()
    await page.getByLabel('Name', { exact: true }).fill(name)
    await page.getByLabel('Dead-letter queue').selectOption({ label: dlq || 'None' })
    await page.getByRole('dialog').getByRole('button', { name: 'Create queue' }).click()
    await page.getByRole('heading', { name }).waitFor()
  }
  await page.getByLabel('Message', { exact: true }).fill('{"job": 1}')
  await button('Send message').click()
  await page.getByRole('cell', { name: '{"job": 1}' }).waitFor()
  await page.getByText('After 3 tries they move to ui-dlq.').waitFor()
  await page.getByText('1 ready, 0 in flight').waitFor()
  await shot('sqs')
  await button('Delete all messages').click()
  await page.getByRole('dialog').getByRole('button', { name: 'Delete all messages' }).click()
  await page.getByText('The queue is empty.').waitFor()
  await button('Delete queue').click()
  await page.getByRole('dialog').getByRole('button', { name: 'Delete queue' }).click()
  await page.getByText('Choose a queue').waitFor()
})

test('send an event through a rule and a topic to a queue', async () => {
  const dialog = page.getByRole('dialog')
  await page.goto(`${base}/_console/sns`)
  await button('Create topic').click()
  await page.getByLabel('Name', { exact: true }).fill('ui-topic')
  await dialog.getByRole('button', { name: 'Create topic' }).click()
  await button('Add subscription').click()
  await dialog.getByLabel(/^Queue/).selectOption({ label: 'ui-dlq' })
  await dialog.getByRole('button', { name: 'Add subscription' }).click()
  await page.getByRole('cell', { name: 'Active' }).waitFor()
  await page.goto(`${base}/_console/events`)
  await button('Create rule').click()
  await page.getByLabel('Name', { exact: true }).fill('ui-rule')
  await page.getByLabel('Send to').selectOption({ label: 'sns ui-topic' })
  await dialog.getByRole('button', { name: 'Create rule' }).click()
  await page.getByRole('cell', { name: 'ui-rule', exact: true }).waitFor()
  await button('Send event').click()
  await page.getByText('sns ui-topic by rule ui-rule').waitFor()
  await shot('events')
  await page.goto(`${base}/_console/sns/ui-topic`)
  await page.getByRole('cell', { name: 'sqs ui-dlq' }).waitFor()
  await shot('sns')
  await page.goto(`${base}/_console/events`)
  await button('Delete rule').click()
  await dialog.getByRole('button', { name: 'Delete rule' }).click()
  await page.getByText('No rules yet').waitFor()
})

test('create a table, then add, edit, find and delete items', async () => {
  const dialog = page.getByRole('dialog')
  await page.goto(`${base}/_console/dynamodb`)
  await button('Create table').click()
  await page.getByLabel('Name', { exact: true }).fill('ui-users')
  await page.getByLabel('Partition key', { exact: true }).fill('id')
  await page.getByLabel('Sort key, optional').fill('n')
  await page.getByLabel('Sort key type').selectOption('N')
  await dialog.getByRole('button', { name: 'Create table' }).click()
  for (const [id, city] of [['ann', 'Paris'], ['bob', 'Rome']]) {
    await button('Add item').click()
    await dialog.getByRole('textbox').fill(JSON.stringify({ id: { S: id }, n: { N: '1' }, city: { S: city }, more: { M: { a: { L: [{ N: '1.5' }] } } } }))
    await button('Save item').click()
    await page.getByRole('cell', { name: city }).waitFor()
  }
  await page.getByRole('cell', { name: '{"a":[1.5]}' }).first().waitFor()
  await shot('dynamodb')
  await page.getByLabel('Partition key value').fill('ann')
  await button('Find items').click()
  await page.getByRole('cell', { name: 'Rome' }).waitFor({ state: 'detached' })
  await button('Edit').click()
  await dialog.getByRole('textbox').fill('{"id": {"S": "ann"}, "n": {"N": "1"}, "city": {"S": "Oslo"}}')
  await button('Save item').click()
  await page.getByRole('cell', { name: 'Oslo' }).waitFor()
  await button('Delete item').click()
  await dialog.getByRole('button', { name: 'Delete item' }).click()
  await page.getByText('No items have this partition key.').waitFor()
  await button('Delete table').click()
  await dialog.getByRole('button', { name: 'Delete table' }).click()
  await page.getByText('Choose a table').waitFor()
})

test('chat with a model and see the call', async () => {
  const ollama = createServer((req, res) => { req.resume(); req.on('end', () => res.end('{"message":{"content":"Hi from the model"}}\n{"message":{"content":""},"done":true,"prompt_eval_count":12,"eval_count":4}\n')) })
  await new Promise(r => ollama.listen(0, '127.0.0.1', r))
  await fetch(`${base}/_console/api/model`, { method: 'PUT', body: JSON.stringify({ provider: 'ollama', ollama_url: `http://127.0.0.1:${ollama.address().port}`, ollama_model: 'local:1' }) })
  await page.goto(`${base}/_console/bedrock`)
  await page.getByLabel('Message').fill('Hello')
  await button('Send').click()
  await page.getByText('Hi from the model').waitFor()
  await page.getByRole('cell', { name: 'local:1' }).waitFor()
  await shot('bedrock')
  ollama.close()
})

test('create, run and delete an agent', { skip: spawnSync('docker', ['info']).status !== 0 && 'needs Docker' }, async () => {
  spawnSync('docker', ['build', '-q', '-t', 'homecloud-test-agent:latest', new URL('../python/agent', import.meta.url).pathname])
  await page.goto(`${base}/_console/agentcore`)
  await button('Create agent').click()
  await page.getByLabel('Name', { exact: true }).fill('ui_agent')
  await page.getByLabel('Container image').fill('homecloud-test-agent:latest')
  await page.getByLabel('Environment variables').fill('COLOR=teal')
  await page.getByRole('dialog').getByRole('button', { name: 'Create agent' }).click()
  await button('Run agent').click()
  await page.getByLabel('Answer').getByText('"env": "teal"').waitFor()
  await page.getByLabel('Container output').getByText("handling {'prompt': 'Hello'}").waitFor()
  await shot('agentcore')
  await page.getByLabel('Payload').fill('{"stream": true}')
  await button('Run agent').click()
  await page.getByLabel('Answer').getByText('data: 2').waitFor()
  await button('Stop session').click()
  await button('Stop session').waitFor({ state: 'detached' })
  await button('Delete agent').click()
  await page.getByRole('dialog').getByRole('button', { name: 'Delete agent' }).click()
  await page.getByText('No agents yet.').waitFor()
})

test('fits a phone, with no script errors', async () => {
  await page.setViewportSize({ width: 390, height: 800 })
  for (const p of ['', 's3/ui-bucket', 'models', 'addons', 'bedrock', 'agentcore', 'sqs', 'sns', 'events', 'dynamodb']) {
    await page.goto(`${base}/_console/${p}`)
    await page.locator('h1').first().waitFor()
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `${p} scrolls sideways`)
  }
  assert.deepEqual(problems, [])
})
