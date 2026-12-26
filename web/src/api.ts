// The console uses the same S3 API your applications do, so both always agree.

export type Settings = {
  provider: 'ollama' | 'bedrock'
  ollama_url: string
  ollama_model: string | null
  model_map: Record<string, string>
  ollama_context: number
  aws_profile: string | null
  aws_region: string | null
}
export type Check = { ok: true; version: string; models: { name: string; size: number }[] } | { ok: false; error: string }
export type ToolTest = { ok: boolean; tool_call?: boolean; error?: string; ms: number }

async function local<T>(path: string, method = 'GET', body?: unknown): Promise<T> {
  const r = await fetch(`/_console/api/${path}`, { method, body: body === undefined ? undefined : JSON.stringify(body) })
  const v = await r.json()
  if (!r.ok) throw new Error(v.error)
  return v
}
export const getSettings = () => local<Settings>('model')
export const saveSettings = (s: Settings) => local<Settings>('model', 'PUT', s)
export const checkOllama = (ollama_url: string) => local<Check>('model/check', 'POST', { ollama_url })
export const testModel = (ollama_url: string, model: string) => local<ToolTest>('model/test', 'POST', { ollama_url, model })

export type SdkCall = { id: number; at: string; service: string; operation: string; status: number; ms: number; error: string | null }
export const listSdkCalls = () => local<{ total: number; calls: SdkCall[] }>('calls')

export type Call = { at: string; model_id: string; answered_by: string; input_tokens: number; output_tokens: number; ms: number; error: string | null }
export const listCalls = () => local<Call[]>('model/calls')

// AWS services share one address and are told apart by the signature's scope. It is not checked here.
async function aws(service: string, method: string, path: string, body?: unknown, headers: Record<string, string> = {}): Promise<Response> {
  const authorization = `AWS4-HMAC-SHA256 Credential=console/20260101/us-east-1/${service}/aws4_request, SignedHeaders=host, Signature=0`
  const r = await fetch(path, { method, headers: { authorization, 'content-type': 'application/json', ...headers }, body: body === undefined ? undefined : typeof body === 'string' ? body : JSON.stringify(body) })
  if (!r.ok) throw new Error((await r.json()).message)
  return r
}

export type Message = { role: 'user' | 'assistant'; content: { text?: string; reasoningContent?: unknown }[] }
export type Reply = { output: { message: Message }; usage: { inputTokens: number; outputTokens: number }; metrics: { latencyMs: number } }
export const converse = async (model: string, messages: Message[]): Promise<Reply> =>
  (await aws('bedrock', 'POST', `/model/${encodeURIComponent(model)}/converse`, { messages })).json()

export type Runtime = { agentRuntimeArn: string; agentRuntimeId: string; agentRuntimeName: string; agentRuntimeVersion: string; status: string; lastUpdatedAt: string }
export type RuntimeDetail = Runtime & { failureReason?: string; environmentVariables?: Record<string, string>; agentRuntimeArtifact: { containerConfiguration: { containerUri: string } } }
export type Session = { runtime: string; version: number; id: string; started: string; last_used: string; busy: boolean }
const agentcore = (method: string, path: string, body?: unknown, headers?: Record<string, string>) => aws('bedrock-agentcore', method, path, body, headers)
const agentConfig = (image: string, env: Record<string, string>) => ({
  agentRuntimeArtifact: { containerConfiguration: { containerUri: image } }, environmentVariables: env,
  roleArn: 'arn:aws:iam::000000000000:role/local', networkConfiguration: { networkMode: 'PUBLIC' },
})
export const listRuntimes = async (): Promise<Runtime[]> => (await (await agentcore('POST', '/runtimes/', {})).json()).agentRuntimes
export const getRuntime = async (id: string): Promise<RuntimeDetail> => (await agentcore('GET', `/runtimes/${id}/`)).json()
export const createRuntime = async (name: string, image: string, env: Record<string, string>): Promise<Runtime> =>
  (await agentcore('PUT', '/runtimes/', { agentRuntimeName: name, ...agentConfig(image, env) })).json()
export const updateRuntime = (id: string, image: string, env: Record<string, string>) => agentcore('PUT', `/runtimes/${id}/`, agentConfig(image, env))
export const deleteRuntime = (id: string) => agentcore('DELETE', `/runtimes/${id}/`)
const SESSION = 'x-amzn-bedrock-agentcore-runtime-session-id'
export const invokeRuntime = (arn: string, session: string, payload: string) =>
  agentcore('POST', `/runtimes/${encodeURIComponent(arn)}/invocations`, payload, { [SESSION]: session, accept: 'application/json, text/event-stream' })
export const stopSession = (id: string, session: string) => agentcore('POST', `/runtimes/${id}/stopruntimesession`, {}, { [SESSION]: session })
export const listSessions = () => local<Session[]>('agentcore/sessions')
export const sessionLogs = async (runtime: string, session: string) => (await local<{ logs: string }>('agentcore/logs', 'POST', { runtime, session })).logs

export type Addon = { name: string; running: boolean; address: string; container_address: string }
export const listAddons = () => local<Addon[]>('addons')

const text = (n: Element | Document, tag: string) => n.getElementsByTagName(tag)[0]?.textContent ?? ''
const all = (n: Element | Document, tag: string) => [...n.getElementsByTagName(tag)]

async function s3(path: string, init?: RequestInit): Promise<Response> {
  const r = await fetch(path, init)
  if (!r.ok) {
    const doc = new DOMParser().parseFromString(await r.text(), 'application/xml')
    throw new Error(text(doc, 'Message') || `The request failed with HTTP ${r.status}`)
  }
  return r
}
const xml = async (path: string) => new DOMParser().parseFromString(await (await s3(path)).text(), 'application/xml')
const at = (bucket: string, key = '') => `/${bucket}/${key.split('/').map(encodeURIComponent).join('/')}`

export type Bucket = { name: string; created: string; region: string }
export type Item = { key: string; size: number; modified: string; storage: string }
export type Listing = { folders: string[]; items: Item[]; next: string }
export type Version = { id: string; latest: boolean; modified: string; size: number; deleted: boolean }
export type Details = { headers: [string, string][]; tags: [string, string][]; versions: Version[] }

export const listBuckets = async (): Promise<Bucket[]> =>
  all(await xml('/'), 'Bucket').map(b => ({ name: text(b, 'Name'), created: text(b, 'CreationDate'), region: text(b, 'BucketRegion') }))
export const createBucket = (name: string) => s3(`/${encodeURIComponent(name)}`, { method: 'PUT' })
export const deleteBucket = (name: string) => s3(`/${name}`, { method: 'DELETE' })
export const getVersioning = async (b: string) => text(await xml(`/${b}?versioning`), 'Status') === 'Enabled'
export const setVersioning = (b: string, on: boolean) =>
  s3(`/${b}?versioning`, { method: 'PUT', body: `<VersioningConfiguration><Status>${on ? 'Enabled' : 'Suspended'}</Status></VersioningConfiguration>` })

