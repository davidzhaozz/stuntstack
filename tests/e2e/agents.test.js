// Bedrock and AgentCore through the TypeScript SDK, whose parsing is stricter than boto3's.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { mkdtempSync, rmSync } from 'node:fs'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { BedrockRuntimeClient, ConverseCommand, ConverseStreamCommand, InvokeModelWithResponseStreamCommand } from '@aws-sdk/client-bedrock-runtime'
import { BedrockAgentCoreClient, InvokeAgentRuntimeCommand } from '@aws-sdk/client-bedrock-agentcore'
import * as Control from '@aws-sdk/client-bedrock-agentcore-control'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/stuntstack', import.meta.url).pathname
const data = mkdtempSync(join(tmpdir(), 'stuntstack-agents-'))
const modelId = 'anthropic.claude-sonnet-4-20250514-v1:0'
const messages = [{ role: 'user', content: [{ text: 'hi' }] }]
let proc, ollama, options

before(async () => {
  ollama = createServer((req, res) => {
    req.resume()
    req.on('end', () => {
      const lines = [{ message: { content: 'Héllo' } }, { message: { content: '', tool_calls: [{ function: { name: 'f', arguments: { a: 1 } } }] } },
        { message: { content: '' }, done: true, done_reason: 'stop', prompt_eval_count: 5, eval_count: 2 }]
      res.end(lines.map(l => JSON.stringify(l) + '\n').join(''))
    })
  }).listen(0, '127.0.0.1')
  await new Promise(r => ollama.on('listening', r))
  proc = spawn(BIN, ['--port', '0', '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
  const endpoint = await new Promise(r => proc.stdout.on('data', d => { const m = `${d}`.match(/http:\/\/[\d.:]+/); if (m) r(m[0]) }))
  options = { endpoint, region: 'us-east-1', credentials: { accessKeyId: 'test', secretAccessKey: 'test' } }
  const saved = await fetch(`${endpoint}/_console/api/model`, { method: 'PUT', body: JSON.stringify({ provider: 'ollama', ollama_url: `http://127.0.0.1:${ollama.address().port}`, ollama_model: 'm' }) })
  assert.equal(saved.status, 200)
})
after(async () => { await new Promise(r => { proc.on('exit', r); proc.kill() }); ollama.close(); rmSync(data, { recursive: true }) })

test('converse, with and without streaming', async () => {
  const c = new BedrockRuntimeClient(options)
  const r = await c.send(new ConverseCommand({ modelId, messages }))
  assert.equal(r.output.message.content[0].text, 'Héllo')
  assert.deepEqual([r.stopReason, r.output.message.content[1].toolUse.input, r.usage.totalTokens], ['tool_use', { a: 1 }, 7])
  const kinds = []
  for await (const e of (await c.send(new ConverseStreamCommand({ modelId, messages }))).stream) kinds.push(Object.keys(e)[0])
  assert.deepEqual(kinds, ['messageStart', 'contentBlockDelta', 'contentBlockStop', 'contentBlockStart', 'contentBlockDelta', 'contentBlockStop', 'messageStop', 'metadata'])
  const body = JSON.stringify({ anthropic_version: 'bedrock-2023-05-31', max_tokens: 5, messages: [{ role: 'user', content: 'hi' }] })
  let text = ''
  for await (const e of (await c.send(new InvokeModelWithResponseStreamCommand({ modelId, body, contentType: 'application/json' }))).body) {
    text += JSON.parse(Buffer.from(e.chunk.bytes).toString()).delta?.text ?? ''
  }
  assert.equal(text, 'Héllo')
})

test('create and invoke an agent runtime', { skip: spawnSync('docker', ['info']).status !== 0 && 'needs Docker' }, async () => {
  const image = 'stuntstack-test-agent:latest'
  assert.equal(spawnSync('docker', ['build', '-q', '-t', image, new URL('../python/agent', import.meta.url).pathname]).status, 0)
  const control = new Control.BedrockAgentCoreControlClient(options)
  const made = await control.send(new Control.CreateAgentRuntimeCommand({
    agentRuntimeName: 'ts_agent', roleArn: 'arn:aws:iam::000000000000:role/a', networkConfiguration: { networkMode: 'PUBLIC' },
    agentRuntimeArtifact: { containerConfiguration: { containerUri: image } },
  }))
  assert.ok(made.createdAt instanceof Date && !isNaN(made.createdAt))
  let r
  do { r = await control.send(new Control.GetAgentRuntimeCommand({ agentRuntimeId: made.agentRuntimeId })) } while (r.status === 'CREATING')
  assert.equal(r.status, 'READY')
  const runtimeSessionId = randomUUID()
  const out = await new BedrockAgentCoreClient(options).send(new InvokeAgentRuntimeCommand({ agentRuntimeArn: r.agentRuntimeArn, runtimeSessionId, payload: JSON.stringify({ hi: 1 }) }))
  assert.equal(JSON.parse(await out.response.transformToString()).count, 1)
  assert.equal(out.runtimeSessionId, runtimeSessionId)
  assert.equal((await control.send(new Control.ListAgentRuntimesCommand({}))).agentRuntimes.length, 1)
})
