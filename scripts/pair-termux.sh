#!/usr/bin/env bash
# Run once on the owner's ADB computer. Private keys stay in the terminal app.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
mode=root
if [[ ${1:-} == --mode ]]; then
    shift
    mode=${1:-}
    if (( $# )); then shift; fi
fi
if (( $# > 1 )) || [[ $mode != root && $mode != shell ]]; then
    echo "Usage: $0 [--mode root|shell] [identity-name]" >&2
    exit 2
fi
name=${1:-termux-agy}
[[ $name =~ ^[a-z][a-z0-9-]{0,31}$ && $name != *- ]] || { echo 'Invalid identity name.' >&2; exit 2; }
ctl=target/release/phone-mcp-ctl
if [[ ! -x $ctl ]]; then ctl=$(command -v phone-mcp-ctl); fi
serial=$(adb get-serialno)
[[ -n $serial && $serial != -* && $serial != unknown && $serial != *[[:space:]]* ]] || exit 1
remote() { adb -s "$serial" shell -T "$1"; }
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
remote 'test ! -e /sdcard/Download/prism-grant.json' </dev/null || {
    echo 'Check the phone connection and move any previous prism-grant.json out of Downloads.' >&2
    exit 1
}
remote 'head -c 65537 /sdcard/Download/prism-request.json' </dev/null >"$work/request.json"
request=$(sha384sum "$work/request.json")
request=${request%% *}
echo "Compare $name and this full SHA-384 with Termux before submitting"
echo "$request"
read -r -p 'Type yes only if they match: ' answer
[[ $answer == yes ]] || exit 1
args=(--mode "$mode" --serial "$serial" --name "$name" --sha384 "$request")
"$ctl" agent submit "${args[@]}" --request "$work/request.json"
read -r -p 'Check the full request in Prism Manager. After Pair only is approved, press Enter. ' _
"$ctl" agent collect "${args[@]}" --output "$work/grant.json"
remote 'set -C; cat > /sdcard/Download/prism-grant.json' <"$work/grant.json"
digest=$(sha384sum "$work/grant.json")
echo "Grant SHA-384 ${digest%% *}"
echo 'Run sh setup.sh install in Termux and compare the complete grant SHA-384.'
