//! Shares the add-ons of the first window with additional capture windows, which are programs
//! of their own.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use backtracking_addon::package::PackageInfo;
use backtracking_addon::protocol::HostMessage;
use backtracking_addon::{Error, Result};
use serde::{Deserialize, Serialize};

use super::process::random_token;
use super::worker::Command;
use super::{
    AddonAppearances, AddonHandle, AddonManager, AddonPositions, AddonReply, AddonSnapshot,
    AddonState, InspectedPackage, Published, Shared, closing, files, lock, overloaded, stopped,
};

const ENDPOINT_FILE: &str = "addon-host-endpoint-v1.json";
/// Changes with the messages, so that two versions of the app do not talk to each other.
const VERSION: u32 = 2;
const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_CLIENTS: usize = 32;
const MAX_PROXY_COMMANDS: usize = 8;
const NETWORK_TIMEOUT: Duration = Duration::from_secs(2);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(100);
/// How often to look for a request, and how often while no other window sends any.
const ACCEPT_INTERVAL: Duration = Duration::from_millis(10);
const IDLE_ACCEPT_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Endpoint {
    version: u32,
    port: u16,
    token: String,
}

#[derive(Serialize, Deserialize)]
struct Request {
    token: String,
    command: WireCommand,
}

#[derive(Serialize, Deserialize)]
enum WireCommand {
    Snapshot,
    Positions { after: u64 },
    Inspect(PathBuf),
    Install(PathBuf, [u8; 32]),
    Remove { id: String, delete_data: bool },
    Enabled { id: String, enabled: bool },
    Start(String),
    Stop(String),
    Send { id: String, message: HostMessage },
    Clips(HostMessage),
    ControlAllowed { id: String, allowed: bool },
}

#[derive(Serialize, Deserialize)]
enum ResponseData {
    Snapshot(WireSnapshot),
    Positions {
        cursor: u64,
        messages: Vec<AddonPositions>,
    },
    Package(PackageInfo),
    Inspected(InspectedPackage),
    Done,
}

type Response = Result<ResponseData>;

#[derive(Serialize, Deserialize)]
struct WireSnapshot {
    #[serde(flatten)]
    snapshot: AddonSnapshot,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    appearances: AddonAppearances,
}

pub(super) struct Bridge {
    root: PathBuf,
    endpoint: Endpoint,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Bridge {
    pub(super) fn start(root: &Path, handle: AddonHandle) -> Result<Self> {
        ensure_no_primary(root)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let endpoint = Endpoint {
            version: VERSION,
            port: listener.local_addr()?.port(),
            token: random_token()?,
        };
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stopping = stopping.clone();
        let worker_token = endpoint.token.clone();
        let worker = thread::Builder::new()
            .name("add-on host bridge".into())
            .spawn(move || serve(listener, handle, worker_token, worker_stopping))?;
        let bridge = Self {
            root: root.to_owned(),
            endpoint,
            stopping,
            worker: Some(worker),
        };
        files::replace(root, ENDPOINT_FILE, &serde_json::to_vec(&bridge.endpoint)?)?;
        Ok(bridge)
    }
}

pub(super) fn ensure_no_primary(root: &Path) -> Result<()> {
    if remote_snapshot(root, None).is_ok() {
        return Err(Error::shown(
            "Another Backtracking window already runs the add-ons",
        ));
    }
    Ok(())
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
        if read_endpoint(&self.root).as_ref() == Ok(&self.endpoint) {
            let _ = fs::remove_file(self.root.join(ENDPOINT_FILE));
        }
    }
}

/// A proxy owns no add-on process and never sends host shutdown over the bridge.
pub(super) fn connect(root: PathBuf) -> Result<AddonManager> {
    if !root.is_absolute() {
        return Err(Error::new("The add-on data root must be absolute"));
    }
    let WireSnapshot {
        snapshot,
        appearances,
    } = remote_snapshot(&root, None)?;
    let (commands, receiver) = mpsc::channel();
    let shared = Arc::new(Shared {
        published: Mutex::new(Published {
            snapshot: Arc::new(snapshot),
            appearances: Arc::new(appearances),
        }),
        ..Shared::default()
    });
    let worker_shared = shared.clone();
    let worker = thread::Builder::new()
        .name("add-on host proxy".into())
        .spawn(move || proxy(root, receiver, worker_shared))?;
    Ok(AddonManager {
        handle: AddonHandle { commands, shared },
        worker: Some(worker),
        bridge: None,
    })
}

