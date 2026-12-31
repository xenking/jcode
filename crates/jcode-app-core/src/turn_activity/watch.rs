use super::{ActivityRegistry, State};
use std::collections::BTreeSet;
use tokio::sync::broadcast;

#[derive(Clone)]
pub(super) struct ActivityEdge {
    stopped: Option<String>,
    started: Option<String>,
}

pub(crate) struct ActivityWatch {
    registry: ActivityRegistry,
    ids: BTreeSet<String>,
    active: BTreeSet<String>,
    _sender: broadcast::Sender<ActivityEdge>,
    edges: broadcast::Receiver<ActivityEdge>,
}

impl ActivityWatch {
    pub(crate) fn active(&self) -> Vec<String> {
        self.active.iter().cloned().collect()
    }

    pub(crate) async fn changed(&mut self) -> Vec<String> {
        loop {
            let changed = match self.edges.recv().await {
                Ok(edge) => {
                    let stopped = edge.stopped.is_some_and(|id| self.active.remove(&id));
                    let started = edge
                        .started
                        .is_some_and(|id| self.ids.contains(&id) && self.active.insert(id));
                    stopped || started
                }
                Err(_) => {
                    let current = Self::subscribe(&self.registry, self.ids.clone());
                    let changed = self.active != current.active;
                    *self = current;
                    changed
                }
            };
            if changed {
                return self.active();
            }
        }
    }
}

impl State {
    pub(super) fn publish_activity(&mut self, stopped: Option<&str>, started: Option<&str>) {
        let Some(tx) = self.activity.as_ref().and_then(|watch| watch.upgrade()) else {
            self.activity = None;
            return;
        };
        let edge = ActivityEdge {
            stopped: stopped.map(str::to_owned),
            started: started.map(str::to_owned),
        };
        if tx.send(edge).is_err() {
            self.activity = None;
        }
    }

    fn activity_sender(&mut self) -> broadcast::Sender<ActivityEdge> {
        if let Some(sender) = self.activity.as_ref().and_then(|watch| watch.upgrade()) {
            return sender;
        }
        let (sender, _) = broadcast::channel(512);
        self.activity = Some(sender.downgrade());
        sender
    }
}

impl ActivityWatch {
    pub(crate) fn subscribe(registry: &ActivityRegistry, ids: BTreeSet<String>) -> Self {
        let mut state = registry.lock();
        let sender = state.activity_sender();
        let active = ids
            .iter()
            .filter(|id| state.sessions.get(*id).is_some_and(|s| s.desktop_active))
            .cloned()
            .collect();
        Self {
            registry: registry.clone(),
            ids,
            active,
            edges: sender.subscribe(),
            _sender: sender,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn_activity::Participant;
    use std::time::Duration;
    use tokio::time::timeout;

    #[test]
    fn publishing_discards_a_channel_after_the_last_receiver_disconnects() {
        let mut state = State::default();
        let sender = state.activity_sender();
        let receiver = sender.subscribe();
        drop(receiver);
        state.publish_activity(None, Some("started"));
        assert!(state.activity.is_none());
    }

    #[tokio::test]
    async fn activity_watch_ignores_empty_dispatch_and_keeps_a_turn_through_ask_and_cleanup() {
        let registry = ActivityRegistry::default();
        let id = "watch_queue";
        let reserve = |kind| registry.insert(&mut registry.lock(), id, kind);
        let subscribe = || ActivityWatch::subscribe(&registry, [id.to_owned()].into());
        let limit = Duration::from_secs(1);
        let probe = reserve(Participant::Admission);
        let mut watch = subscribe();
        assert!(watch.active().is_empty());
        drop(probe);
        drop(reserve(Participant::QueueResume));
        assert!(matches!(
            watch.edges.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));

        let lease = reserve(Participant::Admission);
        let execution = registry.executing(id);
        assert_eq!(timeout(limit, watch.changed()).await.unwrap(), [id]);
        let ask = registry.park_ask(id, "question");
        drop(execution);
        assert_eq!(subscribe().active(), [id]);
        drop(ask);
        assert_eq!(subscribe().active(), [id]);
        drop(lease);
        assert!(timeout(limit, watch.changed()).await.unwrap().is_empty());

        let resumed = registry.park_ask(id, "restored");
        assert_eq!(timeout(limit, watch.changed()).await.unwrap(), [id]);
        drop(resumed);
        assert!(timeout(limit, watch.changed()).await.unwrap().is_empty());
    }
}
