# Backtracking desktop updates

## 使用方式

桌面版可在 **Options → Updates** 查看目前版本、選擇更新方式（**Ask before installing**、**Automatically update at startup** 或 **Check manually**）、手動檢查，以及重看上次更新內容。第一次遇到已簽署的新版會顯示 GitHub Release 說明。**Ask again for the next version** 只跳過當前版本，**Stop asking** 則改為手動檢查。啟用後，手動開啟和登入啟動都會先處理更新，再開始錄音。離線、檢查逾時或更新失敗時會啟動目前版本。較新的 Release 沒有附上已簽署的更新檔時，Windows 版會在 Options 註明新版本，請從 GitHub Releases 下載並覆蓋安裝。

第一次使用需手動安裝已內建發行公鑰的版本。後續可由更新器從 GitHub Release 下載並驗證對應平台的更新檔。

## Update behavior

The desktop updater uses the latest published stable GitHub Release. Windows and macOS check before starting capture on a manual start or at sign-in. The first signed update prompts for consent. Users can skip that version, switch to manual checks, or enable automatic installation. Options contains the installed version, update mode, a manual check, an explicit restart action, and release notes. When a newer release carries no signed files, the Windows app names it in Options and asks for a manual download from GitHub Releases. The updater waits for the running application to exit, keeps a backup, and restores it if the new application cannot report a healthy launch.

## Prepare the release key

Generate a dedicated Ed25519 key and store the private key outside the repository and release assets. Distribute only its public key in the compiled application.

```sh
openssl genpkey -algorithm ED25519 -out /private/path/backtracking-update-key.pem
python3 tools/sign_backtracking_update.py public-key /private/path/backtracking-update-key.pem
```

Backtracking's release public key is stored in [`desktop/update-public-key.hex`](../desktop/update-public-key.hex). CI in the official repository supplies it to both desktop release builds. For a local release build, set `BACKTRACKING_UPDATE_PUBLIC_KEY` to the contents of that file before running the Windows or macOS build command. `tools/build_windows_setup.ps1` sets it from that file by itself and refuses to package a `Backtracking.exe` that lacks the key. Pass `-NoUpdateKey` for a fork or a test build that should not update itself. Keep the matching private key in the maintainer's signing environment. Windows and macOS builds without an embedded key say so in Options and show the GitHub Releases link in place of the update controls.

正式版公鑰已收錄在 [`desktop/update-public-key.hex`](../desktop/update-public-key.hex)，官方 CI 會將它提供給 Windows 與 macOS 桌面版建置。本機建置正式版前，請將檔案中的公鑰設為 `BACKTRACKING_UPDATE_PUBLIC_KEY`。`tools/build_windows_setup.ps1` 會自動從該檔案帶入公鑰，若 `Backtracking.exe` 未內建公鑰則拒絕打包。分支或測試用、不需自我更新的版本可加上 `-NoUpdateKey`。每次發布仍須使用對應的私鑰簽署各平台更新檔。

## Build and sign

Set the application version before building. For Windows it comes from `desktop/windows/Cargo.toml`. For macOS it comes from the app bundle's `CFBundleShortVersionString`. Publish under a stable GitHub tag of the form `vX.Y.Z` with the same version in the signed manifests.

Use these exact artifact names. Each platform adds a matching `.json` and `.json.sig` beside its payload.

| Platform | Signed payload |
| --- | --- |
| Windows x64 | `Backtracking-update-windows-x64.exe` |
| macOS Apple silicon | `Backtracking-update-macos-arm64.zip` |
| macOS Intel | `Backtracking-update-macos-x64.zip` |

For example, sign a Windows release payload using its compiled version.

```sh
python3 tools/sign_backtracking_update.py sign windows-x64 0.2.0 \
  Backtracking-update-windows-x64.exe /private/path/backtracking-update-key.pem
```

On macOS, build on the intended architecture. Set `BACKTRACKING_MAC_CODESIGN_IDENTITY` to the Developer ID identity when preparing a public build. Archive the signed, notarized app as the top-level `Backtracking.app` and sign the archive using the same release key.

```sh
BACKTRACKING_UPDATE_PUBLIC_KEY="$UPDATE_PUBLIC_KEY" bash desktop/macos/build.sh
ditto -c -k --keepParent target/bundled/Backtracking.app Backtracking-update-macos-arm64.zip
python3 tools/sign_backtracking_update.py sign macos-arm64 0.2.0 \
  Backtracking-update-macos-arm64.zip /private/path/backtracking-update-key.pem
```

Each platform's signed payload, manifest, and detached signature are uploaded together, following [Publish a release](#publish-a-release). The manifest contains the platform, version, file name, byte count, and SHA-256. The detached signature is the 64-byte Ed25519 signature of the exact manifest bytes. The user sees the GitHub Release description when offered an update or after a successful install.

The standard release ZIP may continue to contain the desktop application, VST3 and CLAP. Distribute the first updater-enabled build through that manual download. Subsequent desktop updates use the per-platform payload. Plugin files are updated separately while the DAW is closed.

## Publish a release

Always create a draft, upload everything, check the draft, and publish only if the check passes. Do not publish from the GitHub web page: that skips the check.

發布順序固定為：建立草稿並上傳 → 對草稿跑檢查 → 通過才公開。不要在 GitHub 網頁直接按發布，那樣會略過檢查。

1. Put the installers and every update file in one folder, here `release/`. `windows-x64` and `macos-arm64` are required, three files each. `macos-x64` is optional, but if any of its three files is there, all three must be.

2. Check the folder before uploading. The check needs Python 3.11 or newer and OpenSSL 3 or newer (`/usr/bin/openssl` on macOS is LibreSSL and cannot run it).

   ```sh
   VERSION=X.Y.Z
   python3 tools/check_release_assets.py "$VERSION" --dir release
   ```

3. Create the draft and upload the files. `--target` is the pushed commit the builds came from.

   ```sh
   gh release create "v$VERSION" --repo kekekewww/Backtracking --draft \
     --target "$(git rev-parse HEAD)" --title "Backtracking v$VERSION" --notes-file notes.md release/*
   ```

4. Check the draft and publish it with this one line. `&&` runs the publish command only when the check exits with status 0. Keep it as one line and do not pipe the check into another command, which would hide its status.

   ```sh
   python3 tools/check_release_assets.py "$VERSION" --github && gh release edit "v$VERSION" --repo kekekewww/Backtracking --draft=false
   ```

The check downloads the update files to a temporary folder and changes nothing on GitHub. Reading a draft needs a `gh` login with write access. For each platform it verifies that all three files exist and are not empty, that the manifest's version, platform, artifact name, size, and SHA-256 match the payload and the requested version, and that the signature verifies with [`desktop/update-public-key.hex`](../desktop/update-public-key.hex). Pass `--public-key FILE` to verify with another key. It exits with 1 when the release is wrong and 2 when it could not run; either way the release stays a draft. It does not check installers.
