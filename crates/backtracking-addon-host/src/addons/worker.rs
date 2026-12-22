//! The thread that owns the add-ons. It starts, ends, installs and removes them, and passes
//! messages between them and the windows.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use backtracking_addon::host::{Connection, Host, HostEvent, PositionFilter};
use backtracking_addon::manifest::{Capability, Manifest, validate_id};
use backtracking_addon::package::{self, PackageInfo};
use backtracking_addon::protocol::{
    AddonMessage, Appearance, ControlCommand, ControlError, ControlReply, HostMessage,
    MAX_CONTROL_IN_FLIGHT, MessageLevel, Transport, control_codes,
};
use backtracking_addon::{Error, Result};

use super::control::PendingControls;
use super::log::{self, Log};
use super::packages::PreparedPackage;
use super::preferences::{self, SavedState};
use super::process::{AddonProcess, random_token};
use super::rules::{
    filter_description, has_capability, not_running, setting_default, validate_command,
    validate_description,
};
use super::startup::{PrimaryLease, cannot_use_folder};
use super::{
    AddonInfo, AddonNotice, AddonPositions, AddonReply, AddonSetting, AddonState, ControlCall,
    InspectedPackage, POLL_INTERVAL, QUIT_TIMEOUT, Reply, Shared, bridge, closing, files, lock,
    notify,
};

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// For the log.
const NOT_ENDED: &str = "It did not end within 2 seconds, so Backtracking ended it";
const RESTART_WINDOW: Duration = Duration::from_secs(60);
const EXITS_IN_WINDOW: usize = 3;
/// How long to wait for a command while no add-on runs.
const IDLE_INTERVAL: Duration = Duration::from_millis(250);

pub(super) enum Command {
    Inspect(PathBuf, Reply<InspectedPackage>),
    Install(PathBuf, [u8; 32], Reply<PackageInfo>),
    Remove(String, bool, Reply<()>),
    Enabled(String, bool, Reply<()>),
    Start(String, Reply<()>),
    Stop(String, Reply<()>),
    Send(String, HostMessage, Reply<()>),
    Clips(HostMessage, Reply<()>),
    ControlAllowed(String, bool, Reply<()>),
    ControlReply {
        addon_id: String,
        run: u64,
        reply: ControlReply,
    },
    Language(String),
    /// Ends every add-on that still runs at this time.
    Shutdown(Instant),
}

impl Command {
    /// Answers a command that is not carried out.
    pub(super) fn refuse(self, reason: Error) {
        match self {
            Self::Inspect(_, reply) => {
                let _ = reply.send(Err(reason));
            }
            Self::Install(_, _, reply) => {
                let _ = reply.send(Err(reason));
            }
            Self::Remove(_, _, reply)
            | Self::Enabled(_, _, reply)
            | Self::Start(_, reply)
            | Self::Stop(_, reply)
            | Self::Send(_, _, reply)
            | Self::Clips(_, reply)
            | Self::ControlAllowed(_, _, reply) => {
                let _ = reply.send(Err(reason));
            }
            Self::ControlReply { .. } | Self::Language(_) | Self::Shutdown(_) => {}
        }
    }
}

#[derive(Default)]
struct RestartPolicy {
    exits: VecDeque<Instant>,
}

impl RestartPolicy {
    fn exited(&mut self, now: Instant) -> bool {
        while self
            .exits
            .front()
            .is_some_and(|time| now.saturating_duration_since(*time) > RESTART_WINDOW)
        {
            self.exits.pop_front();
        }
        self.exits.push_back(now);
        self.exits.len() < EXITS_IN_WINDOW
    }
}

fn hello_expired(started: Instant, now: Instant, connected: bool) -> bool {
    !connected && now.saturating_duration_since(started) >= HELLO_TIMEOUT
}

struct Runtime {
    process: AddonProcess,
    started: Instant,
    connection: Option<Connection>,
    described: bool,
    disconnected_at: Option<Instant>,
    stop: Option<(Instant, AddonState)>,
    restart_after_stop: bool,
    /// Numbers this run, so a reply meant for an earlier run is dropped.
    run: u64,
    /// Control requests waiting for the main window's reply, with when they time out.
    control: PendingControls,
    /// An add-on also runs without one.
    log: Option<Log>,
}

impl Runtime {
    fn note(&mut self, text: impl Display) {
        if let Some(log) = &mut self.log {
            log.note(text);
        }
    }
}

struct Entry {
    info: AddonInfo,
    runtime: Option<Runtime>,
    /// It has run since the app started or it was installed, so its log goes on.
    logged: bool,
    restarts: RestartPolicy,
    position_filter: PositionFilter,
    appearance: Option<Appearance>,
}

impl Entry {
    fn new(info: AddonInfo) -> Self {
        Self {
            info,
            runtime: None,
            logged: false,
            restarts: RestartPolicy::default(),
            position_filter: PositionFilter::default(),
            appearance: None,
        }
    }

    fn from_manifest(
        id: String,
        manifest: Result<Manifest>,
        enabled: bool,
        control_allowed: bool,
    ) -> Self {
        let (manifest, state) = match manifest {
            Ok(manifest) => (Some(manifest), AddonState::Stopped),
            Err(reason) => (None, AddonState::BrokenPackage(reason)),
        };
        Self::new(AddonInfo {
            id,
            manifest,
            enabled,
            state,
            pid: None,
            message: None,
            sources: Vec::new(),
            settings: Vec::new(),
            actions: Vec::new(),
            control_allowed,
            control_asked: false,
            log: None,
        })
    }

