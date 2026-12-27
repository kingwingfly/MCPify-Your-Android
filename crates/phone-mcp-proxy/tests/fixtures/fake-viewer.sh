#!/bin/sh
# Exercise the proxy's real child-process lifecycle, without opening a window.
if [ "$1" = "--config" ]; then
    case "$2" in
        manual-close) exit 0 ;;
        empty-pool) exit 42 ;;
    esac
fi
exec sleep 30
