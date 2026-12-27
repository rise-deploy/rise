//! Docker-backend driver: a self-contained compose stack handling bring-up, CLI
//! extraction, Traefik reach, and teardown.

use anyhow::{Context, Result};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use super::{Backend, BackendKind, CliAuth, SampleApp};
use crate::cli::{self, CliOutput};
use crate::dex::DexEndpoint;
use crate::http::{self, HttpResponse};
use crate::report;
use crate::token;

// Matches config/docker.yaml + the docker-compose.standalone.local.yaml overlay.
const SECRET_B64: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const PUBLIC_URL: &str = "http://rise.localhost:3000";
const RISE_URL: &str = "http://localhost:3000";
const TRAEFIK_URL: &str = "http://localhost";

pub struct DockerBackend {
    repo_root: PathBuf,
    image_repository: String,
    /// The image tag the stack currently runs. In the upgrade flow this starts at
    /// the older `RISE_E2E_UPGRADE_FROM` version and `upgrade` flips it to the
    /// target; otherwise it's always the target (`RISE_IMAGE_TAG`).
    image_tag: String,
    /// The target tag to switch to on `upgrade`; `Some` only in the upgrade flow.
    upgrade_target: Option<String>,
    ci_token: String,
    dex: DexEndpoint,
    /// Where the CLI binary is extracted to (set in `bring_up`).
    cli_bin: Option<PathBuf>,
    extract_container: String,
}

impl DockerBackend {
    pub fn new() -> Result<Self> {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .canonicalize()
            .context("resolve repo root from CARGO_MANIFEST_DIR")?;
        let image_repository = std::env::var("RISE_IMAGE_REPOSITORY")
            .unwrap_or_else(|_| "ghcr.io/rise-deploy/rise".to_string());
        let target_tag = std::env::var("RISE_IMAGE_TAG")
            .context("RISE_IMAGE_TAG must be set for the docker backend")?;
        // In the upgrade flow the stack first comes up on the older version and
        // `upgrade` switches it to the target tag in place.
        let upgrade_from = std::env::var("RISE_E2E_UPGRADE_FROM")
            .ok()
            .filter(|s| !s.is_empty());
        let (image_tag, upgrade_target) = match upgrade_from {
            Some(old) => (old, Some(target_tag)),
            None => (target_tag, None),
        };
        let ci_token = token::mint_ci_token(SECRET_B64, PUBLIC_URL)?;
        let dex = DexEndpoint {
            token_url: "http://127.0.0.1:5556/dex/token".to_string(),
            client_id: "rise-backend".to_string(),
            client_secret: "rise-backend-secret".to_string(),
            issuer: "http://rise-dex:5556/dex".to_string(),
        };
        Ok(Self {
            repo_root,
            image_repository,
            image_tag,
            upgrade_target,
            ci_token,
            dex,
            cli_bin: None,
            extract_container: format!("rise-e2e-cli-{}", std::process::id()),
        })
    }

    fn image(&self) -> String {
        format!("{}:{}", self.image_repository, self.image_tag)
    }

