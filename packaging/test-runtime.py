"""Offline smoke tests for an extracted package prefix. No system configuration changes."""

import argparse
import json
import subprocess
import sys
import tempfile
from pathlib import Path


def check(prefix, home):
    binary = prefix / "bin/maki"
    runtime = prefix / "share/maki/acp"
    rev, edition = (runtime / "release").read_text().split()
    assert len(rev) == 40 and edition in ("private", "vibe")
    private = edition == "private"
    bridge = runtime.parent / "bridge"
    assert not bridge.is_symlink() and bridge.is_dir() == private
    assert (runtime / "lua/maki_acp/claude").exists() == private
    assert not list(runtime.parent.rglob(".git"))
    assert not any(
        path.name in {"claude", "vibe", "vibe-acp"} and path.is_file()
        for path in runtime.parent.rglob("*")
    )
    config = home / "config/maki"
    site = home / "data/maki/site"
    for directory in (config, site):
        directory.mkdir(parents=True)
    env = {
        "HOME": str(home),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_CONFIG_HOME": str(home / "config"),
        "PATH": f"{home}:/usr/bin",
    }

    def run(*cmd, success=True):
        result = subprocess.run(
            cmd,
            check=False,
            cwd=home,
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=30,
        )
        assert (result.returncode == 0) == success, result.stderr
        return result.stdout + result.stderr

    for name in ("claude", "vibe-acp"):
        cli = home / name
        cli.write_text('#!/bin/sh\ntouch "$HOME/launched"\nexit 1\n')
        cli.chmod(0o700)
    bundled = f"bundled {edition} {rev[:12]} (compatible)"
    assert bundled in run(binary, "--version")
    manual = site / "pack/local/start/acp"
    manual.parent.mkdir(parents=True)
    manual.symlink_to(home / "absent")
    assert "unreadable manual ACP override" in run(binary, "--version")
    assert "vibe/current" not in run(binary, "models")
    manual.unlink()
    listing = run(binary, "models")
    assert "vibe/current" in listing, listing[-512:]
    assert ("claude-code/haiku" in listing) == private
    init = config / "init.lua"
    if private:
        init.write_text(
            'maki.setup({ plugins = { acp = { read_models = "claude-code/*,vibe/*" } } })'
        )
        (home / "claude").unlink()
        env["PATH"] = str(home)
        assert "vibe/current" in run(binary, "models").splitlines()
        env["PATH"] += ":/usr/bin"
    lock = config / "pack-lock.json"
    permissions = config / "permissions.toml"
    permissions.write_text('[bash]\ndeny = ["*"]\n')
    sessions = home / ".local/state/maki/sessions"
    sessions.mkdir(parents=True, exist_ok=True)
    saved = sessions / "preserved"
    saved.write_bytes(b"old session")
    source = "file:///unreachable/acp"
    pin = "f" * 40
    init.write_text(
        'maki.pack.add({{src="' + source + '",name="acp"}})\n'
        'maki.setup({ plugins = { acp = {\n  vibe_read_config = "/fixture/vibe.toml",\n  read_models = "vibe-fixture",\n} } })\n'
    )
    lock.write_text(json.dumps({"packages": {"acp": {"src": source, "rev": pin}}}))
    checkout = site / "pack/core/acp" / pin
    (checkout / "plugin").mkdir(parents=True)
    (checkout / "plugin/acp.lua").write_text('error("incompatible plugin started")')
    old = run(binary, "--version")
    assert "managed pin " + pin[:12] in old and "compatibility unknown" in old, old
    (checkout / "acp-api").write_text("999")
    assert "incompatible ACP" in run(binary, "--version")
    blocked = run(binary, "models")
    assert (
        "incompatible plugin started" not in blocked and "vibe/current" not in blocked
    )
    (checkout / "acp-api").write_text("1")
    assert "compatible" in run(binary, "--version")
    helper = (sys.executable, runtime / "migrate-acp.py")
    files = (init, lock, permissions, saved)
    init.chmod(0o644)
    lock.chmod(0o640)
    modes = [f.stat().st_mode for f in files]
    originals = [f.read_bytes() for f in files]
    init.write_text("")
    assert "vibe/current" not in run(binary, "models")
    init.write_bytes(originals[0].replace(b'name="acp"', b'name="acp" .. suffix'))
    assert "Complex Lua" in run(*helper, "--apply", "--grant", success=False)
    init.write_bytes(originals[0])
    assert "vibe/*" in run(*helper, "--discover", "vibe")
    assert "--grant" in run(*helper, "--apply", success=False)
    assert originals == [f.read_bytes() for f in files]
    approvals = site / "pack-approvals.json"
    policy = json.dumps(
        {
            "entries": {
                "acp": {
                    "src": source,
                    "permissions": ["fs_read", "fs_write", "run", "env"],
                }
            }
        }
    )
    approvals.write_text(policy)
    run(*helper, "--apply", "--discover", "vibe")
    assert modes == [f.stat().st_mode for f in files]
    assert "vibe-fixture,vibe/*" in init.read_text()
    assert bundled in run(binary, "--version")
    migrated = run(binary, "models")
    assert (
        "vibe/fixture" in migrated.splitlines()
        and "vibe/current" in migrated.splitlines()
    ), migrated[-640:]
    partial = json.loads(policy)
    partial["entries"]["acp"]["permissions"].remove("run")
    for restricted in (json.dumps(partial), "invalid"):
        approvals.write_text(restricted)
        assert "vibe/fixture" not in run(binary, "models").splitlines()
    approvals.write_text(policy)
    (backup,) = config.glob("acp-backup-*")
    run(*helper, "--rollback", backup)
    assert modes == [f.stat().st_mode for f in files]
    assert originals == [f.read_bytes() for f in files]
    assert "managed pin " + pin[:12] in run(binary, "--version")
    assert approvals.read_text() == policy and checkout.exists()
    approvals.write_text(json.dumps(partial))
    assert "--grant" in run(*helper, "--apply", success=False)
    run(*helper, "--apply", "--grant")
    granted = json.loads(approvals.read_text())["entries"]
    assert granted["acp"] == partial["entries"]["acp"]
    assert "run" in granted["@bundle/acp"]["permissions"]
    assert "vibe/fixture" in run(binary, "models").splitlines()
    (extra,) = [path for path in config.glob("acp-backup-*") if path != backup]
    run(*helper, "--rollback", extra)
    assert json.loads(approvals.read_text()) == partial
    assert originals == [f.read_bytes() for f in files]
    assert not (home / "launched").exists()
    print("Verified", bundled, "with offline listing, override, migration and rollback")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prefix", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as home:
        check(args.prefix.resolve(), Path(home))


if __name__ == "__main__":
    main()
