//! Connector actions waiting for the user's confirmation in the browser
//! (ADR-0007 §7–§9). See the `connector_oauth` migration.

use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

/// Where a confirmation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationStatus {
    /// Waiting for the user.
    Pending,
    /// Confirmed and being carried out.
    Executing,
    /// Confirmed and done.
    Confirmed,
    /// Confirmed, but the action failed.
    Failed,
    Denied,
    /// Past its expiry or not the caller's; never stored.
    Expired,
}

impl ConfirmationStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Executing => "executing",
            Self::Confirmed => "confirmed",
            Self::Failed => "failed",
            Self::Denied => "denied",
            Self::Expired => "expired",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        [
            Self::Pending,
            Self::Executing,
            Self::Confirmed,
            Self::Failed,
            Self::Denied,
        ]
        .into_iter()
        .find(|status| status.as_str() == value)
        .ok_or_else(|| anyhow::anyhow!("unknown confirmation status '{value}'"))
    }
}

#[derive(Debug, Clone)]
pub struct Confirmation {
    pub grant_id: Uuid,
    /// The action, tagged with its `kind`.
    pub payload: serde_json::Value,
    pub status: ConfirmationStatus,
    /// What happened once confirmed.
    pub outcome: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Record an action awaiting confirmation, returning its id.
pub async fn create(
    pool: &PgPool,
    grant_id: Uuid,
    payload: &serde_json::Value,
    expires_at: DateTime<Utc>,
) -> Result<Uuid> {
    let id = sqlx::query_scalar!(
        r#"
        INSERT INTO connector_confirmations (grant_id, payload, expires_at)
        VALUES ($1, $2, $3)
        RETURNING id
        "#,
        grant_id,
        payload,
        expires_at,
    )
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// The unexpired confirmation with this id, whatever its status.
pub async fn find(pool: &PgPool, id: Uuid) -> Result<Option<Confirmation>> {
    let Some(row) = sqlx::query!(
        r#"
        SELECT grant_id, payload, status, outcome, created_at, expires_at
        FROM connector_confirmations
        WHERE id = $1 AND expires_at > NOW()
        "#,
        id,
    )
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(Confirmation {
        grant_id: row.grant_id,
        payload: row.payload,
        status: ConfirmationStatus::parse(&row.status)?,
        outcome: row.outcome,
        created_at: row.created_at,
        expires_at: row.expires_at,
    }))
}

/// Settle a pending confirmation as `Executing` (claimed for carrying out) or
/// `Denied`. `Ok(false)` if it was no longer pending, so it is acted on at most
/// once.
pub async fn settle(pool: &PgPool, id: Uuid, status: ConfirmationStatus) -> Result<bool> {
    let result = sqlx::query!(
        r#"
        UPDATE connector_confirmations SET status = $2
        WHERE id = $1 AND status = 'pending' AND expires_at > NOW()
        "#,
        id,
        status.as_str(),
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Record how an `Executing` confirmation turned out: `Confirmed` (done) or
/// `Failed`, with a message for the agent.
pub async fn record_outcome(
    pool: &PgPool,
    id: Uuid,
    status: ConfirmationStatus,
    outcome: &str,
) -> Result<()> {
    sqlx::query!(
        r#"
        UPDATE connector_confirmations SET status = $2, outcome = $3
        WHERE id = $1 AND status = 'executing'
        "#,
        id,
        status.as_str(),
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