    /// Extract the `rise` CLI from the currently-configured image so the harness
    /// runs a CLI that exactly matches the running server. Called on bring-up and
    /// again after an upgrade (to pick up the new version's CLI).
    fn extract_cli(&mut self) -> Result<()> {
        let tmp = self
            .repo_root
            .join("target")
            .join(format!("e2e-cli-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).context("create CLI extract dir")?;
        let bin = tmp.join("rise");

        // A previous extraction (e.g. on bring-up) may have left the container behind.
        let mut pre_rm = Command::new("docker");
        pre_rm.args(["rm", "-f", &self.extract_container]);
        let _ = cli::run(pre_rm);

        let mut create = Command::new("docker");
        create.args(["create", "--name", &self.extract_container, &self.image()]);
        cli::run_checked(create).context("docker create (CLI extract)")?;

        let mut cp = Command::new("docker");
        cp.arg("cp")
            .arg(format!("{}:/usr/local/bin/rise", self.extract_container));
        cp.arg(&bin);
        cli::run_checked(cp).context("docker cp rise binary")?;

        let mut rm = Command::new("docker");
        rm.args(["rm", "-f", &self.extract_container]);
        let _ = cli::run(rm);

        self.cli_bin = Some(bin);
        Ok(())
    }

    /// Poll the rise backend `/health` until it returns 200 (≤120s). `step` names
    /// the reporter line (bring-up vs post-upgrade).
    fn wait_health(&self, step: &str) -> Result<()> {
        report::step_value(step, || {
            http::poll(
                Duration::from_secs(120),
                Duration::from_secs(2),
                "rise backend /health",
                || {
                    Ok(http::get(&format!("{RISE_URL}/health"), None)
                        .map(|r| r.status == 200)
                        .unwrap_or(false))
                },
            )?;
            Ok("200")
        })?;
        Ok(())
    }

    /// First app container name for a project (`rise_<project>…`), polled until present.
    fn app_container(&self, project: &str) -> Result<String> {
        let mut name = String::new();
        http::poll(
            Duration::from_secs(60),
            Duration::from_secs(2),
            &format!("app container for {project}"),
            || {
                let mut c = Command::new("docker");
                c.args([
                    "ps",
                    "--filter",
                    &format!("name=rise_{project}"),
                    "--format",
                    "{{.Names}}",
                ]);
                let out = cli::run(c)?;
                if let Some(first) = out.stdout.lines().find(|l| !l.trim().is_empty()) {
                    name = first.trim().to_string();
                    return Ok(true);
                }
                Ok(false)
            },
        )?;
        Ok(name)
    }

    /// Report a container that disappeared under the harness, with the project's
    /// current containers and the backend's log lines about it. Captured here
    /// because a later scenario recreates the backend, taking its logs with it.
    fn note_vanished_container(&self, project: &str, container: &str) {
        let mut ps = Command::new("docker");
        ps.args([
            "ps",
            "-a",
            "--filter",
            &format!("name=rise_{project}"),
            "--format",
            "{{.Names}} {{.Status}}",
        ]);
        let mut logs = self.compose();
        logs.args(["logs", "--no-color", "--tail=2000", "rise"]);
        let lines = |cmd: Command| match cli::run(cmd) {
            Ok(out) => out
                .stdout
                .lines()
                .filter(|l| l.contains(project))
                .map(|l| format!("\n      {l}"))
                .collect::<String>(),
            Err(e) => format!(" unavailable: {e}"),
        };
        report::note(&format!(
            "{container} vanished between ps and inspect\n    containers now:{}\n    backend log:{}",
            lines(ps),
            lines(logs),
        ));
    }

    /// `docker compose` against the standalone + local overlays, from the repo
    /// root, with the image env the compose files reference.
    fn compose(&self) -> Command {
        let mut c = Command::new("docker");
        c.current_dir(&self.repo_root)
            .env("RISE_IMAGE_REPOSITORY", &self.image_repository)
            .env("RISE_IMAGE_TAG", &self.image_tag)
            // The CI bearer is the stack's admin; operator standing on top is
            // what lets scenarios author resources through the generic
            // resource API (the `resource-token-exchange` scenario needs it).
            .env("RISE_OPERATOR_EMAIL", "admin@example.com")
            .args([
                "compose",
                "-f",
                "docker-compose.standalone.yaml",
                "-f",
                "docker-compose.standalone.local.yaml",
            ]);
        c
    }
}

/// Whether a docker CLI error means the object is gone. The capitalization of
/// this message differs between docker versions.
fn is_missing_object(stderr: &str) -> bool {
    stderr.to_ascii_lowercase().contains("no such object")
}

impl Backend for DockerBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Docker
    }

    fn cli_visible_path(&self, rel: &str) -> String {
        self.repo_root.join(rel).to_string_lossy().into_owned()
    }

    fn bring_up(&mut self) -> Result<()> {
        // Fresh volumes (a clean DB exercises org/controller-class bootstrap).
        report::step("docker compose down -v (clean slate)", || {
            let mut down = self.compose();
            down.args(["down", "-v"]);
            let _ = cli::run(down);
            Ok(())
        })?;

        report::step("docker compose up -d", || {
            let mut up = self.compose();
            up.args(["up", "-d"]);
            cli::run_checked(up).context("docker compose up")
        })?;

        self.wait_health("rise /health")?;

        // Extract the CLI from the image for an exact version match.
        report::step("extract rise CLI from image", || self.extract_cli())
    }

    fn upgrade(&mut self) -> Result<()> {
        let target = self
            .upgrade_target
            .take()
            .context("docker backend is not in upgrade mode (RISE_E2E_UPGRADE_FROM unset)")?;
        self.image_tag = target;

        // Recreate ONLY the `rise` service on the new image (`--no-deps` keeps
        // Postgres + its volume, so the upgraded server migrates the existing DB).
        report::step("docker compose up -d rise (upgrade image)", || {
            let mut up = self.compose();
            up.args(["up", "-d", "--no-deps", "--force-recreate", "rise"]);
            cli::run_checked(up).context("docker compose up (upgrade)")
        })?;

        self.wait_health("rise /health (post-upgrade)")?;

        report::step("re-extract rise CLI from upgraded image", || {
            self.extract_cli()
        })
    }

