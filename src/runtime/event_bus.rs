// FORGE event bus — issue #19
// Typed broadcast event delivery with filtering.
// Principle VIII: every emit/delivery/failure is traced.
// Principle V: bounded channels, drop-on-full with trace (no silent loss).
// Principle II: event routing is deterministic; filters evaluated agent-side.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{mpsc, watch, RwLock};
use uuid::Uuid;

use crate::ast::{Expr, Spanned};
use crate::runtime::confidence::ConfidentValue;
use crate::runtime::executor::RuntimeError;
use crate::tracer::Tracer;

// ── Types ───────────────────────────────────────────────────────────────────

/// Payload delivered through the event bus.
#[derive(Debug, Clone)]
pub struct EventPayload {
    pub event_name: String,
    pub args: Vec<ConfidentValue>,
    pub source_agent: String,
    pub fields: HashMap<String, ConfidentValue>,
}

/// Metadata about a subscription (for introspection, no channel handle).
#[derive(Debug, Clone)]
pub struct SubscriptionInfo {
    pub event_name: String,
    pub agent_id: String,
    pub has_filter: bool,
}

/// A registered subscriber on the bus.
pub struct Subscriber {
    pub agent_id: String,
    /// Identity of the concrete agent instance behind this subscription.
    /// `agent_id` is the declaration name shared by every instance; this token
    /// lets a supervisor remove only the instance it stopped (#576).
    pub instance_id: Option<Uuid>,
    pub filter: Option<Spanned<Expr>>,
    pub sender: mpsc::Sender<EventPayload>,
    pub capacity: usize,
    /// Internal listeners (task history, statistics) are not inboxes: a full
    /// channel is traced, never recorded and not counted as not delivered.
    pub internal: bool,
}

/// The first event that did not fit a full inbox (#607). Kept in the bus until
/// the run ends, so a warden restart cannot clear it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverflowRecord {
    pub event: String,
    pub target: String,
    pub instance: Option<Uuid>,
    pub capacity: usize,
    pub delivered: usize,
    pub not_delivered: usize,
}

impl OverflowRecord {
    pub fn to_runtime_error(&self) -> RuntimeError {
        RuntimeError::InboxOverflow {
            event: self.event.clone(),
            target: self.target.clone(),
            instance: self.instance,
            capacity: self.capacity,
            delivered: self.delivered,
            not_delivered: self.not_delivered,
        }
    }
}

/// Result of one unrecorded publish (#607): the fan-out counts and the first
/// full inbox, if any, as the same `InboxOverflow` error the run reports.
#[derive(Debug, Clone, Default)]
pub struct PublishOutcome {
    pub delivered: usize,
    pub not_delivered: usize,
    pub overflow: Option<RuntimeError>,
}

#[derive(Debug, Clone)]
struct FullTarget {
    target: String,
    instance: Option<Uuid>,
    capacity: usize,
}

#[derive(Debug, Clone)]
struct ForwardResult {
    delivered: bool,
    full: Option<FullTarget>,
}

/// Central event bus for inter-agent communication.
pub struct EventBus {
    subscribers: HashMap<String, Vec<Subscriber>>,
    /// Routing table for system wiring: source_agent → list of target agents.
    /// When an event is published by a source agent, it is also forwarded
    /// to target agents that subscribe to that event name.
    routes: HashMap<String, Vec<String>>,
    tracer: Option<Tracer>,
    channel_capacity: usize,
    overflow_tx: watch::Sender<Option<OverflowRecord>>,
    overflow_rx: watch::Receiver<Option<OverflowRecord>>,
}

pub type SharedEventBus = Arc<RwLock<EventBus>>;

// ── Implementation ──────────────────────────────────────────────────────────

/// Capacity of the channels the bus hands out. An agent sizes its single
/// inbox (#575) with this too, so one inbox holds as much as one subscription
/// used to.
pub const DEFAULT_CHANNEL_CAPACITY: usize = 64;

/// Fixed channel size for internal statistics listeners (#607).
pub const INTERNAL_CHANNEL_CAPACITY: usize = 64;

impl EventBus {
    pub fn new(tracer: Option<Tracer>) -> Self {
        Self::new_with_capacity(tracer, DEFAULT_CHANNEL_CAPACITY)
    }

