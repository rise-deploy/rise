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
    pub created_at: DateTime<Utc>,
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
        RETURNING client_id, client_name, redirect_uris, application_type, created_at
        "#,
        client_id,
    )
    .fetch_optional(pool)
    .await?;
    Ok(client)
}

/// Delete registrations unused since `cutoff`, returning how many went.
pub async fn delete_unused_since(pool: &PgPool, cutoff: DateTime<Utc>) -> Result<u64> {
    let result = sqlx::query!("DELETE FROM oauth_clients WHERE last_used_at < $1", cutoff)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}
