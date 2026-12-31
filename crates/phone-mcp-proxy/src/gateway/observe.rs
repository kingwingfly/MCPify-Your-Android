//! Short-lived, read-only MCP probe for the signed-in desktop. Run on demand
//! while the panel is open, with no connection to an agent's session state.
use super::{ClientRole, PqcMtlsClient, Route};
use anyhow::{Context, Result, ensure};
use http::{HeaderMap, HeaderValue, Method};
use http_body_util::{BodyExt, Limited};
use phone_mcp_core::{
    desktop::{AdbLink, AppScope, Display, Phone, ProbeIssue, SubscriptionInfo, SubscriptionList},
    types::VirtualDisplayInfo,
};
use serde_json::{Value, json};
use std::time::Duration;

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
        identity: None,
        model: None,
        approval_pending: status["approval_pending"].as_bool().unwrap_or(false),
        approval: serde_json::from_value(status["approval"].clone()).ok(),
        display_access: serde_json::from_value(status["display_access"].clone()).ok(),
        acknowledge: status["acknowledge"].as_bool(),
        shared_conversations: status["shared_conversations"].as_bool(),
        chat_grants: None,
        app_scope: None,
        actions: None,
        viewer_access: None,
        viewer_destroy: None,
        battery_pct: status["battery_pct"]
            .as_u64()
            .filter(|p| *p <= 100)
            .map(|p| p as u8),
        charging: status["charging"].as_bool(),
        act_paused: status["act_paused"].as_bool().unwrap_or(false),
        displays,
    })
}

fn attach_identity(phone: &mut Phone, headers: &HeaderMap) {
    let Some(identity) = headers
        .get("x-prism-identity")
        .and_then(|v| v.to_str().ok())
        .filter(|name| phone_mcp_core::enrollment::validate_name(name).is_ok())
    else {
        return;
    };
    phone.identity = Some(identity.to_owned());
    let field = |key: &'static str| {
        let mut values = headers.get_all(key).iter();
        let first = values.next()?.to_str().ok()?;
        values.next().is_none().then_some(first)
    };
    let count = |s: &str| {
        s.parse::<u8>()
            .ok()
            .filter(|n| *n <= 64 && n.to_string() == s)
    };
    phone.app_scope = match field("x-prism-app-scope") {
        Some("global") => Some(AppScope::Global),
        Some(s) => count(s).map(AppScope::Listed),
        None => None,
    };
    phone.actions = field("x-prism-actions").and_then(|s| match s {
        "none" => Some(Vec::new()),
        tags if tags.len() <= 64 => tags
            .split(',')
            .map(|tag| serde_json::from_value(serde_json::Value::String(tag.into())).ok())
            .collect::<Option<Vec<_>>>()
            .filter(|v| v.len() <= 7),
        _ => None,
    });
    phone.viewer_access = field("x-prism-viewer")
        .and_then(|s| serde_json::from_value(serde_json::Value::String(s.into())).ok());
    phone.viewer_destroy = field("x-prism-viewer-destroy").and_then(|s| match s {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    });
    phone.chat_grants = field("x-prism-chat-grants")
        .and_then(count)
        .filter(|n| phone.shared_conversations == Some(*n > 0));
    phone.model = headers
        .get("x-prism-model")
        .and_then(|v| v.to_str().ok())
        .filter(|s| (1..=64).contains(&s.len()) && s.trim() == *s && !s.contains(char::is_control))
        .map(str::to_owned);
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
        let client = PqcMtlsClient::new(config, ClientRole::Readonly, false)?;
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
    let mut client = PqcMtlsClient::new(profile.config.clone(), ClientRole::Readonly, false)?;
    client.forward = profile.forward.clone();
    client.discovery = profile.discovery.clone();
    client.targets = Some(profile.targets.clone());
    Ok(client)
}

// Never send the list of conversation IDs, receipts or message data to GPUI.
fn subscription_summary(result: &Value) -> Result<SubscriptionList> {
    ensure!(result["isError"] != true, "subscriptions unavailable");
    let text = result["content"][0]["text"]
        .as_str()
        .context("missing subscriptions")?;
    let data: Value = serde_json::from_str(text)?;
    let items = data["subscriptions"]
        .as_array()
        .context("invalid subscription list")?;
    ensure!(items.len() <= 8, "too many subscriptions");
    let mut subscriptions = Vec::new();
    for item in items {
        let threads = item["conversations"].as_array().context("missing counts")?;
        ensure!(
            (1..=64).contains(&threads.len()),
            "invalid conversation count"
        );
        subscriptions.push(SubscriptionInfo {
            binding_id: serde_json::from_value(item["binding_id"].clone())?,
            name: item["subscription"]
                .as_str()
                .context("missing name")?
                .to_owned(),
            paused: item["paused"].as_bool().context("missing status")?,
            pending: item["pending"].as_u64().context("missing count")?,
            last_ack_ms: serde_json::from_value(item["last_ack_ms"].clone())?,
            gap: threads.iter().any(|t| t["gap"] == true),
        });
    }
    let list = SubscriptionList { subscriptions };
    ensure!(list.valid(), "invalid subscription names");
    Ok(list)
}