    fn tear_down(&mut self) {
        // Remove controller-managed app containers, then the stack + volumes.
        if let Ok(out) = cli::run({
            let mut c = Command::new("docker");
            c.args(["ps", "-aq", "--filter", "label=rise.dev/managed-by=rise"]);
            c
        }) {
            for id in out.stdout.split_whitespace() {
                let mut rm = Command::new("docker");
                rm.args(["rm", "-f", id]);
                let _ = cli::run(rm);
            }
        }
        let mut down = self.compose();
        down.args(["down", "-v"]);
        let _ = cli::run(down);
        let mut rm = Command::new("docker");
        rm.args(["rm", "-f", &self.extract_container]);
        let _ = cli::run(rm);
    }

    fn rise_cli(&self, args: &[&str], auth: Option<CliAuth<'_>>) -> Result<CliOutput> {
        let bin = self
            .cli_bin
            .as_ref()
            .context("CLI binary not extracted (bring_up not run?)")?;
        let mut c = Command::new(bin);
        c.current_dir(&self.repo_root)
            .env("RISE_URL", RISE_URL)
            .env_remove("RISE_IDENTITY");
        match &auth {
            Some(a) => {
                c.env("RISE_TOKEN", a.token);
                if let Some(id) = a.identity {
                    c.env("RISE_IDENTITY", id);
                }
            }
            None => {
                c.env("RISE_TOKEN", &self.ci_token);
            }
        }
        c.args(args);
        cli::run(c)
    }

    fn reach_app(&self, project: &str, path: &str) -> Result<Option<HttpResponse>> {
        let url = format!("{TRAEFIK_URL}{path}");
        let host = self.app_host(project);
        // The controller may not have wired the Traefik route yet → retry on 404.
        let mut resp = None;
        http::poll(
            Duration::from_secs(60),
            Duration::from_secs(2),
            &format!("Traefik route for {host}"),
            || {
                let r = http::get(&url, Some(&host))?;
                // Traefik can transiently return 5xx (502/503) while wiring a
                // freshly-deployed route — keep polling on those too, not just 404.
                let ready = r.status != 404 && r.status < 500;
                resp = Some(r);
                Ok(ready)
            },
        )?;
        Ok(resp)
    }

    fn poll_app(
        &self,
        project: &str,
        path: &str,
        duration: Duration,
        interval: Duration,
        check: &mut dyn FnMut(&str) -> bool,
    ) -> Result<bool> {
        // Traefik routes by Host; no port-forward to hold. Reuse `ingress_get` so
        // there's a single definition of "reach this app through the ingress".
        let start = Instant::now();
        while start.elapsed() < duration {
            if let Ok(r) = self.ingress_get(project, path, true, None) {
                if r.status == 200 && check(&r.body) {
                    return Ok(true);
                }
            }
            std::thread::sleep(interval);
        }
        Ok(false)
    }

    fn wait_workload_removed(&self, project: &str) -> Result<()> {
        // Provided for parity: no Docker scenario exercises this yet (log
        // retention runs on minikube), but the trait requires a real per-runtime
        // check rather than a status-string default. The app's container(s) must
        // be gone — proving a post-stop logs query is served by the store, not a
        // live container. `name=` is a substring match, which is the app's own
        // `rise_<project>…` container(s) in this single-stack test.
        http::poll(
            Duration::from_secs(120),
            Duration::from_secs(2),
            &format!("app container for {project} to be removed"),
            || {
                let mut c = Command::new("docker");
                c.args([
                    "ps",
                    "--filter",
                    &format!("name=rise_{project}"),
                    "--format",
                    "{{.Names}}",
                ]);
                let out = cli::run(c)?;
                Ok(out.success() && out.stdout.trim().is_empty())
            },
        )
    }

    fn dump_diagnostics(&self) {
        let mut ps = self.compose();
        ps.args(["ps", "-a"]);
        cli::dump("compose ps", ps);
        let mut logs = self.compose();
        logs.args(["logs", "--no-color", "--tail=200"]);
        cli::dump("compose logs (tail)", logs);
    }

    fn dex(&self) -> Option<&DexEndpoint> {
        Some(&self.dex)
    }

    fn sample_app(&self) -> SampleApp {
        // Docker runs as root, so whoami on :80 is fine and emits a stable body.
        SampleApp {
            image: "traefik/whoami",
            http_port: "80",
            body_marker: Some("Hostname:"),
        }
    }

    fn api_base(&self) -> &str {
        RISE_URL
    }

    fn ci_bearer(&self) -> &str {
        &self.ci_token
    }

