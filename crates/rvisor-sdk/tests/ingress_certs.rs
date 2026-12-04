#![forbid(unsafe_code)]

//! Unit, validation, redaction, and live `rvisor-infra-api` integration tests
//! for M6 ingress TLS certificates (`/v1/ingress/certs*`) and ACME HTTP-01
//! challenges (`/v1/ingress/acme/<host>/<token>`).

mod common;
use common::parse_json;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use rvisor_sdk::{
    AcmeChallengeRecord, CertificateList, CertificateMetadata, Client, ClientConfig,
    CreateTenantRequest, Error, StoreCertificateRequest,
};

const ADMIN_KEY: &str = "rvk_sdk_ingress_certs_test_admin";
const SAMPLE_CERT_PEM: &str =
    "-----BEGIN CERTIFICATE-----\nMIIBTESTCERTDATA\n-----END CERTIFICATE-----\n";
const SAMPLE_SECRET_KEY: &str = "-----BEGIN PRIVATE KEY-----\nSUPER_SECRET_PRIVATE_KEY_MATERIAL_98765\n-----END PRIVATE KEY-----\n";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-sdk-ingress-certs-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct LiveApi {
    child: Child,
    http_url: String,
    _dir: TempDir,
}

impl Drop for LiveApi {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn api_bin() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let profile = exe.ancestors().find(|p| {
        matches!(
            p.file_name().and_then(|s| s.to_str()),
            Some("debug" | "release")
        )
    })?;
    let bin = profile.join("rvisor-infra-api");
    bin.is_file().then_some(bin)
}

