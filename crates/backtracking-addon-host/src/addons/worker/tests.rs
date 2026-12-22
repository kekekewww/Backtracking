use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use backtracking_addon::client::Client;
use backtracking_addon::protocol::{
    ChannelGroup, ChannelPosition, ControlResult, TransportState, decode_addon, encode_host,
};
use serde_json::{Value, json};

use super::super::bridge::Bridge;
use super::super::preferences::SavedAddon;
use super::super::testing::{
    ADDON_SAID, TestDir, child, control_package, info, link, log_lines, test_package,
    write_failing, write_folder,
};
use super::super::{AddonHandle, AddonManager, VersionChange};
use super::*;

const CONTROL_ID: &str = "com.example.control";
const WAIT: Duration = Duration::from_secs(5);

fn worker(root: &Path) -> Worker {
    let host = Host::bind("test", "en").unwrap();
    Worker::new(root.to_owned(), host, Arc::new(Shared::default())).unwrap()
}

/// A handle to read what the worker publishes. Its commands go to the receiver.
fn handle(worker: &Worker) -> (AddonHandle, mpsc::Receiver<Command>) {
    let (commands, receiver) = mpsc::channel();
    let shared = worker.shared.clone();
    (AddonHandle { commands, shared }, receiver)
}

/// Carries out one command that has its answer at once.
fn ask(worker: &mut Worker, command: impl FnOnce(Reply<()>) -> Command) -> Result<()> {
    let (reply, result) = mpsc::channel();
    worker.command(command(reply));
    result.try_recv().unwrap()
}

fn allow_control(worker: &mut Worker, id: &str, allowed: bool) {
    ask(worker, |reply| {
        Command::ControlAllowed(id.into(), allowed, reply)
    })
    .unwrap();
}

/// Waits for the answer to a command that takes a while.
fn answer<T>(reply: AddonReply<T>) -> Result<T> {
    reply.recv_timeout(WAIT).unwrap()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "waited too long for: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn add(worker: &mut Worker, info: AddonInfo, runtime: Option<Runtime>) -> String {
    let id = info.id.clone();
    let mut entry = Entry::new(info);
    entry.runtime = runtime;
    worker.entries.insert(id.clone(), entry);
    id
}

fn runtime(connection: Option<Connection>, run: u64) -> Runtime {
    Runtime {
        process: child(),
        started: Instant::now(),
        connection,
        described: true,
        disconnected_at: None,
        stop: None,
        restart_after_stop: false,
        run,
        control: PendingControls::default(),
        log: None,
    }
}

/// A running add-on with a real connection, whose other side is a client of the SDK.
fn connected(worker: &mut Worker, capabilities: Vec<Capability>) -> (String, Client) {
    let mut info = info(capabilities);
    info.sources.clear();
    let id = info.id.clone();
    let token = random_token().unwrap();
    worker
        .host
        .expect_addon(
            &id,
            &token,
            BTreeMap::new(),
            &info.manifest.as_ref().unwrap().capabilities,
        )
        .unwrap();
    let port = worker.host.port();
    let data = worker.root.clone();
    let client_id = id.clone();
    let client =
        thread::spawn(move || Client::connect(port, &token, data, &client_id, "1", WAIT).unwrap());
    let mut connection = None;
    wait_until("the connection", || {
        for event in worker.host.poll().unwrap() {
            if let HostEvent::Connected(new) = event {
                connection = Some(new);
            }
        }
        connection.is_some()
    });
    worker.runs += 1;
    let runtime = runtime(connection, worker.runs);
    add(worker, info, Some(runtime));
    (id, client.join().unwrap())
}

fn receive(worker: &mut Worker, id: &str, line: &str) {
    worker
        .receive(id, decode_addon(line.as_bytes()).unwrap())
        .unwrap();
}

/// The next message to the add-on, as its JSON.
fn next_message(worker: &mut Worker, client: &mut Client) -> Value {
    let mut message = None;
    wait_until("a message", || {
        worker.poll();
        message = client.try_recv().unwrap();
        message.is_some()
    });
    serde_json::from_slice(&encode_host(&message.unwrap()).unwrap()).unwrap()
}

// Appearance.

fn offer(worker: &mut Worker, id: &str, line: &str) {
    receive(worker, id, line);
    worker.publish();
}

fn themed(worker: &mut Worker, capability: Capability) -> (AddonHandle, String) {
    let id = add(worker, info(vec![capability]), None);
    worker.publish();
    (handle(worker).0, id)
}

#[test]
fn appearance_requires_the_capability() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let (handle, id) = themed(&mut worker, Capability::Source);
    let before = handle.snapshot();
    let initial = handle.try_appearances().unwrap();
    for line in [
        r##"{"type":"appearance","colors":{"waveform":"#67e7b5"}}"##,
        r##"{"type":"appearance","spectrum":[{"color":"#ff8c3c","position":0},{"color":"#6ec8ff","position":1}]}"##,
    ] {
        offer(&mut worker, &id, line);
    }
    assert!(initial.is_empty());
    assert!(Arc::ptr_eq(&initial, &handle.try_appearances().unwrap()));
    assert!(Arc::ptr_eq(&before, &handle.snapshot()));
}