    /// Lets the user open the log of this run.
    fn offer_log(&mut self) {
        let log = self.runtime.as_ref().and_then(|run| run.log.as_ref());
        if let Some(path) = log.and_then(Log::path) {
            self.info.log = Some(path.to_owned());
        }
    }

    fn clear_description(&mut self) {
        self.appearance = None;
        self.position_filter.clear();
        self.info.sources.clear();
        self.info.settings.clear();
        self.info.actions.clear();
    }

    /// What it said about its work, such as an address or a token, ends with that work. An
    /// error may tell why it ended.
    fn keep_only_an_error(&mut self) {
        self.info
            .message
            .take_if(|message| message.level != MessageLevel::Error);
    }
}

struct PendingInspection {
    result: AddonReply<PreparedPackage>,
    reply: Reply<PackageInfo>,
}

/// Only created once the package is gone.
struct RemovedPackage {
    data_cleanup: Result<()>,
}

enum Operation {
    StopForInstall {
        id: String,
        prepared: Box<PreparedPackage>,
        restart: bool,
        reply: Reply<PackageInfo>,
    },
    Install {
        id: String,
        restart: bool,
        result: AddonReply<PackageInfo>,
        reply: Reply<PackageInfo>,
    },
    StopForRemove {
        id: String,
        delete_data: bool,
        reply: Reply<()>,
    },
    Remove {
        id: String,
        delete_data: bool,
        result: AddonReply<RemovedPackage>,
        reply: Reply<()>,
    },
}

impl Operation {
    fn id(&self) -> &str {
        match self {
            Self::StopForInstall { id, .. }
            | Self::Install { id, .. }
            | Self::StopForRemove { id, .. }
            | Self::Remove { id, .. } => id,
        }
    }
}

pub(super) struct Worker {
    root: PathBuf,
    lease: PrimaryLease,
    /// `package::remove` and `preferences::write`, unless a test makes them fail.
    remove_package: fn(&Path, &str) -> Result<()>,
    save_preferences: fn(&Path, &SavedState) -> Result<()>,
    host: Host,
    shared: Arc<Shared>,
    entries: BTreeMap<String, Entry>,
    saved: SavedState,
    /// The preferences on disk could not be read, so `saved` holds none of them.
    saved_unreadable: bool,
    error: Option<Error>,
    listener_error: Option<Error>,
    inspections: Vec<PendingInspection>,
    operations: Vec<Operation>,
    shutting_down: bool,
    runs: u64,
}

impl Worker {
    pub(super) fn new(root: PathBuf, host: Host, shared: Arc<Shared>) -> Result<Self> {
        let lease = PrimaryLease::acquire(&root)?;
        bridge::ensure_no_primary(&root)?;
        lease.cleanup()?;
        let (saved, error) = match preferences::read(&root) {
            Ok(saved) => (saved, None),
            Err(reason) => (SavedState::default(), Some(reason)),
        };
        let installed = package::list_installed(root.join("addons")).map_err(cannot_use_folder)?;
        let entries = installed
            .into_iter()
            .map(|installed| {
                let id = installed
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let saved = saved.addons.get(&id).cloned().unwrap_or_default();
                let entry = Entry::from_manifest(
                    id.clone(),
                    installed.manifest,
                    saved.enabled,
                    saved.control,
                );
                (id, entry)
            })
            .collect();
        Ok(Self {
            root,
            lease,
            remove_package: |addons, id| package::remove(addons, id),
            save_preferences: preferences::write,
            host,
            shared,
            entries,
            saved,
            saved_unreadable: error.is_some(),
            error,
            listener_error: None,
            inspections: Vec::new(),
            operations: Vec::new(),
            shutting_down: false,
            runs: 0,
        })
    }

    pub(super) fn run(mut self, commands: mpsc::Receiver<Command>) {
        let enabled: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.info.enabled)
            .map(|(id, _)| id.clone())
            .collect();
        for id in enabled {
            let _ = self.start(&id);
        }
        self.publish();
        loop {
            match commands.recv_timeout(self.pause()) {
                Ok(command) => self.command(command),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.shutdown(Instant::now() + QUIT_TIMEOUT);
                    // Work on a package may still go on.
                    thread::sleep(POLL_INTERVAL);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            for _ in 0..64 {
                let Ok(command) = commands.try_recv() else {
                    break;
                };
                self.command(command);
            }
            self.poll();
            self.advance_inspections();
            self.advance_operations();
            self.publish();
            if self.shutting_down && !self.busy() {
                break;
            }
        }
    }

    fn busy(&self) -> bool {
        self.entries.values().any(|entry| entry.runtime.is_some())
            || !self.operations.is_empty()
            || !self.inspections.is_empty()
    }

    /// How long to wait for the next command. It ends the wait.
    fn pause(&self) -> Duration {
        if self.busy() {
            POLL_INTERVAL
        } else {
            IDLE_INTERVAL
        }
    }

    fn publish(&self) {
        let addons = self
            .entries
            .values()
            .map(|entry| entry.info.clone())
            .collect();
        let appearances = self
            .entries
            .iter()
            .filter_map(|(id, entry)| entry.appearance.as_ref().map(|look| (id, look)));
        let error = self.listener_error.as_ref().or(self.error.as_ref());
        self.shared.publish(addons, error, appearances);
    }

