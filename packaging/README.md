# Local Fedora and Arch builds

## Upgrade notes

Scripts that pass `--thinking LEVEL` to `maki -p` now need
`--reviewer check` or `--reviewer FILE`. Remove `--thinking` from ordinary
print commands. SDK mode is unchanged.

Check the exit status even when `maki -p` prints an answer. If the CLI
fails to confirm shutdown, Maki prints the completed answer and exits
with an error.

## Build packages

From the repository root, run `./packaging/build.sh both ../maki-claude-code-pkg`.
Use `fedora` or `arch` for one target. The output directory defaults to
`target/packages`. Each build produces binary and source packages and a
SHA256SUMS file. Existing packages are never overwritten.

The script packages the current Git commit and the committed ACP revision
in `../maki-acp-agent`. Set `MAKI_ACP_PLUGIN` to use another checkout and
`MAKI_ACP_REVISION` to select a commit. The default `vibe` edition uses
the public runtime allowlist. It requires `just` at build time.

For a **private local build**, set `MAKI_ACP_EDITION=private` and use a
separate output directory. Set `MAKI_CLAUDE_BRIDGE` to the prepared
`claude-agent-acp-0.115.0` directory if it is outside the standard data
directory. The build checks its tree hash. Keep the binary packages and
source packages private. They include the bridge and private adapter code.

Both editions use the provider CLIs on your path. Install the CLI separately
and sign in. The private edition also requires Node.js 22 or later. A package
upgrade replaces Maki and the runtime together. Restart Maki after upgrading.
Check the first lines of `maki --version`, then run `maki models --refresh`.
The refresh reports the selected CLI. Remove `plugins.acp.executable` to
stop using an older Claude binary. For Vibe, keep `vibe` and `vibe-acp`
from the same environment. Clear obsolete `vibe_python` and
`vibe_thinking_python` overrides. No CLI files need to be removed.

## Switch from a managed pin

Close Maki. Leave the pin in place to keep using your checkout. To inspect
a switch to the installed runtime, run the helper without `--apply`.

```sh
helper=/usr/share/maki/acp/migrate-acp.py
python3 "$helper"
python3 "$helper" --discover claude-code --discover vibe
```

Omit `--discover` to preserve an explicit list. Review the diff, the edition
and any additional permissions. Repeat the chosen command with `--apply`.
If previous grants were narrower, add `--grant` only after reviewing
the additional permissions. The helper keeps managed grants intact and
records the new permissions separately for the packaged plugin.

The helper backs up every file it changes and prints a rollback directory.
Run `python3 "$helper" --rollback DIRECTORY` before making other changes to
those files. The helper leaves checkouts, sessions and CLI authentication
in place. Complex Lua setups require a manual edit.

## Build dependencies

The build uses the selected revision. It uses the commit time for
version ordering across rebases. Cargo vendors the locked dependencies
once for both targets. Set `CARGO_NET_OFFLINE=true` to use only cached crates.

Install Rust, Cargo, a C/C++ toolchain and CMake in each build environment.
Fedora uses rpmbuild. Arch uses makepkg locally or in the `maki-arch` toolbox
(`MAKI_ARCH_TOOLBOX` overrides the name). Keep the temporary directory
accessible from both environments. Each build uses four Cargo jobs by
default. Set `CARGO_BUILD_JOBS` to change that.

For a standalone CMake installation, set `CMAKE` to the absolute path of
its executable on both systems. This skips package manager dependency
checks, so verify the other build tools first. Install each provider CLI separately.

## Verify the fork

Run `./packaging/verify.sh` to check the committed versions of Maki and
`../maki-acp-agent`. Set `MAKI_ACP_PLUGIN` to use another local checkout.
The script runs formatting, Cargo checks, Clippy, workspace tests, generated
docs checks and the offline ACP suites. It needs `just`, StyLua, rustfmt,
Clippy, cargo-nextest, Python 3, Node.js and working Bubblewrap.
It disables live model tests. Cargo can still download missing dependencies.

With `--packages`, the script extracts both binary packages and runs
`packaging/test-runtime.py` before copying them to the output directory.
The checks cover model discovery, plugin overrides, migration and rollback
in a temporary home. Install `rpm2cpio`, `cpio` and `zstd` on the build host.
The Arch check runs in the Arch build environment and needs Python 3 there.
To check an installed package, run `python3 packaging/test-runtime.py /usr`.

The script builds in a temporary directory with incremental compilation and
debug symbols disabled. It removes the Cargo target before building packages
and cleans up on exit. Your usual `target/debug` is untouched.

To try an upstream update and build both packages in one run, use a fresh
branch name and an output directory.

```sh
./packaging/verify.sh --rebase fork/next --packages ../maki-packages
```

`--rebase` fetches `main` from the `upstream` remote in a disposable clone.
It creates the local branch only after all requested steps pass. A conflict
leaves your working tree and branch unchanged. Review with
`git diff HEAD fork/next` before switching. Nothing is pushed.

`--packages` also works without a rebase. It adds a Vibe-only plugin
archive and its checksum to the package directory. The private Claude
adapter and plugin history stay out of the archive.

## Try the packages

Check the matching manifests with `sha256sum -c FILE.SHA256SUMS`. On Fedora,
install the binary RPM with `sudo dnf install ./FILE.x86_64.rpm`. On Arch,
use `sudo pacman -U ./FILE.pkg.tar.zst`. Keep the previous packages and
back up the Maki configuration and plugin directory before upgrading.

### Install or update Vibe

Use the Vibe archive built alongside the packages. Verify its checksum
against a trusted manifest before running the helper. Extract each new
release in a fresh directory.

```sh
sha256sum -c maki-acp-vibe-REVISION.SHA256SUMS
mkdir vibe-REVISION
tar -xzf maki-acp-vibe-REVISION.tar.gz -C vibe-REVISION
cd vibe-REVISION
python3 maintain.py install
```

The helper prints the tested uv installation command. Install the matching
CLI and harness if needed, sign in with `vibe --setup`, then repeat the
last command. For another installation, pass `--vibe-python /absolute/path/to/python3`.
Keep the matching `vibe-acp` on PATH. The helper needs Python 3, Git
and Bubblewrap.

On first use the helper writes a Vibe configuration only if `init.lua`
is absent. Otherwise it prints settings to merge. Start `maki` to review
the package permissions. For an upgrade, run `/packupdate acp`, inspect
the changes and restart Maki. Check the installed revision and versions
from the same directory.

```sh
python3 maintain.py doctor
maki models
```

The local package source stays in the XDG data directory. Keep the
previous archive to stage it again for rollback. The helper leaves
permissions and existing configuration files under Maki's control.
See [CLI model setup](../site/docs/content/cli/_index.md#cli-models)
for model selection and editing permissions.

### Update an existing checkout

For a managed Git checkout, transfer the new commits to that checkout
first. Keep its path and branch. Use `python3 maintain.py doctor` there
to compare the checkout with the installed pin. Run `/packupdate acp`
and check again. Keep private checkouts on trusted machines. Installing
a Vibe archive over a different source is blocked.

For a host rollback, restore the previous plugin revision and
configuration and run `dnf downgrade` or `pacman -U` with the old
binary package.
