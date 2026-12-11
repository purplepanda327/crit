"""Exercise a packaged Crit launcher's public and window-owned commands offline."""
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def check_desktop_lease(binary, directory, env):
    release = directory.parent / f"build-1-{'b' * 40}" / "crit"
    release.parent.mkdir(mode=0o700)
    shutil.copy(binary, release)
    python = directory / "python3"
    python.write_text(f"#!{sys.executable}\n" + """\
import fcntl, os, subprocess, sys
fd = int(os.environ["CRIT_DESKTOP_EXE_FD"])
assert os.path.samefile(sys.argv[4], fd)
with open(sys.argv[4], "rb") as exe:
    try:
        fcntl.flock(exe, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        pass
    else:
        raise AssertionError("GTK lost the selected build's executable lease")
os.unlink(sys.argv[4])
subprocess.run([f"/proc/{os.getpid()}/fd/{fd}", "__current", "--version"], check=True)
""")
    python.chmod(0o700)
    subprocess.run(
        [release, "desktop"], check=True, timeout=10,
        env={**env, "PATH": str(directory), "CRIT_NO_SELF_UPDATE": "1"},
    )


def main():
    binary = Path(sys.argv[1]).absolute()
    with tempfile.TemporaryDirectory() as root:
        cache = Path(root) / "cache"
        env = {key: value for key, value in os.environ.items() if not key.startswith("CRIT_")}
        env.update(HOME=root, XDG_CACHE_HOME=str(cache))

        def run(*args, **extra_env):
            return subprocess.run(
                [binary, *args], env={**env, **extra_env}, capture_output=True, timeout=10
            )

        installed = run("--version")
        installed.check_returncode()
        generation = cache / "crit" / "releases" / binary.name / f"build-{2**63}-{'a' * 40}"
        generation.mkdir(parents=True, mode=0o700)
        data = b"#!/bin/sh\necho cached-build\n"
        cached = generation / "crit"
        cached.write_bytes(data)
        cached.chmod(0o500)
        receipt = generation / "asset.json"
        receipt.write_text(json.dumps({"size": len(data), "sha256": hashlib.sha256(data).hexdigest()}))
        receipt.chmod(0o600)

        assert run("--version").stdout == b"cached-build\n"
        assert run("__frontend", "--version").stdout == b"cached-build\n"
        assert run("__current", "--version").stdout == installed.stdout
        assert run("--version", CRIT_NO_SELF_UPDATE="1").stdout == installed.stdout
        assert run("check", "--help").stdout == b"cached-build\n"
        pane = {"CRIT_WINDOW_PID": str(os.getpid()), "CRIT_BIN": str(cached)}
        assert run("check", "--help", **pane).stdout == b"cached-build\n"
        check = run("check", "--help", CRIT_WINDOW_PID=str(os.getpid()), CRIT_BIN=str(binary))
        assert check.stdout != b"cached-build\n"
        assert run("__current", "link", "--help").stdout != b"cached-build\n"

        cached.chmod(0o700)
        cached.write_bytes(data.replace(b"cached-build", b"broken-build"))
        assert run("--version").stdout == installed.stdout
        if sys.platform.startswith("linux"):
            check_desktop_lease(binary, generation, env)


if __name__ == "__main__":
    main()
