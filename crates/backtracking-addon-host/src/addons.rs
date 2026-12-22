//! Runs the installed add-ons in the background: their processes, their connections and what
//! the windows show of them.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use backtracking_addon::host::Host;
use backtracking_addon::manifest::Manifest;
use backtracking_addon::package::PackageInfo;
use backtracking_addon::protocol::{
    Action, Appearance, ChannelPosition, ControlCommand, ControlError, ControlReply, ControlResult,
    HostMessage, MessageLevel, Setting, Source, TransportCommand,
};
use backtracking_addon::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod bridge;
mod control;
mod files;
mod log;
mod packages;
mod preferences;
mod process;
mod rules;
mod startup;
#[cfg(test)]
mod testing;
mod worker;

pub use packages::is_package;
use worker::{Command, Worker};

/// How long an add-on may take to end after it was asked to.
pub(crate) const QUIT_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the app waits for that and for work on packages when it ends.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_POSITION_BYTES: usize = 1024 * 1024;

pub type AddonReply<T> = mpsc::Receiver<Result<T>>;
type Reply<T> = mpsc::Sender<Result<T>>;
pub type ChangeCallback = Arc<dyn Fn() + Send + Sync>;

/// A package the user can look at before installing it. Only the same bytes can be installed
/// with its `identity`.
#[derive(Debug, Serialize, Deserialize)]
pub struct InspectedPackage {
    pub info: PackageInfo,
    pub identity: [u8; 32],
    /// What it does to an add-on that is installed, as far as the two versions tell.
    #[serde(default)]
    pub change: Option<VersionChange>,
}

/// The version of a package beside the one that is installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionChange {
    Newer,
    Same,
    Older,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AddonState {
    Stopped,
    Starting,
    Running,
    Stopping,
    NotResponding,
    Failed(Error),
    BrokenPackage(Error),
}