#[test]
fn appearance_publication_replaces_the_offer_without_waking_capture() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let (handle, id) = themed(&mut worker, Capability::Appearance);
    let summary = handle.snapshot();
    let before = handle.try_appearances().unwrap();
    let capture_wakes = Arc::new(AtomicUsize::new(0));
    let wakes = capture_wakes.clone();
    handle.subscribe(Arc::new(move || {
        wakes.fetch_add(1, Ordering::Relaxed);
    }));
    let repaints = Arc::new(AtomicUsize::new(0));
    let count = repaints.clone();
    handle.subscribe_appearances(Arc::new(move || {
        count.fetch_add(1, Ordering::Relaxed);
    }));
    let theme = r##"{"type":"appearance","colors":{"waveform":"#67e7b5","border":"#ffffff80"},"rows":{"LFE":"#ff8800"}}"##;
    offer(&mut worker, &id, theme);
    let look = handle.try_appearances().unwrap();
    assert!(!Arc::ptr_eq(&before, &look));
    assert_eq!(look[&id].colors["waveform"], [103, 231, 181, 255]);
    assert_eq!(look[&id].colors["border"], [255, 255, 255, 128]);
    assert_eq!(look[&id].rows["LFE"], [255, 136, 0, 255]);
    assert_eq!(repaints.load(Ordering::Relaxed), 1);

    offer(&mut worker, &id, theme);
    offer(&mut worker, &id, r#"{"type":"appearance","rows":null}"#);
    assert!(Arc::ptr_eq(&look, &handle.try_appearances().unwrap()));
    assert_eq!(repaints.load(Ordering::Relaxed), 1);

    let border = r#"{"type":"appearance","numbers":{"border_width":9}}"#;
    offer(&mut worker, &id, border);
    let replaced = handle.try_appearances().unwrap();
    assert!(!Arc::ptr_eq(&replaced, &look));
    assert!(replaced[&id].colors.is_empty());
    assert!(replaced[&id].rows.is_empty());
    assert_eq!(replaced[&id].numbers["border_width"], 8.0);

    // A gradient alone is an offer; the next offer without one clears it.
    let gradient = r##"{"type":"appearance","spectrum":[{"color":"#ff8c3c","position":0},{"color":"#6ec8ff80","position":1}]}"##;
    offer(&mut worker, &id, gradient);
    let spectrum = &handle.try_appearances().unwrap()[&id].spectrum;
    assert_eq!(spectrum.len(), 2);
    assert_eq!(spectrum[1].color, [110, 200, 255, 128]);
    assert_eq!(spectrum[1].position, 1.0);
    offer(&mut worker, &id, border);
    assert!(handle.try_appearances().unwrap()[&id].spectrum.is_empty());

    offer(&mut worker, &id, r#"{"type":"appearance"}"#);
    assert!(handle.try_appearances().unwrap().is_empty());
    assert!(Arc::ptr_eq(&summary, &handle.snapshot()));
    assert_eq!(repaints.load(Ordering::Relaxed), 5);
    assert_eq!(capture_wakes.load(Ordering::Relaxed), 0);
    assert!(!dir.0.join(preferences::FILE).exists());
}

#[test]
fn stopped_disabled_and_failed_addons_clear_their_appearance() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let (handle, id) = themed(&mut worker, Capability::Appearance);
    let theme = r##"{"type":"appearance","colors":{"waveform":"#67e7b5"}}"##;

    for state in [
        AddonState::Stopped,
        AddonState::Failed(Error::new("failed")),
    ] {
        worker.entries.get_mut(&id).unwrap().info.state = AddonState::Running;
        offer(&mut worker, &id, theme);
        assert!(handle.try_appearances().unwrap().contains_key(&id));
        worker.stop(&id, state.clone());
        worker.publish();
        assert_eq!(handle.snapshot().addons[0].state, state);
        assert!(handle.try_appearances().unwrap().is_empty());
        offer(&mut worker, &id, theme);
        assert!(handle.try_appearances().unwrap().is_empty());
    }

    worker.entries.get_mut(&id).unwrap().info.state = AddonState::Running;
    offer(&mut worker, &id, theme);
    ask(&mut worker, |reply| {
        Command::Enabled(id.clone(), false, reply)
    })
    .unwrap();
    worker.publish();
    assert!(!handle.snapshot().addons[0].enabled);
    assert!(handle.try_appearances().unwrap().is_empty());
    let saved = fs::read_to_string(dir.0.join(preferences::FILE)).unwrap();
    assert!(!saved.contains("appearance") && !saved.contains("waveform"));
}

#[test]
fn bridge_delivers_appearance_changes_and_clears_them_when_primary_disappears() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let (handle, id) = themed(&mut worker, Capability::Appearance);
    offer(
        &mut worker,
        &id,
        r##"{"type":"appearance","colors":{"border":"#ffffff80"}}"##,
    );
    let primary = Bridge::start(&dir.0, handle).unwrap();
    let secondary = AddonManager::connect_existing(dir.0.clone()).unwrap();
    let proxy = secondary.handle();
    let (summary, initial) = proxy.published();
    assert_eq!(initial[&id].colors["border"], [255, 255, 255, 128]);

    // Secondary windows take the gradient as well.
    offer(
        &mut worker,
        &id,
        r##"{"type":"appearance","colors":{"border":"#a1b2c3d4"},"spectrum":[{"color":"#ff8c3c","position":0},{"color":"#f0dc5a","position":0.45},{"color":"#6ec8ff","position":1}]}"##,
    );
    wait_until("the new appearance", || {
        !Arc::ptr_eq(&proxy.published().1, &initial)
    });
    let changed = proxy.published().1;
    assert_eq!(changed[&id].colors["border"], [161, 178, 195, 212]);
    let stops: Vec<_> = changed[&id]
        .spectrum
        .iter()
        .map(|stop| (stop.color, stop.position))
        .collect();
    assert_eq!(
        stops,
        [
            ([255, 140, 60, 255], 0.0),
            ([240, 220, 90, 255], 0.45),
            ([110, 200, 255, 255], 1.0)
        ]
    );
    assert!(Arc::ptr_eq(&summary, &proxy.snapshot()));

    drop(primary);
    wait_until("the end of the first window", || {
        proxy.snapshot().error.is_some()
    });
    assert!(proxy.published().1.is_empty());
}

// Positions.

fn positions(channel: ChannelPosition) -> AddonMessage {
    AddonMessage::Positions {
        source: "main".into(),
        time: backtracking_core::capture_clock_ns(),
        channels: vec![channel],
    }
}

fn accepted(worker: &Worker, cursor: &mut u64) -> Vec<Arc<AddonPositions>> {
    lock(&worker.shared.positions).since(cursor)
}

