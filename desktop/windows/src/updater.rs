mod dialog;
mod http;
mod install;

use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use backtracking_ui::text::{tr, tr_with};
use backtracking_ui::{options_choice, options_named};
use ed25519_dalek::VerifyingKey;
use eframe::egui;
use semver::Version;

use crate::messages::failed;
use crate::update_protocol::{
    ARTIFACT, Answer, MANIFEST, MAX_MANIFEST, Manifest, Mode, Policy, Release, SIGNATURE,
    hex_array, stable_version,
};

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const POLICY: &str = "policy.json";
const RELEASES: &str = "https://github.com/kekekewww/Backtracking/releases";
const CHECK_TIMEOUT: Duration = Duration::from_secs(12);
/// Recording goes on meanwhile, so a slow connection gets the time it needs.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// Windows can start Backtracking before the network is up.
const CHECK_AGAIN: Duration = Duration::from_secs(30);
const MAX_NOTES: usize = 8_000;

struct Available {
    version: Version,
    notes: String,
    manifest: Vec<u8>,
    signature: Vec<u8>,
    verified: Manifest,
}

/// What the latest GitHub Release means for this copy.
enum Found {
    Nothing,
    /// Newer, but without the signed files this app needs to install it by itself.
    ByHand(Version),
    Signed(Available),
}

struct Download {
    update: Available,
    bytes: Vec<u8>,
}

fn key() -> Option<VerifyingKey> {
    if !cfg!(target_arch = "x86_64") {
        return None;
    }
    let key = VerifyingKey::from_bytes(&hex_array::<32>(option_env!(
        "BACKTRACKING_UPDATE_PUBLIC_KEY"
    )?)?)
    .ok()?;
    (!key.is_weak()).then_some(key)
}

fn get_asset(
    version: &Version,
    name: &str,
    limit: usize,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let path = format!("/kekekewww/Backtracking/releases/download/v{version}/{name}");
    http::get("github.com", &path, limit, deadline)
}

fn check() -> Result<Found, String> {
    let key = key().ok_or_else(|| tr("This build does not have a trusted update signing key."))?;
    let deadline = Instant::now() + CHECK_TIMEOUT;
    let bytes = http::get(
        "api.github.com",
        "/repos/kekekewww/Backtracking/releases/latest",
        256 * 1024,
        deadline,
    )?;
    let release: Release = serde_json::from_slice(&bytes)
        .map_err(failed("Could not read the GitHub Release"))?;
    let current =
        stable_version(CURRENT).ok_or_else(|| tr("The installed Backtracking version is invalid."))?;
    let Some(version) = release.update_version(&current) else {
        return Ok(Found::Nothing);
    };
    if !release.has_update_assets() {
        return Ok(Found::ByHand(version));
    }
    let manifest = get_asset(&version, MANIFEST, MAX_MANIFEST, deadline)?;
    let signature = get_asset(&version, SIGNATURE, 64, deadline)?;
    let verified = Manifest::verify(&key, &manifest, &signature, &version)?;
    let notes = release
        .body
        .filter(|body| !body.trim().is_empty())
        .map(|body| body.chars().take(MAX_NOTES).collect())
        .unwrap_or_else(|| tr("This release has no notes.").into());
    Ok(Found::Signed(Available {
        version,
        notes,
        manifest,
        signature,
        verified,
    }))
}

fn download(update: Available) -> Result<Download, String> {
    let bytes = get_asset(
        &update.version,
        ARTIFACT,
        update.verified.size,
        Instant::now() + DOWNLOAD_TIMEOUT,
    )?;
    update.verified.verify_artifact(&bytes)?;
    Ok(Download { update, bytes })
}

fn timed<T: Send + 'static>(
    limit: Duration,
    operation: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (send, receive) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("update-request".into())
        .spawn(move || {
            let _ = send.send(operation());
        })
        .map_err(|error| error.to_string())?;
    receive
        .recv_timeout(limit)
        .map_err(|_| tr("The update request timed out."))?
}

