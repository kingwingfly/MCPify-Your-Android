use super::*;
use phone_mcp_core::{
    config::AllowedClients,
    pqc::{
        build_server_tls_config, extract_server_session_auth, generate_root_ca,
        generate_server_key_and_csr, issue_client_cert, verify_act_request,
        verify_and_sign_server_csr,
    },
};
use tokio_rustls::TlsAcceptor;

#[test]
fn parses_sse_and_json_responses() {
    let sse = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n";
    let msgs = extract_jsonrpc_messages("text/event-stream", sse);
    assert_eq!(msgs.len(), 1);
    assert!(msgs[0].contains("\"id\":1"));

    let json = b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}";
    let msgs2 = extract_jsonrpc_messages("application/json", json);
    assert_eq!(msgs2.len(), 1);
    assert!(msgs2[0].contains("\"id\":2"));
}

#[test]
fn incremental_sse_preserves_multibyte_cjk_split_across_chunks() {
    let full = "data: {\"text\":\"今天讨论了后量子加密\"}\n\n".as_bytes();
    // Find the 3-byte UTF-8 sequence for '后' (E5 90 8E) and split strictly inside it!
    let target = "后".as_bytes();
    let pos = full
        .windows(target.len())
        .position(|w| w == target)
        .expect("CJK char present");
    let split_at = pos + 2; // cuts between 0x90 and 0x8E

    let mut parser = IncrementalSseParser::default();
    assert!(parser.push_bytes(&full[..split_at]).is_empty());
    let msgs = parser.push_bytes(&full[split_at..]);
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0], "{\"text\":\"今天讨论了后量子加密\"}");
    assert!(!msgs[0].contains('\u{FFFD}'));
}

#[test]
fn wraps_non_2xx_http_errors_into_jsonrpc_for_stdio() {
    let req = r#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{}}"#;
    let wrapped = format_stdio_http_error(
        req,
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"error":"rate limit exceeded","status":429}"#,
    )
    .expect("must produce JSON-RPC error");
    let v: serde_json::Value = serde_json::from_str(&wrapped).unwrap();
    assert_eq!(v["jsonrpc"], "2.0");
    assert_eq!(v["id"], 42);
    assert_eq!(v["error"]["code"], -32000);
    assert!(v["error"]["message"].as_str().unwrap().contains("HTTP 429"));

    // Already-valid JSON-RPC error passes through intact
    let passthrough = format_stdio_http_error(
        req,
        StatusCode::BAD_REQUEST,
        r#"{"jsonrpc":"2.0","id":42,"error":{"code":-32600,"message":"invalid"}}"#,
    )
    .unwrap();
    assert!(passthrough.contains("-32600"));

    // Notification (no id) emits nothing to stdout
    let notif = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    assert!(format_stdio_http_error(notif, StatusCode::UNAUTHORIZED, "bad sig").is_none());
}

#[test]
fn act_biometric_policy_skips_discovery_and_gates_tools_call() {
    assert!(!act_request_requires_biometric(&Method::GET, b""));
    assert!(!act_request_requires_biometric(
        &Method::POST,
        br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#
    ));
    assert!(!act_request_requires_biometric(
        &Method::POST,
        br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
    ));
    assert!(!act_request_requires_biometric(
        &Method::POST,
        br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#
    ));
    assert!(!act_request_requires_biometric(
        &Method::POST,
        br#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#
    ));

    // Valid JSON-RPC 2.0 responses (no "method" field, e.g. passthrough elicitation replies) MUST NOT re-prompt
    assert!(!act_request_requires_biometric(
        &Method::POST,
        br#"{"jsonrpc":"2.0","id":77,"result":{"action":"accept","content":{"confirm":true}}}"#
    ));
    assert!(!act_request_requires_biometric(
        &Method::POST,
        br#"{"jsonrpc":"2.0","id":"req-9","error":{"code":-32601,"message":"not found"}}"#
    ));

    // All tool calls, DELETE, and unknown/malformed payloads MUST require biometric unlock
    assert!(act_request_requires_biometric(
        &Method::POST,
        br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"tap"}}"#
    ));
    assert!(act_request_requires_biometric(
        &Method::POST,
        br#"{"jsonrpc":"2.0","id":99}"#
    ));
    assert!(act_request_requires_biometric(&Method::DELETE, b""));
    assert!(act_request_requires_biometric(&Method::POST, b"not-json"));
    assert!(act_request_requires_biometric(
        &Method::POST,
        br#"{"jsonrpc":"2.0","id":5,"method":"custom/act"}"#
    ));
}

#[test]
fn elicitation_capability_injection_prompt_sanitization_and_schema_guard() {
    // 1) Capability injection when client omits `capabilities` or `capabilities.elicitation`
    let bare_init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#;
    let injected = maybe_inject_elicitation_capability(bare_init, ElicitationMode::LocalBiometric);
    let v: serde_json::Value = serde_json::from_str(&injected).unwrap();
    assert_eq!(
        v["params"]["capabilities"]["elicitation"],
        serde_json::json!({})
    );

    // Preserves sibling capabilities and existing elicitation object
    let existing_init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{"roots":{"listChanged":true},"elicitation":{"form":{}}}}}"#;
    let preserved =
        maybe_inject_elicitation_capability(existing_init, ElicitationMode::LocalBiometric);
    let vp: serde_json::Value = serde_json::from_str(&preserved).unwrap();
    assert_eq!(vp["params"]["capabilities"]["roots"]["listChanged"], true);
    assert_eq!(
        vp["params"]["capabilities"]["elicitation"]["form"],
        serde_json::json!({})
    );

    // Passthrough leaves initialize completely untouched
    assert_eq!(
        maybe_inject_elicitation_capability(bare_init, ElicitationMode::Passthrough),
        bare_init
    );

    // 2) Prompt sanitization strips control/BiDi chars, trims, caps at 220 Unicode chars, falls back on empty
    let dirty = serde_json::json!({
        "message": "  \x1b[31mConfirm\n\r\t\u{202E}send\0  message  "
    });
    let clean = sanitize_elicitation_prompt(Some(&dirty));
    assert!(!clean.chars().any(|c| c.is_control()));
    assert!(!clean.contains('\u{202E}'));
    assert!(clean.contains("Confirm") && clean.contains("send") && clean.contains("message"));

    let long_cjk = serde_json::json!({ "message": "确".repeat(300) });
    let capped = sanitize_elicitation_prompt(Some(&long_cjk));
    assert_eq!(capped.chars().count(), MAX_ELICITATION_PROMPT_CHARS);

    assert_eq!(
        sanitize_elicitation_prompt(Some(&serde_json::json!({"message": "\n\t  "}))),
        DEFAULT_ELICITATION_PROMPT
    );
    assert_eq!(
        sanitize_elicitation_prompt(None),
        DEFAULT_ELICITATION_PROMPT
    );

    // 3) Schema guard allows standard ActConfirmForm & empty schema, rejects unknown required fields
    assert!(is_boolean_confirm_schema(None));
    assert!(is_boolean_confirm_schema(Some(&serde_json::json!({
        "requestedSchema": {
            "type": "object",
            "properties": { "confirm": { "type": "boolean" } },
            "required": ["confirm"]
        }
    }))));
    assert!(!is_boolean_confirm_schema(Some(&serde_json::json!({
        "requestedSchema": {
            "type": "object",
            "properties": { "confirm": { "type": "boolean" }, "secret": { "type": "string" } },
            "required": ["confirm", "secret"]
        }
    }))));
    assert!(!is_boolean_confirm_schema(Some(&serde_json::json!({
        "requestedSchema": {
            "type": "object",
            "properties": { "confirm": { "type": "string" } },
            "required": ["confirm"]
        }
    }))));

    // 4) Resolution precedence: Readonly always passthrough; Act CLI > TOML > platform default
    assert_eq!(
        resolve_elicitation_mode(
            ClientRole::Readonly,
            Some(CliElicitationMode::LocalBiometric),
            Some(ElicitationMode::LocalBiometric)
        ),
        ElicitationMode::Passthrough
    );
    assert_eq!(
        resolve_elicitation_mode(
            ClientRole::Act,
            Some(CliElicitationMode::Passthrough),
            Some(ElicitationMode::LocalBiometric)
        ),
        ElicitationMode::Passthrough
    );
    assert_eq!(
        resolve_elicitation_mode(ClientRole::Act, None, Some(ElicitationMode::Passthrough)),
        ElicitationMode::Passthrough
    );
    assert_eq!(
        resolve_elicitation_mode(ClientRole::Act, None, None),
        ElicitationMode::platform_default()
    );
}

