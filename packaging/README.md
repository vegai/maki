# Local Fedora and Arch builds

From the repository root, run `./packaging/build.sh both ../maki-claude-code-pkg`.
Use `fedora` or `arch` for one target. The output directory defaults to
`target/packages`. Each build produces binary and source packages and a
SHA256SUMS file. Existing packages are never overwritten.

The script packages the current Git commit. It uses the commit time for
version ordering across rebases. Cargo vendors the locked dependencies
once for both targets. Set `CARGO_NET_OFFLINE=true` to use only cached crates.

Install Rust, Cargo, a C/C++ toolchain and CMake in each build environment.
Fedora uses rpmbuild. Arch uses makepkg locally or in the `maki-arch` toolbox
(`MAKI_ARCH_TOOLBOX` overrides the name). Keep the temporary directory
accessible from both environments. Each build uses four Cargo jobs by
default. Set `CARGO_BUILD_JOBS` to change that.

For a standalone CMake installation, set `CMAKE` to the absolute path of
its executable on both systems. This skips package manager dependency
checks, so verify the other build tools first. The ACP plugin and CLIs
are installed separately.

## Verify the fork

Run `./packaging/verify.sh` to check the committed versions of Maki and
`../maki-acp-agent`. Set `MAKI_ACP_PLUGIN` to use another local checkout.
The script runs formatting, Cargo checks, Clippy, workspace tests, generated
docs checks and the offline ACP suites. It needs `just`, StyLua, rustfmt,
Clippy, cargo-nextest, Python 3, Node.js and working Bubblewrap.
It disables live model tests. Cargo can still download missing dependencies.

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

If you already manage ACP with `maki.pack.add`, update that installation
with `/packupdate acp` after updating its source. Avoid loading two copies.
For a fresh Vibe-only installation, inspect the archive and `plugin.toml`
first. A manual install grants the requested file, process and environment
permissions at startup without a prompt.

```sh
dir="${XDG_DATA_HOME:-$HOME/.local/share}/maki/site/pack/local/start"
mkdir -p "$dir"
mkdir "$dir/acp" && tar -xzf maki-acp-vibe-REVISION.tar.gz -C "$dir/acp"
```

Sign in with Vibe and follow the [CLI model setup](../site/docs/content/cli/_index.md#cli-models)
to enable the local catalog and private editing. Check `maki models`
before launching a session. To roll back, restore the previous plugin and
configuration, then use `dnf downgrade` or `pacman -U` with the old binary
package.