pub(crate) fn run_helper() -> Result<bool, String> {
    install::helper_entry()
}

pub(crate) fn other_launch_during_update() -> bool {
    install::other_launch_during_update()
}

/// Starts installing the update that an earlier run downloaded, without asking the network for
/// anything. True means that this copy should quit now, and the new version opens in its place.
pub(crate) fn install_waiting() -> bool {
    if key().is_none() || install::suppress_check() {
        return false;
    }
    let Some(waiting) = install::take_waiting() else {
        return false;
    };
    if policy().mode != Mode::Automatic {
        return false;
    }
    match install::schedule(waiting) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("Backtracking update not installed: {error}");
            false
        }
    }
}

pub(crate) fn app_ready() {
    install::app_ready();
}

fn policy() -> Policy {
    install::state(POLICY).unwrap_or_default()
}

/// What the worker of `UpdateOptions` tells the window. The last three end the work.
enum Work {
    /// What goes on, for the Updates page.
    Progress(String),
    /// The same, for the main window's status line as well.
    Say(String),
    /// The user's answer changed how updates are handled.
    Policy(Policy),
    Checked(Result<Found, String>),
    Finished(String),
    /// The helper waits for Backtracking to close.
    Installing,
}

/// What a look for updates at the start needs from outside: the network, the user and the disk.
trait Outside {
    fn policy(&self) -> Policy;
    fn save(&self, policy: &Policy) -> Result<(), String>;
    fn check(&self) -> Result<Found, String>;
    fn wait_for_network(&self);
    fn ask(&self, update: &Available) -> Answer;
    fn download(&self, update: Available) -> Result<Download, String>;
    /// Leaves the update for the next start.
    fn keep(&self, download: &Download) -> Result<(), String>;
    fn install(&self, download: Download) -> Result<(), String>;
    fn say_failure(&self, error: &str);
}

struct Real;

impl Outside for Real {
    fn policy(&self) -> Policy {
        policy()
    }

    fn save(&self, policy: &Policy) -> Result<(), String> {
        install::save_state(POLICY, policy)
    }

    fn check(&self) -> Result<Found, String> {
        timed(CHECK_TIMEOUT, check)
    }

    fn wait_for_network(&self) {
        thread::sleep(CHECK_AGAIN);
    }

    fn ask(&self, update: &Available) -> Answer {
        dialog::ask(update)
    }

    fn download(&self, update: Available) -> Result<Download, String> {
        // Only the download has a time limit: a late reply cannot start an installation.
        timed(DOWNLOAD_TIMEOUT, move || download(update))
    }

    fn keep(&self, download: &Download) -> Result<(), String> {
        install::keep(download)
    }

    fn install(&self, download: Download) -> Result<(), String> {
        install::schedule(download)
    }

    fn say_failure(&self, error: &str) {
        dialog::recovered(error);
    }
}

/// A release that a test copy makes up: it never looks for real ones. The dialogs, the messages
/// and the kept answer are the real ones, while nothing is downloaded or installed.
struct MadeUp(Version);

impl Outside for MadeUp {
    fn policy(&self) -> Policy {
        policy()
    }

    fn save(&self, policy: &Policy) -> Result<(), String> {
        install::save_state(POLICY, policy)
    }

    fn check(&self) -> Result<Found, String> {
        Ok(Found::Signed(Available {
            version: self.0.clone(),
            notes: "Made up by a test copy.\n\n- One change\n- Another change".into(),
            manifest: Vec::new(),
            signature: Vec::new(),
            verified: Manifest::default(),
        }))
    }

    fn wait_for_network(&self) {}

    fn ask(&self, update: &Available) -> Answer {
        dialog::ask(update)
    }

    fn download(&self, update: Available) -> Result<Download, String> {
        thread::sleep(Duration::from_secs(1));
        Ok(Download {
            update,
            bytes: Vec::new(),
        })
    }

    fn keep(&self, _: &Download) -> Result<(), String> {
        Ok(())
    }

    fn install(&self, _: Download) -> Result<(), String> {
        Err("A test copy is not updated.".into())
    }