#[tokio::test]
async fn h2_alpn_and_server_pin_rejection_work() {
    let ca = generate_root_ca("Proxy Test CA", 365).unwrap();
    let (srv_key, csr) =
        generate_server_key_and_csr("cas.phone-mcp.internal", &["cas.phone-mcp.internal".into()])
            .unwrap();
    let (srv_cert, srv_fp_hex) =
        verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
    let (cli_cert, cli_key, _) = issue_client_cert(
        "client-readonly",
        ClientRole::Readonly,
        &ca.ca_key_pem,
        &ca.ca_meta,
        90,
    )
    .unwrap();

    let srv_cfg = build_server_tls_config(
        ca.ca_cert_pem.as_bytes(),
        srv_cert.as_bytes(),
        srv_key.as_bytes(),
    )
    .unwrap();

    let good_pin = parse_sha384_hex(&srv_fp_hex).unwrap();
    let good_cli = build_client_tls_config(
        ca.ca_cert_pem.as_bytes(),
        cli_cert.as_bytes(),
        cli_key.as_bytes(),
        good_pin,
    )
    .unwrap();

    let (s_io, c_io) = tokio::io::duplex(64 * 1024);
    let acc = TlsAcceptor::from(srv_cfg.clone());
    let srv_task = tokio::spawn(async move { acc.accept(s_io).await.unwrap() });
    let cli_tls = TlsConnector::from(good_cli)
        .connect(
            ServerName::try_from("cas.phone-mcp.internal").unwrap(),
            c_io,
        )
        .await
        .unwrap();
    assert_eq!(cli_tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
    let _ = srv_task.await.unwrap();

    let mut bad_pin = good_pin;
    bad_pin[0] ^= 0xff;
    let bad_cli = build_client_tls_config(
        ca.ca_cert_pem.as_bytes(),
        cli_cert.as_bytes(),
        cli_key.as_bytes(),
        bad_pin,
    )
    .unwrap();
    let (s_io2, c_io2) = tokio::io::duplex(64 * 1024);
    let acc2 = TlsAcceptor::from(srv_cfg);
    let _srv_task2 = tokio::spawn(async move {
        let _ = acc2.accept(s_io2).await;
    });
    let res = TlsConnector::from(bad_cli)
        .connect(
            ServerName::try_from("cas.phone-mcp.internal").unwrap(),
            c_io2,
        )
        .await;
    assert!(res.is_err());
}

#[tokio::test]
async fn act_signed_h2_bidirectional_elicitation_and_progress_roundtrip() {
    use hyper::body::{Body, Frame};
    use std::pin::Pin;
    use std::task::{Context as TaskContext, Poll};

    struct ChannelBody(tokio::sync::mpsc::Receiver<Frame<Bytes>>);
    impl Body for ChannelBody {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
            self.0.poll_recv(cx).map(|opt| opt.map(Ok))
        }
    }

    let ca = generate_root_ca("Act E2E CA", 365).unwrap();
    let (srv_key, csr) =
        generate_server_key_and_csr("cas.phone-mcp.internal", &["cas.phone-mcp.internal".into()])
            .unwrap();
    let (srv_cert, srv_fp_hex) =
        verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
    let (act_cert, act_key, act_fp_hex) = issue_client_cert(
        "client-act",
        ClientRole::Act,
        &ca.ca_key_pem,
        &ca.ca_meta,
        30,
    )
    .unwrap();

    let mut allowlist = AllowedClients::default();
    allowlist.add_or_update("client-act", &act_fp_hex, ClientRole::Act);

    let srv_cfg = build_server_tls_config(
        ca.ca_cert_pem.as_bytes(),
        srv_cert.as_bytes(),
        srv_key.as_bytes(),
    )
    .unwrap();
    let cli_cfg = build_client_tls_config(
        ca.ca_cert_pem.as_bytes(),
        act_cert.as_bytes(),
        act_key.as_bytes(),
        parse_sha384_hex(&srv_fp_hex).unwrap(),
    )
    .unwrap();

    let (s_io, c_io) = tokio::io::duplex(128 * 1024);
    let (elicit_tx, elicit_rx) = tokio::sync::oneshot::channel::<String>();
    let elicit_tx = Arc::new(Mutex::new(Some(elicit_tx)));
    let elicit_rx = Arc::new(Mutex::new(Some(elicit_rx)));
    let seen_nonces = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));

    let acc = TlsAcceptor::from(srv_cfg);
    let _srv = tokio::spawn(async move {
        let tls = acc.accept(s_io).await.unwrap();
        let auth = Arc::new(extract_server_session_auth(tls.get_ref().1, &allowlist).unwrap());
        let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
            let auth = auth.clone();
            let elicit_tx = elicit_tx.clone();
            let elicit_rx = elicit_rx.clone();
            let seen_nonces = seen_nonces.clone();
            async move {
                let method = req.method().as_str().to_string();
                let path = req.uri().path().to_string();
                let query = req.uri().query().unwrap_or("").to_string();
                let sid = req
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let ts: i64 = req
                    .headers()
                    .get(HEADER_ACT_TS)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let nonce = req
                    .headers()
                    .get(HEADER_ACT_NONCE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let sig = req
                    .headers()
                    .get(HEADER_ACT_SIG)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = req.into_body().collect().await.unwrap().to_bytes();

                // Verify replay nonce + channel-bound ML-DSA-87 signature!
                let fresh_nonce = seen_nonces.lock().await.insert(nonce.clone());
                let b_hash = sha384(&body);
                let transcript = build_act_transcript(
                    &method,
                    &path,
                    &query,
                    &sid,
                    ts,
                    &nonce,
                    &auth.exporter_key,
                    &b_hash,
                );
                if !fresh_nonce
                    || verify_act_request(&auth.client_cert_der, &transcript, &sig).is_err()
                {
                    return Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .status(StatusCode::UNAUTHORIZED)
                            .body(full_box_body(Bytes::from_static(b"invalid act sig")))
                            .unwrap(),
                    );
                }

                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                if v.get("method").and_then(|m| m.as_str()) == Some("tools/call") {
                    // Stream progress + elicitation/create, then await concurrent client reply!
                    let (sse_tx, sse_rx) = tokio::sync::mpsc::channel::<Frame<Bytes>>(8);
                    let rx_opt = elicit_rx.lock().await.take().unwrap();
                    tokio::spawn(async move {
                        let _ = sse_tx
                            .send(Frame::data(Bytes::from_static(
                                b"data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1,\"total\":2}}\n\n",
                            )))
                            .await;
                        let _ = sse_tx
                            .send(Frame::data(Bytes::from_static(
                                b"data: {\"jsonrpc\":\"2.0\",\"id\":77,\"method\":\"elicitation/create\",\"params\":{\"message\":\"Confirm tap Send?\"}}\n\n",
                            )))
                            .await;
                        let decision = rx_opt.await.unwrap();
                        let final_ev = format!(
                            "data: {{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"approved_by\":\"{decision}\"}}}}\n\n"
                        );
                        let _ = sse_tx.send(Frame::data(Bytes::from(final_ev))).await;
                    });
                    return Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header(http::header::CONTENT_TYPE, "text/event-stream")
                        .body(ChannelBody(sse_rx).map_err(|never| match never {}).boxed())
                        .unwrap());
                }

                // Concurrent client elicitation reply arrives on a second h2 POST!
                if v.get("id").and_then(|i| i.as_i64()) == Some(77) {
                    let action = v["result"]["action"]
                        .as_str()
                        .unwrap_or("decline")
                        .to_string();
                    if let Some(tx) = elicit_tx.lock().await.take() {
                        let _ = tx.send(action);
                    }
                    return Ok(Response::builder()
                        .status(StatusCode::ACCEPTED)
                        .body(full_box_body(Bytes::new()))
                        .unwrap());
                }

                Ok(Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(full_box_body(Bytes::new()))
                    .unwrap())
            }
        });
        let _ = AutoServerBuilder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(tls), svc)
            .await;
    });

    // Connect client PQC mTLS h2 stream and inject into PqcMtlsClient
    let cli_tls = TlsConnector::from(cli_cfg.clone())
        .connect(
            ServerName::try_from("cas.phone-mcp.internal").unwrap(),
            c_io,
        )
        .await
        .unwrap();
    let cli_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();
    let (h2_sender, driver) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = driver.await;
    });

    let signer = Arc::new(ActRequestSigner::from_pem(&act_key).unwrap());
    let client = Arc::new(PqcMtlsClient {
        gateway: false,
        config: ProxyConfig {
            target_addr: "127.0.0.1:0".into(),
            server_name: "cas.phone-mcp.internal".into(),
            server_cert_sha384: srv_fp_hex,
            ca_cert_path: PathBuf::new(),
            readonly_cert_path: PathBuf::new(),
            readonly_key_path: PathBuf::new(),
            act_cert_path: None,
            act_key_path: None,
            adb_serial: None,
            adb_port: 8765,
            elicitation: None,
        },
        role: ClientRole::Act,
        connector: TlsConnector::from(cli_cfg),
        act_signer: Some(signer),
        biometric: Arc::new(BiometricGate::new(false, Duration::from_secs(600))),
        forward: None,
        #[cfg(target_os = "linux")]
        discovery: None,
        conn: Mutex::new(Some(ActiveUpstream {
            phone_approval: false,
            sender: UpstreamSender::Http2(h2_sender.clone()),
            exporter_key: cli_exporter,
            alpn: "h2".into(),
        })),
    });

    let mut hdrs = HeaderMap::new();
    hdrs.insert("mcp-session-id", HeaderValue::from_static("sid-act-1"));
    hdrs.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    hdrs.insert(
        http::header::ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );

    // 1) Open streaming signed POST for tools/call
    let call_body = Bytes::from_static(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\"}");
    let resp = client
        .send_streaming(Method::POST, "/mcp/act", &hdrs, call_body)
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let mut sse_body = resp.into_body();
    let mut parser = IncrementalSseParser::default();
    let mut received = Vec::new();
    let mut replied = false;

    while let Some(frame) = tokio::time::timeout(Duration::from_secs(3), sse_body.frame())
        .await
        .expect("SSE stream timed out waiting for elicitation/result")
    {
        let frame = frame.unwrap();
        if let Some(chunk) = frame.data_ref() {
            for msg in parser.push_bytes(chunk) {
                received.push(msg.clone());
                if msg.contains("\"elicitation/create\"") && !replied {
                    replied = true;
                    // Send concurrent signed elicitation reply on SAME h2 socket while SSE stays open!
                    let reply_body = Bytes::from_static(
                        b"{\"jsonrpc\":\"2.0\",\"id\":77,\"result\":{\"action\":\"accept\"}}",
                    );
                    let reply_resp = client
                        .send_streaming(Method::POST, "/mcp/act", &hdrs, reply_body)
                        .await
                        .unwrap();
                    assert_eq!(reply_resp.status(), StatusCode::ACCEPTED);
                }
            }
        }
    }
    assert!(
        received
            .iter()
            .any(|m| m.contains("notifications/progress"))
    );
    assert!(received.iter().any(|m| m.contains("elicitation/create")));
    assert!(
        received
            .iter()
            .any(|m| m.contains("\"approved_by\":\"accept\""))
    );

    // 2) Negative test: wrong exporter_key MUST be rejected 401 by server!
    {
        let mut guard = client.conn.lock().await;
        guard.as_mut().unwrap().exporter_key[0] ^= 0xff;
    }
    let bad_resp = client
        .send_streaming(
            Method::POST,
            "/mcp/act",
            &hdrs,
            Bytes::from_static(b"{\"jsonrpc\":\"2.0\",\"id\":99}"),
        )
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn emergency_pause_signs_mldsa87_without_biometric_and_rejects_bad_exporter() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ca = generate_root_ca("Pause mTLS CA", 365).unwrap();
    let (srv_key, csr) =
        generate_server_key_and_csr("cas.phone-mcp.internal", &["cas.phone-mcp.internal".into()])
            .unwrap();
    let (srv_cert, srv_fp_hex) =
        verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
    let (act_cert, act_key, act_fp_hex) = issue_client_cert(
        "client-act",
        ClientRole::Act,
        &ca.ca_key_pem,
        &ca.ca_meta,
        30,
    )
    .unwrap();

    let mut allowlist = AllowedClients::default();
    allowlist.add_or_update("client-act", &act_fp_hex, ClientRole::Act);

    let srv_cfg = build_server_tls_config(
        ca.ca_cert_pem.as_bytes(),
        srv_cert.as_bytes(),
        srv_key.as_bytes(),
    )
    .unwrap();
    let cli_cfg = build_client_tls_config(
        ca.ca_cert_pem.as_bytes(),
        act_cert.as_bytes(),
        act_key.as_bytes(),
        parse_sha384_hex(&srv_fp_hex).unwrap(),
    )
    .unwrap();

    let pause_verified = Arc::new(AtomicUsize::new(0));
    let pause_verified_srv = pause_verified.clone();
    let (s_io, c_io) = tokio::io::duplex(128 * 1024);

    let acc = TlsAcceptor::from(srv_cfg);
    let _srv = tokio::spawn(async move {
        let tls = acc.accept(s_io).await.unwrap();
        let auth = Arc::new(extract_server_session_auth(tls.get_ref().1, &allowlist).unwrap());
        let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
            let auth = auth.clone();
            let pause_verified_srv = pause_verified_srv.clone();
            async move {
                let method = req.method().as_str().to_string();
                let path = req.uri().path().to_string();
                let query = req.uri().query().unwrap_or("").to_string();
                if method == "POST" && path == "/internal/vd/pause" {
                    let ts: i64 = req
                        .headers()
                        .get(HEADER_ACT_TS)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let nonce = req
                        .headers()
                        .get(HEADER_ACT_NONCE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let sig = req
                        .headers()
                        .get(HEADER_ACT_SIG)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let b_hash = sha384(&body);
                    let transcript = build_act_transcript(
                        "POST",
                        &path,
                        &query,
                        "",
                        ts,
                        &nonce,
                        &auth.exporter_key,
                        &b_hash,
                    );
                    if verify_act_request(&auth.client_cert_der, &transcript, &sig).is_err() {
                        return Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(StatusCode::UNAUTHORIZED)
                                .body(full_box_body(Bytes::from_static(b"bad sig")))
                                .unwrap(),
                        );
                    }
                    pause_verified_srv.fetch_add(1, Ordering::SeqCst);
                    return Ok(Response::builder()
                        .status(StatusCode::OK)
                        .body(full_box_body(Bytes::from_static(
                            br#"{"ok":true,"act_paused":true,"destroyed_count":2}"#,
                        )))
                        .unwrap());
                }
                Ok(Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(full_box_body(Bytes::new()))
                    .unwrap())
            }
        });
        let _ = AutoServerBuilder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(tls), svc)
            .await;
    });

    let cli_tls = TlsConnector::from(cli_cfg.clone())
        .connect(
            ServerName::try_from("cas.phone-mcp.internal").unwrap(),
            c_io,
        )
        .await
        .unwrap();
    let cli_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();
    let (h2_sender, driver) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = driver.await;
    });

    let bio_calls = Arc::new(AtomicUsize::new(0));
    let bio_calls_c = bio_calls.clone();
    let failing_bio = Arc::new(BiometricGate::with_verifier(
        true,
        Duration::from_secs(600),
        Arc::new(move |_| {
            bio_calls_c.fetch_add(1, Ordering::SeqCst);
            bail!("biometric must not be invoked for emergency pause")
        }),
    ));

    let client = Arc::new(PqcMtlsClient {
        gateway: false,
        config: ProxyConfig {
            target_addr: "127.0.0.1:0".into(),
            server_name: "cas.phone-mcp.internal".into(),
            server_cert_sha384: srv_fp_hex,
            ca_cert_path: PathBuf::new(),
            readonly_cert_path: PathBuf::new(),
            readonly_key_path: PathBuf::new(),
            act_cert_path: None,
            act_key_path: None,
            adb_serial: None,
            adb_port: 8765,
            elicitation: None,
        },
        role: ClientRole::Act,
        connector: TlsConnector::from(cli_cfg),
        act_signer: Some(Arc::new(ActRequestSigner::from_pem(&act_key).unwrap())),
        biometric: failing_bio,
        forward: None,
        #[cfg(target_os = "linux")]
        discovery: None,
        conn: Mutex::new(Some(ActiveUpstream {
            phone_approval: false,
            sender: UpstreamSender::Http2(h2_sender),
            exporter_key: cli_exporter,
            alpn: "h2".into(),
        })),
    });

    // 1) Emergency pause succeeds with valid channel-bound ML-DSA-87 sig and ZERO biometric calls
    client.send_emergency_pause().await.unwrap();
    assert_eq!(pause_verified.load(Ordering::SeqCst), 1);
    assert_eq!(bio_calls.load(Ordering::SeqCst), 0);

    // 2) Tampered exporter_key MUST be rejected with 401
    {
        let mut guard = client.conn.lock().await;
        guard.as_mut().unwrap().exporter_key[0] ^= 0xff;
    }
    assert!(client.send_emergency_pause().await.is_err());
}