fn serve(listener: TcpListener, handle: AddonHandle, token: String, stopping: Arc<AtomicBool>) {
    let active = Arc::new(AtomicUsize::new(0));
    let mut clients: Vec<JoinHandle<()>> = Vec::new();
    let mut last_request = Instant::now();
    while !stopping.load(Ordering::Acquire) {
        reap(&mut clients);
        match listener.accept() {
            Ok((stream, address)) => {
                last_request = Instant::now();
                if !address.ip().is_loopback() {
                    continue;
                }
                // Windows accepts inherit the listener's nonblocking mode.
                // Client workers use blocking reads with short bounded timeouts.
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                if active.fetch_add(1, Ordering::AcqRel) >= MAX_CLIENTS {
                    active.fetch_sub(1, Ordering::AcqRel);
                    continue;
                }
                let active_slot = Active(active.clone());
                let handle = handle.clone();
                let token = token.clone();
                let stopping = stopping.clone();
                if let Ok(worker) = thread::Builder::new()
                    .name("add-on bridge request".into())
                    .spawn(move || {
                        let _slot = active_slot;
                        serve_client(stream, &handle, &token, &stopping);
                    })
                {
                    clients.push(worker);
                }
            }
            // Dropping the bridge ends the wait.
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                let idle = last_request.elapsed() > 10 * SNAPSHOT_INTERVAL;
                thread::park_timeout(if idle {
                    IDLE_ACCEPT_INTERVAL
                } else {
                    ACCEPT_INTERVAL
                });
            }
            Err(_) => thread::park_timeout(Duration::from_millis(50)),
        }
    }
    for client in clients {
        let _ = client.join();
    }
}

