#!/usr/bin/env python3
"""Preview a switch from a single managed ACP checkout to packaged ACP."""

import argparse
import difflib
import json
import os
import re
import shutil
import stat
import tempfile
from pathlib import Path


def replace(path, text):
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as out:
        out.write(text)
        if path.exists():
            os.fchmod(out.fileno(), stat.S_IMODE(path.stat().st_mode))
    os.replace(out.name, path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group()
    action.add_argument("--apply", action="store_true")
    action.add_argument("--rollback", type=Path)
    parser.add_argument(
        "--discover",
        action="append",
        choices=["claude-code", "vibe"],
        default=[],
        help="Also include this catalog in read_models",
    )
    parser.add_argument(
        "--grant",
        action="store_true",
        help="Accept the additional packaged permissions shown in the preview",
    )
    args = parser.parse_args()
    root = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "maki"
    init, lock = root / "init.lua", root / "pack-lock.json"
    data = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share")
    approvals = data / "maki/site/pack-approvals.json"
    files = [init, lock]
    if args.rollback and (args.rollback / approvals.name).exists():
        files.append(approvals)
    if any(f.is_symlink() or not f.is_file() for f in files):
        parser.error("Expected regular init.lua and pack-lock.json files")
    if args.rollback and (args.grant or args.discover):
        parser.error("Use --rollback alone")
    if args.rollback:
        for path in files:
            if (
                path.read_bytes()
                != (args.rollback / (path.name + ".after")).read_bytes()
            ):
                parser.error(f"{path} changed since migration. Restore it manually.")
        for path in reversed(files):
            replace(path, (args.rollback / path.name).read_text())
        return
    release = Path(__file__).with_name("release")
    if not release.is_file():
        parser.error("Run the helper from the installed Maki package.")
    revision, edition = release.read_text().split()
    print("Bundled ACP", edition, revision[:12])
    original = init.read_text()
    state = json.loads(lock.read_text())
    entry = state["packages"].pop("acp", None)
    if not entry:
        parser.error("No managed ACP pin")
    blocks = list(
        re.finditer(
            r"(?m)^[ \t]*maki\.pack\.add\(\s*\{\s*\{([^{}]*)\}\s*,?\s*\}\s*\)\s*$",
            original,
        )
    )
    matches = []
    for block in blocks:
        fields = [
            re.fullmatch(
                r"""(src|version|name)\s*=\s*(["'])([^"'\\\n]*)\2""", item.strip()
            )
            for item in block[1].strip().removesuffix(",").split(",")
        ]
        if not all(fields):
            continue
        values = {field[1]: field[3] for field in fields}
        if (
            len(values) == len(fields)
            and values.get("name") == "acp"
            and values.get("src") == entry["src"]
        ):
            matches.append(block)
    if (
        len(matches) != 1
        or original.count("maki.pack.add") != 1
        or re.search(r"\[=*\[", original)
    ):
        parser.error(
            "Complex Lua configuration. Back it up and remove only the acp declaration and lock entry by hand."
        )
    block = matches[0]
    updated = original[: block.start()] + original[block.end() :]
    if args.discover:
        fields = list(
            re.finditer(
                r"""(?m)^([ \t]*read_models\s*=\s*)(["'])([^"'\\\n]*)\2[ \t]*,[ \t]*$""",
                updated,
            )
        )
        if len(fields) != 1 or updated.count("read_models") != 1:
            parser.error(
                "Expected one literal read_models list. Omit --discover for default discovery."
            )
        field = fields[0]
        models = [m.strip() for m in field[3].split(",") if m.strip()]
        for provider in args.discover:
            wildcard = provider + "/*"
            if models and wildcard not in models:
                models.append(wildcard)
        updated = updated[: field.start(3)] + ",".join(models) + updated[field.end(3) :]
    if approvals.is_symlink():
        parser.error("Expected a regular approvals file")
    store = json.loads(approvals.read_text()) if approvals.exists() else {}
    entries = store.setdefault("entries", {})
    grants = entries.get("acp", {})
    packaged = entries.get("@bundle/acp", {})
    permissions = ["run", "fs_read", "fs_write", "env"]
    required = set(permissions)
    if packaged.get("src") == "installed":
        required.difference_update(packaged.get("permissions", []))
    elif grants.get("src") == entry["src"]:
        required.difference_update(grants.get("permissions", []))
    print(
        "Replace the managed ACP source with the packaged runtime. Keep existing plugin settings and approvals."
    )
    print("Packaged permissions: run, fs_read, fs_write, env.")
    print(
        "".join(
            difflib.unified_diff(
                original.splitlines(True), updated.splitlines(True), n=0
            )
        ),
        end="",
    )
    print("Drop ACP pin", entry["rev"])
    if required:
        print("Additional permissions required", ", ".join(sorted(required)))
        if args.apply and not args.grant:
            parser.error("Review permissions before explicitly passing --grant.")
    if not args.apply:
        print("Close Maki, review the preview and run again with --apply.")
        return
    if edition != "private" and ("claude" in updated or "claude-code" in args.discover):
        parser.error("This configuration may require the private edition.")
    backup = Path(tempfile.mkdtemp(prefix="acp-backup-", dir=root))
    contents = [updated, json.dumps(state, indent=2) + "\n"]
    if required and approvals.exists():
        entries["@bundle/acp"] = {"src": "installed", "permissions": permissions}
        files.append(approvals)
        contents.append(json.dumps(store, indent=2) + "\n")
    for path, text in zip(files, contents, strict=True):
        shutil.copy2(path, backup / path.name)
        (backup / (path.name + ".after")).write_text(text)
    print("Roll back with --rollback", backup)
    try:
        for path in files:
            replace(path, (backup / (path.name + ".after")).read_text())
    except OSError:
        for path in files:
            replace(path, (backup / path.name).read_text())
        raise


if __name__ == "__main__":
    main()
