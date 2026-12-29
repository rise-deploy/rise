//! Claim types for Rise-issued and external JWTs.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Claims for Rise-issued JWTs (both UI and ingress authentication)
///
/// The `aud` claim determines the scope:
/// - For UI login: aud = Rise public URL (e.g., "https://rise.example.com")
/// - For project ingress: aud = project URL (e.g., "https://myapp.apps.rise.dev")
///
/// `Debug` is implemented manually to redact the `email` field (PII) so it never
/// leaks via `{:?}` (e.g. in logs or panic messages).
#[derive(Serialize, Deserialize, Clone)]
pub struct RiseClaims {
    /// The subject. On a session token ([`crate::RISE_SESSION_TYP`]) this is
    /// the canonical `user:<name>` of the Rise `User` resource; on an ingress
    /// token and a legacy session it is the upstream IdP's `sub`.
    pub sub: String,
    /// User email
    pub email: String,
    /// User name (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Rise team names the user is a member of (ALL teams, not just IdP-managed)
    /// Used for authorization and audit logging
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<String>>,
    /// Issued at timestamp
    pub iat: u64,
    /// Expiration timestamp
    pub exp: u64,
    /// Issuer (Rise backend URL)
    pub iss: String,
    /// Audience (Rise UI URL or project URL)
    pub aud: String,
    /// The UID of the `User` resource `sub` names (ADR-0001 §7). Present
    /// exactly on a session token carrying [`crate::RISE_SESSION_TYP`]; the
    /// verifier rejects it on any other shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rise_uid: Option<uuid::Uuid>,
    /// The UID of the `UserIdentity` whose login minted this session. Present
    /// exactly when `rise_uid` is: deactivating or deleting that identity ends
    /// the sessions it minted, and only those.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rise_identity_uid: Option<uuid::Uuid>,
    /// Which kind of client the session was issued to. Only ever on a session
    /// token carrying [`crate::RISE_SESSION_TYP`]; absent on sessions minted
    /// before the claim existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rise_client: Option<SessionClient>,
    /// The session's Allow ceiling (ADR-0006): `rise.dev/rbac` entries in
    /// ADR-0001 §7's wire format. Only ever on a CLI session; absent means the
    /// user's full live access. The verifier checks only where it may appear;
    /// the server parses and enforces the entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_details: Option<Vec<serde_json::Value>>,
    /// The MCP connector grant that approved this CLI session (ADR-0007 §7).
    /// The session is valid only while that grant is live, so revoking the
    /// connector ends it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rise_grant: Option<uuid::Uuid>,
}

/// The kind of client a Rise session was issued to.
///
/// Signed into the session so it cannot be changed by presenting the token
/// differently (a CLI token sent as a `Cookie` is still a CLI session).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionClient {
    /// The web UI, signed in through the browser login.
    Browser,
    /// The CLI, signed in through the PKCE code flow or the device flow.
    Cli,
    /// An MCP connector acting under a grant (ADR-0007). Never carried by a
    /// signed session: the connector's own token is a [`ConnectorClaims`], and
    /// the server marks requests it dispatches for a grant with this client.
    Connector,
}

/// An MCP connector's access token (ADR-0007 §6), RS256 with the
/// [`crate::RISE_CONNECTOR_TYP`] `typ`. Accepted only at the MCP endpoint
/// (`aud`), and only while the grant it names is live: the grant, not the
/// token, holds what the connector may do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectorClaims {
    /// Issuer (Rise public URL).
    pub iss: String,
    /// The MCP endpoint's canonical URL (RFC 8707 resource).
    pub aud: String,
    /// Canonical `user:<name>` subject of the approving User.
    pub sub: String,
    /// The approving `User` resource's UID.
    pub rise_uid: Uuid,
    /// The `UserIdentity` the approval came through.
    pub rise_identity_uid: Uuid,
    /// The grant this token belongs to.
    pub rise_grant: Uuid,
    /// The OAuth client the grant was issued to.
    pub client_id: String,
    /// Issued at timestamp.
    pub iat: u64,
    /// Expiration timestamp.
    pub exp: u64,
}

impl std::fmt::Debug for RiseClaims {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RiseClaims")
            .field("sub", &self.sub)
            .field("email", &"<redacted>")
            .field("name", &self.name)
            .field("groups", &self.groups)
            .field("iat", &self.iat)
            .field("exp", &self.exp)
            .field("iss", &self.iss)
            .field("aud", &self.aud)
            .field("rise_uid", &self.rise_uid)
            .field("rise_identity_uid", &self.rise_identity_uid)
            .field("rise_client", &self.rise_client)
            .field("authorization_details", &self.authorization_details)
            .finish()
    }
}