    pub fn new_with_capacity(tracer: Option<Tracer>, channel_capacity: usize) -> Self {
        let (overflow_tx, overflow_rx) = watch::channel(None);
        Self {
            subscribers: HashMap::new(),
            routes: HashMap::new(),
            tracer,
            channel_capacity: channel_capacity.max(1),
            overflow_tx,
            overflow_rx,
        }
    }

    pub fn new_shared(tracer: Option<Tracer>) -> SharedEventBus {
        Arc::new(RwLock::new(Self::new(tracer)))
    }

    pub fn new_shared_with_capacity(
        tracer: Option<Tracer>,
        channel_capacity: usize,
    ) -> SharedEventBus {
        Arc::new(RwLock::new(Self::new_with_capacity(
            tracer,
            channel_capacity,
        )))
    }

    /// Register a subscriber for an event. Returns the receiving channel.
    pub fn subscribe(
        &mut self,
        event_name: &str,
        agent_id: &str,
        filter: Option<Spanned<Expr>>,
    ) -> mpsc::Receiver<EventPayload> {
        let (tx, rx) = mpsc::channel(self.channel_capacity);
        self.subscribe_into_with_capacity(event_name, agent_id, filter, tx, self.channel_capacity);
        rx
    }

    /// Register a subscriber that delivers into a caller-owned channel.
    ///
    /// An agent points every one of its subscriptions at a single inbox
    /// (#575), so the bus keeps no per-subscription channel for it and the
    /// agent's loop has one ordered queue to read.
    pub fn subscribe_into(
        &mut self,
        event_name: &str,
        agent_id: &str,
        filter: Option<Spanned<Expr>>,
        sender: mpsc::Sender<EventPayload>,
    ) {
        self.subscribe_into_with_capacity(
            event_name,
            agent_id,
            filter,
            sender,
            self.channel_capacity,
        );
    }

    pub fn subscribe_into_with_capacity(
        &mut self,
        event_name: &str,
        agent_id: &str,
        filter: Option<Spanned<Expr>>,
        sender: mpsc::Sender<EventPayload>,
        capacity: usize,
    ) {
        self.push_subscriber(event_name, agent_id, None, filter, sender, capacity);
    }

    /// Register an internal listener (#607) with a fixed 64-event channel.
    /// Internal listeners are statistics, not agent inboxes: a full channel is
    /// traced as today but never recorded as a terminal overflow and not
    /// counted as an event that did not reach a subscriber.
    pub fn subscribe_internal(
        &mut self,
        event_name: &str,
        agent_id: &str,
    ) -> mpsc::Receiver<EventPayload> {
        let (tx, rx) = mpsc::channel(INTERNAL_CHANNEL_CAPACITY);
        self.subscribers
            .entry(event_name.to_string())
            .or_default()
            .push(Subscriber {
                agent_id: agent_id.to_string(),
                instance_id: None,
                filter: None,
                sender: tx,
                capacity: INTERNAL_CHANNEL_CAPACITY,
                internal: true,
            });
        rx
    }

    /// Register a subscription identified by a concrete agent instance.
    ///
    /// The declaration name in `agent_id` stays what routing and traces use;
    /// `instance_id` is what `unsubscribe_instance` matches.
    pub fn subscribe_instance_into(
        &mut self,
        event_name: &str,
        agent_id: &str,
        instance_id: Uuid,
        filter: Option<Spanned<Expr>>,
        sender: mpsc::Sender<EventPayload>,
    ) {
        self.subscribe_instance_into_with_capacity(
            event_name,
            agent_id,
            instance_id,
            filter,
            sender,
            self.channel_capacity,
        );
    }

    pub fn subscribe_instance_into_with_capacity(
        &mut self,
        event_name: &str,
        agent_id: &str,
        instance_id: Uuid,
        filter: Option<Spanned<Expr>>,
        sender: mpsc::Sender<EventPayload>,
        capacity: usize,
    ) {
        self.push_subscriber(
            event_name,
            agent_id,
            Some(instance_id),
            filter,
            sender,
            capacity,
        );
    }

    fn push_subscriber(
        &mut self,
        event_name: &str,
        agent_id: &str,
        instance_id: Option<Uuid>,
        filter: Option<Spanned<Expr>>,
        sender: mpsc::Sender<EventPayload>,
        capacity: usize,
    ) {
        self.subscribers
            .entry(event_name.to_string())
            .or_default()
            .push(Subscriber {
                agent_id: agent_id.to_string(),
                instance_id,
                filter,
                sender,
                capacity: capacity.max(1),
                internal: false,
            });
    }

