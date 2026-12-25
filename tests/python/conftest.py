"""Starts a fresh emulator. Endpoint and credentials are fixed here, so tests never reach AWS."""
import os, pathlib, re, subprocess

import boto3, pytest

ROOT = pathlib.Path(__file__).parents[2]
BIN = os.environ.get("EMULATOR_BIN", str(ROOT / "target/debug/stuntstack"))


@pytest.fixture(scope="session")
def launch():
    running = []

    def run(data, *args, **env):
        p = subprocess.Popen([BIN, "--port", "0", "--data-dir", str(data), *map(str, args)], stdout=subprocess.PIPE, text=True, env={**os.environ, **env})
        running.append(p)
        line = p.stdout.readline()
        found = re.search(r"http://[\d.:]+", line)
        assert found, f"emulator did not start: {line!r}"
        # Keep the pipe from filling up.
        import threading
        threading.Thread(target=lambda: [None for _ in p.stdout], daemon=True).start()
        return p, found[0]

    yield run
    for p in running:
        p.terminate()
        p.wait(10)


@pytest.fixture(scope="session")
def endpoint(launch, tmp_path_factory):
    return launch(tmp_path_factory.mktemp("data"))[1]


def client(name, endpoint, region="us-east-1", **kw):
    return boto3.client(name, endpoint_url=endpoint, region_name=region, aws_access_key_id="test", aws_secret_access_key="test", **kw)


@pytest.fixture(scope="session")
def s3(endpoint):
    return client("s3", endpoint)


@pytest.fixture
def bucket(s3, request):
    name = re.sub(r"[^a-z0-9-]", "-", request.node.name.lower())[:60].strip("-")
    s3.create_bucket(Bucket=name)
    return name