/// Coarse capability scopes embedded in a Rise access token.
///
/// Scopes let handlers gate on `has_scope(..)` with zero DB work; the source of
/// truth at exchange time remains the service-account row. The set is
/// intentionally coarse — per-SA configurable scopes are deferred (they need a
/// DB column + migration). Service-account exchanges currently receive the full
/// set (matching what an SA can do today).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Create / manage deployments for the bound project.
    Deploy,
    /// Obtain temporary registry-push credentials for the bound project.
    RegistryPush,
    /// Read the bound project's deployments / metadata.
    ReadProject,
}

/// The resolved principal embedded in a Rise [`AccessClaims`] token.
///
/// Internally tagged on `kind` (`user` / `service_account` / `controller`). The
/// `User` variant is **reserved**: the Phase-1 exchange pipeline mints only
/// `ServiceAccount` / `Controller`. It exists for a future unification of the
/// user OIDC login flow onto access tokens.
#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrincipalClaims {
    /// A Rise user principal (reserved — not minted by the Phase-1 exchange).
    User {
        email: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        groups: Option<Vec<String>>,
    },
    /// A project-scoped service account, resolved at exchange time.
    ServiceAccount {
        /// The matched service account's id.
        service_account_id: Uuid,
        /// The SA's synthetic user id (used as `created_by` on deployments).
        synthetic_user_id: Uuid,
        /// The bound project's id — the token may act only within this project.
        project_id: Uuid,
        /// The bound project's name (informational / audit).
        project_name: String,
        /// Environment restriction snapshot. `None` = any environment.
        #[serde(skip_serializing_if = "Option::is_none")]
        allowed_environment_ids: Option<Vec<Uuid>>,
        /// Capabilities granted to this token.
        scopes: Vec<Scope>,
    },
    /// A trusted controller identity.
    Controller {
        /// The Controller resource's canonical name (also the subject
        /// `controller:<name>` names, and the writer key stored under
        /// `status.controllers`).
        name: String,
        /// The Controller resource's UID. Plays the `rise_uid` role ADR-0001
        /// describes for other identities: a recreated same-name Controller
        /// gets a fresh uid, invalidating tokens minted for the old one.
        uid: Uuid,
    },
}

impl std::fmt::Debug for PrincipalClaims {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // Redact `email` (PII), mirroring `RiseClaims`.
            PrincipalClaims::User { groups, .. } => f
                .debug_struct("User")
                .field("email", &"<redacted>")
                .field("groups", groups)
                .finish(),
            PrincipalClaims::ServiceAccount {
                service_account_id,
                synthetic_user_id,
                project_id,
                project_name,
                allowed_environment_ids,
                scopes,
            } => f
                .debug_struct("ServiceAccount")
                .field("service_account_id", service_account_id)
                .field("synthetic_user_id", synthetic_user_id)
                .field("project_id", project_id)
                .field("project_name", project_name)
                .field("allowed_environment_ids", allowed_environment_ids)
                .field("scopes", scopes)
                .finish(),
            PrincipalClaims::Controller { name, uid } => f
                .debug_struct("Controller")
                .field("name", name)
                .field("uid", uid)
                .finish(),
        }
    }
}

/// Claims for a Rise-issued **access token** (HS256).
///
/// Minted by the token-exchange endpoint after resolving an external OIDC token
/// to a Rise principal. It is consumed **only** by Rise's own middleware (which
/// holds the HS256 secret), so it is never RS256 / JWKS-verifiable by third
/// parties. Kept structurally separate from [`RiseClaims`] so an SA-shaped token
/// can never be honored on the user/ingress paths, and vice-versa.
///
/// The carried `principal` fully encodes the resolved identity, letting handlers
/// make snap authorization decisions with no DB round-trips.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct AccessClaims {
    /// Issuer (Rise public URL) — satisfies the middleware's `is_rise_issued_jwt` branch.
    pub iss: String,
    /// Audience (Rise public URL) — verified by the middleware like a session token.
    pub aud: String,
    /// Stable principal id: `rise:sa:<sa_id>`, `controller:<name>`, or a user uuid.
    pub sub: String,
    /// Issued at timestamp.
    pub iat: u64,
    /// Expiration timestamp.
    pub exp: u64,
    /// Audit id; room for a future revocation deny-list.
    pub jti: String,
    /// The resolved principal.
    pub principal: PrincipalClaims,
}

/// The longest delegation chain an identity token may record (ADR-0001 §7).
///
/// Counted in `act` entries: a workload-exchanged token has none; a token
/// minted by that workload for another target has one; and so on. A request
/// whose result would exceed this is refused rather than silently truncated,
/// so the audit chain a token carries is always complete.
pub const MAX_DELEGATION_DEPTH: usize = 4;

