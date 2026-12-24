#!/bin/bash
# Run the real Win32 build on an interactive desktop. Preserve evidence even if a check fails.
set -euo pipefail
cd "$(dirname "$0")/../.."
vm=scripts/vm
out=target/vm-e2e
mkdir -p "$out"
scripts/build-windows.sh >/dev/null
$vm/gx 'if not exist C:\shotlate mkdir C:\shotlate' >/dev/null
utmctl file push "Shotlate Win11" 'C:\shotlate\ShotlateTest.exe' < dist/Shotlate.exe 2>/dev/null
remote="C:\\shotlate\\e2e-$(date +%Y%m%d-%H%M%S)"
failed=0
$vm/guirun "C:\\shotlate\\ShotlateTest.exe --check all $remote\\check" 300 | tee "$out/check.log" || failed=1
$vm/guirun "C:\\shotlate\\ShotlateTest.exe --e2e $remote" 900 || failed=1
$vm/guirun "C:\\shotlate\\ShotlateTest.exe --e2e $remote\\local pin-local" 300 || failed=1
names="$($vm/gx "dir /b $remote" | tr -d '\r' | grep -E '^([0-9]+[a-z]?[-a-z0-9]+\.png|scroll-long\.png|e2e\.log|recording\.gif)$')"
for f in $names; do utmctl file pull "Shotlate Win11" "$remote\\$f" > "$out/$f" 2>/dev/null; done
utmctl file pull "Shotlate Win11" "$remote\\local\\e2e.log" > "$out/pin-local.log" 2>/dev/null
cat "$out/e2e.log" "$out/pin-local.log"
echo "screenshots: $out"
exit "$failed"
