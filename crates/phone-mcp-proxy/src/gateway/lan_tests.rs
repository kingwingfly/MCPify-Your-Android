use super::*;
use crate::{BiometricGate, ClientRole, ProxyConfig, adb};
use hyper_util::rt::{TokioExecutor, TokioIo};
use phone_mcp_core::{
    config::{AllowedClients, ModePaths},
    pqc::{build_server_tls_config, extract_server_session_auth},
    types::RuntimeMode,
};
use std::{fs, os::unix::fs::MetadataExt, path::PathBuf, sync::Arc};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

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
    let (hint, advertised) = watch::channel(Some(target));
    let task = tokio::spawn(async move {
        loop {
            let (tcp, _) = tokio::select! {
                r = usb.accept() => r.unwrap(),
                r = wifi.accept() => r.unwrap(),
            };
            let peer = tls.accept(tcp).await.unwrap();
            extract_server_session_auth(peer.get_ref().1, &clients).unwrap();
            let advertised = advertised.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req| {
                    assert_eq!(req.method(), http::Method::HEAD);
                    assert_eq!(req.uri().path(), "/internal/agent/lan");
                    let mut reply = http::Response::builder().status(StatusCode::NO_CONTENT);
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
        let mut client = PqcMtlsClient::new(
            config.clone(),
            role,
            false,
            Arc::new(BiometricGate::new(true, Duration::ZERO)),
        )
        .unwrap();
        client.forward = Some(Arc::new(adb::Forward::managed(None, target.port())));
        hint.send_replace(Some(target));
        route.try_address(&client, local, false).await.unwrap();
        assert_eq!(route.active(), Some(local));
        assert_eq!(*route.forwarded_hint.lock(), Some(target));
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
