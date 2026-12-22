#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != Darwin ]]; then
  printf '%s\n' 'Backtracking desktop requires macOS with Xcode Command Line Tools.' >&2
  exit 1
fi

source_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_dir="$(cd -- "$source_dir/../.." && pwd)"
cd "$repo_dir"

case "$(uname -m)" in
  arm64) rust_target=aarch64-apple-darwin; swift_target=arm64-apple-macos14.2 ;;
  x86_64) rust_target=x86_64-apple-darwin; swift_target=x86_64-apple-macos14.2 ;;
  *) printf '%s\n' 'Unsupported macOS architecture.' >&2; exit 1 ;;
esac

target_dir="${CARGO_TARGET_DIR:-$repo_dir/target}"
CARGO_TARGET_DIR="$target_dir" cargo build --locked --release --target "$rust_target" -p backtracking-addon-host
app_dir="$target_dir/bundled/Backtracking.app"
mkdir -p "$app_dir/Contents/MacOS" "$app_dir/Contents/Resources"
cp "$source_dir/Info.plist" "$app_dir/Contents/Info.plist"
cp "$repo_dir/assets/Backtracking.icns" "$app_dir/Contents/Resources/Backtracking.icns"
# The Windows app and the plug-in read the same Chinese texts. plutil refuses a file with a mistake in it.
chinese_dir="$app_dir/Contents/Resources/zh-Hant.lproj"
mkdir -p "$chinese_dir"
plutil -convert binary1 -o "$chinese_dir/Localizable.strings" "$repo_dir/crates/backtracking-ui/text/zh-Hant.strings"
plutil -convert binary1 -o "$chinese_dir/InfoPlist.strings" "$source_dir/zh-Hant.lproj/InfoPlist.strings"
cp "$target_dir/$rust_target/release/bt-addon-guard" "$app_dir/Contents/MacOS/bt-addon-guard"
chmod 755 "$app_dir/Contents/MacOS/bt-addon-guard"
if [[ -n "${BACKTRACKING_UPDATE_PUBLIC_KEY:-}" ]]; then
  if [[ ! "$BACKTRACKING_UPDATE_PUBLIC_KEY" =~ ^[a-f0-9]{64}$ ]]; then
    printf '%s\n' 'BACKTRACKING_UPDATE_PUBLIC_KEY must be 64 lowercase hexadecimal characters.' >&2
    exit 1
  fi
  /usr/libexec/PlistBuddy -c "Add :BacktrackingUpdatePublicKey string $BACKTRACKING_UPDATE_PUBLIC_KEY" "$app_dir/Contents/Info.plist"
fi
xcrun --sdk macosx swiftc -swift-version 5 -parse-as-library -O \
  -target "$swift_target" -sdk "$(xcrun --sdk macosx --show-sdk-path)" \
  -import-objc-header "$source_dir/BacktrackingBridging.h" \
  "$source_dir/BacktrackingApp.swift" "$source_dir/SystemAudioTap.swift" "$source_dir/StartupUpdater.swift" \
  "$source_dir/FrequencyWaveform.swift" "$source_dir/RecorderHotkeys.swift" "$source_dir/TestCopy.swift" \
  "$source_dir/WaveformLayout.swift" "$source_dir/WaveformInput.swift" "$source_dir/AddonHost.swift" \
  "$source_dir/CoreLanes.swift" "$source_dir/Localization.swift" \
  "$target_dir/$rust_target/release/libbacktracking_addon_host.a" \
  -framework AppKit -framework CoreAudio -framework AudioToolbox -framework AVFoundation -framework ServiceManagement -framework Carbon -framework CoreGraphics \
  -o "$app_dir/Contents/MacOS/Backtracking"
identity="${BACKTRACKING_MAC_CODESIGN_IDENTITY:--}"
if [[ "$identity" == - ]]; then
  codesign --force --sign - "$app_dir/Contents/MacOS/bt-addon-guard"
  codesign --force --sign - "$app_dir"
else
  codesign --force --options runtime --timestamp --sign "$identity" \
    "$app_dir/Contents/MacOS/bt-addon-guard"
  codesign --force --options runtime --timestamp --sign "$identity" \
    --entitlements "$source_dir/Backtracking.entitlements" "$app_dir"
fi
printf 'Built %s\n' "$app_dir"