    fn say_failure(&self, error: &str) {
        dialog::recovered(error);
    }
}

/// Looks for an update while Backtracking records, and does with it what the update mode says.
fn look_at_start(outside: &impl Outside, send: impl Fn(Work)) {
    let found = outside.check().or_else(|error| {
        send(Work::Progress(error));
        outside.wait_for_network();
        outside.check()
    });
    let mut policy = outside.policy();
    let update = match found {
        Ok(Found::Signed(update)) if !policy.passes_over(&update.version) => update,
        // The Updates page still offers a version that was put off.
        found => return send(Work::Checked(found)),
    };
    let downloading = tr("Downloading and verifying the update…");
    if policy.mode == Mode::Automatic {
        // Recording goes on, and a restart would clear what it holds.
        send(Work::Progress(downloading.into()));
        let kept = tr_with(
            "Backtracking v{version} is downloaded. It is installed the next time Backtracking starts.",
            &[("version", &update.version)],
        );
        let result = outside
            .download(update)
            .and_then(|download| outside.keep(&download));
        return send(Work::Finished(result.map_or_else(|error| error, |()| kept)));
    }

    send(Work::Progress(tr("A signed update is available.").into()));
    let answer = outside.ask(&update);
    // The user can have chosen another mode in Options while the question was open.
    policy = outside.policy();
    let before = policy.clone();
    policy.answered(answer, &update.version);
    if policy != before {
        if let Err(error) = outside.save(&policy) {
            outside.say_failure(&format!(
                "{}\n\n{error}",
                tr("Could not save the update preference.")
            ));
            return send(Work::Checked(Ok(Found::Signed(update))));
        }
        send(Work::Policy(policy));
    }
    if !answer.install {
        return send(Work::Checked(Ok(Found::Signed(update))));
    }
    send(Work::Say(tr_with(
        "Downloading Backtracking v{version}. It restarts when the update is ready.",
        &[("version", &update.version)],
    )));
    let result = outside
        .download(update)
        .and_then(|download| outside.install(download));
    match result {
        Ok(()) => send(Work::Installing),
        Err(error) => {
            send(Work::Say(tr("The update was not completed").into()));
            outside.say_failure(&error);
            send(Work::Finished(error));
        }
    }
}

/// What the update work asks of the window.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum UpdateStep {
    Nothing,
    /// Words for the status line.
    Say(String),
    /// Close through the normal way out, so that the helper can install the update.
    Quit,
}

pub(crate) struct UpdateOptions {
    policy: Policy,
    last_update: Option<install::LastUpdate>,
    available: Option<Available>,
    work: Option<Receiver<Work>>,
    confirm: bool,
    message: String,
}

impl Default for UpdateOptions {
    fn default() -> Self {
        Self {
            policy: policy(),
            last_update: install::last_update(),
            available: None,
            work: None,
            confirm: false,
            message: String::new(),
        }
    }
}

impl UpdateOptions {
    /// Takes in what the worker did since the last call.
    pub(crate) fn poll(&mut self) -> UpdateStep {
        let mut step = UpdateStep::Nothing;
        while let Some(work) = self.work.as_ref() {
            match work.try_recv() {
                Ok(Work::Progress(text)) => self.message = text,
                Ok(Work::Say(text)) => {
                    self.message.clone_from(&text);
                    step = UpdateStep::Say(text);
                }
                Ok(Work::Policy(policy)) => self.policy = policy,
                Ok(Work::Checked(found)) => {
                    self.work = None;
                    self.show_found(found);
                }
                Ok(Work::Finished(message)) => {
                    self.work = None;
                    self.message = message;
                }
                Ok(Work::Installing) => {
                    self.work = None;
                    return UpdateStep::Quit;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.work = None;
                    self.message = tr("The update did not finish.").into();
                }
            }
        }
        step
    }