/// What an add-on says about its work, in its own words.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AddonNotice {
    pub level: MessageLevel,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AddonSetting {
    pub declaration: Setting,
    pub value: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AddonInfo {
    pub id: String,
    pub manifest: Option<Manifest>,
    pub enabled: bool,
    pub state: AddonState,
    pub pid: Option<u32>,
    pub message: Option<AddonNotice>,
    pub sources: Vec<Source>,
    pub settings: Vec<AddonSetting>,
    pub actions: Vec<Action>,
    /// The user lets this add-on control Backtracking (capability `control`). Saved per id.
    #[serde(default)]
    pub control_allowed: bool,
    /// The add-on asked to control Backtracking while that was off, since it last started.
    #[serde(default)]
    pub control_asked: bool,
    /// The file with what it printed, once there is something to read: it has printed, or a run
    /// went wrong, since the app started.
    #[serde(default)]
    pub log: Option<String>,
}

/// One control request an add-on sent, for the main window to carry out.
#[derive(Clone, Debug, Serialize)]
pub struct ControlCall {
    pub addon_id: String,
    pub addon_name: String,
    /// Which run of the add-on asked; a reply to an earlier run is dropped.
    pub run: u64,
    /// The host's own number for the request. The add-on may use its id again.
    pub request_id: String,
    pub command: ControlCommand,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AddonSnapshot {
    pub revision: u64,
    pub addons: Vec<AddonInfo>,
    /// A problem that is not about one add-on, such as preferences that cannot be read.
    pub error: Option<Error>,
}

impl AddonSnapshot {
    pub fn addon(&self, id: &str) -> Option<&AddonInfo> {
        self.addons.iter().find(|addon| addon.id == id)
    }

    pub fn source(&self, addon_id: &str, source_id: &str) -> Option<&Source> {
        let addon = self.addon(addon_id)?;
        (addon.state == AddonState::Running)
            .then(|| addon.sources.iter().find(|source| source.id == source_id))
            .flatten()
    }
}

/// One accepted full state, stamped on the Sender clock. Readers have separate cursors.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AddonPositions {
    pub sequence: u64,
    pub addon_id: String,
    pub source_id: String,
    pub time: u64,
    pub channels: Vec<ChannelPosition>,
}

impl AddonPositions {
    fn memory_bytes(&self) -> usize {
        size_of::<Self>()
            + self.addon_id.capacity()
            + self.source_id.capacity()
            + self.channels.capacity() * size_of::<ChannelPosition>()
            + size_of::<Arc<Self>>()
            + 2 * size_of::<usize>()
    }
}

#[derive(Default)]
struct PositionJournal {
    sequence: u64,
    bytes: usize,
    messages: VecDeque<Arc<AddonPositions>>,
}

impl PositionJournal {
    fn push(&mut self, mut message: AddonPositions) {
        self.sequence = self.sequence.saturating_add(1);
        message.sequence = self.sequence;
        self.bytes += message.memory_bytes();
        self.messages.push_back(Arc::new(message));
        while self.bytes > MAX_POSITION_BYTES {
            let Some(oldest) = self.messages.pop_front() else {
                break;
            };
            self.bytes -= oldest.memory_bytes();
        }
    }

    fn since(&self, cursor: &mut u64) -> Vec<Arc<AddonPositions>> {
        if *cursor > self.sequence {
            *cursor = 0;
        }
        let result = self
            .messages
            .iter()
            .filter(|message| message.sequence > *cursor)
            .cloned()
            .collect();
        *cursor = self.sequence;
        result
    }
}

/// The current appearance offers, keyed by add-on id.
pub type AddonAppearances = BTreeMap<String, Appearance>;

#[derive(Default)]
struct Published {
    snapshot: Arc<AddonSnapshot>,
    appearances: Arc<AddonAppearances>,
}

#[derive(Default)]
struct Shared {
    published: Mutex<Published>,
    callbacks: Mutex<Vec<ChangeCallback>>,
    appearance_callbacks: Mutex<Vec<ChangeCallback>>,
    positions: Mutex<PositionJournal>,
    /// Control requests accepted and not yet taken by the main window.
    control_calls: Mutex<VecDeque<ControlCall>>,
    control_callbacks: Mutex<Vec<ChangeCallback>>,
}

/// A callback that panicked leaves nothing half done in what these locks protect.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    /// Forgets the requests of one add-on that wait for the main window, or only `request`.
    fn discard_control(&self, id: &str, request: Option<&str>) {
        lock(&self.control_calls).retain(|call| {
            call.addon_id != id || request.is_some_and(|request| request != call.request_id)
        });
    }

    fn publish<'a>(
        &self,
        addons: Vec<AddonInfo>,
        error: Option<&Error>,
        appearances: impl Iterator<Item = (&'a String, &'a Appearance)> + Clone,
    ) {
        let mut current = lock(&self.published);
        let addons_changed =
            current.snapshot.addons != addons || current.snapshot.error.as_ref() != error;
        let mut previous = current.appearances.iter();
        let appearances_changed = !appearances.clone().all(|(id, look)| {
            previous
                .next()
                .is_some_and(|(old_id, old_look)| id == old_id && look == old_look)
        }) || previous.next().is_some();
        if addons_changed {
            current.snapshot = Arc::new(AddonSnapshot {
                revision: current.snapshot.revision.wrapping_add(1),
                addons,
                error: error.cloned(),
            });
        }
        if appearances_changed {
            current.appearances = Arc::new(
                appearances
                    .map(|(id, look)| (id.clone(), look.clone()))
                    .collect(),
            );
        }
        drop(current);

        if addons_changed {
            notify(&self.callbacks);
        }
        if appearances_changed {
            notify(&self.appearance_callbacks);
        }
    }
}

fn notify(callbacks: &Mutex<Vec<ChangeCallback>>) {
    let callbacks = lock(callbacks).clone();
    for callback in callbacks {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback()));
    }
}

/// A handle may be retained by capture and export workers after a UI window closes.
#[derive(Clone)]
pub struct AddonHandle {
    commands: mpsc::Sender<Command>,
    shared: Arc<Shared>,
}

impl AddonHandle {
    /// The snapshot and the appearance offers of one moment. The lock only protects them in
    /// memory, never I/O.
    pub fn published(&self) -> (Arc<AddonSnapshot>, Arc<AddonAppearances>) {
        let published = lock(&self.shared.published);
        (published.snapshot.clone(), published.appearances.clone())
    }

    /// For workers and tests.
    pub fn snapshot(&self) -> Arc<AddonSnapshot> {
        self.published().0
    }

    /// Use on the UI thread; keep the previous snapshot when publication is in progress.
    pub fn try_snapshot(&self) -> Option<Arc<AddonSnapshot>> {
        let published = self.shared.published.try_lock().ok()?;
        Some(published.snapshot.clone())
    }