    fn record_overflow(&self, record: OverflowRecord) {
        self.overflow_tx.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(record);
                true
            } else {
                false
            }
        });
    }

    /// A receiver for the first overflow recorded on this bus (#607). Taken
    /// while holding the bus read guard, then read without the bus lock so a
    /// locked bus cannot hide an overflow from a finishing run.
    pub fn overflow_watch(&self) -> watch::Receiver<Option<OverflowRecord>> {
        self.overflow_rx.clone()
    }

    /// The first overflow recorded on this bus, if any (#607).
    pub fn overflow_record(&self) -> Option<OverflowRecord> {
        self.overflow_rx.borrow().clone()
    }

    /// The terminal error for the first overflow recorded on this bus.
    pub fn overflow_error(&self) -> Option<RuntimeError> {
        self.overflow_record()
            .map(|record| record.to_runtime_error())
    }

    /// Remove every subscription belonging to one agent instance (#576).
    ///
    /// The warden calls this before awaiting an aborted task or spawning a
    /// replacement, so a stopped instance receives nothing more even while its
    /// task is still alive in a synchronous call. Other instances of the same
    /// declaration keep their subscriptions.
    pub fn unsubscribe_instance(&mut self, instance_id: &Uuid) {
        self.subscribers.retain(|_, subs| {
            subs.retain(|sub| sub.instance_id.as_ref() != Some(instance_id));
            !subs.is_empty()
        });
    }

    /// Forget subscribers whose receiver is gone: a retired agent (#576) or an
    /// aborted run loop. Without this the bus keeps `try_send`ing into dead
    /// channels and traces `subscriber disconnected` on every publish.
    pub fn prune_closed(&mut self) {
        self.subscribers.retain(|_, subs| {
            subs.retain(|sub| !sub.sender.is_closed());
            !subs.is_empty()
        });
    }

    /// Add a routing rule: events from `source_agent` are forwarded to `target_agent`.
    /// Used by SystemRuntime to implement wiring (e.g., `a >> b`).
    pub fn add_route(&mut self, source_agent: &str, target_agent: &str) {
        self.routes
            .entry(source_agent.to_string())
            .or_default()
            .push(target_agent.to_string());
    }

    /// Publish an event to all subscribers matching the event name.
    /// Also applies routing rules to downstream agents with matching event subscriptions.
    /// Filter evaluation is agent-side — the bus delivers to all name-matched subscribers.
    /// Returns the number of successful deliveries.
    pub fn publish(&self, payload: &EventPayload) -> usize {
        self.publish_inner(payload, true).delivered
    }

    /// Publish without recording a terminal overflow (#607): a full inbox is
    /// reported to the caller instead of stopping the server's run.
    pub fn publish_unrecorded(&self, payload: &EventPayload) -> PublishOutcome {
        self.publish_inner(payload, false)
    }

    fn publish_inner(&self, payload: &EventPayload, record_terminal: bool) -> PublishOutcome {
        let subs = match self.subscribers.get(&payload.event_name) {
            Some(s) => s,
            None => {
                if let Some(ref t) = self.tracer {
                    t.event_emit(&payload.source_agent, &payload.event_name, 0);
                }
                return PublishOutcome::default();
            }
        };

        let mut delivered = 0;
        let mut not_delivered = 0;
        let mut first_full: Option<FullTarget> = None;
        for sub in subs {
            match sub.sender.try_send(payload.clone()) {
                Ok(()) => {
                    if let Some(ref t) = self.tracer {
                        t.event_delivered(&payload.event_name, &sub.agent_id);
                    }
                    delivered += 1;
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    if !sub.internal {
                        not_delivered += 1;
                        if first_full.is_none() {
                            first_full = Some(FullTarget {
                                target: sub.agent_id.clone(),
                                instance: sub.instance_id,
                                capacity: sub.capacity,
                            });
                        }
                    }
                    if let Some(ref t) = self.tracer {
                        t.event_delivery_failed(&payload.event_name, &sub.agent_id, "channel full");
                    }
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    if let Some(ref t) = self.tracer {
                        t.event_delivery_failed(
                            &payload.event_name,
                            &sub.agent_id,
                            "subscriber disconnected",
                        );
                    }
                }
            }
        }

        // Apply routing rules: forward to downstream agents
        if let Some(targets) = self.routes.get(&payload.source_agent) {
            for target in targets {
                let result = self.forward_inner(payload, target);
                if result.delivered {
                    delivered += 1;
                } else if let Some(full) = result.full {
                    not_delivered += 1;
                    if first_full.is_none() {
                        first_full = Some(full);
                    }
                }
            }
        }

        let overflow = first_full.map(|full| OverflowRecord {
            event: payload.event_name.clone(),
            target: full.target,
            instance: full.instance,
            capacity: full.capacity,
            delivered,
            not_delivered,
        });
        if record_terminal {
            if let Some(record) = overflow.as_ref() {
                self.record_overflow(record.clone());
            }
        }

        if let Some(ref t) = self.tracer {
            t.event_emit(&payload.source_agent, &payload.event_name, delivered);
        }
        PublishOutcome {
            delivered,
            not_delivered,
            overflow: overflow.map(|record| record.to_runtime_error()),
        }
    }

    /// Forward an event to a specific agent by ID through a matching event subscription.
    /// Returns true if the agent subscribed to this event and the event was delivered.
    pub fn forward(&self, payload: &EventPayload, target_agent: &str) -> bool {
        let result = self.forward_inner(payload, target_agent);
        if let Some(full) = result.full.clone() {
            self.record_overflow(OverflowRecord {
                event: payload.event_name.clone(),
                target: full.target,
                instance: full.instance,
                capacity: full.capacity,
                delivered: 0,
                not_delivered: 1,
            });
        }
        result.delivered
    }

    fn forward_inner(&self, payload: &EventPayload, target_agent: &str) -> ForwardResult {
        let Some(subs) = self.subscribers.get(&payload.event_name) else {
            return ForwardResult {
                delivered: false,
                full: None,
            };
        };

        for sub in subs {
            if sub.agent_id == target_agent {
                match sub.sender.try_send(payload.clone()) {
                    Ok(()) => {
                        if let Some(ref t) = self.tracer {
                            t.event_delivered(&payload.event_name, target_agent);
                        }
                        return ForwardResult {
                            delivered: true,
                            full: None,
                        };
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        if let Some(ref t) = self.tracer {
                            t.event_delivery_failed(
                                &payload.event_name,
                                target_agent,
                                "forward failed",
                            );
                        }
                        return ForwardResult {
                            delivered: false,
                            full: (!sub.internal).then(|| FullTarget {
                                target: sub.agent_id.clone(),
                                instance: sub.instance_id,
                                capacity: sub.capacity,
                            }),
                        };
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        if let Some(ref t) = self.tracer {
                            t.event_delivery_failed(
                                &payload.event_name,
                                target_agent,
                                "forward failed",
                            );
                        }
                        return ForwardResult {
                            delivered: false,
                            full: None,
                        };
                    }
                }
            }
        }
        ForwardResult {
            delivered: false,
            full: None,
        }
    }

    /// Number of subscribers for a given event name.
    pub fn subscriber_count(&self, event_name: &str) -> usize {
        self.subscribers.get(event_name).map_or(0, |s| s.len())
    }

    /// Return metadata for all active subscriptions (for introspection).
    pub fn subscription_info(&self) -> Vec<SubscriptionInfo> {
        let mut info = Vec::new();
        for (event_name, subs) in &self.subscribers {
            for sub in subs {
                info.push(SubscriptionInfo {
                    event_name: event_name.clone(),
                    agent_id: sub.agent_id.clone(),
                    has_filter: sub.filter.is_some(),
                });
            }
        }
        info
    }

    /// Return the routing table (source_agent → [target_agents]).
    pub fn route_info(&self) -> &HashMap<String, Vec<String>> {
        &self.routes
    }

    /// Close the bus: drop all subscribers, closing their channels.
    /// Any agent `run()` loops will terminate when their receivers see closure.
    pub fn close(&mut self) {
        self.subscribers.clear();
    }
}

