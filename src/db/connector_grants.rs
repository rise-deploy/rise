//! MCP connector grants and their refresh tokens (ADR-0007 §4, §6). See the
//! `connector_oauth` migration.

use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct ConnectorGrant {
    pub id: Uuid,
    pub user_id: Uuid,
    pub subject: String,
    pub rise_uid: Uuid,
    pub identity_uid: Uuid,
    pub client_id: String,
    pub client_name: String,
    pub client_verified: bool,
    pub client_host: String,
    /// The ceiling, as ADR-0006 `authorization_details`; `None` is full access.
    pub authorization_details: Option<serde_json::Value>,
    pub create_projects: Option<String>,
    pub cli_login: Option<String>,
    /// Actions it may take without a confirmation, by name.
    pub unattended: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: DateTime<Utc>,
    pub absolute_expires_at: DateTime<Utc>,
}

/// Parameters of a new grant.
pub struct NewConnectorGrant<'a> {
    pub user_id: Uuid,
    pub subject: &'a str,
    pub rise_uid: Uuid,
    pub identity_uid: Uuid,
    pub client_id: &'a str,
    pub client_name: &'a str,
    pub client_verified: bool,
    pub client_host: &'a str,
    pub authorization_details: Option<&'a serde_json::Value>,
    pub create_projects: Option<&'a str>,
    pub cli_login: Option<&'a str>,
    pub unattended: &'a [String],
    pub absolute_expires_at: DateTime<Utc>,
}

