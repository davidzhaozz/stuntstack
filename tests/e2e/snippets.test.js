// The code shown on empty pages has to work as it is.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/stuntstack', import.meta.url).pathname
const python = new URL('../python/.venv/bin/python', import.meta.url).pathname
const source = readFileSync(new URL('../../web/src/services.tsx', import.meta.url), 'utf8')
const codes = kind => [...source.matchAll(new RegExp(`\\b${kind}: (\`[^\`]*\`)`, 'g'))].map(m => new Function(`return ${m[1]}`)())
const data = mkdtempSync(join(tmpdir(), 'stuntstack-snippets-'))
let proc, env

before(async () => {
  proc = spawn(BIN, ['--port', '0', '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
  const url = await new Promise(r => proc.stdout.on('data', d => { const m = `${d}`.match(/http:\/\/[\d.:]+/); if (m) r(m[0]) }))
  env = { PATH: process.env.PATH, HOME: data, AWS_ENDPOINT_URL: url, AWS_REGION: 'us-east-1', AWS_DEFAULT_REGION: 'us-east-1', AWS_ACCESS_KEY_ID: 'test', AWS_SECRET_ACCESS_KEY: 'test' }
  const made = spawnSync(process.execPath, ['--input-type=module', '-e', `
    import { Lambda } from '@aws-sdk/client-lambda'
    await new Lambda({}).createFunction({ FunctionName: 'my-function', PackageType: 'Image', Code: { ImageUri: 'none' }, Role: 'arn:aws:iam::000000000000:role/any' })`], { env, cwd: import.meta.dirname, encoding: 'utf8' })
  assert.equal(made.status, 0, made.stderr)
})
after(async () => { await new Promise(r => { proc.on('exit', r); proc.kill() }); rmSync(data, { recursive: true }) })

const run = (command, args) => new Promise(done => { const p = spawn(command, args, { env, cwd: import.meta.dirname }); let err = ''; p.stderr.on('data', d => { err += d }); p.on('exit', code => done(code ? err : '')) })

test('python', { skip: !existsSync(python) && 'needs the Python tests set up' }, async () => {
  const all = codes('python')
  assert.ok(all.length >= 11)
  for (const [i, err] of (await Promise.all(all.map(c => run(python, ['-c', c])))).entries()) assert.equal(err, '', all[i])
})
test('typescript', async () => {
  const all = codes('typescript')
  assert.ok(all.length >= 11)
  // Another region, so the names from the Python examples are free. Buckets share theirs across regions.
  env.AWS_REGION = 'eu-west-1'
  const files = all.map((c, i) => { const f = join(import.meta.dirname, `.snippet-${i}.mts`); writeFileSync(f, c.replaceAll('my-app-uploads', 'my-app-uploads-2')); return f })
  try {
    for (const [i, err] of (await Promise.all(files.map(f => run(process.execPath, ['--experimental-strip-types', '--no-warnings', f])))).entries()) assert.equal(err, '', all[i])
  } finally { files.forEach(f => rmSync(f)) }
})
