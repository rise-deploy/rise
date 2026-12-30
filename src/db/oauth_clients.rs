//! OAuth clients registered through Dynamic Client Registration (RFC 7591)
//! for the MCP connector (ADR-0007 §3). See the `connector_oauth` migration.

use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::PgPool;

#[derive(Debug, Clone)]
pub struct OAuthClient {
    pub client_id: String,
    pub client_name: Option<String>,
    pub redirect_uris: Vec<String>,
    /// `web` or `native`.
    pub application_type: String,
}

/// Register a client.
pub async fn create(
    pool: &PgPool,
    client_id: &str,
    client_name: Option<&str>,
    redirect_uris: &[String],
    application_type: &str,
) -> Result<()> {
    sqlx::query!(
        r#"
        INSERT INTO oauth_clients (client_id, client_name, redirect_uris, application_type)
        VALUES ($1, $2, $3, $4)
        "#,
        client_id,
        client_name,
        redirect_uris,
        application_type,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The registered client with this id, recording that it was used.
pub async fn find_and_touch(pool: &PgPool, client_id: &str) -> Result<Option<OAuthClient>> {
    let client = sqlx::query_as!(
        OAuthClient,
        r#"
        UPDATE oauth_clients SET last_used_at = NOW()
        WHERE client_id = $1
        RETURNING client_id, client_name, redirect_uris, application_type
        "#,
        client_id,
    )
    .fetch_optional(pool)
    .await?;
    Ok(client)
}

/// Delete registrations that haven't authorized since `cutoff` and hold no
/// grant (a client with a live grant refreshes without authorizing again),
/// returning how many went.
pub async fn delete_unused_since(pool: &PgPool, cutoff: DateTime<Utc>) -> Result<u64> {
    let result = sqlx::query!(
        r#"
        DELETE FROM oauth_clients c
        WHERE c.last_used_at < $1
          AND NOT EXISTS (SELECT 1 FROM connector_grants g WHERE g.client_id = c.client_id)
        "#,
        cutoff
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}
