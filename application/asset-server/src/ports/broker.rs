//! The broker (ADR 0008): the messages the asset server takes, and the
//! restarts it publishes.
//!
//! - In: uploads (S3 events on `dodoglass/ingest`), job events on
//!   `dodoglass/jobs`, worker registrations and their last wills on
//!   `dodoglass/workers/<worker>`. The job listener takes them one at a time
//!   and acknowledges each once handled, so a message is delivered again if
//!   the asset server stops before that.
//! - Out: restarts, `{bucket, key, etag}` on `dodoglass/transcode`.
//!
//! MQTT in production ([`super::mqtt_broker`]), in memory in tests.

use std::future::Future;
use std::sync::Mutex;

use anyhow::Result;
use async_trait::async_trait;
use dodoglass_ids::ObjectVersion;
use tokio::sync::{mpsc, oneshot};

/// Where a message came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// `dodoglass/ingest`: an S3 event for new objects in `ingest`.
    Ingest,
    /// `dodoglass/jobs`: `accepted`, `completed` or `failed`.
    Jobs,
    /// `dodoglass/workers/<worker>`: a registration, or (empty) the worker is gone.
    Worker(String),
    /// Not a message: connected to the broker, at the start or again. The
    /// registrations it has follow; earlier ones no longer count.
    Connected,
    /// Not a message: the connection to the broker is lost.
    Disconnected,
}

/// One message from the broker.
pub struct BrokerMessage {
    pub source: Source,
    pub payload: Vec<u8>,
    ack: Box<dyn FnOnce() + Send>,
}

impl BrokerMessage {
    pub fn new(source: Source, payload: Vec<u8>, ack: impl FnOnce() + Send + 'static) -> Self {
        BrokerMessage {
            source,
            payload,
            ack: Box::new(ack),
        }
    }

    /// News about the connection, in order with the messages.
    pub fn connection(source: Source) -> Self {
        BrokerMessage::new(source, Vec::new(), || {})
    }

    /// Tells the broker the message is handled and need not come again.
    pub fn ack(self) {
        (self.ack)()
    }
}

pub trait BrokerMessages: Send + 'static {
    /// The next message; `None` when the source is closed.
    fn next(&mut self) -> impl Future<Output = Option<BrokerMessage>> + Send;
}

/// Publishes restarts on `dodoglass/transcode`.
#[async_trait]
pub trait TranscodeTasks: Send + Sync + 'static {
    async fn publish(&self, task: &ObjectVersion) -> Result<()>;
}

/// A message source fed from the same process (tests).
pub struct InMemoryBroker {
    messages: mpsc::UnboundedReceiver<BrokerMessage>,
}

/// Feeds an [`InMemoryBroker`].
#[derive(Clone)]
pub struct BrokerSender {
    messages: mpsc::UnboundedSender<BrokerMessage>,
}

impl InMemoryBroker {
    pub fn new() -> (BrokerSender, InMemoryBroker) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            BrokerSender { messages: tx },
            InMemoryBroker { messages: rx },
        )
    }
}

impl BrokerMessages for InMemoryBroker {
    async fn next(&mut self) -> Option<BrokerMessage> {
        self.messages.recv().await
    }
}

impl BrokerSender {
    /// Sends one message and returns once it has been acknowledged.
    ///
    /// Panics if the listener drops the message without acknowledging it.
    pub async fn send(&self, source: Source, payload: Vec<u8>) {
        let (acked, ack) = oneshot::channel();
        self.messages
            .send(BrokerMessage::new(source, payload, move || {
                let _ = acked.send(());
            }))
            .expect("the job listener is running");
        ack.await
            .expect("the job listener dropped the message without acknowledging it");
    }
}

/// Keeps the tasks it is given (tests).
#[derive(Default)]
pub struct RecordedTasks(Mutex<Vec<ObjectVersion>>);

impl RecordedTasks {
    pub fn all(&self) -> Vec<ObjectVersion> {
        self.0.lock().expect("lock poisoned").clone()
    }
}

#[async_trait]
impl TranscodeTasks for RecordedTasks {
    async fn publish(&self, task: &ObjectVersion) -> Result<()> {
        self.0.lock().expect("lock poisoned").push(task.clone());
        Ok(())
    }
}
