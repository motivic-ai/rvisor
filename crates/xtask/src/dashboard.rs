//! `cargo xtask dashboard-test`: run dashboard Python unit tests and Vitest suite.

use std::path::Path;
use std::process::{Command, Stdio};

use crate::util::run_checked;

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DashboardTestArgs {
    pub(crate) python_only: bool,
    pub(crate) js_only: bool,
    pub(crate) help: bool,
}

pub(crate) fn parse_dashboard_test_args(args: &[String]) -> Result<DashboardTestArgs, String> {
    let mut parsed = DashboardTestArgs::default();
    for arg in args {
        match arg.as_str() {
            "--python-only" => parsed.python_only = true,
            "--js-only" => parsed.js_only = true,
            "-h" | "--help" | "help" => parsed.help = true,
            other => {
                return Err(format!(
                    "unknown `dashboard-test` argument `{other}` (usage: cargo xtask dashboard-test [--python-only] [--js-only])"
                ));
            }
        }
    }
    if parsed.python_only && parsed.js_only {
        return Err("`--python-only` and `--js-only` cannot be combined".into());
    }
    Ok(parsed)
}

fn npm_is_available() -> bool {
    Command::new("npm")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub(crate) fn cmd_dashboard_test(root: &Path, args: &[String]) -> Result<(), String> {
    let parsed = parse_dashboard_test_args(args)?;
    if parsed.help {
        println!(
            "Usage: cargo xtask dashboard-test [--python-only] [--js-only]\n\n\
             Runs the dashboard Python dev-server unit tests (`python3 -B -m unittest discover -s dashboard -p 'test_*.py'`)\n\
             and the Vitest frontend suite (`npm test` in `dashboard/`) when `npm` and `dashboard/node_modules` are present."
        );
        return Ok(());
    }

    if !parsed.js_only {
        println!("==> Running dashboard Python unit tests");
        run_checked(
            Command::new("python3")
                .current_dir(root)
                .env("PYTHONDONTWRITEBYTECODE", "1")
                .args([
                    "-B",
                    "-m",
                    "unittest",
                    "discover",
                    "-s",
                    "dashboard",
                    "-p",
                    "test_*.py",
                ]),
            "dashboard Python unit tests",
        )?;
    }

    if !parsed.python_only {
        let dashboard_dir = root.join("dashboard");
        let has_node_modules = dashboard_dir.join("node_modules").is_dir();
        let has_npm = npm_is_available();
        if has_node_modules && has_npm {
            println!("==> Running dashboard Vitest suite (npm test)");
            run_checked(
                Command::new("npm").current_dir(&dashboard_dir).arg("test"),
                "dashboard Vitest suite",
            )?;
        } else if parsed.js_only {
            return Err(format!(
                "dashboard Vitest suite requested with --js-only, but {} (run `npm ci` in `dashboard/`)",
                if !has_npm {
                    "`npm` is not on PATH"
                } else {
                    "`dashboard/node_modules` is missing"
                }
            ));
        } else {
            println!(
                "==> Skipping dashboard Vitest suite ({})",
                if !has_npm {
                    "`npm` not found on PATH"
                } else {
                    "`dashboard/node_modules` not installed; run `npm ci` in `dashboard/` to enable"
                }
            );
        }
    }

    Ok(())
}