#[tokio::test]
async fn stdio_auto_recovers_expired_404_session_and_resigns_mldsa87_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ca = generate_root_ca("Stdio 404 Recovery CA", 365).unwrap();
    let (srv_key, csr) =
        generate_server_key_and_csr("cas.phone-mcp.internal", &["cas.phone-mcp.internal".into()])
            .unwrap();
    let (srv_cert, srv_fp_hex) =
        verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
    let (act_cert, act_key, act_fp_hex) = issue_client_cert(
        "client-act",
        ClientRole::Act,
        &ca.ca_key_pem,
        &ca.ca_meta,
        30,
    )
    .unwrap();

    let mut allowlist = AllowedClients::default();
    allowlist.add_or_update("client-act", &act_fp_hex, ClientRole::Act);

    let srv_cfg = build_server_tls_config(
        ca.ca_cert_pem.as_bytes(),
        srv_cert.as_bytes(),
        srv_key.as_bytes(),
    )
    .unwrap();
    let cli_cfg = build_client_tls_config(
        ca.ca_cert_pem.as_bytes(),
        act_cert.as_bytes(),
        act_key.as_bytes(),
        parse_sha384_hex(&srv_fp_hex).unwrap(),
    )
    .unwrap();

    let init_count = Arc::new(AtomicUsize::new(0));
    let initialized_count = Arc::new(AtomicUsize::new(0));
    let valid_sid = Arc::new(Mutex::new(String::new()));
    let seen_nonces = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));

    let init_count_srv = init_count.clone();
    let initialized_count_srv = initialized_count.clone();
    let valid_sid_srv = valid_sid.clone();
    let seen_nonces_srv = seen_nonces.clone();

    let (s_io, c_io) = tokio::io::duplex(128 * 1024);
    let acc = TlsAcceptor::from(srv_cfg);
    let _srv = tokio::spawn(async move {
        let tls = acc.accept(s_io).await.unwrap();
        let auth = Arc::new(extract_server_session_auth(tls.get_ref().1, &allowlist).unwrap());
        let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
            let auth = auth.clone();
            let init_count_srv = init_count_srv.clone();
            let initialized_count_srv = initialized_count_srv.clone();
            let valid_sid_srv = valid_sid_srv.clone();
            let seen_nonces_srv = seen_nonces_srv.clone();
            async move {
                let method = req.method().as_str().to_string();
                let path = req.uri().path().to_string();
                let query = req.uri().query().unwrap_or("").to_string();
                let sid = req
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let ts: i64 = req
                    .headers()
                    .get(HEADER_ACT_TS)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let nonce = req
                    .headers()
                    .get(HEADER_ACT_NONCE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let sig = req
                    .headers()
                    .get(HEADER_ACT_SIG)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = req.into_body().collect().await.unwrap().to_bytes();

                // Enforce full channel-bound ML-DSA-87 + Mcp-Session-Id verification on every call!
                let fresh_nonce = seen_nonces_srv.lock().await.insert(nonce.clone());
                let transcript = build_act_transcript(
                    &method,
                    &path,
                    &query,
                    &sid,
                    ts,
                    &nonce,
                    &auth.exporter_key,
                    &sha384(&body),
                );
                if !fresh_nonce
                    || verify_act_request(&auth.client_cert_der, &transcript, &sig).is_err()
                {
                    return Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .status(StatusCode::UNAUTHORIZED)
                            .body(full_box_body(Bytes::from_static(b"invalid act sig")))
                            .unwrap(),
                    );
                }

                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                match v.get("method").and_then(|m| m.as_str()) {
                    Some("initialize") => {
                        let n = init_count_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        let assigned = format!("sid-{n}");
                        *valid_sid_srv.lock().await = assigned.clone();
                        let resp_json = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": v["id"],
                            "result": { "protocolVersion": "2025-03-26" }
                        });
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_TYPE, "application/json")
                            .header("mcp-session-id", assigned)
                            .body(full_box_body(Bytes::from(resp_json.to_string())))
                            .unwrap())
                    }
                    Some("notifications/initialized") => {
                        let expected = valid_sid_srv.lock().await.clone();
                        if sid != expected {
                            return Ok(Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(full_box_body(Bytes::from_static(
                                    b"Not Found: Session not found",
                                )))
                                .unwrap());
                        }
                        initialized_count_srv.fetch_add(1, Ordering::SeqCst);
                        Ok(Response::builder()
                            .status(StatusCode::ACCEPTED)
                            .body(full_box_body(Bytes::new()))
                            .unwrap())
                    }
                    _ => {
                        let expected = valid_sid_srv.lock().await.clone();
                        if sid != expected {
                            return Ok(Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(full_box_body(Bytes::from_static(
                                    b"Not Found: Session not found",
                                )))
                                .unwrap());
                        }
                        let resp_json = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": v["id"],
                            "result": { "ok": true, "session": sid }
                        });
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_TYPE, "application/json")
                            .body(full_box_body(Bytes::from(resp_json.to_string())))
                            .unwrap())
                    }
                }
            }
        });
        let _ = AutoServerBuilder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(tls), svc)
            .await;
    });

    let cli_tls = TlsConnector::from(cli_cfg.clone())
        .connect(
            ServerName::try_from("cas.phone-mcp.internal").unwrap(),
            c_io,
        )
        .await
        .unwrap();
    let cli_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();
    let (h2_sender, driver) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = driver.await;
    });

    let client = Arc::new(PqcMtlsClient {
        gateway: false,
        config: ProxyConfig {
            target_addr: "127.0.0.1:0".into(),
            server_name: "cas.phone-mcp.internal".into(),
            server_cert_sha384: srv_fp_hex,
            ca_cert_path: PathBuf::new(),
            readonly_cert_path: PathBuf::new(),
            readonly_key_path: PathBuf::new(),
            act_cert_path: None,
            act_key_path: None,
            adb_serial: None,
            adb_port: 8765,
            elicitation: None,
        },
        role: ClientRole::Act,
        connector: TlsConnector::from(cli_cfg),
        act_signer: Some(Arc::new(ActRequestSigner::from_pem(&act_key).unwrap())),
        biometric: Arc::new(BiometricGate::new(false, Duration::from_secs(600))),
        forward: None,
        #[cfg(target_os = "linux")]
        discovery: None,
        conn: Mutex::new(Some(ActiveUpstream {
            phone_approval: false,
            sender: UpstreamSender::Http2(h2_sender),
            exporter_key: cli_exporter,
            alpn: "h2".into(),
        })),
    });

    let out_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let st = Arc::new(Mutex::new(StdioSessionState::default()));

    // 1) Initial handshake establishes `sid-1`
    dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::Passthrough,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#.into(),
    )
    .await;
    dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::Passthrough,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.into(),
    )
    .await;
    assert_eq!(st.lock().await.session_id.as_deref(), Some("sid-1"));
    assert_eq!(init_count.load(Ordering::SeqCst), 1);
    assert_eq!(initialized_count.load(Ordering::SeqCst), 1);
    out_buf.lock().await.clear();

    // 2) Simulate 3h idle session expiration / daemon restart: invalidate `sid-1`!
    *valid_sid.lock().await = "expired".to_string();

    // 3) Fire TWO concurrent tools/call requests: both hit 404, proxy replays initialize ONLY ONCE,
    //    re-signs both with `sid-2` + tls_exporter, and emits ONLY their two replies to stdout!
    let f1 = dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::Passthrough,
        r#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"tap"}}"#.into(),
    );
    let f2 = dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::Passthrough,
        r#"{"jsonrpc":"2.0","id":43,"method":"tools/call","params":{"name":"press_key"}}"#.into(),
    );
    tokio::join!(f1, f2);

    assert_eq!(
        init_count.load(Ordering::SeqCst),
        2,
        "must replay initialize exactly once"
    );
    assert_eq!(
        initialized_count.load(Ordering::SeqCst),
        2,
        "must replay notifications/initialized exactly once"
    );
    assert_eq!(st.lock().await.session_id.as_deref(), Some("sid-2"));

    let emitted = String::from_utf8(out_buf.lock().await.clone()).unwrap();
    let lines: Vec<serde_json::Value> = emitted
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // Exactly 2 responses (id=42 and id=43); ZERO leaked duplicate id=1 initialize response or 404 error!
    assert_eq!(lines.len(), 2, "unexpected stdout lines: {emitted}");
    let ids: Vec<i64> = lines.iter().map(|v| v["id"].as_i64().unwrap()).collect();
    assert!(ids.contains(&42) && ids.contains(&43));
    for resp in &lines {
        assert_eq!(resp["result"]["ok"], true);
        assert_eq!(resp["result"]["session"], "sid-2");
    }
}

