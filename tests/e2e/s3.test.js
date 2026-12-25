// Drives a freshly started emulator with the real AWS SDK.
// Endpoint and credentials are fixed here, so these tests can never reach AWS.
import { after, before, test } from 'node:test'
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtempSync, readdirSync, rmSync } from 'node:fs'
import { createHash, randomBytes } from 'node:crypto'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import * as S3 from '@aws-sdk/client-s3'
import { STSClient, GetCallerIdentityCommand } from '@aws-sdk/client-sts'
import { Upload } from '@aws-sdk/lib-storage'
import { getSignedUrl } from '@aws-sdk/s3-request-presigner'

const BIN = process.env.EMULATOR_BIN ?? new URL('../../target/debug/stuntstack', import.meta.url).pathname
const data = mkdtempSync(join(tmpdir(), 'stuntstack-test-'))
const credentials = { accessKeyId: 'test', secretAccessKey: 'test' }
let proc, endpoint, s3

async function start() {
  proc = spawn(BIN, ['--port', '0', '--data-dir', data], { stdio: ['ignore', 'pipe', 'inherit'] })
  endpoint = await new Promise((resolve, reject) => {
    let out = ''
    proc.stdout.on('data', d => { out += d; const m = out.match(/http:\/\/[\d.:]+/); if (m) resolve(m[0]) })
    proc.on('exit', c => reject(new Error(`emulator exited with ${c}`)))
  })
  s3 = new S3.S3Client({ endpoint, region: 'us-east-1', credentials })
}
const stop = signal => new Promise(r => { proc.removeAllListeners('exit'); proc.on('exit', r); s3.destroy(); proc.kill(signal) })
const send = (name, input) => s3.send(new S3[`${name}Command`](input))
const text = r => r.Body.transformToString()
const fails = (p, name) => assert.rejects(p, e => { assert.equal(e.name, name); return true })
let n = 0
const bucket = async () => { const Bucket = `test-${++n}`; await send('CreateBucket', { Bucket }); return Bucket }

before(start)
after(async () => { await stop('SIGTERM'); rmSync(data, { recursive: true }) })

test('objects keep their body, headers and metadata', async () => {
  const Bucket = await bucket()
  const Key = 'a dir/ü + & <x>?.txt'
  const put = await send('PutObject', { Bucket, Key, Body: 'hello', ContentType: 'text/plain', CacheControl: 'no-store', Metadata: { who: 'me' }, Tagging: 'a=1&b=2' })
  assert.equal(put.ETag, `"${createHash('md5').update('hello').digest('hex')}"`)
  const got = await send('GetObject', { Bucket, Key })
  assert.equal(await text(got), 'hello')
  assert.deepEqual([got.ContentType, got.CacheControl, got.Metadata, got.TagCount], ['text/plain', 'no-store', { who: 'me' }, 2])
  const head = await send('HeadObject', { Bucket, Key })
  assert.equal(head.ContentLength, 5)
  assert.equal((await send('ListObjectsV2', { Bucket })).Contents[0].Key, Key)
  assert.equal((await send('ListObjectsV2', { Bucket, EncodingType: 'url' })).Contents[0].Key, 'a%20dir/%C3%BC%20%2B%20%26%20%3Cx%3E%3F.txt')
  assert.deepEqual((await send('GetObjectTagging', { Bucket, Key })).TagSet, [{ Key: 'a', Value: '1' }, { Key: 'b', Value: '2' }])
  await send('DeleteObject', { Bucket, Key })
  await fails(send('GetObject', { Bucket, Key }), 'NoSuchKey')
  await fails(send('HeadObject', { Bucket, Key }), 'NotFound')
})

