// FORGE per-run owner — issue #636
// Owns admission, instance ids and tracked tasks for one run.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinHandle, JoinSet};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Open,
    ClosedNormal,
    Stopped,
}

struct Inner {
    admission: Admission,
    owned: HashSet<Uuid>,
    tasks: HashMap<u64, AbortHandle>,
    next_task_id: u64,
    empty_tx: watch::Sender<usize>,
}

#[derive(Clone)]
pub struct RunOwner {
    inner: Arc<Mutex<Inner>>,
    stopped: Arc<AtomicBool>,
}

impl Default for RunOwner {
    fn default() -> Self {
        Self::new()
    }
}

fn lock_inner(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(|e| e.into_inner())
}

struct TaskGuard {
    inner: Arc<Mutex<Inner>>,
    id: u64,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        let mut inner = lock_inner(&self.inner);
        inner.tasks.remove(&self.id);
        let len = inner.tasks.len();
        inner.empty_tx.send_replace(len);
    }
}

struct TrackedFuture<T> {
    // Declared before the guard so the inner future is dropped first.
    fut: Pin<Box<dyn Future<Output = T> + Send>>,
    _guard: TaskGuard,
}

impl<T> Future for TrackedFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        self.get_mut().fut.as_mut().poll(cx)
    }
}