#[test]
fn positions_ignore_unknown_sources_and_invalid_entries_without_changing_addon_state() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let mut info = info(vec![Capability::Source]);
    info.sources[0].groups.as_mut().unwrap().push(ChannelGroup {
        id: "objects".into(),
        label: "Objects".into(),
        channels: vec!["Object 1".into(), "Object 2".into()],
        positioned: true,
    });
    let id = add(&mut worker, info, None);
    for source in ["unknown", "main"] {
        let mut invalid = ChannelPosition::new(3, f64::NAN, 0.0, 0.0);
        invalid.gain = Some(f64::INFINITY);
        let mut clamped = ChannelPosition::new(2, -5.0, 4.0, 2.0);
        clamped.size = Some(5.0);
        let message = AddonMessage::Positions {
            source: source.into(),
            time: backtracking_core::capture_clock_ns(),
            channels: vec![
                ChannelPosition::new(0, 0.0, 0.0, 0.0),
                invalid,
                ChannelPosition::new(63, 0.0, 0.0, 0.0),
                clamped,
            ],
        };
        worker.receive(&id, message).unwrap();
    }
    let positions = accepted(&worker, &mut 0);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].channels.len(), 1);
    let channel = &positions[0].channels[0];
    assert_eq!(
        (
            channel.channel,
            channel.x,
            channel.y,
            channel.z,
            channel.size
        ),
        (2, -1.0, 1.0, 1.0, Some(1.0))
    );
    assert_eq!(worker.entries[&id].info.state, AddonState::Running);
    assert_eq!(lock(&worker.shared.published).snapshot.revision, 0);
}

#[test]
fn positions_require_capability_and_flood_is_thinned_without_stopping_addon() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let mut info = info(vec![Capability::Source]);
    info.sources[0].groups.as_mut().unwrap()[0].positioned = true;
    let id = add(&mut worker, info, None);
    let front = || positions(ChannelPosition::new(0, 0.0, 1.0, 0.0));
    for _ in 0..60 {
        worker.receive(&id, front()).unwrap();
    }
    let mut cursor = 0;
    assert_eq!(accepted(&worker, &mut cursor).len(), 50);
    let info = &mut worker.entries.get_mut(&id).unwrap().info;
    info.manifest.as_mut().unwrap().capabilities.clear();
    worker.receive(&id, front()).unwrap();
    assert!(accepted(&worker, &mut cursor).is_empty());
    assert_eq!(worker.entries[&id].info.state, AddonState::Running);
}

#[test]
fn positions_receive_cost_for_sixteen_objects() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let mut info = info(vec![Capability::Source]);
    let group = &mut info.sources[0].groups.as_mut().unwrap()[0];
    group.channels = (1..=16).map(|object| format!("Object {object}")).collect();
    group.positioned = true;
    let id = add(&mut worker, info, None);
    let mut elapsed = Duration::ZERO;
    for _ in 0..200 {
        // Reset between batches outside the measurement so every measured
        // state goes through the accepted-message path, not flood thinning.
        worker.entries.get_mut(&id).unwrap().position_filter.clear();
        for _ in 0..50 {
            let message = AddonMessage::Positions {
                source: "main".into(),
                time: backtracking_core::capture_clock_ns(),
                channels: (0..16)
                    .map(|channel| ChannelPosition::new(channel, 0.5, 0.5, 0.0))
                    .collect(),
            };
            let started = Instant::now();
            worker.receive(&id, message).unwrap();
            elapsed += started.elapsed();
        }
    }
    let journal = lock(&worker.shared.positions);
    println!(
        "positions manager receive: 10000 accepted messages, 16 objects; {:.3} us/message; journal {} accounted bytes",
        elapsed.as_secs_f64() * 1_000_000.0 / 10_000.0,
        journal.bytes
    );
    assert_eq!(journal.sequence, 10_000);
}

// Messages and processes.

#[test]
fn allowed_messages_sanitize_controls_and_ignore_unoffered_transport() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let id = add(&mut worker, info(vec![Capability::Source]), None);
    let message = AddonMessage::Message {
        level: MessageLevel::Error,
        text: "Cannot open\nfile\t\u{7f}".into(),
    };
    worker.receive(&id, message).unwrap();
    let notice = worker.entries[&id].info.message.as_ref().unwrap();
    assert_eq!(notice.text, "Cannot open file  ");
    worker.entries.get_mut(&id).unwrap().info.sources[0].transport = None;
    for source in ["main", "unknown"] {
        let message = AddonMessage::Transport {
            source: source.into(),
            state: TransportState::Playing,
            position: 1.0,
            duration: Some(60.0),
        };
        worker.receive(&id, message).unwrap();
    }
    assert!(worker.entries[&id].info.sources[0].transport.is_none());
    assert_eq!(worker.entries[&id].info.state, AddonState::Running);
}

#[test]
fn an_addon_that_ended_shows_only_its_errors() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let id = info(Vec::new()).id;
    for (level, stays) in [
        (MessageLevel::Info, false),
        (MessageLevel::Warning, false),
        (MessageLevel::Error, true),
    ] {
        let notice = Some(AddonNotice {
            level,
            text: "Token: 1234".into(),
        });
        // The user switched it off.
        add(&mut worker, info(Vec::new()), None);
        worker.entries.get_mut(&id).unwrap().info.message = notice.clone();
        worker.stop(&id, AddonState::Stopped);
        assert_eq!(worker.entries[&id].info.message.is_some(), stays);

        // It ended for the third time, and nothing but its own words tells why.
        let mut run = runtime(None, 1);
        run.process.terminate().unwrap();
        add(&mut worker, info(Vec::new()), Some(run));
        let entry = worker.entries.get_mut(&id).unwrap();
        entry.info.message = notice;
        entry.restarts.exits.extend([Instant::now(); 2]);
        worker.poll();
        let shown = &worker.entries[&id].info;
        assert_eq!(shown.message.is_some(), stays);
        let AddonState::Failed(reason) = &shown.state else {
            panic!("{:?}", shown.state);
        };
        assert!(reason.to_string().contains("ended 3 times"), "{reason}");
    }
}

