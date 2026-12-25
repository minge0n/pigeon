#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 2 ]]; then
    echo "Usage: $0 <output.png> <app-binary> [app-args...]" >&2
    exit 2
fi

OUT_PNG="$1"
shift

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pigeon-shot.XXXXXX")"
APP_PID=""

cleanup() {
    if [[ -n "$APP_PID" ]] && kill -0 "$APP_PID" 2>/dev/null; then
        kill "$APP_PID" 2>/dev/null || true
        wait "$APP_PID" 2>/dev/null || true
    fi
    rm -rf "$WORK_DIR"
}
trap cleanup EXIT INT TERM

cat << 'EOF' > "$WORK_DIR/find_wid.swift"
import CoreGraphics
import Foundation

guard CommandLine.arguments.count > 1, let targetPid = Int32(CommandLine.arguments[1]) else {
    exit(2)
}
let options: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
if let list = CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]] {
    var bestWid: UInt32 = 0
    var bestArea: Double = 0
    for win in list {
        if let pid = win[kCGWindowOwnerPID as String] as? Int32, pid == targetPid {
            let layer = win[kCGWindowLayer as String] as? Int ?? -1
            let wid = win[kCGWindowNumber as String] as? UInt32 ?? 0
            let bounds = win[kCGWindowBounds as String] as? [String: Any] ?? [:]
            let w = bounds["Width"] as? Double ?? 0
            let h = bounds["Height"] as? Double ?? 0
            let area = w * h
            if layer == 0 && w >= 600 && h >= 400 && area > bestArea {
                bestArea = area
                bestWid = wid
            }
        }
    }
    if bestWid != 0 {
        print(bestWid)
        exit(0)
    }
}
exit(1)
EOF

swiftc "$WORK_DIR/find_wid.swift" -o "$WORK_DIR/find_wid"

# The app must not take the focus from whoever is using this Mac. It shows its windows only on a
# secondary display.
PIGEON_QA_BACKGROUND=1 PIGEON_QA_SCREENSHOT=1 "$@" > "$WORK_DIR/app.log" 2>&1 &
APP_PID=$!

WID=""
for _ in $(seq 1 50); do
    if ! kill -0 "$APP_PID" 2>/dev/null; then
        echo "ERROR: App exited before opening a window. Log:" >&2
        cat "$WORK_DIR/app.log" >&2 || true
        exit 1
    fi
    WID="$("$WORK_DIR/find_wid" "$APP_PID" || true)"
    if [[ -n "$WID" ]]; then
        break
    fi
    sleep 0.2
done

if [[ -z "$WID" ]]; then
    echo "ERROR: Timed out waiting for main window of PID $APP_PID. Log:" >&2
    cat "$WORK_DIR/app.log" >&2 || true
    exit 1
fi

sleep "${PIGEON_SCREENSHOT_SETTLE_SECS:-1.2}"

if grep -q "without the \`font-kit\` feature" "$WORK_DIR/app.log"; then
    echo "ERROR: App log indicates font-kit is disabled:" >&2
    cat "$WORK_DIR/app.log" >&2
    exit 1
fi

mkdir -p "$(dirname "$OUT_PNG")"
screencapture -x -o -l "$WID" "$OUT_PNG"
echo "Captured window $WID (PID $APP_PID) -> $OUT_PNG"
