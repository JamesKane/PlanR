//! Plan 9-style threads, mutexes, and typed channels (`libthread` in Rust).
//!
//! On Plan R (`target_os = "none"`), [`spawn`] creates a shared-memory process
//! via `rfork(RFPROC | RFMEM | RFNOWAIT)`: data, bss, heap, file descriptors,
//! and namespace are shared while the kernel gives each child a private copy
//! of the stack segment. Blocking synchronization uses kernel semaphores
//! (`semacquire` / `tsemacquire` / `semrelease`).
//!
//! When built for host unit tests (`cfg(test)`), the same API runs on `std`
//! threads and condvars so channel and synchronization logic can be verified
//! natively.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};

use crate::Error;

// ---------------------------------------------------------------------------
// Blocking semaphore primitive (Plan R kernel semacquire vs host std)
// ---------------------------------------------------------------------------

#[cfg(all(not(test), target_os = "none"))]
mod imp {
    use core::sync::atomic::AtomicI64;

    /// A counting semaphore backed by Plan R's `semacquire`/`semrelease`.
    #[derive(Debug)]
    pub struct Semaphore {
        val: AtomicI64,
    }

    impl Semaphore {
        #[must_use]
        pub const fn new(initial: i64) -> Self {
            Self {
                val: AtomicI64::new(initial),
            }
        }

        pub fn acquire(&self) {
            loop {
                if let Ok(true) = crate::semacquire(&self.val, true) {
                    return;
                }
            }
        }

        #[must_use]
        pub fn try_acquire(&self) -> bool {
            matches!(crate::semacquire(&self.val, false), Ok(true))
        }

        #[must_use]
        pub fn acquire_timeout(&self, ms: u64) -> bool {
            matches!(crate::tsemacquire(&self.val, ms), Ok(true))
        }

        pub fn release(&self, count: u64) {
            if count > 0 {
                let _ = crate::semrelease(&self.val, count);
            }
        }
    }
}

#[cfg(not(all(not(test), target_os = "none")))]
mod imp {
    extern crate std;

    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    /// Host fallback counting semaphore for `cargo test -p r`.
    #[derive(Debug)]
    pub struct Semaphore {
        lock: Mutex<i64>,
        cv: Condvar,
    }

    impl Semaphore {
        #[must_use]
        pub const fn new(initial: i64) -> Self {
            Self {
                lock: Mutex::new(initial),
                cv: Condvar::new(),
            }
        }

        pub fn acquire(&self) {
            let mut g = self.lock.lock().expect("semaphore lock poisoned");
            while *g <= 0 {
                g = self.cv.wait(g).expect("semaphore condvar poisoned");
            }
            *g -= 1;
        }

        #[must_use]
        pub fn try_acquire(&self) -> bool {
            let mut g = self.lock.lock().expect("semaphore lock poisoned");
            if *g > 0 {
                *g -= 1;
                true
            } else {
                false
            }
        }

        #[must_use]
        pub fn acquire_timeout(&self, ms: u64) -> bool {
            let mut g = self.lock.lock().expect("semaphore lock poisoned");
            if *g > 0 {
                *g -= 1;
                return true;
            }
            let (mut g, _) = self
                .cv
                .wait_timeout(g, Duration::from_millis(ms))
                .expect("semaphore condvar poisoned");
            if *g > 0 {
                *g -= 1;
                true
            } else {
                false
            }
        }

        pub fn release(&self, count: u64) {
            if count == 0 {
                return;
            }
            let mut g = self.lock.lock().expect("semaphore lock poisoned");
            #[allow(clippy::cast_possible_wrap)]
            {
                *g += count as i64;
            }
            self.cv.notify_all();
        }
    }
}

pub use imp::Semaphore;

/// Safe `CoW` `rfork` callable from a process that has active `RFMEM` threads.
///
/// Acquires `lib/r`'s global heap lock across `Sys::Rfork` and releases it
/// immediately in both parent and child, preventing the child from snapshotting
/// a locked allocator. The child should perform only syscalls and `exec`
/// without acquiring parent `r::thread::Mutex`es.
#[cfg(all(not(test), target_os = "none"))]
pub fn rfork_proc(flags: abi::RforkFlags) -> Result<u64, Error> {
    crate::heap::with_lock(|| crate::rfork(flags))
}

