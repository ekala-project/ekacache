//! The PUT queue (`ecd-store.md` §Put queue, adopted 2026-12-08): the local daemon answers a
//! PUT once its body is read and queued, and worker threads store it (`write::put`) afterwards.
//!
//! A queued PUT is **pending** until its store succeeded or failed. A lookup of a pending key
//! waits for it ([`Queue::wait_for`]), and [`Queue::settle`] waits for every PUT queued before
//! it, so a GET, HAS or STATS that starts after the `OK` still sees the value. A worker takes the
//! oldest PUT whose key no other worker is storing, so two PUTs of one key are stored in the
//! order they were queued, as they were answered.
//!
//! Memory is bounded twice. Bodies held in memory may not exceed [`QueueLimits::mem`] in total:
//! the server claims room for a body before it reads it ([`Queue::claim`]) and spools the body
//! to a temp file when there is none. And the queue as a whole holds at most
//! [`QueueLimits::bytes`] of bodies and [`QueueLimits::puts`] PUTs: a PUT that would go over
//! waits for room before it is answered (an empty queue takes any PUT), behind the PUTs already
//! waiting. `Close` drains the queue
//! ([`Queue::stop`]); dropping the store without `Close`, as a crash would, loses what is still
//! queued.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use super::write::{self, Body, validate_put};
use super::{SPOOL_MIN, Shared};
use crate::goerr::GoErr;

/// Bodies in memory, in total (64 MiB).
pub const QUEUE_MEM: i64 = 64 << 20;
/// Bodies queued or being stored, in total (1 GiB).
pub const QUEUE_BYTES: i64 = 1 << 30;
/// PUTs queued or being stored.
pub const QUEUE_PUTS: usize = 16_384;
/// Most worker threads; fewer on a machine with fewer CPUs.
pub const QUEUE_WORKERS: usize = 8;

/// The queue's limits ([`super::StoreConfig::queue`]).
#[derive(Debug, Clone, Copy)]
pub struct QueueLimits {
    /// worker threads, started with the first queued PUT (at least one)
    pub workers: usize,
    /// bytes of bodies in memory
    pub mem: i64,
    /// bytes of bodies queued or being stored
    pub bytes: i64,
    /// PUTs queued or being stored
    pub puts: usize,
}

impl Default for QueueLimits {
    fn default() -> QueueLimits {
        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        QueueLimits {
            workers: cpus.min(QUEUE_WORKERS),
            mem: QUEUE_MEM,
            bytes: QUEUE_BYTES,
            puts: QUEUE_PUTS,
        }
    }
}

/// Room for a body in memory, held from before the body is read until its PUT is stored.
#[derive(Debug)]
pub struct MemClaim {
    mem: Arc<AtomicI64>,
    n: i64,
}

impl Drop for MemClaim {
    fn drop(&mut self) {
        self.mem.fetch_sub(self.n, Ordering::SeqCst);
    }
}

/// A PUT on its way into the queue: handed back by [`super::Store::queue_put`] when the queue
/// is full, for [`super::Store::queue_put_wait`].
#[derive(Debug)]
pub struct QueuedPut {
    key: Box<[u8]>,
    size: i64,
    body: Body,
    claim: Option<MemClaim>,
}

impl QueuedPut {
    /// `body` holds `size` bytes; `claim` is the room taken for it if it was read into memory.
    pub fn new(key: &[u8], size: i64, body: Body, claim: Option<MemClaim>) -> QueuedPut {
        QueuedPut {
            key: key.into(),
            size,
            body,
            claim,
        }
    }
}

struct Entry {
    seq: u64,
    put: QueuedPut,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Entry>,
    /// keys with a PUT queued or being stored, and how many
    pending: HashMap<Box<[u8]>, u32>,
    /// key and sequence number of each PUT being stored
    flight: Vec<(Box<[u8]>, u64)>,
    /// the sequence number of the last PUT queued
    seq: u64,
    /// bytes of bodies queued or being stored
    bytes: i64,
    /// PUTs that have waited for room: the next one's turn, and the one whose turn it is
    tickets: u64,
    serving: u64,
    closed: bool,
    /// tests: workers take nothing while set
    paused: bool,
    workers: Vec<JoinHandle<()>>,
}