/// Create a grant together with its first refresh token, atomically.
pub async fn create_with_refresh_token(
    pool: &PgPool,
    new: &NewConnectorGrant<'_>,
    refresh_token_hash: &[u8],
) -> Result<ConnectorGrant> {
    let mut tx = pool.begin().await?;
    let grant = sqlx::query_as!(
        ConnectorGrant,
        r#"
        INSERT INTO connector_grants
            (user_id, subject, rise_uid, identity_uid, client_id, client_name, client_verified,
             client_host, authorization_details, create_projects, cli_login, unattended,
             absolute_expires_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
        RETURNING id, user_id, subject, rise_uid, identity_uid, client_id, client_name,
                  client_verified, client_host, authorization_details, create_projects, cli_login,
                  unattended, created_at, last_used_at, absolute_expires_at
        "#,
        new.user_id,
        new.subject,
        new.rise_uid,
        new.identity_uid,
        new.client_id,
        new.client_name,
        new.client_verified,
        new.client_host,
        new.authorization_details,
        new.create_projects,
        new.cli_login,
        new.unattended,
        new.absolute_expires_at,
    )
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query!(
        "INSERT INTO connector_refresh_tokens (token_hash, grant_id) VALUES ($1, $2)",
        refresh_token_hash,
        grant.id,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(grant)
}

/// The grant with this id, if it exists.
pub async fn find(pool: &PgPool, id: Uuid) -> Result<Option<ConnectorGrant>> {
    let grant = sqlx::query_as!(
        ConnectorGrant,
        r#"
        SELECT id, user_id, subject, rise_uid, identity_uid, client_id, client_name,
               client_verified, client_host, authorization_details, create_projects, cli_login,
               unattended, created_at, last_used_at, absolute_expires_at
        FROM connector_grants WHERE id = $1
        "#,
        id,
    )
    .fetch_optional(pool)
    .await?;
    Ok(grant)
}

/// A user's grants, newest first.
pub async fn list_for_user(pool: &PgPool, user_id: Uuid) -> Result<Vec<ConnectorGrant>> {
    let grants = sqlx::query_as!(
        ConnectorGrant,
        r#"
        SELECT id, user_id, subject, rise_uid, identity_uid, client_id, client_name,
               client_verified, client_host, authorization_details, create_projects, cli_login,
               unattended, created_at, last_used_at, absolute_expires_at
        FROM connector_grants WHERE user_id = $1
        ORDER BY created_at DESC
        "#,
        user_id,
    )
    .fetch_all(pool)
    .await?;
    Ok(grants)
}

/// Revoke (delete) a grant of `user_id`. Its refresh tokens and pending
/// confirmations go with it. `Ok(false)` if there was no such grant.
pub async fn delete_for_user(pool: &PgPool, id: Uuid, user_id: Uuid) -> Result<bool> {
    let result = sqlx::query!(
        "DELETE FROM connector_grants WHERE id = $1 AND user_id = $2",
        id,
        user_id
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Revoke (delete) a grant whoever owns it: refresh-token reuse, or a grant
/// whose user or identity is gone.
pub async fn delete(pool: &PgPool, id: Uuid) -> Result<()> {
    sqlx::query!("DELETE FROM connector_grants WHERE id = $1", id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Append `added` entries to a restricted grant's ceiling, atomically so
/// concurrent additions all land. A full-access grant is left alone.
pub async fn extend_details(pool: &PgPool, id: Uuid, added: &serde_json::Value) -> Result<()> {
    sqlx::query!(
        r#"
        UPDATE connector_grants SET authorization_details = authorization_details || $2
        WHERE id = $1 AND authorization_details IS NOT NULL
        "#,
        id,
        added,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Set the most a CLI login the grant approves may hold; `None` allows none.
pub async fn set_cli_login(pool: &PgPool, id: Uuid, cli_login: Option<&str>) -> Result<()> {
    sqlx::query!(
        "UPDATE connector_grants SET cli_login = $2 WHERE id = $1",
        id,
        cli_login,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Let the grant take `added` actions without a confirmation, next to those it
/// already may.
pub async fn add_unattended(pool: &PgPool, id: Uuid, added: &[String]) -> Result<()> {
    sqlx::query!(
        r#"
        UPDATE connector_grants
        SET unattended = ARRAY(SELECT DISTINCT unnest(unattended || $2::TEXT[]) ORDER BY 1)
        WHERE id = $1
        "#,
        id,
        added,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Make the grant ask again before the action `name`.
pub async fn remove_unattended(pool: &PgPool, id: Uuid, name: &str) -> Result<()> {
    sqlx::query!(
        "UPDATE connector_grants SET unattended = array_remove(unattended, $2) WHERE id = $1",
        id,
        name,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The grant a refresh token belongs to, rotated or not.
pub async fn find_by_refresh_token(pool: &PgPool, token_hash: &[u8]) -> Result<Option<Uuid>> {
    let grant_id = sqlx::query_scalar!(
        "SELECT grant_id FROM connector_refresh_tokens WHERE token_hash = $1",
        token_hash,
    )
    .fetch_optional(pool)
    .await?;
    Ok(grant_id)
}

/// What presenting a refresh token amounted to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// The token was live and is now rotated; issue a new one for this grant.
    Rotated(Uuid),
    /// The token was already rotated: someone else holds a copy.
    Reused(Uuid),
    /// The token's grant is past its absolute expiry or unused since the idle
    /// cutoff. Nothing was changed.
    Expired(Uuid),
    /// No such token.
    Unknown,
}

/// Rotate a refresh token: mark it used, add its successor and mark its grant
/// used, atomically. A grant that has expired, by `absolute_expires_at` or by
/// being unused since `idle_cutoff`, is reported and left untouched, so a
/// refresh can't revive it.
pub async fn rotate_refresh_token(
    pool: &PgPool,
    token_hash: &[u8],
    successor_hash: &[u8],
    idle_cutoff: DateTime<Utc>,
) -> Result<RefreshOutcome> {
    let mut tx = pool.begin().await?;
    let found = sqlx::query!(
        r#"
        SELECT t.grant_id,
               t.rotated_at IS NOT NULL AS "rotated!",
               (g.absolute_expires_at <= NOW() OR g.last_used_at < $2) AS "expired!"
        FROM connector_refresh_tokens t
        JOIN connector_grants g ON g.id = t.grant_id
        WHERE t.token_hash = $1
        FOR UPDATE OF t, g
        "#,
        token_hash,
        idle_cutoff,
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(found) = found else {
        tx.rollback().await?;
        return Ok(RefreshOutcome::Unknown);
    };
    if found.rotated {
        tx.rollback().await?;
        return Ok(RefreshOutcome::Reused(found.grant_id));
    }
    if found.expired {
        tx.rollback().await?;
        return Ok(RefreshOutcome::Expired(found.grant_id));
    }
    sqlx::query!(
        "UPDATE connector_refresh_tokens SET rotated_at = NOW() WHERE token_hash = $1",
        token_hash,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        "INSERT INTO connector_refresh_tokens (token_hash, grant_id) VALUES ($1, $2)",
        successor_hash,
        found.grant_id,
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query!(
        "UPDATE connector_grants SET last_used_at = NOW() WHERE id = $1",
        found.grant_id
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(RefreshOutcome::Rotated(found.grant_id))
}

/// Delete grants past their absolute expiry or unused since `idle_cutoff`,
/// and rotated refresh tokens, kept a day only to recognize reuse. Returns how
/// many grants went.
pub async fn delete_expired(pool: &PgPool, idle_cutoff: DateTime<Utc>) -> Result<u64> {
    let grants = sqlx::query!(
        "DELETE FROM connector_grants WHERE absolute_expires_at <= NOW() OR last_used_at < $1",
        idle_cutoff
    )
    .execute(pool)
    .await?;
    sqlx::query!(
        "DELETE FROM connector_refresh_tokens WHERE rotated_at < NOW() - INTERVAL '1 day'"
    )
    .execute(pool)
    .await?;
    Ok(grants.rows_affected())
}
