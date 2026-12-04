#![forbid(unsafe_code)]

//! Unit, validation, redaction, and live `rvisor-infra-api` integration tests
//! for M6 ingress TLS certificates (`/v1/ingress/certs*`) and ACME HTTP-01
//! challenges (`/v1/ingress/acme/<host>/<token>`).

mod common;
use common::parse_json;

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use rvisor_sdk::{
    AcmeChallengeRecord, AdminClient, CertificateList, CertificateMetadata, Client, ClientConfig,
    CreateTenantRequest, Error, StoreCertificateRequest,
};

const ADMIN_KEY: &str = "rvk_sdk_ingress_certs_test_admin";
const SAMPLE_CERT_PEM: &str =
    "-----BEGIN CERTIFICATE-----\nMIIBTESTCERTDATA\n-----END CERTIFICATE-----\n";
const SAMPLE_SECRET_KEY: &str = "-----BEGIN PRIVATE KEY-----\nSUPER_SECRET_PRIVATE_KEY_MATERIAL_98765\n-----END PRIVATE KEY-----\n";

struct LiveApi {
    child: Child,
    http_url: String,
    internal_http_url: String,
    _dir: tempfile::TempDir,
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
    let dir = common::tempdir("rvisor-sdk-ingress-certs-live-");
    let mut cmd = Command::new(bin);
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--internal-listen",
        "127.0.0.1:0",
    ])
    .arg("--state-dir")
    .arg(dir.path().join("state"))
    .args(["--api-key", ADMIN_KEY, "--ready-timeout-ms", "200"])
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http_url: String::new(),
        internal_http_url: String::new(),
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
    let mut http = None;
    let mut internal_http = None;
    while http.is_none() || internal_http.is_none() {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report listening address");
        if let Some(addr) = line.strip_prefix("listening=") {
            http = Some(format!("http://{addr}"));
        } else if let Some(addr) = line.strip_prefix("internal_listen=") {
            internal_http = Some(format!("http://{addr}"));
        }
    }
    api.http_url = http.unwrap();
    api.internal_http_url = internal_http.unwrap();
    Some(api)
}

