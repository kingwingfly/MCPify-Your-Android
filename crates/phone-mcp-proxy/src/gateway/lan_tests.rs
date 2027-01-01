use super::*;
use crate::{ClientRole, ProxyConfig, adb};
use hyper_util::rt::{TokioExecutor, TokioIo};
use phone_mcp_core::{
    config::{AllowedClients, ModePaths},
    pqc::{build_server_tls_config, extract_server_session_auth},
    types::RuntimeMode,
};
use std::{fs, os::unix::fs::MetadataExt, path::PathBuf, sync::Arc};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

#[test]
fn hosts_matches_whole_names_and_requires_one_private_ipv4() {
    let records = b"#example\n\
        ::1 mobile\n\
        10.0.0.2 mobile-dev # mobile\n\
        10.0.0.3\tTest.Lan  MOBILE.\tspare#comment\r\n\
        10.0.0.3 mobile # duplicate\n";
    for name in ["mobile", "Mobile.", "test.lan", "SPARE"] {
        assert_eq!(hosts_ipv4(records, name), Some(Ipv4Addr::new(10, 0, 0, 3)));
    }
    for name in ["dev", "missing", "comment", "example", "mob"] {
        assert_eq!(hosts_ipv4(records, name), None);
    }
    for records in [
        "::1 phone",
        "10.0.0.1 phone\n10.0.0.2 PHONE",
        "10.0.0.1 phone\n203.0.113.2 phone",
        "127.0.0.1 phone",
        "169.254.1.1 phone",
        "phone 10.0.0.1",
    ] {
        assert_eq!(hosts_ipv4(records.as_bytes(), "phone"), None);
    }
}

#[test]
fn owner_fallback_has_one_string_format_in_the_editor_and_gateway() {
    for value in ["192.168.16.42", "lab-phone", "test_1.lan", "Test.Host."] {
        let field = value.parse::<LanFallback>().unwrap();
        assert_eq!(field.to_string(), value);
        let json = serde_json::json!(value);
        assert_eq!(serde_json::to_value(&field).unwrap(), json);
        assert_eq!(serde_json::from_value::<LanFallback>(json).unwrap(), field);
    }
    for value in [
        "",
        "127.0.0.1",
        "example.localhost",
        "localhost.",
        "::1",
        "192.168.0.1:8765",
        "phone:8765",
        "p/q",
        "a..b",
        "10.22",
        "https://phone",
        "bad\nname",
        "-name",
        "phone#foo",
        "abc def",
        &"a".repeat(64),
    ] {
        assert!(value.parse::<LanFallback>().is_err());
    }
}

// scripts/test-lan.py supplies the two interfaces and a disposable phone PKI.
// Both sockets speak real pinned mTLS. Nothing sends a multicast packet.
#[tokio::test]
#[ignore]
async fn usb_hint_without_multicast() {
    assert_ne!(
        fs::metadata("/proc/self/ns/net").unwrap().ino().to_string(),
        std::env::var("PRISM_TEST_PARENT_NET").unwrap()
    );
    let root = PathBuf::from(std::env::var_os("PRISM_LAN_FIXTURE").unwrap());
    let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(&root.join("phone-a")));
    let config = ProxyConfig::load(&root.join("desktop/proxy.toml")).unwrap();
    let tls = TlsAcceptor::from(
        build_server_tls_config(
            &fs::read(paths.ca_cert_path).unwrap(),
            &fs::read(paths.server_cert_path).unwrap(),
            &fs::read(paths.server_key_path).unwrap(),
        )
        .unwrap(),
    );
    let clients = AllowedClients::load(&paths.allowed_clients_path).unwrap();
    let usb = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wifi = TcpListener::bind("10.96.40.4:0").await.unwrap();
    let local = usb.local_addr().unwrap();
    let target = wifi.local_addr().unwrap();
    let (hint, advertised) = tokio::sync::watch::channel(Some(target));
    let task = tokio::spawn(async move {
        loop {
            let (tcp, _) = tokio::select! {
                r = usb.accept() => r.unwrap(),
                r = wifi.accept() => r.unwrap(),
            };
            let peer = tls.accept(tcp).await.unwrap();
            let auth = extract_server_session_auth(peer.get_ref().1, &clients).unwrap();
            let advertised = advertised.clone();
            tokio::spawn(async move {
                let ready = std::sync::atomic::AtomicBool::new(!auth.role.allows_act());
                let service = hyper::service::service_fn(move |req| {
                    assert_eq!(req.method(), http::Method::HEAD);
                    let mut reply = http::Response::builder().status(StatusCode::NO_CONTENT);
                    if !ready.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        assert_eq!(req.uri().path(), "/internal/agent/approval");
                        return std::future::ready(
                            reply
                                .header("x-prism-approval", "mcp-v1")
                                .body(Full::new(Bytes::new())),
                        );
                    }
                    if req.uri().path() == "/internal/identity" {
                        assert!(!auth.role.allows_act());
                        return std::future::ready(reply.body(Full::new(Bytes::new())));
                    }
                    assert_eq!(req.uri().path(), "/internal/agent/lan");
                    if let Some(addr) = *advertised.borrow() {
                        reply = reply.header("x-prism-lan", addr.to_string());
                    }
                    std::future::ready(reply.body(Full::new(Bytes::new())))
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(peer), service)
                    .await;
            });
        }
    });
    let route = Discovery::new(target.port(), true, None);
    for role in [ClientRole::Readonly, ClientRole::Act] {
        let mut client = PqcMtlsClient::new(config.clone(), role, false).unwrap();
        client.forward = Some(Arc::new(adb::Forward::managed(None, target.port())));
        hint.send_replace(Some(target));
        route.try_address(&client, local, false).await.unwrap();
        assert_eq!(route.active(), Some(local));
        assert_eq!(*route.forwarded_hint.lock(), Some(target));
        assert_eq!(route.check(&config).await, LanCheck::Verified);
        assert_eq!(
            route.active(),
            Some(local),
            "check must not switch the route"
        );
        timeout(Duration::from_secs(3), route.discover(&client, None))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(route.active(), Some(target));
        // Explicit off on the phone blocks an old hint even on a valid TLS connection.
        route.try_address(&client, local, false).await.unwrap();
        hint.send_replace(None);
        assert!(route.try_address(&client, target, true).await.is_err());
        assert_eq!(route.active(), Some(local));
        for bad in [
            None,
            Some("10.96.40.4:1".parse().unwrap()),
            Some(local),
            Some(SocketAddr::new(
                "203.0.113.1".parse().unwrap(),
                target.port(),
            )),
        ] {
            hint.send_replace(bad);
            route.try_address(&client, local, false).await.unwrap();
            assert_eq!(*route.forwarded_hint.lock(), None);
        }
    }
    task.abort();
}
