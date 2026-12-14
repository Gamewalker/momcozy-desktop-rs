//! Port of pkg/tuya/mqtt.go: the paho client on the mobile MQTT broker,
//! dispatching answers, candidates and disconnects by session id.
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use rumqttc::{
    AsyncClient, Event, EventLoop, Incoming, MqttOptions, NetworkOptions, Outgoing, QoS,
    SubscribeReasonCode, TlsConfiguration, Transport,
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::mqtt_camera::MqttCameraClient;
use crate::error::{Error, Result};
use crate::utils::{Waiter, lock};

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub(crate) struct MqttFrameHeader {
    #[serde(rename = "type")]
    pub(crate) typ: String,
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) sub_dev_id: String,
    #[serde(rename = "sessionid")]
    pub(crate) session_id: String,
    pub(crate) moto_id: String,
    #[serde(rename = "tid")]
    pub(crate) transaction_id: String,
    pub(crate) seq: i64,
    pub(crate) rtx: i64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub(crate) struct MqttFrame {
    pub(crate) header: MqttFrameHeader,
    #[serde(rename = "msg")]
    pub(crate) message: Option<Box<serde_json::value::RawValue>>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub(crate) struct MqttMessage {
    pub(crate) protocol: i64,
    pub(crate) pv: String,
    pub(crate) t: i64,
    pub(crate) data: MqttFrame,
}

pub(crate) struct MobileMqttConfig {
    pub(crate) username: String,
    pub(crate) password: String,
    pub(crate) client_id: String,
    pub(crate) subscribe_topic: String,
    pub(crate) uid: String,
    pub(crate) broker_url: String,
}

/// Outstanding QoS 1 publishes, so a publish can wait for its PUBACK the way
/// a paho token does.
#[derive(Default)]
struct Acks {
    queued: VecDeque<oneshot::Sender<Result<()>>>,
    inflight: HashMap<u16, oneshot::Sender<Result<()>>>,
    /// Set once the event loop ends; later publishes fail instead of waiting forever.
    closed: Option<Error>,
}

impl Acks {
    fn fail_all(&mut self, err: &Error) {
        self.closed = Some(err.clone());
        for tx in self
            .queued
            .drain(..)
            .chain(self.inflight.drain().map(|(_, tx)| tx))
        {
            let _ = tx.send(Err(err.clone()));
        }
    }
}

pub(crate) struct MqttClient {
    client: AsyncClient,
    pub(crate) uid: String,
    subscribe_topic: String,
    cameras: Mutex<HashMap<String, Arc<MqttCameraClient>>>,
    closed: AtomicBool,
    pub(crate) connected: Waiter,
    acks: Mutex<Acks>,
}

/// "ssl://host:8883" as paho accepts it.
fn parse_broker(url: &str) -> Result<(String, u16)> {
    let rest = url
        .split_once("://")
        .map(|(_, r)| r)
        .ok_or_else(|| errorf!("invalid broker URL"))?;
    let (host, port) = rest
        .rsplit_once(':')
        .ok_or_else(|| errorf!("invalid broker URL"))?;
    let port = port.parse().map_err(|_| errorf!("invalid broker URL"))?;
    Ok((host.to_string(), port))
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    // tls.Config{MinVersion: tls.VersionTLS12}: TLS 1.2 and 1.3.
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(crate::ring_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| errorf!("{}", e))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

impl MqttClient {
    /// NewMobileMqttClient connects (CONNACK within 10 s), then subscribes to
    /// the user topic; `connected` completes on SUBACK or on connection loss.
    pub(crate) fn new_mobile(config: &MobileMqttConfig) -> Result<Arc<MqttClient>> {
        let (host, port) = parse_broker(&config.broker_url)?;
        let mut opts = MqttOptions::new(config.client_id.clone(), host, port);
        opts.set_credentials(config.username.clone(), config.password.clone());
        opts.set_keep_alive(Duration::from_secs(60));
        opts.set_clean_session(true);
        // paho has no packet size limit; SDP answers exceed rumqttc's 10 KiB default.
        opts.set_max_packet_size(1 << 20, 1 << 20);
        opts.set_transport(Transport::tls_with_config(TlsConfiguration::Rustls(
            tls_config()?,
        )));
        let (client, mut eventloop) = AsyncClient::new(opts, 100);
        let mut net = NetworkOptions::new();
        net.set_connection_timeout(10);
        eventloop.set_network_options(net);

        // paho's ConnectTimeout (10 s) covers the whole connect, CONNACK included.
        crate::block_on(async {
            let connect = async {
                loop {
                    match eventloop.poll().await {
                        Ok(Event::Incoming(Incoming::ConnAck(_))) => return Ok(()),
                        Ok(_) => {}
                        Err(e) => return Err(Error::from(e)),
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(10), connect)
                .await
                .unwrap_or_else(|_| Err(errorf!("network Error : dial tcp: i/o timeout")))
        })??;

        let mqtt = Arc::new(MqttClient {
            client,
            uid: config.uid.clone(),
            subscribe_topic: config.subscribe_topic.clone(),
            cameras: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            connected: Waiter::default(),
            acks: Mutex::new(Acks::default()),
        });

        // Messages are handled in order on their own thread so a slow handler
        // never stalls the network loop that delivers PUBACKs.
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let weak = Arc::downgrade(&mqtt);
        std::thread::spawn(move || {
            while let Ok(payload) = rx.recv() {
                let Some(mqtt) = weak.upgrade() else { return };
                mqtt.consume(&payload);
            }
        });
        crate::runtime()?.spawn(Self::run(Arc::downgrade(&mqtt), eventloop, tx));
        Ok(mqtt)
    }

    async fn run(
        weak: std::sync::Weak<MqttClient>,
        mut eventloop: EventLoop,
        tx: mpsc::Sender<Vec<u8>>,
    ) {
        if let Some(c) = weak.upgrade() {
            c.on_connect();
        }
        loop {
            let event = eventloop.poll().await;
            let Some(c) = weak.upgrade() else { return };
            match event {
                Ok(Event::Incoming(Incoming::SubAck(ack))) => {
                    if ack
                        .return_codes
                        .iter()
                        .any(|code| matches!(code, SubscribeReasonCode::Failure))
                    {
                        c.connected.done(Some(errorf!("subscription refused")));
                    } else {
                        trace!("Subscribed");
                        c.connected.done(None);
                    }
                }
                Ok(Event::Incoming(Incoming::Publish(p))) => {
                    let _ = tx.send(p.payload.to_vec());
                }
                Ok(Event::Outgoing(Outgoing::Publish(pkid))) => {
                    let mut acks = lock(&c.acks);
                    if let Some(waiter) = acks.queued.pop_front() {
                        acks.inflight.insert(pkid, waiter);
                    }
                }
                Ok(Event::Incoming(Incoming::PubAck(ack))) => {
                    if let Some(waiter) = lock(&c.acks).inflight.remove(&ack.pkid) {
                        let _ = waiter.send(Ok(()));
                    }
                }
                Ok(Event::Outgoing(Outgoing::Disconnect)) => {
                    lock(&c.acks).fail_all(&errorf!("mqtt client disconnected"));
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    c.on_disconnect(Error::from(e));
                    return;
                }
            }
        }
    }

    pub(crate) fn stop(&self) {
        let _ = self.client.try_disconnect();
        self.closed.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_connected(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub(crate) fn add_camera_client(&self, session_id: &str, camera: Arc<MqttCameraClient>) {
        lock(&self.cameras).insert(session_id.to_string(), camera);
    }

    pub(crate) fn remove_camera_client(&self, session_id: &str) {
        lock(&self.cameras).remove(session_id);
    }

    fn on_connect(&self) {
        trace!("Connected to mqtt broker");
        trace!("Subscribing to topic: {}", self.subscribe_topic);
        if let Err(e) = self
            .client
            .try_subscribe(self.subscribe_topic.clone(), QoS::AtLeastOnce)
        {
            self.connected.done(Some(e.into()));
        }
    }

    fn on_disconnect(&self, err: Error) {
        lock(&self.acks).fail_all(&err);
        self.connected.done(Some(err));
        self.closed.store(true, Ordering::SeqCst);
    }

    /// Publish at QoS 1 and wait for the PUBACK, like `token.Wait()`.
    pub(crate) async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        {
            let mut acks = lock(&self.acks);
            if let Some(err) = &acks.closed {
                return Err(err.clone());
            }
            acks.queued.push_back(tx);
            if let Err(e) = self
                .client
                .try_publish(topic, QoS::AtLeastOnce, false, payload)
            {
                acks.queued.pop_back();
                return Err(e.into());
            }
        }
        rx.await
            .unwrap_or_else(|_| Err(errorf!("mqtt client disconnected")))
    }

    fn consume(&self, payload: &[u8]) {
        let msg: MqttMessage = match serde_json::from_slice(payload) {
            Ok(m) => m,
            Err(e) => {
                error!(err = e; "Failed to unmarshal mqtt message: %s");
                return;
            }
        };
        let session_id = msg.data.header.session_id.clone();
        let Some(camera) = lock(&self.cameras).get(&session_id).cloned() else {
            warn!("No camera client found for sessionId: {}", session_id);
            return;
        };
        match msg.data.header.typ.as_str() {
            "answer" => camera.on_mqtt_answer(&msg),
            "candidate" => camera.on_mqtt_candidate(&msg),
            "disconnect" => camera.on_mqtt_disconnect(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broker_url() {
        assert_eq!(
            parse_broker("ssl://m1.tuyaeu.com:8883").unwrap(),
            ("m1.tuyaeu.com".to_string(), 8883)
        );
        assert!(parse_broker("m1.tuyaeu.com").is_err());
    }
}
