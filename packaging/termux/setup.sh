#!/bin/sh
# Run with "sh setup.sh" from the unpacked private directory.
set -eu
umask 077
base=$(CDPATH= cd -P "$(dirname "$0")" && pwd)
case "$base" in
    /sdcard/*|/storage/*|/mnt/media_rw/*)
        echo 'Unpack the tools inside your private home directory first.' >&2
        exit 1 ;;
esac
ctl="$base/phone-mcp-ctl"
profile="$base/profile"
pki="$profile/pki"
transfer=${PRISM_TRANSFER:-"$HOME/storage/downloads"}
case "${1:-}" in
    request)
        test -d "$transfer" && test -w "$transfer" || {
            echo 'Grant storage access with termux-setup-storage or set PRISM_TRANSFER.' >&2
            exit 1
        }
        if [ ! -f "$pki/request.json" ]; then
            mkdir -p "$profile"
            "$ctl" --pki-dir "$pki" agent request --name "${2:-termux-agy}"
        else
            echo 'Using the existing local request. For another identity use a new directory.'
        fi
        dest="$transfer/prism-request.json"
        if [ ! -e "$dest" ]; then
            (set -C; cat "$pki/request.json" > "$dest")
        fi
        digest=$(sha384sum "$pki/request.json")
        shared=$(sha384sum "$dest")
        [ "${digest%% *}" = "${shared%% *}" ] || {
            echo 'A different prism-request.json already exists. Check it before proceeding.' >&2
            exit 1
        }
        echo "Request SHA-384 ${digest%% *}"
        ;;
    install)
        # Compare the full hash with the owner's screen. The CLI hashes the
        # bytes again before installing, even if the file changed during review.
        trusted=${2:-}
        if [ -z "$trusted" ]; then
            actual=$(sha384sum "$transfer/prism-grant.json")
            trusted=${actual%% *}
            echo "Grant SHA-384 $trusted"
            printf 'Does this match the complete grant SHA-384 on your computer? Type yes to install: '
            read -r answer
            [ "$answer" = yes ] || exit 1
        fi
        "$ctl" --pki-dir "$pki" agent install --grant "$transfer/prism-grant.json" \
            --sha384 "$trusted"
        ;;
    config)
        exec "$ctl" --pki-dir "$pki" print-mcp-config --on-device \
            --proxy-bin "$base/phone-mcp-proxy" --client "${2:-agy}"
        ;;
    project)
        case "${2:-agy}" in
            agy) file=.agents/mcp_config.json ;;
            codex) file=.codex/config.toml ;;
            *) echo 'Choose agy or codex.' >&2; exit 2 ;;
        esac
        doc=$("$ctl" --pki-dir "$pki" print-mcp-config --on-device \
            --proxy-bin "$base/phone-mcp-proxy" --client "${2:-agy}")
        mkdir -p "${file%/*}"
        if [ -e "$file" ] || [ -L "$file" ]; then
            echo "Preserved $file. Use the config command and merge the entries." >&2
            exit 1
        fi
        (set -C; printf '%s\n' "$doc" > "$file")
        echo "Created $file in the current project."
        ;;
    *)
        echo 'Usage: sh setup.sh request [name] | install [GRANT_SHA384] | project [agy|codex] | config [agy|codex]' >&2
        exit 2 ;;
esac
