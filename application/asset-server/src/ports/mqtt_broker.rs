//! The broker port over MQTT (version 5), on one connection with a
//! persistent session (ADR 0008), so the broker keeps job messages for the
//! asset server while it is down.
//!
//! ```text
//! $share/<group>/<ingest topic>       ← S3 events for uploads to `ingest`
//! $share/<group>/<jobs topic>         ← accepted, completed, failed
//! <workers topic>/+                   ← registrations; empty: the worker is gone
//! <transcode topic>                   → restarts {bucket, key, etag}
//! ```
//!
//! Uploads and job events come through the asset server's own group, so that
//! a second asset server would not handle each message twice. Registrations do
//! not: a shared subscription gets no retained messages on subscribing, and
//! they say who is registered after a (re)connect. (Only one asset server runs,
//! ADR 0002.) Messages are acknowledged by hand, once handled.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use dodoglass_ids::ObjectVersion;
use rumqttc::v5::AsyncClient;
use rumqttc::v5::mqttbytes::QoS;
use rumqttc::v5::mqttbytes::v5::Publish;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::broker::{BrokerMessage, BrokerMessages, Source, TranscodeTasks};
use super::mqtt_client;

const REQUEST_CAPACITY: usize = 64;

#[derive(Debug, Clone)]
pub struct MqttSettings {
    /// `mqtt://host:port` (or `tcp://`); the port defaults to 1883.
    pub broker: String,
    /// e.g. `dodoglass/ingest`
    pub ingest_topic: String,
    /// e.g. `dodoglass/jobs`
    pub jobs_topic: String,
    /// e.g. `dodoglass/workers`; each worker registers below it.
    pub workers_topic: String,
    /// e.g. `dodoglass/transcode`
    pub transcode_topic: String,
    /// Shared-subscription group, e.g. `assets`.
    pub group: String,
    /// Must stay the same across restarts, or the session is lost.
    pub client_id: String,
    /// How long the broker keeps the session after a disconnect.
    pub session_expiry: Duration,
}

pub struct MqttBroker {
    messages: mpsc::UnboundedReceiver<BrokerMessage>,
}

/// Publishes restarts on the same connection.
pub struct MqttTranscodeTasks {
    client: AsyncClient,
    topic: String,
}

impl MqttBroker {
    /// Connects (failing if the broker does not answer within 10 s),
    /// subscribes, and keeps the connection up in the background.
    pub async fn connect(settings: MqttSettings) -> Result<(MqttBroker, MqttTranscodeTasks)> {
        let shared = |topic: &str| format!("$share/{}/{topic}", settings.group);
        let subscriptions = vec![
            shared(&settings.ingest_topic),
            shared(&settings.jobs_topic),
            format!("{}/+", settings.workers_topic),
        ];
        let connection = mqtt_client::connect(
            &settings.broker,
            &settings.client_id,
            subscriptions,
            REQUEST_CAPACITY,
            settings.session_expiry,
        )
        .await?;

        let (tx, rx) = mpsc::unbounded_channel();
        let acks = Acks {
            client: connection.client.clone(),
            connection: Arc::new(AtomicU64::new(1)),
        };
        // In the same channel as the messages: what came before a reconnect
        // is handled before it.
        let _ = tx.send(BrokerMessage::connection(Source::Connected));
        let connection_changed = {
            let (counter, tx) = (acks.connection.clone(), tx.clone());
            move |connected| {
                let source = if connected {
                    counter.fetch_add(1, Ordering::Relaxed);
                    Source::Connected
                } else {
                    Source::Disconnected
                };
                let _ = tx.send(BrokerMessage::connection(source));
            }
        };
        let tasks = MqttTranscodeTasks {
            client: connection.client.clone(),
            topic: settings.transcode_topic.clone(),
        };
        tokio::spawn(connection.run(connection_changed, move |publish| {
            let topic = String::from_utf8_lossy(&publish.topic).into_owned();
            match source(&settings, &topic) {
                Some(source) => tx.send(acks.message(source, publish)).is_ok(),
                None => {
                    warn!(%topic, "message on an unexpected topic: ignored");
                    acks.message(Source::Jobs, publish).ack();
                    true
                }
            }
        }));
        Ok((MqttBroker { messages: rx }, tasks))
    }
}

/// Which subscription a message on `topic` came through.
fn source(settings: &MqttSettings, topic: &str) -> Option<Source> {
    if topic == settings.ingest_topic {
        Some(Source::Ingest)
    } else if topic == settings.jobs_topic {
        Some(Source::Jobs)
    } else {
        let worker = topic
            .strip_prefix(settings.workers_topic.as_str())?
            .strip_prefix('/')?;
        (!worker.is_empty() && !worker.contains('/')).then(|| Source::Worker(worker.into()))
    }
}

impl BrokerMessages for MqttBroker {
    async fn next(&mut self) -> Option<BrokerMessage> {
        self.messages.recv().await
    }
}

#[async_trait]
impl TranscodeTasks for MqttTranscodeTasks {
    async fn publish(&self, task: &ObjectVersion) -> Result<()> {
        self.client
            .publish(
                &self.topic,
                QoS::AtLeastOnce,
                false,
                serde_json::to_vec(task)?,
            )
            .await
            .context("cannot publish a restart (MQTT client closed)")
    }
}

struct Acks {
    client: AsyncClient,
    /// Counts connections: an ack is only valid on the connection its
    /// message came in on (packet ids start over after a reconnect; the
    /// broker sends unacknowledged messages of the session again).
    connection: Arc<AtomicU64>,
}

impl Acks {
    fn message(&self, source: Source, publish: Publish) -> BrokerMessage {
        let client = self.client.clone();
        let connection = self.connection.clone();
        let received_on = connection.load(Ordering::Relaxed);
        let payload = publish.payload.to_vec();
        BrokerMessage::new(source, payload, move || {
            if connection.load(Ordering::Relaxed) == received_on {
                if let Err(e) = client.try_ack(&publish) {
                    warn!(error = %e, "could not acknowledge MQTT message");
                }
            } else {
                debug!("not acknowledging: message came in on an earlier connection");
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topics_name_their_source() {
        let settings = MqttSettings {
            broker: "mqtt://localhost".into(),
            ingest_topic: "dodoglass/ingest".into(),
            jobs_topic: "dodoglass/jobs".into(),
            workers_topic: "dodoglass/workers".into(),
            transcode_topic: "dodoglass/transcode".into(),
            group: "assets".into(),
            client_id: "assets".into(),
            session_expiry: Duration::from_secs(86_400),
        };
        assert_eq!(source(&settings, "dodoglass/ingest"), Some(Source::Ingest));
        assert_eq!(source(&settings, "dodoglass/jobs"), Some(Source::Jobs));
        assert_eq!(
            source(&settings, "dodoglass/workers/host-42"),
            Some(Source::Worker("host-42".into()))
        );
        assert_eq!(source(&settings, "dodoglass/workers/"), None);
        assert_eq!(source(&settings, "dodoglass/workersx/a"), None);
        assert_eq!(source(&settings, "dodoglass/status"), None);
    }
}
