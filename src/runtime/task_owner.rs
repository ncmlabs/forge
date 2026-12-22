// FORGE per-run owner — issue #636
// Owns admission, instance ids and tracked tasks for one run.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinHandle, JoinSet};
use uuid::Uuid;

use crate::runtime::event_bus::SharedEventBus;
use crate::runtime::instance_registry::SharedInstanceRegistry;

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

    pub async fn stop(
        &self,
        registry: &SharedInstanceRegistry,
        bus: Option<&SharedEventBus>,
        deadline: Duration,
    ) -> usize {
        let (owned_ids, was_stopped) = {
            let mut inner = lock_inner(&self.inner);
            let was_stopped = inner.admission == Admission::Stopped;
            inner.admission = Admission::Stopped;
            self.stopped.store(true, Ordering::SeqCst);
            for handle in inner.tasks.values() {
                handle.abort();
            }
            (std::mem::take(&mut inner.owned), was_stopped)
        };
        if was_stopped {
            return self.running();
        }

        if !owned_ids.is_empty() {
            let mut registry = registry.write().await;
            for id in &owned_ids {
                registry.unregister(id);
            }
        }

        if let Some(bus) = bus {
            if !owned_ids.is_empty() {
                let mut bus = bus.write().await;
                for id in &owned_ids {
                    bus.unsubscribe_instance(id);
                }
            }
        }

        let mut empty_rx = lock_inner(&self.inner).empty_tx.subscribe();
        let wait_deadline = tokio::time::Instant::now() + deadline;
        let outstanding = loop {
            let current = self.running();
            if current == 0 {
                break 0;
            }
            if tokio::time::Instant::now() >= wait_deadline {
                break current;
            }
            tokio::select! {
                _ = empty_rx.changed() => {}
                _ = tokio::time::sleep_until(wait_deadline) => {
                    break self.running();
                }
            }
        };

        if let Some(bus) = bus {
            let mut bus = bus.write().await;
            bus.prune_closed();
        }
        outstanding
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

    #[tokio::test]
    async fn close_normal_still_accepts_spawns() {
        let owner = RunOwner::new();
        owner.close_normal();
        assert_eq!(owner.admission(), Admission::ClosedNormal);
        let handle = owner.try_spawn(async { 1 }).expect("admitted");
        assert_eq!(handle.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn stop_unregisters_unsubscribes_owned_and_spares_foreign() {
        use crate::runtime::event_bus::{EventBus, EventPayload};
        use crate::runtime::instance_registry::InstanceRegistry;

        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = EventBus::new_shared(None);

        let owned_id = registry
            .write()
            .await
            .register("owned_agent", Some("owned_alias"));
        let foreign_id = registry.write().await.register("foreign_agent", None);

        let (foreign_tx, mut foreign_rx) = tokio::sync::mpsc::channel(4);
        let (owned_tx, mut owned_rx) = tokio::sync::mpsc::channel(4);
        {
            let mut bus_guard = bus.write().await;
            bus_guard.subscribe_into("Ping", "foreign_agent", None, foreign_tx);
            bus_guard.subscribe_instance_into("Ping", "owned_agent", owned_id, None, owned_tx);
        }

        let owner = RunOwner::new();
        assert!(owner.own_instance(owned_id));
        let _task = owner
            .try_spawn(std::future::pending::<()>())
            .expect("admitted");

        let outstanding = owner
            .stop(&registry, Some(&bus), Duration::from_secs(1))
            .await;
        assert_eq!(outstanding, 0);
        assert_eq!(owner.admission(), Admission::Stopped);
        assert!(owner.is_stopped());

        {
            let reg = registry.read().await;
            assert!(reg.get(&owned_id).is_none());
            assert!(reg.get(&foreign_id).is_some());
        }
        assert!(owner.owned_instances().is_empty());

        let payload = EventPayload {
            event_name: "Ping".to_string(),
            args: vec![],
            source_agent: "source".to_string(),
            fields: HashMap::new(),
        };
        let delivered = bus.read().await.publish(&payload);
        assert_eq!(delivered, 1);
        assert_eq!(foreign_rx.recv().await.unwrap().event_name, "Ping");
        assert!(owned_rx.try_recv().is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_reports_sync_blocked_task_and_second_stop_returns_same() {
        use crate::runtime::instance_registry::InstanceRegistry;

        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let owner = RunOwner::new();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let handle = owner
            .try_spawn(async move {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            })
            .unwrap();
        entered_rx.await.unwrap();

        let deadline = Duration::from_millis(200);
        let first = owner.stop(&registry, None, deadline).await;
        assert_eq!(first, 1);
        let second = tokio::time::timeout(
            Duration::from_millis(100),
            owner.stop(&registry, None, deadline),
        )
        .await
        .expect("second stop waited again");
        assert_eq!(second, 1);
        assert_eq!(owner.running(), 1);

        let _ = release_tx.send(());
        let _ = handle.await;
    }

    #[tokio::test]
    async fn stopping_one_owner_leaves_another_owner_running() {
        use crate::runtime::event_bus::{EventBus, EventPayload};
        use crate::runtime::instance_registry::InstanceRegistry;

        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = EventBus::new_shared(None);
        let first = RunOwner::new();
        let second = RunOwner::new();

        let first_id = registry.write().await.register("first_agent", None);
        let second_id = registry.write().await.register("second_agent", None);
        assert!(first.own_instance(first_id));
        assert!(second.own_instance(second_id));

        let (second_sub_tx, mut second_sub_rx) = tokio::sync::mpsc::channel(4);
        bus.write().await.subscribe_instance_into(
            "Ping",
            "second_agent",
            second_id,
            None,
            second_sub_tx,
        );

        let _first_task = first
            .try_spawn(std::future::pending::<()>())
            .expect("admitted");
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let second_task = second
            .try_spawn(async move {
                let _ = release_rx.await;
                5
            })
            .expect("admitted");
        assert_eq!(second.running(), 1);

        let outstanding = first
            .stop(&registry, Some(&bus), Duration::from_secs(1))
            .await;
        assert_eq!(outstanding, 0);

        assert_eq!(second.admission(), Admission::Open);
        assert!(!second.is_stopped());
        {
            let reg = registry.read().await;
            assert!(reg.get(&first_id).is_none());
            assert!(reg.get(&second_id).is_some());
        }
        assert_eq!(second.running(), 1);
        assert!(!second_task.is_finished());

        let extra = second
            .try_spawn(async { 9 })
            .expect("second owner can still spawn");
        assert_eq!(extra.await.unwrap(), 9);

        let payload = EventPayload {
            event_name: "Ping".to_string(),
            args: vec![],
            source_agent: "source".to_string(),
            fields: HashMap::new(),
        };
        assert_eq!(bus.read().await.publish(&payload), 1);
        assert!(second_sub_rx.recv().await.is_some());

        let _ = release_tx.send(());
        assert_eq!(second_task.await.unwrap(), 5);
        assert_eq!(second.running(), 0);
    }
}
