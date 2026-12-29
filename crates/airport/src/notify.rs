//! Best-effort notification delivery for watchlist alerts.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

/// Validate a webhook URL before issuing requests or starting a polling loop.
pub fn validate_webhook_url(url: &str) -> Result<reqwest::Url> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        bail!("webhook URL cannot be empty");
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http:///") || lower.starts_with("https:///") {
        bail!("webhook URL '{trimmed}' must include a host");
    }
    let parsed =
        reqwest::Url::parse(trimmed).with_context(|| format!("invalid webhook URL '{trimmed}'"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        scheme => {
            bail!("unsupported webhook URL scheme '{scheme}'; only http and https are allowed")
        }
    }
    if parsed.host_str().is_none() {
        bail!("webhook URL '{trimmed}' must include a host");
    }
    Ok(parsed)
}

pub async fn desktop(title: &str, body: &str) -> Result<()> {
    let title = title.to_string();
    let body = body.to_string();
    tokio::task::spawn_blocking(move || {
        notify_rust::Notification::new()
            .appname("hkia")
            .summary(&title)
            .body(&body)
            .show()
            .map(|_| ())
            .map_err(|error| anyhow!("desktop notification failed: {error}"))
    })
    .await
    .context("desktop notification task panicked")??;
    Ok(())
}

pub async fn webhook(url: &str, payload: &Value) -> Result<()> {
    let parsed = validate_webhook_url(url)?;
    let http = crate::proxy::apply_proxy(
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(15)),
    )
    .map_err(|error| anyhow!("{error}"))?
    .build()
    .context("building webhook client")?;
    let response = http
        .post(parsed.clone())
        .json(payload)
        .send()
        .await
        .with_context(|| format!("posting webhook to {parsed}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow!(
            "webhook returned HTTP {}: {}",
            status.as_u16(),
            body.chars().take(200).collect::<String>()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_webhook_url;

    #[test]
    fn accepts_http_and_https_webhooks() {
        assert!(validate_webhook_url("https://example.com/hook").is_ok());
        assert!(validate_webhook_url("http://127.0.0.1:8080/hook").is_ok());
    }

    #[test]
    fn rejects_invalid_or_non_http_webhooks() {
        assert!(validate_webhook_url("").is_err());
        assert!(validate_webhook_url("not a url").is_err());
        assert!(validate_webhook_url("file:///etc/passwd").is_err());
        assert!(validate_webhook_url("ftp://example.com/hook").is_err());
        assert!(validate_webhook_url("https:///no-host").is_err());
    }
}
