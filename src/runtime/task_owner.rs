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
    tasks: HashMap<u64, Option<AbortHandle>>,
    cleanup_ids: HashSet<u64>,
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
        inner.cleanup_ids.remove(&self.id);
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

struct BlockingCall<F> {
    // Declared before the guard so the closure is dropped first.
    call: F,
    _guard: TaskGuard,
}

impl<T, F: FnOnce() -> T> BlockingCall<F> {
    fn run(self) -> T {
        (self.call)()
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
                cleanup_ids: HashSet::new(),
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

    pub fn pending_cleanup(&self) -> usize {
        lock_inner(&self.inner).owned.len()
    }

    pub fn seal(&self) {
        let mut inner = lock_inner(&self.inner);
        inner.admission = Admission::Stopped;
        self.stopped.store(true, Ordering::SeqCst);
        for (id, abort) in inner.tasks.iter() {
            if inner.cleanup_ids.contains(id) {
                continue;
            }
            if let Some(abort) = abort {
                abort.abort();
            }
        }
    }

    fn reserve_task(&self, cleanup: bool) -> Option<u64> {
        let mut inner = lock_inner(&self.inner);
        if !cleanup && inner.admission == Admission::Stopped {
            return None;
        }
        let id = inner.next_task_id;
        inner.next_task_id += 1;
        inner.tasks.insert(id, None);
        if cleanup {
            inner.cleanup_ids.insert(id);
        }
        Some(id)
    }

    fn cancel_reservation(&self, id: u64) {
        let mut inner = lock_inner(&self.inner);
        if inner.tasks.remove(&id).is_some() {
            inner.cleanup_ids.remove(&id);
            let len = inner.tasks.len();
            inner.empty_tx.send_replace(len);
        }
    }

    fn finish_spawn(&self, id: u64, abort: AbortHandle, abort_on_stopped: bool) {
        let mut inner = lock_inner(&self.inner);
        let stopped = inner.admission == Admission::Stopped;
        if let Some(slot) = inner.tasks.get_mut(&id) {
            if stopped && abort_on_stopped {
                abort.abort();
            }
            *slot = Some(abort);
        }
    }

    fn spawn_async<T: Send + 'static>(
        &self,
        fut: impl Future<Output = T> + Send + 'static,
        cleanup: bool,
    ) -> Option<JoinHandle<T>> {
        let id = self.reserve_task(cleanup)?;
        let runtime = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => runtime,
            Err(_) => {
                self.cancel_reservation(id);
                return None;
            }
        };
        let guard = TaskGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        let tracked = TrackedFuture {
            fut: Box::pin(fut),
            _guard: guard,
        };
        let handle = runtime.spawn(tracked);
        self.finish_spawn(id, handle.abort_handle(), !cleanup);
        Some(handle)
    }

    fn spawn_blocking_impl<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
        cleanup: bool,
    ) -> Option<JoinHandle<T>> {
        let id = self.reserve_task(cleanup)?;
        let runtime = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => runtime,
            Err(_) => {
                self.cancel_reservation(id);
                return None;
            }
        };
        let guard = TaskGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        let task = BlockingCall {
            call: f,
            _guard: guard,
        };
        let handle = runtime.spawn_blocking(move || task.run());
        self.finish_spawn(id, handle.abort_handle(), !cleanup);
        Some(handle)
    }

    pub fn try_spawn<T: Send + 'static>(
        &self,
        fut: impl Future<Output = T> + Send + 'static,
    ) -> Option<JoinHandle<T>> {
        self.spawn_async(fut, false)
    }

    pub fn try_spawn_in_set<T: Send + 'static>(
        &self,
        set: &mut JoinSet<T>,
        fut: impl Future<Output = T> + Send + 'static,
    ) -> bool {
        let Some(id) = self.reserve_task(false) else {
            return false;
        };
        if tokio::runtime::Handle::try_current().is_err() {
            self.cancel_reservation(id);
            return false;
        }
        let guard = TaskGuard {
            inner: Arc::clone(&self.inner),
            id,
        };
        let tracked = TrackedFuture {
            fut: Box::pin(fut),
            _guard: guard,
        };
        let abort = set.spawn(tracked);
        self.finish_spawn(id, abort, true);
        true
    }

    pub fn try_spawn_blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Option<JoinHandle<T>> {
        self.spawn_blocking_impl(f, false)
    }

    pub fn spawn_cleanup<T: Send + 'static>(
        &self,
        fut: impl Future<Output = T> + Send + 'static,
    ) -> Option<JoinHandle<T>> {
        self.spawn_async(fut, true)
    }

    pub fn spawn_cleanup_blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Option<JoinHandle<T>> {
        self.spawn_blocking_impl(f, true)
    }

    pub fn running(&self) -> usize {
        lock_inner(&self.inner).tasks.len()
    }

    /// Number of tracked cleanup tasks still running.
    pub fn cleanup_running(&self) -> usize {
        lock_inner(&self.inner).cleanup_ids.len()
    }

    pub async fn stop(
        &self,
        registry: &SharedInstanceRegistry,
        bus: Option<&SharedEventBus>,
        deadline: Duration,
    ) -> usize {
        let deadline_at = tokio::time::Instant::now() + deadline;
        self.seal();

        let pending: Vec<Uuid> = lock_inner(&self.inner).owned.iter().copied().collect();
        for id in pending {
            if !lock_inner(&self.inner).owned.contains(&id) {
                continue;
            }
            let Ok(mut registry_guard) =
                tokio::time::timeout_at(deadline_at, registry.write()).await
            else {
                break;
            };
            registry_guard.unregister(&id);
            drop(registry_guard);

            let unsubscribed = if let Some(bus) = bus {
                match tokio::time::timeout_at(deadline_at, bus.write()).await {
                    Ok(mut bus_guard) => {
                        bus_guard.unsubscribe_instance(&id);
                        true
                    }
                    Err(_) => false,
                }
            } else {
                true
            };
            if !unsubscribed {
                break;
            }
            lock_inner(&self.inner).owned.remove(&id);
        }

        let mut empty_rx = lock_inner(&self.inner).empty_tx.subscribe();
        let outstanding = loop {
            let current = self.running();
            if current == 0 {
                break 0;
            }
            if tokio::time::Instant::now() >= deadline_at {
                break current;
            }
            tokio::select! {
                _ = empty_rx.changed() => {}
                _ = tokio::time::sleep_until(deadline_at) => {
                    break self.running();
                }
            }
        };

        if let Some(bus) = bus {
            if let Ok(mut bus) = tokio::time::timeout_at(deadline_at, bus.write()).await {
                bus.prune_closed();
            }
        }
        outstanding + lock_inner(&self.inner).owned.len()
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
        owner.seal();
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
        owner.seal();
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
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let handle = owner
            .try_spawn_blocking(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                13
            })
            .expect("admitted");
        entered_rx.await.unwrap();
        assert_eq!(owner.running(), 1);
        let _ = release_tx.send(());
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
        owner.seal();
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
    async fn stop_waits_for_deadline_on_sync_blocked_task() {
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
        let start = tokio::time::Instant::now();
        let first = owner.stop(&registry, None, deadline).await;
        assert_eq!(first, 1);
        assert!(
            tokio::time::Instant::now() - start >= deadline,
            "stop returned before its deadline"
        );

        let start = tokio::time::Instant::now();
        let second = owner.stop(&registry, None, deadline).await;
        assert_eq!(second, 1);
        assert!(
            tokio::time::Instant::now() - start >= deadline,
            "second stop returned before its deadline"
        );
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

    #[test]
    fn try_spawn_on_shut_down_runtime_returns_without_hanging() {
        let owner = RunOwner::new();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime");
            let handle = runtime.handle().clone();
            drop(runtime);
            let state = handle.block_on(async move {
                let has_current = tokio::runtime::Handle::try_current().is_ok();
                let admitted = owner.try_spawn(async {}).is_some();
                (
                    has_current,
                    admitted,
                    owner.admission(),
                    owner.running(),
                    owner.is_stopped(),
                )
            });
            let _ = tx.send(state);
        });
        let (has_current, admitted, admission, running, stopped) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("try_spawn hung on a shut down runtime");
        assert!(has_current);
        assert!(admitted);
        assert_eq!(admission, Admission::Open);
        assert_eq!(running, 0);
        assert!(!stopped);
    }

    #[test]
    fn spawn_methods_without_runtime_return_refusal_without_panicking() {
        let owner = RunOwner::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_async = ran.clone();
        let ran_set = ran.clone();
        let ran_blocking = ran.clone();
        let ran_cleanup = ran.clone();
        let ran_cleanup_blocking = ran.clone();
        std::thread::spawn(move || {
            let async_refused = owner
                .try_spawn(async move {
                    ran_async.store(true, Ordering::SeqCst);
                })
                .is_none();
            let mut set = JoinSet::new();
            let set_refused = !owner.try_spawn_in_set(&mut set, async move {
                ran_set.store(true, Ordering::SeqCst);
            });
            let blocking_refused = owner
                .try_spawn_blocking(move || {
                    ran_blocking.store(true, Ordering::SeqCst);
                })
                .is_none();
            let cleanup_refused = owner
                .spawn_cleanup(async move {
                    ran_cleanup.store(true, Ordering::SeqCst);
                })
                .is_none();
            let cleanup_blocking_refused = owner
                .spawn_cleanup_blocking(move || {
                    ran_cleanup_blocking.store(true, Ordering::SeqCst);
                })
                .is_none();
            let _ = tx.send((
                async_refused,
                set_refused,
                blocking_refused,
                cleanup_refused,
                cleanup_blocking_refused,
                owner.running(),
            ));
        });
        let result = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("spawn method hung or panicked without a runtime");
        assert_eq!(result, (true, true, true, true, true, 0));
        assert!(!ran.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn stop_times_out_registry_cleanup_and_resumes_later() {
        use crate::runtime::event_bus::EventBus;
        use crate::runtime::instance_registry::InstanceRegistry;

        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = EventBus::new_shared(None);
        let id = registry.write().await.register("worker", None);
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        bus.write()
            .await
            .subscribe_instance_into("Ping", "worker", id, None, tx);

        let owner = RunOwner::new();
        assert!(owner.own_instance(id));
        let registry_guard = registry.write().await;

        let start = tokio::time::Instant::now();
        let outstanding = owner
            .stop(&registry, Some(&bus), Duration::from_millis(100))
            .await;
        assert_eq!(outstanding, 1);
        assert!(tokio::time::Instant::now() - start >= Duration::from_millis(100));
        assert_eq!(owner.pending_cleanup(), 1);
        assert_eq!(bus.read().await.subscriber_count("Ping"), 1);

        drop(registry_guard);
        let outstanding = owner
            .stop(&registry, Some(&bus), Duration::from_secs(1))
            .await;
        assert_eq!(outstanding, 0);
        assert_eq!(owner.pending_cleanup(), 0);
        assert!(registry.read().await.get(&id).is_none());
        assert_eq!(bus.read().await.subscriber_count("Ping"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_stop_keeps_pending_cleanup_for_later_stop() {
        use crate::runtime::event_bus::EventBus;
        use crate::runtime::instance_registry::InstanceRegistry;

        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = EventBus::new_shared(None);
        let id = registry.write().await.register("worker", None);
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        bus.write()
            .await
            .subscribe_instance_into("Ping", "worker", id, None, tx);

        let owner = RunOwner::new();
        assert!(owner.own_instance(id));
        let registry_guard = registry.write().await;
        let cancelled = tokio::time::timeout(
            Duration::from_millis(10),
            owner.stop(&registry, Some(&bus), Duration::from_secs(5)),
        )
        .await;
        assert!(cancelled.is_err());
        assert_eq!(owner.pending_cleanup(), 1);
        assert_eq!(bus.read().await.subscriber_count("Ping"), 1);

        drop(registry_guard);
        let outstanding = owner
            .stop(&registry, Some(&bus), Duration::from_secs(1))
            .await;
        assert_eq!(outstanding, 0);
        assert_eq!(owner.pending_cleanup(), 0);
        assert!(registry.read().await.get(&id).is_none());
        assert_eq!(bus.read().await.subscriber_count("Ping"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_times_out_bus_cleanup_and_keeps_id_pending() {
        use crate::runtime::event_bus::EventBus;
        use crate::runtime::instance_registry::InstanceRegistry;

        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = EventBus::new_shared(None);
        let id = registry.write().await.register("worker", None);
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        bus.write()
            .await
            .subscribe_instance_into("Ping", "worker", id, None, tx);

        let owner = RunOwner::new();
        assert!(owner.own_instance(id));
        let bus_guard = bus.write().await;
        let start = tokio::time::Instant::now();
        let outstanding = owner
            .stop(&registry, Some(&bus), Duration::from_millis(100))
            .await;
        assert_eq!(outstanding, 1);
        assert!(tokio::time::Instant::now() - start >= Duration::from_millis(100));
        assert_eq!(owner.pending_cleanup(), 1);
        assert!(registry.read().await.get(&id).is_none());

        drop(bus_guard);
        assert_eq!(bus.read().await.subscriber_count("Ping"), 1);
        let outstanding = owner
            .stop(&registry, Some(&bus), Duration::from_secs(1))
            .await;
        assert_eq!(outstanding, 0);
        assert_eq!(owner.pending_cleanup(), 0);
        assert_eq!(bus.read().await.subscriber_count("Ping"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_task_is_not_aborted_by_seal_and_stop_reports_it_outstanding() {
        use crate::runtime::instance_registry::InstanceRegistry;

        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let owner = RunOwner::new();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let handle = owner
            .spawn_cleanup(async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                42
            })
            .expect("cleanup admitted");
        started_rx.await.unwrap();
        owner.seal();
        assert_eq!(owner.running(), 1);

        let start = tokio::time::Instant::now();
        let outstanding = owner.stop(&registry, None, Duration::from_millis(50)).await;
        assert_eq!(outstanding, 1);
        assert_eq!(
            tokio::time::Instant::now() - start,
            Duration::from_millis(50)
        );

        let _ = release_tx.send(());
        assert_eq!(handle.await.unwrap(), 42);
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn cleanup_blocking_task_is_not_aborted_by_seal_and_is_awaited() {
        use crate::runtime::instance_registry::InstanceRegistry;

        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let owner = RunOwner::new();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let handle = owner
            .spawn_cleanup_blocking(move || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                11
            })
            .expect("cleanup admitted");
        entered_rx.recv().unwrap();
        owner.seal();

        let start = tokio::time::Instant::now();
        let outstanding = owner.stop(&registry, None, Duration::from_millis(50)).await;
        assert_eq!(outstanding, 1);
        assert!(tokio::time::Instant::now() - start >= Duration::from_millis(50));

        let _ = release_tx.send(());
        assert_eq!(handle.await.unwrap(), 11);
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn spawn_cleanup_after_seal_is_admitted() {
        let owner = RunOwner::new();
        owner.seal();
        let handle = owner
            .spawn_cleanup(async { 7 })
            .expect("cleanup admitted after seal");
        assert_eq!(handle.await.unwrap(), 7);
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn spawn_cleanup_blocking_after_seal_is_admitted() {
        let owner = RunOwner::new();
        owner.seal();
        let handle = owner
            .spawn_cleanup_blocking(|| 8)
            .expect("cleanup admitted after seal");
        assert_eq!(handle.await.unwrap(), 8);
        assert_eq!(owner.running(), 0);
    }

    #[tokio::test]
    async fn stop_prunes_closed_subscribers() {
        use crate::runtime::event_bus::EventBus;
        use crate::runtime::instance_registry::InstanceRegistry;

        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let bus = EventBus::new_shared(None);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        bus.write()
            .await
            .subscribe_into("Ping", "closed_agent", None, tx);
        drop(rx);
        assert_eq!(bus.read().await.subscriber_count("Ping"), 1);

        let owner = RunOwner::new();
        let outstanding = owner
            .stop(&registry, Some(&bus), Duration::from_secs(1))
            .await;
        assert_eq!(outstanding, 0);
        assert_eq!(bus.read().await.subscriber_count("Ping"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_wakes_when_last_task_ends_before_deadline() {
        use crate::runtime::instance_registry::InstanceRegistry;
        use std::future::Future;

        let registry: SharedInstanceRegistry =
            Arc::new(tokio::sync::RwLock::new(InstanceRegistry::new()));
        let owner = RunOwner::new();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let _handle = owner
            .spawn_cleanup(async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
            })
            .expect("cleanup admitted");
        started_rx.await.unwrap();

        let start = tokio::time::Instant::now();
        let mut stop_fut = Box::pin(owner.stop(&registry, None, Duration::from_secs(3600)));
        let mut first_poll = true;
        std::future::poll_fn(|cx| {
            if first_poll {
                first_poll = false;
                assert!(stop_fut.as_mut().poll(cx).is_pending());
            }
            std::task::Poll::Ready(())
        })
        .await;
        let _ = release_tx.send(());
        assert_eq!(stop_fut.await, 0);
        assert_eq!(tokio::time::Instant::now(), start);
    }

    #[tokio::test]
    async fn cleanup_running_counts_only_cleanup_tasks() {
        let owner = RunOwner::new();
        let normal = owner.try_spawn(async { 1 }).expect("admitted");
        assert_eq!(owner.cleanup_running(), 0);
        assert_eq!(normal.await.unwrap(), 1);

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let cleanup = owner
            .spawn_cleanup(async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
            })
            .expect("cleanup admitted");
        started_rx.await.unwrap();
        assert_eq!(owner.cleanup_running(), 1);

        let _ = release_tx.send(());
        cleanup.await.unwrap();
        assert_eq!(owner.cleanup_running(), 0);
    }

    #[test]
    fn blocking_call_drops_closure_before_guard() {
        use std::sync::atomic::AtomicUsize;

        let owner = RunOwner::new();
        let id = {
            let mut inner = lock_inner(&owner.inner);
            let id = inner.next_task_id;
            inner.next_task_id += 1;
            inner.tasks.insert(id, None);
            id
        };
        let seen = Arc::new(AtomicUsize::new(0));
        struct Probe {
            owner: RunOwner,
            seen: Arc<AtomicUsize>,
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                self.seen.store(self.owner.running(), Ordering::SeqCst);
            }
        }
        let probe = Probe {
            owner: owner.clone(),
            seen: Arc::clone(&seen),
        };
        let call = move || {
            let _ = &probe;
        };
        let guard = TaskGuard {
            inner: Arc::clone(&owner.inner),
            id,
        };
        let task = BlockingCall {
            call,
            _guard: guard,
        };
        assert_eq!(owner.running(), 1);
        drop(task);
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_eq!(owner.running(), 0);
    }
}