export async function listObjects(bucket: string, prefix: string, token = ''): Promise<Listing> {
  const q = new URLSearchParams({ 'list-type': '2', delimiter: '/', prefix, 'max-keys': '200' })
  if (token) q.set('continuation-token', token)
  const d = await xml(`/${bucket}?${q}`)
  return {
    folders: all(d, 'CommonPrefixes').map(p => text(p, 'Prefix')),
    items: all(d, 'Contents').map(c => ({ key: text(c, 'Key'), size: +text(c, 'Size'), modified: text(c, 'LastModified'), storage: text(c, 'StorageClass') })),
    next: text(d, 'NextContinuationToken'),
  }
}

export const upload = (bucket: string, key: string, file: File) =>
  s3(at(bucket, key), { method: 'PUT', body: file, headers: { 'content-type': file.type || 'application/octet-stream' } })
export const remove = (bucket: string, key: string, version?: string) =>
  s3(at(bucket, key) + (version ? `?versionId=${encodeURIComponent(version)}` : ''), { method: 'DELETE' })

export function downloadUrl(bucket: string, key: string, version?: string) {
  const name = encodeURIComponent(key.split('/').pop() || 'download')
  // Always download: a stored web page must not run with the console's access.
  const q = new URLSearchParams({ 'response-content-disposition': `attachment; filename*=UTF-8''${name}` })
  if (version) q.set('versionId', version)
  return `${at(bucket, key)}?${q}`
}

export async function details(bucket: string, key: string): Promise<Details> {
  const [head, tags, versions] = await Promise.all([
    s3(at(bucket, key), { method: 'HEAD' }),
    xml(`${at(bucket, key)}?tagging`),
    xml(`/${bucket}?versions&prefix=${encodeURIComponent(key)}`),
  ])
  const hidden = ['date', 'vary', 'x-amz-request-id', 'accept-ranges', 'content-length', 'last-modified']
  return {
    headers: [...head.headers].filter(([k]) => !hidden.includes(k) && !k.startsWith('access-control')),
    tags: all(tags, 'Tag').map(t => [text(t, 'Key'), text(t, 'Value')]),
    versions: [...(versions.documentElement?.children ?? [])]
      .filter(v => ['Version', 'DeleteMarker'].includes(v.tagName) && text(v, 'Key') === key)
      .map(v => ({ id: text(v, 'VersionId'), latest: text(v, 'IsLatest') === 'true', modified: text(v, 'LastModified'), size: +text(v, 'Size'), deleted: v.tagName === 'DeleteMarker' })),
  }
}

export type Queue = { url: string; name: string; attributes: Record<string, string> }
export type Peeked = { id: string; body: string; attributes: Record<string, { DataType: string; StringValue?: string }>; sent: string; receives: number; group: string | null; state: string }
const sqs = async (op: string, input: unknown) =>
  (await aws('sqs', 'POST', '/', input, { 'content-type': 'application/x-amz-json-1.0', 'x-amz-target': `AmazonSQS.${op}` })).json()
export const getQueue = async (url: string): Promise<Queue> =>
  ({ url, name: url.slice(url.lastIndexOf('/') + 1), attributes: (await sqs('GetQueueAttributes', { QueueUrl: url, AttributeNames: ['All'] })).Attributes })
export const listQueueNames = async (): Promise<string[]> => ((await sqs('ListQueues', {})).QueueUrls ?? []).map((u: string) => u.split('/').pop())
export const listQueues = async (): Promise<Queue[]> => Promise.all((((await sqs('ListQueues', {})).QueueUrls ?? []) as string[]).map(getQueue))
export const createQueue = (name: string, attributes: Record<string, string>) => sqs('CreateQueue', { QueueName: name, Attributes: attributes })
export const updateQueue = (url: string, attributes: Record<string, string>) => sqs('SetQueueAttributes', { QueueUrl: url, Attributes: attributes })
export const deleteQueue = (url: string) => sqs('DeleteQueue', { QueueUrl: url })
export const purgeQueue = (url: string) => sqs('PurgeQueue', { QueueUrl: url })
export const sendMessage = (url: string, body: string, group?: string, dedup?: string) =>
  sqs('SendMessage', { QueueUrl: url, MessageBody: body, MessageGroupId: group || undefined, MessageDeduplicationId: dedup || undefined })
export const redriveQueue = (arn: string) => sqs('StartMessageMoveTask', { SourceArn: arn })
export const peekQueue = (arn: string) => local<Peeked[]>('sqs/messages', 'POST', { arn })

// SNS uses the older format: form fields in, XML out.
async function sns(action: string, fields: Record<string, string | undefined> = {}): Promise<Document> {
  const body = new URLSearchParams({ Action: action, Version: '2010-03-31' })
  for (const [k, v] of Object.entries(fields)) if (v) body.set(k, v)
  const authorization = 'AWS4-HMAC-SHA256 Credential=console/20260101/us-east-1/sns/aws4_request, SignedHeaders=host, Signature=0'
  const r = await fetch('/', { method: 'POST', headers: { authorization }, body })
  const doc = new DOMParser().parseFromString(await r.text(), 'text/xml')
  if (!r.ok) throw new Error(doc.querySelector('Message')?.textContent ?? 'The request failed')
  return doc
}
const records = (doc: Document, list: string) => [...doc.querySelectorAll(`${list} > member`)].map(m => Object.fromEntries([...m.children].map(c => [c.tagName, c.textContent ?? ''])))
export type Subscription = { SubscriptionArn: string; Protocol: string; Endpoint: string }
export type Delivery = { to: string; by: string | null; error: string | null }
export type Published = { id: string; topic: string | null; at: string; message: string; subject: string | null; deliveries: Delivery[] }
export const listTopics = async () => records(await sns('ListTopics'), 'Topics').map(t => t.TopicArn)
export const createTopic = (name: string, fifo: boolean) =>
  sns('CreateTopic', { Name: name, ...(fifo && { 'Attributes.entry.1.key': 'FifoTopic', 'Attributes.entry.1.value': 'true', 'Attributes.entry.2.key': 'ContentBasedDeduplication', 'Attributes.entry.2.value': 'true' }) })
export const deleteTopic = (arn: string) => sns('DeleteTopic', { TopicArn: arn })
export const listSubscriptions = async (arn: string) => records(await sns('ListSubscriptionsByTopic', { TopicArn: arn }), 'Subscriptions') as Subscription[]
export const subscribe = (arn: string, protocol: string, endpoint: string, raw: boolean, filter: string) => {
  const attributes: [string, string][] = []
  if (raw) attributes.push(['RawMessageDelivery', 'true'])
  if (filter.trim()) attributes.push(['FilterPolicy', filter])
  return sns('Subscribe', { TopicArn: arn, Protocol: protocol, Endpoint: endpoint,
    ...Object.fromEntries(attributes.flatMap(([k, v], i) => [[`Attributes.entry.${i + 1}.key`, k], [`Attributes.entry.${i + 1}.value`, v]])) })
}
export const unsubscribe = (arn: string) => sns('Unsubscribe', { SubscriptionArn: arn })
export const publish = (arn: string, text: string, subject: string, group: string) => sns('Publish', { TopicArn: arn, Message: text, Subject: subject, MessageGroupId: group })
export const recentMessages = () => local<Published[]>('sns/recent')

