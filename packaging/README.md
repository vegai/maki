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