pub(super) async fn subscriptions(route: &Route) -> Result<SubscriptionList> {
    let _lease = route.renewal.try_read()?;
    let profile = &route.profile;
    // The saved export can already refer to a new phone before service restart.
    let still_current = || -> Result<()> {
        let saved = super::config::load(&profile.gateway_path)?;
        ensure!(
            saved.iter().any(|p| p.name == profile.name
                && p.path == profile.path
                && p.uid == profile.uid
                && p.access == profile.access
                && p.config == profile.config),
            "restart the Gateway to apply the saved route"
        );
        Ok(())
    };
    still_current()?;
    let client = reader(profile)?;
    let mut headers = HeaderMap::new();
    let result = async {
        initialize(&client, &mut headers).await?;
        let result = rpc(
            &client,
            &mut headers,
            json!({
                "jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"list_message_subscriptions","arguments":{}}
            }),
        )
        .await?;
        subscription_summary(&result)
    }
    .await;
    client.close_readonly_session(&headers).await;
    still_current()?;
    result
}

/// The caller holds a route lease. Authenticate a separate
/// read-only session before handing the sibling CLI a short-lived address.
pub(super) async fn verify_route(profile: &super::Profile) -> Result<std::net::SocketAddr> {
    let client = reader(profile)?;
    let mut headers = HeaderMap::new();
    let result = initialize(&client, &mut headers).await;
    client.close_readonly_session(&headers).await;
    result?;
    let active = client.conn.lock().await;
    Ok(active
        .as_ref()
        .context("no verified transport")?
        .target
        .addr)
}

pub(super) struct Probe {
    pub phone: Phone,
    pub lan: bool,
    pub adb_link: Option<AdbLink>,
}

fn connect_issue(error: anyhow::Error, connected: bool) -> ProbeIssue {
    use crate::DialFailure;
    if error.is::<tokio::time::error::Elapsed>() {
        return ProbeIssue::Timeout;
    }
    match error.downcast_ref::<DialFailure>() {
        Some(DialFailure::Adb) => ProbeIssue::Adb,
        Some(DialFailure::Handshake) => ProbeIssue::Handshake,
        // The peer can close a newly negotiated transport before MCP gets
        // a session, e.g. after revocation. The disconnect alone cannot
        // distinguish that decision from a transient service failure.
        None if connected || error.is::<crate::TransportInterrupted>() => ProbeIssue::Session,
        None => ProbeIssue::Unreachable,
    }
}

