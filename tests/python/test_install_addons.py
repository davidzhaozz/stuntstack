"""The installer's add-on step: costs are shown and nothing downloads without agreement.

Docker is a stand-in, and every case stops before the installer writes anything."""
import os, pathlib, pty, select, subprocess, time

import pytest

SCRIPT = pathlib.Path(__file__).parents[2] / "install.sh"


@pytest.fixture
def env(tmp_path):
    def make(memory_mb=8000, free_mb=100_000, downloaded=""):
        fakes = {
            "docker": f'''case "$*" in
  "info --format"*) echo {memory_mb * 1048576} ;;
  info|"compose version") ;;
  *"config --images"*) while [ "$1" != --profile ]; do shift; done; echo stuntstack:local; echo "$2:1" ;;
  "image inspect"*) case ",{downloaded}," in *",${{3%:1}},"*) ;; *) exit 1 ;; esac ;;
  *) echo "UNEXPECTED docker $*" >> "{tmp_path}/calls"; exit 1 ;;
esac''',
            "df": f'printf "Filesystem 1M Used Available Capacity Mounted\\nx 1 1 {free_mb} 1%% /\\n"',
        }
        for name, body in fakes.items():
            (tmp_path / name).write_text(f"#!/bin/bash\n{body}\n")
            (tmp_path / name).chmod(0o755)
        return {**os.environ, "PATH": f"{tmp_path}:{os.environ['PATH']}"}
    return make


def unattended(env, addons):
    p = subprocess.run(["/bin/bash", str(SCRIPT), "--yes", "--with", addons], env=env, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=30)
    return p.returncode, p.stdout + p.stderr


def test_too_little_disk(env):
    code, out = unattended(env(free_mb=6000), "opensearch,kafka")
    assert code and "WARNING: this will use a lot more disk space." in out
    assert "about 2.6 GB" in out and "not enough free space" in out


def test_only_new_downloads_are_counted(env):
    _, out = unattended(env(free_mb=5000, downloaded="opensearch"), "opensearch,valkey")
    assert "To download:   valkey" in out and "about 0.1 GB, before any data" in out


def test_too_little_memory(env):
    code, out = unattended(env(memory_mb=1500), "opensearch")
    assert code and "only has 1.5 GB" in out


def test_unknown_name(env):
    code, out = unattended(env(), "kafaka")
    assert code and "no add-on called 'kafaka'" in out


def test_saying_no_downloads_nothing_and_asks_again(env, tmp_path):
    e = env()
    pid, fd = pty.fork()
    if pid == 0:
        os.execve("/bin/bash", ["bash", str(SCRIPT)], e)
    out, end = "", time.time() + 20

    def until(text, count=1):
        nonlocal out
        while out.count(text) < count:
            assert time.time() < end, out
            if select.select([fd], [], [], 1)[0]:
                out += os.read(fd, 4096).decode()

    try:
        until("or none [")
        os.write(fd, b"1 2\n")
        until("Download them? [y/N]:")
        assert "about 2.6 GB" in out and "It keeps growing" in out
        os.write(fd, b"\n")
        until("or none [", 2)
    finally:
        os.kill(pid, 15), os.close(fd), os.waitpid(pid, 0)
    assert not (tmp_path / "calls").exists()