    fn command(&mut self, command: Command) {
        if self.shutting_down && !matches!(command, Command::Shutdown(_)) {
            command.refuse(closing());
            return;
        }
        match command {
            Command::Inspect(path, reply) => {
                let root = self.root.clone();
                let installed: BTreeMap<_, _> = self
                    .entries
                    .iter()
                    .filter_map(|(id, entry)| {
                        Some((id.clone(), entry.info.manifest.as_ref()?.version.clone()))
                    })
                    .collect();
                let task = move || {
                    let package = PreparedPackage::new(&root, &path)?;
                    let old = installed.get(&package.info.manifest.id);
                    Ok(package.inspected(old.map(String::as_str)))
                };
                spawn_task("inspect add-on", task, reply, self.lease.clone());
            }
            Command::Install(path, identity, reply) => {
                let root = self.root.clone();
                let result = self.spawn("inspect add-on", move || {
                    let prepared = PreparedPackage::new(&root, &path)?;
                    if prepared.identity != identity {
                        return Err(Error::shown(
                            "The file changed after it was checked. Check it again.",
                        ));
                    }
                    Ok(prepared)
                });
                self.inspections.push(PendingInspection { result, reply });
            }
            Command::Remove(id, delete_data, reply) => {
                let result = self
                    .available(&id)
                    .and_then(|()| validate_id(&id))
                    .and_then(|()| self.forget_control(&id));
                if let Err(reason) = result {
                    let _ = reply.send(Err(reason));
                } else {
                    self.stop(&id, AddonState::Stopped);
                    self.operations.push(Operation::StopForRemove {
                        id,
                        delete_data,
                        reply,
                    });
                }
            }
            Command::Enabled(id, enabled, reply) => {
                let _ = reply.send(self.set_enabled(&id, enabled));
            }
            Command::Start(id, reply) => {
                let result = self.available(&id).and_then(|()| {
                    self.entries.get_mut(&id).unwrap().restarts = RestartPolicy::default();
                    self.start(&id)
                });
                let _ = reply.send(result);
            }
            Command::Stop(id, reply) => {
                let result = self
                    .available(&id)
                    .map(|()| self.stop(&id, AddonState::Stopped));
                let _ = reply.send(result);
            }
            Command::Send(id, message, reply) => {
                let result = self.send(&id, message);
                let _ = reply.send(result);
            }
            Command::Clips(message, reply) => {
                let _ = reply.send(self.send_clip(message));
            }
            Command::ControlAllowed(id, allowed, reply) => {
                let result = self.available(&id).and_then(|()| {
                    let mut saved = self.saved.clone();
                    saved.addons.entry(id.clone()).or_default().control = allowed;
                    self.store(saved)?;
                    self.set_control_access(&id, allowed);
                    // Whoever asked for it can read it as soon as the answer is there.
                    self.publish();
                    Ok(())
                });
                let _ = reply.send(result);
            }
            Command::ControlReply {
                addon_id,
                run,
                reply,
            } => self.answer_control(&addon_id, run, reply),
            Command::Language(language) => self.set_language(language),
            Command::Shutdown(deadline) => self.shutdown(deadline),
        }
    }

    fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<()> {
        self.available(id)?;
        if enabled && self.entries[id].info.manifest.is_none() {
            return Err(broken_package());
        }
        let mut saved = self.saved.clone();
        saved.addons.entry(id.into()).or_default().enabled = enabled;
        self.store(saved)?;
        let entry = self.entries.get_mut(id).unwrap();
        entry.info.enabled = enabled;
        if enabled {
            entry.restarts = RestartPolicy::default();
            self.start(id)
        } else {
            self.stop(id, AddonState::Stopped);
            Ok(())
        }
    }

    fn set_language(&mut self, language: String) {
        let message = HostMessage::Language {
            language: language.clone(),
        };
        let running = self
            .entries
            .values_mut()
            .filter_map(|entry| entry.runtime.as_mut())
            .filter(|runtime| runtime.stop.is_none());
        for connection in running.filter_map(|runtime| runtime.connection.as_mut()) {
            let _ = connection.send(&message);
        }
        self.host.set_language(language);
    }

