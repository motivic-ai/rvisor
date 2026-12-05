use super::*;

#[test]
fn rejects_all_secret_argv_flags_with_file_and_env_hint() {
    for flag in [
        "--api-token",
        "--router-token",
        "--bearer-token",
        "--wakeup-token",
        "--push-token",
        "--warden-auth-key",
    ] {
        let err = rejected_secret_argv_error(flag).expect("flag must be rejected");
        assert!(err.contains(flag), "error missing flag {flag}: {err}");
        assert!(
            err.contains("-file"),
            "error missing *-file guidance for {flag}: {err}"
        );
        assert!(
            err.contains("RVISOR_"),
            "error missing env var guidance for {flag}: {err}"
        );
    }
}

#[test]
fn service_router_options_rejects_secret_argv_without_echoing_value() {
    const SECRET: &str = "super_secret_value_123";
    for flag in [
        "--api-token",
        "--router-token",
        "--bearer-token",
        "--wakeup-token",
        "--push-token",
        "--warden-auth-key",
    ] {
        for args in [
            vec![flag.to_owned(), SECRET.to_owned()],
            vec![format!("{flag}={SECRET}")],
            vec![flag.to_owned()],
        ] {
            let err = service_router_options(&args).unwrap_err();
            assert!(err.contains(flag), "missing {flag} in {err}");
            assert!(
                !err.contains(SECRET),
                "secret leaked into error for {flag}: {err}"
            );
        }
    }
}

#[test]
fn run_cli_version_flag_succeeds() {
    run_cli(&["-V".to_owned()]).unwrap();
    run_cli(&["--version".to_owned()]).unwrap();
}