impl RunOwner {
    pub fn new() -> Self {
        let (empty_tx, _) = watch::channel(0);
        Self {
            inner: Arc::new(Mutex::new(Inner {
                admission: Admission::Open,
                owned: HashSet::new(),
                tasks: HashMap::new(),
                next_task_id: 0,
                empty_tx,
            })),
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn admission(&self) -> Admission {
        lock_inner(&self.inner).admission
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub fn close_normal(&self) {
        let mut inner = lock_inner(&self.inner);
        if inner.admission == Admission::Open {
            inner.admission = Admission::ClosedNormal;
        }
    }

    pub fn own_instance(&self, id: Uuid) -> bool {
        let mut inner = lock_inner(&self.inner);
        if inner.admission == Admission::Stopped {
            return false;
        }
        inner.owned.insert(id);
        true
    }

    pub fn forget_instance(&self, id: &Uuid) {
        lock_inner(&self.inner).owned.remove(id);
    }

    pub fn owned_instances(&self) -> Vec<Uuid> {
        lock_inner(&self.inner).owned.iter().copied().collect()
    }

    pub fn try_spawn<T: Send + 'static>(
        &self,
        fut: impl Future<Output = T> + Send + 'static,
    ) -> Option<JoinHandle<T>> {
        let mut inner = lock_inner(&self.inner);
        if inner.admission == Admission::Stopped {
            return None;
        }
        let id = inner.next_task_id;
        inner.next_task_id += 1;
        let guard = TaskGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        let tracked = TrackedFuture {
            fut: Box::pin(fut),
            _guard: guard,
        };
        let handle = tokio::spawn(tracked);
        inner.tasks.insert(id, handle.abort_handle());
        Some(handle)
    }

    pub fn try_spawn_in_set<T: Send + 'static>(
        &self,
        set: &mut JoinSet<T>,
        fut: impl Future<Output = T> + Send + 'static,
    ) -> bool {
        let mut inner = lock_inner(&self.inner);
        if inner.admission == Admission::Stopped {
            return false;
        }
        let id = inner.next_task_id;
        inner.next_task_id += 1;
        let guard = TaskGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        let tracked = TrackedFuture {
            fut: Box::pin(fut),
            _guard: guard,
        };
        let abort = set.spawn(tracked);
        inner.tasks.insert(id, abort);
        true
    }

    pub fn try_spawn_blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Option<JoinHandle<T>> {
        let mut inner = lock_inner(&self.inner);
        if inner.admission == Admission::Stopped {
            return None;
        }
        let id = inner.next_task_id;
        inner.next_task_id += 1;
        let guard = TaskGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        let handle = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            f()
        });
        inner.tasks.insert(id, handle.abort_handle());
        Some(handle)
    }

    pub fn running(&self) -> usize {
        lock_inner(&self.inner).tasks.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn completed_task_leaves_owner_empty() {
        let owner = RunOwner::new();
        let handle = owner.try_spawn(async { 7 }).expect("admitted");
        assert_eq!(owner.running(), 1);
        assert_eq!(handle.await.unwrap(), 7);
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn panicking_task_leaves_owner_empty() {
        let owner = RunOwner::new();
        let handle = owner.try_spawn(async { panic!("boom") }).unwrap();
        let err = handle.await.unwrap_err();
        assert!(err.is_panic());
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn abort_before_first_poll_leaves_owner_empty() {
        let owner = RunOwner::new();
        let polled = Arc::new(AtomicBool::new(false));
        let polled_in_task = polled.clone();
        let handle = owner
            .try_spawn(async move {
                polled_in_task.store(true, Ordering::SeqCst);
            })
            .unwrap();
        handle.abort();
        let err = handle.await.unwrap_err();
        assert!(err.is_cancelled());
        assert!(!polled.load(Ordering::SeqCst));
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn stopped_owner_refuses_spawn_without_polling_future() {
        let owner = RunOwner::new();
        {
            let mut inner = lock_inner(&owner.inner);
            inner.admission = Admission::Stopped;
            owner.stopped.store(true, Ordering::SeqCst);
        }
        assert!(owner.is_stopped());
        let polled = Arc::new(AtomicBool::new(false));
        let polled_in_task = polled.clone();
        let result = owner.try_spawn(async move {
            polled_in_task.store(true, Ordering::SeqCst);
        });
        assert!(result.is_none());
        tokio::task::yield_now().await;
        assert!(!polled.load(Ordering::SeqCst));
        assert_eq!(owner.running(), 0);
    }

    fn force_stopped(owner: &RunOwner) {
        let mut inner = lock_inner(&owner.inner);
        inner.admission = Admission::Stopped;
        owner.stopped.store(true, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn set_task_completes_and_leaves_owner_empty() {
        let owner = RunOwner::new();
        let mut set = JoinSet::new();
        assert!(owner.try_spawn_in_set(&mut set, async { 11 }));
        assert_eq!(owner.running(), 1);
        assert_eq!(set.join_next().await.unwrap().unwrap(), 11);
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn stopped_owner_refuses_set_spawn_without_polling_future() {
        let owner = RunOwner::new();
        force_stopped(&owner);
        let polled = Arc::new(AtomicBool::new(false));
        let polled_in_task = polled.clone();
        let mut set = JoinSet::new();
        let admitted = owner.try_spawn_in_set(&mut set, async move {
            polled_in_task.store(true, Ordering::SeqCst);
        });
        assert!(!admitted);
        tokio::task::yield_now().await;
        assert!(!polled.load(Ordering::SeqCst));
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn blocking_task_completes_and_leaves_owner_empty() {
        let owner = RunOwner::new();
        let handle = owner.try_spawn_blocking(|| 13).expect("admitted");
        assert_eq!(owner.running(), 1);
        assert_eq!(handle.await.unwrap(), 13);
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn panicking_blocking_task_leaves_owner_empty() {
        let owner = RunOwner::new();
        let handle = owner
            .try_spawn_blocking(|| -> () { panic!("blocking boom") })
            .unwrap();
        let err = handle.await.unwrap_err();
        assert!(err.is_panic());
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn stopped_owner_refuses_blocking_spawn_without_running_closure() {
        let owner = RunOwner::new();
        force_stopped(&owner);
        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_task = ran.clone();
        let result = owner.try_spawn_blocking(move || {
            ran_in_task.store(true, Ordering::SeqCst);
        });
        assert!(result.is_none());
        tokio::task::yield_now().await;
        assert!(!ran.load(Ordering::SeqCst));
        assert_eq!(owner.running(), 0);
    }
}