#[cfg(not(all(not(test), target_os = "none")))]
pub fn rfork_proc(_flags: abi::RforkFlags) -> Result<u64, Error> {
    Err(Error::from_text(b"rfork_proc unsupported on host"))
}

// ---------------------------------------------------------------------------
// Mutex<T>
// ---------------------------------------------------------------------------

/// A blocking mutual exclusion lock safe across `RFMEM` threads.
pub struct Mutex<T> {
    sem: Semaphore,
    data: UnsafeCell<T>,
}

impl<T> core::fmt::Debug for Mutex<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Mutex").finish_non_exhaustive()
    }
}

// SAFETY: Mutex synchronizes all access to `T` via `sem`.
unsafe impl<T: Send> Send for Mutex<T> {}
// SAFETY: Mutex guarantees exclusive access to `T` across threads.
unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self {
            sem: Semaphore::new(1),
            data: UnsafeCell::new(value),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.sem.acquire();
        MutexGuard { mutex: self }
    }

    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        if self.sem.try_acquire() {
            Some(MutexGuard { mutex: self })
        } else {
            None
        }
    }

    #[must_use]
    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

/// RAII guard for [`Mutex`].
pub struct MutexGuard<'a, T> {
    mutex: &'a Mutex<T>,
}

impl<T: core::fmt::Debug> core::fmt::Debug for MutexGuard<'_, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        (**self).fmt(f)
    }
}

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: We hold the mutex semaphore.
        unsafe { &*self.mutex.data.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: We hold exclusive access via the mutex semaphore.
        unsafe { &mut *self.mutex.data.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        self.mutex.sem.release(1);
    }
}

// ---------------------------------------------------------------------------
// Channel<T> and select_recv
// ---------------------------------------------------------------------------

/// Error returned by [`Channel::try_send`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrySendError<T> {
    Full(T),
    Closed(T),
}

/// Error returned by [`Channel::try_recv`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryRecvError {
    Empty,
    Closed,
}

struct ChanState<T> {
    queue: VecDeque<T>,
    cap: Option<usize>,
    closed: bool,
    recv_waiters: Vec<Arc<Semaphore>>,
    send_waiters: Vec<Arc<Semaphore>>,
}

impl<T> ChanState<T> {
    fn wake_one_recv(&mut self) {
        if let Some(w) = self.recv_waiters.pop() {
            w.release(1);
        }
    }

    fn wake_one_send(&mut self) {
        if let Some(w) = self.send_waiters.pop() {
            w.release(1);
        }
    }

    fn wake_all(&mut self) {
        for w in self.recv_waiters.drain(..) {
            w.release(1);
        }
        for w in self.send_waiters.drain(..) {
            w.release(1);
        }
    }
}

/// A typed, multi-producer multi-consumer channel.
pub struct Channel<T> {
    inner: Arc<Mutex<ChanState<T>>>,
}

impl<T> core::fmt::Debug for Channel<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Channel").finish_non_exhaustive()
    }
}

impl<T> Clone for Channel<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> Channel<T> {
    /// Creates an unbounded channel.
    #[must_use]
    pub fn unbounded() -> Self {
        Self::new_inner(None)
    }

    /// Creates a bounded channel holding at most `cap` buffered elements (at least 1).
    #[must_use]
    pub fn bounded(cap: usize) -> Self {
        Self::new_inner(Some(cap.max(1)))
    }