// ── Unit tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(name: &str, source: &str) -> EventPayload {
        EventPayload {
            event_name: name.to_string(),
            args: vec![],
            source_agent: source.to_string(),
            fields: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn subscribe_and_publish() {
        let mut bus = EventBus::new(None);
        let mut rx = bus.subscribe("Foo", "agent-a", None);
        let count = bus.publish(&payload("Foo", "agent-b"));
        assert_eq!(count, 1);
        let event = rx.recv().await.unwrap();
        assert_eq!(event.event_name, "Foo");
        assert_eq!(event.source_agent, "agent-b");
    }

    #[tokio::test]
    async fn publish_no_subscribers() {
        let bus = EventBus::new(None);
        let count = bus.publish(&payload("Foo", "agent-a"));
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn multiple_subscribers() {
        let mut bus = EventBus::new(None);
        let mut rx1 = bus.subscribe("Foo", "agent-a", None);
        let mut rx2 = bus.subscribe("Foo", "agent-b", None);
        let count = bus.publish(&payload("Foo", "agent-c"));
        assert_eq!(count, 2);
        assert!(rx1.recv().await.is_some());
        assert!(rx2.recv().await.is_some());
    }

    #[tokio::test]
    async fn different_events_isolated() {
        let mut bus = EventBus::new(None);
        let mut rx_foo = bus.subscribe("Foo", "agent-a", None);
        let mut rx_bar = bus.subscribe("Bar", "agent-b", None);

        bus.publish(&payload("Foo", "src"));
        bus.publish(&payload("Bar", "src"));

        let e1 = rx_foo.recv().await.unwrap();
        assert_eq!(e1.event_name, "Foo");
        let e2 = rx_bar.recv().await.unwrap();
        assert_eq!(e2.event_name, "Bar");
    }

    #[tokio::test]
    async fn forward_to_specific_agent() {
        let mut bus = EventBus::new(None);
        let mut rx_a = bus.subscribe("Foo", "agent-a", None);
        let mut rx_b = bus.subscribe("Foo", "agent-b", None);

        let ok = bus.forward(&payload("Foo", "src"), "agent-b");
        assert!(ok);

        // agent-b should have received it
        assert!(rx_b.recv().await.is_some());
        // agent-a should NOT have received it
        assert!(rx_a.try_recv().is_err());
    }

    #[tokio::test]
    async fn forward_unknown_agent() {
        let bus = EventBus::new(None);
        let ok = bus.forward(&payload("Foo", "src"), "nobody");
        assert!(!ok);
    }

    #[tokio::test]
    async fn channel_full_drops() {
        let mut bus = EventBus::new(None);
        bus.channel_capacity = 2;
        // Re-create with small capacity — subscribe uses channel_capacity at call time
        let (tx, mut rx) = mpsc::channel(2);
        bus.subscribers
            .entry("Foo".into())
            .or_default()
            .push(Subscriber {
                agent_id: "agent-a".into(),
                instance_id: None,
                filter: None,
                sender: tx,
                capacity: 2,
                internal: false,
            });

        // Fill channel
        bus.publish(&payload("Foo", "src"));
        bus.publish(&payload("Foo", "src"));
        // Third should drop
        let count = bus.publish(&payload("Foo", "src"));
        assert_eq!(count, 0);

        // Drain and verify only 2 arrived
        assert!(rx.recv().await.is_some());
        assert!(rx.recv().await.is_some());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn subscriber_count_empty() {
        let bus = EventBus::new(None);
        assert_eq!(bus.subscriber_count("Foo"), 0);
    }

    #[test]
    fn subscription_info_returns_all_subscriptions() {
        let mut bus = EventBus::new(None);
        let _rx1 = bus.subscribe("Foo", "agent-a", None);
        let _rx2 = bus.subscribe("Foo", "agent-b", None);
        let _rx3 = bus.subscribe("Bar", "agent-a", None);

        let mut info = bus.subscription_info();
        info.sort_by(|a, b| (&a.event_name, &a.agent_id).cmp(&(&b.event_name, &b.agent_id)));
        assert_eq!(info.len(), 3);
        assert_eq!(info[0].event_name, "Bar");
        assert_eq!(info[0].agent_id, "agent-a");
        assert!(!info[0].has_filter);
    }

    #[test]
    fn route_info_returns_routing_table() {
        let mut bus = EventBus::new(None);
        bus.add_route("inspector", "analyst");
        bus.add_route("inspector", "logger");

        let routes = bus.route_info();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes["inspector"], vec!["analyst", "logger"]);
    }

    #[test]
    fn subscriber_count_after_subscribe() {
        let mut bus = EventBus::new(None);
        let _rx = bus.subscribe("Foo", "agent-a", None);
        let _rx2 = bus.subscribe("Foo", "agent-b", None);
        assert_eq!(bus.subscriber_count("Foo"), 2);
        assert_eq!(bus.subscriber_count("Bar"), 0);
    }
}