fn start_live_api() -> Option<LiveApi> {
    let Some(bin) = api_bin() else {
        eprintln!("skipping live test: build `rvisor-infra-api` first");
        return None;
    };
    let dir = TempDir::new("live");
    let mut cmd = Command::new(bin);
    cmd.args(["--listen", "127.0.0.1:0"])
        .arg("--state-dir")
        .arg(dir.0.join("state"))
        .args(["--api-key", ADMIN_KEY, "--ready-timeout-ms", "200"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http_url: String::new(),
        _dir: dir,
    };
    let stdout = api.child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    loop {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report listening address");
        if let Some(addr) = line.strip_prefix("listening=") {
            api.http_url = format!("http://{addr}");
            break;
        }
    }
    Some(api)
}

#[test]
fn store_certificate_request_debug_redacts_private_key() {
    let req = StoreCertificateRequest::new(7, SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY)
        .hostname("app.example.com")
        .tenant_id(3)
        .expires_at_unix_ms(1_900_000_000_000);
    let dbg = format!("{req:?}");
    assert!(
        dbg.contains("<redacted>"),
        "Debug output must redact private_key: {dbg}"
    );
    assert!(
        !dbg.contains("SUPER_SECRET_PRIVATE_KEY_MATERIAL_98765"),
        "Debug output leaked private_key material: {dbg}"
    );
}

#[test]
fn json_roundtrip_for_acme_and_certificate_types() {
    let acme = AcmeChallengeRecord {
        hostname: "app.example.com".to_owned(),
        token: "tok_12345".to_owned(),
        key_authorization: "tok_12345.thumbprint".to_owned(),
        directory_version: 9,
    };
    let acme_rt = AcmeChallengeRecord::from_json_str(&acme.to_json_string()).unwrap();
    assert_eq!(acme, acme_rt);

    let raw_meta = parse_json(
        r#"{"tenant_id":2,"cert_id":55,"hostname":"app.example.com","is_wildcard":false,"cert_chain_pem":"PEM","private_key":"<redacted-private-key>","created_at_unix_ms":1700000000000,"expires_at_unix_ms":1800000000000}"#,
    )
    .unwrap();
    let meta = CertificateMetadata::from_json_str(&raw_meta.to_json_string()).unwrap();
    assert_eq!(meta.tenant_id, 2);
    assert_eq!(meta.cert_id, 55);
    assert_eq!(meta.hostname.as_deref(), Some("app.example.com"));
    assert!(!meta.is_wildcard);
    assert_eq!(meta.cert_chain_pem, "PEM");
    assert_eq!(meta.expires_at_unix_ms, Some(1_800_000_000_000));
    let meta_json = meta.to_json_string();
    assert!(!meta_json.contains("private_key"));

    let list = CertificateList {
        tenant_id: 2,
        certificates: vec![meta.clone()],
    };
    let list_rt = CertificateList::from_json_str(&list.to_json_string()).unwrap();
    assert_eq!(list, list_rt);
}

#[test]
fn client_side_validation_rejects_invalid_inputs() {
    let client = Client::connect("http://127.0.0.1:1").unwrap();

    // Invalid path segments for ACME endpoints.
    for bad in [
        "",
        ".",
        "..",
        "a..b",
        "bad/host",
        "bad\\host",
        "bad?host",
        "bad#host",
        "bad host",
        "bad\nhost",
        "host\r\n",
        " host",
    ] {
        assert!(
            matches!(
                client.admin().set_acme_http01(bad, "tok123", "tok123.key"),
                Err(Error::InvalidInput(_))
            ),
            "expected InvalidInput for hostname={bad:?}"
        );
        assert!(
            matches!(
                client
                    .admin()
                    .set_acme_http01("app.example.com", bad, "tok123.key"),
                Err(Error::InvalidInput(_))
            ),
            "expected InvalidInput for token={bad:?}"
        );
        assert!(
            matches!(
                client.admin().lookup_acme_http01(bad, "tok123"),
                Err(Error::InvalidInput(_))
            ),
            "expected InvalidInput for lookup hostname={bad:?}"
        );
        assert!(
            matches!(
                client.admin().lookup_acme_http01("app.example.com", bad),
                Err(Error::InvalidInput(_))
            ),
            "expected InvalidInput for lookup token={bad:?}"
        );
    }

    // Empty key_authorization.
    assert!(matches!(
        client
            .admin()
            .set_acme_http01("app.example.com", "tok123", "   "),
        Err(Error::InvalidInput(_))
    ));

    // StoreCertificateRequest validations.
    let zero_id = StoreCertificateRequest::new(0, SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY);
    assert!(matches!(
        client.admin().store_ingress_cert(&zero_id),
        Err(Error::InvalidInput(_))
    ));

    let empty_pem = StoreCertificateRequest::new(1, "   ", SAMPLE_SECRET_KEY);
    assert!(matches!(
        client.admin().store_ingress_cert(&empty_pem),
        Err(Error::InvalidInput(_))
    ));

    let empty_key = StoreCertificateRequest::new(1, SAMPLE_CERT_PEM, "  ");
    assert!(matches!(
        client.admin().store_ingress_cert(&empty_key),
        Err(Error::InvalidInput(_))
    ));

    let bad_host =
        StoreCertificateRequest::new(1, SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY).hostname("../evil.com");
    assert!(matches!(
        client.admin().store_ingress_cert(&bad_host),
        Err(Error::InvalidInput(_))
    ));

    let zero_tenant =
        StoreCertificateRequest::new(1, SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY).tenant_id(0);
    assert!(matches!(
        client.admin().store_ingress_cert(&zero_tenant),
        Err(Error::InvalidInput(_))
    ));

    // list/get validations (`tenant_id = Some(0)` is allowed for platform wildcard certs).
    assert!(matches!(
        client.admin().get_ingress_cert(0, None),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn live_api_acme_http01_and_ingress_certificates_roundtrip() {
    let Some(api) = start_live_api() else {
        return;
    };
    let client = Client::new(ClientConfig::new(&api.http_url).with_api_key(ADMIN_KEY)).unwrap();

    // 1. Register custom domain and publish + look up ACME HTTP-01 challenge.
    let host = "tls-sdk.example.com";
    let dom = client
        .admin()
        .register_ingress_domain(host)
        .expect("register custom domain");
    let txt_token = dom.txt_token.clone().expect("txt_token");

    let set_resp = client
        .admin()
        .set_acme_http01(host, "acme_tok_001", "acme_tok_001.thumbprint_xyz")
        .expect("set ACME HTTP-01 challenge");
    assert_eq!(set_resp.hostname, host);
    assert_eq!(set_resp.token, "acme_tok_001");
    assert_eq!(set_resp.key_authorization, "acme_tok_001.thumbprint_xyz");
    assert!(set_resp.directory_version > 0);

    let looked = client
        .admin()
        .lookup_acme_http01(host, "acme_tok_001")
        .expect("lookup ACME HTTP-01 challenge");
    assert_eq!(looked.hostname, host);
    assert_eq!(looked.token, "acme_tok_001");
    assert_eq!(looked.key_authorization, "acme_tok_001.thumbprint_xyz");

    let missing_acme = client.admin().lookup_acme_http01(host, "no_such_token");
    assert!(
        matches!(missing_acme, Err(Error::NotFound { .. })),
        "expected NotFound for missing ACME token, got {missing_acme:?}"
    );

    // 2. Verify domain, then store a custom-domain certificate and a wildcard certificate.
    let verified = client
        .admin()
        .verify_ingress_domain(host, &txt_token)
        .expect("verify custom domain");
    assert_eq!(verified.ownership_state, "verified");

    let custom_req = StoreCertificateRequest::new(101, SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY)
        .hostname(host)
        .expires_at_unix_ms(1_950_000_000_000);
    let stored_custom = client
        .admin()
        .store_ingress_cert(&custom_req)
        .expect("store custom domain cert");
    assert_eq!(stored_custom.cert_id, 101);
    assert_eq!(stored_custom.tenant_id, 1);
    assert_eq!(stored_custom.hostname.as_deref(), Some(host));
    assert!(!stored_custom.is_wildcard);
    assert_eq!(stored_custom.cert_chain_pem, SAMPLE_CERT_PEM);
    assert_eq!(stored_custom.expires_at_unix_ms, Some(1_950_000_000_000));

    let wildcard_req =
        StoreCertificateRequest::new(202, SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY).wildcard(true);
    let stored_wildcard = client
        .admin()
        .store_ingress_cert(&wildcard_req)
        .expect("store admin wildcard cert");
    assert_eq!(stored_wildcard.cert_id, 202);
    assert_eq!(stored_wildcard.tenant_id, 0);
    assert!(stored_wildcard.is_wildcard);

    // 2b. List and get platform wildcard certificate via `tenant_id = Some(0)` (`PLATFORM_WILDCARD_TENANT_ID`).
    let listed_wildcard = client
        .admin()
        .list_ingress_certs(Some(0))
        .expect("list platform wildcard certs via tenant_id=0");
    assert_eq!(listed_wildcard.tenant_id, 0);
    assert!(
        listed_wildcard
            .certificates
            .iter()
            .any(|c| c.cert_id == 202 && c.is_wildcard && c.tenant_id == 0),
        "expected wildcard cert 202 in tenant_id=0 listing: {:?}",
        listed_wildcard.certificates
    );

    let fetched_wildcard = client
        .admin()
        .get_ingress_cert(202, Some(0))
        .expect("get platform wildcard cert 202 via tenant_id=0");
    assert_eq!(fetched_wildcard.cert_id, 202);
    assert_eq!(fetched_wildcard.tenant_id, 0);
    assert!(fetched_wildcard.is_wildcard);
    assert_eq!(fetched_wildcard.cert_chain_pem, SAMPLE_CERT_PEM);

    // 3. List and get certificates for default tenant.
    let listed = client
        .admin()
        .list_ingress_certs(None)
        .expect("list certs for default tenant");
    assert_eq!(listed.tenant_id, 1);
    assert!(listed.certificates.iter().any(|c| c.cert_id == 101));

    let fetched = client
        .admin()
        .get_ingress_cert(101, None)
        .expect("get custom cert 101");
    assert_eq!(fetched.cert_id, 101);
    assert_eq!(fetched.hostname.as_deref(), Some(host));
    assert_eq!(fetched.cert_chain_pem, SAMPLE_CERT_PEM);

    let missing_cert = client.admin().get_ingress_cert(999_999, None);
    assert!(
        matches!(missing_cert, Err(Error::NotFound { .. })),
        "expected NotFound for missing cert, got {missing_cert:?}"
    );

    // 4. Tenant-scoped certificate storage and admin `?tenant_id=` query.
    let mut t_req = CreateTenantRequest::new(42);
    t_req.name = Some("cert-tenant-42".to_owned());
    client
        .admin()
        .create_tenant(&t_req)
        .expect("create tenant 42");

    let tenant_cert_req =
        StoreCertificateRequest::new(303, SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY).tenant_id(42);
    let stored_t42 = client
        .admin()
        .store_ingress_cert(&tenant_cert_req)
        .expect("store tenant 42 cert");
    assert_eq!(stored_t42.tenant_id, 42);
    assert_eq!(stored_t42.cert_id, 303);

    let list_t42 = client
        .admin()
        .list_ingress_certs(Some(42))
        .expect("list certs for tenant 42");
    assert_eq!(list_t42.tenant_id, 42);
    assert_eq!(list_t42.certificates.len(), 1);
    assert_eq!(list_t42.certificates[0].cert_id, 303);

    let got_t42 = client
        .admin()
        .get_ingress_cert(303, Some(42))
        .expect("get cert 303 for tenant 42");
    assert_eq!(got_t42.tenant_id, 42);
    assert_eq!(got_t42.cert_id, 303);
}
