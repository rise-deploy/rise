# Rise

Rise is a Rust project — a backend and an accompanying `rise` CLI — for deploying
apps packaged as container images to a container runtime. Kubernetes, Docker and
Amazon ECS (Fargate) are the supported runtimes today; the design deliberately
leaves room for others (Lambda, DO Apps, …).

The CLI deploys from the most minimal of configurations. It builds the container
image locally (Dockerfile, Cloud Native Buildpacks, or Railpack), pushes it to a
container registry using temporary credentials issued by the backend, and asks the
backend to deploy it. A future extension is to hand the build off to a BuildKit
daemon instead of building in-process.

A **project** is the unit of deployment. Its name determines how the app is reached
under the install's common domain (e.g. `https://my-project.rise.dev`). Users
authenticate against the backend to manage projects — via OAuth2/OIDC (Dex in
development), or by presenting JWTs from a configured set of trusted issuers.

A typical session:

```console
$ rise login
Please login to rise at https://rise.dev/oauth/login?code=1234-abcd
✓ Login successful!
  Token saved to: ~/.config/rise/config.json

$ rise p c secret-app --access-class private --owner team:devopsy
Team 'devopsy' does not exist or you do not have permission to create projects for it.

Did you mean one of these?
  - devops

$ rise p c secret-app --access-class private --owner team:devops
✓ Project 'secret-app' created successfully!
  ID: 0f3c…
  Status: Stopped
✓ Created rise.toml at ./rise.toml

$ rise p ls
NAME            STATUS     ACCESS CLASS   OWNER         ACTIVE DEPLOYMENT   URL
my-first-app    Running    public         user:niklas   Healthy             https://my-first-app.rise.dev
secret-app      Stopped    private        team:devops   -                   https://secret-app.rise.dev

$ cat rise.toml           # what `project create` writes
version = 1

[project]
name = "secret-app"

$ cat >> rise.toml <<'TOML'   # pin the build backend

[build]
backend = "pack"
TOML

$ rise d c secret-app
Building container image 'registry.rise.dev/secret-app:latest' using pack...
Pushing container image to registry.rise.dev...
Deploying 'secret-app' ...
Deployment successful! Your app is now running at https://secret-app.rise.dev
```

Backend and CLI are designed for extensibility — additional container runtimes,
build methods, and authentication mechanisms. The CLI gives clear, concise feedback
at each step.

## Architecture Overview

The project is a Cargo **workspace**. The primary crate `rise-deploy` produces the
`rise` binary with both CLI and server capabilities enabled via feature flags.
Focused support crates live under `crates/`:

