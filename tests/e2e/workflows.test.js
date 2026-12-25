// Step Functions through the TypeScript SDK.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { CreateActivityCommand, CreateStateMachineCommand, DescribeExecutionCommand, ExecutionAlreadyExists, GetActivityTaskCommand, InvalidDefinition, SFNClient, SendTaskSuccessCommand, StartExecutionCommand, StartSyncExecutionCommand, TestStateCommand, paginateGetExecutionHistory } from '@aws-sdk/client-sfn'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/stuntstack', import.meta.url).pathname
const data = mkdtempSync(join(tmpdir(), 'stuntstack-sfn-'))
const roleArn = 'arn:aws:iam::000000000000:role/flow'
let proc, sfn
before(async () => {
  proc = spawn(BIN, ['--port', '0', '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
  const endpoint = await new Promise(r => proc.stdout.on('data', d => { const m = `${d}`.match(/http:\/\/[\d.:]+/); if (m) r(m[0]) }))
  sfn = new SFNClient({ endpoint, region: 'us-east-1', credentials: { accessKeyId: 'test', secretAccessKey: 'test' }, disableHostPrefix: true })
})
after(async () => { await new Promise(r => { proc.on('exit', r); proc.kill() }); rmSync(data, { recursive: true }) })

const make = async (name, definition, type) => (await sfn.send(new CreateStateMachineCommand({ name, type, roleArn, definition: JSON.stringify(definition) }))).stateMachineArn
async function finish(executionArn) {
  for (let i = 0; i < 200; i++) {
    const d = await sfn.send(new DescribeExecutionCommand({ executionArn }))
    if (d.status !== 'RUNNING') return d
    await new Promise(r => setTimeout(r, 50))
  }
  assert.fail('still running')
}

test('a workflow with a loop, variables and history', async () => {
  const arn = await make('loop', { QueryLanguage: 'JSONata', StartAt: 'Begin', States: {
    Begin: { Type: 'Pass', Assign: { n: '{% $states.input.from %}' }, Next: 'More?' },
    'More?': { Type: 'Choice', Choices: [{ Condition: '{% $n < 5 %}', Next: 'Add' }], Default: 'End' },
    Add: { Type: 'Pass', Assign: { n: '{% $n + 1 %}' }, Next: 'More?' },
    End: { Type: 'Succeed', Output: { n: '{% $n %}' } },
  } })
  const { executionArn, startDate } = await sfn.send(new StartExecutionCommand({ stateMachineArn: arn, name: 'a', input: '{"from": 2}' }))
  assert.ok(startDate instanceof Date)
  const d = await finish(executionArn)
  assert.deepEqual([d.status, JSON.parse(d.output)], ['SUCCEEDED', { n: 5 }])
  const events = []
  for await (const p of paginateGetExecutionHistory({ client: sfn, pageSize: 5 }, { executionArn })) events.push(...p.events)
  assert.equal(events.filter(e => e.type === 'PassStateEntered').length, 4)
  assert.deepEqual(events.map(e => e.id), events.map((_, i) => i + 1))
  await assert.rejects(sfn.send(new StartExecutionCommand({ stateMachineArn: arn, name: 'a', input: '{}' })), ExecutionAlreadyExists)
  await assert.rejects(make('bad', { StartAt: 'X', States: {} }), InvalidDefinition)
})

test('express workflows, activities and testing one state', async () => {
  const arn = await make('quick', { StartAt: 'A', States: { A: { Type: 'Fail', Error: 'No', Cause: 'way' } } }, 'EXPRESS')
  const r = await sfn.send(new StartSyncExecutionCommand({ stateMachineArn: arn, input: '{}' }))
  assert.deepEqual([r.status, r.error, r.cause], ['FAILED', 'No', 'way'])

  const { activityArn } = await sfn.send(new CreateActivityCommand({ name: 'job' }))
  const { executionArn } = await sfn.send(new StartExecutionCommand({ stateMachineArn: await make('act', { StartAt: 'A', States: { A: { Type: 'Task', Resource: activityArn, End: true } } }), input: '7' }))
  const { taskToken, input } = await sfn.send(new GetActivityTaskCommand({ activityArn }))
  await sfn.send(new SendTaskSuccessCommand({ taskToken, output: String(Number(input) * 2) }))
  assert.equal((await finish(executionArn)).output, '14')

  const t = await sfn.send(new TestStateCommand({ roleArn, input: '{"a": [1, 2]}', definition: JSON.stringify({ Type: 'Pass', Parameters: { 'n.$': 'States.ArrayLength($.a)' }, End: true }) }))
  assert.deepEqual([t.status, t.output], ['SUCCEEDED', '{"n":2}'])
})