    fn show_found(&mut self, found: Result<Found, String>) {
        self.confirm = false;
        self.available = None;
        self.message = match found {
            Ok(Found::Signed(update)) => {
                self.available = Some(update);
                tr("A signed update is available.").into()
            }
            Ok(Found::ByHand(version)) => tr_with(
                "Backtracking v{version} is available. Download it from GitHub \
                 Releases and install it over this version.",
                &[("version", &version)],
            ),
            Ok(Found::Nothing) => tr("There is no newer stable update.").into(),
            Err(error) => error,
        };
    }

    /// Looks for an update once the window is open and records.
    pub(crate) fn look_at_start(&mut self, ctx: &egui::Context) {
        if key().is_none() || install::suppress_check() {
            return;
        }
        install::clean_old_transactions();
        if self.policy.mode != Mode::Manual {
            self.start_work(ctx, tr("Checking GitHub Releases…"), |send| {
                look_at_start(&Real, send);
            });
        }
    }

    /// Goes through the same steps with a made-up release. Only for a test copy.
    pub(crate) fn try_out(&mut self, ctx: &egui::Context, version: Version) {
        self.start_work(ctx, tr("Checking GitHub Releases…"), move |send| {
            look_at_start(&MadeUp(version), send);
        });
    }

    fn start_work(
        &mut self,
        ctx: &egui::Context,
        label: &'static str,
        operation: impl FnOnce(&dyn Fn(Work)) + Send + 'static,
    ) {
        let (send, receive): (Sender<Work>, _) = mpsc::channel();
        let ctx = ctx.clone();
        match thread::Builder::new()
            .name("update-options".into())
            .spawn(move || {
                operation(&|work| {
                    let _ = send.send(work);
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                });
            }) {
            Ok(_) => {
                self.work = Some(receive);
                self.message = label.into();
            }
            Err(error) => {
                self.message = tr_with("Could not start the update: {error}", &[("error", &error)]);
            }
        }
    }

