"""Every example in the skills has to work as it is, because an AI will copy it."""
import json, os, pathlib, re, subprocess, sys, tempfile

import pytest

ROOT = pathlib.Path(__file__).parents[2]
SKILLS = ROOT / "skills"
FILES = sorted(SKILLS.rglob("*.md"))
DOCKER = subprocess.run(["docker", "info"], capture_output=True).returncode == 0
NODE = ROOT / "tests/e2e"
AGENT = "stuntstack-test-agent:latest"


def blocks(path, language):
    """(what follows the language, code) of each block."""
    return re.findall(rf"^```{language}\b ?([^\n]*)\n(.*?)^```$", path.read_text(), re.S | re.M)


def start(launch, folder, *args):
    process, url = launch(folder, *args)
    env = {k: v for k, v in os.environ.items() if not k.startswith("AWS_")}
    env |= {"AWS_ENDPOINT_URL": url, "AWS_REGION": "us-east-1", "AWS_DEFAULT_REGION": "us-east-1", "AWS_ACCESS_KEY_ID": "test", "AWS_SECRET_ACCESS_KEY": "test",
            "AWS_CONFIG_FILE": os.devnull, "AWS_SHARED_CREDENTIALS_FILE": os.devnull}
    return process, env


def works(command, env, **kw):
    r = subprocess.run(command, env=env, capture_output=True, text=True, timeout=300, **kw)
    assert r.returncode == 0, r.stdout + r.stderr


@pytest.mark.parametrize("path", [f for f in FILES if blocks(f, "python")], ids=lambda p: p.stem if p.stem != "SKILL" else p.parent.name)
def test_python(path, launch, tmp_path):
    if path.stem in ("lambda", "containers", "agents") and not DOCKER:
        pytest.skip("needs Docker")
    process, env = start(launch, tmp_path / "data")
    for about, code in blocks(path, "python"):
        if about == "needs-model":
            compile(code, path.name, "exec")
        elif path.stem == "testing":
            (tmp_path / "conftest.py").write_text(code)
            (tmp_path / "test_it.py").write_text("import boto3\ndef test_it(queue):\n    boto3.client('sqs').send_message(QueueUrl=queue, MessageBody='x')\n")
            # The settings of the terminal must not matter.
            works([sys.executable, "-m", "pytest", "-q", tmp_path], {**env, "STUNTSTACK_TEST_URL": env["AWS_ENDPOINT_URL"], "AWS_ENDPOINT_URL": "http://127.0.0.1:9", "AWS_PROFILE": "none"})
        else:
            if about == "needs-image":
                works(["docker", "build", "-q", "-t", AGENT, ROOT / "tests/python/agent"], os.environ)
                assert "my-agent:latest" in code
                code = code.replace("my-agent:latest", AGENT)
            works([sys.executable, "-c", code], env)


@pytest.mark.parametrize("path", [f for f in FILES if blocks(f, "typescript")], ids=lambda p: p.stem if p.stem != "SKILL" else p.parent.name)
@pytest.mark.skipif(not (NODE / "node_modules").exists(), reason="needs npm --prefix tests/e2e ci")
def test_typescript(path, launch, tmp_path):
    _, env = start(launch, tmp_path)
    for _, code in blocks(path, "typescript"):
        with tempfile.NamedTemporaryFile("w", suffix=".mts", prefix=".skill-", dir=NODE) as f:
            f.write(code)
            f.flush()
            works(["node", "--experimental-strip-types", "--no-warnings", f.name], env)


def test_starting_data(launch, tmp_path):
    [(_, text)] = blocks(SKILLS / "stuntstack-setup/SKILL.md", "json")
    (tmp_path / "seed.json").write_text(text)
    _, env = start(launch, tmp_path / "data", "--seed", tmp_path / "seed.json")
    check = """import boto3
assert boto3.client("s3").get_object(Bucket="uploads", Key="hello.txt")["Body"].read() == b"Hello"
assert len(boto3.client("sqs").list_queues()["QueueUrls"]) == 2
assert boto3.resource("dynamodb").Table("users").get_item(Key={"id": "ann"})["Item"]
boto3.client("secretsmanager").get_secret_value(SecretId="app/database"); boto3.client("ssm").get_parameter(Name="/app/log-level"); boto3.client("iam").get_role(RoleName="app")"""
    works([sys.executable, "-c", check], env)


def test_follow_the_skill_format():
    plugin = json.loads((SKILLS / ".claude-plugin/plugin.json").read_text())
    found = sorted(p.parent.name for p in SKILLS.glob("*/SKILL.md"))
    assert sorted(s.removeprefix("./") for s in plugin["skills"]) == found
    for name in found:
        text = (SKILLS / name / "SKILL.md").read_text()
        head = dict(line.split(": ", 1) for line in text.split("---\n")[1].splitlines())
        assert head["name"] == name and re.fullmatch(r"[a-z0-9]+(-[a-z0-9]+)*", name) and len(name) <= 64
        # Other tools read this as YAML, where ": " would start a new field.
        assert 0 < len(head["description"]) <= 1024 and ": " not in head["description"]
        assert len(text.splitlines()) < 500


def test_links_lead_somewhere():
    for f in [*FILES, ROOT / "docs/ai.md", ROOT / "AGENTS.md", ROOT / "README.md"]:
        for link in re.findall(r"\]\(([^)#]+)(?:#[^)]*)?\)", f.read_text()):
            target = link.split("stuntstack/blob/main/")[-1].split("stuntstack/tree/main/")[-1]
            if target != link or not link.startswith("http"):
                assert ((ROOT if target != link else f.parent) / target).exists(), f"{f.name}: {link}"