    fn new_inner(cap: Option<usize>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ChanState {
                queue: VecDeque::new(),
                cap,
                closed: false,
                recv_waiters: Vec::new(),
                send_waiters: Vec::new(),
            })),
        }
    }

    /// Sends `val`, blocking if the channel is bounded and full.
    /// Returns `Err(val)` if the channel is closed.
    pub fn send(&self, val: T) -> Result<(), T> {
        loop {
            let waiter = {
                let mut st = self.inner.lock();
                if st.closed {
                    return Err(val);
                }
                let has_room = st.cap.is_none_or(|c| st.queue.len() < c);
                if has_room {
                    st.queue.push_back(val);
                    st.wake_one_recv();
                    return Ok(());
                }
                let sem = Arc::new(Semaphore::new(0));
                st.send_waiters.push(Arc::clone(&sem));
                sem
            };
            waiter.acquire();
        }
    }

    /// Attempts to send `val` without blocking.
    pub fn try_send(&self, val: T) -> Result<(), TrySendError<T>> {
        let mut st = self.inner.lock();
        if st.closed {
            return Err(TrySendError::Closed(val));
        }
        if st.cap.is_some_and(|c| st.queue.len() >= c) {
            return Err(TrySendError::Full(val));
        }
        st.queue.push_back(val);
        st.wake_one_recv();
        Ok(())
    }

    /// Receives the next element, blocking until one is available or the
    /// channel is closed and drained.
    #[must_use]
    pub fn recv(&self) -> Option<T> {
        loop {
            let waiter = {
                let mut st = self.inner.lock();
                if let Some(v) = st.queue.pop_front() {
                    st.wake_one_send();
                    return Some(v);
                }
                if st.closed {
                    return None;
                }
                let sem = Arc::new(Semaphore::new(0));
                st.recv_waiters.push(Arc::clone(&sem));
                sem
            };
            waiter.acquire();
        }
    }

    /// Receives with a timeout in milliseconds; returns `None` on timeout or close.
    #[must_use]
    pub fn recv_timeout(&self, ms: u64) -> Option<T> {
        let waiter = {
            let mut st = self.inner.lock();
            if let Some(v) = st.queue.pop_front() {
                st.wake_one_send();
                return Some(v);
            }
            if st.closed {
                return None;
            }
            let sem = Arc::new(Semaphore::new(0));
            st.recv_waiters.push(Arc::clone(&sem));
            sem
        };
        if !waiter.acquire_timeout(ms) {
            // Remove stale waiter if still registered.
            let mut st = self.inner.lock();
            st.recv_waiters.retain(|w| !Arc::ptr_eq(w, &waiter));
            return st.queue.pop_front().inspect(|_| st.wake_one_send());
        }
        let mut st = self.inner.lock();
        st.queue.pop_front().inspect(|_| st.wake_one_send())
    }

    /// Attempts to receive without blocking.
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        let mut st = self.inner.lock();
        if let Some(v) = st.queue.pop_front() {
            st.wake_one_send();
            Ok(v)
        } else if st.closed {
            Err(TryRecvError::Closed)
        } else {
            Err(TryRecvError::Empty)
        }
    }

    /// Closes the channel and wakes all waiting senders and receivers.
    pub fn close(&self) {
        let mut st = self.inner.lock();
        st.closed = true;
        st.wake_all();
    }

    /// Whether the channel has been closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.lock().closed
    }
}

/// Waits until any channel in `chans` yields an item, returning `(index, value)`.
/// Returns `None` if `chans` is empty or every channel is closed and empty.
#[must_use]
pub fn select_recv<T>(chans: &[&Channel<T>]) -> Option<(usize, T)> {
    if chans.is_empty() {
        return None;
    }
    let sem = Arc::new(Semaphore::new(0));
    loop {
        let mut all_closed = true;
        for (idx, ch) in chans.iter().enumerate() {
            let mut st = ch.inner.lock();
            if let Some(v) = st.queue.pop_front() {
                st.wake_one_send();
                drop(st);
                // Detach our semaphore from any earlier channels we registered on.
                for prev in &chans[..idx] {
                    prev.inner.lock().recv_waiters.retain(|w| !Arc::ptr_eq(w, &sem));
                }
                return Some((idx, v));
            }
            if !st.closed {
                all_closed = false;
                if !st.recv_waiters.iter().any(|w| Arc::ptr_eq(w, &sem)) {
                    st.recv_waiters.push(Arc::clone(&sem));
                }
            }
        }
        if all_closed {
            return None;
        }
        sem.acquire();
        // Clean up registrations before next poll pass.
        for ch in chans {
            ch.inner.lock().recv_waiters.retain(|w| !Arc::ptr_eq(w, &sem));
        }
    }
}

// ---------------------------------------------------------------------------
// Thread spawning (Plan R rfork(RFPROC|RFMEM|RFNOWAIT) vs host std::thread)
// ---------------------------------------------------------------------------

struct JoinState<T> {
    done: Semaphore,
    result: Mutex<Option<T>>,
}

/// Handle to a spawned thread, returning its value on [`JoinHandle::join`].
pub struct JoinHandle<T> {
    pid: u64,
    state: Arc<JoinState<T>>,
}

