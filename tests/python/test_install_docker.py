"""Runs the installer's Docker step against stand-in commands, so nothing real is installed.

Each fake records its call. The installer is stopped right after the Docker step by a fake
`docker compose version` that fails, which gives a known message."""
import os, pathlib, subprocess

import pytest

SCRIPT = pathlib.Path(__file__).parents[2] / "install.sh"
DOCKER = """if [ "$1" = info ]; then [ -e "$S/running" ] && { [ ! -e "$S/root-only" ] || [ -n "$AS_ROOT" ]; }; exit; fi; exit 1"""


def run(tmp, system, installed=(), files=(), args=("--yes",)):
    bin, state = tmp / "bin", tmp / "state"
    bin.mkdir(), state.mkdir()
    for f in files:
        (state / f).touch()

    def fake(name, body):
        (bin / name).write_text(f'#!/bin/bash\n[ {name} = docker ] || echo "{name} $*" >> "$S/calls"\n{body}\n')
        (bin / name).chmod(0o755)

    for tool in ["dirname", "seq", "sleep", "mkdir", "ln", "rm", "mktemp", "id", "touch", "chmod", "cat", "cp", "bash"]:
        path = subprocess.run(["which", tool], capture_output=True, text=True).stdout.strip()
        (bin / tool).symlink_to(path)
    (state / "docker").write_text(f"#!/bin/bash\n{DOCKER}\n")
    (state / "docker").chmod(0o755)
    put_docker = f'cp "$S/docker" "{bin}/docker"'
    known = {
        "uname": f"echo {system}",
        "docker": DOCKER,
        "brew": f'[ "$1" = --prefix ] && echo /opt/fake || {{ {put_docker}; printf "#!/bin/bash\\necho colima \\$* >> $S/calls; touch $S/running\\n" > "{bin}/colima"; chmod +x "{bin}/colima"; }}',
        "colima": 'touch "$S/running"',
        "open": 'touch "$S/running"',
        "curl": 'exit 0',
        "sh": put_docker,
        "systemctl": 'touch "$S/running"',
        "sudo": 'while [ "${1#--}" != "$1" ]; do shift; done; AS_ROOT=1 "$@"',
    }
    for name in ("uname", *installed):
        fake(name, known[name])
    (tmp / "Docker.app").mkdir()
    env = {"PATH": str(bin), "S": str(state), "HOME": str(tmp), "DOCKER_WAIT_TRIES": "1",
           "DOCKER_APP": str(tmp / ("Docker.app" if "desktop" in files else "none"))}
    p = subprocess.run(["/bin/bash", str(SCRIPT), *args], env=env, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=30)
    calls = (state / "calls").read_text() if (state / "calls").exists() else ""
    return p.stdout + p.stderr, calls


PASSED = "Compose plugin is missing"  # the step after Docker is up


def test_already_running(tmp_path):
    out, calls = run(tmp_path, "Darwin", ["docker"], ["running"])
    assert PASSED in out and "Starting" not in out


def test_mac_starts_docker_desktop(tmp_path):
    out, calls = run(tmp_path, "Darwin", ["docker", "open"], ["desktop"])
    assert "open -gj -a Docker" in calls and PASSED in out


def test_mac_starts_colima(tmp_path):
    out, calls = run(tmp_path, "Darwin", ["docker", "colima"])
    assert "colima start" in calls and PASSED in out


def test_mac_installs_then_starts(tmp_path):
    out, calls = run(tmp_path, "Darwin", ["brew"])
    assert "brew install colima docker docker-compose" in calls and "colima start" in calls and PASSED in out


def test_mac_without_homebrew_explains(tmp_path):
    out, _ = run(tmp_path, "Darwin")
    assert "https://brew.sh" in out


def test_linux_installs_then_starts(tmp_path):
    out, calls = run(tmp_path, "Linux", ["curl", "sudo", "sh", "systemctl"])
    assert "get.docker.com" in calls and "systemctl enable --now docker" in calls and PASSED in out


def test_linux_running_but_needs_root(tmp_path):
    out, calls = run(tmp_path, "Linux", ["docker", "sudo", "systemctl"], ["running", "root-only"])
    assert "usermod -aG docker" in out and "systemctl enable" not in calls and PASSED in out


def test_reports_docker_that_never_starts(tmp_path):
    (tmp_path / "x").mkdir()
    out, _ = run(tmp_path / "x", "Darwin", ["docker"])
    assert "nothing to run it" in out


def test_nothing_to_uninstall(tmp_path):
    out, calls = run(tmp_path, "Darwin", ["brew"], args=("--uninstall", "--yes"))
    assert "nothing to remove" in out and "install" not in calls