    /// Tells every running add-on that asked for it about files the user saved.
    fn send_clip(&mut self, message: HostMessage) -> Result<()> {
        message.validate()?;
        let targets: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.info.state == AddonState::Running
                    && has_capability(&entry.info, Capability::Clips)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut failures = Vec::new();
        for id in targets {
            if let Err(reason) = self.send(&id, message.clone()) {
                failures.push(format!("{id}: {reason}"));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(Error::new(failures.join("; ")))
        }
    }

    /// Passes the main window's answer on. One that comes too late, or to an earlier run, is
    /// dropped.
    fn answer_control(&mut self, id: &str, run: u64, reply: ControlReply) {
        let Some(runtime) = self
            .entries
            .get_mut(id)
            .and_then(|entry| entry.runtime.as_mut())
            .filter(|runtime| runtime.run == run)
        else {
            return;
        };
        let Some(reply) = runtime.control.complete(reply, Instant::now()) else {
            return;
        };
        let Some(connection) = &mut runtime.connection else {
            return;
        };
        let request = reply.id.clone();
        if let Err(reason) = connection.send(&HostMessage::ControlReply(reply)) {
            // Every request gets an answer, also when a list is too long for one.
            let error = ControlError::new(
                control_codes::FAILED,
                format!("This was done, but its answer could not be sent: {reason}"),
            );
            let _ = connection.send(&HostMessage::ControlReply(ControlReply::failure(
                request, error,
            )));
        }
    }

    /// Apply the user's switch: tell a running add-on, and on revoking refuse what it asked.
    fn set_control_access(&mut self, id: &str, allowed: bool) {
        let Some(entry) = self.entries.get_mut(id) else {
            return;
        };
        entry.info.control_allowed = allowed;
        if allowed {
            entry.info.control_asked = false;
        } else {
            self.shared.discard_control(id, None);
        }
        let declared = has_capability(&entry.info, Capability::Control);
        let Some(runtime) = entry.runtime.as_mut() else {
            return;
        };
        let mut refused = Vec::new();
        if !allowed {
            refused.extend(runtime.control.revoke());
        }
        if let Some(connection) = &mut runtime.connection {
            for request in refused {
                let _ = connection.send(&HostMessage::ControlReply(ControlReply::failure(
                    Some(request),
                    not_allowed(),
                )));
            }
            if declared {
                let _ = connection.send(&HostMessage::ControlAccess { allowed });
            }
        }
    }

    /// Check a control request and queue it for the main window, or answer it at once.
    fn control_request(
        &mut self,
        id: &str,
        request: Option<String>,
        command: std::result::Result<ControlCommand, ControlError>,
    ) {
        let entry = self.entries.get_mut(id).unwrap();
        let Some(runtime) = entry.runtime.as_mut() else {
            return;
        };
        let refusal = if !has_capability(&entry.info, Capability::Control) {
            Some(ControlError::new(
                control_codes::NOT_DECLARED,
                "Declare the control capability in addon.json to send control requests",
            ))
        } else if !entry.info.control_allowed {
            entry.info.control_asked = true;
            Some(not_allowed())
        } else {
            match (&request, &command) {
                (_, Err(error)) => Some(error.clone()),
                (None, _) => Some(ControlError::new(
                    control_codes::INVALID_REQUEST,
                    "A control request needs an id",
                )),
                (Some(request), Ok(_)) if runtime.control.contains(request) => {
                    Some(ControlError::new(
                        control_codes::DUPLICATE_ID,
                        "A request with this id is still waiting for its reply",
                    ))
                }
                (Some(_), Ok(_)) if runtime.control.len() >= MAX_CONTROL_IN_FLIGHT => {
                    Some(ControlError::new(
                        control_codes::TOO_MANY_REQUESTS,
                        format!(
                            "At most {MAX_CONTROL_IN_FLIGHT} control requests may wait for their \
                             replies at once"
                        ),
                    ))
                }
                _ => None,
            }
        };
        if let Some(error) = refusal {
            if let Some(connection) = &mut runtime.connection {
                let _ = connection.send(&HostMessage::ControlReply(ControlReply::failure(
                    request, error,
                )));
            }
            return;
        }
        let (Some(request), Ok(command)) = (request, command) else {
            return;
        };
        let deadline = Instant::now() + command.reply_within();
        let addon_name = entry
            .info
            .manifest
            .as_ref()
            .map_or_else(|| id.to_owned(), |manifest| manifest.name.clone());
        lock(&self.shared.control_calls).push_back(ControlCall {
            addon_id: id.into(),
            addon_name,
            run: runtime.run,
            request_id: runtime.control.insert(request, deadline),
            command,
        });
        notify(&self.shared.control_callbacks);
    }

    /// Answer the requests the main window did not answer in time.
    fn expire_control(&mut self, now: Instant) {
        for entry in self.entries.values_mut() {
            let Some(runtime) = entry.runtime.as_mut() else {
                continue;
            };
            for (dispatch, reply) in runtime.control.expire(now) {
                self.shared.discard_control(&entry.info.id, Some(&dispatch));
                if let Some(connection) = &mut runtime.connection {
                    let _ = connection.send(&HostMessage::ControlReply(reply));
                }
            }
        }
    }

    fn available(&self, id: &str) -> Result<()> {
        if !self.entries.contains_key(id) {
            return Err(not_installed());
        }
        if self.operations.iter().any(|operation| operation.id() == id) {
            return Err(being_changed());
        }
        Ok(())
    }

    fn store(&mut self, saved: SavedState) -> Result<()> {
        if self.saved_unreadable {
            preferences::set_aside(&self.root)?;
            self.saved_unreadable = false;
        }
        (self.save_preferences)(&self.root, &saved)?;
        self.saved = saved;
        Ok(())
    }

    /// The permission to control the app belongs to one installation. It is withdrawn on
    /// disk before that is removed, and before its id is installed afresh.
    fn forget_control(&mut self, id: &str) -> Result<()> {
        // The copy in memory is empty when the file could not be read at startup.
        let mut saved = preferences::read(&self.root).unwrap_or_else(|_| self.saved.clone());
        if let Some(addon) = saved.addons.get_mut(id).filter(|addon| addon.control) {
            addon.control = false;
            self.store(saved)?;
        } else if let Some(addon) = self.saved.addons.get_mut(id) {
            addon.control = false;
        }
        self.set_control_access(id, false);
        // Also when only this failed the last time.
        self.lease.sync().map_err(preferences::cannot_save)
    }

    fn start(&mut self, id: &str) -> Result<()> {
        let entry = self.entries.get_mut(id).ok_or_else(not_installed)?;
        if let Some(runtime) = &mut entry.runtime {
            if runtime.stop.is_some() {
                runtime.restart_after_stop = true;
            }
            return Ok(());
        }
        entry.clear_description();
        let mut log = None;
        let result = (|| {
            let manifest = entry.info.manifest.as_ref().ok_or_else(broken_package)?;
            let run = manifest.current_run()?;
            let token = random_token()?;
            let data = self.root.join("addon-data").join(id);
            files::private_dir(&self.root.join("addon-data"))
                .and_then(|()| files::private_dir(&data))
                .map_err(cannot_use_folder)?;
            let cwd = self.root.join("addons").join(id);
            let settings = if has_capability(&entry.info, Capability::Settings) {
                self.saved
                    .addons
                    .get(id)
                    .map(|value| value.settings.clone())
                    .unwrap_or_default()
            } else {
                BTreeMap::new()
            };
            self.host
                .expect_addon(id, &token, settings, &manifest.capabilities)?;
            let env = [
                (
                    "BACKTRACKING_ADDON_PORT",
                    OsString::from(self.host.port().to_string()),
                ),
                ("BACKTRACKING_ADDON_TOKEN", OsString::from(token)),
                ("BACKTRACKING_ADDON_DATA", data.into_os_string()),
            ]
            .map(|(name, value)| (OsString::from(name), value));
            log = Log::open(&self.root, id, !entry.logged).ok();
            entry.logged = true;
            let started = Instant::now();
            let program = cwd.join(&run.program);
            let output = log.as_ref().map(Log::file);
            let process = AddonProcess::launch(&program, &run.args, &cwd, &env, output).map_err(
                |reason| {
                    Error::shown_with(
                        "Its program cannot be started ({reason})",
                        &[("reason", &reason)],
                    )
                },
            )?;
            if let Some(log) = &mut log {
                log.note(format_args!(
                    "Started {} {}, process {}",
                    manifest.name,
                    manifest.version,
                    process.id()
                ));
            }
            self.runs += 1;
            Ok(Runtime {
                process,
                started,
                connection: None,
                described: false,
                disconnected_at: None,
                stop: None,
                restart_after_stop: false,
                run: self.runs,
                control: PendingControls::default(),
                log: log.take(),
            })
        })();
        match result {
            Ok(runtime) => {
                entry.info.pid = Some(runtime.process.id());
                entry.info.state = AddonState::Starting;
                entry.info.message = None;
                entry.info.control_asked = false;
                entry.runtime = Some(runtime);
                Ok(())
            }
            Err(reason) => {
                self.host.forget_addon(id);
                if let Some(log) = &mut log {
                    log.note(&reason);
                }
                if entry.info.manifest.is_some() {
                    entry.info.state = AddonState::Failed(Error::clone(&reason));
                }
                Err(reason)
            }
        }
    }

    fn stop(&mut self, id: &str, final_state: AddonState) {
        self.shared.discard_control(id, None);
        self.host.forget_addon(id);
        let Some(entry) = self.entries.get_mut(id) else {
            return;
        };
        entry.keep_only_an_error();
        if let Some(runtime) = &mut entry.runtime {
            runtime.restart_after_stop = false;
            if runtime.stop.is_none() {
                if let AddonState::Failed(reason) = &final_state {
                    runtime.note(reason);
                }
                if let Some(connection) = &mut runtime.connection {
                    let _ = connection.send(&HostMessage::Quit);
                    runtime.note("Asked it to end");
                }
                let went_wrong = final_state != AddonState::Stopped;
                runtime.stop = Some((Instant::now() + QUIT_TIMEOUT, final_state));
                entry.info.state = AddonState::Stopping;
                entry.clear_description();
                if went_wrong {
                    entry.offer_log();
                }
            } else if let Some((_, state)) = &mut runtime.stop {
                *state = final_state;
            }
        } else if entry.info.manifest.is_some() {
            entry.info.state = final_state;
            entry.clear_description();
        }
    }

    fn shutdown(&mut self, deadline: Instant) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        let ids: Vec<_> = self.entries.keys().cloned().collect();
        for id in ids {
            self.stop(&id, AddonState::Stopped);
            if let Some((stop_at, _)) = self
                .entries
                .get_mut(&id)
                .and_then(|entry| entry.runtime.as_mut())
                .and_then(|runtime| runtime.stop.as_mut())
            {
                *stop_at = (*stop_at).min(deadline);
            }
        }
    }

