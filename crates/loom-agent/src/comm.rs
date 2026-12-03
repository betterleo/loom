//! FR-72: agent-to-agent communication protocol.
//!
//! Structured message passing between agents (parent ↔ child, peer ↔ peer)
//! over an in-process event bus. Messages are JSON-serializable, typed by
//! `MsgKind`, and routed by `SessionId`.
//!
//! Design:
//! - `AgentMessage` — the wire type (JSON-serializable envelope).
//! - `MessageBus` — in-process pub/sub bus (tokio broadcast + unbounded mpsc).
//! - `RpcHandle` — request/response correlation with timeout.
//! - `AgentEndpoint` — per-agent read/write interface to the bus.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use loom_core::ids::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, Mutex};

/// Message types that flow between agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MsgKind {
    /// A structured task assignment (parent → child).
    Task,
    /// A structured result report (child → parent).
    Result,
    /// A broadcast notification (any → all or any → specific).
    Notify,
    /// A direct question expecting an answer (request/response).
    Query,
    /// The answer to a Query.
    Reply,
    /// A cancellation signal.
    Cancel,
}

/// A single message on the bus.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessage {
    /// Globally unique message id (for deduplication and tracing).
    pub id: u64,
    pub kind: MsgKind,
    /// Sender's session id.
    pub from: SessionId,
    /// Recipient's session id. `None` = broadcast to all.
    pub to: Option<SessionId>,
    /// Correlation id: a `Reply` carries the `Query`'s id here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<u64>,
    pub payload: Value,
    pub sent_at: u64,
}

impl AgentMessage {
    pub fn new(kind: MsgKind, from: &SessionId, to: Option<&SessionId>, payload: Value) -> Self {
        static COUNTER: AtomicI64 = AtomicI64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst) as u64
            ^ (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64);
        Self {
            id,
            kind,
            from: from.clone(),
            to: to.map(|s| s.clone()),
            in_reply_to: None,
            payload,
            sent_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        }
    }

    pub fn reply(self, kind: MsgKind, to: &SessionId, payload: Value) -> Self {
        AgentMessage {
            kind,
            from: to.clone(),
            to: Some(self.from),
            in_reply_to: Some(self.id),
            payload,
            ..self
        }
    }
}

/// A per-agent endpoint on the message bus.
pub struct AgentEndpoint {
    session: SessionId,
    tx: broadcast::Sender<AgentMessage>,
    rx: Mutex<broadcast::Receiver<AgentMessage>>,
    /// Pending RPC responses (in_reply_to → oneshot sender).
    pending: Mutex<HashMap<u64, mpsc::UnboundedSender<AgentMessage>>>,
}

impl AgentEndpoint {
    pub fn session(&self) -> &SessionId {
        &self.session
    }

    /// Send a message. If `to` is `Some`, only that endpoint receives it.
    /// If `to` is `None`, all endpoints receive it (broadcast).
    pub async fn send(&self, msg: AgentMessage) -> Result<u64, ()> {
        match self.tx.send(msg) {
            Ok(n) => Ok(n as u64),
            Err(_) => Err(()),
        }
    }

    /// Receive the next message addressed to this endpoint.
    /// Blocks until a matching message arrives or the channel is closed.
    pub async fn recv(&self) -> Option<AgentMessage> {
        let mut rx = self.rx.lock().await;
        loop {
            match rx.recv().await {
                Ok(msg) => {
                    // Route: accept if addressed to us, or broadcast.
                    if msg.to.as_ref() == Some(&self.session) || msg.to.is_none() {
                        return Some(msg);
                    }
                    // Otherwise skip (another agent's message).
                }
                Err(_) => return None, // channel closed
            }
        }
    }

    /// Send a Query and wait for the matching Reply (with timeout).
    pub async fn rpc(
        &self,
        to: &SessionId,
        payload: Value,
        timeout_s: u64,
    ) -> Option<AgentMessage> {
        let msg = AgentMessage::new(MsgKind::Query, &self.session, Some(to), payload);
        let msg_id = msg.id;
        let (tx, rx) = mpsc::unbounded_channel();
        {
            let mut pending = self.pending.lock().await;
            pending.insert(msg_id, tx);
        }
        self.send(msg.clone()).await.ok()?;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_s),
            async {
                let mut rx = rx;
                while let Some(reply) = rx.recv().await {
                    if reply.in_reply_to == Some(msg_id) {
                        return Some(reply);
                    }
                }
                None
            },
        )
        .await;

        self.pending.lock().await.remove(&msg_id);
        result.ok().flatten()
    }

    /// Deliver a received message to any pending RPC waiter.
    /// Called by the bus or by the agent's receive loop after `recv()`.
    pub async fn deliver(&self, msg: &AgentMessage) {
        if let Some(in_reply) = msg.in_reply_to {
            let pending = self.pending.lock().await;
            if let Some(tx) = pending.get(&in_reply) {
                let _ = tx.send(msg.clone());
            }
        }
    }

    /// Receive a message and deliver it to any pending RPC waiter.
    /// Use this instead of bare `recv()` when RPC is in use.
    pub async fn recv_and_deliver(&self) -> Option<AgentMessage> {
        let msg = self.recv().await?;
        self.deliver(&msg).await;
        Some(msg)
    }
}

/// The in-process message bus. Agents register endpoints here.
pub struct MessageBus {
    tx: broadcast::Sender<AgentMessage>,
    endpoints: Mutex<HashMap<SessionId, Arc<AgentEndpoint>>>,
}

