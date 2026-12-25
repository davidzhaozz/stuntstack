// AgentCore Memory, Gateway and Identity through the TypeScript SDK and the official MCP client.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import * as Data from '@aws-sdk/client-bedrock-agentcore'
import * as Control from '@aws-sdk/client-bedrock-agentcore-control'
import { Client } from '@modelcontextprotocol/sdk/client/index.js'
import { StreamableHTTPClientTransport } from '@modelcontextprotocol/sdk/client/streamableHttp.js'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/stuntstack', import.meta.url).pathname
const folder = mkdtempSync(join(tmpdir(), 'stuntstack-agentcore-'))
let proc, web, url, control, data
const roleArn = 'arn:aws:iam::000000000000:role/x'

before(async () => {
  // Plays a model, a sign-in provider and a web API.
  web = createServer((req, res) => {
    let body = ''
    req.on('data', d => { body += d })
    req.on('end', () => {
      res.setHeader('content-type', 'application/json')
      const reply = v => res.end(JSON.stringify(v) + '\n')
      if (req.url === '/api/chat') return reply({ message: { content: '[{"fact": "The user has a boat."}]' }, done: true, done_reason: 'stop', prompt_eval_count: 1, eval_count: 1 })
      if (req.url === '/token') return reply({ access_token: `for ${new URLSearchParams(body).get('scope')}`, expires_in: 60 })
      reply({ path: req.url, authorization: req.headers.authorization, body: body && JSON.parse(body), models: [] })
    })
  }).listen(0, '127.0.0.1')
  await new Promise(r => web.on('listening', r))
  url = `http://127.0.0.1:${web.address().port}`
  proc = spawn(BIN, ['--port', '0', '--data-dir', folder], { stdio: ['ignore', 'pipe', 'inherit'] })
  const endpoint = await new Promise(r => proc.stdout.on('data', d => { const m = `${d}`.match(/http:\/\/[\d.:]+/); if (m) r(m[0]) }))
  const options = { endpoint, region: 'us-east-1', credentials: { accessKeyId: 'test', secretAccessKey: 'test' } }
  control = new Control.BedrockAgentCoreControlClient(options)
  data = new Data.BedrockAgentCoreClient(options)
  assert.equal((await fetch(`${endpoint}/_console/api/model`, { method: 'PUT', body: JSON.stringify({ provider: 'ollama', ollama_url: url, ollama_model: 'm' }) })).status, 200)
})
after(async () => { await new Promise(r => { proc.on('exit', r); proc.kill() }); web.closeAllConnections(); web.close(); rmSync(folder, { recursive: true }) })

const until = async check => { for (let i = 0; i < 100; i++) { const v = await check(); if (v) return v; await new Promise(r => setTimeout(r, 100)) } assert.fail('it took too long') }

test('memory', async () => {
  const { memory } = await control.send(new Control.CreateMemoryCommand({ name: 'ts', eventExpiryDuration: 7, memoryStrategies: [{ semanticMemoryStrategy: { name: 'facts', namespaces: ['/f/{actorId}/'] } }] }))
  assert.ok(memory.createdAt instanceof Date && memory.strategies[0].strategyId)
  const at = { memoryId: memory.id, actorId: 'ann/1', sessionId: 's' }
  const eventTimestamp = new Date('2026-05-01T10:00:00Z')
  const { event } = await data.send(new Data.CreateEventCommand({ ...at, eventTimestamp, payload: [{ conversational: { role: 'USER', content: { text: 'I have a boat' } } }] }))
  assert.equal(event.eventTimestamp.getTime(), eventTimestamp.getTime())
  assert.equal((await data.send(new Data.GetEventCommand({ ...at, eventId: event.eventId }))).event.payload[0].conversational.content.text, 'I have a boat')
  await assert.rejects(data.send(new Data.GetEventCommand({ ...at, eventId: '1#ab' })), Data.ResourceNotFoundException)
  const [r] = await until(async () => { const l = (await data.send(new Data.RetrieveMemoryRecordsCommand({ memoryId: memory.id, namespace: '/f/ann/1/', searchCriteria: { searchQuery: 'boats' } }))).memoryRecordSummaries; return l.length && l })
  assert.ok(r.content.text === 'The user has a boat.' && r.score > 0 && r.createdAt instanceof Date)
})

test('gateway and identity', async () => {
  const provider = await control.send(new Control.CreateOauth2CredentialProviderCommand({ name: 'login', credentialProviderVendor: 'CustomOauth2', oauth2ProviderConfigInput: { customOauth2ProviderConfig: { clientId: 'a', clientSecret: 'b', oauthDiscovery: { authorizationServerMetadata: { issuer: url, authorizationEndpoint: `${url}/authorize`, tokenEndpoint: `${url}/token` } } } } }))
  await control.send(new Control.CreateWorkloadIdentityCommand({ name: 'bot' }))
  const { workloadAccessToken } = await data.send(new Data.GetWorkloadAccessTokenCommand({ workloadName: 'bot' }))
  assert.equal((await data.send(new Data.GetResourceOauth2TokenCommand({ workloadIdentityToken: workloadAccessToken, resourceCredentialProviderName: 'login', oauth2Flow: 'M2M', scopes: ['mail'] }))).accessToken, 'for mail')

  const g = await control.send(new Control.CreateGatewayCommand({ name: 'ts', roleArn, authorizerType: 'NONE', protocolType: 'MCP' }))
  assert.ok(g.createdAt instanceof Date && g.gatewayUrl.endsWith('/mcp'))
  const spec = { openapi: '3.0.0', servers: [{ url }], paths: { '/orders': { post: { operationId: 'order', requestBody: { required: true, content: { 'application/json': { schema: { type: 'object', required: ['n'], properties: { n: { type: 'integer' } } } } } } } } } }
  const { targetId } = await control.send(new Control.CreateGatewayTargetCommand({ gatewayIdentifier: g.gatewayId, name: 'shop', targetConfiguration: { mcp: { openApiSchema: { inlinePayload: JSON.stringify(spec) } } }, credentialProviderConfigurations: [{ credentialProviderType: 'OAUTH', credentialProvider: { oauthCredentialProvider: { providerArn: provider.credentialProviderArn, scopes: ['orders'] } } }] }))
  await until(async () => (await control.send(new Control.GetGatewayTargetCommand({ gatewayIdentifier: g.gatewayId, targetId }))).status === 'READY')
  const client = new Client({ name: 'test', version: '1' })
  await client.connect(new StreamableHTTPClientTransport(new URL(g.gatewayUrl)))
  assert.deepEqual((await client.listTools()).tools.map(t => t.name), ['shop___order'])
  const r = await client.callTool({ name: 'shop___order', arguments: { n: 2 } })
  assert.deepEqual(JSON.parse(r.content[0].text), { path: '/orders', authorization: 'Bearer for orders', body: { n: 2 }, models: [] })
  await assert.rejects(client.callTool({ name: 'shop___order', arguments: {} }), /missing n/)
  await client.close()
})