pub(crate) struct Queue {
    limits: QueueLimits,
    st: Mutex<State>,
    /// workers wait here for a PUT
    work: Condvar,
    /// lookups, STATS, full queues and `stop` wait here for PUTs to finish
    done: Condvar,
    /// PUTs queued or being stored: a lookup skips the lock while it is 0
    puts: AtomicUsize,
    /// bytes of bodies in memory (claimed)
    mem: Arc<AtomicI64>,
    /// queued PUTs whose store failed
    failed: AtomicI64,
}

/// What the queue holds now, for `ecd-remote.md` §Metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueFigures {
    pub puts: i64,
    pub bytes: i64,
    pub mem: i64,
    pub failed: i64,
}

fn cv_wait<'a>(cv: &Condvar, st: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
    cv.wait(st).unwrap_or_else(PoisonError::into_inner)
}

fn mem_len(b: &Body) -> i64 {
    match b {
        Body::Mem(v) => i64::try_from(v.len()).unwrap_or(i64::MAX),
        Body::Spool { .. } => 0,
    }
}

impl Queue {
    pub fn new(limits: QueueLimits) -> Queue {
        Queue {
            limits,
            st: Mutex::new(State::default()),
            work: Condvar::new(),
            done: Condvar::new(),
            puts: AtomicUsize::new(0),
            mem: Arc::new(AtomicI64::new(0)),
            failed: AtomicI64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Room for a body of `size` bytes in memory, or `None` if it must be spooled: it is at
    /// least `SPOOL_MIN`, or the bodies in memory would go over [`QueueLimits::mem`]. An empty
    /// body always fits.
    pub fn claim(&self, size: i64) -> Option<MemClaim> {
        if size >= SPOOL_MIN {
            return None;
        }
        let size = size.max(0);
        let before = self.mem.fetch_add(size, Ordering::SeqCst);
        if size > 0 && before.saturating_add(size) > self.limits.mem {
            self.mem.fetch_sub(size, Ordering::SeqCst);
            return None;
        }
        Some(MemClaim {
            mem: Arc::clone(&self.mem),
            n: size,
        })
    }

    /// Queue `p`. Without `wait`, a full queue hands it back (`Ok(Some(p))`); with it, this
    /// waits for room. `bad put` as `Store::put` has it, and `store closed` after [`Queue::stop`]
    /// (also while waiting).
    pub fn push(
        &self,
        s: &Arc<Shared>,
        mut p: QueuedPut,
        wait: bool,
    ) -> Result<Option<QueuedPut>, GoErr> {
        validate_put(&p.key, p.size)?;
        let mut st = self.lock();
        // PUTs waiting for room go in turn, so a large one is not passed forever by small ones
        let mut ticket = None;
        loop {
            if st.closed {
                return Err(GoErr::msg("store closed"));
            }
            let n = st.queue.len() + st.flight.len();
            let first = ticket.map_or(st.serving == st.tickets, |t| t == st.serving);
            let room = n == 0 || (n < self.limits.puts && st.bytes + p.size <= self.limits.bytes);
            if first && room {
                break;
            }
            if !wait {
                return Ok(Some(p));
            }
            if ticket.is_none() {
                ticket = Some(st.tickets);
                st.tickets += 1;
            }
            st = cv_wait(&self.done, st);
        }
        if ticket.is_some() {
            // the next waiter is first now
            st.serving += 1;
            self.done.notify_all();
        }
        if st.workers.is_empty() {
            for i in 0..self.limits.workers.max(1) {
                let s = Arc::clone(s);
                let spawned = std::thread::Builder::new()
                    .name(format!("ecd-put-{i}"))
                    .spawn(move || worker(&s));
                match spawned {
                    Ok(h) => st.workers.push(h),
                    Err(e) if st.workers.is_empty() => {
                        return Err(GoErr::Msg(format!("put worker: {e}").into_bytes()));
                    }
                    Err(_) => break,
                }
            }
        }
        // the room held is what the body takes now (a v0/v1 body was decoded since its claim)
        let exact = MemClaim {
            mem: Arc::clone(&self.mem),
            n: mem_len(&p.body),
        };
        self.mem.fetch_add(exact.n, Ordering::SeqCst);
        p.claim = Some(exact);
        st.seq += 1;
        let seq = st.seq;
        *st.pending.entry(p.key.clone()).or_insert(0) += 1;
        st.bytes += p.size;
        self.puts.fetch_add(1, Ordering::SeqCst);
        st.queue.push_back(Entry { seq, put: p });
        drop(st);
        self.work.notify_one();
        Ok(None)
    }

    /// Wait until no PUT of `key` is pending.
    pub fn wait_for(&self, key: &[u8]) {
        if self.puts.load(Ordering::SeqCst) == 0 {
            return;
        }
        let mut st = self.lock();
        while st.pending.contains_key(key) {
            st = cv_wait(&self.done, st);
        }
    }

    /// Is a PUT of `key` pending?
    pub fn has(&self, key: &[u8]) -> bool {
        self.puts.load(Ordering::SeqCst) != 0 && self.lock().pending.contains_key(key)
    }

    /// PUTs queued or being stored.
    pub fn len(&self) -> usize {
        self.puts.load(Ordering::SeqCst)
    }

    /// Wait until every PUT queued before this call is stored (or failed).
    pub fn settle(&self) {
        if self.puts.load(Ordering::SeqCst) == 0 {
            return;
        }
        let mut st = self.lock();
        let upto = st.seq;
        loop {
            let oldest = st
                .queue
                .front()
                .map(|e| e.seq)
                .into_iter()
                .chain(st.flight.iter().map(|f| f.1))
                .min();
            match oldest {
                Some(o) if o <= upto => st = cv_wait(&self.done, st),
                _ => return,
            }
        }
    }

    /// Tests: hold the workers (`true`) or let them go on.
    pub fn pause(&self, paused: bool) {
        self.lock().paused = paused;
        if !paused {
            self.work.notify_all();
        }
    }

    pub fn figures(&self) -> QueueFigures {
        let bytes = self.lock().bytes;
        QueueFigures {
            puts: i64::try_from(self.puts.load(Ordering::SeqCst)).unwrap_or(i64::MAX),
            bytes,
            mem: self.mem.load(Ordering::SeqCst),
            failed: self.failed.load(Ordering::SeqCst),
        }
    }

    /// Refuse further PUTs (`store closed`), then end the workers once they have stored every
    /// queued PUT (`drain`) or only the ones they are storing now (the rest are dropped).
    pub fn stop(&self, drain: bool) {
        let workers = {
            let mut st = self.lock();
            st.closed = true;
            st.paused = false;
            if !drain {
                for e in std::mem::take(&mut st.queue) {
                    let key = e.put.key;
                    if let Some(n) = st.pending.get_mut(&key) {
                        *n -= 1;
                        if *n == 0 {
                            st.pending.remove(&key);
                        }
                    }
                    st.bytes -= e.put.size;
                    self.puts.fetch_sub(1, Ordering::SeqCst);
                }
            }
            std::mem::take(&mut st.workers)
        };
        self.work.notify_all();
        self.done.notify_all();
        for w in workers {
            let _ = w.join();
        }
    }
}

/// A worker: store the oldest PUT whose key no other worker is storing, until the queue is
/// stopped and empty. A failed store is logged as the server logs a failed PUT
/// (`put <key>: <error>`) and counted.
fn worker(s: &Arc<Shared>) {
    let q = &s.queue;
    let mut st = q.lock();
    loop {
        let next = if st.paused {
            None
        } else {
            let flight = &st.flight;
            st.queue
                .iter()
                .position(|e| !flight.iter().any(|(k, _)| *k == e.put.key))
        };
        let Some(e) = next.and_then(|i| st.queue.remove(i)) else {
            if st.closed && st.queue.is_empty() {
                return;
            }
            st = cv_wait(&q.work, st);
            continue;
        };
        st.flight.push((e.put.key.clone(), e.seq));
        drop(st);
        let QueuedPut {
            key,
            size,
            body,
            claim,
        } = e.put;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            write::put(s, &key, size, body, b"")
        }))
        .unwrap_or_else(|_| Err(GoErr::msg("put panicked")));
        drop(claim);
        if let Err(err) = res {
            q.failed.fetch_add(1, Ordering::SeqCst);
            let mut msg = b"put ".to_vec();
            msg.extend_from_slice(&key);
            msg.extend_from_slice(b": ");
            msg.extend_from_slice(&err.text());
            s.log.log(&msg);
        }
        st = q.lock();
        st.flight.retain(|f| f.1 != e.seq);
        if let Some(n) = st.pending.get_mut(&key) {
            *n -= 1;
            if *n == 0 {
                st.pending.remove(&key);
            }
        }
        st.bytes -= size;
        q.puts.fetch_sub(1, Ordering::SeqCst);
        q.done.notify_all();
        if st.closed {
            // idle workers find the queue empty and end
            q.work.notify_all();
        }
    }
}