impl MessageBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            tx,
            endpoints: Mutex::new(HashMap::new()),
        }
    }

    /// Register a new agent endpoint. Returns a handle the agent uses to
    /// send/receive messages.
    pub async fn register(&self, session: SessionId) -> Arc<AgentEndpoint> {
        let rx = self.tx.subscribe();
        let endpoint = AgentEndpoint {
            session: session.clone(),
            tx: self.tx.clone(),
            rx: Mutex::new(rx),
            pending: Mutex::new(HashMap::new()),
        };
        let arc = Arc::new(endpoint);
        self.endpoints
            .lock()
            .await
            .insert(session, arc.clone());
        arc
    }

    /// Unregister an agent (frees the endpoint slot).
    pub async fn unregister(&self, session: &SessionId) {
        self.endpoints.lock().await.remove(session);
    }

    /// Number of registered agents.
    pub async fn agent_count(&self) -> usize {
        self.endpoints.lock().await.len()
    }

    /// Broadcast a notification to all registered agents.
    pub async fn broadcast(&self, from: &SessionId, payload: Value) {
        let msg = AgentMessage::new(MsgKind::Notify, from, None, payload);
        let _ = self.tx.send(msg);
    }
}

impl Default for MessageBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::ids::SessionId;

    fn sid(tag: &str) -> SessionId {
        SessionId::from(format!("test-{tag}"))
    }

    #[tokio::test]
    async fn send_and_recv_directed() {
        let bus = MessageBus::new();
        let a = bus.register(sid("a")).await;
        let b = bus.register(sid("b")).await;
        assert_eq!(bus.agent_count().await, 2);

        // A sends to B.
        let msg = AgentMessage::new(
            MsgKind::Task,
            a.session(),
            Some(b.session()),
            serde_json::json!({"task": "do something"}),
        );
        a.send(msg.clone()).await.unwrap();

        // B receives it.
        let received = b.recv().await.unwrap();
        assert_eq!(received.kind, MsgKind::Task);
        assert_eq!(received.from, *a.session());
        assert_eq!(received.to.as_ref().map(|s| s.as_str()), Some(b.session().as_str()));
        assert_eq!(received.payload["task"], "do something");
    }

    #[tokio::test]
    async fn broadcast_reaches_all() {
        let bus = MessageBus::new();
        let a = bus.register(sid("a")).await;
        let b = bus.register(sid("b")).await;
        let c = bus.register(sid("c")).await;

        bus.broadcast(a.session(), serde_json::json!({"event": "deploy"}))
            .await;

        // All three should receive it (broadcast = to: None).
        let ra = a.recv().await;
        let rb = b.recv().await;
        let rc = c.recv().await;
        assert!(ra.is_some());
        assert!(rb.is_some());
        assert!(rc.is_some());
        assert_eq!(ra.unwrap().payload["event"], "deploy");
    }

    #[tokio::test]
    async fn rpc_query_reply() {
        let bus = MessageBus::new();
        let a = bus.register(sid("a")).await;
        let b = bus.register(sid("b")).await;

        // B's handler: receive the Query, send a Reply back to A.
        let b_clone = b.clone();
        let a_session = a.session().clone();
        tokio::spawn(async move {
            // Keep draining until we get the Query.
            loop {
                match b_clone.recv().await {
                    Some(msg) if msg.kind == MsgKind::Query => {
                        let reply = msg.reply(
                            MsgKind::Reply,
                            &a_session,
                            serde_json::json!({"answer": 42}),
                        );
                        let _ = b_clone.send(reply).await;
                        break;
                    }
                    Some(_) => continue,
                    None => break,
                }
            }
        });

        // A's handler: receive the Reply, feed it to A's pending RPC.
        let a_clone = a.clone();
        tokio::spawn(async move {
            loop {
                match a_clone.recv().await {
                    Some(msg) if msg.kind == MsgKind::Reply => {
                        a_clone.deliver(&msg).await;
                        break;
                    }
                    Some(_) => continue,
                    None => break,
                }
            }
        });

        let result = a
            .rpc(b.session(), serde_json::json!({"question": "answer?"}), 5)
            .await;
        assert!(result.is_some(), "RPC should receive the Reply");
        let reply = result.unwrap();
        assert_eq!(reply.kind, MsgKind::Reply);
        assert_eq!(reply.payload["answer"], 42);
    }

    #[tokio::test]
    async fn rpc_timeout_returns_none() {
        let bus = MessageBus::new();
        let a = bus.register(sid("a")).await;
        let b = bus.register(sid("b")).await;

        // B never replies → timeout (1s is enough for the test).
        let start = std::time::Instant::now();
        let result = a
            .rpc(b.session(), serde_json::json!({"q": 1}), 1)
            .await;
        assert!(result.is_none());
        assert!(start.elapsed().as_secs() >= 1, "should have waited for the timeout");
    }

    #[test]
    fn msg_kind_serializes() {
        let v = serde_json::to_string(&MsgKind::Task).unwrap();
        assert_eq!(v, "\"task\"");
        let v = serde_json::to_string(&MsgKind::Query).unwrap();
        assert_eq!(v, "\"query\"");
    }

    #[test]
    fn agent_message_round_trip() {
        let from = sid("sender");
        let to = sid("receiver");
        let msg = AgentMessage::new(
            MsgKind::Result,
            &from,
            Some(&to),
            serde_json::json!({"status": "ok", "tokens": 128}),
        );
        let json = serde_json::to_string(&msg).unwrap();
        let back: AgentMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back.kind, MsgKind::Result);
        assert_eq!(back.from, from);
        assert_eq!(back.to, Some(to));
        assert_eq!(back.payload["tokens"], 128);
    }
}