| Crate | Purpose | Linkage |
|---|---|---|
| `rise-deployment-spec` | Shared deployment/project-config model — `AccessRequirement`, `RouteAccess`, request spec, validation | workspace dep (both CLI and backend) |
| `rise-backend-auth` | Pure-core token signing, verification, and claim matching — the single home for auth-token logic (see `ROADMAP.md` § 2, "Rise-issued authentication and token issuance") | `backend` |
| `rise-backend-core` | The deployment-backend contract seam: shared deployment models, the `DeploymentBackend` trait, registry/encryption provider traits, the pure `quantity`/`state_machine`/`runtime`/`url_builder`/`token_ttl`/`custom_domain` helpers, the `DeploymentStore` trait — the database boundary implemented by `rise-deploy`'s `PgDeploymentStore` — and the runtime-agnostic reconcile machinery every backend shares (`desired`/`env`/`naming`/`labels`/`diff`/`rolling`). Deliberately free of any one proxy's machinery: routing lives in `rise-backend-traefik` | `backend` |
| `rise-backend-docker` | The Docker deployment backend: `DockerBackend` + the in-process `DockerReconciler` and the `DockerLogBackend` runtime-log backend, the first controller extracted onto the `rise-backend-core` seam. Re-exported under `crate::server::deployment::controller::docker`, so existing module paths keep resolving | `backend` |
| `rise-backend-kubernetes` | **BUSL-1.1** (see `LICENSING.md`). The Kubernetes deployment backend: `KubernetesBackend`, the `ResourceBuilder` that renders Deployment/Service/Ingress/NetworkPolicy specs, the Metacontroller sync/finalize webhook, the `RiseProject` CRD, the pod/identity-refresh machinery, and the `KubernetesLogBackend` runtime-log backend. Re-exported under `crate::server::deployment::*`, so existing module paths keep resolving | `backend` |
| `rise-backend-ecs` | **BUSL-1.1** (see `LICENSING.md`). The Amazon ECS deployment backend (Fargate): `EcsBackend` + the in-process `EcsReconciler` and the `CloudWatchLogBackend` runtime-log backend, plus the pure Fargate-sizing, tag, task-definition and service-diff modules | `backend` |
| `rise-backend-traefik` | Traefik routing machinery — the dynamic-config label vocabulary, the `DesiredContainer` → labels renderer with its fail-closed `routes_withheld` predicate, router/service naming, the `serverStatus` API client, and the readiness verdicts built on it. Owned by the Traefik-fronted backends (Docker, ECS) rather than by `rise-backend-core`: Kubernetes routes with nginx annotations and depends on none of it | `backend` |
| `rise-authz` | Authorization policy evaluation, in two tiers. `policy` is a hard Tier-0 boundary: pure functions and canonical values only — no store, database, HTTP, or product-resource dependencies. `engine` is Tier 1: the live ADR-0001 §4 algorithm over `ResourceStore` reads and one `MembershipResolver` seam — still free of HTTP, SQL, and product kinds. `engine::audit` is the bounded, non-blocking diagnostics pass over the same facts (dangling `roleRef`s, stale subjects, no-op constraints, shadowed Allows, ...), reached over HTTP via the generic resource API's `policy-audit` listing and `explain` subresource | `backend` |
| `rise-resource-api` | Generic resource API contract (resource kinds, scopes, owner references, identity, policy types) | `backend` |
| `rise-resource-store-postgres` | PostgreSQL adapter for the resource API. Owns its own migrations in a `resource_store` schema; its queries are runtime-checked (`sqlx::query`), so it has no SQLX offline cache | `backend` |
| `rise-runtime-sync` | Postgres-backed cross-replica primitives: `GlobalLock`, `LeaderElection`, `GlobalSchedule`. Owns its own migrations in a `runtime_sync` schema and its own SQLX offline cache | `backend` |

