//! Connector actions waiting for the user's confirmation in the browser
//! (ADR-0007 §7–§9). See the `connector_oauth` migration.

use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct Confirmation {
    pub grant_id: Uuid,
    /// The action, tagged with its `kind`.
    pub payload: serde_json::Value,
    /// `pending`, `confirmed` (carried out), `failed` (confirmed, but the
    /// action failed) or `denied`.
    pub status: String,
    /// What happened once confirmed.
    pub outcome: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Record an action awaiting confirmation, returning its id.
pub async fn create(
    pool: &PgPool,
    grant_id: Uuid,
    kind: &str,
    payload: &serde_json::Value,
    expires_at: DateTime<Utc>,
) -> Result<Uuid> {
    let id = sqlx::query_scalar!(
        r#"
        INSERT INTO connector_confirmations (grant_id, kind, payload, expires_at)
        VALUES ($1, $2, $3, $4)
        RETURNING id
        "#,
        grant_id,
        kind,
        payload,
        expires_at,
    )
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// The unexpired confirmation with this id, whatever its status.
pub async fn find(pool: &PgPool, id: Uuid) -> Result<Option<Confirmation>> {
    let confirmation = sqlx::query_as!(
        Confirmation,
        r#"
        SELECT grant_id, payload, status, outcome, created_at, expires_at
        FROM connector_confirmations
        WHERE id = $1 AND expires_at > NOW()
        "#,
        id,
    )
    .fetch_optional(pool)
    .await?;
    Ok(confirmation)
}

/// Settle a pending confirmation as `executing` (claimed for carrying out) or
/// `denied`. `Ok(false)` if it was no longer pending, so it is acted on at most
/// once.
pub async fn settle(pool: &PgPool, id: Uuid, status: &str) -> Result<bool> {
    let result = sqlx::query!(
        r#"
        UPDATE connector_confirmations SET status = $2
        WHERE id = $1 AND status = 'pending' AND expires_at > NOW()
        "#,
        id,
        status,
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Record how an `executing` confirmation turned out: `confirmed` (done) or
/// `failed`, with a message for the agent.
pub async fn record_outcome(pool: &PgPool, id: Uuid, status: &str, outcome: &str) -> Result<()> {
    sqlx::query!(
        r#"
        UPDATE connector_confirmations SET status = $2, outcome = $3
        WHERE id = $1 AND status = 'executing'
        "#,
        id,
        status,
        outcome,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Delete expired confirmations, returning how many went.
pub async fn delete_expired(pool: &PgPool) -> Result<u64> {
    let result = sqlx::query!("DELETE FROM connector_confirmations WHERE expires_at <= NOW()")
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}
