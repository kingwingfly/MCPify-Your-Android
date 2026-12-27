#!/system/bin/sh
# Universal root boot script (/data/adb/service.d/90-phone-mcpd.sh)
# Compatible with Magisk, KernelSU, and APatch — zero Magisk module coupling.

umask 077
DATA_DIR="/data/adb/phone_mcpd"
BIN="$DATA_DIR/bin/phone-mcpd"
TMP_DIR="$DATA_DIR/tmp"
RUN_DIR="$DATA_DIR/run"
LOG_FILE="$RUN_DIR/daemon.log"
PID_FILE="$RUN_DIR/phone-mcpd.pid"

# Wait until Android finishes booting
tries=0
while [ "$(getprop sys.boot_completed)" != "1" ]; do
  sleep 2
  tries=$((tries + 1))
  [ "$tries" -ge 90 ] && break
done

[ -x "$BIN" ] || exit 0

mkdir -p "$TMP_DIR" "$RUN_DIR"
chmod 700 "$DATA_DIR" "$TMP_DIR" "$RUN_DIR"

# Avoid duplicate daemon instance
if [ -f "$PID_FILE" ]; then
  old_pid="$(cat "$PID_FILE" 2>/dev/null || true)"
  if [ -n "$old_pid" ] && kill -0 "$old_pid" 2>/dev/null; then
    exit 0
  fi
fi

# Rotate log if > 1 MiB
if [ -f "$LOG_FILE" ] && [ "$(wc -c < "$LOG_FILE" 2>/dev/null || echo 0)" -gt 1048576 ]; then
  mv -f "$LOG_FILE" "$LOG_FILE.old"
fi

export TMPDIR="$TMP_DIR"
"$BIN" --mode=root --data-dir "$DATA_DIR" serve >>"$LOG_FILE" 2>&1 &
echo "$!" > "$PID_FILE"
chmod 600 "$PID_FILE" "$LOG_FILE" 2>/dev/null || true
