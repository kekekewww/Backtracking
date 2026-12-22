use crate::{
    addons::{self, AddonHandle, AddonManager, AddonState},
    commands::{Pending, Request, dispatch},
};
use backtracking_addon::{Error, Result};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
struct Shared {
    closing: OnceLock<Instant>,
    finished: Mutex<bool>,
    finished_changed: Condvar,
    generation: AtomicU64,
    manager: Mutex<Result<Option<AddonHandle>>>,
    tickets: Mutex<BTreeMap<u64, Option<Value>>>,
}
pub struct BtAddonHost {
    shared: Arc<Shared>,
    tx: mpsc::SyncSender<(u64, Request)>,
    next: AtomicU64,
}
/// `message` is the reason in English. The app translates `message_parts` for the user.
pub(crate) fn failure(code: &str, reason: &Error) -> Value {
    json!({"schema":1,"ok":false,"code":code,"message":reason.to_string(),"message_parts":reason})
}
pub(crate) fn invalid(message: impl Into<String>) -> Value {
    failure("invalid_request", &Error::new(message))
}
fn success(v: Value) -> Value {
    json!({"schema":1,"ok":true,"value":v})
}
impl BtAddonHost {
    pub(crate) fn new(root: PathBuf, version: String, language: String, role: u32) -> Option<Self> {
        Self::starting(move || {
            if role == 0 {
                AddonManager::new(root, &version, &language)
            } else {
                AddonManager::connect_existing(root)
            }
        })
    }

    /// Runs the manager that `start` gives, on a thread of its own.
    fn starting(start: impl FnOnce() -> Result<AddonManager> + Send + 'static) -> Option<Self> {
        let shared = Arc::new(Shared {
            closing: OnceLock::new(),
            finished: Mutex::new(false),
            finished_changed: Condvar::new(),
            generation: AtomicU64::new(0),
            manager: Mutex::new(Ok(None)),
            tickets: Mutex::new(BTreeMap::new()),
        });
        let (tx, rx) = mpsc::sync_channel(128);
        let state = shared.clone();
        std::thread::Builder::new()
            .name("addon API".into())
            .spawn(move || {
                state.run(rx, start);
                *state.finished.lock().unwrap() = true;
                state.finished_changed.notify_all();
            })
            .ok()?;
        Some(Self {
            shared,
            tx,
            next: AtomicU64::new(1),
        })
    }
    fn request_shutdown(&self) {
        self.shared
            .closing
            .get_or_init(|| Instant::now() + addons::QUIT_TIMEOUT);
    }

    pub(crate) fn shutdown(&self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        self.request_shutdown();
        let mut finished = self.shared.finished.lock().unwrap();
        while !*finished {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            // Darwin can coalesce a long timed wait past its requested deadline.
            // Approach the same monotonic deadline with progressively shorter waits.
            let wait = if remaining > Duration::from_millis(1) {
                remaining - remaining / 4
            } else {
                remaining
            };
            (finished, _) = self
                .shared
                .finished_changed
                .wait_timeout(finished, wait)
                .unwrap();
        }
        *finished
    }