#[test]
fn the_worker_rests_while_no_addon_runs() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let id = add(&mut worker, info(Vec::new()), None);
    assert_eq!(worker.pause(), IDLE_INTERVAL);
    worker.entries.get_mut(&id).unwrap().runtime = Some(runtime(None, 1));
    assert_eq!(worker.pause(), POLL_INTERVAL);
}

#[test]
fn successful_listener_poll_clears_only_the_listener_error() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let (handle, _commands) = handle(&worker);
    let shown = |worker: &Worker| {
        worker.publish();
        handle.snapshot().error.clone()
    };
    let other = preferences::cannot_save("the disk is full");
    worker.error = Some(other.clone());
    worker.listener_error = Some(cannot_listen("injected failure"));
    assert_eq!(shown(&worker), worker.listener_error);
    worker.poll();
    assert_eq!(shown(&worker), Some(other));
}

#[test]
fn shutdown_releases_process_after_one_failed_termination() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let mut run = runtime(None, 1);
    run.process.fail_termination = true;
    run.stop = Some((Instant::now(), AddonState::Stopped));
    let id = add(&mut worker, info(Vec::new()), Some(run));
    worker.shutting_down = true;
    worker.poll();
    assert!(worker.entries[&id].runtime.is_none());
    let error = worker.error.as_ref().unwrap().to_string();
    assert!(
        error.contains("Test cannot be stopped") && error.contains("Injected termination failure"),
        "{error}"
    );
}

#[test]
fn restart_stops_on_third_exit_in_rolling_sixty_seconds() {
    let now = Instant::now();
    let mut policy = RestartPolicy::default();
    assert!(policy.exited(now));
    assert!(policy.exited(now + Duration::from_secs(20)));
    assert!(!policy.exited(now + Duration::from_secs(60)));
    assert!(!policy.exited(now + Duration::from_secs(61)));
    assert!(policy.exited(now + Duration::from_secs(122)));
}

#[test]
fn hello_deadline_uses_process_launch_and_accepts_only_before_ten_seconds() {
    let now = Instant::now();
    let tick = Duration::from_nanos(1);
    assert!(!hello_expired(now, now + HELLO_TIMEOUT - tick, false));
    assert!(hello_expired(now, now + HELLO_TIMEOUT, false));
    assert!(hello_expired(now, now + 3 * HELLO_TIMEOUT, false));
    assert!(!hello_expired(now, now + HELLO_TIMEOUT, true));
}

#[test]
fn an_addon_that_is_late_with_its_hello_gets_two_more_starts() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    for (earlier, again, then) in [
        (0, true, AddonState::Stopped),
        (1, true, AddonState::Stopped),
        (2, false, AddonState::NotResponding),
    ] {
        let mut run = runtime(None, 1);
        run.started = Instant::now().checked_sub(HELLO_TIMEOUT).unwrap();
        run.log = Some(Log::open(&dir.0, "com.example.test", true).unwrap());
        let id = add(&mut worker, info(Vec::new()), Some(run));
        let entry = worker.entries.get_mut(&id).unwrap();
        entry.restarts.exits.extend(vec![Instant::now(); earlier]);
        worker.poll();
        let entry = &worker.entries[&id];
        assert_eq!(entry.info.state, AddonState::Stopping);
        let run = entry.runtime.as_ref().unwrap();
        assert_eq!(run.restart_after_stop, again);
        assert_eq!(run.stop.as_ref().unwrap().1, then);
        assert_eq!(
            log_lines(Path::new(entry.info.log.as_ref().unwrap())),
            ["--- It did not connect and send hello within 10 seconds"]
        );
    }
}

#[test]
fn a_new_language_reaches_running_addons_and_those_that_connect_later() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let (_, mut client) = connected(&mut worker, Vec::new());
    assert_eq!(client.language(), "en");
    worker.command(Command::Language("zh-Hant".into()));
    assert_eq!(
        next_message(&mut worker, &mut client),
        json!({"type": "language", "language": "zh-Hant"})
    );
    assert_eq!(client.language(), "zh-Hant");
    let (_, client) = connected(&mut worker, Vec::new());
    assert_eq!(client.language(), "zh-Hant");
}

// The log.

#[test]
fn a_failing_addon_leaves_a_log_until_it_is_removed() {
    let dir = TestDir::new();
    let id = "com.example.test";
    write_failing(&dir.0, id);
    let manager = started(&dir);
    let handle = manager.handle();
    wait_until("the add-on", || handle.snapshot().addon(id).is_some());
    let info = || handle.snapshot().addon(id).unwrap().clone();
    assert_eq!(info().log, None);
    answer(handle.set_enabled(id, true)).unwrap();
    wait_until("the third exit", || {
        matches!(info().state, AddonState::Failed(_))
    });
    let path = PathBuf::from(info().log.unwrap());
    let lines = log_lines(&path);
    let count = |start: &str| lines.iter().filter(|line| line.starts_with(start)).count();
    for line in [
        "--- Started Test 1, process ",
        ADDON_SAID[0],
        ADDON_SAID[1],
        "--- Ended with exit code 7",
    ] {
        assert_eq!(count(line), 3, "{line}: {lines:#?}");
    }
    answer(handle.remove(id, false)).unwrap();
    assert!(!path.exists());
}

#[test]
fn a_log_says_why_the_host_ended_an_addon() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let (id, mut client) = connected(&mut worker, Vec::new());
    let entry = worker.entries.get_mut(&id).unwrap();
    entry.runtime.as_mut().unwrap().log = Some(Log::open(&dir.0, &id, true).unwrap());
    let hello =
        br#"{"type":"hello","contract":1,"token":"a","id":"com.example.test","version":"1"}"#;
    client.send(&decode_addon(hello).unwrap()).unwrap();
    wait_until("the log", || {
        worker.poll();
        worker.entries[&id].info.log.is_some()
    });
    let path = worker.entries[&id].info.log.as_ref().unwrap();
    let lines = log_lines(Path::new(path));
    assert_eq!(
        lines[0],
        "--- It sent an invalid message (hello may only be sent once)"
    );
}

