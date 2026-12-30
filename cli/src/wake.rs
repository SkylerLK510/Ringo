//! The session's event channel, and a way for a front end to hear that something is in it.

use crate::Event;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, OnceLock};

type Wake = Arc<dyn Fn() + Send + Sync>;

/// The session was dropped, so nobody reads its events any more.
#[derive(Debug)]
pub(crate) struct SessionGone;

/// Sends events to the session, and wakes the front end when it asked for that.
#[derive(Clone)]
pub(crate) struct EventSender {
    events: Sender<Event>,
    wake: Arc<OnceLock<Wake>>,
}

pub(crate) fn events() -> (EventSender, Receiver<Event>) {
    let (events, received) = channel();
    let sender = EventSender {
        events,
        wake: Arc::default(),
    };
    (sender, received)
}

impl EventSender {
    pub(crate) fn send(&self, event: Event) -> Result<(), SessionGone> {
        self.events.send(event).map_err(|_| SessionGone)?;
        if let Some(wake) = self.wake.get() {
            wake();
        }
        Ok(())
    }

    /// The first `wake` given stays: a session has one front end.
    pub(crate) fn on_event(&self, wake: Wake) {
        let _ = self.wake.set(wake);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_sender_cloned_before_the_front_end_came_still_wakes_it() {
        let (sender, received) = events();
        let early = sender.clone();
        let woken = Arc::new(AtomicUsize::new(0));
        let count = woken.clone();
        sender.on_event(Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        early.send(Event::Diagnostic("a".into(), "b".into())).unwrap();
        assert_eq!(woken.load(Ordering::SeqCst), 1);
        assert!(received.try_recv().is_ok(), "the event is there before the wake");
    }
}