    /// Read current appearance offers without waiting for publication. On `None`,
    /// keep the previous snapshot. Its Arc is reused while the offers are unchanged.
    pub fn try_appearances(&self) -> Option<Arc<AddonAppearances>> {
        let published = self.shared.published.try_lock().ok()?;
        Some(published.appearances.clone())
    }

    /// Read accepted positions without consuming another lane or window's updates.
    /// A reader which falls behind the bounded journal resumes at its oldest state.
    pub fn positions_since(&self, cursor: &mut u64) -> Vec<Arc<AddonPositions>> {
        lock(&self.shared.positions).since(cursor)
    }

    /// Subscribe capture wakes and UI repaints. Callbacks must return promptly.
    pub fn subscribe(&self, callback: ChangeCallback) {
        lock(&self.shared.callbacks).push(callback);
    }

    /// Subscribe UI repaints to appearance changes. Callbacks must return promptly.
    pub fn subscribe_appearances(&self, callback: ChangeCallback) {
        lock(&self.shared.appearance_callbacks).push(callback);
    }

    /// Subscribe a repaint of the main window to new control requests.
    pub fn subscribe_control(&self, callback: ChangeCallback) {
        lock(&self.shared.control_callbacks).push(callback);
    }

    /// Take the control requests waiting to be carried out, oldest first. Answer each one
    /// with [`AddonHandle::control_reply`]. Empty in a secondary capture window.
    pub fn take_control_calls(&self) -> Vec<ControlCall> {
        lock(&self.shared.control_calls).drain(..).collect()
    }

    /// Answer a control request. A reply after the request timed out is dropped.
    pub fn control_reply(
        &self,
        call: &ControlCall,
        outcome: std::result::Result<ControlResult, ControlError>,
    ) {
        let _ = self.answer_control(&call.addon_id, call.run, &call.request_id, outcome);
    }

    /// [`AddonHandle::control_reply`] for a caller that kept only these parts of the call.
    pub fn answer_control(
        &self,
        addon_id: &str,
        run: u64,
        request_id: &str,
        outcome: std::result::Result<ControlResult, ControlError>,
    ) -> Result<()> {
        let reply = match outcome {
            Ok(result) => ControlReply::success(request_id, &result),
            Err(error) => ControlReply::failure(Some(request_id.into()), error),
        };
        self.commands
            .send(Command::ControlReply {
                addon_id: addon_id.into(),
                run,
                reply,
            })
            .map_err(|_| stopped())
    }

    /// The user has chosen another language, which the add-ons can write in as well. The first
    /// window of the app tells it.
    pub fn set_language(&self, language: &str) {
        let _ = self.commands.send(Command::Language(language.into()));
    }

    /// Switch "Let this add-on control Backtracking" for one add-on, and save it.
    pub fn set_control_allowed(&self, id: &str, allowed: bool) -> AddonReply<()> {
        self.request(|reply| Command::ControlAllowed(id.into(), allowed, reply))
    }

    pub fn inspect(&self, path: PathBuf) -> AddonReply<InspectedPackage> {
        self.request(|reply| Command::Inspect(path, reply))
    }

    pub fn install(&self, path: PathBuf, identity: [u8; 32]) -> AddonReply<PackageInfo> {
        self.request(|reply| Command::Install(path, identity, reply))
    }