export type Rule = { Name: string; Arn: string; State: string; EventPattern?: string; ScheduleExpression?: string; targets: { Id: string; Arn: string }[] }
export type SentEvent = { id: string; bus: string; at: string; event: { source: string; 'detail-type': string }; deliveries: Delivery[] }
const events = async (op: string, input: unknown) =>
  (await aws('events', 'POST', '/', input, { 'content-type': 'application/x-amz-json-1.1', 'x-amz-target': `AWSEvents.${op}` })).json()
export const listBuses = async (): Promise<{ Name: string; Arn: string }[]> => (await events('ListEventBuses', {})).EventBuses
export const createBus = (name: string) => events('CreateEventBus', { Name: name })
export const deleteBus = (name: string) => events('DeleteEventBus', { Name: name })
export const listRules = async (bus: string): Promise<Rule[]> => Promise.all(((await events('ListRules', { EventBusName: bus })).Rules as Rule[]).map(async r =>
  ({ ...r, targets: (await events('ListTargetsByRule', { Rule: r.Name, EventBusName: bus })).Targets })))
export const createRule = async (bus: string, name: string, pattern: string, schedule: string, target: string) => {
  await events('PutRule', { Name: name, EventBusName: bus, EventPattern: pattern || undefined, ScheduleExpression: schedule || undefined })
  const fifo = target.includes(':sqs:') && target.endsWith('.fifo')
  if (target) await events('PutTargets', { Rule: name, EventBusName: bus, Targets: [{ Id: 'target-1', Arn: target, SqsParameters: fifo ? { MessageGroupId: name } : undefined }] })
}
export const setRule = (bus: string, name: string, on: boolean) => events(on ? 'EnableRule' : 'DisableRule', { Name: name, EventBusName: bus })
export const deleteRule = async (bus: string, r: Rule) => {
  if (r.targets.length) await events('RemoveTargets', { Rule: r.Name, EventBusName: bus, Ids: r.targets.map(t => t.Id) })
  await events('DeleteRule', { Name: r.Name, EventBusName: bus })
}
export const putEvent = async (bus: string, source: string, type: string, detail: string) => {
  const [e] = (await events('PutEvents', { Entries: [{ EventBusName: bus, Source: source, DetailType: type, Detail: detail }] })).Entries
  if (e.ErrorCode) throw new Error(e.ErrorMessage)
}
export const recentEvents = () => local<SentEvent[]>('events/recent')

export type Attr = Record<string, unknown>
export type Row = Record<string, Attr>
type KeySchema = { AttributeName: string; KeyType: 'HASH' | 'RANGE' }[]
export type Table = {
  TableName: string; TableArn: string; ItemCount: number; TableSizeBytes: number; KeySchema: KeySchema; AttributeDefinitions: { AttributeName: string; AttributeType: string }[]
  GlobalSecondaryIndexes?: { IndexName: string; KeySchema: KeySchema }[]; LocalSecondaryIndexes?: { IndexName: string; KeySchema: KeySchema }[]; StreamSpecification?: { StreamViewType: string }
}
const dynamo = async (op: string, input: unknown) =>
  (await aws('dynamodb', 'POST', '/', input, { 'content-type': 'application/x-amz-json-1.0', 'x-amz-target': `DynamoDB_20120810.${op}` })).json()
export async function listTables(): Promise<string[]> {
  const names: string[] = []
  let from: string | undefined
  do {
    const r = await dynamo('ListTables', { ExclusiveStartTableName: from })
    names.push(...r.TableNames)
    from = r.LastEvaluatedTableName
  } while (from)
  return names
}
export const getTable = async (name: string): Promise<Table> => (await dynamo('DescribeTable', { TableName: name })).Table
export type KeyField = { name: string; type: string }
export const createTable = (name: string, hash: KeyField, range?: KeyField) => dynamo('CreateTable', {
  TableName: name, BillingMode: 'PAY_PER_REQUEST',
  KeySchema: [{ AttributeName: hash.name, KeyType: 'HASH' }, ...(range ? [{ AttributeName: range.name, KeyType: 'RANGE' }] : [])],
  AttributeDefinitions: [hash, ...(range ? [range] : [])].map(k => ({ AttributeName: k.name, AttributeType: k.type })),
})
export const deleteTable = (name: string) => dynamo('DeleteTable', { TableName: name })
export type Page = { Items: Row[]; LastEvaluatedKey?: Row }
/** Reads a page of items: all of them, or those in one partition. */
export const readItems = (t: Table, index: string, partition: string, from?: Row): Promise<Page> => {
  const common = { TableName: t.TableName, IndexName: index || undefined, Limit: 50, ExclusiveStartKey: from }
  if (!partition) return dynamo('Scan', common)
  const schema = [...(t.GlobalSecondaryIndexes ?? []), ...(t.LocalSecondaryIndexes ?? [])].find(i => i.IndexName === index)?.KeySchema ?? t.KeySchema
  const name = schema.find(k => k.KeyType === 'HASH')!.AttributeName
  const type = t.AttributeDefinitions.find(a => a.AttributeName === name)!.AttributeType
  return dynamo('Query', { ...common, KeyConditionExpression: '#k = :v', ExpressionAttributeNames: { '#k': name }, ExpressionAttributeValues: { ':v': { [type]: partition } } })
}
export const putItem = (table: string, item: Row) => dynamo('PutItem', { TableName: table, Item: item })
export const deleteItem = (t: Table, item: Row) => dynamo('DeleteItem', { TableName: t.TableName, Key: Object.fromEntries(t.KeySchema.map(k => [k.AttributeName, item[k.AttributeName]])) })

/** For the services that take a JSON body and name the operation in a header. */
const json = (service: string, target: string) => async (op: string, input: unknown = {}) =>
  (await aws(service, 'POST', '/', input, { 'content-type': 'application/x-amz-json-1.1', 'x-amz-target': `${target}.${op}` })).json()
/** Follows page after page until the list is complete. */
async function everything<T>(call: (token?: string) => Promise<Record<string, unknown>>, list: string, token = 'NextToken'): Promise<T[]> {
  const found: T[] = []
  let next: string | undefined
  do {
    const r = await call(next)
    found.push(...(r[list] as T[]))
    next = r[token] as string | undefined
  } while (next)
  return found
}