#[test]
fn store_certificate_request_debug_redacts_private_key() {
    let req = StoreCertificateRequest::new(SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY)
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
    };
    let acme_rt = AcmeChallengeRecord::from_json_str(&acme.to_json_string()).unwrap();
    assert_eq!(acme, acme_rt);

    let raw_meta = parse_json(
        r#"{"tenant_id":2,"cert_id":"cert-000000000000000000000055","hostname":"app.example.com","is_wildcard":false,"cert_chain_pem":"PEM","created_at_unix_ms":1700000000000,"expires_at_unix_ms":1800000000000}"#,
    )
    .unwrap();
    let meta = CertificateMetadata::from_json_str(&raw_meta.to_json_string()).unwrap();
    assert_eq!(meta.tenant_id, 2);
    assert_eq!(meta.cert_id, "cert-000000000000000000000055");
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
    let admin = AdminClient::connect("http://127.0.0.1:1").unwrap();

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
                client.set_acme_http01(bad, "tok123", "tok123.key"),
                Err(Error::InvalidInput(_))
            ),
            "expected InvalidInput for hostname={bad:?}"
        );
        assert!(
            matches!(
                client.set_acme_http01("app.example.com", bad, "tok123.key"),
                Err(Error::InvalidInput(_))
            ),
            "expected InvalidInput for token={bad:?}"
        );
        assert!(
            matches!(
                admin.lookup_acme_http01(bad, "tok123"),
                Err(Error::InvalidInput(_))
            ),
            "expected InvalidInput for lookup hostname={bad:?}"
        );
        assert!(
            matches!(
                admin.lookup_acme_http01("app.example.com", bad),
                Err(Error::InvalidInput(_))
            ),
            "expected InvalidInput for lookup token={bad:?}"
        );
    }

    // Empty key_authorization.
    assert!(matches!(
        client.set_acme_http01("app.example.com", "tok123", "   "),
        Err(Error::InvalidInput(_))
    ));

    // StoreCertificateRequest validations.
    let empty_pem = StoreCertificateRequest::new("   ", SAMPLE_SECRET_KEY);
    assert!(matches!(
        client.store_ingress_cert(&empty_pem),
        Err(Error::InvalidInput(_))
    ));

    let empty_key = StoreCertificateRequest::new(SAMPLE_CERT_PEM, "  ");
    assert!(matches!(
        client.store_ingress_cert(&empty_key),
        Err(Error::InvalidInput(_))
    ));

    let bad_host =
        StoreCertificateRequest::new(SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY).hostname("../evil.com");
    assert!(matches!(
        client.store_ingress_cert(&bad_host),
        Err(Error::InvalidInput(_))
    ));

    let zero_tenant = StoreCertificateRequest::new(SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY).tenant_id(0);
    assert!(matches!(
        client.store_ingress_cert(&zero_tenant),
        Err(Error::InvalidInput(_))
    ));

    // Invalid cert_id rejected client-side.
    assert!(matches!(
        client.get_ingress_cert("not-a-cert", None),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn live_api_acme_http01_and_ingress_certificates_roundtrip() {
    let Some(api) = start_live_api() else {
        return;
    };
    let client = Client::new(ClientConfig::new(&api.http_url).with_api_key(ADMIN_KEY)).unwrap();
    let admin = AdminClient::new(ClientConfig::new(&api.internal_http_url).with_api_key(ADMIN_KEY))
        .unwrap();

    // 1. Register custom domain and publish + look up ACME HTTP-01 challenge.
    let host = "tls-sdk.example.com";
    let dom = client
        .register_ingress_domain(host)
        .expect("register custom domain");
    let txt_token = dom.txt_token.clone().expect("txt_token");

    let set_resp = client
        .set_acme_http01(host, "acme_tok_001", "acme_tok_001.thumbprint_xyz")
        .expect("set ACME HTTP-01 challenge");
    assert_eq!(set_resp.hostname, host);
    assert_eq!(set_resp.token, "acme_tok_001");
    assert_eq!(set_resp.key_authorization, "acme_tok_001.thumbprint_xyz");

    let looked = admin
        .lookup_acme_http01(host, "acme_tok_001")
        .expect("lookup ACME HTTP-01 challenge");
    assert_eq!(looked.hostname, host);
    assert_eq!(looked.token, "acme_tok_001");
    assert_eq!(looked.key_authorization, "acme_tok_001.thumbprint_xyz");

    let missing_acme = admin.lookup_acme_http01(host, "no_such_token");
    assert!(
        matches!(missing_acme, Err(Error::NotFound { .. })),
        "expected NotFound for missing ACME token, got {missing_acme:?}"
    );

    // 2. Verify domain, then store a custom-domain certificate and a wildcard certificate.
    let verified = admin
        .verify_ingress_domain(host, &txt_token)
        .expect("verify custom domain");
    assert_eq!(verified.ownership_state, "verified");

    let custom_req = StoreCertificateRequest::new(SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY)
        .hostname(host)
        .expires_at_unix_ms(1_950_000_000_000);
    let stored_custom = client
        .store_ingress_cert(&custom_req)
        .expect("store custom domain cert");
    assert!(stored_custom.cert_id.starts_with("cert-"));
    assert_eq!(stored_custom.tenant_id, 1);
    assert_eq!(stored_custom.hostname.as_deref(), Some(host));
    assert!(!stored_custom.is_wildcard);
    assert_eq!(stored_custom.cert_chain_pem, SAMPLE_CERT_PEM);
    assert_eq!(stored_custom.expires_at_unix_ms, Some(1_950_000_000_000));

    let wildcard_req = StoreCertificateRequest::new(SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY);
    let stored_wildcard = admin
        .store_wildcard_cert(&wildcard_req)
        .expect("store admin wildcard cert");
    assert!(stored_wildcard.cert_id.starts_with("cert-"));
    assert_eq!(stored_wildcard.tenant_id, 0);
    assert!(stored_wildcard.is_wildcard);

    // 2b. List and get platform wildcard certificate via /internal/v1/ingress/wildcard-certs.
    let listed_wildcard = admin
        .list_wildcard_certs()
        .expect("list platform wildcard certs");
    assert_eq!(listed_wildcard.tenant_id, 0);
    assert!(
        listed_wildcard
            .certificates
            .iter()
            .any(|c| c.cert_id == stored_wildcard.cert_id && c.is_wildcard && c.tenant_id == 0),
        "expected wildcard cert in listing: {:?}",
        listed_wildcard.certificates
    );

    let fetched_wildcard = admin
        .get_wildcard_cert(&stored_wildcard.cert_id)
        .expect("get platform wildcard cert");
    assert_eq!(fetched_wildcard.cert_id, stored_wildcard.cert_id);
    assert_eq!(fetched_wildcard.tenant_id, 0);
    assert!(fetched_wildcard.is_wildcard);
    assert_eq!(fetched_wildcard.cert_chain_pem, SAMPLE_CERT_PEM);

    // 3. List and get certificates for default tenant.
    let listed = client
        .list_ingress_certs(None)
        .expect("list certs for default tenant");
    assert_eq!(listed.tenant_id, 1);
    assert!(
        listed
            .certificates
            .iter()
            .any(|c| c.cert_id == stored_custom.cert_id)
    );

    let fetched = client
        .get_ingress_cert(&stored_custom.cert_id, None)
        .expect("get custom cert");
    assert_eq!(fetched.cert_id, stored_custom.cert_id);
    assert_eq!(fetched.hostname.as_deref(), Some(host));
    assert_eq!(fetched.cert_chain_pem, SAMPLE_CERT_PEM);

    let missing_cert = client.get_ingress_cert("cert-000000000000000000999999", None);
    assert!(
        matches!(missing_cert, Err(Error::NotFound { .. })),
        "expected NotFound for missing cert, got {missing_cert:?}"
    );

    // 4. Tenant-scoped certificate storage and admin `?tenant_id=` query.
    let mut t_req = CreateTenantRequest::new(42);
    t_req.name = Some("cert-tenant-42".to_owned());
    admin.create_tenant(&t_req).expect("create tenant 42");

    let tenant_cert_req =
        StoreCertificateRequest::new(SAMPLE_CERT_PEM, SAMPLE_SECRET_KEY).tenant_id(42);
    let stored_t42 = client
        .store_ingress_cert(&tenant_cert_req)
        .expect("store tenant 42 cert");
    assert_eq!(stored_t42.tenant_id, 42);
    assert!(stored_t42.cert_id.starts_with("cert-"));

    let list_t42 = client
        .list_ingress_certs(Some(42))
        .expect("list certs for tenant 42");
    assert_eq!(list_t42.tenant_id, 42);
    assert_eq!(list_t42.certificates.len(), 1);
    assert_eq!(list_t42.certificates[0].cert_id, stored_t42.cert_id);

    let got_t42 = client
        .get_ingress_cert(&stored_t42.cert_id, Some(42))
        .expect("get cert for tenant 42");
    assert_eq!(got_t42.tenant_id, 42);
    assert_eq!(got_t42.cert_id, stored_t42.cert_id);
}