#[test]
fn a_refused_connection_is_in_the_log_of_the_addon_that_waits() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let mut waiting = |id: &str| {
        let mut info = info(Vec::new());
        info.id = id.into();
        let mut run = runtime(None, 1);
        run.log = Some(Log::open(&dir.0, id, true).unwrap());
        add(&mut worker, info, Some(run))
    };
    let (id, other) = (waiting("com.example.test"), waiting("com.example.other"));
    let token = random_token().unwrap();
    worker
        .host
        .expect_addon(&id, &token, BTreeMap::new(), &[])
        .unwrap();
    let (port, data, client_id) = (worker.host.port(), dir.0.clone(), id.clone());
    let client = thread::spawn(move || {
        Client::connect(port, "another", data, &client_id, "1", WAIT)
            .err()
            .unwrap()
    });
    wait_until("the refusal", || {
        worker.poll();
        client.is_finished()
    });
    client.join().unwrap();
    let path = worker.entries[&id].info.log.as_ref().unwrap();
    let lines = log_lines(Path::new(path));
    assert!(
        matches!(&lines[..], [line] if line.starts_with("--- Refused a connection: ")),
        "{lines:?}"
    );
    assert_eq!(worker.entries[&other].info.log, None);
    // One that does not say which add-on it is can come from each that waits.
    worker.refused(None, "no hello");
    let path = worker.entries[&other].info.log.as_ref().unwrap();
    assert_eq!(
        log_lines(Path::new(path)),
        ["--- Refused a connection: no hello"]
    );
}

// Control of Backtracking.

fn send_control(worker: &mut Worker, id: &str, line: &str) {
    receive(worker, id, line);
    // The add-on is never stopped for a control request, good or bad.
    assert_eq!(worker.entries[id].info.state, AddonState::Running);
}

#[test]
fn control_requests_are_refused_until_allowed_then_queued_and_answered_once() {
    let dir = TestDir::new();
    let mut worker = worker(&dir.0);
    let (handle, _commands) = handle(&worker);
    let wakes = Arc::new(AtomicUsize::new(0));
    let count = wakes.clone();
    handle.subscribe_control(Arc::new(move || {
        count.fetch_add(1, Ordering::Relaxed);
    }));
    let refusal = |worker: &mut Worker, client: &mut Client, code: &str| {
        let reply = next_message(worker, client);
        assert_eq!(reply["type"], "control_reply");
        assert_eq!(reply["error"]["code"], code);
        reply["id"].clone()
    };

    // Without the capability every request gets not_declared.
    let (undeclared, mut client) = connected(&mut worker, Vec::new());
    let get_state = r#"{"type":"control","id":"1","command":"get_state"}"#;
    send_control(&mut worker, &undeclared, get_state);
    assert_eq!(refusal(&mut worker, &mut client, "not_declared"), "1");
    worker.entries.clear();

    let (id, mut client) = connected(&mut worker, vec![Capability::Control]);
    // Off by default: refused, and the page can say it asked.
    let pause = r#"{"type":"control","id":"a","command":"pause_capture"}"#;
    send_control(&mut worker, &id, pause);
    refusal(&mut worker, &mut client, "not_allowed");
    assert!(worker.entries[&id].info.control_asked);
    assert!(handle.take_control_calls().is_empty());

    allow_control(&mut worker, &id, true);
    // Whoever switched it on can read it at once.
    assert!(handle.snapshot().addon(&id).unwrap().control_allowed);
    assert!(!worker.entries[&id].info.control_asked);
    assert_eq!(
        next_message(&mut worker, &mut client),
        json!({"type":"control_access","allowed":true})
    );
    let saved = fs::read_to_string(dir.0.join(preferences::FILE)).unwrap();
    assert!(saved.contains("\"control\": true"), "{saved}");

    // A bad request is answered from what the SDK read, not queued.
    let unknown = r#"{"type":"control","id":"b","command":"open_options"}"#;
    send_control(&mut worker, &id, unknown);
    refusal(&mut worker, &mut client, "unknown_command");

    let select = r#"{"type":"control","id":"c","command":"select","from_seconds_ago":2}"#;
    send_control(&mut worker, &id, select);
    let again = r#"{"type":"control","id":"c","command":"get_state"}"#;
    send_control(&mut worker, &id, again);
    refusal(&mut worker, &mut client, "duplicate_id");
    let calls = handle.take_control_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].addon_name, "Test");
    assert_eq!(
        calls[0].command,
        ControlCommand::Select {
            from_seconds_ago: Some(2.0),
            to_seconds_ago: None,
            start_frame: None,
            end_frame: None,
        }
    );
    assert_eq!(wakes.load(Ordering::Relaxed), 1);

    // The main window's reply reaches the add-on once; a second one is dropped.
    let reply_to = |worker: &mut Worker, call: &ControlCall, result: &ControlResult| {
        worker.command(Command::ControlReply {
            addon_id: call.addon_id.clone(),
            run: call.run,
            reply: ControlReply::success(call.request_id.clone(), result),
        });
    };
    for _ in 0..2 {
        reply_to(&mut worker, &calls[0], &ControlResult::default());
    }
    let reply = next_message(&mut worker, &mut client);
    assert_eq!(reply["id"], "c");
    assert!(reply["result"]["state"].is_object());
    let waiting = |worker: &Worker| worker.entries[&id].runtime.as_ref().unwrap().control.len();
    assert_eq!(waiting(&worker), 0);

    // An answer longer than a line may be is replaced by one that says so.
    let save = r#"{"type":"control","id":"long","command":"save"}"#;
    send_control(&mut worker, &id, save);
    let long = ControlResult {
        folder: Some("x".repeat(70_000)),
        ..ControlResult::default()
    };
    let call = handle.take_control_calls().remove(0);
    reply_to(&mut worker, &call, &long);
    assert_eq!(refusal(&mut worker, &mut client, "failed"), "long");

    // At most eight wait at once.
    for index in 0..=MAX_CONTROL_IN_FLIGHT {
        let request = format!(r#"{{"type":"control","id":"f{index}","command":"get_state"}}"#);
        send_control(&mut worker, &id, &request);
    }
    let last = format!("f{MAX_CONTROL_IN_FLIGHT}");
    assert_eq!(
        refusal(&mut worker, &mut client, "too_many_requests"),
        last.as_str()
    );

    // Unanswered requests time out with an error.
    let entry = worker.entries.get_mut(&id).unwrap();
    let control = &mut entry.runtime.as_mut().unwrap().control;
    control.expire_first_at(Instant::now());
    refusal(&mut worker, &mut client, "timeout");

    // Revoking refuses what is still waiting and empties the queue.
    allow_control(&mut worker, &id, false);
    for _ in 0..MAX_CONTROL_IN_FLIGHT - 1 {
        refusal(&mut worker, &mut client, "not_allowed");
    }
    assert_eq!(
        next_message(&mut worker, &mut client),
        json!({"type":"control_access","allowed":false})
    );
    assert!(handle.take_control_calls().is_empty());
    assert!(!worker.entries[&id].info.control_allowed);
    let revoked = r#"{"type":"control","id":"revoked","command":"get_state"}"#;
    send_control(&mut worker, &id, revoked);
    refusal(&mut worker, &mut client, "not_allowed");
    assert!(worker.entries[&id].info.control_asked);
    assert!(handle.take_control_calls().is_empty());
}

