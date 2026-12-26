# Automated tests and build pipelines

Test against the emulator instead of mocking the SDK. Then the test also covers serialization, error codes, triggers and timing.

## pytest

Put this in `conftest.py`. It makes every test use the emulator, whatever the terminal is set to, so a test can never reach real AWS:

```python
import os, urllib.request, uuid

import boto3, pytest

LOCAL = os.environ.get("STUNTSTACK_TEST_URL", "http://127.0.0.1:4566")


@pytest.fixture(scope="session", autouse=True)
def local_aws():
    for name in [n for n in os.environ if n.startswith("AWS_")]:
        del os.environ[name]
    os.environ.update(AWS_ENDPOINT_URL=LOCAL, AWS_REGION="us-east-1", AWS_DEFAULT_REGION="us-east-1", AWS_ACCESS_KEY_ID="test", AWS_SECRET_ACCESS_KEY="test")
    try:
        urllib.request.urlopen(LOCAL + "/_health", timeout=3)
    except OSError:
        pytest.exit("Stuntstack is not running. Start it with: docker compose up -d", 1)


@pytest.fixture
def queue():
    sqs = boto3.client("sqs")
    url = sqs.create_queue(QueueName=f"test-{uuid.uuid4().hex[:8]}")["QueueUrl"]
    yield url
    sqs.delete_queue(QueueUrl=url)
```

Fixtures run after test files are imported. If the application creates its clients when it is imported, move the lines of `local_aws` to the top of `conftest.py`, outside any function.

## Node.js

```typescript
import { SQS } from '@aws-sdk/client-sqs'
import { randomUUID } from 'node:crypto'
import { after, test } from 'node:test'
import assert from 'node:assert/strict'

assert.match(process.env.AWS_ENDPOINT_URL ?? '', /^http:\/\/(127\.0\.0\.1|localhost):/, 'Set AWS_ENDPOINT_URL to Stuntstack first')

const sqs = new SQS({})
const { QueueUrl } = await sqs.createQueue({ QueueName: `test-${randomUUID().slice(0, 8)}` })
after(() => sqs.deleteQueue({ QueueUrl }))

test('a message arrives', async () => {
  await sqs.sendMessage({ QueueUrl, MessageBody: 'hello' })
  const { Messages } = await sqs.receiveMessage({ QueueUrl, WaitTimeSeconds: 5 })
  assert.equal(Messages?.[0].Body, 'hello')
})
```

## In a build pipeline

On a Linux machine with Docker, before the tests:

```sh
git clone --depth 1 https://github.com/davidzhaozz/stuntstack.git "$HOME/stuntstack"
(cd "$HOME/stuntstack" && bash install.sh --yes --no-open)
```

This builds the emulator from source, which takes several minutes. Keep the built image `stuntstack:local` between runs if the pipeline can.

## Good habits

- Give everything a unique name, so tests can run at the same time and next to the person's own data.
- Never delete all data to get a clean start. The person may be using the emulator for other things.
- For something that happens later, such as a trigger or an event, ask again until a deadline instead of sleeping once.
