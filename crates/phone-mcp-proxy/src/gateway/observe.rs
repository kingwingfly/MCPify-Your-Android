//! Short-lived, read-only MCP probe for the signed-in desktop. Run on demand
//! while the panel is open, with no connection to an agent's session state.
use super::{BiometricGate, ClientRole, PqcMtlsClient, Route};
use anyhow::{Context, Result, ensure};
use http::{HeaderMap, HeaderValue, Method};
use http_body_util::{BodyExt, Limited};
use phone_mcp_core::{
    desktop::{Display, Phone},
    types::VirtualDisplayInfo,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

fn label(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(80)
        .collect()
}

fn summary(status: Value) -> Result<Phone> {
    let list: Vec<VirtualDisplayInfo> = serde_json::from_value(status["virtual_displays"].clone())?;
    let displays = list
        .into_iter()
        .filter(|v| v.active)
        .filter_map(|v| {
            Some(Display {
                id: v.display_id.filter(|n| *n > 0)?,
                name: label(&v.name),
                app: v.app_label.or(v.foreground_pkg).map(|s| label(&s)),
                width: v.width,
                height: v.height,
                human_locked: v.human_locked,
                human_active: v.human_yield_remaining_ms > 0,
            })
        })
        .take(3)
        .collect();
    Ok(Phone {
        approval_pending: status["approval_pending"].as_bool().unwrap_or(false),
        approval: serde_json::from_value(status["approval"].clone()).ok(),
        battery_pct: status["battery_pct"]
            .as_u64()
            .filter(|p| *p <= 100)
            .map(|p| p as u8),
        charging: status["charging"].as_bool(),
        act_paused: status["act_paused"].as_bool().unwrap_or(false),
        displays,
    })
}

async fn rpc(client: &PqcMtlsClient, headers: &mut HeaderMap, body: Value) -> Result<Value> {
    let res = client
        .send_streaming(
            Method::POST,
            "/mcp/readonly",
            headers,
            serde_json::to_vec(&body)?.into(),
        )
        .await?;
    ensure!(res.status().is_success(), "status unavailable");
    if let Some(session) = res.headers().get("mcp-session-id") {
        headers.insert("mcp-session-id", session.clone());
    }
    let Some(id) = body.get("id") else {
        return Ok(Value::Null);
    };
    let content_type = res
        .headers()
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = Limited::new(res.into_body(), 512 * 1024)
        .collect()
        .await
        .map_err(|_| anyhow::anyhow!("invalid status reply"))?
        .to_bytes();
    crate::extract_jsonrpc_messages(&content_type, &bytes)
        .into_iter()
        .filter_map(|raw| serde_json::from_str::<Value>(&raw).ok())
        .find(|v| v.get("id") == Some(id) && v.get("result").is_some())
        .map(|mut v| v["result"].take())
        .context("status response missing")
}

async fn initialize(client: &PqcMtlsClient, headers: &mut HeaderMap) -> Result<()> {
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert(
        "accept",
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    let init = rpc(client, headers, json!({
        "jsonrpc":"2.0","method":"initialize","id":1,
        "params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"prism-gateway","version":env!("CARGO_PKG_VERSION")}}
    })).await?;
    let version = init["protocolVersion"]
        .as_str()
        .context("protocol version missing")?;
    headers.insert("mcp-protocol-version", HeaderValue::from_str(version)?);
    rpc(
        client,
        headers,
        json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
    )
    .await?;
    Ok(())
}

// Authenticate a new local forwarding endpoint before publishing it. Dial the
// supplied loopback port directly, with no ADB selector and no shared session.
pub(crate) fn verify_forward(
    mut config: crate::ProxyConfig,
    port: u16,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>> {
    Box::pin(async move {
        config.target_addr = format!("127.0.0.1:{port}");
        let client = PqcMtlsClient::new(
            config,
            ClientRole::Readonly,
            false,
            Arc::new(BiometricGate::new(true, Duration::ZERO)),
        )?;
        let mut headers = HeaderMap::new();
        let result =
            tokio::time::timeout(Duration::from_secs(12), initialize(&client, &mut headers)).await;
        client.close_readonly_session(&headers).await;
        result
            .context("ADB identity check timed out")?
            .context("USB or wireless device did not authenticate as the paired phone")
    })
}

fn reader(profile: &super::Profile) -> Result<PqcMtlsClient> {
    let mut client = PqcMtlsClient::new(
        profile.config.clone(),
        ClientRole::Readonly,
        false,
        Arc::new(BiometricGate::new(true, Duration::ZERO)),
    )?;
    client.forward = profile.forward.clone();
    client.discovery = profile.discovery.clone();
    Ok(client)
}

/// Renewal already holds the exclusive route lease. Authenticate a separate
/// read-only session before handing the sibling CLI a short-lived address.
pub(super) async fn renewal_target(profile: &super::Profile) -> Result<std::net::SocketAddr> {
    let client = reader(profile)?;
    let mut headers = HeaderMap::new();
    let result = initialize(&client, &mut headers).await;
    client.close_readonly_session(&headers).await;
    result?;
    profile
        .discovery
        .as_ref()
        .and_then(|d| d.active())
        .context("no verified transport")
}

pub(super) async fn probe(route: &Route) -> Result<Phone> {
    let _lease = route.renewal.try_read()?;
    let profile = &route.profile;
    let client = reader(profile)?;
    let mut headers = HeaderMap::new();
    let response = async {
        initialize(&client, &mut headers).await?;
        let out=rpc(&client,&mut headers,json!({"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"phone://status"}})).await?;
        let text = out["contents"][0]["text"].as_str().context("status missing")?;
        summary(serde_json::from_str(text)?)
    }.await;
    client.close_readonly_session(&headers).await;
    let mut status = response?;
    if status.battery_pct.is_none()
        && !profile
            .discovery
            .as_ref()
            .and_then(|d| d.active())
            .is_some_and(|a| !a.ip().is_loopback())
        && let Some(forward) = &profile.forward
        && let Ok(Some((level, charging))) =
            tokio::time::timeout(Duration::from_secs(2), forward.battery()).await
    {
        status.battery_pct = Some(level);
        status.charging = Some(charging);
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_only_display_metadata() {
        let status=summary(json!({"battery_pct":142,"foreground_pkg":"PRIVATE","unread_buffer_count":42,
            "virtual_displays":[{"name":"screen","active":true,"display_id":0,"idle_timeout_secs":15},
            {"name":"Test\n","display_id":8,"active":true,"idle_timeout_secs":1,"app_label":"Calculator","foreground_pkg":"PRIVATE"}]
        })).unwrap();
        assert_eq!(status.battery_pct, None);
        assert_eq!(status.displays.len(), 1);
        assert_eq!(status.displays[0].name, "Test");
        assert!(!serde_json::to_string(&status).unwrap().contains("PRIVATE"));
    }
}