    fn send(&mut self, id: &str, message: HostMessage) -> Result<()> {
        self.available(id)?;
        validate_command(&self.entries[id].info, &message)?;
        let mut saved = self.saved.clone();
        let addon = saved.addons.entry(id.into()).or_default();
        match &message {
            HostMessage::SetSetting { key, value } => {
                addon.settings.insert(key.clone(), value.clone());
                self.store(saved)?;
            }
            HostMessage::SelectFormat { source, format } => {
                addon.formats.insert(source.clone(), format.clone());
                self.store(saved)?;
            }
            _ => {}
        }
        let entry = self.entries.get_mut(id).unwrap();
        let connection = entry
            .runtime
            .as_mut()
            .and_then(|runtime| runtime.connection.as_mut())
            .ok_or_else(not_running)?;
        connection.send(&message)?;
        if let HostMessage::SetSetting { key, value } = message
            && let Some(setting) = entry
                .info
                .settings
                .iter_mut()
                .find(|setting| setting.declaration.key == key)
        {
            setting.value = value;
        }
        Ok(())
    }

    fn poll(&mut self) {
        match self.host.poll() {
            Ok(events) => {
                self.listener_error = None;
                for event in events {
                    match event {
                        HostEvent::Connected(connection) => self.connected(connection),
                        HostEvent::Rejected { id, reason } => self.refused(id.as_deref(), &reason),
                    }
                }
            }
            Err(reason) => self.listener_error = Some(cannot_listen(reason)),
        }
        self.expire_control(Instant::now());
        let ids: Vec<_> = self.entries.keys().cloned().collect();
        for id in ids {
            self.poll_addon(&id);
        }
    }

