#![forbid(unsafe_code)]

//! Service-auth verify path (it sits before every request to an authenticated service) and the
//! in-process `ring` signer.
//!
//! ```sh
//! cargo bench -p rvisor-infra-api --bench service_auth
//! ```
//!
//! Prints mean ns/op, the median of 5 rounds per case.

use std::hint::black_box;
use std::time::Instant;

use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P384_SHA384_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair,
};
use rvisor_infra_api::{
    BalancingPolicy, CertificateMaterial, ExposureMode, IngressDirectory, IngressRemoteSigner,
    IngressSignRequest, IngressSignScheme, IngressTarget, IngressTlsMode, PrivateKeyBytes,
    RingIngressRemoteSigner, ServiceAuthMode, ServiceAuthSnapshot, ServiceTokenScope,
    ServiceTokenStore, authorize_service_request, build_tls13_server_cert_verify_payload,
};
use rvisor_protocol::JobId;

const ROUNDS: usize = 5;

fn bench(label: &str, iters: u64, mut op: impl FnMut()) {
    for _ in 0..iters / 10 {
        op();
    }
    let mut means: Vec<f64> = (0..ROUNDS)
        .map(|_| {
            let t = Instant::now();
            for _ in 0..iters {
                op();
            }
            t.elapsed().as_nanos() as f64 / iters as f64
        })
        .collect();
    means.sort_by(f64::total_cmp);
    println!(
        "{label:<58} {:>10.1} ns/op  (rounds {:.1}..{:.1})",
        means[ROUNDS / 2],
        means[0],
        means[ROUNDS - 1]
    );
}

fn directory_with(routes: usize) -> IngressDirectory {
    let dir = IngressDirectory::new("apps.rvisor.local").unwrap();
    for i in 0..routes - 1 {
        dir.upsert_route(
            (i % 100) as u64 + 1,
            true,
            &format!("r{i}.apps.rvisor.local"),
            ExposureMode::SharedProxy,
            IngressTarget::SingleJob {
                job_id: JobId::new(0, i as u64 + 1),
                network_id: 1,
                port: 8443,
                tls_mode: IngressTlsMode::Terminate,
                auth_mode: Default::default(),
            },
            None,
        )
        .unwrap();
    }
    dir.upsert_route(
        7,
        true,
        "web.apps.rvisor.local",
        ExposureMode::SharedProxy,
        IngressTarget::ReplicaPool {
            service_id: "web".into(),
            tenant_id: 7,
            network_id: 7,
            balancing_policy: BalancingPolicy::LeastInFlight,
            scale_from_zero: true,
            drain_timeout_ms: 1_000,
            hold_timeout_ms: None,
            max_held: None,
            replicas: vec![],
            auth_mode: ServiceAuthMode::BearerToken,
        },
        None,
    )
    .unwrap();
    dir
}

fn main() {
    let store = ServiceTokenStore::new();
    for t in 0..1_000u64 {
        store
            .issue(t % 50 + 100, ServiceTokenScope::Workspace, "filler")
            .unwrap();
    }
    let token = store
        .issue(7, ServiceTokenScope::Service("web".into()), "hot")
        .unwrap()
        .token;
    let mut wrong = token.clone();
    wrong.pop();
    wrong.push('0');
    let snapshot = ServiceAuthSnapshot {
        service_id: "web".into(),
        tenant_id: 7,
        auth_mode: ServiceAuthMode::BearerToken,
        tokens: store.hashes_for(7, "web"),
        token_version: store.version(7),
        directory_version: 1,
    };

    println!("== verify path (1,001 tokens in the store)");
    bench("ServiceTokenStore::verify hit", 200_000, || {
        black_box(store.verify(7, "web", black_box(&token)));
    });
    bench("ServiceTokenStore::verify wrong secret", 200_000, || {
        black_box(store.verify(7, "web", black_box(&wrong)));
    });
    bench(
        "ServiceAuthSnapshot::verify hit (router-local)",
        200_000,
        || {
            black_box(snapshot.verify(Some(black_box(&token))));
        },
    );
    for routes in [1_000usize, 10_000] {
        let dir = directory_with(routes);
        bench(
            &format!("IngressDirectory::service_auth, {routes} routes"),
            20_000,
            || {
                black_box(dir.service_auth(black_box("web")));
            },
        );
        bench(
            &format!("authorize_service_request hit, {routes} routes"),
            20_000,
            || {
                black_box(authorize_service_request(
                    &dir,
                    &store,
                    "web",
                    Some(black_box(&token)),
                ));
            },
        );
    }

    println!("== ring signer (TLS 1.3 CertificateVerify, 130-byte input)");
    let rng = SystemRandom::new();
    let signer = RingIngressRemoteSigner::new();
    let payload = build_tls13_server_cert_verify_payload(&[0x5a; 32]).unwrap();
    let p256 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let p384 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, &rng).unwrap();
    let ed = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    for (scheme, der, iters) in [
        (IngressSignScheme::EcdsaP256Sha256, p256.as_ref(), 20_000),
        (IngressSignScheme::EcdsaP384Sha384, p384.as_ref(), 2_000),
        (IngressSignScheme::Ed25519, ed.as_ref(), 20_000),
    ] {
        let material = CertificateMaterial {
            tenant_id: 7,
            cert_id: 1,
            hostname: Some("web.apps.rvisor.local".into()),
            is_wildcard: false,
            cert_chain_pem: String::new(),
            private_key: PrivateKeyBytes::new(der.to_vec()),
            created_at_unix_ms: 0,
            expires_at_unix_ms: None,
        };
        let req = IngressSignRequest {
            hostname: "web.apps.rvisor.local".into(),
            tenant_id: 7,
            cert_id: 1,
            scheme,
            payload: payload.clone(),
        };
        bench(
            &format!(
                "RingIngressRemoteSigner::sign {} (parse+sign)",
                scheme.as_str()
            ),
            iters,
            || {
                black_box(signer.sign(&req, &material).unwrap());
            },
        );
        match scheme {
            IngressSignScheme::EcdsaP256Sha256 | IngressSignScheme::EcdsaP384Sha384 => {
                let alg = if scheme == IngressSignScheme::EcdsaP256Sha256 {
                    &ECDSA_P256_SHA256_ASN1_SIGNING
                } else {
                    &ECDSA_P384_SHA384_ASN1_SIGNING
                };
                let kp = EcdsaKeyPair::from_pkcs8(alg, der, &rng).unwrap();
                bench(
                    &format!("  pre-parsed key sign {}", scheme.as_str()),
                    iters,
                    || {
                        black_box(kp.sign(&rng, &payload).unwrap());
                    },
                );
            }
            IngressSignScheme::Ed25519 => {
                let kp = Ed25519KeyPair::from_pkcs8(der).unwrap();
                bench("  pre-parsed key sign ed25519", iters, || {
                    black_box(kp.sign(&payload));
                });
            }
        }
    }
}