const secrets = json('secretsmanager', 'secretsmanager')
export type Secret = { ARN: string; Name: string; Description?: string; LastChangedDate: number; DeletedDate?: number; SecretVersionsToStages: Record<string, string[]> }
export const listSecrets = () => everything<Secret>(NextToken => secrets('ListSecrets', { IncludePlannedDeletion: true, SortOrder: 'asc', NextToken }), 'SecretList')
export const createSecret = (Name: string, SecretString: string, Description: string) => secrets('CreateSecret', { Name, SecretString, Description })
export const readSecret = async (SecretId: string): Promise<string> => { const r = await secrets('GetSecretValue', { SecretId }); return r.SecretString ?? `Binary data, in base64: ${r.SecretBinary}` }
export const writeSecret = (SecretId: string, SecretString: string) => secrets('PutSecretValue', { SecretId, SecretString })
export const deleteSecret = (SecretId: string, now: boolean) => secrets('DeleteSecret', { SecretId, ForceDeleteWithoutRecovery: now || undefined })
export const restoreSecret = (SecretId: string) => secrets('RestoreSecret', { SecretId })

const ssm = json('ssm', 'AmazonSSM')
export type Parameter = { Name: string; Type: string; Version: number; Description?: string; LastModifiedDate: number }
export type ParameterVersion = Parameter & { Value: string; Labels: string[] }
export const listParameters = () => everything<Parameter>(NextToken => ssm('DescribeParameters', { NextToken }), 'Parameters')
export const parameterHistory = (Name: string) => everything<ParameterVersion>(NextToken => ssm('GetParameterHistory', { Name, WithDecryption: true, NextToken }), 'Parameters')
export const putParameter = (Name: string, Value: string, Type?: string) => ssm('PutParameter', { Name, Value, Type, Overwrite: !Type })
export const deleteParameter = (Name: string) => ssm('DeleteParameter', { Name })

const kms = json('kms', 'TrentService')
export type Key = { KeyId: string; Arn: string; Description: string; KeyState: string; KeyUsage: string; KeySpec: string; KeyManager: string; DeletionDate?: number; aliases: string[] }
export const listKeys = async (): Promise<Key[]> => {
  const aliases = await everything<{ AliasName: string; TargetKeyId: string }>(Marker => kms('ListAliases', { Marker }), 'Aliases', 'NextMarker')
  const keys = await everything<{ KeyId: string }>(Marker => kms('ListKeys', { Marker }), 'Keys', 'NextMarker')
  return Promise.all(keys.map(async k => ({ ...(await kms('DescribeKey', { KeyId: k.KeyId })).KeyMetadata, aliases: aliases.filter(a => a.TargetKeyId === k.KeyId).map(a => a.AliasName) })))
}
export const createKey = async (alias: string, spec: string, usage: string): Promise<string> => {
  const id = (await kms('CreateKey', { KeySpec: spec, KeyUsage: usage })).KeyMetadata.KeyId
  if (alias) await kms('CreateAlias', { AliasName: `alias/${alias.replace(/^alias\//, '')}`, TargetKeyId: id })
  return id
}
export const changeKey = (op: 'EnableKey' | 'DisableKey' | 'ScheduleKeyDeletion' | 'CancelKeyDeletion', KeyId: string) => kms(op, { KeyId })
const base64 = (s: string) => btoa(String.fromCharCode(...new TextEncoder().encode(s)))
export const encrypt = async (KeyId: string, plain: string): Promise<string> => (await kms('Encrypt', { KeyId, Plaintext: base64(plain) })).CiphertextBlob
export const decrypt = async (data: string): Promise<string> =>
  new TextDecoder().decode(Uint8Array.from(atob((await kms('Decrypt', { CiphertextBlob: data.trim() })).Plaintext), c => c.charCodeAt(0)))

async function iam(action: string, fields: Record<string, string | undefined> = {}): Promise<Document> {
  const body = new URLSearchParams({ Action: action, Version: '2010-05-08' })
  for (const [k, v] of Object.entries(fields)) if (v) body.set(k, v)
  const authorization = 'AWS4-HMAC-SHA256 Credential=console/20260101/us-east-1/iam/aws4_request, SignedHeaders=host, Signature=0'
  const r = await fetch('/', { method: 'POST', headers: { authorization }, body })
  const doc = new DOMParser().parseFromString(await r.text(), 'text/xml')
  if (!r.ok) throw new Error(doc.querySelector('Message')?.textContent ?? 'The request failed')
  return doc
}
export type Identity = { kind: 'Role' | 'User' | 'Policy'; name: string; arn: string; description: string; document: string }
const pretty = (encoded: string) => { try { return JSON.stringify(JSON.parse(decodeURIComponent(encoded)), null, 2) } catch { return '' } }
export async function listIdentities(): Promise<Identity[]> {
  const lists = [['Role', 'Roles'], ['User', 'Users'], ['Policy', 'Policies']] as const
  const found = await Promise.all(lists.map(async ([kind, many]) => records(await iam(`List${many}`, { MaxItems: '1000' }), many).map(r =>
    ({ kind, name: r[`${kind}Name`], arn: r.Arn, description: r.Description ?? '', document: pretty(r.AssumeRolePolicyDocument ?? '') }))))
  return found.flat()
}
export type Access = { attached: { name: string; arn: string }[]; inline: { name: string; document: string }[]; keys: string[] }
export async function getAccess(i: Identity): Promise<Access> {
  const who = { [`${i.kind}Name`]: i.name }
  const attached = records(await iam(`ListAttached${i.kind}Policies`, who), 'AttachedPolicies').map(p => ({ name: p.PolicyName, arn: p.PolicyArn }))
  const names = [...(await iam(`List${i.kind}Policies`, who)).querySelectorAll('PolicyNames > member')].map(n => n.textContent!)
  const inline = await Promise.all(names.map(async name => ({ name, document: pretty(text(await iam(`Get${i.kind}Policy`, { ...who, PolicyName: name }), 'PolicyDocument')) })))
  const keys = i.kind === 'User' ? records(await iam('ListAccessKeys', who), 'AccessKeyMetadata').map(k => k.AccessKeyId) : []
  return { attached, inline, keys }
}
export const policyText = async (arn: string) => {
  const version = text(await iam('GetPolicy', { PolicyArn: arn }), 'DefaultVersionId')
  return pretty(text(await iam('GetPolicyVersion', { PolicyArn: arn, VersionId: version }), 'Document'))
}
export const createIdentity = (kind: Identity['kind'], name: string, document: string) =>
  iam(`Create${kind}`, { [`${kind}Name`]: name, ...(kind === 'Role' && { AssumeRolePolicyDocument: document }), ...(kind === 'Policy' && { PolicyDocument: document }) })
export const deleteIdentity = (i: Identity) => iam(`Delete${i.kind}`, i.kind === 'Policy' ? { PolicyArn: i.arn } : { [`${i.kind}Name`]: i.name })
export const attachPolicy = (i: Identity, arn: string, on: boolean) => iam(`${on ? 'Attach' : 'Detach'}${i.kind}Policy`, { [`${i.kind}Name`]: i.name, PolicyArn: arn })
export const createAccessKey = async (user: string) => { const d = await iam('CreateAccessKey', { UserName: user }); return { id: text(d, 'AccessKeyId'), secret: text(d, 'SecretAccessKey') } }

