// CloudFormation and ECR through the TypeScript SDK.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { AlreadyExistsException, CloudFormation, waitUntilStackCreateComplete, waitUntilStackDeleteComplete, waitUntilStackUpdateComplete } from '@aws-sdk/client-cloudformation'
import { ECR, RepositoryNotFoundException } from '@aws-sdk/client-ecr'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/stuntstack', import.meta.url).pathname
const data = mkdtempSync(join(tmpdir(), 'stuntstack-cfn-'))
let proc, options
before(async () => {
  proc = spawn(BIN, ['--port', '0', '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
  const endpoint = await new Promise(r => proc.stdout.on('data', d => { const m = `${d}`.match(/http:\/\/[\d.:]+/); if (m) r(m[0]) }))
  options = { endpoint, region: 'us-east-1', credentials: { accessKeyId: 'test', secretAccessKey: 'test' } }
})
after(async () => { await new Promise(r => { proc.on('exit', r); proc.kill() }); rmSync(data, { recursive: true }) })

test('a stack is made, changed and deleted', async () => {
  const cfn = new CloudFormation(options)
  const wait = { client: cfn, maxWaitTime: 30, minDelay: 1, maxDelay: 1 }, StackName = 'shop'
  const body = more => JSON.stringify({ Resources: { Images: { Type: 'AWS::ECR::Repository', Properties: { RepositoryName: 'shop' } }, ...more }, Outputs: { Uri: { Value: { 'Fn::GetAtt': ['Images', 'RepositoryUri'] } } } })
  await cfn.createStack({ StackName, TemplateBody: body() })
  await waitUntilStackCreateComplete(wait, { StackName })
  const { Stacks: [s] } = await cfn.describeStacks({ StackName })
  assert.ok(s.CreationTime instanceof Date)
  assert.match(s.Outputs[0].OutputValue, /\/shop$/)
  await assert.rejects(cfn.createStack({ StackName, TemplateBody: body() }), AlreadyExistsException)
  await assert.rejects(cfn.updateStack({ StackName, TemplateBody: body() }), { name: 'ValidationError', message: 'No updates are to be performed.' })
  await cfn.updateStack({ StackName, TemplateBody: body({ Jobs: { Type: 'AWS::SQS::Queue' } }) })
  await waitUntilStackUpdateComplete(wait, { StackName })
  const { StackResources } = await cfn.describeStackResources({ StackName })
  assert.deepEqual(StackResources.map(r => r.LogicalResourceId).sort(), ['Images', 'Jobs'])

  const ecr = new ECR(options)
  assert.equal((await ecr.describeRepositories({ repositoryNames: ['shop'] })).repositories[0].repositoryUri, s.Outputs[0].OutputValue)
  await cfn.deleteStack({ StackName })
  await waitUntilStackDeleteComplete(wait, { StackName })
  await assert.rejects(ecr.describeRepositories({ repositoryNames: ['shop'] }), RepositoryNotFoundException)
})
