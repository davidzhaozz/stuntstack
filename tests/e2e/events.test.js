// Queues, events and tables through the TypeScript SDK, which checks message checksums itself.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { CreateQueueCommand, DeleteMessageCommand, GetQueueUrlCommand, QueueDoesNotExist, ReceiveMessageCommand, SendMessageCommand, SQSClient } from '@aws-sdk/client-sqs'

import { CreateTopicCommand, PublishCommand, SNSClient, SubscribeCommand, NotFoundException } from '@aws-sdk/client-sns'
import { DescribeRuleCommand, EventBridgeClient, PutEventsCommand, PutRuleCommand, PutTargetsCommand, ResourceNotFoundException } from '@aws-sdk/client-eventbridge'

import { ConditionalCheckFailedException, CreateTableCommand, DynamoDBClient, TransactionCanceledException } from '@aws-sdk/client-dynamodb'
import { DynamoDBDocumentClient, GetCommand, PutCommand, QueryCommand, TransactWriteCommand, UpdateCommand } from '@aws-sdk/lib-dynamodb'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/stuntstack', import.meta.url).pathname
const data = mkdtempSync(join(tmpdir(), 'stuntstack-events-'))
let proc, options
before(async () => {
  proc = spawn(BIN, ['--port', '0', '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
  const endpoint = await new Promise(r => proc.stdout.on('data', d => { const m = `${d}`.match(/http:\/\/[\d.:]+/); if (m) r(m[0]) }))
  options = { endpoint, region: 'us-east-1', credentials: { accessKeyId: 'test', secretAccessKey: 'test' } }
})
after(async () => { await new Promise(r => { proc.on('exit', r); proc.kill() }); rmSync(data, { recursive: true }) })

test('SQS: send, receive, delete and typed errors', async () => {
  const c = new SQSClient(options)
  const { QueueUrl } = await c.send(new CreateQueueCommand({ QueueName: 'jobs' }))
  await c.send(new SendMessageCommand({ QueueUrl, MessageBody: 'héllo', MessageAttributes: { raw: { DataType: 'Binary', BinaryValue: new Uint8Array([0, 255]) } } }))
  const { Messages: [m] } = await c.send(new ReceiveMessageCommand({ QueueUrl, MessageAttributeNames: ['All'], WaitTimeSeconds: 1 }))
  assert.equal(m.Body, 'héllo')
  assert.deepEqual([...m.MessageAttributes.raw.BinaryValue], [0, 255])
  await c.send(new DeleteMessageCommand({ QueueUrl, ReceiptHandle: m.ReceiptHandle }))
  await assert.rejects(c.send(new GetQueueUrlCommand({ QueueName: 'nope' })), QueueDoesNotExist)
})

test('EventBridge to SNS to SQS', async () => {
  const [sqs, sns, events] = [new SQSClient(options), new SNSClient(options), new EventBridgeClient(options)]
  const { QueueUrl } = await sqs.send(new CreateQueueCommand({ QueueName: 'inbox' }))
  const { TopicArn } = await sns.send(new CreateTopicCommand({ Name: 'orders' }))
  await sns.send(new SubscribeCommand({ TopicArn, Protocol: 'sqs', Endpoint: 'arn:aws:sqs:us-east-1:000000000000:inbox', Attributes: { RawMessageDelivery: 'true' } }))
  await events.send(new PutRuleCommand({ Name: 'paid', EventPattern: JSON.stringify({ source: ['shop'], detail: { state: ['paid'] } }) }))
  await events.send(new PutTargetsCommand({ Rule: 'paid', Targets: [{ Id: '1', Arn: TopicArn, InputPath: '$.detail' }] }))
  const r = await events.send(new PutEventsCommand({ Entries: [{ Source: 'shop', DetailType: 'Order', Detail: '{"state":"paid","id":7}', Time: new Date() }] }))
  assert.equal(r.FailedEntryCount, 0)
  const { Messages: [m] } = await sqs.send(new ReceiveMessageCommand({ QueueUrl, WaitTimeSeconds: 2 }))
  assert.deepEqual(JSON.parse(m.Body), { state: 'paid', id: 7 })
  await assert.rejects(sns.send(new PublishCommand({ TopicArn: TopicArn + 'x', Message: 'x' })), NotFoundException)
  await assert.rejects(events.send(new DescribeRuleCommand({ Name: 'none' })), ResourceNotFoundException)
})

test('DynamoDB with the document client', async () => {
  const c = DynamoDBDocumentClient.from(new DynamoDBClient(options))
  const TableName = 'orders'
  await c.send(new CreateTableCommand({
    TableName, BillingMode: 'PAY_PER_REQUEST', KeySchema: [{ AttributeName: 'user', KeyType: 'HASH' }, { AttributeName: 'id', KeyType: 'RANGE' }],
    AttributeDefinitions: [{ AttributeName: 'user', AttributeType: 'S' }, { AttributeName: 'id', AttributeType: 'N' }],
  }))
  const Item = { user: 'ann', id: 1, tags: new Set(['a', 'b']), lines: [{ sku: 'x', n: 1.5 }], raw: new Uint8Array([0, 255]), none: null }
  await c.send(new PutCommand({ TableName, Item }))
  assert.deepEqual((await c.send(new GetCommand({ TableName, Key: { user: 'ann', id: 1 } }))).Item, Item)
  const up = await c.send(new UpdateCommand({ TableName, Key: { user: 'ann', id: 2 }, UpdateExpression: 'ADD hits :n', ExpressionAttributeValues: { ':n': 5 }, ReturnValues: 'ALL_NEW' }))
  assert.deepEqual(up.Attributes, { user: 'ann', id: 2, hits: 5 })
  const q = await c.send(new QueryCommand({ TableName, KeyConditionExpression: '#u = :u AND id > :one', ExpressionAttributeNames: { '#u': 'user' }, ExpressionAttributeValues: { ':u': 'ann', ':one': 1 } }))
  assert.deepEqual(q.Items.map(i => i.id), [2])
  const taken = { TableName, Item, ConditionExpression: 'attribute_not_exists(id)' }
  await assert.rejects(c.send(new PutCommand(taken)), ConditionalCheckFailedException)
  await assert.rejects(c.send(new TransactWriteCommand({ TransactItems: [{ Put: taken }] })), e => e instanceof TransactionCanceledException && e.CancellationReasons[0].Code === 'ConditionalCheckFailed')
})