struct Active(Arc<AtomicUsize>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn serve_client(mut stream: TcpStream, handle: &AddonHandle, token: &str, stopping: &AtomicBool) {
    let response = (|| {
        let request: Request = read_json(&mut stream, NETWORK_TIMEOUT, Some(stopping))?;
        if !same_token(&request.token, token) {
            return Err(Error::new("The add-on host bridge rejected authentication"));
        }
        dispatch(handle, request.command, stopping)
    })();
    let _ = write_json(&mut stream, &response, NETWORK_TIMEOUT, Some(stopping));
}

fn dispatch(handle: &AddonHandle, command: WireCommand, stopping: &AtomicBool) -> Response {
    let reply = match command {
        WireCommand::Snapshot => {
            let (snapshot, appearances) = handle.published();
            return Ok(ResponseData::Snapshot(WireSnapshot {
                snapshot: snapshot.as_ref().clone(),
                appearances: appearances.as_ref().clone(),
            }));
        }
        WireCommand::Positions { after } => {
            let mut cursor = after;
            let messages = handle
                .positions_since(&mut cursor)
                .into_iter()
                .map(|message| (*message).clone())
                .collect();
            return Ok(ResponseData::Positions { cursor, messages });
        }
        WireCommand::Inspect(path) => {
            return await_reply(handle.inspect(path), stopping).map(ResponseData::Inspected);
        }
        WireCommand::Install(path, identity) => {
            return await_reply(handle.install(path, identity), stopping)
                .map(ResponseData::Package);
        }
        WireCommand::Remove { id, delete_data } => handle.remove(&id, delete_data),
        WireCommand::Enabled { id, enabled } => handle.set_enabled(&id, enabled),
        WireCommand::Start(id) => handle.start(&id),
        WireCommand::Stop(id) => handle.stop(&id),
        WireCommand::Send { id, message } => {
            if !matches!(
                message,
                HostMessage::SetSetting { .. }
                    | HostMessage::RunAction { .. }
                    | HostMessage::OpenFile { .. }
                    | HostMessage::SelectFormat { .. }
                    | HostMessage::Transport { .. }
            ) {
                return Err(Error::new(
                    "This command is not available through the add-on bridge",
                ));
            }
            message.validate()?;
            handle.send(&id, message)
        }
        WireCommand::Clips(message) => {
            if !matches!(message, HostMessage::ClipExported { .. }) {
                return Err(Error::new("Expected a clip export notification"));
            }
            message.validate()?;
            handle.request(|reply| Command::Clips(message, reply))
        }
        WireCommand::ControlAllowed { id, allowed } => handle.set_control_allowed(&id, allowed),
    };
    await_reply(reply, stopping).map(|()| ResponseData::Done)
}

fn await_reply<T>(reply: AddonReply<T>, stopping: &AtomicBool) -> Result<T> {
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    loop {
        if stopping.load(Ordering::Acquire) {
            return Err(closing());
        }
        if Instant::now() >= deadline {
            return Err(too_late());
        }
        match reply.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(stopped()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn proxy(root: PathBuf, receiver: mpsc::Receiver<Command>, shared: Arc<Shared>) {
    let stopping = Arc::new(AtomicBool::new(false));
    let mut pending: Vec<JoinHandle<()>> = Vec::new();
    let mut queued = VecDeque::new();
    let mut refresh = Instant::now();
    let mut position_cursor = 0;
    let mut position_primary = None;
    loop {
        reap(&mut pending);
        let mut wait = refresh.saturating_duration_since(Instant::now());
        if !pending.is_empty() || !queued.is_empty() {
            wait = wait.min(Duration::from_millis(10));
        }
        match receiver.recv_timeout(wait) {
            Ok(Command::Shutdown(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(command) => {
                if pending.len() + queued.len() >= MAX_PROXY_COMMANDS {
                    command.refuse(overloaded());
                } else {
                    queued.push_back(command);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        // Commands keep the handle's FIFO order. Only their socket work runs
        // separately, so an install never blocks snapshot polling or repaints.
        if pending.is_empty()
            && let Some(command) = queued.pop_front()
        {
            let root = root.clone();
            let stopping = stopping.clone();
            let command = Arc::new(Mutex::new(Some(command)));
            let worker_command = command.clone();
            match thread::Builder::new()
                .name("add-on proxy request".into())
                .spawn(move || {
                    if let Some(command) = lock(&worker_command).take() {
                        forward(&root, command, &stopping);
                    }
                }) {
                Ok(worker) => pending.push(worker),
                Err(error) => {
                    if let Some(command) = lock(&command).take() {
                        command.refuse(error.into());
                    }
                }
            }
        }
        if Instant::now() >= refresh {
            match remote_snapshot(&root, Some(&stopping)) {
                Ok(WireSnapshot {
                    snapshot,
                    appearances,
                }) => {
                    // The remote revision can reset when the primary restarts.
                    shared.publish(snapshot.addons, snapshot.error.as_ref(), appearances.iter());
                    if let Ok((cursor, messages)) = remote_positions(
                        &root,
                        position_cursor,
                        &mut position_primary,
                        Some(&stopping),
                    ) {
                        position_cursor = cursor;
                        let mut journal = lock(&shared.positions);
                        for message in messages {
                            journal.push(message);
                        }
                    }
                }
                Err(reason) => {
                    let mut addons = lock(&shared.published).snapshot.addons.clone();
                    for addon in &mut addons {
                        addon.state = AddonState::Stopped;
                        addon.pid = None;
                        addon.sources.clear();
                        addon.settings.clear();
                        addon.actions.clear();
                    }
                    shared.publish(addons, Some(&reason), std::iter::empty());
                }
            }
            refresh = Instant::now() + SNAPSHOT_INTERVAL;
        }
    }
    stopping.store(true, Ordering::Release);
    for command in queued {
        command.refuse(closing());
    }
    for worker in pending {
        let _ = worker.join();
    }
}

fn forward(root: &Path, command: Command, stopping: &AtomicBool) {
    let ask = |command| exchange(&read_endpoint(root)?, command, Some(stopping));
    let (command, reply) = match command {
        Command::Inspect(path, reply) => {
            let _ = reply.send(match ask(WireCommand::Inspect(path)) {
                Ok(ResponseData::Inspected(inspected)) => Ok(inspected),
                other => Err(unexpected(other)),
            });
            return;
        }
        Command::Install(path, identity, reply) => {
            let _ = reply.send(match ask(WireCommand::Install(path, identity)) {
                Ok(ResponseData::Package(info)) => Ok(info),
                other => Err(unexpected(other)),
            });
            return;
        }
        Command::Remove(id, delete_data, reply) => (WireCommand::Remove { id, delete_data }, reply),
        Command::Enabled(id, enabled, reply) => (WireCommand::Enabled { id, enabled }, reply),
        Command::Start(id, reply) => (WireCommand::Start(id), reply),
        Command::Stop(id, reply) => (WireCommand::Stop(id), reply),
        Command::Send(id, message, reply) => (WireCommand::Send { id, message }, reply),
        Command::Clips(message, reply) => (WireCommand::Clips(message), reply),
        Command::ControlAllowed(id, allowed, reply) => {
            (WireCommand::ControlAllowed { id, allowed }, reply)
        }
        // Control requests are carried out by the primary window, which answers them itself. The
        // add-ons write in the language of that window.
        Command::ControlReply { .. } | Command::Language(_) | Command::Shutdown(_) => return,
    };
    let _ = reply.send(match ask(command) {
        Ok(ResponseData::Done) => Ok(()),
        other => Err(unexpected(other)),
    });
}

/// The refusal in a response, or what is wrong with one of another kind.
fn unexpected(response: Response) -> Error {
    response
        .err()
        .unwrap_or_else(|| Error::new("The add-on host returned an unexpected reply"))
}

fn remote_snapshot(root: &Path, stopping: Option<&AtomicBool>) -> Result<WireSnapshot> {
    match exchange(&read_endpoint(root)?, WireCommand::Snapshot, stopping) {
        Ok(ResponseData::Snapshot(snapshot)) => Ok(snapshot),
        other => Err(unexpected(other)),
    }
}

fn remote_positions(
    root: &Path,
    mut after: u64,
    primary: &mut Option<String>,
    stopping: Option<&AtomicBool>,
) -> Result<(u64, Vec<AddonPositions>)> {
    let endpoint = read_endpoint(root)?;
    if primary.as_deref() != Some(endpoint.token.as_str()) {
        after = 0;
    }
    match exchange(&endpoint, WireCommand::Positions { after }, stopping) {
        Ok(ResponseData::Positions { cursor, messages }) => {
            *primary = Some(endpoint.token);
            Ok((cursor, messages))
        }
        other => Err(unexpected(other)),
    }
}

fn exchange(endpoint: &Endpoint, command: WireCommand, stopping: Option<&AtomicBool>) -> Response {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, endpoint.port));
    let mut stream =
        TcpStream::connect_timeout(&address, Duration::from_millis(500)).map_err(unreachable)?;
    let timeout = if matches!(
        command,
        WireCommand::Snapshot | WireCommand::Positions { .. }
    ) {
        NETWORK_TIMEOUT
    } else {
        COMMAND_TIMEOUT
    };
    write_json(
        &mut stream,
        &Request {
            token: endpoint.token.clone(),
            command,
        },
        NETWORK_TIMEOUT,
        stopping,
    )?;
    read_json::<Response>(&mut stream, timeout, stopping)?
}

fn reap(workers: &mut Vec<JoinHandle<()>>) {
    for worker in workers.extract_if(.., |worker| worker.is_finished()) {
        let _ = worker.join();
    }
}

fn same_token(given: &str, expected: &str) -> bool {
    if given.len() != expected.len() {
        return false;
    }
    given
        .bytes()
        .zip(expected.bytes())
        .fold(0_u8, |different, (a, b)| different | (a ^ b))
        == 0
}

fn read_endpoint(root: &Path) -> Result<Endpoint> {
    let mut bytes = Vec::new();
    File::open(root.join(ENDPOINT_FILE))
        .and_then(|file| file.take(4097).read_to_end(&mut bytes))
        .map_err(unreachable)?;
    serde_json::from_slice(&bytes)
        .ok()
        .filter(|endpoint: &Endpoint| {
            endpoint.version == VERSION
                && endpoint.port != 0
                && endpoint.token.len() == 64
                && endpoint
                    .token
                    .bytes()
                    .all(|value| value.is_ascii_hexdigit())
        })
        .ok_or_else(|| unreachable("it is another version of the app"))
}

fn read_json<T: serde::de::DeserializeOwned>(
    stream: &mut TcpStream,
    timeout: Duration,
    stopping: Option<&AtomicBool>,
) -> Result<T> {
    let deadline = Instant::now() + timeout;
    let mut header = [0_u8; 4];
    read_bytes(stream, &mut header, deadline, stopping)?;
    let length = u32::from_le_bytes(header) as usize;
    if length == 0 || length > MAX_FRAME {
        return Err(too_long());
    }
    let mut bytes = vec![0; length];
    read_bytes(stream, &mut bytes, deadline, stopping)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn write_json<T: Serialize>(
    stream: &mut TcpStream,
    value: &T,
    timeout: Duration,
    stopping: Option<&AtomicBool>,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_FRAME {
        return Err(too_long());
    }
    let deadline = Instant::now() + timeout;
    let length = (bytes.len() as u32).to_le_bytes();
    write_bytes(stream, &length, deadline, stopping)?;
    write_bytes(stream, &bytes, deadline, stopping)
}

fn read_bytes(
    stream: &mut TcpStream,
    mut bytes: &mut [u8],
    deadline: Instant,
    stopping: Option<&AtomicBool>,
) -> Result<()> {
    while !bytes.is_empty() {
        stream.set_read_timeout(Some(remaining(deadline, stopping)?))?;
        match stream.read(bytes) {
            Ok(0) => return Err(unreachable("it closed the connection")),
            Ok(count) => bytes = &mut bytes[count..],
            Err(error) if waits(&error) => {}
            Err(error) => return Err(unreachable(error)),
        }
    }
    Ok(())
}

fn write_bytes(
    stream: &mut TcpStream,
    mut bytes: &[u8],
    deadline: Instant,
    stopping: Option<&AtomicBool>,
) -> Result<()> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline, stopping)?))?;
        match stream.write(bytes) {
            Ok(0) => return Err(unreachable("it closed the connection")),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if waits(&error) => {}
            Err(error) => return Err(unreachable(error)),
        }
    }
    Ok(())
}

fn waits(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
    )
}

/// How long the next read or write may block, which is short enough to end soon.
fn remaining(deadline: Instant, stopping: Option<&AtomicBool>) -> Result<Duration> {
    if stopping.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(closing());
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(too_late());
    }
    Ok(remaining.min(Duration::from_millis(100)))
}

fn unreachable(reason: impl Display) -> Error {
    Error::shown_with(
        "The Backtracking window that runs the add-ons cannot be reached ({reason})",
        &[("reason", &reason)],
    )
}

fn too_late() -> Error {
    Error::shown("The add-ons did not answer in time. What you asked for may still happen.")
}

fn too_long() -> Error {
    Error::new("The add-on bridge message exceeds its size limit")
}

#[cfg(test)]
mod tests {
    use super::super::testing::{TestDir, info};
    use super::*;
    use backtracking_addon::manifest::Capability;
    use backtracking_addon::protocol::ChannelPosition;

    fn wait_for(handle: &AddonHandle, predicate: impl Fn(&AddonSnapshot) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !predicate(&handle.snapshot()) {
            assert!(
                Instant::now() < deadline,
                "Timed out waiting for proxy state"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn fake_host() -> (AddonHandle, mpsc::Receiver<Command>) {
        let (commands, receiver) = mpsc::channel();
        let mut addon = info(vec![Capability::Source]);
        addon.pid = Some(123);
        let shared = Arc::new(Shared {
            published: Mutex::new(Published {
                snapshot: Arc::new(AddonSnapshot {
                    revision: 8,
                    error: None,
                    addons: vec![addon],
                }),
                ..Published::default()
            }),
            ..Shared::default()
        });
        (AddonHandle { commands, shared }, receiver)
    }

    fn move_object(handle: &AddonHandle, time: u64) {
        lock(&handle.shared.positions).push(AddonPositions {
            sequence: 0,
            addon_id: "com.example.test".into(),
            source_id: "main".into(),
            time,
            channels: vec![ChannelPosition::new(2, -0.5, 0.8, 0.0)],
        });
    }

    fn next_positions(handle: &AddonHandle, cursor: &mut u64) -> Vec<Arc<AddonPositions>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let messages = handle.positions_since(cursor);
            if !messages.is_empty() {
                return messages;
            }
            assert!(Instant::now() < deadline, "Timed out waiting for positions");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn proxy_delivers_positions_to_independent_readers_without_changing_snapshot() {
        let root = TestDir::new();
        let (primary_handle, _commands) = fake_host();
        let primary = Bridge::start(&root.0, primary_handle.clone()).unwrap();
        let secondary = connect(root.0.clone()).unwrap();
        let handle = secondary.handle();
        let revision = handle.snapshot().revision;
        move_object(&primary_handle, 123_000_000);
        let mut a = 0;
        let first = next_positions(&handle, &mut a);
        let mut b = 0;
        let second = handle.positions_since(&mut b);
        assert_eq!(first, second);
        assert_eq!(first[0].time, 123_000_000);
        assert_eq!(first[0].channels[0].channel, 2);
        assert_eq!(handle.snapshot().revision, revision);
        assert!(handle.positions_since(&mut a).is_empty());
        let mut primary_cursor = 0;
        assert_eq!(primary_handle.positions_since(&mut primary_cursor).len(), 1);
        drop(primary);
        let (restarted_handle, _restarted_commands) = fake_host();
        move_object(&restarted_handle, 456_000_000);
        let _restarted = Bridge::start(&root.0, restarted_handle).unwrap();
        let messages = next_positions(&handle, &mut a);
        assert_eq!(messages.last().unwrap().time, 456_000_000);
    }

    #[test]
    fn proxy_reads_snapshots_forwards_commands_and_does_not_stop_primary() {
        let root = TestDir::new();
        let broken = root.0.join("addons/com.example.broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("addon.json"), b"not json").unwrap();
        let primary = AddonManager::new(root.0.clone(), "test", "en").unwrap();
        let secondary = connect(root.0.clone()).unwrap();
        let handle = secondary.handle();
        // A reason comes through in its parts, so that this window can translate it.
        wait_for(&handle, |snapshot| {
            snapshot
                .addon("com.example.broken")
                .is_some_and(|addon| match &addon.state {
                    AddonState::BrokenPackage(reason) => reason.text().contains("{reason}"),
                    _ => false,
                })
        });
        let refusal = handle
            .set_enabled("com.example.broken", true)
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        assert!(refusal.text().contains("package is broken"), "{refusal}");
        assert!(
            handle
                .install(root.0.join("missing.btaddon"), [0; 32])
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .is_err()
        );
        handle
            .remove("com.example.broken", false)
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        wait_for(&handle, |snapshot| snapshot.addons.is_empty());
        assert!(!broken.exists());
        drop(secondary);
        assert!(remote_snapshot(&root.0, None).is_ok());
        drop(primary);
        assert!(!root.0.join(ENDPOINT_FILE).exists());
        let reason = AddonManager::connect_existing(root.0.clone())
            .err()
            .unwrap();
        assert!(reason.text().contains("cannot be reached"), "{reason}");
    }

    #[test]
    fn proxy_reports_primary_disappearance_and_clears_running_state() {
        let root = TestDir::new();
        let (primary_handle, _commands) = fake_host();
        let primary = Bridge::start(&root.0, primary_handle.clone()).unwrap();
        let secondary = connect(root.0.clone()).unwrap();
        assert_eq!(
            secondary.handle().snapshot().addons[0].state,
            AddonState::Running
        );
        let running_revision = secondary.handle().snapshot().revision;
        drop(primary);
        wait_for(&secondary.handle(), |snapshot| snapshot.error.is_some());
        let offline_revision = secondary.handle().snapshot().revision;
        assert!(offline_revision > running_revision);
        assert!(
            secondary
                .handle()
                .snapshot()
                .addons
                .iter()
                .all(|addon| addon.state == AddonState::Stopped
                    && addon.pid.is_none()
                    && addon.sources.is_empty())
        );
        let _restarted = Bridge::start(&root.0, primary_handle).unwrap();
        wait_for(&secondary.handle(), |snapshot| {
            snapshot.error.is_none() && snapshot.addons[0].state == AddonState::Running
        });
        assert!(secondary.handle().snapshot().revision > offline_revision);
        assert_eq!(secondary.handle().snapshot().addons[0].sources.len(), 1);
    }

    #[test]
    fn proxy_keeps_command_order_while_snapshots_and_callbacks_continue() {
        let root = TestDir::new();
        let (primary_handle, commands) = fake_host();
        let _primary = Bridge::start(&root.0, primary_handle.clone()).unwrap();
        let secondary = connect(root.0.clone()).unwrap();
        let handle = secondary.handle();
        let callbacks = Arc::new(AtomicUsize::new(0));
        let count = callbacks.clone();
        handle.subscribe(Arc::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        }));
        let first = handle.set_enabled("com.example.test", false);
        let second = handle.set_enabled("com.example.test", true);
        let Command::Enabled(_, false, first_reply) =
            commands.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("Expected disable first");
        };
        assert!(commands.recv_timeout(Duration::from_millis(150)).is_err());
        let mut changed = primary_handle.snapshot().as_ref().clone();
        changed.addons[0].sources[0].name = "Updated source".into();
        lock(&primary_handle.shared.published).snapshot = Arc::new(changed);
        wait_for(&handle, |snapshot| {
            snapshot.addons[0].sources[0].name == "Updated source"
        });
        // Callbacks run after the new snapshot is stored and its lock let go, so the
        // snapshot can be seen a moment before any callback has run.
        wait_for(&handle, |_| callbacks.load(Ordering::Relaxed) > 0);
        first_reply.send(Ok(())).unwrap();
        first.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
        let Command::Enabled(_, true, second_reply) =
            commands.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("Expected enable second");
        };
        second_reply.send(Ok(())).unwrap();
        second
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
    }

    #[test]
    fn bridge_rejects_wrong_token_and_internal_protocol_messages() {
        let root = TestDir::new();
        let _primary = AddonManager::new(root.0.clone(), "test", "en").unwrap();
        let endpoint = read_endpoint(&root.0).unwrap();
        let mut wrong = endpoint.clone();
        wrong.token = "0".repeat(64);
        assert!(exchange(&wrong, WireCommand::Snapshot, None).is_err());
        assert!(
            exchange(
                &endpoint,
                WireCommand::Send {
                    id: "com.example.none".into(),
                    message: HostMessage::Quit
                },
                None
            )
            .is_err()
        );
        assert!(exchange(&endpoint, WireCommand::Clips(HostMessage::Quit), None).is_err());
        // The windows of two versions of the app keep apart.
        let mut older = endpoint;
        older.version = 1;
        let older = serde_json::to_vec(&older).unwrap();
        fs::write(root.0.join(ENDPOINT_FILE), older).unwrap();
        let refusal = read_endpoint(&root.0).unwrap_err();
        assert!(refusal.to_string().contains("another version"), "{refusal}");
    }

    #[test]
    fn bridge_rejects_oversized_frames_before_reading_payloads() {
        let root = TestDir::new();
        let _primary = AddonManager::new(root.0.clone(), "test", "en").unwrap();
        let endpoint = read_endpoint(&root.0).unwrap();
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, endpoint.port)).unwrap();
        socket
            .write_all(&((MAX_FRAME + 1) as u32).to_le_bytes())
            .unwrap();
        assert!(
            read_json::<Response>(&mut socket, NETWORK_TIMEOUT, None)
                .unwrap()
                .is_err()
        );
    }
}
