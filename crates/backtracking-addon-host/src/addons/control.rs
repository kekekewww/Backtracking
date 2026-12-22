//! The control requests of one run that the main window has not answered yet.

use std::collections::BTreeMap;
use std::time::Instant;

use backtracking_addon::protocol::{ControlError, ControlReply, control_codes};

/// The add-on chooses the ids of its requests and may use one again. The main window gets a
/// number of the host's instead, so that a late answer never goes to a newer request.
#[derive(Default)]
pub(super) struct PendingControls {
    next: u64,
    by_wire: BTreeMap<String, PendingControl>,
}

struct PendingControl {
    dispatch: String,
    deadline: Instant,
}

impl PendingControls {
    pub(super) fn len(&self) -> usize {
        self.by_wire.len()
    }

    pub(super) fn contains(&self, wire: &str) -> bool {
        self.by_wire.contains_key(wire)
    }

    /// Returns the number under which the main window answers.
    pub(super) fn insert(&mut self, wire: String, deadline: Instant) -> String {
        self.next += 1;
        let dispatch = self.next.to_string();
        self.by_wire.insert(
            wire,
            PendingControl {
                dispatch: dispatch.clone(),
                deadline,
            },
        );
        dispatch
    }

    /// Takes every request. The numbers go on in the same run.
    pub(super) fn revoke(&mut self) -> impl Iterator<Item = String> + use<> {
        std::mem::take(&mut self.by_wire).into_keys()
    }

    /// Takes the requests that waited too long, each with its number and its answer.
    pub(super) fn expire(&mut self, now: Instant) -> Vec<(String, ControlReply)> {
        self.by_wire
            .extract_if(.., |_, pending| now >= pending.deadline)
            .map(|(wire, pending)| (pending.dispatch, timeout_reply(wire)))
            .collect()
    }

    /// The main window's answer as the add-on gets it. `None` when nothing waits for it.
    pub(super) fn complete(
        &mut self,
        mut reply: ControlReply,
        now: Instant,
    ) -> Option<ControlReply> {
        let dispatch = reply.id.as_ref()?;
        let (wire, pending) = self
            .by_wire
            .extract_if(.., |_, pending| pending.dispatch == *dispatch)
            .next()?;
        if now >= pending.deadline {
            return Some(timeout_reply(wire));
        }
        reply.id = Some(wire);
        Some(reply)
    }

    #[cfg(test)]
    pub(super) fn expire_first_at(&mut self, deadline: Instant) {
        self.by_wire.values_mut().next().unwrap().deadline = deadline;
    }
}

fn timeout_reply(wire: String) -> ControlReply {
    ControlReply::failure(
        Some(wire),
        ControlError::new(
            control_codes::TIMEOUT,
            "Backtracking did not finish this in time; it may still happen",
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use backtracking_addon::protocol::ControlResult;
    use std::time::Duration;

    #[test]
    fn a_request_is_answered_once_before_at_and_after_its_deadline() {
        let deadline = Instant::now();
        let tick = Duration::from_nanos(1);
        for (now, late) in [
            (deadline - tick, false),
            (deadline, true),
            (deadline + tick, true),
        ] {
            let mut controls = PendingControls::default();
            let dispatch = controls.insert("wire".into(), deadline);
            let reply = ControlReply::success(dispatch, &ControlResult::default());
            let outcome = controls.complete(reply.clone(), now).unwrap();
            assert_eq!(outcome.id.as_deref(), Some("wire"));
            assert_eq!(
                outcome.error.as_ref().map(|e| e.code.as_str()),
                late.then_some(control_codes::TIMEOUT)
            );
            assert!(controls.complete(reply, now).is_none());
            assert!(controls.expire(deadline).is_empty());
        }
        // Polling may win the race with the receiver, also with one wire reply.
        let mut controls = PendingControls::default();
        let dispatch = controls.insert("wire".into(), deadline);
        assert!(controls.expire(deadline - tick).is_empty());
        let expired = controls.expire(deadline);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, dispatch);
        assert_eq!(
            expired[0].1.error.as_ref().unwrap().code,
            control_codes::TIMEOUT
        );
        assert!(
            controls
                .complete(
                    ControlReply::success(dispatch, &ControlResult::default()),
                    deadline
                )
                .is_none()
        );
        assert!(controls.expire(deadline + tick).is_empty());
    }

    #[test]
    fn a_late_answer_does_not_go_to_a_newer_request_with_the_same_id() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let mut controls = PendingControls::default();
        let issue = |controls: &mut PendingControls| {
            ControlReply::success(
                controls.insert("same".into(), deadline),
                &ControlResult::default(),
            )
        };
        let old = issue(&mut controls);
        assert_eq!(
            controls.complete(old.clone(), now).unwrap().id.as_deref(),
            Some("same")
        );
        let current = issue(&mut controls);
        assert!(controls.complete(old, now).is_none());
        assert_eq!(
            controls.complete(current, now).unwrap().id.as_deref(),
            Some("same")
        );
        let revoked = issue(&mut controls);
        assert_eq!(controls.revoke().collect::<Vec<_>>(), ["same"]);
        let regranted = issue(&mut controls);
        assert!(controls.complete(revoked, now).is_none());
        assert!(controls.complete(regranted, now).is_some());
    }
}
