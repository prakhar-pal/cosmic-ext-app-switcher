//! Overlay lifecycle independent of rendering and compositor I/O.
use crate::ipc::Invocation;
use std::collections::VecDeque;

#[derive(Default)]
pub enum Phase {
    #[default]
    Idle,
    Opening {
        first: Invocation,
        cycles: VecDeque<bool>,
    },
    Visible,
    Closing(VecDeque<Invocation>),
}
#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    Open(Invocation),
    Cycle(bool),
    Queued,
}
#[derive(Default)]
pub struct Session {
    pub generation: u64,
    pub phase: Phase,
}
impl Session {
    pub fn invoke(&mut self, invocation: Invocation) -> Effect {
        match &mut self.phase {
            Phase::Idle => {
                self.generation += 1;
                self.phase = Phase::Opening {
                    first: invocation,
                    cycles: VecDeque::from([invocation.reverse]),
                };
                Effect::Open(invocation)
            }
            Phase::Opening { cycles, .. } => {
                cycles.push_back(invocation.reverse);
                Effect::Queued
            }
            Phase::Visible => Effect::Cycle(invocation.reverse),
            Phase::Closing(queue) => {
                queue.push_back(invocation);
                Effect::Queued
            }
        }
    }
    pub fn opening(&self) -> Option<Invocation> {
        if let Phase::Opening { first, .. } = self.phase {
            Some(first)
        } else {
            None
        }
    }
    pub fn snapshot(&mut self, generation: u64, count: usize) -> Option<usize> {
        if generation != self.generation {
            return None;
        }
        let Phase::Opening { cycles, .. } = &self.phase else {
            return None;
        };
        if count == 0 {
            self.phase = Phase::Idle;
            return None;
        }
        let selected = cycles.iter().fold(0usize, |selected, reverse| {
            if *reverse {
                (selected + count - 1) % count
            } else {
                (selected + 1) % count
            }
        });
        self.phase = Phase::Visible;
        Some(selected)
    }
    pub fn begin_close(&mut self) {
        self.phase = Phase::Closing(VecDeque::new());
    }
    pub fn closed(&mut self, generation: u64) -> Option<Invocation> {
        if generation != self.generation || !matches!(self.phase, Phase::Closing(_)) {
            return None;
        }
        let Phase::Closing(mut queue) = std::mem::take(&mut self.phase) else {
            unreachable!()
        };
        let first = queue.pop_front()?;
        self.invoke(first);
        for request in queue {
            self.invoke(request);
        }
        Some(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn invoke(reverse: bool, scope: Option<crate::ScopeArg>) -> Invocation {
        Invocation {
            reverse,
            scope,
            shortcut: true,
        }
    }
    #[test]
    fn opening_and_closing_preserve_every_cycle_and_the_first_scope() {
        let mut session = Session::default();
        let first = invoke(false, Some(crate::ScopeArg::All));
        assert_eq!(session.invoke(first), Effect::Open(first));
        let generation = session.generation;
        session.invoke(invoke(false, Some(crate::ScopeArg::CurrentMonitor)));
        session.invoke(invoke(true, None));
        assert_eq!(session.snapshot(generation, 4), Some(1));
        session.begin_close();
        let next = invoke(true, Some(crate::ScopeArg::CurrentMonitor));
        session.invoke(next);
        session.invoke(invoke(true, None));
        session.invoke(invoke(false, None));
        assert_eq!(session.closed(generation), Some(next));
        assert_eq!(session.snapshot(session.generation, 4), Some(3));
    }
    #[test]
    fn stale_generations_and_empty_snapshots_do_not_affect_new_sessions() {
        let mut session = Session::default();
        session.invoke(invoke(false, None));
        let old = session.generation;
        assert_eq!(session.snapshot(old, 0), None);
        assert!(matches!(session.phase, Phase::Idle));
        session.invoke(invoke(true, None));
        assert_eq!(session.snapshot(old, 3), None);
        assert_eq!(session.closed(old), None);
        assert_eq!(session.snapshot(session.generation, 1), Some(0));
        assert_eq!(session.invoke(invoke(false, None)), Effect::Cycle(false));
    }
}