fn reviewed_install(handle: &AddonHandle, path: &Path) -> PackageInfo {
    let review = answer(handle.inspect(path.to_owned())).unwrap();
    answer(handle.install(path.to_owned(), review.identity)).unwrap()
}

fn wait_for_grant(manager: &AddonManager, wanted: Option<bool>) {
    let handle = manager.handle();
    wait_until("the permission", || {
        let snapshot = handle.snapshot();
        let addon = snapshot.addon(CONTROL_ID);
        addon.map(|addon| addon.control_allowed) == wanted
    });
}

fn started(dir: &TestDir) -> AddonManager {
    AddonManager::new(dir.0.clone(), "test", "en").unwrap()
}

#[test]
fn an_update_keeps_the_permission_to_control_and_a_removal_ends_it() {
    let dir = TestDir::new();
    let original = control_package(&dir.0, "1.0");
    let update = control_package(&dir.0, "2.0");
    let manager = started(&dir);
    let handle = manager.handle();
    reviewed_install(&handle, &original);
    wait_for_grant(&manager, Some(false));
    answer(handle.set_control_allowed(CONTROL_ID, true)).unwrap();
    assert_eq!(reviewed_install(&handle, &update).manifest.version, "2.0");
    wait_for_grant(&manager, Some(true));
    drop(manager);
    let manager = started(&dir);
    wait_for_grant(&manager, Some(true));
    answer(manager.handle().remove(CONTROL_ID, false)).unwrap();
    wait_for_grant(&manager, None);
    drop(manager);
    // The SDK installs it without asking the host.
    package::install(&original, dir.0.join("addons")).unwrap();
    wait_for_grant(&started(&dir), Some(false));
}

/// A crash between the two must not leave the permission to whatever gets the id next.
#[test]
fn removal_withdraws_the_permission_before_it_touches_the_package() {
    let dir = TestDir::new();
    let addons = dir.0.join("addons");
    package::install(control_package(&dir.0, "1.0"), &addons).unwrap();
    let mut actor = worker(&dir.0);
    allow_control(&mut actor, CONTROL_ID, true);
    // Without that on disk, nothing is removed.
    actor.save_preferences = |_, _| Err(Error::new("injected write failure"));
    let remove = |reply| Command::Remove(CONTROL_ID.into(), true, reply);
    let failure = ask(&mut actor, remove).unwrap_err();
    assert_eq!(failure.text(), "injected write failure");
    assert!(actor.operations.is_empty());
    assert!(actor.entries[CONTROL_ID].info.control_allowed);
    assert!(preferences::read(&dir.0).unwrap().addons[CONTROL_ID].control);
    assert!(addons.join(CONTROL_ID).is_dir());
    drop(actor);

    // Stop at the boundary between durable revocation and the filesystem job.
    let mut actor = worker(&dir.0);
    assert!(actor.entries[CONTROL_ID].info.control_allowed);
    let (reply, _result) = mpsc::channel();
    actor.command(remove(reply));
    assert_eq!(actor.operations.len(), 1);
    assert!(!actor.entries[CONTROL_ID].info.control_allowed);
    assert!(!preferences::read(&dir.0).unwrap().addons[CONTROL_ID].control);
    assert!(addons.join(CONTROL_ID).is_dir());
    drop(actor);

    let manager = started(&dir);
    wait_for_grant(&manager, Some(false));
    answer(manager.handle().remove(CONTROL_ID, true)).unwrap();
    assert!(!addons.join(CONTROL_ID).exists());
    assert_eq!(preferences::read(&dir.0).unwrap(), SavedState::default());
}

#[test]
fn preferences_that_cannot_be_read_do_not_keep_an_addon_from_being_removed() {
    let dir = TestDir::new();
    let path = control_package(&dir.0, "1.0");
    package::install(path, dir.0.join("addons")).unwrap();
    fs::write(dir.0.join(preferences::FILE), "not json").unwrap();
    let manager = started(&dir);
    let handle = manager.handle();
    wait_for_grant(&manager, Some(false));
    let reason = handle.snapshot().error.clone().unwrap();
    assert!(reason.text().contains("every add-on is off"), "{reason}");
    answer(handle.remove(CONTROL_ID, false)).unwrap();
    wait_for_grant(&manager, None);
    // The new preferences do not take the place of what the user may still want to rescue.
    let kept = fs::read_dir(&dir.0)
        .unwrap()
        .any(|entry| fs::read(entry.unwrap().path()).is_ok_and(|contents| contents == b"not json"));
    assert!(kept);
}