pub(super) async fn probe(route: &Route) -> Result<Probe, ProbeIssue> {
    let _lease = route.renewal.try_read().map_err(|_| ProbeIssue::Renewing)?;
    let profile = &route.profile;
    let client = reader(profile).map_err(|_| ProbeIssue::Profile)?;
    let mut headers = HeaderMap::new();
    let response = async {
        if let Err(error) = initialize(&client, &mut headers).await {
            return Err(connect_issue(error, client.conn.lock().await.is_some()));
        }
        let request = json!({
            "jsonrpc": "2.0", "id": 2, "method": "resources/read",
            "params": {"uri": "phone://status"}
        });
        let out = rpc(&client, &mut headers, request)
            .await
            .map_err(|_| ProbeIssue::Status)?;
        let text = out["contents"][0]["text"]
            .as_str()
            .ok_or(ProbeIssue::Status)?;
        let value = serde_json::from_str(text).map_err(|_| ProbeIssue::Status)?;
        summary(value).map_err(|_| ProbeIssue::Status)
    }
    .await;
    // Report the path used by the status request. Other clients can be on a
    // different transport, or switch while this probe is still in progress.
    let path = client.conn.lock().await.as_ref().map(|c| c.target.path);
    use phone_mcp_core::desktop::link::LinkPath;
    let lan = path == Some(LinkPath::Lan);
    client.close_readonly_session(&headers).await;
    let mut status = response?;
    // Keep owner metadata out of MCP. Older phones can still supply display status.
    if let Ok(Ok(res)) = tokio::time::timeout(
        Duration::from_secs(2),
        client.send_streaming(
            Method::HEAD,
            "/internal/identity",
            &HeaderMap::new(),
            Default::default(),
        ),
    )
    .await
        && res.status() == http::StatusCode::NO_CONTENT
    {
        attach_identity(&mut status, res.headers());
    }
    let mut adb_link = None;
    if let (Some(LinkPath::Adb(link)), Some(forward)) = (path, &profile.forward) {
        adb_link = Some(link);
        if status.battery_pct.is_none()
            && let Ok(Some((level, charging))) =
                tokio::time::timeout(Duration::from_secs(2), forward.battery()).await
        {
            status.battery_pct = Some(level);
            status.charging = Some(charging);
        }
    }
    Ok(Probe {
        phone: status,
        lan,
        adb_link,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_metadata_requires_a_bounded_identity_from_the_probe() {
        let mut phone =
            summary(json!({"identity":"ignored","model":"ignored","virtual_displays":[]})).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-prism-model", "Phone 1".parse().unwrap());
        headers.insert("x-prism-identity", "invalid/label".parse().unwrap());
        attach_identity(&mut phone, &headers);
        assert!(phone.identity.is_none() && phone.model.is_none());
        headers.insert("x-prism-identity", "laptop-1".parse().unwrap());
        attach_identity(&mut phone, &headers);
        assert_eq!(phone.identity.as_deref(), Some("laptop-1"));
        assert_eq!(phone.model.as_deref(), Some("Phone 1"));
        headers.insert("x-prism-model", "X".repeat(65).parse().unwrap());
        attach_identity(&mut phone, &headers);
        assert!(phone.model.is_none());
    }

    #[test]
    fn scope_counts_are_bounded_consistent_and_never_carry_names() {
        let mut phone =
            summary(json!({"virtual_displays":[], "shared_conversations":true})).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-prism-identity", "sample".parse().unwrap());
        for (scope, chats, expected, granted) in [
            ("global", "64", Some(AppScope::Global), Some(64)),
            ("0", "1", Some(AppScope::Listed(0)), Some(1)),
            ("2", "0", Some(AppScope::Listed(2)), None),
            ("PRIVATE", "-1", None, None),
            ("65", "65", None, None),
        ] {
            headers.insert("x-prism-app-scope", scope.parse().unwrap());
            headers.insert("x-prism-chat-grants", chats.parse().unwrap());
            attach_identity(&mut phone, &headers);
            assert_eq!((phone.app_scope, phone.chat_grants), (expected, granted));
        }
        headers.append("x-prism-app-scope", "global".parse().unwrap());
        attach_identity(&mut phone, &headers);
        assert!(phone.app_scope.is_none());
    }

    #[test]
    fn panel_subscriptions_only_expose_owner_progress_summaries() {
        let reply = |items: Value| {
            json!({"content":[{"type":"text","text":
            json!({"subscriptions":items,"title":"private"}).to_string()}]})
        };
        let item = json!({"binding_id":"b:0123456789abcdef0123456789abcdef","subscription":"reports_A","pending":3,"paused":true,"last_ack_ms":1000,
            "revision":"private","conversations":[{"conversation_id":"private","pending":3,"gap":true}]});
        let list = subscription_summary(&reply(json!([item]))).unwrap();
        assert_eq!(
            serde_json::to_value(list).unwrap(),
            json!({"subscriptions":[{
                "binding_id":"b:0123456789abcdef0123456789abcdef","name":"reports_A","pending":3,"paused":true,"last_ack_ms":1000,"gap":true
            }]})
        );
        assert!(subscription_summary(&reply(json!([item, item]))).is_err());
        assert!(subscription_summary(&reply(json!(vec![item.clone(); 9]))).is_err());
        for (key, value) in [
            ("subscription", json!("bad\nname")),
            ("binding_id", json!("bad")),
            ("pending", json!(-2)),
            ("conversations", json!([])),
        ] {
            let mut bad = item.clone();
            bad[key] = value;
            assert!(subscription_summary(&reply(json!([bad]))).is_err());
        }
        let mut denied = reply(json!([]));
        denied["isError"] = true.into();
        assert!(subscription_summary(&denied).is_err());
    }

    #[test]
    fn separates_message_reads_from_confirmation_and_missing_fields() {
        for (read, ack) in [(true, false), (true, true), (false, false)] {
            let phone = summary(json!({"virtual_displays":[], "shared_conversations":read,
                "acknowledge":ack, "shared_threads":["PRIVATE"]}))
            .unwrap();
            assert_eq!(phone.shared_conversations, Some(read));
            assert_eq!(phone.acknowledge, Some(ack));
            assert!(!serde_json::to_string(&phone).unwrap().contains("PRIVATE"));
        }
        let older = summary(json!({"virtual_displays":[], "shared_conversations":42})).unwrap();
        assert!(older.shared_conversations.is_none() && older.acknowledge.is_none());
    }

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