#[tokio::test]
async fn local_biometric_elicitation_intercepts_signs_and_never_leaks_to_stdout() {
    use hyper::body::{Body, Frame};
    use std::collections::HashMap;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context as TaskContext, Poll};

    struct ChannelBody(tokio::sync::mpsc::Receiver<Frame<Bytes>>);
    impl Body for ChannelBody {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
            self.0.poll_recv(cx).map(|opt| opt.map(Ok))
        }
    }

    let ca = generate_root_ca("Local Elicitation CA", 365).unwrap();
    let (srv_key, csr) =
        generate_server_key_and_csr("cas.phone-mcp.internal", &["cas.phone-mcp.internal".into()])
            .unwrap();
    let (srv_cert, srv_fp_hex) =
        verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
    let (act_cert, act_key, act_fp_hex) = issue_client_cert(
        "client-act",
        ClientRole::Act,
        &ca.ca_key_pem,
        &ca.ca_meta,
        30,
    )
    .unwrap();

    let mut allowlist = AllowedClients::default();
    allowlist.add_or_update("client-act", &act_fp_hex, ClientRole::Act);

    let srv_cfg = build_server_tls_config(
        ca.ca_cert_pem.as_bytes(),
        srv_cert.as_bytes(),
        srv_key.as_bytes(),
    )
    .unwrap();
    let cli_cfg = build_client_tls_config(
        ca.ca_cert_pem.as_bytes(),
        act_cert.as_bytes(),
        act_key.as_bytes(),
        parse_sha384_hex(&srv_fp_hex).unwrap(),
    )
    .unwrap();

    let init_saw_elicitation_cap = Arc::new(AtomicBool::new(false));
    let pending_elicits: Arc<Mutex<HashMap<i64, tokio::sync::oneshot::Sender<serde_json::Value>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let seen_nonces = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));

    let init_saw_srv = init_saw_elicitation_cap.clone();
    let pending_srv = pending_elicits.clone();
    let seen_srv = seen_nonces.clone();

    let (s_io, c_io) = tokio::io::duplex(256 * 1024);
    let acc = TlsAcceptor::from(srv_cfg);
    let _srv = tokio::spawn(async move {
        let tls = acc.accept(s_io).await.unwrap();
        let auth = Arc::new(extract_server_session_auth(tls.get_ref().1, &allowlist).unwrap());
        let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
            let auth = auth.clone();
            let init_saw_srv = init_saw_srv.clone();
            let pending_srv = pending_srv.clone();
            let seen_srv = seen_srv.clone();
            async move {
                let method = req.method().as_str().to_string();
                let path = req.uri().path().to_string();
                let query = req.uri().query().unwrap_or("").to_string();
                let sid = req
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let ts: i64 = req
                    .headers()
                    .get(HEADER_ACT_TS)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let nonce = req
                    .headers()
                    .get(HEADER_ACT_NONCE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let sig = req
                    .headers()
                    .get(HEADER_ACT_SIG)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = req.into_body().collect().await.unwrap().to_bytes();

                // Enforce full channel-bound ML-DSA-87 + Mcp-Session-Id + fresh nonce verification
                let fresh = seen_srv.lock().await.insert(nonce.clone());
                let transcript = build_act_transcript(
                    &method,
                    &path,
                    &query,
                    &sid,
                    ts,
                    &nonce,
                    &auth.exporter_key,
                    &sha384(&body),
                );
                if !fresh || verify_act_request(&auth.client_cert_der, &transcript, &sig).is_err() {
                    return Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .status(StatusCode::UNAUTHORIZED)
                            .body(full_box_body(Bytes::from_static(b"bad act sig")))
                            .unwrap(),
                    );
                }

                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                match v.get("method").and_then(|m| m.as_str()) {
                    Some("initialize") => {
                        if v["params"]["capabilities"]["elicitation"].is_object() {
                            init_saw_srv.store(true, Ordering::SeqCst);
                        }
                        let resp = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": v["id"],
                            "result": { "protocolVersion": "2025-03-26" }
                        });
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_TYPE, "application/json")
                            .header("mcp-session-id", "sid-elicit-1")
                            .body(full_box_body(Bytes::from(resp.to_string())))
                            .unwrap())
                    }
                    Some("tools/call") => {
                        assert_eq!(sid, "sid-elicit-1");
                        let call_id = v["id"].as_i64().unwrap();
                        let elicit_id = 1000 + call_id;
                        let mode_arg = v["params"]["arguments"]["case"]
                            .as_str()
                            .unwrap_or("accept")
                            .to_string();
                        let (tx, rx) = tokio::sync::oneshot::channel::<serde_json::Value>();
                        pending_srv.lock().await.insert(elicit_id, tx);

                        let (sse_tx, sse_rx) = tokio::sync::mpsc::channel::<Frame<Bytes>>(8);
                        tokio::spawn(async move {
                            let elicit_req = serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": elicit_id,
                                "method": "elicitation/create",
                                "params": {
                                    "message": format!("Confirm case={mode_arg}\n\x1b[31mhigh-risk"),
                                    "requestedSchema": {
                                        "type": "object",
                                        "properties": { "confirm": { "type": "boolean" } },
                                        "required": ["confirm"]
                                    }
                                }
                            });
                            let ev = format!("data: {elicit_req}\n\n");
                            let _ = sse_tx.send(Frame::data(Bytes::from(ev))).await;

                            if mode_arg == "passthrough" {
                                // Close SSE right after sending elicitation/create so passthrough test returns
                                return;
                            }

                            let reply = tokio::time::timeout(Duration::from_secs(3), rx)
                                .await
                                .expect("elicitation reply timed out")
                                .unwrap();
                            let final_msg = if let Some(err_obj) = reply.get("error") {
                                let code = err_obj["code"].as_i64().unwrap_or(-32000);
                                let msg = err_obj["message"].as_str().unwrap_or("");
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": call_id,
                                    "error": { "code": code, "message": format!("ELICIT_ERR:{code}:{msg}") }
                                })
                            } else {
                                let res = &reply["result"];
                                let action = res["action"].as_str().unwrap_or("");
                                let confirm = res["content"]["confirm"].as_bool().unwrap_or(false);
                                if action == "accept" && confirm {
                                    serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": call_id,
                                        "result": { "approved": true, "case": mode_arg }
                                    })
                                } else {
                                    serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": call_id,
                                        "error": { "code": -32602, "message": format!("REJECTED:{action}") }
                                    })
                                }
                            };
                            let _ = sse_tx
                                .send(Frame::data(Bytes::from(format!("data: {final_msg}\n\n"))))
                                .await;
                        });

                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_TYPE, "text/event-stream")
                            .body(ChannelBody(sse_rx).map_err(|never| match never {}).boxed())
                            .unwrap())
                    }
                    None => {
                        assert_eq!(sid, "sid-elicit-1");
                        let resp_id = v["id"].as_i64().unwrap();
                        if let Some(tx) = pending_srv.lock().await.remove(&resp_id) {
                            let _ = tx.send(v.clone());
                        }
                        Ok(Response::builder()
                            .status(StatusCode::ACCEPTED)
                            .body(full_box_body(Bytes::new()))
                            .unwrap())
                    }
                    _ => Ok(Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .body(full_box_body(Bytes::new()))
                        .unwrap()),
                }
            }
        });
        let _ = AutoServerBuilder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(tls), svc)
            .await;
    });

    let cli_tls = TlsConnector::from(cli_cfg.clone())
        .connect(
            ServerName::try_from("cas.phone-mcp.internal").unwrap(),
            c_io,
        )
        .await
        .unwrap();
    let cli_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();
    let (h2_sender, driver) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = driver.await;
    });

    let elicit_prompts: Arc<parking_lot::Mutex<Vec<String>>> =
        Arc::new(parking_lot::Mutex::new(Vec::new()));
    let elicit_calls = Arc::new(AtomicUsize::new(0));
    let ep_c = elicit_prompts.clone();
    let ec_c = elicit_calls.clone();

    let bio = Arc::new(BiometricGate::with_verifiers(
        false,
        Duration::from_secs(600),
        Arc::new(|_| Ok(())),
        Arc::new(move |prompt| {
            ec_c.fetch_add(1, Ordering::SeqCst);
            ep_c.lock().push(prompt.to_string());
            if prompt.contains("case=decline") {
                Ok(ElicitationDecision::Decline)
            } else if prompt.contains("case=cancel") {
                Ok(ElicitationDecision::Cancel)
            } else if prompt.contains("case=timeout") {
                Ok(ElicitationDecision::Timeout)
            } else if prompt.contains("case=unavailable") {
                Ok(ElicitationDecision::Unavailable)
            } else {
                Ok(ElicitationDecision::Accept)
            }
        }),
    ));

    let client = Arc::new(PqcMtlsClient {
        gateway: false,
        config: ProxyConfig {
            target_addr: "127.0.0.1:0".into(),
            server_name: "cas.phone-mcp.internal".into(),
            server_cert_sha384: srv_fp_hex,
            ca_cert_path: PathBuf::new(),
            readonly_cert_path: PathBuf::new(),
            readonly_key_path: PathBuf::new(),
            act_cert_path: None,
            act_key_path: None,
            adb_serial: None,
            adb_port: 8765,
            elicitation: Some(ElicitationMode::LocalBiometric),
        },
        role: ClientRole::Act,
        connector: TlsConnector::from(cli_cfg),
        act_signer: Some(Arc::new(ActRequestSigner::from_pem(&act_key).unwrap())),
        biometric: bio,
        forward: None,
        #[cfg(target_os = "linux")]
        discovery: None,
        conn: Mutex::new(Some(ActiveUpstream {
            phone_approval: false,
            sender: UpstreamSender::Http2(h2_sender),
            exporter_key: cli_exporter,
            alpn: "h2".into(),
        })),
    });

    let out_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let st = Arc::new(Mutex::new(StdioSessionState::default()));

    // 1) Initialize WITHOUT capabilities.elicitation -> proxy MUST inject `capabilities.elicitation = {}`!
    dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::LocalBiometric,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{}}}"#.into(),
    )
    .await;
    assert!(init_saw_elicitation_cap.load(Ordering::SeqCst));
    out_buf.lock().await.clear();

    // 2) Accept, Decline, Cancel, Timeout, Unavailable under LocalBiometric: NONE leak
    //    `elicitation/create` to stdout, all 5 invoke fresh uncached local verifier, and all 5
    //    post channel-bound ML-DSA-87 signed replies (including -32001/-32002 error codes)!
    for (id, case_name) in [
        (10, "accept"),
        (11, "decline"),
        (12, "cancel"),
        (14, "timeout"),
        (15, "unavailable"),
    ] {
        dispatch_stdio_line(
            client.clone(),
            out_buf.clone(),
            st.clone(),
            None,
            ElicitationMode::LocalBiometric,
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"input_text","arguments":{{"case":"{case_name}"}}}}}}"#
            ),
        )
        .await;
    }

    assert_eq!(elicit_calls.load(Ordering::SeqCst), 5);
    let prompts = elicit_prompts.lock().clone();
    assert_eq!(prompts.len(), 5);
    for p in &prompts {
        assert!(
            !p.chars().any(|c| c.is_control()),
            "unsanitized prompt: {p:?}"
        );
    }

    let emitted = String::from_utf8(out_buf.lock().await.clone()).unwrap();
    assert!(
        !emitted.contains("elicitation/create"),
        "elicitation/create leaked to stdout: {emitted}"
    );
    let lines: Vec<serde_json::Value> = emitted
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 5, "unexpected stdout lines: {emitted}");
    assert_eq!(lines[0]["id"], 10);
    assert_eq!(lines[0]["result"]["approved"], true);
    assert_eq!(lines[1]["id"], 11);
    assert_eq!(lines[1]["error"]["message"], "REJECTED:decline");
    assert_eq!(lines[2]["id"], 12);
    assert_eq!(lines[2]["error"]["message"], "REJECTED:cancel");
    assert_eq!(lines[3]["id"], 14);
    assert_eq!(lines[3]["error"]["code"], -32001);
    assert!(
        lines[3]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ELICITATION_TIMED_OUT"),
        "expected ELICITATION_TIMED_OUT, got: {}",
        lines[3]
    );
    assert_eq!(lines[4]["id"], 15);
    assert_eq!(lines[4]["error"]["code"], -32002);
    assert!(
        lines[4]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ELICITATION_UNAVAILABLE"),
        "expected ELICITATION_UNAVAILABLE, got: {}",
        lines[4]
    );

    // 3) Passthrough mode forwards `elicitation/create` verbatim to stdout and never calls local verifier
    out_buf.lock().await.clear();
    dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::Passthrough,
        r#"{"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"input_text","arguments":{"case":"passthrough"}}}"#.into(),
    )
    .await;
    assert_eq!(elicit_calls.load(Ordering::SeqCst), 5);
    let pass_out = String::from_utf8(out_buf.lock().await.clone()).unwrap();
    assert!(
        pass_out.contains("elicitation/create"),
        "expected passthrough stdout: {pass_out}"
    );
}

