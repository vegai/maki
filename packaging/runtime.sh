#!/usr/bin/env bash
# Stage the plugin from the selected revision. Only the private edition carries the Node bridge.
set -euo pipefail
here=$(dirname "$(realpath "$0")")
repo=$(realpath "${MAKI_ACP_PLUGIN:-../maki-acp-agent}")
edition=${MAKI_ACP_EDITION:-vibe}
revision=$(git -C "$repo" rev-parse --verify "${MAKI_ACP_REVISION:-HEAD}^{commit}")
root=$(realpath -m "$1")
mkdir "$root" "$root/acp" "$root/source"
git -C "$repo" archive "$revision" |tar -xf - -C "$root/source"
if [[ $edition == private ]]; then
    bridge=$(realpath -e "${MAKI_CLAUDE_BRIDGE:-${XDG_DATA_HOME:-$HOME/.local/share}/maki-acp-agent/claude-agent-acp-0.115.0}")
    test -d "$bridge"
fi
cd "$root/source"
case "$edition" in
    vibe) just package-vibe |tar --exclude=maintain.py -xzf - -C "$root/acp" ;;
    private)
        cp -a LICENSE plugin.toml lua plugin "$root/acp"
        cp -a "$bridge" "$root/bridge"
        find "$root/bridge" -type f -exec chmod a-x {} +
        test "$(vendor/claude-agent-acp/tree-hash.sh "$root/bridge")" = "$(cat vendor/claude-agent-acp/tree-hash.txt)"
        ;;
    *) echo 'MAKI_ACP_EDITION must be vibe or private' >&2; exit 2 ;;
esac
helper=$(realpath "$here/migrate-acp.py")
cd "$root/acp"
install -m644 "$helper" ./migrate-acp.py
printf '%s\n' 'require("maki_acp.install").setup()' >plugin/acp.lua
printf '%s %s\n' "$revision" "$edition" >release
cp ../source/acp-api .
find migrate-acp.py acp-api LICENSE release lua plugin plugin.toml -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum >runtime.sha256
echo "ACP $edition at $revision" >&2