    fn supports_source_build(&self) -> bool {
        // The docker CLI runs on the host, which has a docker daemon.
        true
    }

    fn traefik_base(&self) -> Option<&str> {
        Some(TRAEFIK_URL)
    }

    fn app_container_labels(&self, project: &str) -> Result<String> {
        // `ps` then `inspect` is not atomic: a container listed by one can be
        // gone by the other when the reconciler replaces it in between. Retry
        // the pair on that error alone, and record each occurrence: a Healthy
        // deployment losing a container is worth explaining even when the
        // replacement serves.
        const ATTEMPTS: u32 = 5;
        for _ in 0..ATTEMPTS {
            let container = self.app_container(project)?;
            let mut c = Command::new("docker");
            c.args(["inspect", &container, "--format", "{{json .Config.Labels}}"]);
            let out = cli::run(c)?;
            if out.success() {
                return Ok(out.stdout);
            }
            anyhow::ensure!(
                is_missing_object(&out.stderr),
                "docker inspect {container} failed (exit {:?}): {}",
                out.status,
                out.stderr.trim()
            );
            self.note_vanished_container(project, &container);
            std::thread::sleep(Duration::from_secs(2));
        }
        anyhow::bail!("app containers of {project} vanished before inspect {ATTEMPTS} times")
    }

    fn traefik_api(&self, path: &str) -> Result<HttpResponse> {
        // Reach the Traefik API from inside the compose network via the dex container.
        let mut c = self.compose();
        c.args([
            "exec",
            "-T",
            "dex",
            "wget",
            "-q",
            "-O",
            "-",
            &format!("http://rise-traefik:8080{path}"),
        ]);
        let out = cli::run(c)?;
        Ok(HttpResponse {
            status: if out.success() { 200 } else { 0 },
            body: out.stdout,
        })
    }

    fn app_host(&self, project: &str) -> String {
        format!("{project}.rise.localhost")
    }

    fn ingress_get(
        &self,
        project: &str,
        path: &str,
        follow_redirects: bool,
        cookie: Option<&str>,
    ) -> Result<http::Resp> {
        let host = self.app_host(project);
        http::request(
            &format!("{TRAEFIK_URL}{path}"),
            Some(&host),
            cookie,
            follow_redirects,
        )
    }

    fn assert_ingress_auth_configured(&self, project: &str) -> Result<()> {
        super::assert_traefik_ingress_auth_configured(self, project)
    }

    fn app_container_envs(&self, project: &str) -> Result<Vec<String>> {
        let mut list = Command::new("docker");
        list.args([
            "ps",
            "--filter",
            &format!("name=rise_{project}"),
            "--format",
            "{{.Names}}",
        ]);
        let names = cli::run(list)?;
        let mut envs = Vec::new();
        for name in names.stdout.lines().filter(|l| !l.trim().is_empty()) {
            let mut c = Command::new("docker");
            c.args(["inspect", name.trim(), "--format", "{{json .Config.Env}}"]);
            let inspected = cli::run(c)?;
            if inspected.success() {
                envs.push(inspected.stdout);
                continue;
            }
            // Callers poll this during a rolling cutover, which is exactly when
            // the retiring generation's containers are being removed — so a name
            // `docker ps` just listed can be gone by the time `inspect` asks
            // about it. That is the convergence the caller is waiting for, not a
            // failure of it. Any other error still is one.
            if !is_missing_object(&inspected.stderr) {
                anyhow::bail!(
                    "docker inspect {name} failed (exit {:?}): {}",
                    inspected.status,
                    inspected.stderr.trim()
                );
            }
        }
        Ok(envs)
    }

    fn prepare_workload_identity(&self) -> Result<()> {
        // Recreate the rise backend with the identity overlay (scoped registry_url +
        // short token TTL) so the workload-identity deploy/build + refresh apply.
        let mut up = self.compose();
        up.args([
            "-f",
            "docker-compose.standalone.identity.yaml",
            "up",
            "-d",
            "--no-deps",
            "--force-recreate",
            "rise",
        ]);
        cli::run_checked(up).context("recreate rise with identity overlay")?;
        http::poll(
            Duration::from_secs(120),
            Duration::from_secs(2),
            "rise /health after identity-overlay switch",
            || {
                Ok(http::get(&format!("{RISE_URL}/health"), None)
                    .map(|r| r.status == 200)
                    .unwrap_or(false))
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::is_missing_object;

    #[test]
    fn missing_object_matches_either_capitalization() {
        assert!(is_missing_object("Error: No such object: rise_x"));
        assert!(is_missing_object("error: no such object: rise_x"));
        assert!(!is_missing_object("Cannot connect to the Docker daemon"));
    }
}