The **e2e harness** (`tests/e2e`) is a standalone workspace, `exclude`d from the root
one so production image builds never compile it. It is linted and tested separately —
see [Before Commit & Push](#before-commit--push).

### Crate Structure (`rise-deploy`)

The codebase is organized into functional modules:

- **`src/db/`**: Database access layer (PostgreSQL via SQLX) — shared by server modules
- **`src/server/`**: Backend server implementation (feature: `backend`)
   - **Authentication** (`auth/`): OAuth2/OIDC with the configured identity provider, JWT validation, ingress auth subrequests, admin/operator classification
   - **Project Management** (`project/`): Project CRUD and lifecycle management
   - **Team Management** (`team/`): Team and membership management
   - **Environments** (`environments/`): Named environments (production, staging, …)
   - **Environment Variables** (`env_vars/`): Plain and encrypted per-project variables
   - **Custom Domains** (`custom_domains/`): Custom domain registration, verification, TLS wiring
   - **Service Accounts** (`service_accounts/`): CI/CD service accounts (inbound OIDC federation into Rise)
   - **Workload Identity Tokens** (`workload_tokens/`): Token-exchange endpoint issuing Rise-signed workload JWTs to deployed apps — also used by the ECS identity sidecar (`rise identity agent`) to write a deployment's `[identity]` token files
   - **MCP Connector** (`connector/`): ADR-0007. Rise's own OAuth 2.1 authorization server (`oauth/`: metadata, Client ID Metadata Documents and DCR, `/oauth/authorize` → `/connect` consent → `/oauth/token`, revocable grants), the `/mcp` endpoint (rmcp, stateless) whose tools dispatch in-process through the `/api/v1` router as the grant's principal (`dispatch.rs`), and browser confirmations for deletes, secret input and CLI logins (`confirm.rs`)
   - **Generic Resources** (`resources/`): The generic resource API (`/api/v1/resources`) and its garbage collector, authorized through `authz/`
   - **Platform** (`platform/`): Platform/organization-level concerns
   - **Quickstart** (`quickstart/`): Catalog of ready-to-deploy templates (see `config/default.yaml`)
   - **Extensions** (`extensions/`): Extension registry and providers
   - **Container Registry** (`registry/`): Temporary registry credentials — ECR, GitLab, JFrog, and generic OCI basic-auth providers
   - **Deployment Module** (`deployment/`): Deployment models, HTTP handlers, the backend-independent Loki and `none` runtime-log backends, and the factory that picks the configured log backend (each deployment backend, with its own log backend, lives in its own `rise-backend-*` crate)
   - **ECR Integration** (`ecr/`): AWS ECR repository management
   - **Encryption** (`encryption/`): Local AES-GCM and AWS KMS providers
   - **OCI Client** (`oci/`): OCI registry interaction
   - **Frontend** (`frontend/`): Serves the built web UI assets
   - **API Layer**: RESTful endpoints via Axum
- **`src/cli/`**: CLI command handlers (feature: `cli`)
   - `login`, `project`, `team`, `deployment`, `env`, `environment`, `domain`, `extension`,
     `service_account`, `identity`, `encrypt`, `run`, `compose`, `skill`, `version`, and
     `backend` (server/controller entrypoints, feature: `backend`)
- **`src/build/`**: Container image build orchestration (feature: `cli`)
   - Docker, Pack (buildpacks), and Railpack backends
   - BuildKit daemon management, SSL certificate handling, registry/proxy plumbing
- **`src/api/`**: Client-side API interface for server communication (feature: `cli`)
- **`src/rise_toml.rs`**: Compatibility shim re-exporting `rise-deployment-spec`; the `rise.toml` model itself lives in `crates/rise-deployment-spec/src/project_config.rs`

Other top-level directories:

- **`frontend/`**: The React web UI (built and served by `src/server/frontend/`)
- **`config/`**: Layered backend settings YAML (`default.yaml`, then run-mode, then `local.yaml`)
- **`migrations/`**: `rise-deploy`'s SQLX migrations (support crates own theirs)
- **`helm/`**: The `rise` Helm chart, including generated CRDs
- **`modules/`**: Terraform modules (e.g. `rise-aws` for the required IAM resources)
- **`skills/`**: Rise skills for AI assistants, installed via `rise skill install`
- **`docs/`**: Two Astro Starlight sites — `docs/user` and `docs/engineering`
- **`tests/`**: e2e harness and fixtures

### Feature Flags

The crate uses Cargo features for modular compilation:

- **`cli`** (default): CLI commands and client-side functionality
- **`backend`**: All server-side functionality including:
  - HTTP server, controllers, and backend logic
  - Kubernetes deployment controller and the Docker deployment backend (bollard/Traefik)
  - Generic resource API and its PostgreSQL store; cross-replica runtime sync; authorization policy
  - Container registry providers and AWS ECR/KMS integration
  - Snowflake OAuth provisioner

Examples:

```bash
cargo build                    # CLI-only build (smallest binary)
cargo build --features backend # Server with all backend capabilities
cargo build --all-features     # Full build with CLI + backend
```

## Implemented Capabilities

1. **Core Infrastructure** ✅
   - [x] Cargo workspace; primary crate feature-gated (`cli`, `backend`)
   - [x] PostgreSQL database with SQLX (compile-time verified queries and migrations)
   - [x] OAuth2/OIDC integration with the configured identity provider
   - [x] Docker Compose setup for local development (PostgreSQL, Dex, Registry)

2. **Server Implementation** (`--features backend`) ✅
   - [x] Axum-based HTTP API with RESTful endpoints
   - [x] Authentication: OAuth2/OIDC with the configured identity provider, JWT validation, PKCE flow, Rise-issued tokens
   - [x] Project management: CRUD operations, ownership, access classes
   - [x] Team management: Team creation, membership, role-based access
   - [x] Environments, environment variables (plain + encrypted), custom domains
   - [x] Deployment backends:
     - [x] Kubernetes controller — K8s deployments with Ingress
     - [x] Docker backend — single-host Docker daemon with Traefik routing
     - [x] Amazon ECS backend — Fargate services with Traefik's ECS provider,
       SSM-injected secret env, and Fargate task sizing (see ADR-0005)
   - [x] Container registry integration: ECR, GitLab, JFrog, generic OCI basic-auth
   - [x] Encryption providers: Local AES-GCM and AWS KMS
   - [x] OCI client for image digest resolution
   - [x] Frontend web UI
   - [x] Generic resource API (`/api/v1/resources`) with PostgreSQL store and GC
   - [x] Extensions system:
     - [x] Multiple instances per extension type
     - [x] Generic OAuth 2.0 provider for end-user authentication
       - [x] Served by the embedded `oauthrelay-core` relay (`src/server/extensions/providers/oauth/relay/`)
       - [x] Authorization-code flow for confidential clients (client secret) and public clients (PKCE)
       - [x] Refresh through Rise-issued handles: `sealed` (stateless) or `rotating` (single use, stored in Postgres)
       - [x] OIDC discovery and JWKS proxying for OIDC upstreams
       - [x] Support for any OAuth 2.0 provider (Snowflake, Google, GitHub, custom SSO)
       - [x] Client secret stored as a resource- and destination-bound encrypted envelope in the extension spec
     - [x] AWS RDS extension for database provisioning
     - [x] AWS S3 extension for bucket provisioning
     - [x] Snowflake OAuth provisioner for Snowflake security integrations
   - [x] MCP connector (`mcp.enabled`, ADR-0007): users register `/mcp` in an MCP client and approve access on Rise's consent page; agents manage projects, environments, variables, server-generated secrets, service accounts and domains, and stop and roll back deployments, but never deploy or read secret values. Connected apps are revocable from the profile page

3. **CLI Implementation** (`--features cli`, default) ✅
   - [x] OAuth2 authorization code flow with PKCE (browser-based, default) and a Rise-served device flow (code confirmed on the Rise UI's `/device` page)
   - [x] Scoped logins (`rise login --scope <project>[/<env>]=<preset>`): sessions narrowed to projects/environments, enforced on the typed API (ADR-0006)
   - [x] Project commands: `create`, `list`, `show`, `update`, `delete`
   - [x] Team commands: `create`, `list`, `show`, `update`, `delete`
   - [x] Deployment commands: `create`, `list`, `show`, `stop`, `logs`
   - [x] Environment commands: `create`, `list`, `show`, `update`, `delete`
   - [x] Environment variable management (`set`, `get`, `list`, `delete`, `import`, `export`)
   - [x] Custom domain management (`add`, `list`, `remove`)
   - [x] Extension management (`create`, `update`, `patch`, `list`, `show`, `delete`)
   - [x] Service account (workload identity) management and in-workload `identity token`
   - [x] Skill installation for AI assistants (`skill install`)

4. **Build System** (`--features cli`) ✅
   - [x] Docker backend: Standard Dockerfile builds
   - [x] Pack backend: Cloud Native Buildpacks integration
   - [x] Railpack backend: Railpacks with BuildKit/Buildx
   - [x] Automatic build method detection
   - [x] BuildKit daemon management with SSL certificate handling
   - [x] `rise build` command for local image builds without deployment
   - [x] `rise run` command for local development (build and run with docker/podman)
   - [x] `rise compose up` for running multi-container projects locally
   - [x] Pre-built image deployment support (`--image` flag)
   - [x] Deployment following with auto-refresh and timeout support

## Documentation

Documentation lives in two Astro Starlight sites under [`/docs`](./docs):

- **User docs** — [`docs/user/src/content/docs/`](docs/user/src/content/docs/)
  - Build backends (Docker, Pack, Railpack): [user-guide/builds.md](docs/user/src/content/docs/user-guide/builds.md)
  - SSL & proxy configuration: [user-guide/ssl-proxy.md](docs/user/src/content/docs/user-guide/ssl-proxy.md)
  - Project configuration: [user-guide/configuration.mdx](docs/user/src/content/docs/user-guide/configuration.mdx)
  - OAuth extension (end-user authentication): [user-guide/oauth.md](docs/user/src/content/docs/user-guide/oauth.md)
- **Engineering / operator docs** — [`docs/engineering/src/content/docs/`](docs/engineering/src/content/docs/)
  - Architecture and process design: [development.md](docs/engineering/src/content/docs/development.md)
  - Backend configuration: [configuration.md](docs/engineering/src/content/docs/configuration.md)
  - Deployment backends and the feature matrix: [deployment-backends.md](docs/engineering/src/content/docs/deployment-backends.md)
  - Generic resource API: [resources/](docs/engineering/src/content/docs/resources/) — HTTP API, storage model, custom resources, schemas
  - Architecture decision records: [adr/](docs/engineering/src/content/docs/adr/)

Serve them locally with `mise run docs:serve` / `mise run docs:engineering:serve`.

## Licensing

The repository is split across two licenses; `LICENSING.md` is the authoritative
map.

- **BUSL-1.1**: `crates/rise-backend-kubernetes/`, `crates/rise-backend-ecs/`,
  `helm/rise/`.
- **MIT OR Apache-2.0**: everything else, including the CLI, the server core,
  `rise-backend-core`, `rise-backend-traefik` and `rise-backend-docker`.

Two rules follow from this and are easy to violate by accident:

- **Nothing permissive may depend on a BSL crate**, with one deliberate
  exception: `rise-deploy`'s `backend` feature links both BSL crates, because
  it builds the server. `mise run license:boundary:check` (run by CI and
  `mise run lint`) enforces the rule for every other crate.
  `rise-backend-traefik` is shared with Docker, so ECS-aware code in it (the
  `@ecs` provider name) stays permissive; likewise `sanitize_ecs_name`,
  `EventSource::Ecs` and `AccessClass` in `rise-backend-core`. When a shared
  type starts to look backend-specific, keep it shared and narrow the seam
  instead of moving it.
- **New crates inherit the permissive license** via `license.workspace = true`.
  A BSL crate states `license = "BUSL-1.1"` literally and carries a `LICENSE`
  copy. `tests/e2e` is a separate workspace and inherits nothing.

Contributions require a DCO `Signed-off-by` line (`git commit -s`); CI enforces
it. See `CONTRIBUTING.md`.

## Git Branching

- The default development branch is `develop`. PRs for feature work should target `develop`, not `main`.
- Always target the branch your feature branch was created from when opening a PR.

## Database Migrations

A migration becomes immutable when it ships in a **release**, not when it merges
to `develop`.

- **Unreleased** (merged to `develop` or not): fully editable. Rewrite the file,
  renumber it, split it, delete it, or **collapse a whole series into one** —
  whatever leaves the clearest final schema. Don't stack a corrective migration
  on top of an unreleased one, and don't preserve an increment just because it
  was reviewed separately; the migration history is a means, not a record.
- **Released**: the file is frozen. Change it only by adding a new migration.

**Release candidates count as releases here** — an `-rc` tag can be deployed, so
a migration that ships in one is frozen.

To check which side a migration is on, look for it in every tag's tree:

```bash
BASE=20260519000000_create_resource_store.sql
for t in $(git tag --list 'v*'); do
  git ls-tree -r --name-only "$t" | grep -q "/$BASE\$" && echo "$t"
done
# no output = in no release = editable
```

Match on the basename, not the full path, so a crate rename doesn't hide a
released migration. Don't reach for `git tag --contains <adding-commit>`: it
reports "unreleased" for migrations that really did ship, because release tags
do not necessarily descend from the `develop` commit that added the file. And
don't pick a "latest tag" with `sort -V` — it orders `v0.23.0-rc4` *after*
`v0.23.0`.

SQLX records a checksum per migration, so editing one a database has already
applied fails startup with `VersionMismatch` ("previously applied but has been
modified"), and removing one fails with `VersionMissing`. That is exactly why
the released/unreleased line matters — and why it is drawn at *release*, not at
*merge*: before a release, the only databases holding the old shape are
development and CI ones that can be rebuilt.

Rebuilding after an edit or collapse: drop what the migrations created and let
them re-run. For the resource store that is `DROP SCHEMA resource_store
CASCADE;` — its migration bookkeeping lives in that schema, so dropping it
clears both. For the main crate, delete the affected rows from `_sqlx_migrations`
and drop whatever the migration created.

## Rollout Tracking

Operator-facing changes are recorded in the operator docs [Changelog](docs/engineering/src/content/docs/changelog/index.mdx).
Its source is [structured changelog data](docs/engineering/src/data/changelog/README.md),
which also supplies release notes, Markdown exports, and the deprecation register.

- A PR that is breaking, needs operator action, or adds or changes configuration
  adds its entry to `docs/engineering/src/data/changelog/unreleased.yaml` in the
  **same** PR and carries the `operator-impact` label. Use a stable descriptive
  `id`, the matching `impact`, and applicable `backends`; put upgrade steps in
  `action` and longer migration instructions in `migration`.
- `scripts/tag-version.sh` feeds the rendered upcoming changes into release
  notes. For full releases, `scripts/changelog-release.sh` writes the versioned
  YAML and release page and clears `unreleased.yaml`. Release candidates have
  no separate changelog document.
- Planned operator-facing changes, deferred finalization, and known limitations
  awaiting a fix are listed in
  `docs/engineering/src/data/changelog/planned.yaml`, each linking the issue
  that tracks it. Set `targetVersion` only
  for an intended full release. When the work merges, move its entry to
  `unreleased.yaml`, retain its `id`, and remove `targetVersion`.
- Deprecation lifecycle entries use `type: deprecation`, a stable `feature`, and
  `stage`; the register is derived from these entries. Record only established
  milestones and provide migration instructions. See the changelog data guide
  for supported stages and release evidence.
- `ROADMAP.md` owns the *why*, phase rationale, and milestone checkboxes for every
  in-flight architectural workstream (its numbered sections: generic resource and
  authorization foundation, Rise-issued authentication and token issuance,
  subresource execution, typed-object migration, external controllers and
  multi-org routing, codebase decomposition); open PRs and the planned
  changelog show live status. Don't create new
  `<TOPIC>_PLAN.md` / `<TOPIC>_ROADMAP.md` files.
  `ROADMAP.md` §2's *Authentication entry points* table lists every way a
  credential enters Rise and whether it stays or retires; update it with any
  new credential path, and never build permanent behavior on a retiring one.
  Architectural decisions are recorded as ADRs under
  `docs/engineering/src/content/docs/adr/` — an ADR records the decision, its
  rationale, and (via its Status field) implementation progress. Prefer an
  ADR over a new `ROADMAP.md` section for new architectural work; `ROADMAP.md`
  is being wound down gradually and keeps covering only the workstreams
  already tracked in it.

## Guidelines

- Build features in small increments with frequent commits. Use Git history as a reference for what was done and why.
- Keep this document updated as the project evolves.
- Write clean, maintainable code following Rust best practices. Prioritize user experience in the CLI.
- Don't commit the .claude directory
- Axum capture groups are formatted as `{capture}`
- Keep the documentation updated. Don't be overly verbose when documenting the project. People can read the code, but things that are not obvious or help getting started and context are usually helpful in documentation, as well as well-placed and lean examples.
- When removing a feature, do a comprehensive check on the codebase to ensure any remaining references to that feature are removed or updated. This includes documentation files/READMEs, config files, code comments, etc.
- Don't reference previous versions of the code in comments, docs, or commit-independent artifacts (e.g. "the previous design did X", "vs the old tick counter", "this used to be Y"). Comments must describe what the code does *now* and why — a reader has no access to the version you're contrasting against, and such notes rot. Git history is the place for that context. (Referring to runtime/domain concepts like "the previous leader replica" is fine — that's not code history.)
- The CLI should first and foremost always accept the names of things (e.g. project names, or project names + deployment timestamp). The UUIDs in our tables are only for internal book-keeping.
- Admin users (`auth.admin_users`) bypass the regular permission checks on the typed APIs (projects, teams, deployments, etc.) — they have full access there without passing ownership/membership checks. This does **not** extend to the generic resource API (`/api/v1/resources`), which is authorized by the ADR-0001 engine through `src/server/authz/`: every request is one `(verb, ResourceKind, subresource?)` decision against the resource's own ancestry and effective labels, and authorization-changing writes additionally pass the write-time grant gate inside a `SERIALIZABLE` transaction. Operators reach everything through the seeded `system-admin` binding; admins are granted nothing there unless a binding says so. Do not add an `is_admin` shortcut — grant access with a `RoleBinding`.
- Both roles can also be granted by IdP group (`auth.admin_idp_groups`, `auth.operator_idp_groups`), as can platform access (`auth.platform_access.allowed_idp_groups`). Group matching resolves against the user's **IdP-managed** teams — the ones `sync_user_groups`/the Entra sync mirror from the IdP's `groups` claim — never against teams users create themselves. `src/server/auth/roles.rs` owns that resolution; role checks go through `AppState::is_admin`/`is_operator`, which are async because a configured group list means a DB lookup.
- In `rise-deploy`, all SQLX queries must be wrapped by helper functions in the `src/db/` module — no SQLX queries elsewhere in the crate's production code. The support crates that own their own schema and migrations (`rise-resource-store-postgres`, `rise-runtime-sync`) are the exception: their queries live in the crate that owns the tables, alongside its own migrations (and, for `rise-runtime-sync`, its own offline query cache).
- When we log errors and don't handle them further, we should include a sensible amount of information about the error. Often logging the error with `{:?}` is good enough.
- When capturing screenshots, the playwright tool will successfully install the driver even if you might think its install step failed. Always use minimum 1280px width and 800px height for the browser.
- Never use `// @ts-nocheck` (or `// @ts-ignore` / `// @ts-expect-error`) in frontend code. Existing files that still carry the directive are legacy; new files must not add it, and edits to legacy files should remove it where feasible. If TypeScript flags something, fix the types — don't suppress the diagnostic.

### Tag/Badge Design Language

The frontend exposes a small set of reusable tag-like components from `frontend/src/components/r-ui.tsx`. Prefer these over inline Tailwind / ad-hoc spans for any tag-like UI.

| Component | Style | Purpose |
|---|---|---|
| **`Status`** (from `r-ui`) | Dot + label | Deployment/project lifecycle status (Running, Failed, Stopped, …) |
| **`Pill`** (from `r-ui`) | Bordered, colored bg | Accent labels (`kind="accent"`); environments use `EnvPill` |
| **`BasePill`** (from `r-ui`) | Icon + name pill | Generic two-cell pill — building block for `EnvPill` / `GroupPill` |
| **`EnvPill`** (from `r-ui`) | Color dot + env name | Environment chip; pairs with `EnvironmentColorDot` |
| **`GroupPill`** (from `r-ui`) | Layer glyph + group name | Group chip |
| **`EnvironmentColorDot`** (from `r-ui`) | Tinted layer glyph | Placed next to environment names to indicate color |
| **`OwnerLabel`** (from `r-ui`) | People/person icon + name | Every project owner — teams always carry the people icon |

Statuses are coloured by `statusTone` (healthy / failing / in progress / inactive); use it for bare status dots so they agree with `Status` badges.

### Before Commit & Push

**MANDATORY**: You MUST run `cargo fmt --all` before every commit. Always. No exceptions. CI will reject unformatted code. Run it, stage any formatting changes, then commit. If you touched `tests/e2e`, that crate is a **separate workspace** — `--all` does not reach it, so also run `cargo fmt --manifest-path tests/e2e/Cargo.toml`.

**Always run** (fast, catches most issues). Note the `--workspace`: without it
Cargo checks only the root package, so a change that breaks a support crate's
*test* targets compiles clean here and fails in CI.

```bash
cargo fmt --all                # Format code — MUST run before every commit
cargo clippy --workspace --all-features --all-targets -- -D warnings  # Lint (uses cached build artifacts)
```

**Run selectively** based on what changed:

| What changed | Command | Why |
|---|---|---|
| Any `.rs` file | `cargo test --workspace --all-features` | Unit tests (requires `mise run db:migrate` once); `--workspace` covers the support crates but **not** `tests/e2e` |
| ADR-0001 conformance test markers/scenarios (`/// ADR-0001 scenario N`) | `mise run adr:conformance:check` | Verifies scenarios 1-57 are each claimed by a test and 58-61 are not; see [testing.md](docs/engineering/src/content/docs/testing.md) |
| `tests/e2e/**` | `cargo fmt --manifest-path tests/e2e/Cargo.toml`, then `cargo clippy --manifest-path tests/e2e/Cargo.toml --all-targets -- -D warnings` and `cargo test --manifest-path tests/e2e/Cargo.toml` | Standalone workspace, checked by CI in its own job |
| SQLX queries in `rise-deploy` | `mise run sqlx:prepare` | Regenerate offline query cache (commit the result) |
| SQLX queries in `rise-runtime-sync` | `mise run runtime-sync:db:migrate` once, then `mise run runtime-sync:sqlx:prepare` | Crate-local offline cache; needs the `runtime_sync` schema applied |
| Dependencies (`Cargo.toml`/`Cargo.lock`) | `cargo audit`, then `mise run deny` | CI fails on advisories, and on a dependency whose license is not in `deny.toml` |
| Server settings structs (`src/server/settings.rs`) | `mise run config:schema:generate` | Regenerate `docs/engineering/public/schemas/backend-settings.schema.json` (commit the result) |
| `rise.toml` structs (`crates/rise-deployment-spec/src/project_config.rs`) | `mise run rise-toml:schema:generate` | Regenerate `docs/user/public/schemas/rise-toml-v1.schema.json` (commit the result) |
| Resource API types (`crates/rise-resource-api/`) | `mise run resource:schema:generate` | Regenerate the resource/organization/controller-status schemas under `docs/engineering/public/schemas/` (commit the result) |
| CRD structs (`crates/rise-backend-kubernetes/src/crd.rs`) | `mise run crd:generate` | Regenerate `helm/rise/crds/riseproject-crd.yaml` (commit the result) |
| Helm chart (`helm/rise/`) | `helm lint helm/rise` | Validate chart templates |

**Full CI-equivalent check** (slower, runs everything):

```bash
mise run lint                       # See below for what this covers
mise run config:schema:check        # Verify backend config schema is up to date
mise run rise-toml:schema:check     # Verify rise.toml schema is up to date
mise run crd:check                  # Verify CRD YAML matches Rust definition
cargo audit                         # Dependency advisories
cargo test --workspace --all-features  # Unit tests (all workspace crates)
```

`mise run lint` runs, in order: `cargo all-features check --all-targets` and
`cargo all-features clippy -- -D warnings`, which cover `rise-deploy`'s feature
combinations — `cli` and `cli,backend`, since `always_include_features` pins
`cli` on; the same two workspace-wide
(`--workspace --all-features --all-targets`), which cover every support crate
and every test target; `cargo fmt --all -- --check`; `mise sqlx:check`; `mise deny`;
`mise resource:schema:check`; `helm lint helm/rise`; and a workspace `cargo
test` excluding the three crates that need Postgres (`rise-deploy`,
`rise-resource-store-postgres`, `rise-runtime-sync`) — so every other crate's
tests run, and a new crate is covered without editing the list. It does **not** cover
`config:schema:check`, `rise-toml:schema:check`, `crd:check`, `cargo audit`, or
`tests/e2e` — CI does, so run those separately.

## Deployment Backend Parity (STRICT)

Rise supports multiple deployment backends (currently **Kubernetes**, **Docker**
and **Amazon ECS**). They are equal first-class citizens, and we aim for **semantic
feature parity and correctness across all of them**.

**The rule:** any feature configurable through a public Rise API surface
(`rise.toml`, project/deployment settings, environment variables, the HTTP API)
must, *where technically possible*, be supported by **every** backend, and must
behave the **same way** on each. A gap that is a fundamental limitation of a
backend (e.g. a single-host Docker daemon has no horizontal scale-out or
per-workload network policy) is acceptable and must be documented; a gap that is
merely unimplemented is a **parity bug** to track and close.

**How to apply it:**

- **Do not implicitly plan the cross-backend work.** When a feature is requested
  or implemented for one backend, do **not** silently extend it to the others.
  Implement what was asked.
- **Do raise the flag — explicitly.** During **planning** and **review**, call
  out the parity implication: "this is configurable via <public API> and is now
  supported on <backend A> but not <backend B> — is that an intentional
  limitation or a parity gap to track?" Surface it; let the human decide.
- **Keep the feature matrix current.** The source of truth is the
  [Deployment Backends](docs/engineering/src/content/docs/deployment-backends.md)
  overview page (`/operator-docs/deployment-backends/`). Any change that adds or
  alters a backend feature must update the matrix in the **same** change — add a
  row for a new feature, flip a cell when support changes, and note the reason
  for any `⚠️`/`❌`.

## Ingress Authentication

Ingress-level authentication is driven by each project's **access class** (`access_requirement`: `None` / `Authenticated` / `Member`). The Kubernetes controller is fully wired: for non-`None` access requirements it stamps nginx auth annotations (`nginx.ingress.kubernetes.io/auth-url` → `/api/v1/auth/ingress`, `auth-signin`, `auth-response-headers`) — see `ResourceBuilder::build_ingress_annotations` in `crates/rise-backend-kubernetes/src/resource_builder.rs`. The subrequest is served by the `ingress_auth` handler in `src/server/auth/handlers.rs`, which validates the Rise JWT session cookie, then enforces `Authenticated` (any logged-in user) or `Member` (project owner/team member) and returns `X-Auth-Request-Email`/`X-Auth-Request-User` on success. The Docker backend enforces the same access classes via Traefik forwardAuth against the same handler.