    fn connected(&mut self, mut connection: Connection) {
        if let Some(entry) = self.entries.get_mut(connection.id())
            && let Some(runtime) = &mut entry.runtime
            && runtime.stop.is_none()
            && !hello_expired(runtime.started, Instant::now(), false)
            && runtime.connection.is_none()
        {
            // An add-on that may ask learns at once whether it may.
            if has_capability(&entry.info, Capability::Control) {
                let _ = connection.send(&HostMessage::ControlAccess {
                    allowed: entry.info.control_allowed,
                });
            }
            runtime.connection = Some(connection);
            runtime.note("Connected");
            entry.info.state = AddonState::Running;
        } else {
            connection.close();
        }
    }

    /// Any program can send what is refused, so it does not stop an add-on. The log of one that
    /// has yet to connect says so, because it can come from there.
    fn refused(&mut self, id: Option<&str>, reason: &str) {
        for (known, entry) in &mut self.entries {
            if let Some(runtime) = &mut entry.runtime
                && runtime.connection.is_none()
                && runtime.stop.is_none()
                && id.is_none_or(|id| id == known)
            {
                runtime.note(format_args!("Refused a connection: {reason}"));
                entry.offer_log();
            }
        }
    }

    fn poll_addon(&mut self, id: &str) {
        let now = Instant::now();
        let entry = self.entries.get_mut(id).unwrap();
        let Some(runtime) = &mut entry.runtime else {
            return;
        };
        if self.shutting_down
            && let Some((_, state)) = runtime.stop.take_if(|(deadline, _)| now >= *deadline)
        {
            match runtime.process.terminate() {
                Ok(()) => runtime.note(NOT_ENDED),
                Err(reason) => self.error = Some(cannot_stop(&entry.info, &reason)),
            }
            // Letting go of the process is the final attempt. Do not retry one that could
            // not be ended.
            entry.runtime = None;
            entry.info.state = state;
            entry.info.pid = None;
            entry.clear_description();
            self.host.forget_addon(id);
            return;
        }
        let mut messages = Vec::new();
        let mut failure = None;
        let mut retry = false;
        let mut restart = false;
        let mut readable = runtime.log.as_mut().is_some_and(|log| log.poll(now));
        match runtime.process.try_wait() {
            Ok(Some(code)) => {
                if let Some(log) = &mut runtime.log {
                    readable = log.check() || runtime.stop.is_none();
                    log.note(format_args!("Ended with exit code {code}"));
                    if readable {
                        entry.info.log = log.path().map(str::to_owned);
                    }
                }
                if let Some((_, state)) = runtime.stop.take() {
                    entry.info.state = state;
                    restart = runtime.restart_after_stop && !self.shutting_down;
                } else {
                    restart = !self.shutting_down && entry.restarts.exited(now);
                    entry.info.state = if restart {
                        AddonState::Stopped
                    } else {
                        AddonState::Failed(Error::shown_with(
                            "It ended {count} times within 60 seconds, last with exit code {code}",
                            &[("count", &EXITS_IN_WINDOW), ("code", &code)],
                        ))
                    };
                    entry.keep_only_an_error();
                }
                self.shared.discard_control(id, None);
                entry.runtime = None;
                entry.info.pid = None;
                entry.clear_description();
                self.host.forget_addon(id);
            }
            Err(reason) => {
                failure = Some(AddonState::Failed(Error::shown_with(
                    "Its program cannot be checked ({reason})",
                    &[("reason", &reason)],
                )));
            }
            Ok(None) => {
                if let Some((deadline, _)) = &runtime.stop {
                    if now >= *deadline {
                        match runtime.process.terminate() {
                            Ok(()) => runtime.note(NOT_ENDED),
                            Err(reason) => self.error = Some(cannot_stop(&entry.info, &reason)),
                        }
                    }
                } else if hello_expired(runtime.started, now, runtime.connection.is_some()) {
                    runtime.note("It did not connect and send hello within 10 seconds");
                    readable = true;
                    // A computer that has just been switched on can be too busy for that.
                    retry = entry.restarts.exited(now);
                    failure = Some(if retry {
                        AddonState::Stopped
                    } else {
                        AddonState::NotResponding
                    });
                }
                if let Some(connection) = &mut runtime.connection {
                    for _ in 0..64 {
                        match connection.try_recv() {
                            Ok(Some(message)) => {
                                if runtime.stop.is_none() {
                                    messages.push(message);
                                }
                            }
                            Ok(None) => break,
                            Err(reason) => {
                                failure = Some(AddonState::Failed(invalid_message(reason)));
                                break;
                            }
                        }
                    }
                    if connection.is_disconnected() && runtime.stop.is_none() {
                        entry.appearance = None;
                        // EOF can precede the process exit by a scheduling slice. Give a
                        // conforming child time to exit so the restart policy sees it.
                        let disconnected = runtime.disconnected_at.get_or_insert(now);
                        if now.saturating_duration_since(*disconnected) >= QUIT_TIMEOUT {
                            failure.get_or_insert_with(|| {
                                AddonState::Failed(Error::shown(
                                    "It closed its connection, but did not end",
                                ))
                            });
                        }
                    }
                }
            }
        }
        if restart {
            let _ = self.start(id);
        }
        if readable && let Some(entry) = self.entries.get_mut(id) {
            entry.offer_log();
        }
        if let Some(state) = failure {
            self.stop(id, state);
            if retry && let Some(runtime) = self.entries.get_mut(id).unwrap().runtime.as_mut() {
                runtime.restart_after_stop = true;
            }
        }
        for message in messages {
            if let Err(reason) = self.receive(id, message) {
                self.stop(id, AddonState::Failed(invalid_message(reason)));
                break;
            }
        }
    }

