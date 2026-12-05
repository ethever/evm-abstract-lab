//! A bounded input queue whose admission limit can change during a scan.
//! The supervisor owns each job from dequeue through checkpoint accounting.

use std::{
    collections::VecDeque,
    io,
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub(super) enum Next<T> {
    Job(T),
    /// Drop this lane's idle process before waiting for it to be enabled again.
    Release,
    Done,
}

struct State<T> {
    queue: VecDeque<T>,
    target: usize,
    in_flight: usize,
    closed: bool,
    aborted: bool,
}

pub(super) struct Schedule<T> {
    max: usize,
    state: Mutex<State<T>>,
    work: Condvar,
    enabled: Condvar,
    space: Condvar,
    draining: AtomicBool,
}

impl<T> Schedule<T> {
    pub(super) fn new(initial: usize, max: usize) -> Self {
        assert!(initial > 0 && initial <= max);
        Self {
            max,
            state: Mutex::new(State {
                queue: VecDeque::new(),
                target: initial,
                in_flight: 0,
                closed: false,
                aborted: false,
            }),
            work: Condvar::new(),
            enabled: Condvar::new(),
            space: Condvar::new(),
            draining: AtomicBool::new(false),
        }
    }

    pub(super) fn max_jobs(&self) -> usize {
        self.max
    }

    pub(super) fn set_jobs(&self, jobs: usize) -> io::Result<()> {
        if jobs == 0 || jobs > self.max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("worker count must be between 1 and {}", self.max),
            ));
        }
        let mut state = self.state.lock().expect("schedule lock");
        if jobs != state.target {
            state.target = jobs;
            self.notify_all();
        }
        Ok(())
    }

    pub(super) fn snapshot(&self) -> (usize, usize) {
        let state = self.state.lock().expect("schedule lock");
        (state.target, state.in_flight)
    }

    pub(super) fn drain(&self) {
        self.draining.store(true, Ordering::Release);
    }

    pub(super) fn draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    pub(super) fn send(&self, value: T) -> io::Result<()> {
        let mut state = self.state.lock().expect("schedule lock");
        while !state.aborted && !state.closed && state.queue.len() >= state.target.saturating_mul(2)
        {
            state = self.space.wait(state).expect("schedule lock");
        }
        if state.aborted || state.closed {
            return Err(io::Error::other("batch workers stopped"));
        }
        state.queue.push_back(value);
        self.work.notify_one();
        Ok(())
    }

    pub(super) fn next(&self, lane: usize, has_worker: bool) -> Next<T> {
        let mut state = self.state.lock().expect("schedule lock");
        loop {
            if state.aborted || (state.closed && (state.queue.is_empty() || lane >= state.target)) {
                return Next::Done;
            }
            if lane >= state.target {
                if has_worker {
                    return Next::Release;
                }
                state = self.enabled.wait(state).expect("schedule lock");
            } else if state.in_flight < state.target && !state.queue.is_empty() {
                let job = state.queue.pop_front().expect("queue checked");
                state.in_flight += 1;
                self.space.notify_one();
                // Some eligible lanes can still be waiting for a permit after a
                // downshift. Once the closed queue empties, all of them can exit.
                if state.closed && state.queue.is_empty() {
                    self.work.notify_all();
                }
                return Next::Job(job);
            } else {
                state = self.work.wait(state).expect("schedule lock");
            }
        }
    }

    pub(super) fn finished(&self) {
        let mut state = self.state.lock().expect("schedule lock");
        state.in_flight -= 1;
        // A retiring lane may have occupied the last permit of a reduced limit.
        if !state.queue.is_empty() {
            self.work.notify_one();
        }
    }

    fn notify_all(&self) {
        self.enabled.notify_all();
        self.work.notify_all();
        self.space.notify_all();
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock().expect("schedule lock");
        state.closed = true;
        self.notify_all();
    }

    pub(super) fn abort(&self) {
        let mut state = self.state.lock().expect("schedule lock");
        state.aborted = true;
        self.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn resizing_preserves_claims_and_releases_retired_processes() {
        let schedule = Schedule::new(1, 3);
        for value in [0, 1] {
            schedule.send(value).unwrap();
        }
        assert!(matches!(schedule.next(0, false), Next::Job(0)));
        schedule.set_jobs(3).unwrap();
        assert!(matches!(schedule.next(2, false), Next::Job(1)));
        schedule.send(2).unwrap();
        assert!(matches!(schedule.next(1, false), Next::Job(2)));
        schedule.set_jobs(1).unwrap();
        assert_eq!(schedule.snapshot(), (1, 3));
        schedule.send(3).unwrap();

        thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            // The low-numbered worker finishes while two retiring workers are
            // still busy. It must wait until both old claims have returned.
            schedule.finished();
            let shared = &schedule;
            scope.spawn(move || tx.send(shared.next(0, true)).unwrap());
            schedule.finished();
            assert!(matches!(schedule.next(1, true), Next::Release));
            assert_eq!(schedule.snapshot(), (1, 1));
            assert!(matches!(
                rx.recv_timeout(Duration::from_millis(20)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            schedule.finished();
            assert!(matches!(schedule.next(2, true), Next::Release));
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(2)),
                Ok(Next::Job(3))
            ));
        });
        schedule.finished();
        schedule.close();
        assert!(matches!(schedule.next(0, true), Next::Done));
        assert!(matches!(schedule.next(2, false), Next::Done));
        assert_eq!(schedule.snapshot(), (1, 0));
    }

    #[test]
    fn abort_wakes_a_full_queue_producer_and_parked_consumers() {
        let schedule = Schedule::new(1, 2);
        schedule.send(()).unwrap();
        schedule.send(()).unwrap();
        thread::scope(|scope| {
            let producer = scope.spawn(|| schedule.send(()));
            let parked = scope.spawn(|| schedule.next(1, false));
            schedule.abort();
            assert!(producer.join().unwrap().is_err());
            assert!(matches!(parked.join().unwrap(), Next::Done));
        });
    }

    #[test]
    fn drain_only_stops_new_parts_and_keeps_admitted_work() {
        let schedule = Schedule::new(1, 2);
        schedule.send(0).unwrap();
        schedule.drain();
        assert!(schedule.draining());
        schedule.send(1).unwrap();
        schedule.close();
        for value in [0, 1] {
            assert!(matches!(schedule.next(0, true), Next::Job(n) if n == value));
            schedule.finished();
        }
        assert!(matches!(schedule.next(0, true), Next::Done));
    }
}