    pub(crate) fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }
    pub(crate) fn snapshot(&self) -> Value {
        let generation = self.generation();
        let state = self.shared.manager.lock().unwrap().clone();
        let completed = self
            .shared
            .tickets
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, r)| r.as_ref().map(|_| *id))
            .collect::<Vec<_>>();
        let mut v = json!({"schema":1,"generation":generation,"completed":completed,"ready":false,"error":null,"error_parts":null,"addons":[],"appearances":{}});
        let error = match state {
            Ok(Some(h)) => {
                let (s, looks) = h.published();
                v["ready"] = true.into();
                v["appearances"] = json!(looks);
                v["addons"] = Value::Array(
                    s.addons
                        .iter()
                        .map(|a| {
                            let (name, reason) = match &a.state {
                                AddonState::Stopped => ("stopped", None),
                                AddonState::Running => ("running", None),
                                AddonState::Starting => ("starting", None),
                                AddonState::Stopping => ("stopping", None),
                                AddonState::NotResponding => ("not_responding", None),
                                AddonState::Failed(e) => ("failed", Some(e)),
                                AddonState::BrokenPackage(e) => ("broken_package", Some(e)),
                            };
                            let mut value = json!(a);
                            value["state"] = name.into();
                            value["reason"] = json!(reason.map(Error::to_string));
                            value["reason_parts"] = json!(reason);
                            value
                        })
                        .collect(),
                );
                s.error.clone()
            }
            Err(e) => Some(e),
            Ok(None) => None,
        };
        v["error"] = json!(error.as_ref().map(Error::to_string));
        v["error_parts"] = json!(error);
        v
    }
    /// Answers a request that does not take its turn.
    fn at_once(&self, answer: impl FnOnce(&AddonHandle) -> Value) -> Value {
        match self.shared.manager.lock().unwrap().clone() {
            Ok(Some(h)) => answer(&h),
            Ok(None) => {
                let reason = Error::shown("The add-on manager is still starting. Try again soon.");
                failure("busy", &reason)
            }
            Err(e) => failure("failed", &e),
        }
    }

    pub(crate) fn command(&self, value: Value) -> Value {
        if self.shared.closing.get().is_some() {
            return failure("failed", &addons::closing());
        }
        if value["schema"].as_u64() != Some(1) {
            return invalid("Unsupported command schema");
        }
        let request = match serde_json::from_value(value) {
            Ok(r) => r,
            Err(e) => return invalid(e.to_string()),
        };
        match request {
            Request::TakeResult { ticket } => {
                let mut tickets = self.shared.tickets.lock().unwrap();
                return match tickets.get(&ticket) {
                    Some(Some(_)) => {
                        let result = tickets.remove(&ticket).unwrap().unwrap();
                        self.shared.generation.fetch_add(1, Ordering::Release);
                        result
                    }
                    Some(None) => failure("busy", &Error::new("Command is pending")),
                    None => failure("not_found", &Error::new("Unknown command ticket")),
                };
            }
            Request::PositionsSince { mut cursor } => {
                return self.at_once(|h| {
                    let positions = h.positions_since(&mut cursor);
                    success(json!({"cursor":cursor,"positions":positions}))
                });
            }
            Request::TakeControl => {
                return self.at_once(|h| success(json!(h.take_control_calls())));
            }
            Request::ControlReply {
                addon_id,
                run,
                request_id,
                result,
                error,
            } => {
                let outcome = match (result, error) {
                    (Some(r), None) => Ok(r),
                    (None, Some(e)) => Err(e),
                    _ => return invalid("Expected one control result or error"),
                };
                return self.at_once(|h| {
                    match h.answer_control(&addon_id, run, &request_id, outcome) {
                        Ok(()) => success(Value::Null),
                        Err(e) => failure("failed", &e),
                    }
                });
            }
            _ => {}
        }
        // The rest takes its turn, and waits for a manager that is still starting. One that
        // cannot start answers what it finds here, so the tickets are held until this is among
        // them.
        let mut tickets = self.shared.tickets.lock().unwrap();
        if let Err(e) = &*self.shared.manager.lock().unwrap() {
            return failure("failed", e);
        }
        if tickets.len() >= 128 {
            return failure("busy", &addons::overloaded());
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        if self.tx.try_send((id, request)).is_err() {
            return failure("busy", &addons::overloaded());
        }
        tickets.insert(id, None);
        json!({"schema":1,"ok":true,"ticket":id})
    }
}
impl Drop for BtAddonHost {
    fn drop(&mut self) {
        self.request_shutdown();
        // Dropping tx wakes the worker; its Arc keeps shared state alive.
    }
}