test('empty objects, ranges and conditional requests', async () => {
  const Bucket = await bucket()
  await send('PutObject', { Bucket, Key: 'empty', Body: '' })
  assert.equal(await text(await send('GetObject', { Bucket, Key: 'empty' })), '')
  const { ETag } = await send('PutObject', { Bucket, Key: 'k', Body: '0123456789' })
  const part = await send('GetObject', { Bucket, Key: 'k', Range: 'bytes=2-4' })
  assert.deepEqual([await text(part), part.ContentRange], ['234', 'bytes 2-4/10'])
  await fails(send('GetObject', { Bucket, Key: 'k', Range: 'bytes=50-' }), 'InvalidRange')
  await assert.rejects(send('GetObject', { Bucket, Key: 'k', IfNoneMatch: ETag }), e => e.$metadata.httpStatusCode === 304)
  await fails(send('GetObject', { Bucket, Key: 'k', IfMatch: '"nope"' }), 'PreconditionFailed')
  await fails(send('PutObject', { Bucket, Key: 'k', Body: 'x', IfNoneMatch: '*' }), 'PreconditionFailed')
  const race = await Promise.allSettled(Array.from({ length: 10 }, (_, i) => send('PutObject', { Bucket, Key: 'race', Body: `${i}`, IfNoneMatch: '*' })))
  assert.equal(race.filter(r => r.status === 'fulfilled').length, 1)
})

test('every checksum algorithm is verified', async () => {
  const Bucket = await bucket()
  for (const alg of ['CRC32', 'CRC32C', 'SHA1', 'SHA256', 'CRC64NVME']) {
    try {
      await send('PutObject', { Bucket, Key: alg, Body: 'data', ChecksumAlgorithm: alg })
    } catch (e) {
      // The JS SDK needs an optional native package to compute this one itself.
      if (alg === 'CRC64NVME' && /crc64/i.test(e.message)) continue
      throw e
    }
    assert.equal(await text(await send('GetObject', { Bucket, Key: alg, ChecksumMode: 'ENABLED' })), 'data')
  }
  await fails(send('PutObject', { Bucket, Key: 'bad', Body: 'data', ChecksumSHA256: createHash('sha256').update('other').digest('base64') }), 'BadDigest')
  await fails(send('HeadObject', { Bucket, Key: 'bad' }), 'NotFound')
})

test('listing pages through keys and common prefixes', async () => {
  const Bucket = await bucket()
  const keys = ['a.txt', 'b/1', 'b/2', 'b/3', 'c.txt', 'd/1', 'd/x/1', 'e.txt', 'z/']
  await Promise.all(keys.map(Key => send('PutObject', { Bucket, Key, Body: Key })))
  for (const MaxKeys of [1, 2, 3, 100]) {
    const seen = [], rolled = []
    for await (const p of S3.paginateListObjectsV2({ client: s3 }, { Bucket, MaxKeys })) seen.push(...(p.Contents ?? []).map(c => c.Key))
    assert.deepEqual(seen, keys)
    for await (const p of S3.paginateListObjectsV2({ client: s3 }, { Bucket, MaxKeys, Delimiter: '/' })) {
      rolled.push(...(p.Contents ?? []).map(c => c.Key), ...(p.CommonPrefixes ?? []).map(c => c.Prefix))
    }
    assert.deepEqual(rolled.sort(), ['a.txt', 'b/', 'c.txt', 'd/', 'e.txt', 'z/'])
    const v1 = []
    let Marker
    do {
      const p = await send('ListObjects', { Bucket, MaxKeys, Delimiter: '/', Marker })
      v1.push(...(p.Contents ?? []).map(c => c.Key), ...(p.CommonPrefixes ?? []).map(c => c.Prefix))
      Marker = p.NextMarker
    } while (Marker)
    assert.deepEqual(v1.sort(), rolled)
  }
  const d = await send('ListObjectsV2', { Bucket, Prefix: 'd/', Delimiter: '/' })
  assert.deepEqual([d.Contents.map(c => c.Key), d.CommonPrefixes], [['d/1'], [{ Prefix: 'd/x/' }]])
  const del = await send('DeleteObjects', { Bucket, Delete: { Objects: keys.map(Key => ({ Key })) } })
  assert.equal(del.Deleted.length, keys.length)
  await send('DeleteBucket', { Bucket })
})

