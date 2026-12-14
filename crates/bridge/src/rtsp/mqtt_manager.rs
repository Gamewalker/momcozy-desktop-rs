//! Port of mqtt_manager.go: one MQTT connection per device, with backoff.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::Result;
use crate::tuya::{MobileMqttConfig, MobileSdkClient, MqttClient};
use crate::utils::lock;

const MQTT_BACKOFF_DELAYS: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
];

pub(crate) struct MqttManager {
    mobile_client: Arc<MobileSdkClient>,
    /// keyed by deviceId
    clients: Mutex<HashMap<String, Arc<MqttClient>>>,
}

impl MqttManager {
    pub(crate) fn new(mobile_client: Arc<MobileSdkClient>) -> Self {
        MqttManager {
            mobile_client,
            clients: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn get_client(&self, device_id: &str) -> Result<Arc<MqttClient>> {
        let mut clients = lock(&self.clients);
        if let Some(c) = clients.get(device_id)
            && c.is_connected()
        {
            trace!("Reusing existing MQTT client for device {}", device_id);
            return Ok(c.clone());
        }
        info!("Creating new MQTT client for device {}", device_id);
        let client = self.connect(device_id)?;
        clients.insert(device_id.to_string(), client.clone());
        Ok(client)
    }

    fn connect(&self, device_id: &str) -> Result<Arc<MqttClient>> {
        let mc = &self.mobile_client;
        let user_info = mc
            .get_user_info()
            .map_err(|e| errorf!("failed to get user info: {}", e))?;
        let config = mobile_mqtt_config(mc, &user_info.domain.mobile_mqtts_url);
        let mut last_err = None;
        for (attempt, delay) in MQTT_BACKOFF_DELAYS.iter().enumerate() {
            if attempt > 0 {
                info!(
                    "MQTT connect retry {}/{} for device {} in {:?}",
                    attempt + 1,
                    MQTT_BACKOFF_DELAYS.len(),
                    device_id,
                    delay
                );
                std::thread::sleep(*delay);
            }
            let client = match MqttClient::new_mobile(&config) {
                Ok(c) => c,
                Err(e) => {
                    warn!(err = e; "MQTT connect attempt {}/{} failed for device {}", attempt + 1, MQTT_BACKOFF_DELAYS.len(), device_id);
                    last_err = Some(e);
                    continue;
                }
            };
            if let Err(e) = client.connected.wait() {
                client.stop();
                warn!(err = e; "MQTT handshake attempt {}/{} failed for device {}", attempt + 1, MQTT_BACKOFF_DELAYS.len(), device_id);
                last_err = Some(e);
                continue;
            }
            info!("MQTT connected for device {}", device_id);
            return Ok(client);
        }
        Err(errorf!(
            "MQTT connect failed after {} attempts: {}",
            MQTT_BACKOFF_DELAYS.len(),
            last_err.map(|e| e.to_string()).unwrap_or_default()
        ))
    }

    pub(crate) fn stop(&self) {
        let mut clients = lock(&self.clients);
        for (device_id, client) in clients.drain() {
            info!("Closing MQTT client for device {}", device_id);
            client.stop();
        }
    }
}

/// The derived broker credentials, client id and topic for the mobile account.
pub(crate) fn mobile_mqtt_config(mc: &MobileSdkClient, mobile_mqtts_url: &str) -> MobileMqttConfig {
    MobileMqttConfig {
        username: mc.derive_mqtt_username(&mc.sid, &mc.ecode, &mc.partner_identity),
        password: mc.derive_mqtt_password(&mc.ecode),
        client_id: mc.derive_mqtt_client_id(&mc.uid),
        subscribe_topic: format!("/av/u/{}", mc.uid),
        uid: mc.uid.clone(),
        broker_url: format!("ssl://{mobile_mqtts_url}:8883"),
    }
}