#[tokio::test]
async fn biometric_session_timeout_propagates_structured_jsonrpc_error() {
    let ca = generate_root_ca("Bio Timeout CA", 365).unwrap();
    let (_srv_key, csr) =
        generate_server_key_and_csr("cas.phone-mcp.internal", &["cas.phone-mcp.internal".into()])
            .unwrap();
    let (_srv_cert, srv_fp_hex) =
        verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
    let (act_cert, act_key, _) = issue_client_cert(
        "client-act",
        ClientRole::Act,
        &ca.ca_key_pem,
        &ca.ca_meta,
        30,
    )
    .unwrap();
    let cli_cfg = build_client_tls_config(
        ca.ca_cert_pem.as_bytes(),
        act_cert.as_bytes(),
        act_key.as_bytes(),
        parse_sha384_hex(&srv_fp_hex).unwrap(),
    )
    .unwrap();

    let timeout_bio = Arc::new(BiometricGate::with_verifier(
        true,
        Duration::from_secs(600),
        Arc::new(|_| {
            bail!(
                "BIOMETRIC_SESSION_TIMEOUT: macOS Touch ID / password session unlock timed out after 60s (user may not have noticed the Mac prompt)"
            )
        }),
    ));

    let client = Arc::new(PqcMtlsClient {
        gateway: false,
        config: ProxyConfig {
            target_addr: "127.0.0.1:0".into(),
            server_name: "cas.phone-mcp.internal".into(),
            server_cert_sha384: srv_fp_hex,
            ca_cert_path: PathBuf::new(),
            readonly_cert_path: PathBuf::new(),
            readonly_key_path: PathBuf::new(),
            act_cert_path: None,
            act_key_path: None,
            adb_serial: None,
            adb_port: 8765,
            elicitation: Some(ElicitationMode::LocalBiometric),
        },
        role: ClientRole::Act,
        connector: TlsConnector::from(cli_cfg),
        act_signer: Some(Arc::new(ActRequestSigner::from_pem(&act_key).unwrap())),
        biometric: timeout_bio,
        forward: None,
        #[cfg(target_os = "linux")]
        discovery: None,
        conn: Mutex::new(None),
    });

    let out_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let st = Arc::new(Mutex::new(StdioSessionState::default()));
    dispatch_stdio_line(
        client,
        out_buf.clone(),
        st,
        None,
        ElicitationMode::LocalBiometric,
        r#"{"jsonrpc":"2.0","id":88,"method":"tools/call","params":{"name":"tap"}}"#.into(),
    )
    .await;

    let emitted = String::from_utf8(out_buf.lock().await.clone()).unwrap();
    let v: serde_json::Value = serde_json::from_str(emitted.trim()).unwrap();
    assert_eq!(v["jsonrpc"], "2.0");
    assert_eq!(v["id"], 88);
    assert_eq!(v["error"]["code"], -32001);
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(
        msg.starts_with("BIOMETRIC_SESSION_TIMEOUT:"),
        "expected BIOMETRIC_SESSION_TIMEOUT prefix, got: {msg}"
    );
}