impl Shared {
    fn run(
        self: &Arc<Self>,
        rx: mpsc::Receiver<(u64, Request)>,
        start: impl FnOnce() -> Result<AddonManager>,
    ) {
        if self.closing.get().is_some() {
            return;
        }
        let mut manager = match start() {
            Ok(manager) => manager,
            Err(e) => {
                let mut tickets = self.tickets.lock().unwrap();
                *self.manager.lock().unwrap() = Err(e.clone());
                for (id, _) in rx.try_iter() {
                    tickets.insert(id, Some(failure("failed", &e)));
                }
                drop(tickets);
                self.generation.fetch_add(1, Ordering::Release);
                return;
            }
        };
        let handle = manager.handle();
        let weak = Arc::downgrade(self);
        let changed = Arc::new(move || {
            if let Some(s) = weak.upgrade() {
                s.generation.fetch_add(1, Ordering::Release);
            }
        });
        handle.subscribe(changed.clone());
        handle.subscribe_appearances(changed.clone());
        handle.subscribe_control(changed);
        *self.manager.lock().unwrap() = Ok(Some(handle.clone()));
        self.generation.fetch_add(1, Ordering::Release);
        let mut pending: Vec<(u64, Pending)> = Vec::new();
        while self.closing.get().is_none() {
            let wait = Duration::from_millis(if pending.is_empty() { 50 } else { 5 });
            match rx.recv_timeout(wait) {
                Ok((id, request)) => match dispatch(&handle, request) {
                    Ok(job) => pending.push((id, job)),
                    Err(e) => self.complete(id, Err(e)),
                },
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            pending.retain_mut(|(id, poll)| match poll() {
                None => true,
                Some(result) => {
                    self.complete(*id, result);
                    false
                }
            });
        }
        if let Some(&deadline) = self.closing.get()
            && let Some(worker) = manager.stop_worker(deadline)
        {
            let _ = worker.join();
        }
    }

    fn complete(&self, id: u64, result: Result<Value>) {
        let value = result.map_or_else(|e| failure("failed", &e), success);
        self.tickets.lock().unwrap().insert(id, Some(value));
        self.generation.fetch_add(1, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Asks for something that takes its turn, and gives its ticket.
    fn ask(host: &BtAddonHost) -> Value {
        host.command(json!({"schema": 1, "op": "start", "id": "com.example.none"}))
    }

    fn answer(host: &BtAddonHost, asked: &Value) -> Value {
        assert_eq!(asked["ok"], true, "{asked}");
        let until = Instant::now() + Duration::from_secs(10);
        while !host.snapshot()["completed"]
            .as_array()
            .unwrap()
            .contains(&asked["ticket"])
        {
            assert!(Instant::now() < until, "nobody answers");
            std::thread::sleep(Duration::from_millis(2));
        }
        host.command(json!({"schema": 1, "op": "take_result", "ticket": asked["ticket"]}))
    }

    /// The app may ask at once, as when a package that was opened starts it.
    #[test]
    fn what_is_asked_while_the_manager_starts_waits_for_it() {
        let root = std::env::temp_dir().join(format!("backtracking-start-{}", std::process::id()));
        let folder = root.clone();
        let (go, started) = mpsc::channel::<()>();
        let host = BtAddonHost::starting(move || {
            started.recv().unwrap();
            AddonManager::new(folder, "0.2.1", "en")
        })
        .unwrap();
        let asked = ask(&host);
        assert_eq!(host.snapshot()["ready"], false);
        assert_eq!(host.snapshot()["completed"], json!([]));
        // Only what is answered at once cannot wait.
        let control = host.command(json!({"schema": 1, "op": "take_control"}));
        assert_eq!(control["code"], "busy");
        go.send(()).unwrap();
        assert_eq!(
            answer(&host, &asked)["message"],
            "The add-on is not installed"
        );
        assert!(host.shutdown(Duration::from_secs(10)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_manager_that_cannot_start_answers_what_waited_for_it() {
        let (go, started) = mpsc::channel::<()>();
        let host = BtAddonHost::starting(move || {
            started.recv().unwrap();
            Err(Error::new("The folder is in use"))
        })
        .unwrap();
        let asked = [ask(&host), ask(&host)];
        go.send(()).unwrap();
        let refused = failure("failed", &Error::new("The folder is in use"));
        for asked in &asked {
            assert_eq!(answer(&host, asked), refused);
        }
        // Nobody is there to take a turn any more.
        assert_eq!(ask(&host), refused);
    }
}