test('multipart uploads', async () => {
  const Bucket = await bucket()
  const Body = randomBytes(12 * 1024 * 1024)
  await new Upload({ client: s3, params: { Bucket, Key: 'big', Body, ContentType: 'video/mp4' } }).done()
  const got = await send('GetObject', { Bucket, Key: 'big' })
  assert.match(got.ETag, /-3"$/)
  assert.equal(got.ContentType, 'video/mp4')
  assert.ok(Buffer.from(await got.Body.transformToByteArray()).equals(Body))

  const { UploadId } = await send('CreateMultipartUpload', { Bucket, Key: 'm' })
  const one = await send('UploadPart', { Bucket, Key: 'm', UploadId, PartNumber: 1, Body: 'small' })
  const two = await send('UploadPartCopy', { Bucket, Key: 'm', UploadId, PartNumber: 2, CopySource: `${Bucket}/big`, CopySourceRange: 'bytes=0-9' })
  assert.deepEqual((await send('ListParts', { Bucket, Key: 'm', UploadId })).Parts.map(p => p.Size), [5, 10])
  assert.equal((await send('ListMultipartUploads', { Bucket })).Uploads.length, 1)
  const complete = Parts => send('CompleteMultipartUpload', { Bucket, Key: 'm', UploadId, MultipartUpload: { Parts } })
  const parts = [{ PartNumber: 1, ETag: one.ETag }, { PartNumber: 2, ETag: two.CopyPartResult.ETag }]
  await fails(complete(parts), 'EntityTooSmall')
  await fails(complete(parts.toReversed()), 'InvalidPartOrder')
  await fails(complete([{ PartNumber: 1, ETag: '"bad"' }]), 'InvalidPart')
  await complete([parts[0]])
  assert.equal(await text(await send('GetObject', { Bucket, Key: 'm' })), 'small')
  const other = await send('CreateMultipartUpload', { Bucket, Key: 'gone' })
  await send('AbortMultipartUpload', { Bucket, Key: 'gone', UploadId: other.UploadId })
  await fails(send('ListParts', { Bucket, Key: 'gone', UploadId: other.UploadId }), 'NoSuchUpload')
})

test('versioning', async () => {
  const Bucket = await bucket(), Key = 'k'
  await send('PutObject', { Bucket, Key, Body: 'before' })
  await send('PutBucketVersioning', { Bucket, VersioningConfiguration: { Status: 'Enabled' } })
  const v1 = await send('PutObject', { Bucket, Key, Body: 'one' })
  await send('PutObject', { Bucket, Key, Body: 'two' })
  assert.equal(await text(await send('GetObject', { Bucket, Key, VersionId: v1.VersionId })), 'one')
  const marker = await send('DeleteObject', { Bucket, Key })
  assert.equal(marker.DeleteMarker, true)
  await fails(send('GetObject', { Bucket, Key }), 'NoSuchKey')
  assert.equal((await send('ListObjectsV2', { Bucket })).KeyCount, 0)
  const all = []
  let KeyMarker, VersionIdMarker, more = true
  while (more) {
    const p = await send('ListObjectVersions', { Bucket, MaxKeys: 1, KeyMarker, VersionIdMarker })
    all.push(...(p.Versions ?? []), ...(p.DeleteMarkers ?? []))
    ;({ NextKeyMarker: KeyMarker, NextVersionIdMarker: VersionIdMarker, IsTruncated: more } = p)
  }
  assert.equal(all.length, 4)
  assert.deepEqual(all.filter(v => v.IsLatest).map(v => v.VersionId), [marker.VersionId])
  await send('DeleteObject', { Bucket, Key, VersionId: marker.VersionId })
  assert.equal(await text(await send('GetObject', { Bucket, Key })), 'two')
  assert.equal(await text(await send('GetObject', { Bucket, Key, VersionId: 'null' })), 'before')
  await fails(send('DeleteBucket', { Bucket }), 'BucketNotEmpty')
})

test('copying, storage classes and Glacier restore', async () => {
  const Bucket = await bucket()
  await send('PutObject', { Bucket, Key: 'src', Body: 'film', Metadata: { a: '1' } })
  await send('CopyObject', { Bucket, Key: 'dst', CopySource: `${Bucket}/src` })
  assert.deepEqual((await send('HeadObject', { Bucket, Key: 'dst' })).Metadata, { a: '1' })
  await fails(send('CopyObject', { Bucket, Key: 'src', CopySource: `${Bucket}/src` }), 'InvalidRequest')
  await send('CopyObject', { Bucket, Key: 'src', CopySource: `${Bucket}/src`, StorageClass: 'DEEP_ARCHIVE' })
  await fails(send('GetObject', { Bucket, Key: 'src' }), 'InvalidObjectState')
  await send('RestoreObject', { Bucket, Key: 'src', RestoreRequest: { Days: 1 } })
  assert.match((await send('HeadObject', { Bucket, Key: 'src' })).Restore, /ongoing-request="false"/)
  assert.equal(await text(await send('GetObject', { Bucket, Key: 'src' })), 'film')
})

test('presigned URLs work and expire', async () => {
  const Bucket = await bucket()
  const url = await getSignedUrl(s3, new S3.PutObjectCommand({ Bucket, Key: 'up' }), { expiresIn: 60 })
  const headers = { origin: 'http://localhost:3000' }
  const put = await fetch(url, { method: 'PUT', body: 'from browser', headers })
  assert.deepEqual([put.status, put.headers.get('access-control-allow-origin')], [200, headers.origin])
  const get = new S3.GetObjectCommand({ Bucket, Key: 'up', ResponseContentDisposition: 'attachment' })
  const res = await fetch(await getSignedUrl(s3, get, { expiresIn: 60 }))
  assert.deepEqual([await res.text(), res.headers.get('content-disposition')], ['from browser', 'attachment'])
  const old = await getSignedUrl(s3, get, { expiresIn: 60, signingDate: new Date(Date.now() - 3600e3) })
  assert.equal((await fetch(old)).status, 403)
  assert.equal((await fetch(url, { method: 'PUT', body: 'x', headers: { origin: 'https://evil.example' } })).status, 403)
})

test('bucket settings round-trip and defaults match AWS', async () => {
  const Bucket = await bucket()
  await fails(send('GetBucketCors', { Bucket }), 'NoSuchCORSConfiguration')
  const CORSRules = [{ AllowedMethods: ['GET'], AllowedOrigins: ['*'] }]
  await send('PutBucketCors', { Bucket, CORSConfiguration: { CORSRules } })
  assert.deepEqual((await send('GetBucketCors', { Bucket })).CORSRules, CORSRules)
  await fails(send('CreateBucket', { Bucket: 'Bad_Name' }), 'InvalidBucketName')
  await fails(send('ListObjectsV2', { Bucket: 'missing-bucket' }), 'NoSuchBucket')
})

test('unsupported calls say so instead of pretending', async () => {
  const Bucket = await bucket()
  await send('PutObject', { Bucket, Key: 'k', Body: 'safe' })
  await fails(send('PutObjectAcl', { Bucket, Key: 'k', ACL: 'private' }), 'NotImplemented')
  assert.equal(await text(await send('GetObject', { Bucket, Key: 'k' })), 'safe')
  // A service that does not exist here.
  const r = await fetch(endpoint, { method: 'POST', body: '{}', headers: { 'x-amz-target': 'Kinesis_20131202.ListStreams', authorization: 'AWS4-HMAC-SHA256 Credential=test/20260101/us-east-1/kinesis/aws4_request, SignedHeaders=host, Signature=0' } })
  assert.equal(r.status, 501)
  assert.match(await r.text(), /NotImplemented/)
})

test('sts reports the local account', async () => {
  const sts = new STSClient({ endpoint, region: 'us-east-1', credentials })
  assert.equal((await sts.send(new GetCallerIdentityCommand({}))).Account, '000000000000')
})

test('data survives a hard kill, and leaves no stray files', async () => {
  const Bucket = await bucket()
  await send('PutObject', { Bucket, Key: 'k', Body: 'one' })
  await send('PutObject', { Bucket, Key: 'k', Body: 'two' })
  await stop('SIGKILL')
  await start()
  assert.equal(await text(await send('GetObject', { Bucket, Key: 'k' })), 'two')
  const blobs = () => readdirSync(join(data, 's3/blobs')).length
  const before = blobs()
  await send('PutObject', { Bucket, Key: 'k', Body: 'three' })
  assert.equal(blobs(), before)
  await send('DeleteObject', { Bucket, Key: 'k' })
  assert.equal(blobs(), before - 1)
})