    pub fn remove(&self, id: &str, delete_data: bool) -> AddonReply<()> {
        self.request(|reply| Command::Remove(id.into(), delete_data, reply))
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> AddonReply<()> {
        self.request(|reply| Command::Enabled(id.into(), enabled, reply))
    }

    /// Start now, without changing the saved enabled preference.
    pub fn start(&self, id: &str) -> AddonReply<()> {
        self.request(|reply| Command::Start(id.into(), reply))
    }

    /// Stop now, without changing the saved enabled preference.
    pub fn stop(&self, id: &str) -> AddonReply<()> {
        self.request(|reply| Command::Stop(id.into(), reply))
    }

    pub fn set_setting(&self, id: &str, key: &str, value: Value) -> AddonReply<()> {
        self.send(
            id,
            HostMessage::SetSetting {
                key: key.into(),
                value,
            },
        )
    }

    pub fn run_action(&self, id: &str, action: &str) -> AddonReply<()> {
        self.send(id, HostMessage::RunAction { id: action.into() })
    }

    pub fn open_file(&self, id: &str, path: PathBuf) -> AddonReply<()> {
        match path.to_str() {
            Some(path) => self.send(id, HostMessage::OpenFile { path: path.into() }),
            None => refused(not_unicode()),
        }
    }

    pub fn select_format(&self, id: &str, source: &str, format: &str) -> AddonReply<()> {
        self.send(
            id,
            HostMessage::SelectFormat {
                source: source.into(),
                format: format.into(),
            },
        )
    }

    pub fn transport(
        &self,
        id: &str,
        source: &str,
        command: TransportCommand,
        position: Option<f64>,
    ) -> AddonReply<()> {
        self.send(
            id,
            HostMessage::Transport {
                source: source.into(),
                command,
                position,
            },
        )
    }

    pub fn clip_exported(
        &self,
        files: Vec<PathBuf>,
        sample_rate: u32,
        frames: u64,
    ) -> AddonReply<()> {
        let paths = files
            .iter()
            .map(|path| path.to_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>();
        let Some(files) = paths else {
            return refused(not_unicode());
        };
        let message = HostMessage::ClipExported {
            files,
            sample_rate,
            frames,
        };
        self.request(|reply| Command::Clips(message, reply))
    }

    fn send(&self, id: &str, message: HostMessage) -> AddonReply<()> {
        self.request(|reply| Command::Send(id.into(), message, reply))
    }

    fn request<T>(&self, make: impl FnOnce(Reply<T>) -> Command) -> AddonReply<T> {
        let (send, receive) = mpsc::channel();
        if self.commands.send(make(send)).is_err() {
            return refused(stopped());
        }
        receive
    }
}

/// A reply that is there already.
fn refused<T>(reason: Error) -> AddonReply<T> {
    let (send, receive) = mpsc::channel();
    let _ = send.send(Err(reason));
    receive
}

pub(crate) fn stopped() -> Error {
    Error::shown("The add-on manager has stopped")
}

pub(crate) fn closing() -> Error {
    Error::shown("Backtracking is closing")
}

pub(crate) fn overloaded() -> Error {
    Error::shown("Too much is waiting for the add-ons already")
}

fn not_unicode() -> Error {
    Error::shown("The path of the file is not valid Unicode")
}

/// Drop requests quit for every child and bounds the wait for the worker.
pub struct AddonManager {
    handle: AddonHandle,
    worker: Option<JoinHandle<()>>,
    bridge: Option<bridge::Bridge>,
}

impl AddonManager {
    /// Runs the add-ons in `data_root`, for the first window of the app. They are told the
    /// `version` of the app and the `language` of its windows, such as `en` or `zh-Hant`.
    pub fn new(data_root: PathBuf, version: &str, language: &str) -> Result<Self> {
        if !data_root.is_absolute() {
            return Err(Error::new("The add-on data root must be absolute"));
        }
        files::private_dir(&data_root).map_err(startup::cannot_use_folder)?;
        let host = Host::bind(version, language).map_err(worker::cannot_listen)?;
        let (commands, receive) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let worker = Worker::new(data_root.clone(), host, shared.clone())?;
        let handle = AddonHandle { commands, shared };
        // Publish the bridge before launching any enabled add-on. If startup
        // fails, there is no running process to outlive the failed host.
        let bridge = bridge::Bridge::start(&data_root, handle.clone())?;
        let worker = thread::Builder::new()
            .name("add-on host".into())
            .spawn(move || worker.run(receive))?;
        Ok(Self {
            handle,
            worker: Some(worker),
            bridge: Some(bridge),
        })
    }

    /// Connect a secondary capture window to the primary host; never start another copy.
    pub fn connect_existing(data_root: PathBuf) -> Result<Self> {
        bridge::connect(data_root)
    }

    /// A manager without add-ons, which gives `reason` for that in its snapshot.
    pub fn unavailable(reason: Error) -> Self {
        let (commands, _) = mpsc::channel();
        let snapshot = AddonSnapshot {
            error: Some(reason),
            ..AddonSnapshot::default()
        };
        let shared = Shared {
            published: Mutex::new(Published {
                snapshot: Arc::new(snapshot),
                ..Published::default()
            }),
            ..Shared::default()
        };
        Self {
            handle: AddonHandle {
                commands,
                shared: Arc::new(shared),
            },
            worker: None,
            bridge: None,
        }
    }

    pub fn handle(&self) -> AddonHandle {
        self.handle.clone()
    }

    /// Asks every add-on to end, and ends those that still run at `quit_by`.
    pub(crate) fn stop_worker(&mut self, quit_by: Instant) -> Option<JoinHandle<()>> {
        let worker = self.worker.take()?;
        let _ = self.handle.commands.send(Command::Shutdown(quit_by));
        self.bridge.take();
        Some(worker)
    }

    /// [`AddonManager::stop_worker`], and waits for it until `leave_by`.
    fn close(&mut self, quit_by: Instant, leave_by: Instant) {
        let Some(worker) = self.stop_worker(quit_by) else {
            return;
        };
        while !worker.is_finished() && Instant::now() < leave_by {
            thread::sleep(POLL_INTERVAL);
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
        // A stuck worker keeps its resources until it returns, but cannot
        // prevent the app from ending. Work on files keeps its lease.
    }
}

impl Drop for AddonManager {
    fn drop(&mut self) {
        let now = Instant::now();
        self.close(now + QUIT_TIMEOUT, now + SHUTDOWN_TIMEOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::testing::info;
    use super::*;
    use backtracking_addon::manifest::Capability;

    fn position_message(time: u64) -> AddonPositions {
        AddonPositions {
            sequence: 0,
            addon_id: "com.example.test".into(),
            source_id: "main".into(),
            time,
            channels: vec![ChannelPosition::new(0, 0.5, 0.5, 0.0)],
        }
    }

    #[test]
    fn position_journal_is_bounded_and_readers_do_not_consume_each_others_updates() {
        let mut journal = PositionJournal::default();
        for time in 0..20_000 {
            journal.push(position_message(time));
        }
        assert!(journal.bytes <= MAX_POSITION_BYTES);
        assert!(journal.messages.front().unwrap().time > 0);
        assert_eq!(journal.messages.back().unwrap().time, 19_999);
        let (mut a, mut b) = (0, 0);
        let first = journal.since(&mut a);
        let second = journal.since(&mut b);
        assert_eq!((a, b), (20_000, 20_000));
        assert_eq!(first, second);
        assert!(Arc::ptr_eq(&first[0], &second[0]));
        assert!(journal.since(&mut a).is_empty());
        journal.push(position_message(20_000));
        assert_eq!(journal.since(&mut a)[0].time, 20_000);
        assert_eq!(journal.since(&mut b)[0].time, 20_000);
    }

    #[test]
    fn snapshot_reads_never_wait_on_publisher_and_sources_require_running() {
        let shared = Arc::new(Shared::default());
        let (commands, _receive) = mpsc::channel();
        let handle = AddonHandle {
            commands,
            shared: shared.clone(),
        };
        let guard = lock(&shared.published);
        assert!(handle.try_snapshot().is_none());
        assert!(handle.try_appearances().is_none());
        drop(guard);
        assert!(handle.try_snapshot().is_some());
        assert!(handle.try_appearances().is_some());
        let mut snapshot = AddonSnapshot {
            addons: vec![info(vec![Capability::Source])],
            ..Default::default()
        };
        assert!(snapshot.source("com.example.test", "main").is_some());
        snapshot.addons[0].state = AddonState::Stopped;
        assert!(snapshot.source("com.example.test", "main").is_none());
    }

    #[test]
    fn a_manager_without_addons_says_why_and_refuses_every_request() {
        let reason = Error::shown_with("Cannot use {folder}", &[("folder", &"D:\\Add-ons")]);
        let manager = AddonManager::unavailable(reason.clone());
        let handle = manager.handle();
        assert_eq!(handle.snapshot().error.as_ref(), Some(&reason));
        assert!(handle.snapshot().addons.is_empty());
        let reply = handle.start("com.example.test").try_recv().unwrap();
        assert_eq!(reply.unwrap_err(), stopped());
        assert!(handle.take_control_calls().is_empty());
    }

    #[test]
    fn manager_drop_does_not_wait_forever_for_a_stuck_worker() {
        let (release, released) = mpsc::channel();
        let worker = thread::spawn(move || released.recv().unwrap());
        let (commands, _receive) = mpsc::channel();
        let manager = AddonManager {
            handle: AddonHandle {
                commands,
                shared: Arc::new(Shared::default()),
            },
            worker: Some(worker),
            bridge: None,
        };
        let release_later = thread::spawn(move || {
            thread::sleep(Duration::from_secs(6));
            let _ = release.send(());
        });
        let started = Instant::now();
        drop(manager);
        let elapsed = started.elapsed();
        release_later.join().unwrap();
        assert!(
            elapsed < Duration::from_millis(5_750),
            "Drop blocked for {elapsed:?}"
        );
    }
}