export type Fn = { FunctionName: string; FunctionArn: string; Runtime?: string; Handler?: string; Description: string; MemorySize: number; Timeout: number; LastModified: string; PackageType: string; State: string; StateReason?: string; Environment?: { Variables: Record<string, string> }; LoggingConfig?: { LogGroup: string } }
const lambda = async (method: string, path: string, body?: unknown, headers?: Record<string, string>) => aws('lambda', method, path, body, headers)
const FN = '/2015-03-31/functions'
export const listFunctions = () => everything<Fn>(async Marker => (await lambda('GET', `${FN}/?MaxItems=50${Marker ? `&Marker=${Marker}` : ''}`)).json(), 'Functions', 'NextMarker')
export const functionStatus = () => local<Record<string, { running: number; idle: number }>>('lambda/status')
export type Trigger = { UUID: string; EventSourceArn: string; State: string; BatchSize: number; LastProcessingResult?: string }
export async function functionDetail(name: string) {
  const [code, triggers, urls] = await Promise.all([
    lambda('GET', `${FN}/${name}`).then(r => r.json()), lambda('GET', `/2015-03-31/event-source-mappings/?FunctionName=${name}`).then(r => r.json()), lambda('GET', `/2021-10-31/functions/${name}/urls`).then(r => r.json()),
  ])
  return { download: code.Code.Location as string | undefined, image: code.Code.ImageUri as string | undefined, triggers: triggers.EventSourceMappings as Trigger[], urls: (urls.FunctionUrlConfigs as { FunctionUrl: string }[]).map(u => u.FunctionUrl) }
}
export type Ran = { ok: boolean; answer: string; log: string; ms: number }
export async function invokeFunction(name: string, payload: string): Promise<Ran> {
  const began = performance.now()
  const r = await lambda('POST', `${FN}/${name}/invocations`, payload || '{}', { 'x-amz-log-type': 'Tail' })
  const answer = await r.text()
  const log = new TextDecoder().decode(Uint8Array.from(atob(r.headers.get('x-amz-log-result') ?? ''), c => c.charCodeAt(0)))
  return { ok: !r.headers.get('x-amz-function-error'), answer, log, ms: Math.round(performance.now() - began) }
}
export const deleteFunction = (name: string) => lambda('DELETE', `${FN}/${name}`)

/** A zip with one file, stored without compression. */
function zip(name: string, content: string): string {
  const data = new TextEncoder().encode(content), title = new TextEncoder().encode(name)
  let crc = ~0
  for (const b of data) { crc ^= b; for (let i = 0; i < 8; i++) crc = (crc >>> 1) ^ (crc & 1 ? 0xedb88320 : 0) }
  const n = (v: number, size: number) => Array.from({ length: size }, (_, i) => (v >>> (8 * i)) & 255)
  const about = [...n(20, 2), ...n(0, 2), ...n(0, 2), ...n(0, 2), ...n(33, 2), ...n(~crc, 4), ...n(data.length, 4), ...n(data.length, 4), ...n(title.length, 2), ...n(0, 2)]
  const file = [...n(0x04034b50, 4), ...about, ...title, ...data]
  const list = [...n(0x02014b50, 4), ...n(0x0314, 2), ...about, ...n(0, 2), ...n(0, 2), ...n(0, 2), ...n(0o100644 * 65536, 4), ...n(0, 4), ...title]
  const all = [...file, ...list, ...n(0x06054b50, 4), ...n(0, 4), ...n(1, 2), ...n(1, 2), ...n(list.length, 4), ...n(file.length, 4), ...n(0, 2)]
  let s = ''
  for (const b of all) s += String.fromCharCode(b)
  return btoa(s)
}
export const createFunction = (name: string, runtime: string, code: string) => lambda('POST', FN, {
  FunctionName: name, Runtime: runtime, Handler: 'index.handler', Role: 'arn:aws:iam::000000000000:role/local', Timeout: 30,
  Code: { ZipFile: zip(runtime.startsWith('python') ? 'index.py' : 'index.mjs', code) },
})

const logs = json('logs', 'Logs_20140328')
export type LogGroup = { logGroupName: string; storedBytes: number; retentionInDays?: number }
export type LogEvent = { eventId: string; logStreamName: string; timestamp: number; message: string }
export const listLogGroups = () => everything<LogGroup>(nextToken => logs('DescribeLogGroups', { nextToken }), 'logGroups', 'nextToken')
/** The newest events since a moment. */
export const findLogs = async (logGroupName: string, startTime: number, filterPattern: string): Promise<LogEvent[]> =>
  (await everything<LogEvent>(nextToken => logs('FilterLogEvents', { logGroupName, startTime, filterPattern: filterPattern || undefined, nextToken }), 'events', 'nextToken')).slice(-500)
export const deleteLogGroup = (logGroupName: string) => logs('DeleteLogGroup', { logGroupName })

export type HttpApi = { id: string; name: string; kind: 'HTTP' | 'REST' | 'WebSocket'; url: string }
export type Route = { method: string; path: string; to: string; access: string }
export type ApiDetail = { stages: string[]; routes: Route[] }
const gateway = async (path: string, method = 'GET') => aws('apigateway', method, path)
const target = (uri = '') => uri.match(/:function:([^/]+)/)?.[1] ?? uri
export async function listApis(): Promise<HttpApi[]> {
  const [two, one] = await Promise.all([gateway('/v2/apis?maxResults=500').then(r => r.json()), gateway('/restapis?limit=500').then(r => r.json())])
  type Two = { apiId: string; name: string; protocolType: string }
  return [
    ...(two.items as Two[]).map(a => ({ id: a.apiId, name: a.name, kind: a.protocolType === 'HTTP' ? 'HTTP' as const : 'WebSocket' as const })),
    ...((one.item ?? []) as { id: string; name: string }[]).map(a => ({ id: a.id, name: a.name, kind: 'REST' as const })),
  ].map(a => ({ ...a, url: `${a.kind === 'WebSocket' ? location.origin.replace('http', 'ws') : location.origin}/_api/${a.id}` })).sort((a, b) => a.name.localeCompare(b.name))
}
export async function apiDetail(a: HttpApi): Promise<ApiDetail> {
  const get = async (p: string) => (await gateway(p)).json()
  if (a.kind === 'REST') {
    const [stages, resources] = await Promise.all([get(`/restapis/${a.id}/stages`), get(`/restapis/${a.id}/resources?embed=methods&limit=500`)])
    type M = { authorizationType: string; apiKeyRequired?: boolean; methodIntegration?: { type: string; uri?: string } }
    const routes = ((resources.item ?? []) as { path: string; resourceMethods?: Record<string, M> }[]).flatMap(r => Object.entries(r.resourceMethods ?? {}).map(([method, m]) =>
      ({ method, path: r.path, to: m.methodIntegration?.uri ? target(m.methodIntegration.uri) : m.methodIntegration ? 'Fixed answer' : 'Nothing yet', access: [m.authorizationType !== 'NONE' && m.authorizationType, m.apiKeyRequired && 'API key'].filter(Boolean).join(', ') || 'Open' })))
    return { stages: ((stages.item ?? []) as { stageName: string }[]).map(s => s.stageName), routes }
  }
  const [stages, routes, integrations] = await Promise.all(['stages', 'routes', 'integrations'].map(k => get(`/v2/apis/${a.id}/${k}?maxResults=500`)))
  const to = Object.fromEntries((integrations.items as { integrationId: string; integrationUri?: string; integrationSubtype?: string }[]).map(i => [i.integrationId, i.integrationSubtype ?? target(i.integrationUri)]))
  return {
    stages: (stages.items as { stageName: string }[]).map(s => s.stageName),
    routes: (routes.items as { routeKey: string; target?: string; authorizationType?: string }[]).map(r => {
      const [method, path] = r.routeKey.includes(' ') ? r.routeKey.split(' ') : ['', r.routeKey]
      return { method, path, to: to[r.target?.split('/')[1] ?? ''] ?? 'Nothing yet', access: !r.authorizationType || r.authorizationType === 'NONE' ? 'Open' : r.authorizationType }
    }),
  }
}
export const deleteApi = (a: HttpApi) => gateway(a.kind === 'REST' ? `/restapis/${a.id}` : `/v2/apis/${a.id}`, 'DELETE')
export type ApiCall = { id: string; api: string; at: string; method: string; path: string; stage: string; status: number; ms: number }
export const apiCalls = () => local<ApiCall[]>('apigateway/recent')
export async function tryApi(url: string, method: string, body: string) {
  const r = await fetch(url, { method, headers: body ? { 'content-type': 'application/json' } : undefined, body: body || undefined })
  return { status: r.status, headers: [...r.headers].map(([k, v]) => `${k}: ${v}`).join('\n'), body: await r.text() }
}

