//! Server-generated secrets (`POST /projects/{p}/env/{key}/generate`).
//!
//! Rise draws the value from its CSPRNG, encrypts it and stores it as a
//! protected secret, which no API ever returns. The caller learns that the
//! secret exists, never its value: this is how the MCP connector sets
//! secrets the model must not see (ADR-0007 §8).

use super::handlers::store_project_env_var;
use super::models::EnvVarResponse;
use crate::db::{env_vars as db_env_vars, environments as db_environments, projects};
use crate::server::auth::context::AuthContext;
use crate::server::error::{ServerError, ServerErrorExt};
use crate::server::project::handlers::ensure_project_access_or_admin;
use crate::server::state::AppState;
use axum::extract::{Path, Query, State};
use axum::Json;
use base64::Engine;
use rand::{Rng, RngExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// How a generated secret looks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SecretFormat {
    /// `length` random bytes (16–128), encoded.
    Bytes {
        #[serde(default = "default_bytes_length")]
        length: usize,
        #[serde(default)]
        encoding: ByteEncoding,
    },
    /// A random (v4) UUID.
    Uuid,
    /// `length` characters (12–128) from `charset`.
    Password {
        #[serde(default = "default_password_length")]
        length: usize,
        #[serde(default)]
        charset: Charset,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByteEncoding {
    Hex,
    Base64,
    #[default]
    Base64url,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Charset {
    #[default]
    Alphanumeric,
    AsciiPrintable,
}

fn default_bytes_length() -> usize {
    32
}

fn default_password_length() -> usize {
    32
}

impl Default for SecretFormat {
    fn default() -> Self {
        Self::Bytes {
            length: default_bytes_length(),
            encoding: ByteEncoding::default(),
        }
    }
}

const ALPHANUMERIC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

impl SecretFormat {
    fn validate(&self) -> Result<(), ServerError> {
        match self {
            Self::Bytes { length, .. } if !(16..=128).contains(length) => Err(
                ServerError::bad_request("A bytes secret is 16 to 128 bytes long"),
            ),
            Self::Password { length, .. } if !(12..=128).contains(length) => Err(
                ServerError::bad_request("A password is 12 to 128 characters long"),
            ),
            _ => Ok(()),
        }
    }

    /// A fresh value in this format.
    pub fn generate(&self) -> String {
        let mut rng = rand::rng();
        match self {
            Self::Bytes { length, encoding } => {
                let mut bytes = vec![0u8; *length];
                rng.fill_bytes(&mut bytes);
                match encoding {
                    ByteEncoding::Hex => bytes.iter().map(|b| format!("{b:02x}")).collect(),
                    ByteEncoding::Base64 => {
                        base64::engine::general_purpose::STANDARD.encode(&bytes)
                    }
                    ByteEncoding::Base64url => {
                        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes)
                    }
                }
            }
            Self::Uuid => uuid::Uuid::new_v4().to_string(),
            Self::Password { length, charset } => (0..*length)
                .map(|_| match charset {
                    Charset::Alphanumeric => {
                        ALPHANUMERIC[rng.random_range(0..ALPHANUMERIC.len())] as char
                    }
                    // `!` through `~`: printable, no space.
                    Charset::AsciiPrintable => rng.random_range(b'!'..=b'~') as char,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateSecretRequest {
    #[serde(default)]
    pub format: SecretFormat,
    /// Replace an existing variable. Off, an existing key is refused, so a
    /// retry never rotates a secret under a running app.
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Serialize)]
pub struct GenerateSecretResponse {
    #[serde(flatten)]
    pub variable: EnvVarResponse,
    pub format: SecretFormat,
    /// Whether an existing variable was replaced.
    pub replaced: bool,
}

/// `POST /projects/{project_id_or_name}/env/{key}/generate?environment=`
pub async fn generate_project_secret(
    State(state): State<AppState>,
    auth: AuthContext,
    Path((project_id_or_name, key)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    Json(payload): Json<GenerateSecretRequest>,
) -> Result<Json<GenerateSecretResponse>, ServerError> {
    payload.format.validate()?;
    let project = match project_id_or_name.parse() {
        Ok(id) => projects::find_by_id(&state.db_pool, id).await,
        Err(_) => projects::find_by_name(&state.db_pool, &project_id_or_name).await,
    }
    .internal_err("Failed to get project")?
    .ok_or_else(|| ServerError::not_found("Project not found"))?;
    let user = auth.user()?;
    ensure_project_access_or_admin(&state, user, &project).await?;

    let environment = params.get("environment").map(String::as_str);
    let environment_id = match environment {
        Some(name) => Some(
            db_environments::find_by_name(&state.db_pool, project.id, name)
                .await
                .internal_err("Failed to find environment")?
                .ok_or_else(|| ServerError::not_found(format!("Environment '{name}' not found")))?
                .id,
        ),
        None => None,
    };
    let existing =
        db_env_vars::get_project_env_var(&state.db_pool, project.id, &key, environment_id)
            .await
            .internal_err("Failed to look up the variable")?;
    if existing.is_some() && !payload.overwrite {
        return Err(ServerError::conflict(format!(
            "'{key}' is already set; pass overwrite to replace it"
        )));
    }

    let value = payload.format.generate();
    let variable =
        store_project_env_var(&state, &project, &key, &value, true, true, environment).await?;
    tracing::info!(
        project = %project.name,
        key = %key,
        environment = ?environment,
        "Generated a protected secret"
    );
    Ok(Json(GenerateSecretResponse {
        variable,
        format: payload.format,
        replaced: existing.is_some(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_produce_what_they_promise() {
        let hex = SecretFormat::Bytes {
            length: 16,
            encoding: ByteEncoding::Hex,
        }
        .generate();
        assert_eq!(hex.len(), 32);
        assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));

        let b64url = SecretFormat::default().generate();
        assert_eq!(b64url.len(), 43);
        assert_ne!(b64url, SecretFormat::default().generate());

        assert!(uuid::Uuid::parse_str(&SecretFormat::Uuid.generate()).is_ok());

        let password = SecretFormat::Password {
            length: 40,
            charset: Charset::Alphanumeric,
        }
        .generate();
        assert_eq!(password.len(), 40);
        assert!(password.bytes().all(|b| b.is_ascii_alphanumeric()));

        let printable = SecretFormat::Password {
            length: 64,
            charset: Charset::AsciiPrintable,
        }
        .generate();
        assert!(printable.bytes().all(|b| b.is_ascii_graphic()));
    }

    #[test]
    fn lengths_are_bounded() {
        let parse =
            |value: serde_json::Value| serde_json::from_value::<SecretFormat>(value).unwrap();
        assert!(parse(serde_json::json!({"kind": "bytes", "length": 8}))
            .validate()
            .is_err());
        assert!(parse(serde_json::json!({"kind": "bytes", "length": 256}))
            .validate()
            .is_err());
        assert!(parse(serde_json::json!({"kind": "password", "length": 6}))
            .validate()
            .is_err());
        assert!(parse(serde_json::json!({"kind": "uuid"}))
            .validate()
            .is_ok());
        assert!(
            serde_json::from_value::<SecretFormat>(serde_json::json!({"kind": "plain"})).is_err()
        );
    }
}