    fn receive(&mut self, id: &str, message: AddonMessage) -> Result<()> {
        // A control request is answered, never a reason to stop the add-on.
        match message {
            AddonMessage::Control {
                id: request,
                command,
            } => {
                self.control_request(id, Some(request), Ok(command));
                return Ok(());
            }
            AddonMessage::ControlRefused { id: request, error } => {
                self.control_request(id, request, Err(error));
                return Ok(());
            }
            _ => {}
        }
        message.validate()?;
        let entry = self.entries.get_mut(id).unwrap();
        match message {
            AddonMessage::Describe {
                mut sources,
                mut settings,
                mut actions,
            } => {
                filter_description(&entry.info, &mut sources, &mut settings, &mut actions);
                validate_description(&sources, &settings, &actions)?;
                let saved = self.saved.addons.get(id).cloned().unwrap_or_default();
                let settings = settings
                    .into_iter()
                    .map(|declaration| {
                        let value = saved
                            .settings
                            .get(&declaration.key)
                            .filter(|value| declaration.validate_value(value).is_ok())
                            .cloned()
                            .unwrap_or_else(|| setting_default(&declaration));
                        AddonSetting { declaration, value }
                    })
                    .collect();
                let runtime = entry.runtime.as_mut().ok_or_else(not_running)?;
                if !runtime.described {
                    if let Some(connection) = &mut runtime.connection {
                        for source in &sources {
                            if let Some(format) = saved.formats.get(&source.id).filter(|format| {
                                **format != source.format
                                    && source.formats.iter().any(|item| item.id == **format)
                            }) {
                                connection.send(&HostMessage::SelectFormat {
                                    source: source.id.clone(),
                                    format: format.clone(),
                                })?;
                            }
                        }
                    }
                    runtime.described = true;
                }
                entry.info.sources = sources;
                entry.position_filter.retain_sources(&entry.info.sources);
                entry.info.settings = settings;
                entry.info.actions = actions;
            }
            AddonMessage::Transport {
                source,
                state,
                position,
                duration,
            } => {
                if has_capability(&entry.info, Capability::Source)
                    && let Some(transport) = entry
                        .info
                        .sources
                        .iter_mut()
                        .find(|item| item.id == source)
                        .and_then(|source| source.transport.as_mut())
                {
                    *transport = Transport {
                        state,
                        position,
                        duration,
                    };
                }
            }
            AddonMessage::Message { level, text } => {
                let text = text.replace(|character: char| character.is_control(), " ");
                entry.info.message = (!text.is_empty()).then_some(AddonNotice { level, text });
            }
            AddonMessage::Hello { .. } => return Err(Error::new("hello may only be sent once")),
            AddonMessage::Positions {
                source,
                time,
                channels,
            } => {
                if !has_capability(&entry.info, Capability::Source) {
                    return Ok(());
                }
                let Some(description) = entry.info.sources.iter().find(|item| item.id == source)
                else {
                    return Ok(());
                };
                if let Some(channels) = entry.position_filter.accept(
                    description,
                    time,
                    backtracking_core::capture_clock_ns(),
                    Instant::now(),
                    channels,
                ) {
                    lock(&self.shared.positions).push(AddonPositions {
                        sequence: 0,
                        addon_id: id.into(),
                        source_id: source,
                        time,
                        channels,
                    });
                }
            }
            AddonMessage::Appearance(appearance) => {
                if entry.info.state == AddonState::Running
                    && has_capability(&entry.info, Capability::Appearance)
                    && !entry
                        .runtime
                        .as_ref()
                        .is_some_and(|run| run.disconnected_at.is_some())
                {
                    entry.appearance = (!appearance.is_empty()).then_some(appearance);
                }
            }
            AddonMessage::Control { .. }
            | AddonMessage::ControlRefused { .. }
            | AddonMessage::Unknown => {}
        }
        Ok(())
    }

    /// Runs `task` on a thread of its own, which keeps the add-on folder until it is done.
    fn spawn<T: Send + 'static>(
        &self,
        name: &str,
        task: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> AddonReply<T> {
        let (reply, result) = mpsc::channel();
        spawn_task(name, task, reply, self.lease.clone());
        result
    }

    /// Goes on with each package that has been checked.
    fn advance_inspections(&mut self) {
        for inspection in std::mem::take(&mut self.inspections) {
            let Some(result) = arrived(&inspection.result) else {
                self.inspections.push(inspection);
                continue;
            };
            let next = result.and_then(|prepared| {
                if self.shutting_down {
                    return Err(closing());
                }
                let id = prepared.info.manifest.id.clone();
                if self.operations.iter().any(|operation| operation.id() == id) {
                    return Err(being_changed());
                }
                if !self.entries.contains_key(&id) {
                    self.forget_control(&id)?;
                }
                Ok((id, prepared))
            });
            match next {
                Ok((id, prepared)) => {
                    let restart = self
                        .entries
                        .get(&id)
                        .is_some_and(|entry| entry.runtime.is_some() || entry.info.enabled);
                    self.stop(&id, AddonState::Stopped);
                    self.operations.push(Operation::StopForInstall {
                        id,
                        prepared: Box::new(prepared),
                        restart,
                        reply: inspection.reply,
                    });
                }
                Err(reason) => {
                    let _ = inspection.reply.send(Err(reason));
                }
            }
        }
    }