    /// What the page says of the last thing it was asked.
    pub(crate) fn notice(&self) -> Option<String> {
        (!self.message.is_empty()).then(|| self.message.clone())
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui) {
        ui.label(tr_with(
            "Installed version: v{version}",
            &[("version", &CURRENT)],
        ));
        if key().is_none() {
            ui.label(tr("Automatic updates are unavailable for this build. Install a signed release to enable them."));
            ui.hyperlink_to(tr("Open GitHub Releases"), RELEASES);
            return;
        }

        let mut mode = self.policy.mode;
        // The page has no name beside the list.
        options_named(ui, tr("How to update"), |ui| {
            let modes = [
                (Mode::Ask, tr("Ask before installing")),
                (Mode::Automatic, tr("Automatically update at startup")),
                (Mode::Manual, tr("Check manually")),
            ];
            options_choice(
                ui,
                "startup-update-mode",
                &mut mode,
                modes.map(|(mode, label)| (mode, label.to_owned())),
            );
        });
        if mode != self.policy.mode {
            let policy = Policy::new(mode);
            match install::save_state(POLICY, &policy) {
                Ok(()) => self.policy = policy,
                Err(error) => {
                    self.message =
                        tr_with("Could not save settings: {error}", &[("error", &error)]);
                }
            }
        }

        if ui
            .add_enabled(
                self.work.is_none(),
                egui::Button::new(tr("Check for updates")),
            )
            .clicked()
        {
            self.start_work(ui.ctx(), tr("Checking GitHub Releases…"), |send| {
                send(Work::Checked(timed(CHECK_TIMEOUT, check)));
            });
        }

        let mut start = false;
        if let Some(update) = &self.available {
            ui.label(tr_with(
                "Available version: v{version}",
                &[("version", &update.version)],
            ));
            egui::CollapsingHeader::new(tr("Release notes"))
                .default_open(true)
                .show(ui, |ui| {
                    ui.label(&update.notes);
                });
            if self.confirm {
                ui.label(tr(
                    "Backtracking will restart and begin a new capture history.",
                ));
                ui.horizontal(|ui| {
                    start = ui
                        .add_enabled(
                            self.work.is_none(),
                            egui::Button::new(tr("Install and restart")),
                        )
                        .clicked();
                    if ui.button(tr("Cancel")).clicked() {
                        self.confirm = false;
                    }
                });
            } else if ui
                .add_enabled(self.work.is_none(), egui::Button::new(tr("Update now…")))
                .clicked()
            {
                self.confirm = true;
            }
        }
        if start && let Some(update) = self.available.take() {
            self.confirm = false;
            self.start_work(
                ui.ctx(),
                tr("Downloading and verifying the update…"),
                move |send| {
                    let result = timed(DOWNLOAD_TIMEOUT, move || download(update))
                        .and_then(install::schedule);
                    send(result.map_or_else(Work::Finished, |()| Work::Installing));
                },
            );
        }
        if !self.message.is_empty() {
            ui.label(&self.message);
        }
        if let Some(last) = &self.last_update {
            let title = tr_with("Last update: v{version}", &[("version", &last.version)]);
            egui::CollapsingHeader::new(title)
                .id_salt("last-update")
                .show(ui, |ui| ui.label(&last.notes));
        }
        ui.hyperlink_to(tr("Open GitHub Releases"), RELEASES);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    fn options(work: impl IntoIterator<Item = Work>) -> UpdateOptions {
        let (send, receive) = mpsc::channel();
        for work in work {
            send.send(work).unwrap();
        }
        UpdateOptions {
            policy: Policy::default(),
            last_update: None,
            available: None,
            work: Some(receive),
            confirm: true,
            message: "Checking GitHub Releases…".into(),
        }
    }

    fn checked(found: Result<Found, String>) -> UpdateOptions {
        let mut options = options([Work::Checked(found)]);
        assert_eq!(options.poll(), UpdateStep::Nothing);
        assert!(options.work.is_none());
        options
    }

    fn update(version: &Version) -> Available {
        Available {
            version: version.clone(),
            notes: "What is new".into(),
            manifest: Vec::new(),
            signature: Vec::new(),
            verified: Manifest::default(),
        }
    }

    /// A start with this policy, answer and network, which keeps a log of what it did.
    struct Start {
        policy: RefCell<Policy>,
        answer: Answer,
        checks: RefCell<Vec<Result<Found, String>>>,
        download: Result<(), String>,
        log: RefCell<Vec<&'static str>>,
    }

    impl Outside for Start {
        fn policy(&self) -> Policy {
            self.policy.borrow().clone()
        }

        fn save(&self, policy: &Policy) -> Result<(), String> {
            self.log.borrow_mut().push("save");
            *self.policy.borrow_mut() = policy.clone();
            Ok(())
        }

        fn check(&self) -> Result<Found, String> {
            self.log.borrow_mut().push("check");
            self.checks.borrow_mut().remove(0)
        }

        fn wait_for_network(&self) {
            self.log.borrow_mut().push("wait");
        }

        fn ask(&self, _: &Available) -> Answer {
            self.log.borrow_mut().push("ask");
            self.answer
        }

        fn download(&self, update: Available) -> Result<Download, String> {
            self.log.borrow_mut().push("download");
            self.download.clone().map(|()| Download {
                update,
                bytes: Vec::new(),
            })
        }

        fn keep(&self, _: &Download) -> Result<(), String> {
            self.log.borrow_mut().push("keep");
            Ok(())
        }

        fn install(&self, _: Download) -> Result<(), String> {
            self.log.borrow_mut().push("install");
            Ok(())
        }

        fn say_failure(&self, _: &str) {
            self.log.borrow_mut().push("failed");
        }
    }

    const ONCE: Answer = Answer {
        install: true,
        mode: None,
    };
    const LATER: Answer = Answer {
        install: false,
        mode: None,
    };
    const ALWAYS: Answer = Answer {
        install: true,
        mode: Some(Mode::Automatic),
    };

    fn start(policy: Policy, answer: Answer) -> Start {
        Start {
            policy: RefCell::new(policy),
            answer,
            checks: RefCell::new(vec![Ok(Found::Signed(update(&Version::new(9, 1, 0))))]),
            download: Ok(()),
            log: RefCell::default(),
        }
    }

    /// Runs it to the end and gives what it did, the last step for the window and the page.
    fn run(start: &Start) -> (Vec<&'static str>, UpdateStep, UpdateOptions) {
        let work = RefCell::new(Vec::new());
        look_at_start(start, |step| work.borrow_mut().push(step));
        let mut options = options(work.into_inner());
        let step = options.poll();
        assert!(options.work.is_none(), "the work ends");
        (start.log.take(), step, options)
    }

    #[test]
    fn automatic_updates_wait_for_the_next_start_so_recording_goes_on() {
        let start = start(Policy::new(Mode::Automatic), ONCE);
        let (did, step, options) = run(&start);
        assert_eq!(did, ["check", "download", "keep"]);
        assert_eq!(step, UpdateStep::Nothing);
        assert_eq!(
            options.message,
            "Backtracking v9.1.0 is downloaded. It is installed the next time Backtracking starts."
        );
    }

    #[test]
    fn an_update_accepted_once_is_installed_and_the_next_one_asks_again() {
        let start = start(Policy::default(), ONCE);
        let (did, step, _) = run(&start);
        assert_eq!(did, ["check", "ask", "download", "install"]);
        assert_eq!(step, UpdateStep::Quit);
        assert_eq!(start.policy.take(), Policy::default());
    }

    #[test]
    fn turning_on_automatic_updates_reaches_the_updates_page() {
        let start = start(Policy::default(), ALWAYS);
        let (did, step, options) = run(&start);
        assert_eq!(did, ["check", "ask", "save", "download", "install"]);
        assert_eq!(step, UpdateStep::Quit);
        assert_eq!(options.policy, Policy::new(Mode::Automatic));
    }

    #[test]
    fn a_version_that_was_put_off_or_failed_is_offered_only_on_the_updates_page() {
        let later = start(Policy::default(), LATER);
        let (did, step, options) = run(&later);
        assert_eq!(did, ["check", "ask", "save"]);
        assert_eq!(step, UpdateStep::Nothing);
        assert!(options.available.is_some());

        let failed = Policy {
            failed: Some("9.1.0".into()),
            ..Policy::new(Mode::Automatic)
        };
        for policy in [later.policy.take(), failed] {
            let (did, _, options) = run(&start(policy, ONCE));
            assert_eq!(did, ["check"]);
            assert!(options.available.is_some());
        }
    }

    #[test]
    fn a_failed_download_after_a_yes_is_told_and_the_app_goes_on() {
        let start = Start {
            download: Err("Offline.".into()),
            ..start(Policy::default(), ONCE)
        };
        let (did, step, options) = run(&start);
        assert_eq!(did, ["check", "ask", "download", "failed"]);
        assert_eq!(step, UpdateStep::Say("The update was not completed".into()));
        assert_eq!(options.message, "Offline.");
    }

    #[test]
    fn a_start_before_the_network_is_up_looks_once_more() {
        let start = start(Policy::new(Mode::Automatic), ONCE);
        start.checks.borrow_mut().insert(0, Err("Offline.".into()));
        assert_eq!(
            run(&start).0,
            ["check", "wait", "check", "download", "keep"]
        );

        start
            .checks
            .replace(vec![Err("Offline.".into()), Err("Still offline.".into())]);
        let (did, _, options) = run(&start);
        assert_eq!(did, ["check", "wait", "check"]);
        assert_eq!(options.message, "Still offline.");
    }

    /// A release without the signed files is still news: the user has to fetch it.
    #[test]
    fn a_newer_release_without_an_update_package_points_to_the_download() {
        let options = checked(Ok(Found::ByHand(Version::new(9, 1, 0))));
        assert!(options.available.is_none());
        assert!(!options.confirm);
        assert!(options.message.contains("v9.1.0 is available"));
        assert!(options.message.contains("GitHub Releases"));

        let options = checked(Ok(Found::Nothing));
        assert_eq!(options.message, "There is no newer stable update.");
        let options = checked(Err("Offline.".into()));
        assert_eq!(options.message, "Offline.");
    }
}
