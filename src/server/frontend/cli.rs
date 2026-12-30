//! The `rise` CLI, served by the server it talks to: `/cli/install.sh` and the
//! gzipped binaries in `server.cli_dir`. The script installs the version of
//! this server, from here where a binary is present, else from its GitHub
//! release, so an agent or a machine without GitHub access gets a matching CLI
//! with nothing but the Rise URL.

use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};

use super::load_static_file;
use crate::server::state::AppState;

const INSTALL_SCRIPT: &str = include_str!("install.sh");

pub fn cli_routes() -> Router<AppState> {
    Router::new()
        .route("/cli/install.sh", get(install_script))
        .route("/cli/{file}", get(binary))
}

async fn install_script(State(state): State<AppState>) -> Response {
    let targets = match state.server_settings.cli_dir.as_deref() {
        Some(dir) => served_targets(dir).await,
        None => Vec::new(),
    };
    let script = render(&state.public_url, env!("CARGO_PKG_VERSION"), &targets);
    (
        [
            (header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        script,
    )
        .into_response()
}

async fn binary(State(state): State<AppState>, Path(file): Path<String>) -> Response {
    let Some(dir) = state.server_settings.cli_dir.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if target_of(&file).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    match load_static_file(dir, &file).await {
        Some(bytes) => (
            [
                (header::CONTENT_TYPE, "application/gzip"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The target of a binary's file name, `rise-<target>.gz`.
fn target_of(file: &str) -> Option<&str> {
    let target = file.strip_prefix("rise-")?.strip_suffix(".gz")?;
    let valid = !target.is_empty()
        && target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    valid.then_some(target)
}

/// The targets `dir` has a binary for, sorted.
async fn served_targets(dir: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        tracing::warn!("CLI directory {dir} is unreadable; install.sh will use GitHub releases");
        return targets;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Some(target) = entry.file_name().to_str().and_then(target_of) {
            targets.push(target.to_string());
        }
    }
    targets.sort();
    targets
}

fn render(public_url: &str, version: &str, targets: &[String]) -> String {
    INSTALL_SCRIPT
        .replace("__RISE_URL__", &quote(public_url.trim_end_matches('/')))
        .replace("__VERSION__", &quote(version))
        .replace("__TARGETS__", &quote(&targets.join(" ")))
}

/// `value` as one single-quoted shell word.
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_binary_names_are_served() {
        assert_eq!(
            target_of("rise-x86_64-unknown-linux-musl.gz"),
            Some("x86_64-unknown-linux-musl")
        );
        for name in [
            "rise-.gz",
            "rise-x.tar",
            "other-x.gz",
            "rise-a/b.gz",
            "rise-..gz",
        ] {
            assert_eq!(target_of(name), None, "{name}");
        }
    }

    #[test]
    fn the_script_carries_this_server_and_its_binaries() {
        let targets = vec!["aarch64-unknown-linux-musl".to_string()];
        let script = render("https://rise.example.com/", "1.2.3", &targets);
        assert!(script.contains("RISE_URL='https://rise.example.com'\n"));
        assert!(script.contains("VERSION='1.2.3'\n"));
        assert!(script.contains("SERVED='aarch64-unknown-linux-musl'\n"));
        assert!(!script.contains("__"));
    }

    #[test]
    fn values_stay_one_shell_word() {
        assert_eq!(quote("a'b"), r"'a'\''b'");
    }

    #[tokio::test]
    async fn served_targets_lists_binaries_only() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "rise-x86_64-unknown-linux-musl.gz",
            "rise-aarch64-unknown-linux-musl.gz",
            "README",
        ] {
            tokio::fs::write(dir.path().join(name), b"").await.unwrap();
        }
        let targets = served_targets(dir.path().to_str().unwrap()).await;
        assert_eq!(
            targets,
            ["aarch64-unknown-linux-musl", "x86_64-unknown-linux-musl"]
        );
    }
}