#[test]
fn a_failure_to_forget_a_removed_addon_cannot_restore_its_permission() {
    let dir = TestDir::new();
    let path = control_package(&dir.0, "1.0");
    package::install(&path, dir.0.join("addons")).unwrap();
    let mut actor = worker(&dir.0);
    allow_control(&mut actor, CONTROL_ID, true);
    // Allow the revocation write, then fail the preference record deletion.
    actor.save_preferences = |root, state| {
        if state.addons.contains_key(CONTROL_ID) {
            preferences::write(root, state)
        } else {
            Err(Error::new("injected final write failure"))
        }
    };
    let (handle, commands) = handle(&actor);
    let thread = thread::spawn(move || actor.run(commands));
    let failure = answer(handle.remove(CONTROL_ID, true)).unwrap_err();
    assert_eq!(failure.text(), "injected final write failure");
    assert!(!dir.0.join("addons").join(CONTROL_ID).exists());
    assert!(!preferences::read(&dir.0).unwrap().addons[CONTROL_ID].control);
    drop(handle);
    thread.join().unwrap();
    let manager = started(&dir);
    reviewed_install(&manager.handle(), &path);
    wait_for_grant(&manager, Some(false));
}

/// The user deleted the folder by hand, for example, and the preferences stayed.
#[test]
fn a_fresh_install_does_not_inherit_the_permission_of_a_deleted_folder() {
    let dir = TestDir::new();
    let settings = BTreeMap::from([("keep".into(), json!(3))]);
    preferences::write(&dir.0, &saved(CONTROL_ID, &settings)).unwrap();
    let path = control_package(&dir.0, "1.0");
    let manager = started(&dir);
    reviewed_install(&manager.handle(), &path);
    wait_for_grant(&manager, Some(false));
    let kept = &preferences::read(&dir.0).unwrap().addons[CONTROL_ID];
    assert!(!kept.control);
    assert_eq!(kept.settings, settings);
}

/// Preferences of an add-on that may control Backtracking.
fn saved(id: &str, settings: &BTreeMap<String, Value>) -> SavedState {
    let addon = SavedAddon {
        control: true,
        settings: settings.clone(),
        ..SavedAddon::default()
    };
    SavedState {
        addons: BTreeMap::from([(id.into(), addon)]),
    }
}

// Start and end of the host.

#[test]
fn close_releases_caller_while_unfinished_file_work_keeps_the_lease() {
    let dir = TestDir::new();
    let mut actor = worker(&dir.0);
    let (handle, commands) = handle(&actor);
    let bridge = Bridge::start(&dir.0, handle.clone()).unwrap();
    let (finish, result) = mpsc::channel();
    let (reply, completed) = mpsc::channel();
    actor.inspections.push(PendingInspection { result, reply });
    let mut manager = AddonManager {
        handle,
        worker: Some(thread::spawn(move || actor.run(commands))),
        bridge: Some(bridge),
    };
    let (closed, when_closed) = mpsc::channel();
    let closer = thread::spawn(move || {
        let now = Instant::now();
        manager.close(now, now + Duration::from_millis(20));
        let _ = closed.send(());
    });
    when_closed.recv_timeout(Duration::from_secs(1)).unwrap();
    closer.join().unwrap();
    assert!(PrimaryLease::acquire(&dir.0).is_err());
    finish.send(Err(Error::new("cancelled"))).unwrap();
    assert_eq!(answer(completed).unwrap_err().text(), "cancelled");
    wait_until("the lease", || PrimaryLease::acquire(&dir.0).is_ok());
}

#[test]
fn detached_package_task_keeps_primary_ownership_until_it_finishes() {
    let dir = TestDir::new();
    let worker = worker(&dir.0);
    let (release, released) = mpsc::channel();
    let result = worker.spawn("ownership test", move || {
        released.recv().unwrap();
        Ok(())
    });
    drop(worker);
    assert!(PrimaryLease::acquire(&dir.0).is_err());
    release.send(()).unwrap();
    answer(result).unwrap();
    wait_until("the lease", || PrimaryLease::acquire(&dir.0).is_ok());
}

#[test]
fn primary_startup_cleans_stale_files_but_a_second_manager_cannot_clean() {
    let dir = TestDir::new();
    fs::create_dir(dir.0.join("addons")).unwrap();
    let lock = dir.0.join("addons/.com.example.test.lock");
    let private = dir.0.join(format!(".install-{}.btaddon", "a".repeat(64)));
    fs::write(&lock, b"stale").unwrap();
    fs::write(&private, b"stale").unwrap();
    let manager = started(&dir);
    assert!(!lock.exists() && !private.exists());
    let stage = dir.0.join("addons/.com.example.test.install-1-1");
    fs::create_dir(&stage).unwrap();
    let refusal = AddonManager::new(dir.0.clone(), "test", "en")
        .err()
        .unwrap();
    assert!(refusal.text().contains("Another Backtracking"), "{refusal}");
    assert!(stage.exists());
    drop(manager);
}

// Packages.

/// Runs `check` with the first window's handle and with that of a second window.
fn in_both_windows(check: impl Fn(&TestDir, AddonHandle)) {
    for second in [false, true] {
        let dir = TestDir::new();
        let manager = started(&dir);
        let proxy = second.then(|| AddonManager::connect_existing(dir.0.clone()).unwrap());
        check(&dir, proxy.as_ref().unwrap_or(&manager).handle());
        let private_copy = fs::read_dir(&dir.0).unwrap().any(|entry| {
            let name = entry.unwrap().file_name();
            name.to_string_lossy().starts_with(".install-")
        });
        assert!(!private_copy);
    }
}

#[test]
fn install_refuses_replacement_after_review_even_with_the_same_manifest() {
    in_both_windows(|dir, handle| {
        let id = "com.example.original";
        let original = test_package(&dir.0, id, "original");
        write_folder(&dir.0.join("replacement"), id, "1");
        fs::write(dir.0.join("replacement/test.exe"), "changed program").unwrap();
        let review = answer(handle.inspect(original.clone())).unwrap();
        fs::remove_file(&original).unwrap();
        package::pack(dir.0.join("replacement"), &original).unwrap();
        let refusal = answer(handle.install(original, review.identity)).unwrap_err();
        assert!(refusal.text().contains("changed after it was checked"));
        assert!(!dir.0.join("addons").join(id).exists());
    });
}

