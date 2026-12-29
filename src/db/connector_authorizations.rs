//! Pending `/oauth/authorize` requests of the MCP connector and their
//! single-use authorization codes (ADR-0007 §2, §4). See the
//! `connector_oauth` migration.

use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct AuthorizationRequest {
    pub id: Uuid,
    pub client_id: String,
    pub client_name: String,
    pub client_verified: bool,
    pub client_host: String,
    pub redirect_uri: String,
    pub state: Option<String>,
    pub code_challenge: String,
    pub resource: String,
    pub requested_access: Option<serde_json::Value>,
    pub approved_user_id: Option<Uuid>,
    pub approved_grant: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Parameters of a new pending authorization request.
pub struct NewAuthorizationRequest<'a> {
    pub client_id: &'a str,
    pub client_name: &'a str,
    pub client_verified: bool,
    pub client_host: &'a str,
    pub redirect_uri: &'a str,
    pub state: Option<&'a str>,
    pub code_challenge: &'a str,
    pub resource: &'a str,
    pub requested_access: Option<&'a serde_json::Value>,
    pub expires_at: DateTime<Utc>,
}

/// Insert a pending request, returning its id.
pub async fn create(pool: &PgPool, new: &NewAuthorizationRequest<'_>) -> Result<Uuid> {
    let id = sqlx::query_scalar!(
        r#"
        INSERT INTO connector_authorization_requests
            (client_id, client_name, client_verified, client_host, redirect_uri, state,
             code_challenge, resource, requested_access, expires_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
        RETURNING id
        "#,
        new.client_id,
        new.client_name,
        new.client_verified,
        new.client_host,
        new.redirect_uri,
        new.state,
        new.code_challenge,
        new.resource,
        new.requested_access,
        new.expires_at,
    )
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// The pending, unexpired request with this id.
pub async fn find_pending(pool: &PgPool, id: Uuid) -> Result<Option<AuthorizationRequest>> {
    let request = sqlx::query_as!(
        AuthorizationRequest,
        r#"
        SELECT id, client_id, client_name, client_verified, client_host, redirect_uri, state,
               code_challenge, resource, requested_access, approved_user_id, approved_grant,
               created_at, expires_at
        FROM connector_authorization_requests
        WHERE id = $1 AND status = 'pending' AND expires_at > NOW()
        "#,
        id,
    )
    .fetch_optional(pool)
    .await?;
    Ok(request)
}

/// Approve a pending request: record the approving user, the grant to create
/// when the code is redeemed, and the code's hash, and give the code its own
/// short lifetime. `Ok(false)` if the request is no longer pending.
pub async fn approve(
    pool: &PgPool,
    id: Uuid,
    user_id: Uuid,
    approved_grant: &serde_json::Value,
    code_hash: &[u8],
    code_expires_at: DateTime<Utc>,
) -> Result<bool> {
    let result = sqlx::query!(
        r#"
        UPDATE connector_authorization_requests
        SET status = 'approved', approved_user_id = $2, approved_grant = $3, code_hash = $4,
            expires_at = $5
        WHERE id = $1 AND status = 'pending' AND expires_at > NOW()
        "#,
        id,
        user_id,
        approved_grant,
        code_hash,
        code_expires_at,
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Deny a pending request. `Ok(false)` if it is no longer pending.
pub async fn deny(pool: &PgPool, id: Uuid) -> Result<bool> {
    let result = sqlx::query!(
        r#"
        UPDATE connector_authorization_requests SET status = 'denied'
        WHERE id = $1 AND status = 'pending' AND expires_at > NOW()
        "#,
        id,
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Redeem an authorization code at most once: the approved, unexpired request
/// it belongs to is deleted and returned.
pub async fn consume_code(pool: &PgPool, code_hash: &[u8]) -> Result<Option<AuthorizationRequest>> {
    let request = sqlx::query_as!(
        AuthorizationRequest,
        r#"
        DELETE FROM connector_authorization_requests
        WHERE code_hash = $1 AND status = 'approved' AND expires_at > NOW()
        RETURNING id, client_id, client_name, client_verified, client_host, redirect_uri, state,
                  code_challenge, resource, requested_access, approved_user_id, approved_grant,
               created_at, expires_at
        "#,
        code_hash,
    )
    .fetch_optional(pool)
    .await?;
    Ok(request)
}

/// Delete expired requests and codes, returning how many went.
pub async fn delete_expired(pool: &PgPool) -> Result<u64> {
    let result =
        sqlx::query!("DELETE FROM connector_authorization_requests WHERE expires_at <= NOW()")
            .execute(pool)
            .await?;
    Ok(result.rows_affected())
}
