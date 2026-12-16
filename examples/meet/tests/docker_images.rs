use std::fs;
use std::path::{Path, PathBuf};

fn meet_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn instructions<'a>(dockerfile: &'a str, keyword: &str) -> Vec<&'a str> {
    dockerfile
        .lines()
        .map(str::trim)
        .filter_map(|l| {
            let (head, rest) = l.split_once(char::is_whitespace)?;
            head.eq_ignore_ascii_case(keyword).then_some(rest.trim())
        })
        .collect()
}

fn final_stage(dockerfile: &str) -> &str {
    let start = dockerfile
        .match_indices("\nFROM ")
        .last()
        .map_or(0, |(i, _)| i);
    &dockerfile[start..]
}

fn parse_version(v: &str) -> Vec<u32> {
    v.split('.').map(|p| p.parse().expect("version")).collect()
}

fn workspace_rust_version() -> Vec<u32> {
    let manifest = read(&meet_dir().join("../../Cargo.toml"));
    let line = manifest
        .lines()
        .find(|l| l.trim_start().starts_with("rust-version"))
        .expect("rust-version");
    parse_version(line.split('"').nth(1).expect("quoted"))
}

fn image_is_pinned(image: &str) -> bool {
    let image = image.split_whitespace().next().unwrap_or_default();
    match image.rsplit_once(':') {
        Some((_, tag)) => {
            tag.chars().filter(|c| *c == '.').count() >= 2
                || tag
                    .split('-')
                    .any(|p| p.len() == 8 && p.bytes().all(|b| b.is_ascii_digit()))
        }
        None => false,
    }
}

fn assert_runs_as_non_root(dockerfile: &str, base_is_unprivileged: bool) {
    let last = final_stage(dockerfile);
    let users = instructions(last, "USER");
    let non_root = match users.last() {
        Some(user) => !matches!(*user, "root" | "0" | "0:0" | "root:root"),
        None => base_is_unprivileged,
    };
    assert!(non_root, "final stage runs as root");
}

#[test]
fn server_image_builds_with_the_workspace_toolchain() {
    let dockerfile = read(&meet_dir().join("server/Dockerfile"));
    let builder = instructions(&dockerfile, "FROM")
        .into_iter()
        .find(|f| f.starts_with("rust:"))
        .expect("rust builder");
    let tag = builder
        .split_whitespace()
        .next()
        .and_then(|i| i.split_once(':'))
        .map(|(_, t)| t)
        .expect("tag");
    let version = parse_version(tag.split('-').next().expect("version"));
    assert!(version >= workspace_rust_version(), "{tag}");
}

#[test]
fn server_image_is_locked_complete_and_unprivileged() {
    let dockerfile = read(&meet_dir().join("server/Dockerfile"));
    let build = instructions(&dockerfile, "RUN")
        .into_iter()
        .find(|r| r.contains("cargo build"))
        .expect("cargo build");
    assert!(build.contains("--locked"), "{build}");
    assert!(build.contains("--features s3"), "{build}");
    for from in instructions(&dockerfile, "FROM") {
        assert!(image_is_pinned(from), "{from}");
    }
    let last = final_stage(&dockerfile);
    assert!(!instructions(last, "HEALTHCHECK").is_empty());
    let exposed = instructions(last, "EXPOSE").join(" ");
    for port in ["3001/tcp", "3002/tcp", "10000/udp"] {
        assert!(exposed.contains(port), "{port}");
    }
    assert_runs_as_non_root(&dockerfile, false);
}

#[test]
fn frontend_image_ignores_host_artifacts_and_is_pinned() {
    let frontend = meet_dir().join("frontend");
    let ignore = read(&frontend.join(".dockerignore"));
    let entries: Vec<&str> = ignore.lines().map(str::trim).collect();
    for entry in ["node_modules", "dist", "*.local", ".env*"] {
        assert!(entries.contains(&entry), "{entry}");
    }
    let dockerfile = read(&frontend.join("Dockerfile"));
    let froms = instructions(&dockerfile, "FROM");
    for from in &froms {
        assert!(image_is_pinned(from), "{from}");
    }
    let pnpm = dockerfile
        .split("pnpm@")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("pnpm pinned");
    assert_eq!(pnpm.split('.').count(), 3, "{pnpm}");
    let unprivileged_base = froms
        .last()
        .is_some_and(|f| f.starts_with("nginxinc/nginx-unprivileged:"));
    assert_runs_as_non_root(&dockerfile, unprivileged_base);
}

#[test]
fn server_image_sets_no_open_mode() {
    let dockerfile = read(&meet_dir().join("server/Dockerfile"));
    let enabled = dockerfile
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .any(|l| l.contains("SEAMEET_ALLOW_UNAUTHENTICATED"));
    assert!(
        !enabled,
        "the image must not start unauthenticated by default"
    );
}

#[test]
fn server_image_keeps_recordings_on_a_volume_the_user_owns() {
    let dockerfile = read(&meet_dir().join("server/Dockerfile"));
    let last = final_stage(&dockerfile);
    let dir = "/var/lib/seameet/recordings";
    assert!(last.contains(&format!("SEAMEET_RECORDING_DIR={dir}")));
    assert_eq!(instructions(last, "VOLUME"), vec![dir]);
    assert!(last.contains(&format!("mkdir -p {dir}")));
    assert!(last.contains("chown -R 10001:10001 /var/lib/seameet"));
}

#[test]
fn frontend_image_takes_endpoints_and_connect_src_from_the_deployment() {
    let dockerfile = read(&meet_dir().join("frontend/Dockerfile"));
    let args = instructions(&dockerfile, "ARG");
    for arg in ["VITE_WS_URL=", "VITE_HTTP_URL="] {
        assert!(args.contains(&arg), "{arg}");
    }
    let build_at = dockerfile.find("pnpm run build").expect("build");
    let unset_at = dockerfile.find("unset VITE_WS_URL").expect("unset");
    assert!(unset_at < build_at);
    let last = final_stage(&dockerfile);
    assert!(last.contains("NGINX_ENVSUBST_FILTER=^SEAMEET_"));
    assert!(last.contains("SEAMEET_CONNECT_SRC="));

    let headers = read(&meet_dir().join("frontend/security-headers.conf"));
    assert!(headers.contains("${SEAMEET_CONNECT_SRC}"));
    assert!(!headers.contains(":3001"));
}