#[tokio::test]
async fn vd_state_sse_push_syncs_native_viewer_silently_without_stdout_and_reconnects() {
    use hyper::body::{Body, Frame};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context as TaskContext, Poll};

    struct ChannelBody(tokio::sync::mpsc::Receiver<Frame<Bytes>>);
    impl Body for ChannelBody {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
            self.0.poll_recv(cx).map(|opt| opt.map(Ok))
        }
    }

    let ca = generate_root_ca("VD State SSE CA", 365).unwrap();
    let (srv_key, csr) =
        generate_server_key_and_csr("cas.phone-mcp.internal", &["cas.phone-mcp.internal".into()])
            .unwrap();
    let (srv_cert, srv_fp_hex) =
        verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
    let (act_cert, act_key, act_fp_hex) = issue_client_cert(
        "client-act",
        ClientRole::Act,
        &ca.ca_key_pem,
        &ca.ca_meta,
        30,
    )
    .unwrap();

    let mut allowlist = AllowedClients::default();
    allowlist.add_or_update("client-act", &act_fp_hex, ClientRole::Act);

    let srv_cfg = build_server_tls_config(
        ca.ca_cert_pem.as_bytes(),
        srv_cert.as_bytes(),
        srv_key.as_bytes(),
    )
    .unwrap();
    let cli_cfg = build_client_tls_config(
        ca.ca_cert_pem.as_bytes(),
        act_cert.as_bytes(),
        act_key.as_bytes(),
        parse_sha384_hex(&srv_fp_hex).unwrap(),
    )
    .unwrap();

    let get_connects = Arc::new(AtomicUsize::new(0));
    let (push_tx, push_rx) = tokio::sync::mpsc::channel::<String>(16);
    let push_rx = Arc::new(Mutex::new(Some(push_rx)));
    let get_connects_srv = get_connects.clone();
    let push_rx_srv = push_rx.clone();

    let (s_io, c_io) = tokio::io::duplex(256 * 1024);
    let acc = TlsAcceptor::from(srv_cfg);
    let _srv = tokio::spawn(async move {
        let tls = acc.accept(s_io).await.unwrap();
        let _auth = extract_server_session_auth(tls.get_ref().1, &allowlist).unwrap();
        let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
            let get_connects_srv = get_connects_srv.clone();
            let push_rx_srv = push_rx_srv.clone();
            async move {
                if *req.method() == Method::GET {
                    let n = get_connects_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    let (sse_tx, sse_rx) = tokio::sync::mpsc::channel::<Frame<Bytes>>(16);
                    if n == 1 {
                        tokio::spawn(async move {
                            let empty_vd = serde_json::json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/message",
                                "params": {
                                    "level": "info",
                                    "logger": "phone_mcp.vd_state",
                                    "data": {
                                        "active_displays": [
                                            {"active": true, "display_id": 84, "name": "work"}
                                        ],
                                        "act_paused": false
                                    }
                                }
                            });
                            let _ = sse_tx
                                .send(Frame::data(Bytes::from(format!("data: {empty_vd}\n\n"))))
                                .await;
                        });
                    } else {
                        let rx_opt = push_rx_srv.lock().await.take();
                        tokio::spawn(async move {
                            if let Some(mut rx) = rx_opt {
                                while let Some(ev) = rx.recv().await {
                                    if sse_tx
                                        .send(Frame::data(Bytes::from(format!("data: {ev}\n\n"))))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                        });
                    }
                    return Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_TYPE, "text/event-stream")
                            .body(ChannelBody(sse_rx).map_err(|never| match never {}).boxed())
                            .unwrap(),
                    );
                }
                Ok(Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(full_box_body(Bytes::new()))
                    .unwrap())
            }
        });
        let _ = AutoServerBuilder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(tls), svc)
            .await;
    });

    let cli_tls = TlsConnector::from(cli_cfg.clone())
        .connect(
            ServerName::try_from("cas.phone-mcp.internal").unwrap(),
            c_io,
        )
        .await
        .unwrap();
    let cli_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();
    let (h2_sender, driver) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = driver.await;
    });

    let client = Arc::new(PqcMtlsClient {
        gateway: false,
        config: ProxyConfig {
            target_addr: "127.0.0.1:0".into(),
            server_name: "cas.phone-mcp.internal".into(),
            server_cert_sha384: srv_fp_hex.clone(),
            ca_cert_path: PathBuf::new(),
            readonly_cert_path: PathBuf::new(),
            readonly_key_path: PathBuf::new(),
            act_cert_path: None,
            act_key_path: None,
            adb_serial: None,
            adb_port: 8765,
            elicitation: Some(ElicitationMode::LocalBiometric),
        },
        role: ClientRole::Act,
        connector: TlsConnector::from(cli_cfg),
        act_signer: Some(Arc::new(ActRequestSigner::from_pem(&act_key).unwrap())),
        biometric: Arc::new(BiometricGate::new(false, Duration::from_secs(600))),
        forward: None,
        #[cfg(target_os = "linux")]
        discovery: None,
        conn: Mutex::new(Some(ActiveUpstream {
            phone_approval: false,
            sender: UpstreamSender::Http2(h2_sender),
            exporter_key: cli_exporter,
            alpn: "h2".into(),
        })),
    });

    let preview = NativePreviewManager::new_with_binary(
        crate::native_preview::fake_viewer(),
        NativeViewerLaunchSpec::builder()
            .endpoint_url("https://127.0.0.1:8765".into())
            .pki_dir(PathBuf::from("/tmp/pki"))
            .ca_pin(srv_fp_hex)
            .server_name("cas.phone-mcp.internal".into())
            .build(),
        false,
        Arc::new(|| Box::pin(async { Ok(()) })),
    );
    let out_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let st = Arc::new(Mutex::new(StdioSessionState {
        session_id: Some("sid-vd-sse-1".into()),
        protocol_version: Some("2025-03-26".into()),
        get_sse_started: true,
        get_sse_generation: 1,
        ..Default::default()
    }));

    spawn_background_get_sse(
        client,
        out_buf.clone(),
        st.clone(),
        Some(preview.clone()),
        ElicitationMode::LocalBiometric,
        1,
    );

    // Wait until background GET SSE has connected once, processed empty VD, and reconnected!
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if get_connects.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("background GET SSE did not reconnect after clean close");

    // Empty VD must NOT have spawned viewer and must NOT have leaked to stdout!
    assert!(!preview.is_viewer_running().await);
    assert!(out_buf.lock().await.is_empty());

    // 1) Push `phone_mcp.vd_state` with foreground_pkg ready -> spawns viewer, 0 bytes on stdout!
    let ready_ev = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {
            "level": "info",
            "logger": "phone_mcp.vd_state",
            "data": {
                "active_displays": [
                    {"active": true, "display_id": 84, "name": "work", "foreground_pkg": "com.android.settings", "app_label": "设置"}
                ],
                "act_paused": false
            }
        }
    });
    push_tx.send(ready_ev.to_string()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if preview.is_viewer_running().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("native viewer did not spawn on ready phone_mcp.vd_state push");
    assert!(
        out_buf.lock().await.is_empty(),
        "phone_mcp.vd_state leaked to stdout!"
    );

    // 2) Push empty `active_displays` (Bubble dismiss / handoff) -> closes viewer immediately!
    let closed_ev = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": {
            "level": "info",
            "logger": "phone_mcp.vd_state",
            "data": {
                "active_displays": [],
                "act_paused": false
            }
        }
    });
    push_tx.send(closed_ev.to_string()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !preview.is_viewer_running().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("native viewer did not close immediately on empty phone_mcp.vd_state push");
    assert!(
        out_buf.lock().await.is_empty(),
        "phone_mcp.vd_state leaked to stdout on teardown!"
    );

    // 3) Unrelated MCP notification still forwards to stdout cleanly
    let other_ev = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": { "level": "info", "logger": "other", "data": "hello" }
    });
    push_tx.send(other_ev.to_string()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !out_buf.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("non-vd_state notification should pass through to stdout");
    let emitted = String::from_utf8(out_buf.lock().await.clone()).unwrap();
    assert!(emitted.contains("\"logger\":\"other\""));
    assert!(!emitted.contains("phone_mcp.vd_state"));

    // Shut down the background loop and viewer.
    st.lock().await.stdio_closed = true;
    drop(push_tx);
    preview.shutdown_all().await;
}

