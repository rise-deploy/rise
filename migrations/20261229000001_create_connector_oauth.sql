-- MCP connector authorization (ADR-0007), with Rise as the OAuth 2.1
-- authorization server for its own `/mcp` endpoint.
--
-- A client authorizes at `/oauth/authorize`, the user approves on Rise's
-- consent page, and the approval becomes a grant: what one client may do for
-- one user until it expires or is revoked. Access tokens are short-lived JWTs
-- naming the grant; refresh tokens rotate and are stored hashed. Every secret
-- the client presents (authorization codes, refresh tokens) is stored only as a
-- SHA-256 hash, so a leaked row cannot be redeemed.

-- Clients registered through Dynamic Client Registration (RFC 7591). Clients
-- identified by a Client ID Metadata Document need no row.
CREATE TABLE oauth_clients (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    client_id TEXT NOT NULL UNIQUE,
    client_name TEXT,
    redirect_uris TEXT[] NOT NULL,
    application_type TEXT NOT NULL CHECK (application_type IN ('web', 'native')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_used_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_oauth_clients_last_used_at ON oauth_clients (last_used_at);

-- What one client may do for one user.
CREATE TABLE connector_grants (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    -- The typed user and the session identity that approved the grant; the
    -- grant ends when either is no longer live.
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    subject TEXT NOT NULL,
    rise_uid UUID NOT NULL,
    identity_uid UUID NOT NULL,
    -- The client as the consent page showed it.
    client_id TEXT NOT NULL,
    client_name TEXT NOT NULL,
    -- Whether the client's identity was verified (a metadata document fetched
    -- from its own host) rather than self-asserted at registration.
    client_verified BOOLEAN NOT NULL,
    client_host TEXT NOT NULL,
    -- The approved ceiling as ADR-0006 `authorization_details`; NULL is full
    -- access. Grows when the connector creates a project.
    authorization_details JSONB,
    -- The preset the connector receives on projects it creates; NULL means it
    -- may not create projects.
    create_projects TEXT,
    -- The most a CLI login approved through the connector may hold: a preset
    -- name applied to the grant's targets, or 'full'; NULL means it may not
    -- approve CLI logins.
    cli_login TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_used_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- Revoking a grant deletes it, and with it its refresh tokens.
    absolute_expires_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX idx_connector_grants_user_id ON connector_grants (user_id);
CREATE INDEX idx_connector_grants_absolute_expires_at ON connector_grants (absolute_expires_at);

-- Pending `/oauth/authorize` requests and, once approved, their single-use
-- authorization codes.
CREATE TABLE connector_authorization_requests (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    client_id TEXT NOT NULL,
    client_name TEXT NOT NULL,
    client_verified BOOLEAN NOT NULL,
    client_host TEXT NOT NULL,
    redirect_uri TEXT NOT NULL,
    state TEXT,
    code_challenge TEXT NOT NULL,
    -- An optional ADR-0006 access request the client proposed.
    requested_access JSONB,
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'approved', 'denied')),
    -- The approving user and the grant the approval creates once the code is
    -- redeemed (an unredeemed approval leaves no grant behind).
    approved_user_id UUID REFERENCES users(id) ON DELETE CASCADE,
    approved_grant JSONB,
    code_hash BYTEA UNIQUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    expires_at TIMESTAMPTZ NOT NULL,
    CONSTRAINT connector_authorization_requests_approval_complete CHECK (
        (status = 'approved') = (
            approved_user_id IS NOT NULL AND approved_grant IS NOT NULL AND code_hash IS NOT NULL
        )
    )
);

CREATE INDEX idx_connector_authorization_requests_expires_at
    ON connector_authorization_requests (expires_at);

-- Refresh tokens. Each use rotates the token; presenting a rotated one revokes
-- the grant (OAuth 2.1 §4.3.1).
CREATE TABLE connector_refresh_tokens (
    token_hash BYTEA PRIMARY KEY,
    grant_id UUID NOT NULL REFERENCES connector_grants(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    rotated_at TIMESTAMPTZ
);

CREATE INDEX idx_connector_refresh_tokens_grant_id ON connector_refresh_tokens (grant_id);

-- Actions a connector may take only after the user confirms them in the
-- browser: approving a CLI login, entering a secret, deleting a project or
-- environment, creating or changing a service account.
CREATE TABLE connector_confirmations (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    grant_id UUID NOT NULL REFERENCES connector_grants(id) ON DELETE CASCADE,
    kind TEXT NOT NULL
        CHECK (kind IN (
            'cli_login', 'secret_input', 'delete_project', 'delete_environment',
            'create_service_account', 'update_service_account'
        )),
    payload JSONB NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'executing', 'confirmed', 'failed', 'denied')),
    -- What happened once confirmed, for the agent to read; never a secret.
    outcome TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    expires_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX idx_connector_confirmations_grant_id ON connector_confirmations (grant_id);
CREATE INDEX idx_connector_confirmations_expires_at ON connector_confirmations (expires_at);
