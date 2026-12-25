//! Who may change the project's files right now. One agent at a time holds
//! the gate while it edits or runs commands: a crew member for its whole
//! job, the main agent from its first edit or command to the end of its
//! turn, checks included. So no agent sees another's half-done change, or
//! edits over it.
//!
//! A holder's own delegations run under its hold, not after it (waiting
//! for the holder would deadlock: the holder waits for them). They take
//! turns among themselves on the hold's own gate.

use std::sync::Arc;

use tokio::sync::{Mutex, OwnedMutexGuard, watch};

pub struct WriteGate {
    lock: Arc<Mutex<()>>,
    /// Who holds it, for "amos waits for main to finish".
    holder: watch::Sender<Option<String>>,
}

impl WriteGate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            lock: Arc::new(Mutex::new(())),
            holder: watch::channel(None).0,
        })
    }

    /// Who holds the gate now, if anyone.
    pub fn holder(&self) -> Option<String> {
        self.holder.borrow().clone()
    }

    /// The gate for `who`, if it is free now.
    pub fn try_hold(self: &Arc<Self>, who: &str) -> Option<WriteHold> {
        let guard = Arc::clone(&self.lock).try_lock_owned().ok()?;
        Some(self.held(guard, who))
    }

    /// Wait for the gate. `waiting` hears the name of whoever holds it, at
    /// the start and each time that changes, so the wait can be shown.
    /// Dropping the future gives up the wait.
    pub async fn hold(self: &Arc<Self>, who: &str, mut waiting: impl FnMut(&str)) -> WriteHold {
        if let Some(hold) = self.try_hold(who) {
            return hold;
        }
        let mut holder = self.holder.subscribe();
        let lock = Arc::clone(&self.lock).lock_owned();
        tokio::pin!(lock);
        loop {
            if let Some(name) = holder.borrow_and_update().clone() {
                waiting(&name);
            }
            tokio::select! {
                guard = &mut lock => return self.held(guard, who),
                // The sender lives in `self`, so this never closes.
                _ = holder.changed() => {}
            }
        }
    }

    fn held(self: &Arc<Self>, guard: OwnedMutexGuard<()>, who: &str) -> WriteHold {
        self.holder.send_replace(Some(who.to_string()));
        WriteHold {
            _guard: guard,
            gate: Arc::clone(self),
            delegates: WriteGate::new(),
        }
    }
}

/// The gate, held until dropped.
pub struct WriteHold {
    _guard: OwnedMutexGuard<()>,
    gate: Arc<WriteGate>,
    delegates: Arc<WriteGate>,
}

impl WriteHold {
    /// The gate the holder's own delegations take turns on.
    pub fn delegates(&self) -> Arc<WriteGate> {
        Arc::clone(&self.delegates)
    }
}

impl Drop for WriteHold {
    fn drop(&mut self) {
        // Cleared before the guard goes, so the next holder's name is the
        // only one a waiter sees after this.
        self.gate.holder.send_replace(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn one_holder_at_a_time_and_waiters_hear_who() {
        let gate = WriteGate::new();
        let main = gate.hold("main", |_| panic!("free gate, no wait")).await;
        assert_eq!(gate.holder().as_deref(), Some("main"));
        assert!(gate.try_hold("amos").is_none());

        let heard = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let waiter = {
            let gate = Arc::clone(&gate);
            let heard = Arc::clone(&heard);
            tokio::spawn(async move {
                let _hold = gate
                    .hold("amos", |h| heard.lock().unwrap().push(h.to_string()))
                    .await;
                gate.holder()
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*heard.lock().unwrap(), ["main"]);
        assert!(
            !waiter.is_finished(),
            "amos waits while main holds the gate"
        );
        drop(main);
        let holder = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("amos gets the gate once main lets go")
            .unwrap();
        assert_eq!(holder.as_deref(), Some("amos"));
        assert_eq!(gate.holder(), None, "and it's free once amos is done");
    }

    #[tokio::test]
    async fn a_holders_delegations_take_turns_under_its_hold() {
        let gate = WriteGate::new();
        let main = gate.try_hold("main").unwrap();
        // Under main's hold: no wait on the shared gate.
        let delegates = main.delegates();
        let naomi = delegates.try_hold("naomi").expect("free under main's hold");
        assert!(
            delegates.try_hold("amos").is_none(),
            "delegations take turns"
        );
        assert_eq!(delegates.holder().as_deref(), Some("naomi"));
        drop(naomi);
        assert!(delegates.try_hold("amos").is_some());
        assert_eq!(gate.holder().as_deref(), Some("main"));
    }
}
