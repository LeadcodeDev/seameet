use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const EXIT_DEADLINE: Duration = Duration::from_secs(20);

fn run_meet(vars: &[(&str, &str)]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_meet"))
        .env_clear()
        .env("NO_COLOR", "1")
        .envs(vars.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn meet");
    let started = Instant::now();
    while child.try_wait().expect("wait").is_none() {
        if started.elapsed() > EXIT_DEADLINE {
            child.kill().expect("kill");
            child.wait().expect("reap");
            panic!("meet kept running with {vars:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("output")
}

fn logs(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn partial_jwks_stops_the_server_and_names_the_variable() {
    let output = run_meet(&[
        ("SEAMEET_JWKS_URL", "https://idp.example.com/jwks.json"),
        ("SEAMEET_OIDC_ISSUER", "https://idp.example.com"),
        ("SEAMEET_OIDC_AUDIENSE", "seameet"),
    ]);
    assert!(!output.status.success());
    let logs = logs(&output);
    assert!(logs.contains("SEAMEET_OIDC_AUDIENCE"), "{logs}");
}

#[test]
fn missing_auth_mode_stops_the_server() {
    let output = run_meet(&[]);
    assert!(!output.status.success());
    let logs = logs(&output);
    assert!(logs.contains("SEAMEET_ALLOW_UNAUTHENTICATED"), "{logs}");
}
