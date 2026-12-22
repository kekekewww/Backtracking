# Backtracking desktop updates

## 使用方式

桌面版可在 **選項 → 更新／Options → Updates** 查看目前版本、選擇更新方式（**安裝前先詢問／Ask before installing**、**啟動時自動更新／Automatically update at startup** 或 **手動檢查／Check manually**）、手動檢查，以及重看上次更新內容。

啟動時先開始錄音，再檢查更新。有新版時會顯示 GitHub Release 說明，並有四個選擇：

- **立即更新／Update now** 只安裝這一次，下個版本會再詢問。
- **更新並啟用自動更新／Update and turn on automatic updates** 安裝這一版，之後的新版本在背景下載，下次啟動時才安裝，不會清除已錄的歷史。
- **下個版本再提示／Ask again for the next version** 只跳過當前版本。
- **不再顯示更新詢問／Stop asking** 改為手動檢查。

同意更新後，Backtracking 會在下載完成時重新啟動，並重新開始記錄歷史。跳過的版本仍可在「選項 → 更新」安裝。離線、檢查逾時或更新失敗時會繼續使用目前版本。安裝失敗的版本不會在每次啟動時重試，重新選擇更新方式後會再試一次。較新的 Release 沒有附上已簽署的更新檔時，「選項」會註明新版本，請從 GitHub Releases 下載並覆蓋安裝。

第一次使用需手動安裝已內建發行公鑰的版本。後續可由更新器從 GitHub Release 下載並驗證對應平台的更新檔。

## Update behavior

The desktop updater uses the latest published stable GitHub Release. On a manual start or at sign-in, Backtracking opens its window and starts capture first, and looks for an update after that. When the first look fails, as it can at sign-in before the network is up, it looks once more after 30 seconds.

A new signed release prompts for consent:

- **Update now** installs this version. The next one asks again.
- **Update and turn on automatic updates** installs this version. Later ones are downloaded in the background and installed at the next start, because a restart clears the capture history.
- **Ask again for the next version** skips this version. Options still offers it.
- **Stop asking** switches to manual checks.

An update that the user accepts restarts the application as soon as it is downloaded, and the dialog says so. Return and Enter choose **Ask again for the next version**, so a dialog that appears while the user types never restarts the application.

Options contains the installed version, update mode, a manual check, an explicit restart action, and release notes. When a newer release carries no signed files, Options names it and asks for a manual download from GitHub Releases.

The updater waits for the running application to exit, keeps a backup, and restores it if the new application cannot report a healthy launch. A version that could not be installed is not tried again at each start; choosing an update mode makes it try once more. A package that waits for the next start is checked again before it is installed: its signature, its size and SHA-256, and that it is newer than the installed version.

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

Upload the signed payload, manifest, and detached signature together before publishing the release. The manifest contains the platform, version, file name, byte count, and SHA-256. The detached signature is the 64-byte Ed25519 signature of the exact manifest bytes. The user sees the GitHub Release description when offered an update or after a successful install.

The standard release ZIP may continue to contain the desktop application, VST3 and CLAP. Distribute the first updater-enabled build through that manual download. Subsequent desktop updates use the per-platform payload. Plugin files are updated separately while the DAW is closed.