    fn advance_operations(&mut self) {
        for operation in std::mem::take(&mut self.operations) {
            let next = self.advance(operation);
            self.operations.extend(next);
        }
    }

    /// Takes an installation or a removal one step further. Returns it until it is finished.
    fn advance(&mut self, operation: Operation) -> Option<Operation> {
        let runs = self
            .entries
            .get(operation.id())
            .is_some_and(|entry| entry.runtime.is_some());
        match operation {
            Operation::StopForInstall { .. } | Operation::StopForRemove { .. } if runs => {
                Some(operation)
            }
            Operation::StopForInstall {
                id,
                prepared,
                restart,
                reply,
            } => {
                if self.shutting_down {
                    let _ = reply.send(Err(closing()));
                    return None;
                }
                let addons = self.root.join("addons");
                let result = self.spawn("install add-on", move || {
                    package::install(&prepared.path, addons)
                });
                Some(Operation::Install {
                    id,
                    restart,
                    result,
                    reply,
                })
            }
            Operation::Install {
                id,
                restart,
                result,
                reply,
            } => {
                let Some(installed) = arrived(&result) else {
                    return Some(Operation::Install {
                        id,
                        restart,
                        result,
                        reply,
                    });
                };
                if let Ok(info) = &installed {
                    // An update keeps the user's choices; removal forgets that of control.
                    let saved = self.saved.addons.get(&id).cloned().unwrap_or_default();
                    let entry = Entry::from_manifest(
                        id.clone(),
                        Ok(info.manifest.clone()),
                        saved.enabled,
                        saved.control,
                    );
                    self.entries.insert(id.clone(), entry);
                }
                if !self.shutting_down && restart {
                    let _ = self.start(&id);
                }
                let _ = reply.send(installed);
                None
            }
            Operation::StopForRemove {
                id,
                delete_data,
                reply,
            } => {
                let addons = self.root.join("addons");
                let folder = self.lease.clone();
                let remove_package = self.remove_package;
                let removed = id.clone();
                let root = self.root.clone();
                let result = self.spawn("remove add-on", move || {
                    remove_package(&addons, &removed)?;
                    log::remove(&root, &removed);
                    let data_cleanup = if delete_data {
                        folder.remove_addon_data(&removed).map_err(|reason| {
                            Error::shown_with(
                                "The add-on is removed, but its data cannot be deleted ({reason})",
                                &[("reason", &reason)],
                            )
                        })
                    } else {
                        Ok(())
                    };
                    Ok(RemovedPackage { data_cleanup })
                });
                Some(Operation::Remove {
                    id,
                    delete_data,
                    result,
                    reply,
                })
            }
            Operation::Remove {
                id,
                delete_data,
                result,
                reply,
            } => {
                let removed = match arrived(&result) {
                    Some(Ok(RemovedPackage { data_cleanup })) => {
                        self.entries.remove(&id);
                        let mut saved = self.saved.clone();
                        if delete_data && data_cleanup.is_ok() {
                            saved.addons.remove(&id);
                        } else if let Some(saved) = saved.addons.get_mut(&id) {
                            saved.enabled = false;
                            saved.control = false;
                        }
                        let stored = self.store(saved);
                        data_cleanup.and(stored)
                    }
                    // It stays in the list with its settings, so that the user can try again.
                    // Its permission stays withdrawn.
                    Some(Err(reason)) => Err(reason),
                    None => {
                        return Some(Operation::Remove {
                            id,
                            delete_data,
                            result,
                            reply,
                        });
                    }
                };
                let _ = reply.send(removed);
                None
            }
        }
    }
}

fn spawn_task<T: Send + 'static>(
    name: &str,
    task: impl FnOnce() -> Result<T> + Send + 'static,
    reply: Reply<T>,
    lease: PrimaryLease,
) {
    let failed = reply.clone();
    let spawned = thread::Builder::new().name(name.into()).spawn(move || {
        let _lease = lease;
        let _ = reply.send(task());
    });
    if let Err(reason) = spawned {
        let _ = failed.send(Err(reason.into()));
    }
}

/// The result of a task, once it is there.
fn arrived<T>(reply: &AddonReply<T>) -> Option<Result<T>> {
    match reply.try_recv() {
        Ok(result) => Some(result),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err(Error::new(
            "The work on the package ended unexpectedly",
        ))),
    }
}

fn not_allowed() -> ControlError {
    ControlError::new(
        control_codes::NOT_ALLOWED,
        "The user has not let this add-on control Backtracking. They can switch it on in \
         Options, Add-ons",
    )
}

fn not_installed() -> Error {
    Error::shown("The add-on is not installed")
}

fn broken_package() -> Error {
    Error::shown("Its package is broken. Install it again.")
}

fn being_changed() -> Error {
    Error::shown("The add-on is being installed or removed")
}

pub(super) fn cannot_listen(reason: impl Display) -> Error {
    Error::shown_with(
        "Add-ons cannot connect to Backtracking ({reason})",
        &[("reason", &reason)],
    )
}

fn cannot_stop(addon: &AddonInfo, reason: &Error) -> Error {
    let name = addon.manifest.as_ref().map_or(&addon.id, |m| &m.name);
    Error::shown_with(
        "{addon} cannot be stopped ({reason})",
        &[("addon", name), ("reason", reason)],
    )
}

fn invalid_message(reason: impl Display) -> Error {
    Error::shown_with(
        "It sent an invalid message ({reason})",
        &[("reason", &reason)],
    )
}

#[cfg(test)]
mod tests;
