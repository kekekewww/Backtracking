#!/bin/bash
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "$(uname -m)" = arm64
case "$1" in
  0.2.0) base=9c451b4ed873672d3c5269dc467a3d5916996eaa
         dmgsha=da510044e883984f67f22d19658f3817e53adbd4c4c440dd6ce147a7a2125fa7
         sourcesha=f6d2c42ae3757008bbb9fb9cd1894a6b3f5ec5af8cc73713b8c11fdc3a8912aa ;;
  0.2.2) base=0e06578a75cc47cafe6932e91196cdf1a2d3fe95
         dmgsha=a2950fc54fcfde442016354b003e62f6c66fea4287b2d5d223ea8560574a348a
         sourcesha=36fec2f2323236b532bef2695d970d96cd8ad1bb44536e28b462bf039d7fe194 ;;
  *) exit 2 ;;
esac
t=$(mktemp -d "$RUNNER_TEMP/bt-gate.XXXXXX")
bundle="$t/Download.app"
mkdir -p "$bundle/Contents/MacOS" "$t/old" "$t/new" "$t/extract"
cat > "$bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleIdentifier</key><string>org.backtracking.validation.download</string>
<key>CFBundleExecutable</key><string>Download</string>
<key>CFBundleVersion</key><string>1</string>
<key>LSBackgroundOnly</key><true/>
<key>LSFileQuarantineEnabled</key><true/>
</dict></plist>
PLIST
swiftc -parse-as-library tools/transition-gate/download.swift -o "$t/launcher"
cp "$t/launcher" "$bundle/Contents/MacOS/Download"
codesign --force --sign - "$bundle"
oldurl="https://github.com/kekekewww/Backtracking/releases/download/v$1/Backtracking-$1-macOS-arm64.dmg"
url="https://api.github.com/repos/kekekewww/Backtracking/actions/artifacts/$ARTIFACT_ID/zip"
"$t/launcher" "$bundle" "$oldurl" "$t/old.dmg"
"$t/launcher" "$bundle" "$url" "$t/receipt.zip"
echo "$dmgsha  $t/old.dmg" | shasum -a 256 -c -
echo "$ARTIFACT_SHA  $t/receipt.zip" | shasum -a 256 -c -
quarantine() {
  local attr
  if attr=$(xattr -p com.apple.quarantine "$1" 2>/dev/null); then
    echo "OS quarantine $1 = $attr"
  else echo "OS quarantine $1 = absent"; fi
}
quarantine "$t/old.dmg"; quarantine "$t/receipt.zip"
ditto -x -k "$t/receipt.zip" "$t/extract"
(cd "$t/extract" && shasum -a 256 -c SHA256SUMS && cat SHA256SUMS)
quarantine "$t/extract/Backtracking-0.2.3-macOS-arm64.dmg"
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$t/old" "$t/old.dmg"
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$t/new" "$t/extract/Backtracking-0.2.3-macOS-arm64.dmg"
spctl --status
for v in old new; do
  app="$t/$v/Backtracking.app"
  quarantine "$app"
  codesign --verify --strict --deep "$app"
  rc=0; spctl --assess --type execute --verbose=4 "$app" || rc=$?
  echo "Gatekeeper $v exit=$rc"
done
oldkey=$(/usr/libexec/PlistBuddy -c 'Print :BacktrackingUpdatePublicKey' "$t/old/Backtracking.app/Contents/Info.plist")
newkey=$(/usr/libexec/PlistBuddy -c 'Print :BacktrackingUpdatePublicKey' "$t/new/Backtracking.app/Contents/Info.plist")
test "$oldkey" != "$newkey"
# Exercise the official old source's exact parser and checking functions with the final receipt.
# The documented public latest endpoint is not redirected or simulated here.
curl -fLsS "https://raw.githubusercontent.com/kekekewww/Backtracking/$base/desktop/macos/StartupUpdater.swift" -o "$t/probe.swift"
echo "$sourcesha  $t/probe.swift" | shasum -a 256 -c -
cat tools/transition-gate/probe.swift.inc >> "$t/probe.swift"
swiftc -swift-version 5 -parse-as-library "$t/probe.swift" -framework AppKit -o "$t/probe"
receipt=tools/transition-gate/Backtracking-update-macos-arm64.json
shasum -a 256 "$receipt" "$receipt.sig"
"$t/probe" "$receipt" "$receipt.sig" "$newkey" "$oldkey" "$t/extract/Backtracking-update-macos-arm64.zip"
# Give LaunchServices the genuine old application and a controlled pending transaction.
# Record a policy block as a boundary; never retry with the inner executable.
installed="$t/Applications/Backtracking.app"
mkdir -p "$t/Applications" "$t/transaction"
ditto "$t/old/Backtracking.app" "$installed"
before=$(shasum -a 256 "$installed/Contents/MacOS/Backtracking" | cut -d' ' -f1)
cp "$receipt" "$receipt.sig" "$t/transaction/"
cp "$t/extract/Backtracking-update-macos-arm64.zip" "$t/transaction/"
defaults write com.backtracking.audio.capture updatePreference -string automatic
python3 - "$installed" "$t/transaction" "$1" <<'PYTHON'
import json,subprocess,sys
from pathlib import Path
child=subprocess.Popen(['/usr/bin/true']);child.wait()
payload=dict(installedApp=Path(sys.argv[1]).as_uri()+'/',previousVersion=sys.argv[3],nextVersion='0.2.3',parentPID=child.pid,notes='Validation fixture')
(Path(sys.argv[2])/'transaction.json').write_text(json.dumps(payload))
PYTHON
if open -n "$installed" --args --backtracking-apply-update "$t/transaction"; then
    for i in {1..12}; do [[ -d "$t/transaction" ]] || break; sleep 1; done
fi
after=$(shasum -a 256 "$installed/Contents/MacOS/Backtracking" | cut -d' ' -f1)
test "$after" = "$before"
test "$(defaults read com.backtracking.audio.capture updatePreference)" = automatic
if [[ -d "$t/transaction" ]]; then
    echo "Controlled pending transaction not consumed; installed=$after. Binary rejection unverified."
else
    echo "Controlled pending transaction consumed; old app preserved=$after; automatic preference retained."
    ps -axo command | grep -F "$installed/Contents/MacOS/Backtracking --backtracking-skip-update" | grep -v grep || true
fi
hdiutil detach "$t/new"; hdiutil detach "$t/old"