export type TraceSummary = { Id: string; Duration: number; HasFault: boolean; HasError: boolean; HasThrottle: boolean; Http?: { HttpURL?: string; HttpMethod?: string; HttpStatus?: number }; EntryPoint?: { Name: string } }
export type Segment = { id: string; parent_id?: string; name: string; origin?: string; namespace?: string; start_time: number; end_time?: number; in_progress?: boolean; fault?: boolean; error?: boolean; throttle?: boolean; subsegments?: Segment[]; [k: string]: unknown }
const xray = async (path: string, body: unknown) => (await aws('xray', 'POST', path, body)).json()
export const listTraces = async (FilterExpression: string): Promise<TraceSummary[]> => {
  const now = Date.now() / 1000
  return everything<TraceSummary>(NextToken => xray('/TraceSummaries', { StartTime: now - 6 * 3600, EndTime: now + 60, FilterExpression: FilterExpression || undefined, NextToken }), 'TraceSummaries')
}
export const getTrace = async (id: string): Promise<Segment[]> =>
  ((await xray('/Traces', { TraceIds: [id] })).Traces[0]?.Segments ?? []).map((s: { Document: string }) => JSON.parse(s.Document))

export type Cluster = { clusterArn: string; clusterName: string; runningTasksCount: number; pendingTasksCount: number }
export type Service = { serviceArn: string; serviceName: string; status: string; desiredCount: number; runningCount: number; taskDefinition: string; loadBalancers: { targetGroupArn: string }[]; deployments: { id: string; status: string; rolloutState: string; taskDefinition: string; runningCount: number; desiredCount: number }[]; events: { id: string; createdAt: number; message: string }[] }
export type Container = { name: string; image: string; lastStatus: string; healthStatus: string; exitCode?: number; reason?: string; networkBindings: { containerPort: number; hostPort: number }[] }
export type Task = { taskArn: string; taskDefinitionArn: string; group: string; lastStatus: string; desiredStatus: string; healthStatus: string; createdAt: number; stoppedReason?: string; launchType: string; containers: Container[] }
const ecs = json('ecs', 'AmazonEC2ContainerServiceV20141113')
const some = <T,>(list: T[], size: number) => Array.from({ length: Math.ceil(list.length / size) }, (_, i) => list.slice(i * size, (i + 1) * size))
export const listClusters = async (): Promise<Cluster[]> => {
  const { clusterArns } = await ecs('ListClusters')
  return clusterArns.length ? (await ecs('DescribeClusters', { clusters: clusterArns })).clusters : []
}
export const listServices = async (cluster: string): Promise<Service[]> => {
  const { serviceArns } = await ecs('ListServices', { cluster, maxResults: 100 })
  return (await Promise.all(some(serviceArns, 10).map(services => ecs('DescribeServices', { cluster, services })))).flatMap(r => r.services)
}
export const listTasks = async (cluster: string): Promise<Task[]> => {
  const found = await Promise.all(['RUNNING', 'STOPPED'].map(desiredStatus => ecs('ListTasks', { cluster, desiredStatus })))
  const arns = found.flatMap(f => f.taskArns)
  const tasks: Task[] = (await Promise.all(some(arns, 100).map(tasks => ecs('DescribeTasks', { cluster, tasks })))).flatMap(r => r.tasks)
  return tasks.sort((a, b) => b.createdAt - a.createdAt)
}
export const listDefinitions = async (): Promise<string[]> => (await ecs('ListTaskDefinitions', { sort: 'DESC' })).taskDefinitionArns
export const createCluster = (clusterName: string) => ecs('CreateCluster', { clusterName })
export const deleteCluster = (cluster: string) => ecs('DeleteCluster', { cluster })
export const registerDefinition = async (text: string): Promise<string> => (await ecs('RegisterTaskDefinition', JSON.parse(text))).taskDefinition.taskDefinitionArn
export const runTask = async (cluster: string, taskDefinition: string): Promise<string> => {
  const { taskDefinition: d } = await ecs('DescribeTaskDefinition', { taskDefinition })
  const vpc = d.networkMode === 'awsvpc'
  const r = await ecs('RunTask', { cluster, taskDefinition, launchType: vpc ? 'FARGATE' : 'EC2', ...(vpc && { networkConfiguration: { awsvpcConfiguration: { subnets: ['subnet-local'] } } }) })
  return r.tasks[0].taskArn
}
export const stopTask = (cluster: string, task: string) => ecs('StopTask', { cluster, task, reason: 'Stopped in the web interface' })
export const changeService = (cluster: string, service: string, change: { desiredCount?: number; forceNewDeployment?: boolean }) => ecs('UpdateService', { cluster, service, ...change })
export const deleteService = (cluster: string, service: string) => ecs('DeleteService', { cluster, service, force: true })
export const containerOutput = (task: string, container: string) => local<{ logs: string; docker: string | null }>('ecs/output', 'POST', { task, container })

