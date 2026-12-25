// KMS, secrets, parameters and roles through the TypeScript SDK.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { CreateRoleCommand, GetRoleCommand, IAMClient, NoSuchEntityException } from '@aws-sdk/client-iam'
import { CreateKeyCommand, DecryptCommand, EncryptCommand, KMSClient } from '@aws-sdk/client-kms'
import { CreateSecretCommand, GetSecretValueCommand, ResourceNotFoundException, SecretsManagerClient } from '@aws-sdk/client-secrets-manager'
import { GetParameterCommand, ParameterNotFound, PutParameterCommand, SSMClient } from '@aws-sdk/client-ssm'
import { AssumeRoleCommand, GetCallerIdentityCommand, STSClient } from '@aws-sdk/client-sts'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/stuntstack', import.meta.url).pathname
const data = mkdtempSync(join(tmpdir(), 'stuntstack-security-'))
let proc, options
before(async () => {
  proc = spawn(BIN, ['--port', '0', '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
  const endpoint = await new Promise(r => proc.stdout.on('data', d => { const m = `${d}`.match(/http:\/\/[\d.:]+/); if (m) r(m[0]) }))
  options = { endpoint, region: 'us-east-1', credentials: { accessKeyId: 'test', secretAccessKey: 'test' } }
})
after(async () => { await new Promise(r => { proc.on('exit', r); proc.kill() }); rmSync(data, { recursive: true }) })

test('KMS round trip', async () => {
  const c = new KMSClient(options)
  const { KeyMetadata } = await c.send(new CreateKeyCommand({}))
  assert.ok(KeyMetadata.CreationDate instanceof Date)
  const { CiphertextBlob } = await c.send(new EncryptCommand({ KeyId: KeyMetadata.Arn, Plaintext: Buffer.from('hi') }))
  assert.equal(Buffer.from((await c.send(new DecryptCommand({ CiphertextBlob }))).Plaintext).toString(), 'hi')
})
test('secrets and parameters, with typed errors', async () => {
  const s = new SecretsManagerClient(options), p = new SSMClient(options)
  await s.send(new CreateSecretCommand({ Name: 'a', SecretString: 'x' }))
  assert.equal((await s.send(new GetSecretValueCommand({ SecretId: 'a' }))).SecretString, 'x')
  await assert.rejects(s.send(new GetSecretValueCommand({ SecretId: 'b' })), ResourceNotFoundException)
  await p.send(new PutParameterCommand({ Name: '/a', Value: 'v', Type: 'SecureString' }))
  assert.equal((await p.send(new GetParameterCommand({ Name: '/a', WithDecryption: true }))).Parameter.Value, 'v')
  await assert.rejects(p.send(new GetParameterCommand({ Name: '/b' })), ParameterNotFound)
})
test('assume a role', async () => {
  const c = new IAMClient(options)
  const AssumeRolePolicyDocument = JSON.stringify({ Statement: [{ Effect: 'Allow', Principal: '*', Action: 'sts:AssumeRole' }] })
  const { Role } = await c.send(new CreateRoleCommand({ RoleName: 'r', AssumeRolePolicyDocument }))
  await assert.rejects(c.send(new GetRoleCommand({ RoleName: 'none' })), NoSuchEntityException)
  const { Credentials: k } = await new STSClient(options).send(new AssumeRoleCommand({ RoleArn: Role.Arn, RoleSessionName: 'me' }))
  const me = new STSClient({ ...options, credentials: { accessKeyId: k.AccessKeyId, secretAccessKey: k.SecretAccessKey, sessionToken: k.SessionToken } })
  assert.match((await me.send(new GetCallerIdentityCommand({}))).Arn, /assumed-role\/r\/me$/)
})
