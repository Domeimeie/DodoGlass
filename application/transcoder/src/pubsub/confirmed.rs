//! Publishing with the broker's confirmation, for job events and for handing
//! uploads back (ADR 0008: "no message, no work").
//!
//! rumqttc does not tell which PUBACK belongs to which publish call, only
//! packet ids. So each of the two gets a connection of its own (client ids
//! `<worker>-jobs`, `<worker>-handback`) with no other QoS 1 messages, sent one at a
//! time: the first publish the event loop reports after ours was handed over
//! is ours, and its PUBACK is the confirmation. On a timeout or a lost
//! connection the connection is dropped and a fresh one is made for the next
//! event, so nothing from an earlier attempt can be mistaken for a later one.
//! A message whose confirmation was lost may still have arrived: the asset
//! server handles every job event idempotently.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rumqttc::Outgoing;
use rumqttc::v5::mqttbytes::QoS;
use rumqttc::v5::mqttbytes::v5::{Packet, PubAckReason};
use rumqttc::v5::{AsyncClient, Event, EventLoop, MqttOptions};
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tracing::warn;

/// How long to wait for the broker's confirmation.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

pub struct ConfirmedPublisher {
    host: String,
    port: u16,
    client_id: String,
    connection: Mutex<Option<Connection>>,
}

struct Connection {
    client: AsyncClient,
    events: mpsc::UnboundedReceiver<Seen>,
    background: JoinHandle<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.background.abort();
    }
}

/// What the event loop reports to the waiting publisher.
enum Seen {
    Sent(u16),
    Confirmed(u16, PubAckReason),
    Lost(String),
}

impl ConfirmedPublisher {
    pub fn new(host: String, port: u16, client_id: String) -> Self {
        ConfirmedPublisher {
            host,
            port,
            client_id,
            connection: Mutex::new(None),
        }
    }

    /// Publishes `payload` on `topic` with QoS 1 and returns once the broker
    /// confirmed it, or with an error after [`CONFIRM_TIMEOUT`]. The reason is
    /// `Success`, or `NoMatchingSubscribers` if nobody received it.
    pub async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<PubAckReason> {
        let mut slot = self.connection.lock().await;
        // Lost while idle: start over.
        if slot.as_ref().is_some_and(|c| c.background.is_finished()) {
            *slot = None;
        }
        let connection = match slot.as_mut() {
            Some(connection) => connection,
            None => slot.insert(self.connect()),
        };
        let result = tokio::time::timeout(CONFIRM_TIMEOUT, send(connection, topic, payload))
            .await
            .unwrap_or_else(|_| Err(anyhow!("no confirmation from the broker within 10 s")));
        if result.is_err() {
            // Whatever is still under way on it must not answer the next event.
            *slot = None;
        }
        result
    }

    fn connect(&self) -> Connection {
        let mut options = MqttOptions::new(&self.client_id, &self.host, self.port);
        options
            .set_keep_alive(Duration::from_secs(30))
            .set_clean_start(true);
        let (client, eventloop) = AsyncClient::new(options, 8);
        let (tx, events) = mpsc::unbounded_channel();
        Connection {
            client,
            events,
            background: tokio::spawn(report(eventloop, tx)),
        }
    }
}

async fn send(connection: &mut Connection, topic: &str, payload: Vec<u8>) -> Result<PubAckReason> {
    while connection.events.try_recv().is_ok() {}
    connection
        .client
        .publish(topic, QoS::AtLeastOnce, false, payload)
        .await
        .context("cannot hand the message to the MQTT client")?;
    let mut ours = None;
    loop {
        match connection.events.recv().await {
            Some(Seen::Sent(pkid)) if ours.is_none() => ours = Some(pkid),
            Some(Seen::Confirmed(pkid, reason)) if Some(pkid) == ours => {
                return match reason {
                    PubAckReason::Success | PubAckReason::NoMatchingSubscribers => Ok(reason),
                    reason => bail!("the broker refused the message: {reason:?}"),
                };
            }
            Some(Seen::Lost(error)) => bail!("MQTT connection lost: {error}"),
            None => bail!("MQTT connection closed"),
            Some(_) => {}
        }
    }
}

/// Polls the event loop and reports publishes, confirmations and errors.
/// Stops at the first error: the connection is then replaced.
async fn report(mut eventloop: EventLoop, tx: mpsc::UnboundedSender<Seen>) {
    loop {
        let seen = match eventloop.poll().await {
            Ok(Event::Outgoing(Outgoing::Publish(pkid))) => Seen::Sent(pkid),
            Ok(Event::Incoming(Packet::PubAck(ack))) => Seen::Confirmed(ack.pkid, ack.reason),
            Ok(_) => continue,
            Err(e) => {
                warn!(error = %e, "MQTT connection for confirmed messages lost");
                let _ = tx.send(Seen::Lost(e.to_string()));
                return;
            }
        };
        if tx.send(seen).is_err() {
            return;
        }
    }
}
