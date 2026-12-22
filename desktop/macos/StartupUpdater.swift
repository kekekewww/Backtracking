import AppKit
import CryptoKit
import Darwin
import Foundation

private let releaseEndpoint = URL(string: "https://api.github.com/repos/kekekewww/Backtracking/releases/latest")!
private let releasesPage = URL(string: "https://github.com/kekekewww/Backtracking/releases")!
private let updateBundleID = "com.backtracking.audio.capture"
private let maximumUpdateSize = 128 * 1024 * 1024
private let applyUpdateFlag = "--backtracking-apply-update"
private let updateReceiptFlag = "--backtracking-update-receipt"
private let updateRecoveryFlag = "--backtracking-update-recovery"
private let skipUpdateFlag = "--backtracking-skip-update"
private let maxReleaseNotesChars = 8_000
private var emptyReleaseNotesFallback: String { tr("This release has no notes.") }

private func normalizedReleaseNotes(_ raw: String?) -> String {
    let trimmed = (raw ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
    if trimmed.isEmpty { return emptyReleaseNotesFallback }
    return String(trimmed.prefix(maxReleaseNotesChars))
}

/// The helper that installs an update leaves the raw value for the app, which has the texts.
private enum UpdateFailure: String, LocalizedError {
    case invalidRelease, invalidSignature, invalidPackage, unconfigured, installation

    var errorDescription: String? {
        switch self {
        case .invalidRelease: tr("The GitHub Release is incomplete or does not match its version.")
        case .invalidSignature: tr("The update's signature could not be verified.")
        case .invalidPackage: tr("The update package is incomplete or is not for this Mac.")
        case .unconfigured: tr("This build does not have a trusted update signing key.")
        case .installation: tr("Could not install the update. Check that the folder Backtracking is in can be written to.")
        }
    }
}

/// Begins the helper's note when the previous version could not be put back. Its place follows.
private let notRestored = "notRestored:"

private struct UpdateVersion: Comparable {
    let parts: [UInt64]

    init?(_ text: String) {
        let fields = text.split(separator: ".", omittingEmptySubsequences: false)
        guard fields.count == 3,
              fields.allSatisfy({ !$0.isEmpty && ($0.count == 1 || $0.first != "0") }),
              fields.allSatisfy({ $0.utf8.allSatisfy { 48...57 ~= $0 } }) else { return nil }
        let numbers = fields.compactMap { UInt64($0) }
        guard numbers.count == 3 else { return nil }
        parts = numbers
    }

    static func < (lhs: Self, rhs: Self) -> Bool {
        lhs.parts.lexicographicallyPrecedes(rhs.parts)
    }
}

private struct GitHubUpdate: Decodable {
    struct Asset: Decodable {
        let name: String
        let browser_download_url: URL
        let size: Int
    }

    let tag_name: String
    let body: String?
    let draft: Bool
    let prerelease: Bool
    let assets: [Asset]

    var version: String? {
        guard !draft, !prerelease, tag_name.first == "v" else { return nil }
        let version = String(tag_name.dropFirst())
        return UpdateVersion(version) == nil ? nil : version
    }

    /// False for a release that has to be downloaded and installed by hand.
    var hasUpdateAssets: Bool {
        [UpdateManifest.name, UpdateManifest.name + ".sig", UpdateManifest.artifactName]
            .allSatisfy { name in assets.contains { $0.name == name } }
    }

    func asset(_ name: String) throws -> Asset {
        let matches = assets.filter { $0.name == name }
        guard let asset = matches.first, matches.count == 1,
              asset.browser_download_url == URL(
                string: "https://github.com/kekekewww/Backtracking/releases/download/\(tag_name)/\(name)"
              ) else { throw UpdateFailure.invalidRelease }
        return asset
    }
}

private struct UpdateManifest: Codable, Sendable {
    let version: String
    let platform: String
    let artifact: String
    let size: Int
    let sha256: String

    static var platform: String {
        #if arch(arm64)
        "macos-arm64"
        #else
        "macos-x64"
        #endif
    }

    static var name: String { "Backtracking-update-\(platform).json" }
    static var artifactName: String { "Backtracking-update-\(platform).zip" }

    static func verify(_ bytes: Data, signature: Data, publicKey: String?) throws -> Self {
        guard let publicKey, let keyBytes = Data(lowercaseHex: publicKey), keyBytes.count == 32 else {
            throw UpdateFailure.unconfigured
        }
        let key = try Curve25519.Signing.PublicKey(rawRepresentation: keyBytes)
        guard signature.count == 64, key.isValidSignature(signature, for: bytes) else {
            throw UpdateFailure.invalidSignature
        }
        let manifest = try JSONDecoder().decode(Self.self, from: bytes)
        guard UpdateVersion(manifest.version) != nil, manifest.platform == platform,
              manifest.artifact == artifactName, (1...maximumUpdateSize).contains(manifest.size),
              Data(lowercaseHex: manifest.sha256)?.count == 32 else {
            throw UpdateFailure.invalidRelease
        }
        return manifest
    }

    func verifyArchive(_ url: URL) throws {
        let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
        guard (attributes[.size] as? NSNumber)?.intValue == size,
              attributes[.type] as? FileAttributeType == .typeRegular else { throw UpdateFailure.invalidPackage }
        let input = try FileHandle(forReadingFrom: url)
        defer { try? input.close() }
        var hash = SHA256()
        while let chunk = try input.read(upToCount: 256 * 1024), !chunk.isEmpty {
            hash.update(data: chunk)
        }
        guard Data(hash.finalize()) == Data(lowercaseHex: sha256) else { throw UpdateFailure.invalidPackage }
    }
}

private extension Data {
    init?(lowercaseHex text: String) {
        let bytes = Array(text.utf8)
        guard bytes.count.isMultiple(of: 2),
              bytes.allSatisfy({ 48...57 ~= $0 || 97...102 ~= $0 }) else { return nil }
        let digits: [UInt8] = bytes.map { $0 <= 57 ? $0 - 48 : $0 - 87 }
        self.init()
        reserveCapacity(digits.count / 2)
        for offset in stride(from: 0, to: digits.count, by: 2) {
            let high: UInt8 = digits[offset] << 4
            append(high | digits[offset + 1])
        }
    }
}

/// Where a package that was downloaded while Backtracking ran waits for its next start. macOS empties
/// the temporary folder when the Mac restarts, so it is not kept there.
private let waitingUpdateFolder = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first?
    .appendingPathComponent(updateBundleID, isDirectory: true)
    .appendingPathComponent("Update", isDirectory: true)

/// The update in `directory`, when it is whole, signed and newer than `installed`.
private func readWaitingUpdate(_ directory: URL, publicKey: String?, installed: String) throws -> UpdateTransaction {
    // Written last, so a download that was cut short has none.
    let transaction = try UpdateTransaction.read(directory)
    let manifest = try UpdateManifest.verify(
        Data(contentsOf: directory.appendingPathComponent(UpdateManifest.name)),
        signature: Data(contentsOf: directory.appendingPathComponent(UpdateManifest.name + ".sig")),
        publicKey: publicKey
    )
    guard manifest.version == transaction.nextVersion, let next = UpdateVersion(manifest.version),
          let current = UpdateVersion(installed), next > current else { throw UpdateFailure.invalidRelease }
    try manifest.verifyArchive(directory.appendingPathComponent(manifest.artifact))
    return transaction
}

private struct UpdateTransaction: Codable {
    let installedApp: URL
    let previousVersion: String
    let nextVersion: String
    let parentPID: Int32
    let notes: String

    static let name = "transaction.json"
    static let health = "started"

    static func read(_ directory: URL) throws -> Self {
        try JSONDecoder().decode(Self.self, from: Data(contentsOf: directory.appendingPathComponent(name)))
    }
}

@MainActor
final class StartupUpdater: NSObject {
    private struct AvailableUpdate {
        let version: String
        let notes: String
        let asset: GitHubUpdate.Asset
        let manifest: UpdateManifest
        let manifestBytes: Data
        let signature: Data
    }

    private enum Preference: String { case ask, automatic, manual }
    private let isTestCopy: Bool
    private var defaults: UserDefaults? { isTestCopy ? nil : .standard }
    private var busy = false
    private var availableUpdate: AvailableUpdate?
    private var confirmingInstall = false
    private var releaseNotesExpanded = true
    private var lastUpdateExpanded = false
    /// Says in Backtracking's window what goes on.
    var notify: ((String) -> Void)?
    private weak var modePopup: NSPopUpButton?
    private weak var checkButton: NSButton?
    private weak var status: NSTextField?
    /// Kept for the Updates page, which can be opened long after the check at the start.
    private var statusText = "" {
        didSet { status?.stringValue = statusText }
    }
    private weak var availableContainer: NSStackView?
    private weak var lastUpdateContainer: NSStackView?
    private weak var releaseNotesText: NSTextField?
    private weak var releaseNotesToggle: NSButton?
    private weak var lastUpdateText: NSTextField?
    private weak var lastUpdateToggle: NSButton?

    init(isTestCopy: Bool = false) {
        self.isTestCopy = isTestCopy
        super.init()
    }

    private var version: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0.0.0"
    }

    private var publicKey: String? {
        Bundle.main.object(forInfoDictionaryKey: "BacktrackingUpdatePublicKey") as? String
    }

    private var preference: Preference {
        get { Preference(rawValue: defaults?.string(forKey: "updatePreference") ?? "") ?? .ask }
        set {
            defaults?.set(newValue.rawValue, forKey: "updatePreference")
            modePopup?.selectItem(at: Self.modes.firstIndex(of: newValue) ?? 0)
        }
    }

    // The same three choices, in the same words, as the Windows app.
    private static let modes: [Preference] = [.ask, .automatic, .manual]
    private static var modeLabels: [String] {
        [tr("Ask before installing"), tr("Automatically update at startup"), tr("Check manually")]
    }

    func makeOptionsTab() -> NSTabViewItem {
        let versionLabel = NSTextField(labelWithString: tr("Installed version: v{version}", ["version": version]))
        let open = NSButton(title: tr("Open GitHub Releases"), target: self, action: #selector(openReleases))
        let status = NSTextField(wrappingLabelWithString: statusText)
        self.status = status
        var rows: [NSView] = [versionLabel]
        if publicKey == nil {
            status.stringValue =
                tr("Automatic updates are unavailable for this build. Install a signed release to enable them.")
            rows += [status, open]
        } else {
            let mode = NSPopUpButton(frame: .zero, pullsDown: false)
            mode.addItems(withTitles: Self.modeLabels)
            mode.selectItem(at: Self.modes.firstIndex(of: preference) ?? 0)
            mode.target = self
            mode.action = #selector(modeChanged(_:))
            modePopup = mode
            let check = NSButton(title: tr("Check for updates"), target: self, action: #selector(checkManually))
            check.isEnabled = !busy
            checkButton = check

            let avail = NSStackView(views: [])
            avail.orientation = .vertical
            avail.alignment = .leading
            avail.spacing = 8
            availableContainer = avail

            let last = NSStackView(views: [])
            last.orientation = .vertical
            last.alignment = .leading
            last.spacing = 6
            lastUpdateContainer = last

            rows += [mode, check, avail, status, last, open]
            rebuildAvailableSection()
            rebuildLastUpdateSection()
        }
        let stack = NSStackView(views: rows)
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 12
        stack.edgeInsets = NSEdgeInsets(top: 16, left: 16, bottom: 16, right: 16)
        let tab = NSTabViewItem(identifier: "update")
        tab.label = "Updates"
        tab.view = stack
        return tab
    }

    private func rebuildAvailableSection() {
        guard let container = availableContainer else { return }
        for view in container.arrangedSubviews {
            container.removeArrangedSubview(view)
            view.removeFromSuperview()
        }
        guard let update = availableUpdate else {
            container.isHidden = true
            return
        }
        container.isHidden = false
        let heading = NSTextField(labelWithString: tr("Available version: v{version}", ["version": update.version]))
        let toggle = NSButton(
            title: (releaseNotesExpanded ? "▾ " : "▸ ") + tr("Release notes"),
            target: self, action: #selector(toggleReleaseNotes)
        )
        toggle.isBordered = false
        toggle.font = .systemFont(ofSize: 14, weight: .semibold)
        releaseNotesToggle = toggle
        let notesLabel = NSTextField(wrappingLabelWithString: update.notes)
        notesLabel.font = .systemFont(ofSize: 13)
        notesLabel.isSelectable = true
        notesLabel.isHidden = !releaseNotesExpanded
        releaseNotesText = notesLabel
        container.addArrangedSubview(heading)
        container.addArrangedSubview(toggle)
        container.addArrangedSubview(notesLabel)
        if confirmingInstall {
            let warn = NSTextField(wrappingLabelWithString: tr("Backtracking will restart and begin a new capture history."))
            warn.font = .systemFont(ofSize: 13)
            let installBtn = NSButton(title: tr("Install and restart"), target: self, action: #selector(confirmInstallNow))
            installBtn.isEnabled = !busy
            let cancelBtn = NSButton(title: tr("Cancel"), target: self, action: #selector(cancelInstallConfirm))
            let row = NSStackView(views: [installBtn, cancelBtn])
            row.spacing = 8
            container.addArrangedSubview(warn)
            container.addArrangedSubview(row)
        } else {
            let updateBtn = NSButton(title: tr("Update now…"), target: self, action: #selector(requestInstallConfirm))
            updateBtn.isEnabled = !busy
            container.addArrangedSubview(updateBtn)
        }
    }

    private func rebuildLastUpdateSection() {
        guard let container = lastUpdateContainer else { return }
        for view in container.arrangedSubviews {
            container.removeArrangedSubview(view)
            view.removeFromSuperview()
        }
        guard let lastVer = defaults?.string(forKey: "lastUpdateVersion"), !lastVer.isEmpty else {
            container.isHidden = true
            return
        }
        container.isHidden = false
        let toggle = NSButton(
            title: (lastUpdateExpanded ? "▾ " : "▸ ") + tr("Last update: v{version}", ["version": lastVer]),
            target: self, action: #selector(toggleLastUpdateNotes)
        )
        toggle.isBordered = false
        toggle.font = .systemFont(ofSize: 14, weight: .semibold)
        lastUpdateToggle = toggle
        let notes = normalizedReleaseNotes(defaults?.string(forKey: "lastUpdateNotes"))
        let notesLabel = NSTextField(wrappingLabelWithString: notes)
        notesLabel.font = .systemFont(ofSize: 13)
        notesLabel.isSelectable = true
        notesLabel.isHidden = !lastUpdateExpanded
        lastUpdateText = notesLabel
        container.addArrangedSubview(toggle)
        container.addArrangedSubview(notesLabel)
    }

    @objc private func toggleReleaseNotes() {
        releaseNotesExpanded.toggle()
        releaseNotesToggle?.title = (releaseNotesExpanded ? "▾ " : "▸ ") + tr("Release notes")
        releaseNotesText?.isHidden = !releaseNotesExpanded
    }

    @objc private func toggleLastUpdateNotes() {
        lastUpdateExpanded.toggle()
        let lastVer = defaults?.string(forKey: "lastUpdateVersion") ?? version
        lastUpdateToggle?.title = (lastUpdateExpanded ? "▾ " : "▸ ") + tr("Last update: v{version}", ["version": lastVer])
        lastUpdateText?.isHidden = !lastUpdateExpanded
    }

    @objc private func requestInstallConfirm() {
        confirmingInstall = true
        rebuildAvailableSection()
    }

    @objc private func cancelInstallConfirm() {
        confirmingInstall = false
        rebuildAvailableSection()
    }

    @objc private func confirmInstallNow() {
        guard !busy, let update = availableUpdate else { return }
        availableUpdate = nil
        confirmingInstall = false
        busy = true
        checkButton?.isEnabled = false
        rebuildAvailableSection()
        statusText = tr("Downloading and verifying the update…")
        Task {
            do {
                try await installNow(update)
            } catch {
                busy = false
                checkButton?.isEnabled = true
                statusText = error.localizedDescription
            }
        }
    }

    static func otherLaunchDuringUpdate() -> Bool {
        let args = CommandLine.arguments
        if args.count == 3, (args[1] == applyUpdateFlag || args[1] == updateReceiptFlag || args[1] == updateRecoveryFlag) {
            return false
        }
        let installed = Bundle.main.bundleURL.resolvingSymlinksInPath()
        guard installed.pathExtension == "app" else { return false }
        let lockURL = installed.deletingLastPathComponent().appendingPathComponent(".Backtracking-update.lock")
        let fd = open(lockURL.path, O_NOFOLLOW | O_RDWR)
        guard fd >= 0 else { return false }
        defer { close(fd) }
        if flock(fd, LOCK_EX | LOCK_NB) == 0 {
            flock(fd, LOCK_UN)
            return false
        }
        return errno == EWOULDBLOCK
    }

    private static func cleanOldTransactions() {
        let fm = FileManager.default
        let root = fm.temporaryDirectory
        guard let entries = try? fm.contentsOfDirectory(
            at: root, includingPropertiesForKeys: [.contentModificationDateKey, .isDirectoryKey, .isSymbolicLinkKey],
            options: []
        ) else { return }
        let cutoff = Date().addingTimeInterval(-86_400)
        for url in entries where url.lastPathComponent.hasPrefix("backtracking-update-") {
            guard let vals = try? url.resourceValues(forKeys: [.contentModificationDateKey, .isDirectoryKey, .isSymbolicLinkKey]),
                  vals.isDirectory == true, vals.isSymbolicLink != true,
                  let modified = vals.contentModificationDate, modified < cutoff else { continue }
            try? fm.removeItem(at: url)
        }
    }

    /// Starts installing the update that an earlier run downloaded. True means that this copy should
    /// quit now, and the new version opens in its place.
    func installWaitingUpdate() -> Bool {
        let started = [updateReceiptFlag, updateRecoveryFlag, skipUpdateFlag]
        guard !isTestCopy, !CommandLine.arguments.contains(where: { started.contains($0) }),
              let waitingUpdateFolder else { return false }
        let fm = FileManager.default
        let directory = Self.temporaryFolder()
        // It leaves its place first, so one that cannot be installed is not tried at each start.
        guard (try? fm.moveItem(at: waitingUpdateFolder, to: directory)) != nil else { return false }
        do {
            guard preference == .automatic else { throw UpdateFailure.invalidRelease }
            let waiting = try readWaitingUpdate(directory, publicKey: publicKey, installed: version)
            try install(directory, nextVersion: waiting.nextVersion, notes: waiting.notes)
            return true
        } catch {
            try? fm.removeItem(at: directory)
            return false
        }
    }

    /// Calls `ready` to open Backtracking and start recording, and looks for an update after that.
    func checkAtLaunch(ready: @escaping @MainActor () -> Void) {
        let arguments = CommandLine.arguments
        if arguments.count == 3, arguments[1] == updateRecoveryFlag {
            let directory = URL(fileURLWithPath: arguments[2], isDirectory: true)
            let note = try? String(contentsOf: directory.appendingPathComponent("recovered"), encoding: .utf8)
            let reason = note.map { note in
                note.hasPrefix(notRestored)
                    ? tr("Could not restore the previous version. Its backup is {place}.",
                         ["place": String(note.dropFirst(notRestored.count))])
                    : UpdateFailure(rawValue: note)?.localizedDescription ?? note
            }
            let message = [tr("The previous version was started again."), reason].compactMap { $0 }.joined(separator: "\n\n")
            if let failed = try? UpdateTransaction.read(directory) {
                defaults?.set(failed.nextVersion, forKey: "failedUpdateVersion")
            }
            try? FileManager.default.removeItem(at: directory)
            ready()
            showNotes(title: tr("The update was not completed"), notes: message, buttons: [tr("OK")])
            return
        }
        if arguments.count == 3, arguments[1] == updateReceiptFlag {
            let directory = URL(fileURLWithPath: arguments[2], isDirectory: true)
            let receipt = try? UpdateTransaction.read(directory)
            if let receipt, receipt.nextVersion == version,
               receipt.installedApp.resolvingSymlinksInPath() == Bundle.main.bundleURL.resolvingSymlinksInPath() {
                do {
                    try Data(version.utf8).write(
                        to: directory.appendingPathComponent(UpdateTransaction.health), options: .atomic
                    )
                } catch { ready(); return }
                ready()
                defaults?.set(receipt.notes, forKey: "lastUpdateNotes")
                defaults?.set(receipt.nextVersion, forKey: "lastUpdateVersion")
                rebuildLastUpdateSection()
                showNotes(title: tr("Updated to Backtracking v{version}", ["version": receipt.nextVersion]),
                          notes: receipt.notes, buttons: [tr("OK")])
            } else {
                ready()
            }
            return
        }
        ready()
        Self.cleanOldTransactions()
        guard !arguments.contains(skipUpdateFlag), preference != .manual, publicKey != nil else { return }
        Task { await check(startup: true) }
    }

    @objc private func modeChanged(_ popup: NSPopUpButton) {
        guard Self.modes.indices.contains(popup.indexOfSelectedItem) else { return }
        preference = Self.modes[popup.indexOfSelectedItem]
        // A new choice forgets the version that was skipped, as on Windows.
        defaults?.removeObject(forKey: "skippedUpdateVersion")
        defaults?.removeObject(forKey: "failedUpdateVersion")
    }

    @objc private func checkManually() {
        Task { await check(startup: false) }
    }

    @objc private func openReleases() {
        NSWorkspace.shared.open(releasesPage)
    }

    @objc private func showPreviousNotes() {
        let version = defaults?.string(forKey: "lastUpdateVersion") ?? self.version
        showNotes(title: tr("Last update: v{version}", ["version": version]),
                  notes: defaults?.string(forKey: "lastUpdateNotes") ?? "", buttons: [tr("OK")])
    }

    /// Looks for a newer release. At a start it also acts on it, as the update mode says.
    private func check(startup: Bool) async {
        guard !busy, !isTestCopy else { return }
        busy = true
        checkButton?.isEnabled = false
        statusText = tr("Checking GitHub Releases…")
        defer { busy = false; checkButton?.isEnabled = true }
        var accepted = false
        do {
            guard let publicKey else { throw UpdateFailure.unconfigured }
            let release = try await latestRelease(startup: startup)
            guard let newVersion = release.version, let candidate = UpdateVersion(newVersion),
                  let current = UpdateVersion(version), candidate > current else {
                statusText = tr("There is no newer stable update.")
                return
            }
            guard release.hasUpdateAssets else {
                statusText = tr(
                    "Backtracking v{version} is available. Download it from GitHub Releases and install it over this version.",
                    ["version": newVersion]
                )
                return
            }
            let manifestAsset = try release.asset(UpdateManifest.name)
            let signatureAsset = try release.asset(UpdateManifest.name + ".sig")
            async let manifestData = updateData(manifestAsset.browser_download_url, timeout: 8, limit: 8_192)
            async let signatureData = updateData(signatureAsset.browser_download_url, timeout: 8, limit: 64)
            let (manifestBytes, signature) = try await (manifestData, signatureData)
            let manifest = try UpdateManifest.verify(manifestBytes, signature: signature, publicKey: publicKey)
            let asset = try release.asset(manifest.artifact)
            guard manifest.version == newVersion, asset.size == manifest.size else { throw UpdateFailure.invalidRelease }
            let update = AvailableUpdate(
                version: newVersion, notes: normalizedReleaseNotes(release.body), asset: asset,
                manifest: manifest, manifestBytes: manifestBytes, signature: signature
            )
            let passedOver = ["skippedUpdateVersion", "failedUpdateVersion"].compactMap { defaults?.string(forKey: $0) }
            guard startup, !passedOver.contains(newVersion) else {
                offer(update)
                return
            }
            if preference == .automatic, let waitingUpdateFolder {
                // Recording goes on, and a restart would clear what it holds.
                statusText = tr("Downloading and verifying the update…")
                try await download(update, into: waitingUpdateFolder)
                statusText = tr("Backtracking v{version} is downloaded. It is installed the next time Backtracking starts.",
                                ["version": newVersion])
                return
            }
            let buttons = [tr("Update now"), tr("Update and turn on automatic updates"),
                           tr("Ask again for the next version"), tr("Stop asking")]
            let answer = await ask(title: tr("Backtracking v{version} is available", ["version": newVersion]),
                                   detail: tr("Backtracking restarts when the update is downloaded, and begins a new capture history."),
                                   notes: update.notes, buttons: buttons, harmless: 2)
            switch answer.rawValue - NSApplication.ModalResponse.alertFirstButtonReturn.rawValue {
            case 0:
                break  // Only this one: the next version asks again.
            case 1:
                preference = .automatic
            case 3:
                preference = .manual
                offer(update)
                return
            default:
                defaults?.set(newVersion, forKey: "skippedUpdateVersion")
                offer(update)
                return
            }
            accepted = true
            statusText = tr("Downloading and verifying the update…")
            notify?(tr("Downloading Backtracking v{version}. It restarts when the update is ready.", ["version": newVersion]))
            try await installNow(update)
        } catch {
            statusText = error.localizedDescription
            if accepted {
                notify?(tr("The update was not completed"))
                _ = await ask(title: tr("The update was not completed"), notes: error.localizedDescription, buttons: [tr("OK")])
            }
        }
    }

    /// The Mac can open Backtracking at login before the network is up, so a start looks twice.
    private func latestRelease(startup: Bool) async throws -> GitHubUpdate {
        let data: Data
        do {
            data = try await updateData(releaseEndpoint, timeout: 4, limit: 1_048_576)
        } catch {
            guard startup else { throw error }
            statusText = error.localizedDescription
            try await Task.sleep(nanoseconds: 30_000_000_000)
            data = try await updateData(releaseEndpoint, timeout: 4, limit: 1_048_576)
        }
        return try JSONDecoder().decode(GitHubUpdate.self, from: data)
    }

    /// Offers `update` on the Updates page.
    private func offer(_ update: AvailableUpdate) {
        availableUpdate = update
        confirmingInstall = false
        releaseNotesExpanded = true
        rebuildAvailableSection()
        statusText = tr("A signed update is available.")
    }

    private static func temporaryFolder() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("backtracking-update-\(UUID().uuidString)", isDirectory: true)
    }

    /// Downloads the update, installs it and quits. The new version starts by itself.
    private func installNow(_ update: AvailableUpdate) async throws {
        let directory = Self.temporaryFolder()
        try await download(update, into: directory)
        do {
            try install(directory, nextVersion: update.version, notes: update.notes)
        } catch {
            try? FileManager.default.removeItem(at: directory)
            throw error
        }
        NSApp.terminate(nil)
    }

    /// Puts the update's checked package into `directory`, with all else that `install` needs.
    private func download(_ update: AvailableUpdate, into directory: URL) async throws {
        let fm = FileManager.default
        let installed = Bundle.main.bundleURL.resolvingSymlinksInPath()
        // Told now, not after a download that is of no use.
        guard installed.pathExtension == "app",
              fm.isWritableFile(atPath: installed.deletingLastPathComponent().path) else { throw UpdateFailure.installation }
        try? fm.removeItem(at: directory)
        try fm.createDirectory(at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        var complete = false
        defer { if !complete { try? fm.removeItem(at: directory) } }

        let manifest = update.manifest
        let package = directory.appendingPathComponent(manifest.artifact)
        try await downloadUpdate(update.asset.browser_download_url, to: package, expectedSize: manifest.size)
        try await Task.detached(priority: .utility) { try manifest.verifyArchive(package) }.value
        try update.manifestBytes.write(to: directory.appendingPathComponent(UpdateManifest.name), options: .atomic)
        try update.signature.write(to: directory.appendingPathComponent(UpdateManifest.name + ".sig"), options: .atomic)
        try writeTransaction(in: directory, nextVersion: update.version, notes: update.notes)
        complete = true
    }

    private func writeTransaction(in directory: URL, nextVersion: String, notes: String) throws {
        let transaction = UpdateTransaction(
            installedApp: Bundle.main.bundleURL.resolvingSymlinksInPath(), previousVersion: version,
            nextVersion: nextVersion, parentPID: getpid(), notes: notes
        )
        try JSONEncoder().encode(transaction).write(to: directory.appendingPathComponent(UpdateTransaction.name), options: .atomic)
    }

    /// Starts the helper, which waits for this copy to quit, puts the version in `directory` in its
    /// place and starts it.
    private func install(_ directory: URL, nextVersion: String, notes: String) throws {
        guard let binary = Bundle.main.executableURL else { throw UpdateFailure.installation }
        // The app can have moved since the download, and it has another process now.
        try writeTransaction(in: directory, nextVersion: nextVersion, notes: notes)
        let helper = directory.appendingPathComponent("BacktrackingUpdater")
        try FileManager.default.copyItem(at: binary, to: helper)
        _ = try launch(helper, [applyUpdateFlag, directory.path])
    }

    /// `showNotes` for an async function. It runs from the run loop: a dialog inside a job of the main
    /// queue holds that queue up, and the waveform behind the dialog would stand still.
    private func ask(
        title: String, detail: String = "", notes: String, buttons: [String], harmless: Int = 0
    ) async -> NSApplication.ModalResponse {
        await withCheckedContinuation { continuation in
            RunLoop.main.perform(inModes: [.common]) {
                MainActor.assumeIsolated {
                    continuation.resume(returning: self.showNotes(
                        title: title, detail: detail, notes: notes, buttons: buttons, harmless: harmless
                    ))
                }
            }
        }
    }

    /// `harmless` is the button that Return presses: the dialog can appear while the user types.
    @discardableResult
    private func showNotes(
        title: String, detail: String = "", notes: String, buttons: [String], harmless: Int = 0
    ) -> NSApplication.ModalResponse {
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = detail
        for title in buttons { alert.addButton(withTitle: title) }
        for (index, button) in alert.buttons.enumerated() { button.keyEquivalent = index == harmless ? "\r" : "" }
        if !notes.isEmpty {
            let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 480, height: 230))
            scroll.hasVerticalScroller = true
            scroll.borderType = .bezelBorder
            let text = NSTextView(frame: scroll.bounds)
            text.isEditable = false
            text.isRichText = false
            text.isVerticallyResizable = true
            text.autoresizingMask = .width
            text.textContainer?.widthTracksTextView = true
            text.string = notes
            scroll.documentView = text
            alert.accessoryView = scroll
        }
        NSApp.activate(ignoringOtherApps: true)
        return alert.runModal()
    }

    static func runHelperIfRequested() -> Bool {
        let args = CommandLine.arguments
        guard args.count == 3, args[1] == applyUpdateFlag else { return false }
        applyUpdate(at: URL(fileURLWithPath: args[2], isDirectory: true))
        return true
    }
}

private func updateData(_ url: URL, timeout: TimeInterval, limit: Int) async throws -> Data {
    let session = makeUpdateSession(timeout: timeout)
    defer { session.invalidateAndCancel() }
    let (bytes, response) = try await session.bytes(for: updateRequest(url))
    try validate(response)
    var data = Data()
    for try await byte in bytes {
        guard data.count < limit else { throw UpdateFailure.invalidPackage }
        data.append(byte)
    }
    return data
}

private func downloadUpdate(_ url: URL, to output: URL, expectedSize: Int) async throws {
    let session = makeUpdateSession(timeout: 60)
    defer { session.invalidateAndCancel() }
    let (bytes, response) = try await session.bytes(for: updateRequest(url))
    try validate(response)
    guard FileManager.default.createFile(atPath: output.path, contents: nil) else {
        throw UpdateFailure.installation
    }
    let file = try FileHandle(forWritingTo: output)
    defer { try? file.close() }
    var chunk = Data()
    var count = 0
    for try await byte in bytes {
        guard count < expectedSize else { throw UpdateFailure.invalidPackage }
        count += 1
        chunk.append(byte)
        if chunk.count == 64 * 1024 {
            try file.write(contentsOf: chunk)
            chunk.removeAll(keepingCapacity: true)
        }
    }
    guard count == expectedSize else { throw UpdateFailure.invalidPackage }
    try file.write(contentsOf: chunk)
    try file.synchronize()
}

private func makeUpdateSession(timeout: TimeInterval) -> URLSession {
    let config = URLSessionConfiguration.ephemeral
    config.timeoutIntervalForRequest = timeout
    config.timeoutIntervalForResource = timeout
    return URLSession(configuration: config)
}

private func updateRequest(_ url: URL) -> URLRequest {
    var request = URLRequest(url: url)
    request.setValue("Backtracking macOS updater", forHTTPHeaderField: "User-Agent")
    return request
}

private func validate(_ response: URLResponse) throws {
    guard let http = response as? HTTPURLResponse, http.statusCode == 200,
          let url = http.url, url.scheme == "https",
          let host = url.host,
          host == "api.github.com" || host == "github.com" || host == "release-assets.githubusercontent.com" ||
          host == "objects.githubusercontent.com" else { throw UpdateFailure.invalidRelease }
}

private func launch(_ executable: URL, _ arguments: [String]) throws -> Process {
    let process = Process()
    process.executableURL = executable
    process.arguments = arguments
    try process.run()
    return process
}

private func run(_ command: String, _ arguments: [String]) throws {
    let child = try launch(URL(fileURLWithPath: command), arguments)
    child.waitUntilExit()
    guard child.terminationStatus == 0 else { throw UpdateFailure.installation }
}

private func applyUpdate(at directory: URL) {
    let fm = FileManager.default
    guard let transaction = try? UpdateTransaction.read(directory),
          transaction.parentPID > 1,
          transaction.installedApp.pathExtension == "app",
          let original = Bundle(url: transaction.installedApp),
          original.bundleIdentifier == updateBundleID,
          let originalBinary = original.executableURL,
          let previous = UpdateVersion(transaction.previousVersion),
          let candidate = UpdateVersion(transaction.nextVersion), candidate > previous else { return }

    let deadline = Date().addingTimeInterval(20)
    while kill(transaction.parentPID, 0) == 0, Date() < deadline { Thread.sleep(forTimeInterval: 0.05) }
    guard kill(transaction.parentPID, 0) != 0, errno == ESRCH else { return }

    let installed = transaction.installedApp
    var keepTransactionDir = false
    defer { if !keepTransactionDir { try? fm.removeItem(at: directory) } }
    let lockURL = installed.deletingLastPathComponent().appendingPathComponent(".Backtracking-update.lock")
    let lock = open(lockURL.path, O_CREAT | O_NOFOLLOW | O_RDWR, S_IRUSR | S_IWUSR)
    guard lock >= 0 else {
        keepTransactionDir = startAgain(originalBinary, directory, note: UpdateFailure.installation.rawValue)
        return
    }
    defer { close(lock) }
    guard flock(lock, LOCK_EX | LOCK_NB) == 0 else { return }
    guard original.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String == transaction.previousVersion else { return }

    var replacementDirectory: URL?
    var swapped = false
    var preserveBackup = false
    defer {
        if !preserveBackup, let replacementDirectory { try? fm.removeItem(at: replacementDirectory) }
    }

    do {
        let manifest = try UpdateManifest.verify(
            Data(contentsOf: directory.appendingPathComponent(UpdateManifest.name)),
            signature: Data(contentsOf: directory.appendingPathComponent(UpdateManifest.name + ".sig")),
            publicKey: original.object(forInfoDictionaryKey: "BacktrackingUpdatePublicKey") as? String
        )
        guard manifest.version == transaction.nextVersion else { throw UpdateFailure.invalidRelease }
        let archive = directory.appendingPathComponent(manifest.artifact)
        try manifest.verifyArchive(archive)
        let staging = try fm.url(for: .itemReplacementDirectory, in: .userDomainMask, appropriateFor: installed, create: true)
        replacementDirectory = staging
        try run("/usr/bin/ditto", ["-x", "-k", archive.path, staging.path])
        let app = staging.appendingPathComponent("Backtracking.app")
        guard let bundle = Bundle(url: app), bundle.bundleIdentifier == updateBundleID,
              bundle.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String == manifest.version else {
            throw UpdateFailure.invalidPackage
        }
        try run("/usr/bin/codesign", ["--verify", "--strict", "--deep", app.path])
        try swap(installed, app)
        swapped = true

        let child = try launch(originalBinary, [updateReceiptFlag, directory.path])
        let health = directory.appendingPathComponent(UpdateTransaction.health)
        let readyBy = Date().addingTimeInterval(20)
        while child.isRunning, !fm.fileExists(atPath: health.path), Date() < readyBy {
            Thread.sleep(forTimeInterval: 0.05)
        }
        if child.isRunning, (try? String(contentsOf: health, encoding: .utf8)) == manifest.version { return }
        if child.isRunning {
            child.terminate()
            let stopBy = Date().addingTimeInterval(2)
            while child.isRunning, Date() < stopBy { Thread.sleep(forTimeInterval: 0.05) }
            if child.isRunning { kill(child.processIdentifier, SIGKILL) }
            child.waitUntilExit()
        }
        throw UpdateFailure.installation
    } catch {
        let recoveryNote = (error as? UpdateFailure)?.rawValue ?? error.localizedDescription
        if swapped, let replacementDirectory {
            let backup = replacementDirectory.appendingPathComponent("Backtracking.app")
            do { try swap(installed, backup) }
            catch {
                // The previous version is whole, in another place. It starts from there and says so.
                preserveBackup = true
                let binary = backup.appendingPathComponent("Contents/MacOS").appendingPathComponent(originalBinary.lastPathComponent)
                keepTransactionDir = startAgain(binary, directory, note: notRestored + backup.path)
                return
            }
        }
        keepTransactionDir = startAgain(originalBinary, directory, note: recoveryNote)
    }
}

/// Starts the version that is still installed, which says why: `note` is an `UpdateFailure` or what
/// the system says. True means that it reads and removes the folder.
private func startAgain(_ binary: URL, _ directory: URL, note: String) -> Bool {
    if (try? Data(note.utf8).write(to: directory.appendingPathComponent("recovered"), options: .atomic)) != nil,
       (try? launch(binary, [updateRecoveryFlag, directory.path])) != nil { return true }
    _ = try? launch(binary, [skipUpdateFlag])
    return false
}

private func swap(_ first: URL, _ second: URL) throws {
    let result = first.path.withCString { firstPath in
        second.path.withCString { secondPath in renamex_np(firstPath, secondPath, UInt32(RENAME_SWAP)) }
    }
    guard result == 0 else { throw UpdateFailure.installation }
}

#if BACKTRACKING_UPDATER_TESTS
enum StartupUpdaterVerification {
    static func runTests() throws {
        precondition(UpdateVersion("0.1.5")! < UpdateVersion("0.1.10")!)
        precondition(UpdateVersion("01.1.5") == nil)
        precondition(UpdateVersion("0.1.5-beta") == nil)
        precondition(normalizedReleaseNotes(nil) == emptyReleaseNotesFallback)
        precondition(normalizedReleaseNotes("   \n ") == emptyReleaseNotesFallback)
        precondition(normalizedReleaseNotes(String(repeating: "a", count: 9_000)).count == maxReleaseNotesChars)

        let key = Curve25519.Signing.PrivateKey()
        let publicKey = hex(key.publicKey.rawRepresentation)
        let sample = UpdateManifest(
            version: "0.1.6", platform: UpdateManifest.platform,
            artifact: UpdateManifest.artifactName, size: 3, sha256: hex(Data(SHA256.hash(data: Data("abc".utf8))))
        )
        let manifest = try JSONEncoder().encode(sample)
        let signature = try key.signature(for: manifest)
        let verified = try UpdateManifest.verify(manifest, signature: signature, publicKey: publicKey)
        precondition(verified.sha256 == sample.sha256)
        expectFailure {
            _ = try UpdateManifest.verify(manifest + Data([10]), signature: signature, publicKey: publicKey)
        }
        expectFailure {
            _ = try UpdateManifest.verify(manifest, signature: signature, publicKey: nil)
        }

        try testWaitingUpdate(key: key)
        try testApplicationReplacement(key: key, succeeds: true)
        try testApplicationReplacement(key: key, succeeds: false)
        try testApplicationReplacement(key: key, succeeds: false, writable: false)
        print("macOS updater: signature, version, waiting update, native application replacement, rollback and read-only folder passed")
    }

    static func respondToChildInvocation() throws -> Bool {
        let args = CommandLine.arguments
        if args.contains(skipUpdateFlag) { return true }
        if args.count == 3, args[1] == updateRecoveryFlag {
            let dir = URL(fileURLWithPath: args[2], isDirectory: true)
            let recovered = dir.appendingPathComponent("recovered")
            // The test waits for this child before it removes its folder; should the folder be
            // gone anyway, the child ends with a status instead of a crash report.
            guard FileManager.default.fileExists(atPath: recovered.path) else { exit(3) }
            try? FileManager.default.removeItem(at: dir)
            return true
        }
        guard args.count == 3, args[1] == updateReceiptFlag else { return false }
        if Bundle.main.object(forInfoDictionaryKey: "FailTestLaunch") as? Bool == true { return true }
        let directory = URL(fileURLWithPath: args[2], isDirectory: true)
        let receipt = try UpdateTransaction.read(directory)
        guard Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String == receipt.nextVersion else {
            throw UpdateFailure.installation
        }
        try Data(receipt.nextVersion.utf8).write(
            to: directory.appendingPathComponent(UpdateTransaction.health), options: .atomic
        )
        Thread.sleep(forTimeInterval: 1)
        return true
    }

    private static func testWaitingUpdate(key: Curve25519.Signing.PrivateKey) throws {
        let fm = FileManager.default
        let directory = fm.temporaryDirectory.appendingPathComponent("BacktrackingUpdaterTest-\(UUID().uuidString)")
        try fm.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? fm.removeItem(at: directory) }
        let publicKey = hex(key.publicKey.rawRepresentation)
        let archive = directory.appendingPathComponent(UpdateManifest.artifactName)
        let package = Data("abc".utf8)
        try package.write(to: archive)
        let manifest = try JSONEncoder().encode(UpdateManifest(
            version: "0.1.6", platform: UpdateManifest.platform, artifact: UpdateManifest.artifactName,
            size: package.count, sha256: hex(Data(SHA256.hash(data: package)))
        ))
        try manifest.write(to: directory.appendingPathComponent(UpdateManifest.name))
        try key.signature(for: manifest).write(to: directory.appendingPathComponent(UpdateManifest.name + ".sig"))
        // A download that was cut short has no transaction yet.
        expectFailure { _ = try readWaitingUpdate(directory, publicKey: publicKey, installed: "0.1.5") }
        let transaction = UpdateTransaction(
            installedApp: directory, previousVersion: "0.1.5", nextVersion: "0.1.6", parentPID: 2, notes: "Test notes"
        )
        try JSONEncoder().encode(transaction).write(to: directory.appendingPathComponent(UpdateTransaction.name))
        let waiting = try readWaitingUpdate(directory, publicKey: publicKey, installed: "0.1.5")
        precondition(waiting.nextVersion == "0.1.6" && waiting.notes == "Test notes")
        expectFailure { _ = try readWaitingUpdate(directory, publicKey: publicKey, installed: "0.1.6") }
        let otherKey = hex(Curve25519.Signing.PrivateKey().publicKey.rawRepresentation)
        expectFailure { _ = try readWaitingUpdate(directory, publicKey: otherKey, installed: "0.1.5") }
        try Data("abd".utf8).write(to: archive)
        expectFailure { _ = try readWaitingUpdate(directory, publicKey: publicKey, installed: "0.1.5") }
    }

    private static func testApplicationReplacement(
        key: Curve25519.Signing.PrivateKey, succeeds: Bool, writable: Bool = true
    ) throws {
        let fm = FileManager.default
        let root = fm.temporaryDirectory.appendingPathComponent("BacktrackingUpdaterTest-\(UUID().uuidString)")
        try fm.createDirectory(at: root, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? fm.removeItem(at: root) }
        let folder = root.appendingPathComponent("Applications")
        let installed = folder.appendingPathComponent("Backtracking.app")
        let build = root.appendingPathComponent("build")
        let candidate = build.appendingPathComponent("Backtracking.app")
        let transactionDirectory = root.appendingPathComponent("transaction")
        try fm.createDirectory(at: transactionDirectory, withIntermediateDirectories: true)
        let publicKey = hex(key.publicKey.rawRepresentation)
        try makeTestBundle(installed, version: "0.1.5", publicKey: publicKey, failLaunch: false)
        try makeTestBundle(candidate, version: "0.1.6", publicKey: publicKey, failLaunch: !succeeds)

        let archive = transactionDirectory.appendingPathComponent(UpdateManifest.artifactName)
        try run("/usr/bin/ditto", ["-c", "-k", "--keepParent", candidate.path, archive.path])
        let file = try Data(contentsOf: archive)
        let manifest = UpdateManifest(
            version: "0.1.6", platform: UpdateManifest.platform, artifact: UpdateManifest.artifactName,
            size: file.count, sha256: hex(Data(SHA256.hash(data: file)))
        )
        let bytes = try JSONEncoder().encode(manifest)
        try bytes.write(to: transactionDirectory.appendingPathComponent(UpdateManifest.name))
        try key.signature(for: bytes).write(to: transactionDirectory.appendingPathComponent(UpdateManifest.name + ".sig"))
        let finishedParent = try launch(URL(fileURLWithPath: "/usr/bin/true"), [])
        finishedParent.waitUntilExit()
        let transaction = UpdateTransaction(
            installedApp: installed, previousVersion: "0.1.5", nextVersion: "0.1.6",
            parentPID: finishedParent.processIdentifier, notes: "Test notes"
        )
        try JSONEncoder().encode(transaction).write(to: transactionDirectory.appendingPathComponent(UpdateTransaction.name))
        if !writable { try fm.setAttributes([.posixPermissions: 0o500], ofItemAtPath: folder.path) }
        defer { try? fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: folder.path) }
        applyUpdate(at: transactionDirectory)
        // A failed update starts the original app with the recovery flag; that child reads the
        // transaction folder and then removes it. Wait for it before this test removes the root.
        if !succeeds {
            let deadline = Date().addingTimeInterval(15)
            while fm.fileExists(atPath: transactionDirectory.path), Date() < deadline {
                Thread.sleep(forTimeInterval: 0.05)
            }
            precondition(!fm.fileExists(atPath: transactionDirectory.path), "The recovery child did not finish")
        }
        let plist = installed.appendingPathComponent("Contents/Info.plist")
        let fields = try PropertyListSerialization.propertyList(from: Data(contentsOf: plist), format: nil) as? [String: Any]
        precondition(fields?["CFBundleShortVersionString"] as? String == (succeeds ? "0.1.6" : "0.1.5"))
    }

    private static func makeTestBundle(_ bundle: URL, version: String, publicKey: String, failLaunch: Bool) throws {
        let fm = FileManager.default
        let contents = bundle.appendingPathComponent("Contents")
        let binary = contents.appendingPathComponent("MacOS")
        try fm.createDirectory(at: binary, withIntermediateDirectories: true)
        try fm.copyItem(at: Bundle.main.executableURL!, to: binary.appendingPathComponent("Backtracking"))
        let fields: [String: Any] = [
            "CFBundleExecutable": "Backtracking", "CFBundleIdentifier": updateBundleID,
            "CFBundlePackageType": "APPL", "CFBundleShortVersionString": version,
            "BacktrackingUpdatePublicKey": publicKey, "FailTestLaunch": failLaunch,
        ]
        try PropertyListSerialization.data(fromPropertyList: fields, format: .xml, options: 0)
            .write(to: contents.appendingPathComponent("Info.plist"))
        try run("/usr/bin/codesign", ["--force", "--sign", "-", bundle.path])
    }

    private static func hex(_ bytes: Data) -> String {
        bytes.map { String(format: "%02x", $0) }.joined()
    }

    private static func expectFailure(_ check: () throws -> Void) {
        do {
            try check()
            preconditionFailure("Expected update verification to fail")
        } catch {}
    }
}
#endif