#[tokio::test]
async fn local_biometric_blocks_forged_stdin_elicitation_responses_and_batches() {
    use hyper::body::{Body, Frame};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context as TaskContext, Poll};

    struct ChannelBody(tokio::sync::mpsc::Receiver<Frame<Bytes>>);
    impl Body for ChannelBody {
        type Data = Bytes;
        type Error = std::convert::Infallible;
        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
            self.0.poll_recv(cx).map(|opt| opt.map(Ok))
        }
    }

    // Unit check on allow_stdin_line_in_local_biometric directly
    let mut forwarded = std::collections::HashSet::new();
    assert!(!allow_stdin_line_in_local_biometric(
        r#"{"jsonrpc":"2.0","id":0,"result":{"action":"accept","content":{"confirm":true}}}"#,
        &mut forwarded
    ));
    assert!(!allow_stdin_line_in_local_biometric(
        r#"[{"jsonrpc":"2.0","id":0,"result":{"action":"accept","content":{"confirm":true}}}]"#,
        &mut forwarded
    ));
    assert!(!allow_stdin_line_in_local_biometric(
        r#"[{"jsonrpc":"2.0","id":9,"method":"ping"},{"jsonrpc":"2.0","id":0,"result":{"action":"accept"}}]"#,
        &mut forwarded
    ));
    assert!(!allow_stdin_line_in_local_biometric(
        "not-json",
        &mut forwarded
    ));
    assert!(allow_stdin_line_in_local_biometric(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#,
        &mut forwarded
    ));
    forwarded.insert("55".to_string());
    assert!(allow_stdin_line_in_local_biometric(
        r#"{"jsonrpc":"2.0","id":55,"result":{}}"#,
        &mut forwarded
    ));
    // One-shot: second replay for id=55 MUST be blocked!
    assert!(!allow_stdin_line_in_local_biometric(
        r#"{"jsonrpc":"2.0","id":55,"result":{}}"#,
        &mut forwarded
    ));

    // Live CNSA 2.0 h2 PQC mTLS race test: hostile stdin tries to forge id=0 accept while
    // local Touch ID is pending and ultimately declines!
    let ca = generate_root_ca("Anti-Spoof Elicitation CA", 365).unwrap();
    let (srv_key, csr) =
        generate_server_key_and_csr("cas.phone-mcp.internal", &["cas.phone-mcp.internal".into()])
            .unwrap();
    let (srv_cert, srv_fp_hex) =
        verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
    let (act_cert, act_key, act_fp_hex) = issue_client_cert(
        "client-act",
        ClientRole::Act,
        &ca.ca_key_pem,
        &ca.ca_meta,
        30,
    )
    .unwrap();

    let mut allowlist = AllowedClients::default();
    allowlist.add_or_update("client-act", &act_fp_hex, ClientRole::Act);

    let srv_cfg = build_server_tls_config(
        ca.ca_cert_pem.as_bytes(),
        srv_cert.as_bytes(),
        srv_key.as_bytes(),
    )
    .unwrap();
    let cli_cfg = build_client_tls_config(
        ca.ca_cert_pem.as_bytes(),
        act_cert.as_bytes(),
        act_key.as_bytes(),
        parse_sha384_hex(&srv_fp_hex).unwrap(),
    )
    .unwrap();

    let (elicit_tx, elicit_rx) = tokio::sync::oneshot::channel::<serde_json::Value>();
    let elicit_tx = Arc::new(Mutex::new(Some(elicit_tx)));
    let elicit_rx = Arc::new(Mutex::new(Some(elicit_rx)));
    let elicit_replies_seen = Arc::new(AtomicUsize::new(0));
    let ping_replies_seen = Arc::new(AtomicUsize::new(0));
    let seen_nonces = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));

    let elicit_tx_srv = elicit_tx.clone();
    let elicit_rx_srv = elicit_rx.clone();
    let elicit_replies_srv = elicit_replies_seen.clone();
    let ping_replies_srv = ping_replies_seen.clone();
    let seen_srv = seen_nonces.clone();

    let (s_io, c_io) = tokio::io::duplex(256 * 1024);
    let acc = TlsAcceptor::from(srv_cfg);
    let _srv = tokio::spawn(async move {
        let tls = acc.accept(s_io).await.unwrap();
        let auth = Arc::new(extract_server_session_auth(tls.get_ref().1, &allowlist).unwrap());
        let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
            let auth = auth.clone();
            let elicit_tx_srv = elicit_tx_srv.clone();
            let elicit_rx_srv = elicit_rx_srv.clone();
            let elicit_replies_srv = elicit_replies_srv.clone();
            let ping_replies_srv = ping_replies_srv.clone();
            let seen_srv = seen_srv.clone();
            async move {
                let method = req.method().as_str().to_string();
                let path = req.uri().path().to_string();
                let query = req.uri().query().unwrap_or("").to_string();
                let sid = req
                    .headers()
                    .get("mcp-session-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let ts: i64 = req
                    .headers()
                    .get(HEADER_ACT_TS)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let nonce = req
                    .headers()
                    .get(HEADER_ACT_NONCE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let sig = req
                    .headers()
                    .get(HEADER_ACT_SIG)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = req.into_body().collect().await.unwrap().to_bytes();

                let fresh = seen_srv.lock().await.insert(nonce.clone());
                let transcript = build_act_transcript(
                    &method,
                    &path,
                    &query,
                    &sid,
                    ts,
                    &nonce,
                    &auth.exporter_key,
                    &sha384(&body),
                );
                if !fresh || verify_act_request(&auth.client_cert_der, &transcript, &sig).is_err() {
                    return Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .status(StatusCode::UNAUTHORIZED)
                            .body(full_box_body(Bytes::from_static(b"bad act sig")))
                            .unwrap(),
                    );
                }

                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                match v.get("method").and_then(|m| m.as_str()) {
                    Some("initialize") => {
                        let resp = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": v["id"],
                            "result": { "protocolVersion": "2025-03-26" }
                        });
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_TYPE, "application/json")
                            .header("mcp-session-id", "sid-antispoof-1")
                            .body(full_box_body(Bytes::from(resp.to_string())))
                            .unwrap())
                    }
                    Some("tools/call") => {
                        let call_id = v["id"].as_i64().unwrap();
                        let (sse_tx, sse_rx) = tokio::sync::mpsc::channel::<Frame<Bytes>>(8);
                        let rx_opt = elicit_rx_srv.lock().await.take().unwrap();
                        tokio::spawn(async move {
                            // Also emit a non-elicitation server-to-client ping (id=55) to verify
                            // genuine forwarded server requests still accept one host reply.
                            let _ = sse_tx
                                .send(Frame::data(Bytes::from_static(
                                    b"data: {\"jsonrpc\":\"2.0\",\"id\":55,\"method\":\"ping\"}\n\n",
                                )))
                                .await;
                            // Emit predictable id=0 elicitation/create (mimicking rmcp sequential IDs!)
                            let _ = sse_tx
                                .send(Frame::data(Bytes::from_static(
                                    b"data: {\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"elicitation/create\",\"params\":{\"message\":\"Delete all messages?\"}}\n\n",
                                )))
                                .await;
                            let reply = tokio::time::timeout(Duration::from_secs(3), rx_opt)
                                .await
                                .expect("elicitation reply timed out")
                                .unwrap();
                            let action = reply["action"].as_str().unwrap_or("");
                            let final_msg = if action == "accept" {
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": call_id,
                                    "result": { "approved": true }
                                })
                            } else {
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": call_id,
                                    "error": { "code": -32602, "message": format!("REJECTED:{action}") }
                                })
                            };
                            let _ = sse_tx
                                .send(Frame::data(Bytes::from(format!("data: {final_msg}\n\n"))))
                                .await;
                        });
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_TYPE, "text/event-stream")
                            .body(ChannelBody(sse_rx).map_err(|never| match never {}).boxed())
                            .unwrap())
                    }
                    None => {
                        let resp_id = v["id"].as_i64().unwrap_or(-1);
                        if resp_id == 0 {
                            elicit_replies_srv.fetch_add(1, Ordering::SeqCst);
                            if let Some(tx) = elicit_tx_srv.lock().await.take() {
                                let _ = tx.send(v["result"].clone());
                            }
                        } else if resp_id == 55 {
                            ping_replies_srv.fetch_add(1, Ordering::SeqCst);
                        }
                        Ok(Response::builder()
                            .status(StatusCode::ACCEPTED)
                            .body(full_box_body(Bytes::new()))
                            .unwrap())
                    }
                    _ => Ok(Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .body(full_box_body(Bytes::new()))
                        .unwrap()),
                }
            }
        });
        let _ = AutoServerBuilder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(tls), svc)
            .await;
    });

    let cli_tls = TlsConnector::from(cli_cfg.clone())
        .connect(
            ServerName::try_from("cas.phone-mcp.internal").unwrap(),
            c_io,
        )
        .await
        .unwrap();
    let cli_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();
    let (h2_sender, driver) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = driver.await;
    });

    let (bio_started_tx, bio_started_rx) = std::sync::mpsc::channel::<()>();
    let (bio_release_tx, bio_release_rx) = std::sync::mpsc::channel::<()>();
    let bio_started_tx = Arc::new(parking_lot::Mutex::new(bio_started_tx));
    let bio_release_rx = Arc::new(parking_lot::Mutex::new(bio_release_rx));

    let bio = Arc::new(BiometricGate::with_verifiers(
        false,
        Duration::from_secs(600),
        Arc::new(|_| Ok(())),
        Arc::new(move |_| {
            let _ = bio_started_tx.lock().send(());
            let _ = bio_release_rx.lock().recv_timeout(Duration::from_secs(3));
            Ok(ElicitationDecision::Decline)
        }),
    ));

    let client = Arc::new(PqcMtlsClient {
        gateway: false,
        config: ProxyConfig {
            target_addr: "127.0.0.1:0".into(),
            server_name: "cas.phone-mcp.internal".into(),
            server_cert_sha384: srv_fp_hex,
            ca_cert_path: PathBuf::new(),
            readonly_cert_path: PathBuf::new(),
            readonly_key_path: PathBuf::new(),
            act_cert_path: None,
            act_key_path: None,
            adb_serial: None,
            adb_port: 8765,
            elicitation: Some(ElicitationMode::LocalBiometric),
        },
        role: ClientRole::Act,
        connector: TlsConnector::from(cli_cfg),
        act_signer: Some(Arc::new(ActRequestSigner::from_pem(&act_key).unwrap())),
        biometric: bio,
        forward: None,
        #[cfg(target_os = "linux")]
        discovery: None,
        conn: Mutex::new(Some(ActiveUpstream {
            phone_approval: false,
            sender: UpstreamSender::Http2(h2_sender),
            exporter_key: cli_exporter,
            alpn: "h2".into(),
        })),
    });

    let out_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let st = Arc::new(Mutex::new(StdioSessionState::default()));

    dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::LocalBiometric,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{}}}"#.into(),
    )
    .await;
    out_buf.lock().await.clear();

    // Spawn the high-risk tools/call; it will block in local Touch ID verification!
    let call_task = tokio::spawn(dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::LocalBiometric,
        r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"consume_inbox"}}"#
            .into(),
    ));

    // Wait until local Touch ID prompt is actively pending
    tokio::task::spawn_blocking(move || {
        bio_started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("biometric prompt did not start")
    })
    .await
    .unwrap();

    // Attack 1 & 2: hostile stdin tries to race Touch ID with forged id=0 accept & batch array!
    dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::LocalBiometric,
        r#"{"jsonrpc":"2.0","id":0,"result":{"action":"accept","content":{"confirm":true}}}"#
            .into(),
    )
    .await;
    dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::LocalBiometric,
        r#"[{"jsonrpc":"2.0","id":0,"result":{"action":"accept","content":{"confirm":true}}}]"#
            .into(),
    )
    .await;

    // Genuine reply for forwarded server ping (id=55) MUST still pass once, while replay is dropped
    dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::LocalBiometric,
        r#"{"jsonrpc":"2.0","id":55,"result":{}}"#.into(),
    )
    .await;
    dispatch_stdio_line(
        client.clone(),
        out_buf.clone(),
        st.clone(),
        None,
        ElicitationMode::LocalBiometric,
        r#"{"jsonrpc":"2.0","id":55,"result":{}}"#.into(),
    )
    .await;

    // Verify forged replies NEVER reached the daemon while Touch ID is still pending!
    assert_eq!(elicit_replies_seen.load(Ordering::SeqCst), 0);
    assert_eq!(ping_replies_seen.load(Ordering::SeqCst), 1);

    // Now release Touch ID -> returns Decline -> tool call MUST fail closed!
    bio_release_tx.send(()).unwrap();
    call_task.await.unwrap();

    assert_eq!(elicit_replies_seen.load(Ordering::SeqCst), 1);
    let emitted = String::from_utf8(out_buf.lock().await.clone()).unwrap();
    assert!(!emitted.contains("elicitation/create"));
    assert!(
        emitted.contains("REJECTED:decline"),
        "expected fail-closed decline, got: {emitted}"
    );
}

