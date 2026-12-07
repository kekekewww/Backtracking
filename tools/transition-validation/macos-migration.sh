#!/bin/bash
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
test "$(uname -m)" = arm64
case "$1" in
  0.2.0) expected=da510044e883984f67f22d19658f3817e53adbd4c4c440dd6ce147a7a2125fa7 ;;
  0.2.2) expected=a2950fc54fcfde442016354b003e62f6c66fea4287b2d5d223ea8560574a348a ;;
  *) exit 2 ;;
esac
old="$1"; domain=com.backtracking.audio.capture
work=$(mktemp -d "$RUNNER_TEMP/bt-migrate.XXXXXX")
mount="$work/mount"; mkdir "$mount" "$work/Applications"
app="$work/Applications/Backtracking.app"
version() { /usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$1/Contents/Info.plist"; }
data="$HOME/Library/Application Support/Backtracking/addon-data/migration-probe/user-note.txt"
state() {
  test "$(defaults read "$domain" retainSilence)" = 1
  test "$(defaults read "$domain" updatePreference)" = manual
  { defaults read "$domain" retainSilence; defaults read "$domain" updatePreference; } | shasum -a 256
  echo "$sentinel  $data" | shasum -a 256 -c -
  shasum -a 256 "$data"
}
launch() {
  local result=0 pid=""
  open -n "$app" || result=$?
  sleep 8
  pid=$(pgrep -fx "$app/Contents/MacOS/Backtracking" || true)
  if [[ "$result" != 0 || -z "$pid" ]]; then
    echo "LaunchServices: version $(version "$app") open exit=$result; no verified live process. Runtime not verified."
    return 1
  fi
  echo "LaunchServices: version $(version "$app") PID $pid survived eight seconds"
  kill -TERM "$pid"
  for i in {1..10}; do kill -0 "$pid" 2>/dev/null || return 0; sleep 1; done
  echo 'Process did not terminate'; return 1
}
quarantine() { local result; if result=$(xattr -p com.apple.quarantine "$1" 2>/dev/null); then echo "quarantine $1 = $result"; else echo "quarantine $1 = absent"; fi; }
assess() {
  local status=0
  spctl --assess --type execute -vv "$1" || status=$?
  echo "Gatekeeper assessment status=$status $1"
}
sw_vers
spctl --status
url="https://github.com/kekekewww/Backtracking/releases/download/v$old/Backtracking-$old-macOS-arm64.dmg"
echo "$url"
curl -fLsS --retry 2 "$url" -o "$work/old.dmg"
echo "$expected  $work/old.dmg" | shasum -a 256 -c -
(cd candidates && shasum -a 256 -c SHA256SUMS && cat SHA256SUMS)
quarantine "$work/old.dmg"
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$mount" "$work/old.dmg"
ditto "$mount/Backtracking.app" "$app"
hdiutil detach "$mount"
test "$(version "$app")" = "$old"
shasum -a 256 "$app/Contents/MacOS/Backtracking"
codesign --verify --deep --strict "$app"
defaults write "$domain" updatePreference -string manual
defaults write "$domain" retainSilence -bool true
mkdir -p "$(dirname "$data")"
printf 'Synthetic user record from %s\n' "$old" > "$data"
sentinel=$(shasum -a 256 "$data" | cut -d' ' -f1)
state
quarantine "$app"
assess "$app"
old_launch=passed; launch || old_launch=unverified
state
mv "$app" "$work/previous.app"
candidate=candidates/Backtracking-0.2.3-macOS-arm64.dmg
quarantine "$candidate"
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$mount" "$candidate"
ditto "$mount/Backtracking.app" "$app"
hdiutil detach "$mount"
test "$(version "$app")" = 0.2.3
test "$(/usr/libexec/PlistBuddy -c 'Print :BacktrackingUpdatePublicKey' "$app/Contents/Info.plist")" = "$(cat desktop/update-public-key.hex)"
ditto -x -k candidates/Backtracking-update-macos-arm64.zip "$work/zip"
diff -qr "$work/zip/Backtracking.app" "$app"
codesign --verify --deep --strict "$app"
shasum -a 256 "$app/Contents/MacOS/Backtracking"
quarantine "$app"
assess "$app"
new_launch=passed
for i in 1 2; do launch || new_launch=unverified; state; done
echo "RESULT old=$old old_launch=$old_launch new_launch=$new_launch prefs_and_data=preserved"
# Independent, stricter policy specimen. Never remove quarantine or open an assessed/rejected
# specimen by directly invoking its binary.
specimen="$work/Quarantined.app"
ditto "$app" "$specimen"
xattr -w com.apple.quarantine "0083;$(printf '%x' "$(date +%s)");Backtracking-Validation;" "$specimen"
quarantine "$specimen"
assess "$specimen"
system_profiler SPAudioDataType
