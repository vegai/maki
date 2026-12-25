#!/usr/bin/env bash
# Qualify the fork and its local ACP plugin from committed sources.
set -euo pipefail

usage() {
    echo "Usage: $0 [--rebase NEW-BRANCH] [--packages DIRECTORY]"
}

branch=
output=
while (( $# )); do
    case $1 in
        --rebase) branch=${2:?Expected a new local branch name} ;;
        --packages) output=$(realpath -m -- "${2:?Expected an output directory}") ;;
        --help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
    shift 2
done

root=$(cd "$(dirname "$0")/.." && pwd -P)
plugin=${MAKI_ACP_PLUGIN:-"$root/../maki-acp-agent"}
if [[ -n $branch ]]; then
    git -C "$root" check-ref-format --branch "$branch" >/dev/null
    if git -C "$root" show-ref --verify --quiet "refs/heads/$branch"; then
        echo "Branch $branch already exists" >&2
        exit 2
    fi
    upstream=$(git -C "$root" remote get-url upstream)
fi

workdir=$(realpath -- "${TMPDIR:-/var/tmp}")
work=$(mktemp -d "$workdir/maki-verify.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
git clone --quiet --local --no-hardlinks "$root" "$work/maki"
git clone --quiet --local --no-hardlinks "$plugin" "$work/acp"
cd "$work/maki"
if [[ -n $branch ]]; then
    git fetch --no-tags -- "$upstream" refs/heads/main
    git rebase FETCH_HEAD
fi
commit=$(git rev-parse HEAD)
acp=$(git -C "$work/acp" rev-parse --short HEAD)
echo "Checking Maki $commit with ACP $acp"

export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4} CARGO_INCREMENTAL=0
(
    export TMPDIR="$work/tmp" CARGO_TARGET_DIR="$work/target"
    mkdir "$TMPDIR"
    export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
    export CARGO_PROFILE_DEV_STRIP=symbols CARGO_PROFILE_TEST_STRIP=symbols
    just fmt-check
    cargo check --locked --workspace --all-targets
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo nextest run --locked --workspace --status-level fail --final-status-level fail
    just gen-docs-check

    export MAKI_BIN="$CARGO_TARGET_DIR/debug/maki" ACP_TEST_BWRAP=1
    export MAKI_ACP_LIVE=0 MAKI_ACP_LIVE_CLAUDE=0 MAKI_ACP_LIVE_CLAUDE_CODE=0
    "$MAKI_BIN" --version
    cd "$work/acp"
    just test test-checks test-cross
    git diff --exit-code HEAD
    du -sh "$CARGO_TARGET_DIR"
)

if [[ -n $output ]]; then
    rm -rf -- "$work/target"
    MAKI_ACP_PLUGIN="$work/acp" ./packaging/build.sh both "$work/packages"
    mkdir "$work/fedora" "$work/arch"
    rpm2cpio "$work/packages/"*.x86_64.rpm | (cd "$work/fedora" && cpio --quiet -idm --no-absolute-filenames)
    tar -xf "$work/packages/"*.pkg.tar.zst -C "$work/arch"
    python3 packaging/test-runtime.py "$work/fedora/usr"
    runner=()
    if ! command -v makepkg >/dev/null; then
        runner=(toolbox run --container "${MAKI_ARCH_TOOLBOX:-maki-arch}")
    fi
    "${runner[@]}" python3 "$PWD/packaging/test-runtime.py" "$work/arch/usr"
    mkdir -p "$output"
    cp --update=none-fail "$work/packages/"* "$output/"
    (
        cd "$work/acp"
        name=maki-acp-vibe-$acp
        just package-vibe >"$work/$name.tar.gz"
        cd "$work"
        sha256sum "$name.tar.gz" >"$name.SHA256SUMS"
        cp --update=none "$name.tar.gz" "$name.SHA256SUMS" "$output/"
        cmp "$name.SHA256SUMS" "$output/$name.SHA256SUMS"
        cd "$output"
        sha256sum -c "$name.SHA256SUMS"
    )
fi

if [[ -n $branch ]]; then
    git -C "$root" fetch --quiet --no-tags --no-write-fetch-head "$work/maki" HEAD
    git -C "$root" branch --no-track "$branch" "$commit"
    echo "Verified local branch $branch at $commit"
fi