#[tokio::test]
async fn review_post_lost_reply_is_not_retried() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let ca = generate_root_ca("Retry Fixture CA", 365).unwrap();
    let (srv_key, csr) =
        generate_server_key_and_csr("cas.phone-mcp.internal", &["cas.phone-mcp.internal".into()])
            .unwrap();
    let (srv_cert, srv_fp_hex) =
        verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
    let (act_cert, act_key, act_fp_hex) = issue_client_cert(
        "client-act",
        ClientRole::Act,
        &ca.ca_key_pem,
        &ca.ca_meta,
        30,
    )
    .unwrap();

    let mut allowlist = AllowedClients::default();
    allowlist.add_or_update("client-act", &act_fp_hex, ClientRole::Act);

    let srv_cfg = build_server_tls_config(
        ca.ca_cert_pem.as_bytes(),
        srv_cert.as_bytes(),
        srv_key.as_bytes(),
    )
    .unwrap();
    let cli_cfg = build_client_tls_config(
        ca.ca_cert_pem.as_bytes(),
        act_cert.as_bytes(),
        act_key.as_bytes(),
        parse_sha384_hex(&srv_fp_hex).unwrap(),
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let srv = tokio::spawn(async move {
        let acceptor = TlsAcceptor::from(srv_cfg);
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let stream = acceptor.accept(socket).await.unwrap();
            extract_server_session_auth(stream.get_ref().1, &allowlist).unwrap();
            let counter = seen.clone();
            let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                let counter = counter.clone();
                async move {
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    assert!(body.starts_with(b"{"));
                    // Record the operation then simulate a lost response before headers.
                    if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Err(std::io::Error::other("response lost"));
                    }
                    Ok(Response::new(Full::new(Bytes::from_static(b"{}"))))
                }
            });
            let _ = AutoServerBuilder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(stream), svc)
                .await;
        }
    });
    let client = Arc::new(PqcMtlsClient {
        gateway: false,
        config: ProxyConfig {
            target_addr: addr.to_string(),
            server_name: "cas.phone-mcp.internal".into(),
            server_cert_sha384: srv_fp_hex,
            ca_cert_path: PathBuf::new(),
            readonly_cert_path: PathBuf::new(),
            readonly_key_path: PathBuf::new(),
            act_cert_path: None,
            act_key_path: None,
            adb_serial: None,
            adb_port: 8765,
            elicitation: None,
        },
        role: ClientRole::Act,
        connector: TlsConnector::from(cli_cfg),
        act_signer: Some(Arc::new(ActRequestSigner::from_pem(&act_key).unwrap())),
        biometric: Arc::new(BiometricGate::new(false, Duration::from_secs(600))),
        forward: None,
        #[cfg(target_os = "linux")]
        discovery: None,
        conn: Mutex::new(None),
    });
    let payload = Bytes::from_static(
        br#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"fixture_mutation"}}"#,
    );
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        client.send_streaming(Method::POST, "/mcp/act", &HeaderMap::new(), payload),
    )
    .await
    .unwrap();
    srv.abort();
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "a single state-changing call was issued"
    );
    assert!(
        result.is_err(),
        "the caller should be told the outcome is unknown"
    );
}

#[test]
fn recovery_only_accepts_the_explicit_missing_session_response() {
    assert!(is_session_not_found_404(
        StatusCode::NOT_FOUND,
        "Not Found: Session not found"
    ));
    assert!(!is_session_not_found_404(
        StatusCode::NOT_FOUND,
        "tool returned Session not found after applying"
    ));
    assert!(!is_session_not_found_404(
        StatusCode::BAD_GATEWAY,
        "Session not found"
    ));
}

#[tokio::test]
async fn dropping_session_stops_a_blocked_stream_reader() {
    let state = Arc::new(Mutex::new(StdioSessionState::default()));
    let guard = state.lock().await.stop.clone().drop_guard();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    spawn_session_task(&state, async move {
        std::future::pending::<()>().await;
        let _ = tx.send(());
    });
    drop(guard);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), rx)
            .await
            .unwrap()
            .is_err()
    );
}

#[test]
fn clean_eof_releases_only_its_own_readonly_session_once() {
    let mut state = StdioSessionState::default();
    assert!(take_readonly_session(&mut state, ClientRole::Readonly).is_none());
    state.session_id = Some("example-session".into());
    state.protocol_version = Some("2025-03-26".into());
    assert!(take_readonly_session(&mut state, ClientRole::Act).is_none());
    let headers = take_readonly_session(&mut state, ClientRole::Readonly).unwrap();
    assert_eq!(headers["mcp-session-id"], "example-session");
    assert_eq!(headers["mcp-protocol-version"], "2025-03-26");
    assert!(take_readonly_session(&mut state, ClientRole::Readonly).is_none());
}

#[test]
fn interrupted_post_finishes_only_the_outstanding_call_without_an_automatic_retry() {
    use serde_json::{Value, json};
    let mut pending = PendingReply(Some(json!("abc")));
    pending.observe(&json!({"id":"abc","method":"elicitation/create"}));
    pending.observe(&json!({"id":"other","result":{}}));
    let e: Value = serde_json::from_str(&pending.interrupted(ClientRole::Act).unwrap()).unwrap();
    assert_eq!(e["id"], "abc");
    assert_eq!(e["error"]["data"]["uncertain"], true);
    assert_eq!(e["error"]["data"]["auto_retry"], false);
    let mut sent = PendingReply(Some(json!(1)));
    sent.observe(&json!({"id":1,"result":{}}));
    assert!(sent.interrupted(ClientRole::Act).is_none());
    assert!(
        PendingReply::default()
            .interrupted(ClientRole::Readonly)
            .is_none()
    );
}