/// One delegator in an identity token's `act` chain (RFC 8693 §4.1).
///
/// The nested shape records every principal that minted a token along the way,
/// outermost first: `act` names the caller that requested this token, and its
/// own `act` names whoever minted the credential *that* caller presented.
/// Actor data is audit provenance only; it never grants access.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ActorClaim {
    /// The delegator's canonical subject (`user:<name>`,
    /// `serviceaccount:<org>/<name>`, or `controller:<name>`).
    pub sub: String,
    /// The delegator's resource UID at issuance time.
    pub rise_uid: Uuid,
    /// The delegator's own delegator, if it was itself acting on a delegated
    /// token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act: Option<Box<ActorClaim>>,
}

impl ActorClaim {
    /// How many delegators this chain records, this entry included.
    pub fn depth(&self) -> usize {
        1 + self.act.as_ref().map_or(0, |inner| inner.depth())
    }
}

/// Claims for a Rise-issued **identity token** (HS256) — the credential of a
/// ServiceAccount or Controller *resource* principal (ADR-0001 §7).
///
/// Minted only by a target's `/token` subresource, either from an external
/// workload assertion matched against that target's trust policies or by a
/// Rise principal holding `(create, <kind>, token)` on it. Consumed only by
/// Rise's own middleware, which re-resolves `(sub, rise_uid)` to a live resource
/// on every request: the token carries identity and an optional ceiling, never
/// a snapshot of grants.
///
/// Kept structurally separate from [`AccessClaims`] (which encodes a resolved
/// typed-table principal) and from [`RiseClaims`] so none of the three can be
/// honored on another's path.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct IdentityClaims {
    /// Issuer (Rise public URL).
    pub iss: String,
    /// Audience (Rise public URL) — verified by the middleware like a session token.
    pub aud: String,
    /// The principal's canonical subject: `serviceaccount:<org>/<name>` or
    /// `controller:<name>`.
    pub sub: String,
    /// The principal's resource UID at issuance. Authentication requires `sub`
    /// and `rise_uid` to identify the same live resource, so a token issued for
    /// a deleted-and-recreated name fails even though the name resolves again.
    pub rise_uid: Uuid,
    /// Issued at timestamp.
    pub iat: u64,
    /// Expiration timestamp.
    pub exp: u64,
    /// Audit id.
    pub jti: String,
    /// RFC 9396 authorization details forming a signed Allow ceiling (ADR-0001
    /// §7). Absent means the target's full live policy; present is parsed by
    /// the authorization engine on every request and fails closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_details: Option<Vec<serde_json::Value>>,
    /// The delegation chain, when this token was minted through delegated
    /// issuance rather than workload exchange.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act: Option<ActorClaim>,
}

impl IdentityClaims {
    /// The number of delegators recorded in the `act` chain.
    pub fn delegation_depth(&self) -> usize {
        self.act.as_ref().map_or(0, ActorClaim::depth)
    }
}

/// Subject info for workload identity JWT claims.
pub struct WorkloadSubjectInfo<'a> {
    pub sub: &'a str,
    pub project: &'a str,
    pub environment: &'a str,
    pub deployment_group: &'a str,
    pub deployment_id: &'a str,
}

/// Claims for Rise-issued workload identity JWTs (RS256).
///
/// Issued to deployed apps so they can federate identity to external systems
/// (AWS STS, GCP WIF, Vault, ...). The subject describes the *Rise* identity —
/// `rise:proj:<project>:env:<environment>` — independent of the runtime.
/// These are distinct from [`RiseClaims`], which is user-shaped and requires
/// an `email` claim; workload tokens must never be accepted by Rise's own auth.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct WorkloadClaims {
    /// Issuer (Rise backend URL)
    pub iss: String,
    /// Subject: `rise:proj:<project>:env:<environment>`
    pub sub: String,
    /// Audience supplied by the caller
    pub aud: String,
    /// Issued at timestamp
    pub iat: u64,
    /// Not before timestamp
    pub nbf: u64,
    /// Expiration timestamp
    pub exp: u64,
    /// Unique token ID
    pub jti: String,
    /// Rise project name (informational)
    pub project: String,
    /// Rise environment name (informational; `<null>` if the deployment has none)
    pub environment: String,
    /// Deployment group (informational)
    pub deployment_group: String,
    /// Rise deployment ID (informational)
    pub deployment_id: String,
}

/// An arbitrary external JWT that has been signature- and expiry-validated via
/// JWKS. Opaque proof that verification happened: the only constructor is
/// [`verify_external_jwt`](crate::verify_external_jwt), so a caller cannot
/// fabricate a "verified" value or hand-roll a second validation path.
#[derive(Debug, Clone)]
pub struct ExternalClaims {
    issuer: String,
    claims: serde_json::Value,
}

impl ExternalClaims {
    /// Construct verified external claims. Only callable from within the crate,
    /// by `verify_external_jwt`, after signature + expiry validation.
    pub(crate) fn new(issuer: String, claims: serde_json::Value) -> Self {
        Self { issuer, claims }
    }

    /// The issuer URL the token was validated against.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// The full validated claim set.
    pub fn claims(&self) -> &serde_json::Value {
        &self.claims
    }
}