type Action = { Type: string; TargetGroupArn?: string; ForwardConfig?: { TargetGroups: { TargetGroupArn: string; Weight?: number | string }[] }; RedirectConfig?: { StatusCode: string; Host?: string; Path?: string }; FixedResponseConfig?: { StatusCode: string } }
type Condition = { Field: string; Values?: string[] } & Record<string, unknown>
export type Balancer = {
  arn: string; name: string; dns: string
  listeners: { port: number; protocol: string; rules: { Priority: string; Conditions: Condition[]; Actions: Action[] }[] }[]
  groups: { arn: string; name: string; check: string; targets: { id: string; port: number; state: string; why: string; task: string | null }[] }[]
}
export const listBalancers = () => local<Balancer[]>('elb')

export type Machine = { stateMachineArn: string; name: string; type: string; definition?: string }
export type Execution = { executionArn: string; name: string; status: string; startDate: number; stopDate?: number; error?: string }
export type HistoryEvent = { id: number; previousEventId: number; type: string; timestamp: number } & Record<string, unknown>
export type ExecutionDetail = Execution & { input: string; output?: string; cause?: string; mapRunArn?: string; definition: string; events: HistoryEvent[] }
const states = json('states', 'AWSStepFunctions')
export const listMachines = () => everything<Machine>(nextToken => states('ListStateMachines', { nextToken }), 'stateMachines', 'nextToken')
export const getMachine = (stateMachineArn: string): Promise<Machine> => states('DescribeStateMachine', { stateMachineArn })
export const createMachine = (name: string, type: string, definition: string) => states('CreateStateMachine', { name, type, definition, roleArn: 'arn:aws:iam::000000000000:role/local' })
export const updateMachine = (stateMachineArn: string, definition: string) => states('UpdateStateMachine', { stateMachineArn, definition })
export const deleteMachine = (stateMachineArn: string) => states('DeleteStateMachine', { stateMachineArn })
export const startExecution = async (stateMachineArn: string, input: string): Promise<string> => (await states('StartExecution', { stateMachineArn, input })).executionArn
export const stopExecution = (executionArn: string) => states('StopExecution', { executionArn, cause: 'Stopped in the web interface' })
export const redrive = (executionArn: string) => states('RedriveExecution', { executionArn })
export const listChildren = async (mapRunArn: string): Promise<Execution[]> => (await states('ListExecutions', { mapRunArn })).executions
export const listExecutions = (machine: string) => local<Execution[]>('states/executions', 'POST', { machine })
export const getExecution = (execution: string) => local<ExecutionDetail>('states/execution', 'POST', { execution })

export type Strategy = { strategyId: string; name: string; type: string; namespaces: string[]; status: string }
export type Memory = { id: string; arn: string; status: string; createdAt: number }
export type MemoryDetail = Memory & { name: string; description?: string; eventExpiryDuration: number; strategies: Strategy[] }
export type MemoryRecord = { memoryRecordId: string; content: { text: string }; namespaces: string[]; memoryStrategyId: string; createdAt: number; score?: number }
export type MemoryEvent = { eventId: string; eventTimestamp: number; branch?: { name: string }; payload: { conversational?: { role: string; content: { text: string } }; blob?: unknown }[] }
export type MemoryState = { records: MemoryRecord[]; waiting: { actor: string; session: string }[]; jobs: { jobID: string; failureReason?: string; strategyId: string; sessionId: string; actorId: string }[] }
const part = encodeURIComponent
const core = async (method: string, path: string, body?: unknown) => { const t = await (await agentcore(method, path, body)).text(); return t ? JSON.parse(t) : {} }
export const listMemories = () => everything<Memory>(nextToken => core('POST', '/memories/', { nextToken, maxResults: 100 }), 'memories', 'nextToken')
export const getMemory = async (id: string): Promise<MemoryDetail> => (await core('GET', `/memories/${id}/details`)).memory
export const createMemory = async (name: string, days: number, kinds: string[]): Promise<string> =>
  (await core('POST', '/memories/create', { name, eventExpiryDuration: days, memoryStrategies: kinds.map(k => ({ [k]: { name: k.replace('MemoryStrategy', '') } })) })).memory.id
export const deleteMemory = (id: string) => core('DELETE', `/memories/${id}/delete`)
export const memoryState = (id: string) => local<MemoryState>('agentcore/memory', 'POST', { id })
export const listActors = (id: string) => everything<{ actorId: string }>(nextToken => core('POST', `/memories/${id}/actors`, { nextToken, maxResults: 100 }), 'actorSummaries', 'nextToken')
export const listTalks = (id: string, actor: string) => everything<{ sessionId: string; actorId: string; createdAt: number }>(nextToken => core('POST', `/memories/${id}/actor/${part(actor)}/sessions`, { nextToken, maxResults: 100 }), 'sessionSummaries', 'nextToken')
export const listTalk = async (id: string, actor: string, session: string): Promise<MemoryEvent[]> => (await core('POST', `/memories/${id}/actor/${part(actor)}/sessions/${part(session)}`, { maxResults: 100 })).events.reverse()
export const addMessage = (id: string, actorId: string, sessionId: string, role: string, text: string) =>
  core('POST', `/memories/${id}/events`, { actorId, sessionId, eventTimestamp: Date.now() / 1000, payload: [{ conversational: { role, content: { text } } }] })
export const searchMemory = async (id: string, searchQuery: string): Promise<MemoryRecord[]> => (await core('POST', `/memories/${id}/retrieve`, { namespacePath: '/', searchCriteria: { searchQuery, topK: 20 } })).memoryRecordSummaries
export const deleteRecord = (id: string, record: string) => core('DELETE', `/memories/${id}/memoryRecords/${record}`)
export const retryJob = (id: string, jobId: string) => core('POST', `/memories/${id}/extractionJobs/start`, { extractionJob: { jobId } })

