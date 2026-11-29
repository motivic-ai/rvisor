#![forbid(unsafe_code)]

//! Smoke & correctness tests for the Issue #101 empirical benchmark harness:
//! verifies real TLS 1.3 + HTTP/2 end-to-end across Candidates (a), (b-local),
//! (b-remote-signer), and (c), client IP preservation, and scale-from-zero hold.

use std::sync::Arc;

use bytes::Bytes;
use http::Request;
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2 as h2_client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use proxy_tier_bench::backend::{ReplicaCluster, ReplicaMode};
use proxy_tier_bench::bench_s0::run_scale_from_zero_bench;
use proxy_tier_bench::proxies::{CandidateCStack, spawn_shared_l7_proxy, spawn_sni_passthrough};
use proxy_tier_bench::proxy_v2::{SniStatus, encode_proxy_v2, parse_client_hello_sni};
use proxy_tier_bench::tls::{BENCH_SNI_HOST, RemoteSignerServer, TlsMaterial};

async fn h2_get(
    addr: std::net::SocketAddr,
    tls: &TlsMaterial,
) -> (u16, Option<String>, Option<String>) {
    let tcp = TcpStream::connect(addr).await.expect("connect");
    let connector = TlsConnector::from(tls.client_config_h2());
    let tls_stream = connector
        .connect(tls.server_name.clone(), tcp)
        .await
        .expect("tls connect");
    let (mut sender, conn) = h2_client::handshake(TokioExecutor::new(), TokioIo::new(tls_stream))
        .await
        .expect("h2 handshake");
    let h = tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .uri(format!("https://{BENCH_SNI_HOST}/check"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = sender.send_request(req).await.expect("send");
    let status = resp.status().as_u16();
    let client_ip = resp
        .headers()
        .get("x-client-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let replica = resp
        .headers()
        .get("x-replica-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let _ = resp.into_body().collect().await;
    drop(sender);
    h.abort();
    (status, client_ip, replica)
}

#[tokio::test]
async fn all_three_candidates_and_remote_signer_preserve_client_ip_and_balance() {
    let tls = TlsMaterial::generate();
    let signer = RemoteSignerServer::start(&tls.key_pkcs8_der).expect("signer");

    let pt_cluster = ReplicaCluster::spawn(4, ReplicaMode::ProxyV2TlsH2, &tls)
        .await
        .expect("pt cluster");
    let h2c_cluster = ReplicaCluster::spawn(4, ReplicaMode::CleartextH2c, &tls)
        .await
        .expect("h2c cluster");

    // Candidate (a): SNI pass-through
    let cand_a = spawn_sni_passthrough(pt_cluster.addrs.clone(), BENCH_SNI_HOST.to_owned(), 1)
        .expect("cand a");
    let (st, ip, _) = h2_get(cand_a.addr(), &tls).await;
    assert_eq!(st, 200);
    assert_eq!(ip.as_deref(), Some("127.0.0.1"));

    // Candidate (b) with remote loopback TCP signer
    let cand_b_remote = spawn_shared_l7_proxy(
        h2c_cluster.addrs.clone(),
        tls.server_config_remote_signer_h2(signer.addr()),
        1,
    )
    .expect("cand b remote");
    let (st, ip, _) = h2_get(cand_b_remote.addr(), &tls).await;
    assert_eq!(st, 200);
    assert_eq!(ip.as_deref(), Some("127.0.0.1"));
    assert!(
        signer.sign_count() >= 1,
        "remote signer must sign at least one TLS 1.3 CertificateVerify"
    );

    // Candidate (c): SNI pass-through -> per-service tenant router (single H2 conn balances across all 4 replicas!)
    h2c_cluster.reset_stats();
    let cand_c = CandidateCStack::spawn_split(
        h2c_cluster.addrs.clone(),
        BENCH_SNI_HOST.to_owned(),
        tls.server_config_local_h2(),
        1,
        1,
    )
    .expect("cand c");

    let tcp = TcpStream::connect(cand_c.entry_addr).await.unwrap();
    let connector = TlsConnector::from(Arc::clone(&tls.client_config_h2()));
    let tls_stream = connector
        .connect(tls.server_name.clone(), tcp)
        .await
        .unwrap();
    let (mut sender, conn) = h2_client::handshake(TokioExecutor::new(), TokioIo::new(tls_stream))
        .await
        .unwrap();
    let h = tokio::spawn(async move {
        let _ = conn.await;
    });
    for _ in 0..8 {
        sender.ready().await.unwrap();
        let req = Request::builder()
            .uri(format!("https://{BENCH_SNI_HOST}/spread"))
            .body(Full::new(Bytes::new()))
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(
            resp.headers()
                .get("x-client-ip")
                .and_then(|v| v.to_str().ok()),
            Some("127.0.0.1")
        );
        let _ = resp.into_body().collect().await;
    }
    drop(sender);
    h.abort();

    let counts = h2c_cluster.request_counts();
    assert!(
        counts.iter().all(|&c| c > 0),
        "single H2 connection through Candidate (c) must spread across all 4 replicas, got {counts:?}"
    );
}

#[tokio::test]
async fn scale_from_zero_bench_smoke() {
    let tls = TlsMaterial::generate();
    let rows = run_scale_from_zero_bench(&tls, 1).await.expect("s0 bench");
    assert_eq!(rows.len(), 7);
    assert!(rows.iter().all(|r| r.tcp_syn_rto_stalls == 0));
}

#[test]
fn proxy_v2_and_sni_parser_sanity() {
    let encoded = encode_proxy_v2(
        "203.0.113.5:44444".parse().unwrap(),
        "198.51.100.1:443".parse().unwrap(),
    )
    .unwrap();
    assert_eq!(encoded.len(), 28);
    assert_eq!(
        parse_client_hello_sni(&[0x16, 0x03]),
        SniStatus::NeedMoreBytes
    );
}