#[test]
fn reviewed_package_installs_and_cancelled_reviews_leave_no_private_copies() {
    in_both_windows(|dir, handle| {
        let id = "com.example.original";
        let original = test_package(&dir.0, id, "original");
        let change = || answer(handle.inspect(original.clone())).unwrap().change;
        for _ in 0..3 {
            assert_eq!(change(), None);
        }
        assert_eq!(reviewed_install(&handle, &original).manifest.id, id);
        assert_eq!(change(), Some(VersionChange::Same));
        let program = dir.0.join("addons").join(id).join("test.exe");
        assert_eq!(fs::read_to_string(program).unwrap(), "1");
    });
}

#[test]
fn failed_data_removal_does_not_leave_a_removed_program_listed_as_installed() {
    let dir = TestDir::new();
    let id = "com.example.test";
    let path = test_package(&dir.0, id, "package");
    package::install(path, dir.0.join("addons")).unwrap();
    fs::create_dir(dir.0.join("addon-data")).unwrap();
    // A malformed data target produces a real removal failure after the
    // program folder has been removed successfully.
    let data = dir.0.join("addon-data").join(id);
    fs::write(&data, b"not a folder").unwrap();
    let settings = BTreeMap::from([("gain".into(), json!(2))]);
    preferences::write(&dir.0, &saved(id, &settings)).unwrap();
    let manager = started(&dir);
    let handle = manager.handle();
    let failure = answer(handle.remove(id, true)).unwrap_err();
    assert!(
        failure.text().contains("The add-on is removed"),
        "{failure}"
    );
    wait_until("the removal", || handle.snapshot().addon(id).is_none());
    let retained = &preferences::read(&dir.0).unwrap().addons[id];
    assert_eq!(retained.settings, settings);
    assert!(!retained.enabled && !retained.control);
    assert!(!dir.0.join("addons").join(id).exists() && data.exists());
}

#[test]
fn a_removal_that_failed_half_way_can_be_tried_again() {
    let dir = TestDir::new();
    let id = "com.example.test";
    let addons = dir.0.join("addons");
    let target = addons.join(id);
    let backup = addons.join(format!(".{id}.backup-1-2"));
    write_folder(&backup, id, "1");
    fs::create_dir(&target).unwrap();
    let data = dir.0.join("addon-data").join(id);
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("keep"), "data").unwrap();

    let mut worker = worker(&dir.0);
    let settings = BTreeMap::from([("level".into(), json!(3))]);
    let mut kept = saved(id, &settings);
    worker.store(kept.clone()).unwrap();
    let (handle, commands) = handle(&worker);
    // Only the first package job is simulated. It fails at the backup after the broken
    // visible slot is empty. The retry runs the real SDK.
    worker.remove_package = |addons, id| {
        let visible = addons.join(id);
        if visible.try_exists()? {
            fs::remove_dir(&visible)?;
            return Err(Error::new("injected disk failure"));
        }
        package::remove(addons, id)
    };
    let thread = thread::spawn(move || worker.run(commands));
    let failure = answer(handle.remove(id, true)).unwrap_err();
    assert_eq!(failure.text(), "injected disk failure");
    assert!(handle.snapshot().addon(id).is_some());
    kept.addons.get_mut(id).unwrap().control = false;
    assert_eq!(preferences::read(&dir.0).unwrap(), kept);
    assert!(backup.is_dir() && data.join("keep").is_file() && !target.exists());

    answer(handle.remove(id, true)).unwrap();
    drop(handle);
    thread.join().unwrap();
    assert!(!backup.exists() && !target.exists() && !data.exists());
    assert_eq!(preferences::read(&dir.0).unwrap(), SavedState::default());
}

/// A complete version that an interrupted update moved aside must not come back.
#[test]
fn a_broken_addon_stays_removed_through_two_starts() {
    let dir = TestDir::new();
    let id = "com.example.test";
    let addons = dir.0.join("addons");
    let target = addons.join(id);
    let backup = addons.join(format!(".{id}.backup-1-2"));
    write_folder(&backup, id, "1");
    fs::create_dir(&target).unwrap();
    let data = dir.0.join("addon-data").join(id);
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("keep"), "private").unwrap();
    link(&backup.join("extra"), &data);
    let other = "com.example.test.backup-1-2";
    fs::create_dir(addons.join(other)).unwrap();
    let other_backup = addons.join(format!(".{other}.backup-3-4"));
    write_folder(&other_backup, other, "1");
    let unrelated = addons.join(format!(".{id}.backup-1-2.extra"));
    fs::create_dir(&unrelated).unwrap();
    let manager = started(&dir);
    assert!(target.is_dir() && backup.is_dir());
    answer(manager.handle().remove(id, false)).unwrap();
    drop(manager);
    for _ in 0..2 {
        drop(started(&dir));
        assert!(!target.exists() && !backup.exists());
        assert!(addons.join(other).is_dir());
        package::validate_installed_folder(&other_backup, other).unwrap();
        assert!(unrelated.is_dir());
        assert_eq!(fs::read_to_string(data.join("keep")).unwrap(), "private");
    }
}

#[test]
fn broken_installation_is_visible_and_cannot_be_enabled() {
    let dir = TestDir::new();
    let id = "com.example.broken";
    fs::create_dir_all(dir.0.join("addons").join(id)).unwrap();
    let manager = started(&dir);
    let handle = manager.handle();
    assert_eq!(answer(handle.set_enabled(id, true)), Err(broken_package()));
    assert!(matches!(
        handle.snapshot().addon(id).unwrap().state,
        AddonState::BrokenPackage(_)
    ));
    assert!(!dir.0.join("addon-data").exists());
}
