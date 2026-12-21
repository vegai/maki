#!/usr/bin/env bash
# Build the committed fork in temporary directories, using one vendor archive for both targets.
set -euo pipefail

target=${1:-both}
case $target in
    fedora|arch|both) ;;
    *) echo "Usage: $0 [fedora|arch|both] [output-directory]" >&2; exit 2 ;;
esac
out=$(realpath -m -- "${2:-target/packages}")
workdir=$(realpath -- "${TMPDIR:-/tmp}")
cd "$(dirname "$0")/.."
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}
if [[ ! $CARGO_BUILD_JOBS =~ ^[1-9][0-9]*$ ]]; then
    echo "Expected a positive job count in CARGO_BUILD_JOBS" >&2
    exit 2
fi
commit=$(git rev-parse --verify HEAD)
revision=${commit:0:8}
stamp=$(git show -s --format=%ct "$commit")
source=maki-$revision
work=$(mktemp -d "$workdir/maki-packages.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work"/{SOURCES,SPECS,arch,dist}
git archive --prefix="$source/" --format=tar.gz -o "$work/SOURCES/$source.tar.gz" "$commit"
cd "$work"
tar -xzf "SOURCES/$source.tar.gz"
version=$(sed -n '/^\[workspace\.package\]$/,/^\[/s/^version = "\(.*\)"$/\1/p' "$source/Cargo.toml")
test -n "$version"
vendor=maki-vendor-$(sha256sum "$source/Cargo.lock" | cut -c1-12).tar.xz
echo "Packaging $version at $commit"
(
    cd "$source"
    cargo vendor --locked vendor >vendor-config.toml 2>../vendor.log || { tail -30 ../vendor.log >&2; exit 1; }
    test -s vendor-config.toml
    tar --sort=name --mtime="@$stamp" --owner=0 --group=0 --numeric-owner \
        -cf - vendor vendor-config.toml | xz -T4 -2 >"../SOURCES/$vendor"
    rm -rf -- vendor
)

recipe() {
    sed -e "s/@VERSION@/$version/g" -e "s/@STAMP@/$stamp/g" \
        -e "s/@REVISION@/$revision/g" -e "s/@VENDOR@/$vendor/g" "$source/packaging/$1.in"
}

build_fedora() {
    local flags=()
    if [[ -n ${CMAKE:-} ]]; then flags+=(--nodeps); fi
    recipe maki.spec >SPECS/maki-claude-code-git.spec
    rpmbuild -ba "${flags[@]}" --define "_topdir $work" --define "_smp_build_ncpus $CARGO_BUILD_JOBS" \
        SPECS/maki-claude-code-git.spec
    rpm -K RPMS/*/*.rpm SRPMS/*.rpm
    mv RPMS/*/*.rpm SRPMS/*.rpm dist/
}

build_arch() {
    local runner=()
    if ! command -v makepkg >/dev/null; then
        runner=(toolbox run --container "${MAKI_ARCH_TOOLBOX:-maki-arch}")
    fi
    ln SOURCES/* arch/
    recipe PKGBUILD >arch/PKGBUILD
    (cd arch && sha256sum "$source.tar.gz" "$vendor" | awk 'BEGIN{print "sha256sums=("} {print $1} END{print ")"}' >>PKGBUILD)
    "${runner[@]}" bash -es -- "$work" "$CARGO_BUILD_JOBS" "${CMAKE:-}" <<'ARCH'
cd "$1/arch"
export CARGO_BUILD_JOBS="$2" PKGDEST="$1/dist" SRCPKGDEST="$1/dist" SRCDEST="$PWD"
flags=()
if [[ -n $3 ]]; then
    export PATH="${3%/*}:$PATH" CMAKE="$3"
    flags+=(--nodeps)
fi
makepkg --allsource --noconfirm </dev/null
makepkg "${flags[@]}" --noconfirm </dev/null
pacman -Qp "$PKGDEST"/*.pkg.tar.zst
ARCH
}

case $target in
    fedora) build_fedora ;;
    arch) build_arch ;;
    both)
        build_arch >arch.log 2>&1 &
        arch_pid=$!
        build_fedora &
        fedora_pid=$!
        failed=0
        wait "$fedora_pid" || failed=1
        wait "$arch_pid" || failed=1
        tail -20 arch.log
        (( failed == 0 )) || exit 1
        ;;
esac

cd dist
sha256sum -- * >"maki-$version.g$revision-$target.SHA256SUMS"
mkdir -p "$out"
cp --update=none-fail -- * "$out/"
cd "$out"
sha256sum -c "maki-$version.g$revision-$target.SHA256SUMS"
echo "Packages saved in $out"
