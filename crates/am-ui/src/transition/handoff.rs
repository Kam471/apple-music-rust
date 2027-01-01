//! Identify one queued preparation, even for two copies of the same song.
//! The engine echoes the label given to queue_next or queue_blend. Labels
//! are local to this process and never enter library or session metadata.

const PREFIX: &str = "amr-handoff:";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Current {
    #[default]
    Ordinary,
    Requested,
    Started,
}

#[derive(Default)]
pub(crate) struct Handoffs {
    issued: u64,
    // All preparations through this number belong to an earlier play, or
    // to the deck that was just accepted. No list of old labels is needed.
    through: u64,
    current: Current,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Arrival {
    Ignore,
    Advance,
    Reopen,
}

fn number(label: &str) -> Option<u64> {
    label.strip_prefix(PREFIX)?.parse().ok()
}

impl Handoffs {
    pub(crate) fn issue(&mut self) -> String {
        self.issued += 1;
        format!("{PREFIX}{}", self.issued)
    }

    pub(crate) fn leave(&mut self) {
        self.through = self.issued;
        self.current = Current::Ordinary;
    }

    /// Play Next explicitly took the prepared deck instead of waiting for
    /// an automatic handoff. Only this request can get a missing reply.
    pub(crate) fn request(&mut self) -> String {
        self.through = self.issued;
        self.current = Current::Requested;
        format!("{PREFIX}{}", self.issued)
    }

    pub(crate) fn missing(&mut self, label: &str) -> bool {
        if self.current != Current::Requested || number(label) != Some(self.through) {
            return false;
        }
        self.current = Current::Ordinary;
        true
    }

    pub(crate) fn prepared(&mut self, label: &str) -> bool {
        let Some(n) = number(label) else {
            // A directly opened track keeps its source label.
            return true;
        };
        if n != self.through || self.current == Current::Ordinary {
            return false;
        }
        self.current = Current::Started;
        true
    }

    pub(crate) fn arrive(&mut self, label: &str, still_next: bool) -> Arrival {
        let Some(n) = number(label) else {
            return Arrival::Ignore;
        };
        if n <= self.through || n > self.issued {
            return Arrival::Ignore;
        }
        self.through = self.issued;
        if n == self.issued && still_next {
            self.current = Current::Started;
            Arrival::Advance
        } else {
            // The switch won the race with cancellation. The deck we heard
            // start no longer belongs to the next row of the edited queue.
            self.current = Current::Ordinary;
            Arrival::Reopen
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_or_repeated_start_cannot_finish_a_new_preparation() {
        let mut decks = Handoffs::default();
        let first = decks.issue();
        decks.leave();
        let second = decks.issue();
        assert_ne!(first, second);
        assert_eq!(decks.arrive(&first, true), Arrival::Ignore);
        assert_eq!(decks.arrive("unknown", true), Arrival::Ignore);
        assert_eq!(decks.arrive(&second, true), Arrival::Advance);
        assert_eq!(decks.arrive(&second, true), Arrival::Ignore);
        assert!(!decks.prepared(&first));
        assert!(decks.prepared(&second));
        assert!(!decks.missing(&second));
    }

    #[test]
    fn cancelled_handoff_recovers_once_without_adopting_either_label() {
        for replaced in [false, true] {
            let mut decks = Handoffs::default();
            let old = decks.issue();
            let new = replaced.then(|| decks.issue());
            assert_eq!(decks.arrive(&old, replaced), Arrival::Reopen);
            assert_eq!(decks.arrive(&old, true), Arrival::Ignore);
            assert!(!decks.prepared(&old));
            if let Some(new) = new {
                assert_eq!(decks.arrive(&new, true), Arrival::Ignore);
                assert!(!decks.prepared(&new));
            }
            assert!(decks.prepared("direct source"));
        }
    }

    #[test]
    fn only_a_current_unconfirmed_manual_start_can_be_missing() {
        let mut decks = Handoffs::default();
        let old = decks.issue();
        let current = decks.issue();
        decks.leave();
        assert_eq!(decks.request(), current);
        assert_eq!(decks.arrive(&current, true), Arrival::Ignore);
        assert!(!decks.missing(&old));
        assert!(decks.missing(&current));
        assert!(!decks.missing(&current));
        assert!(!decks.prepared(&current));
        let next = decks.issue();
        decks.request();
        assert!(decks.prepared(&next));
        assert!(!decks.missing(&next));
        decks.leave();
        assert!(!decks.prepared(&next));
    }
}
