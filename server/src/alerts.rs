//! Optional webhook alerting for backup failures, S3 upload errors, WAL archive errors,
//! low disk headroom, and in-place production restores.

use std::time::Duration;

use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use serde::Serialize;
use sha2::Sha256;

use crate::state::KvistRuntimeConfig;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertSeverity {
    Info,
    Warning,
    Critical,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlertPayload<'a> {
    timestamp: String,
    service: &'static str,
    severity: AlertSeverity,
    event: &'a str,
    message: &'a str,
    metadata: serde_json::Value,
}

/// Send an operational alert to `KVIST_ALERT_WEBHOOK_URL` if configured.
/// Signs the JSON body with `X-Kvist-Signature-256: sha256=<hex>` when `KVIST_ALERT_WEBHOOK_SECRET` is set.
pub async fn send_alert(
    config: &KvistRuntimeConfig,
    severity: AlertSeverity,
    event: &str,
    message: &str,
    metadata: serde_json::Value,
) {
    let Some(ref url) = config.alert_webhook_url else {
        return;
    };

    let payload = AlertPayload {
        timestamp: Utc::now().to_rfc3339(),
        service: "kvist",
        severity,
        event,
        message,
        metadata,
    };

    let Ok(body) = serde_json::to_vec(&payload) else {
        return;
    };

    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return;
    };

    let mut req = client
        .post(url)
        .header("content-type", "application/json")
        .header("user-agent", "kvist-alerts/0.3");

    if let Some(ref secret) = config.alert_webhook_secret
        && let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes())
    {
        mac.update(&body);
        let sig = hex::encode(mac.finalize().into_bytes());
        req = req.header("x-kvist-signature-256", format!("sha256={sig}"));
    }

    match req.body(body).send().await {
        Ok(resp) if resp.status().is_success() => {
            tracing::debug!(event, status = %resp.status(), "delivered alert webhook");
        }
        Ok(resp) => {
            tracing::warn!(
                event,
                status = %resp.status(),
                "alert webhook returned non-2xx status"
            );
        }
        Err(err) => {
            // Who knows the URL of a webhook can post to it.
            let err = err.without_url();
            tracing::warn!(event, error = %err, "failed delivering alert webhook");
        }
    }
}
