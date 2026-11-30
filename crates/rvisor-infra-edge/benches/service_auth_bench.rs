#![forbid(unsafe_code)]

//! Per-request cost of the `ServiceRouter` auth gate (`ServiceAuthConfig::allows`), issue 278.
//!
//! `cargo bench -p rvisor-infra-edge --bench service_auth_bench`
//!
//! Every case runs in the same process, interleaved round by round, so the modes are compared
//! on one machine in one run. Each round times `ITERS` calls per case; the report gives the
//! median and min–max over `ROUNDS` rounds in ns per call.

use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http::HeaderMap;
use http::header::{AUTHORIZATION, HeaderValue};
use rvisor_infra_edge::service_router::{
    HashedServiceAuth, HashedServiceToken, ServiceAuthConfig, ServiceAuthSnapshot,
    service_token_hash,
};

const ITERS: u32 = 200_000;
const ROUNDS: usize = 15;

fn token(i: usize) -> (String, String) {
    let id = format!("{i:024x}");
    (id.clone(), format!("rvst_{id}.{}", "5e".repeat(32)))
}

fn hashed_auth(n_tokens: usize, max_age: Duration) -> Arc<HashedServiceAuth> {
    let auth = Arc::new(HashedServiceAuth::new());
    let tokens = (0..n_tokens)
        .map(|i| {
            let (token_id, tok) = token(i);
            let salt = [i as u8; 16];
            HashedServiceToken {
                token_id,
                salt,
                hash: service_token_hash(&salt, tok.as_bytes()),
            }
        })
        .collect();
    auth.install(ServiceAuthSnapshot {
        auth_required: true,
        tokens,
        fetched_at: Instant::now(),
        max_age,
    });
    auth
}

fn headers(value: Option<&str>) -> HeaderMap {
    let mut h = HeaderMap::new();
    if let Some(v) = value {
        h.insert(AUTHORIZATION, HeaderValue::from_str(v).unwrap());
    }
    h
}

fn main() {
    let (_, tok0) = token(0);
    let good = format!("Bearer {tok0}");
    let wrong_secret = format!("Bearer {}", tok0.replace(".5e", ".5f"));
    let unknown_id = format!("Bearer rvst_{}.{}", "f".repeat(24), "5e".repeat(32));

    let hashed_1 = ServiceAuthConfig::HashedTokens(hashed_auth(1, Duration::from_secs(3600)));
    let hashed_1024 = ServiceAuthConfig::HashedTokens(hashed_auth(1024, Duration::from_secs(3600)));
    let stale = ServiceAuthConfig::HashedTokens(hashed_auth(1, Duration::ZERO));
    let plain_1 = ServiceAuthConfig::BearerTokens(vec![tok0.as_bytes().to_vec()]);

    let cases: Vec<(&str, ServiceAuthConfig, HeaderMap, bool)> = vec![
        ("public", ServiceAuthConfig::Public, headers(None), true),
        ("bearer_plain_1_hit", plain_1, headers(Some(&good)), true),
        ("hashed_1_hit", hashed_1.clone(), headers(Some(&good)), true),
        (
            "hashed_1024_hit",
            hashed_1024.clone(),
            headers(Some(&good)),
            true,
        ),
        (
            "hashed_1024_wrong_secret",
            hashed_1024.clone(),
            headers(Some(&wrong_secret)),
            false,
        ),
        (
            "hashed_1024_unknown_id",
            hashed_1024,
            headers(Some(&unknown_id)),
            false,
        ),
        ("hashed_1_no_header", hashed_1, headers(None), false),
        ("hashed_1_stale", stale, headers(Some(&good)), false),
    ];
    for (name, cfg, h, want) in &cases {
        assert_eq!(cfg.allows(h), *want, "{name}");
    }

    let mut samples: Vec<Vec<f64>> = vec![Vec::with_capacity(ROUNDS); cases.len()];
    for _ in 0..ROUNDS {
        for (i, (_, cfg, h, _)) in cases.iter().enumerate() {
            let start = Instant::now();
            for _ in 0..ITERS {
                black_box(black_box(cfg).allows(black_box(h)));
            }
            samples[i].push(start.elapsed().as_nanos() as f64 / f64::from(ITERS));
        }
    }

    println!("# ServiceRouter auth gate: ns per ServiceAuthConfig::allows call");
    println!("# {ROUNDS} interleaved rounds x {ITERS} calls per case; median [min-max]");
    for (i, (name, ..)) in cases.iter().enumerate() {
        let s = &mut samples[i];
        s.sort_by(f64::total_cmp);
        println!(
            "{name:<26} {:>8.1} [{:.1}-{:.1}]",
            s[s.len() / 2],
            s[0],
            s[s.len() - 1]
        );
    }
}