impl<T> core::fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("JoinHandle")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl<T> JoinHandle<T> {
    /// OS process/thread id of the spawned thread (0 on host tests).
    #[must_use]
    pub fn pid(&self) -> u64 {
        self.pid
    }

    /// Blocks until the spawned thread finishes and returns its result.
    ///
    /// # Panics
    ///
    /// Panics if the thread exited without storing a result.
    #[allow(clippy::must_use_candidate)]
    pub fn join(self) -> T {
        self.state.done.acquire();
        self.state
            .result
            .lock()
            .take()
            .expect("spawned thread exited without producing a result")
    }
}

/// Spawns a new shared-memory thread running `f`.
///
/// On Plan R, this invokes `rfork(RFPROC | RFMEM | RFNOWAIT)`: the new thread
/// shares heap, globals, file descriptors, and namespace with the caller,
/// while receiving its own private copy of the stack segment.
#[cfg(all(not(test), target_os = "none"))]
pub fn spawn<T, F>(f: F) -> Result<JoinHandle<T>, Error>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    use alloc::boxed::Box;
    use core::mem::ManuallyDrop;

    use crate::RforkFlags as Fg;

    let state = Arc::new(JoinState {
        done: Semaphore::new(0),
        result: Mutex::new(None),
    });
    let child_state = Arc::clone(&state);
    // Keep the parent's Arc handle in ManuallyDrop across rfork so that even
    // if anything unexpected happens on the child's stack copy, the child never
    // decrements the parent's refcount.
    let parent_state = ManuallyDrop::new(state);
    let raw = Box::into_raw(Box::new((f, child_state)));

    match crate::rfork(Fg::PROC | Fg::MEM | Fg::NOWAIT) {
        Err(e) => {
            // SAFETY: Child was never created; parent reclaims both allocations.
            unsafe {
                drop(Box::from_raw(raw));
            }
            drop(ManuallyDrop::into_inner(parent_state));
            Err(e)
        }
        Ok(0) => {
            // SAFETY: Child exclusively owns `raw`. It never returns to the caller
            // and never touches `parent_state`.
            let (func, st) = unsafe { *Box::from_raw(raw) };
            let out = func();
            *st.result.lock() = Some(out);
            st.done.release(1);
            drop(st);
            crate::exits(None)
        }
        Ok(pid) => Ok(JoinHandle {
            pid,
            state: ManuallyDrop::into_inner(parent_state),
        }),
    }
}

#[cfg(not(all(not(test), target_os = "none")))]
pub fn spawn<T, F>(f: F) -> Result<JoinHandle<T>, Error>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    extern crate std;

    let state = Arc::new(JoinState {
        done: Semaphore::new(0),
        result: Mutex::new(None),
    });
    let child_state = Arc::clone(&state);
    let _ = std::thread::Builder::new()
        .spawn(move || {
            let out = f();
            *child_state.result.lock() = Some(out);
            child_state.done.release(1);
        })
        .map_err(|_| Error::from_text(b"thread spawn failed"))?;
    Ok(JoinHandle { pid: 0, state })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutex_channel_and_select_work() {
        let shared = Arc::new(Mutex::new(0u64));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let s = Arc::clone(&shared);
            handles.push(
                spawn(move || {
                    for _ in 0..100 {
                        *s.lock() += 1;
                    }
                    1u64
                })
                .expect("spawn"),
            );
        }
        let sum: u64 = handles.into_iter().map(JoinHandle::join).sum();
        assert_eq!(sum, 4);
        assert_eq!(*shared.lock(), 400);

        let c1: Channel<u32> = Channel::bounded(2);
        let c2: Channel<u32> = Channel::unbounded();
        let c1_tx = c1.clone();
        let c2_tx = c2.clone();
        let t = spawn(move || {
            c1_tx.send(10).expect("send 10");
            c2_tx.send(20).expect("send 20");
            c1_tx.close();
            c2_tx.close();
        })
        .expect("spawn tx");

        let mut got = Vec::new();
        while let Some(pair) = select_recv(&[&c1, &c2]) {
            got.push(pair);
        }
        t.join();
        got.sort_unstable();
        assert_eq!(got, alloc::vec![(0, 10), (1, 20)]);
    }
}