export type ToolGateway = { gatewayId: string; name: string; status: string; authorizerType: string }
export type Tool = { name: string; description: string; inputSchema: { properties?: Record<string, { type?: string; description?: string }>; required?: string[] } }
export type ToolTarget = { targetId: string; name: string; kind: string; status: string; statusReasons?: string[]; tools: Tool[] }
export type ToolCall = { id: string; gateway: string; target: string | null; tool: string | null; at: string; error: string | null }
export const listGateways = () => everything<ToolGateway>(async next => core('GET', `/gateways/?maxResults=100${next ? `&nextToken=${next}` : ''}`), 'items', 'nextToken')
export const createGateway = async (name: string): Promise<string> => (await core('POST', '/gateways/', { name, protocolType: 'MCP', authorizerType: 'NONE', roleArn: 'arn:aws:iam::000000000000:role/local', exceptionLevel: 'DEBUG', protocolConfiguration: { mcp: { searchType: 'SEMANTIC' } } })).gatewayId
export async function deleteGateway(id: string) {
  for (const t of await gatewayTargets(id)) await deleteTarget(id, t.targetId)
  await core('DELETE', `/gateways/${id}/`)
}
export const gatewayTargets = (id: string) => local<ToolTarget[]>('agentcore/gateway', 'POST', { id })
export const addTarget = (id: string, name: string, mcp: Record<string, unknown>) => core('POST', `/gateways/${id}/targets/`, { name, targetConfiguration: { mcp }, ...(mcp.lambda ? { credentialProviderConfigurations: [{ credentialProviderType: 'GATEWAY_IAM_ROLE' }] } : {}) })
export const deleteTarget = (id: string, target: string) => core('DELETE', `/gateways/${id}/targets/${target}/`)
export const syncTarget = (id: string, target: string) => core('PUT', `/gateways/${id}/synchronizeTargets`, { targetIdList: [target] })
export const listToolCalls = () => local<ToolCall[]>('agentcore/calls')
export async function callTool(gateway: string, name: string, args: unknown, token: string): Promise<{ failed: boolean; text: string }> {
  const authorization = token ? `Bearer ${token}` : 'AWS4-HMAC-SHA256 Credential=console/20260101/us-east-1/bedrock-agentcore/aws4_request, SignedHeaders=host, Signature=0'
  const r = await fetch(`/_gateway/${gateway}/mcp`, { method: 'POST', headers: { authorization, 'content-type': 'application/json', accept: 'application/json' }, body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name, arguments: args } }) })
  const v = await r.json()
  if (v.error || !v.result) return { failed: true, text: v.error?.message ?? v.message }
  return { failed: !!v.result.isError, text: v.result.content.map((c: { text?: string }) => c.text ?? JSON.stringify(c)).join('\n') }
}

export type Provider = { name: string; credentialProviderArn: string; credentialProviderVendor?: string; callbackUrl?: string; lastUpdatedTime: number }
export type Workload = { name: string; workloadIdentityArn: string; allowedResourceOauth2ReturnUrls: string[] }
export type Grant = { key: string; provider: string; workload: string; user: string | null; scopes: string; expires: number | null }
const identity = (op: string, body: unknown = {}) => core('POST', `/identities/${op}`, body)
export async function listProviders(): Promise<Provider[]> {
  const get = (op: string) => everything<Provider>(nextToken => identity(op, { nextToken, maxResults: 20 }), 'credentialProviders', 'nextToken')
  const [keys, oauth] = await Promise.all([get('ListApiKeyCredentialProviders'), get('ListOauth2CredentialProviders')])
  return [...keys, ...await Promise.all(oauth.map(async p => ({ ...p, ...await identity('GetOauth2CredentialProvider', { name: p.name }) })))]
}
export const listWorkloads = async (): Promise<Workload[]> => Promise.all((await everything<Workload>(nextToken => identity('ListWorkloadIdentities', { nextToken, maxResults: 20 }), 'workloadIdentities', 'nextToken')).map(w => identity('GetWorkloadIdentity', { name: w.name })))
export const listGrants = () => local<Grant[]>('agentcore/grants')
export const revoke = (id: string) => local<unknown>('agentcore/revoke', 'POST', { id })
export const createKeyProvider = (name: string, apiKey: string) => identity('CreateApiKeyCredentialProvider', { name, apiKey })
export const createOauthProvider = (name: string, discoveryUrl: string, clientId: string, clientSecret: string) =>
  identity('CreateOauth2CredentialProvider', { name, credentialProviderVendor: 'CustomOauth2', oauth2ProviderConfigInput: { customOauth2ProviderConfig: { oauthDiscovery: { discoveryUrl }, clientId, clientSecret } } })
export const deleteProvider = (p: Provider) => identity(p.credentialProviderVendor ? 'DeleteOauth2CredentialProvider' : 'DeleteApiKeyCredentialProvider', { name: p.name })
export const saveReturnUrls = (name: string, allowedResourceOauth2ReturnUrls: string[]) => identity('UpdateWorkloadIdentity', { name, allowedResourceOauth2ReturnUrls })

async function cfn(action: string, fields: Record<string, string | undefined> = {}): Promise<Document> {
  const body = new URLSearchParams({ Action: action, Version: '2010-05-15' })
  for (const [k, v] of Object.entries(fields)) if (v) body.set(k, v)
  const authorization = 'AWS4-HMAC-SHA256 Credential=console/20260101/us-east-1/cloudformation/aws4_request, SignedHeaders=host, Signature=0'
  const r = await fetch('/', { method: 'POST', headers: { authorization }, body })
  const doc = new DOMParser().parseFromString(await r.text(), 'text/xml')
  if (!r.ok) throw new Error(doc.querySelector('Message')?.textContent ?? 'The request failed')
  return doc
}
export type Stack = { StackId: string; StackName: string; StackStatus: string; StackStatusReason?: string; CreationTime: string; LastUpdatedTime?: string; Description?: string }
export type StackDetail = { outputs: Record<string, string>[]; parameters: Record<string, string>[]; resources: Record<string, string>[]; events: Record<string, string>[]; template: string }
export const listStacks = async () => records(await cfn('DescribeStacks'), 'Stacks') as Stack[]
export async function stackDetail(StackName: string): Promise<StackDetail> {
  const [stack, resources, events, template] = await Promise.all(['DescribeStacks', 'DescribeStackResources', 'DescribeStackEvents', 'GetTemplate'].map(a => cfn(a, { StackName })))
  return { outputs: records(stack, 'Outputs'), parameters: records(stack, 'Parameters'), resources: records(resources, 'StackResources'), events: records(events, 'StackEvents'), template: template.querySelector('TemplateBody')?.textContent ?? '' }
}
/** Says yes to every capability, because nothing here can reach a real account. */
const allowed = Object.fromEntries(['CAPABILITY_IAM', 'CAPABILITY_NAMED_IAM', 'CAPABILITY_AUTO_EXPAND'].map((c, i) => [`Capabilities.member.${i + 1}`, c]))
export const createStack = (StackName: string, TemplateBody: string) => cfn('CreateStack', { StackName, TemplateBody, ...allowed })
export const deleteStack = (StackName: string) => cfn('DeleteStack', { StackName })

const ecr = async (operation: string, body: unknown = {}) => (await aws('ecr', 'POST', '/', body, { 'content-type': 'application/x-amz-json-1.1', 'x-amz-target': `AmazonEC2ContainerRegistry_V20150921.${operation}` })).json()
export type Repository = { repositoryName: string; repositoryArn: string; repositoryUri: string; createdAt: number }
export type Image = { imageDigest: string; imageTags?: string[]; imageSizeInBytes?: number; imagePushedAt: number }
export const listRepositories = (): Promise<Repository[]> => everything(nextToken => ecr('DescribeRepositories', { nextToken }), 'repositories', 'nextToken')
export const listImages = (repositoryName: string): Promise<Image[]> => everything(nextToken => ecr('DescribeImages', { repositoryName, nextToken }), 'imageDetails', 'nextToken')
export const createRepository = (repositoryName: string) => ecr('CreateRepository', { repositoryName })
export const deleteRepository = (repositoryName: string) => ecr('DeleteRepository', { repositoryName, force: true })
