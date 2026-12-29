//! The two unified verification entry points.
//!
//! - [`RiseTokenSigner::verify_rise_jwt`] — the single path that turns a
//!   Rise-issued JWT into a typed [`RiseToken`].
//! - [`verify_external_jwt`] — the single path that turns an arbitrary external
//!   JWT into validated [`ExternalClaims`].

use std::collections::HashMap;

use async_trait::async_trait;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};

use crate::claims::{AccessClaims, ConnectorClaims, ExternalClaims, IdentityClaims, RiseClaims};
use crate::error::AuthError;
use crate::signer::{
    RiseTokenSigner, RISE_ACCESS_TYP, RISE_CONNECTOR_TYP, RISE_IDENTITY_TYP, RISE_SESSION_TYP,
};

/// A verified Rise-issued token. The output type models only what the verifier
/// can ever return: `Session` (HS256 session, UI/CLI login), `Access` (HS256
/// exchanged SA / controller principal), `Identity` (HS256 resource principal
/// minted by a `/token` subresource), and `Ingress` (RS256, deployed-app
/// ingress auth). Workload tokens are sign-only and never appear here.
///
/// The variants carry their claim types; there is no public constructor other
/// than [`RiseTokenSigner::verify_rise_jwt`], so a caller cannot fabricate a
/// verified token.
#[derive(Debug, Clone)]
pub enum RiseToken {
    /// HS256, aud = public_url — UI / CLI user login. With
    /// `typ = "rise-session+jwt"` it names a `User` resource and carries
    /// `rise_uid`; with any other `typ` it is a legacy session carrying the
    /// IdP's `sub` and no `rise_uid`. The two shapes never mix.
    Session(RiseClaims),
    /// HS256, `typ = "rise-access+jwt"`, aud = public_url — exchanged SA /
    /// controller principal (RFC 8693 token exchange).
    Access(AccessClaims),
    /// RS256, `typ = "rise-identity+jwt"` — a ServiceAccount or Controller
    /// resource principal (ADR-0001 §7), for whatever audience it was minted.
    /// The middleware accepts it only with `aud = public_url`, and still has to
    /// resolve `(sub, rise_uid)` to a live resource before it is a principal;
    /// an external audience verifies it against the published JWKS.
    Identity(IdentityClaims),
    /// RS256, `typ = "rise-connector+jwt"`, aud = the MCP endpoint — an MCP
    /// connector acting under a grant (ADR-0007). Only the MCP endpoint
    /// accepts it; every API path refuses it.
    Connector(ConnectorClaims),
    /// RS256, aud = project_url — deployed-app ingress auth (aud not checked here).
    Ingress(RiseClaims),
}

impl RiseTokenSigner {
    /// Verify a Rise-issued JWT and classify it into a typed [`RiseToken`].
    ///
    /// Verifies the signature and `iss`, then disambiguates:
    /// - **RS256** → the identity `typ` ([`RISE_IDENTITY_TYP`]) →
    ///   [`RiseToken::Identity`]; anything else → [`RiseToken::Ingress`].
    /// - **HS256** → branch on the header `typ`: the access `typ`
    ///   ([`RISE_ACCESS_TYP`]) → [`RiseToken::Access`]; the identity `typ` is
    ///   rejected (identity tokens are never HS256); the session `typ`
    ///   ([`RISE_SESSION_TYP`]) → [`RiseToken::Session`] that must carry
    ///   `rise_uid`; anything else (the default `"JWT"`, a missing or unknown
    ///   `typ`) → a legacy [`RiseToken::Session`] that must *not* carry it.
    ///   Legacy session and ingress tokens carry the default `"JWT"`, so the
    ///   special `typ`s are matched *exclusively*.
    ///
    /// `rise_uid` and `rise_identity_uid` are bound to the session `typ` in
    /// both directions: a token
    /// without the `typ` that carries one, or an ingress token carrying one, is
    /// not something Rise mints and is refused.
    ///
    /// No `aud` check is performed here — callers enforce audience per context
    /// (the API middleware requires `aud == public_url` for `Session` and
    /// `Access`; ingress ignores `aud`, exactly as today).
    ///
    /// This is the single inbound verification path for Rise tokens. The legacy
    /// `verify_user_jwt` / `verify_jwt_skip_aud` methods are thin adapters over
    /// it.
    pub fn verify_rise_jwt(&self, token: &str) -> Result<RiseToken, AuthError> {
        let header = decode_header(token)?;

        match header.alg {
            Algorithm::HS256 => {
                let mut validation = Validation::new(Algorithm::HS256);
                validation.set_issuer(&[self.issuer()]);
                // No aud check at this layer.
                validation.validate_aud = false;

                // Branch on the header `typ` FIRST: the access token and the
                // session token are both HS256, so the `typ` is the only safe
                // discriminator (`RiseClaims` has no `deny_unknown_fields`).
                if header.typ.as_deref() == Some(RISE_ACCESS_TYP) {
                    let token_data =
                        decode::<AccessClaims>(token, self.hs256_decoding_key(), &validation)?;
                    Ok(RiseToken::Access(token_data.claims))
                } else if header.typ.as_deref() == Some(RISE_IDENTITY_TYP)
                    || header.typ.as_deref() == Some(RISE_CONNECTOR_TYP)
                {
                    // Identity and connector tokens are RS256 only; an HS256
                    // token wearing either typ is not something Rise minted.
                    Err(AuthError::Jwt(
                        jsonwebtoken::errors::ErrorKind::InvalidAlgorithm.into(),
                    ))
                } else {
                    let claims =
                        decode::<RiseClaims>(token, self.hs256_decoding_key(), &validation)?.claims;
                    let typed = header.typ.as_deref() == Some(RISE_SESSION_TYP);
                    // A ceiling only ever rides on a CLI session, and is
                    // never an empty list (which would read as "nothing").
                    let ceiling_misplaced =
                        claims
                            .authorization_details
                            .as_ref()
                            .is_some_and(|details| {
                                details.is_empty()
                                    || claims.rise_client != Some(crate::SessionClient::Cli)
                            });
                    if typed != claims.rise_uid.is_some()
                        || typed != claims.rise_identity_uid.is_some()
                        || (!typed && claims.rise_client.is_some())
                        || ceiling_misplaced
                    {
                        return Err(invalid_shape());
                    }
                    Ok(RiseToken::Session(claims))
                }
            }
            Algorithm::RS256 => {
                let mut validation = Validation::new(Algorithm::RS256);
                validation.set_issuer(&[self.issuer()]);
                validation.validate_aud = false;

                // The identity typ is matched exclusively, like the access typ
                // on the HS256 branch: ingress tokens carry the default "JWT".
                if header.typ.as_deref() == Some(RISE_IDENTITY_TYP) {
                    let token_data =
                        decode::<IdentityClaims>(token, self.rs256_decoding_key(), &validation)?;
                    return Ok(RiseToken::Identity(token_data.claims));
                }
                if header.typ.as_deref() == Some(RISE_CONNECTOR_TYP) {
                    let token_data =
                        decode::<ConnectorClaims>(token, self.rs256_decoding_key(), &validation)?;
                    return Ok(RiseToken::Connector(token_data.claims));
                }
                if header.typ.as_deref() == Some(RISE_SESSION_TYP) {
                    return Err(invalid_shape());
                }
                let claims =
                    decode::<RiseClaims>(token, self.rs256_decoding_key(), &validation)?.claims;
                if claims.rise_uid.is_some()
                    || claims.rise_identity_uid.is_some()
                    || claims.rise_client.is_some()
                    || claims.authorization_details.is_some()
                {
                    return Err(invalid_shape());
                }
                Ok(RiseToken::Ingress(claims))
            }
            _ => Err(AuthError::Jwt(
                jsonwebtoken::errors::ErrorKind::InvalidAlgorithm.into(),
            )),
        }
    }
}

/// A correctly signed Rise token whose header and claims disagree about what it
/// is. Reported like a wrong algorithm: Rise never mints such a token.
fn invalid_shape() -> AuthError {
    AuthError::Jwt(jsonwebtoken::errors::ErrorKind::InvalidAlgorithm.into())
}

/// Source of JWKS decoding keys for an external issuer.
///
/// rise-deploy supplies the concrete implementation (reqwest + SSRF validation +
/// cache); the pure crate only depends on this trait so it never touches the
/// network.
#[async_trait]
pub trait JwksKeySource: Send + Sync {
    /// Return the decoding keys (keyed by `kid`) for the given issuer.
    async fn decoding_keys(&self, issuer: &str) -> Result<HashMap<String, DecodingKey>, AuthError>;
}

/// Validate an arbitrary external JWT's signature and expiry against an issuer.
///
/// This is the single inbound verification path for external (non-Rise) tokens:
/// 1. Decode the header to get the key ID (`kid`).
/// 2. Fetch JWKS for the issuer via the [`JwksKeySource`].
/// 3. Verify the signature (RS256) against the matching key, with `iss` set and
///    audience validation disabled. Expiry (`exp`) is enforced by
///    [`Validation`]'s defaults (`validate_exp`).
///
/// Custom claim matching is performed separately (see
/// [`validate_custom_claims`](crate::validate_custom_claims)).
pub async fn verify_external_jwt(
    token: &str,
    issuer: &str,
    keys: &dyn JwksKeySource,
) -> Result<ExternalClaims, AuthError> {
    // Decode header to get key ID
    let header = decode_header(token)?;
    let kid = header.kid.ok_or(AuthError::MissingKid)?;

    // Get JWKS for this issuer
    let key_map = keys.decoding_keys(issuer).await?;

    // Get the decoding key
    let key = key_map.get(&kid).ok_or_else(|| AuthError::KeyNotFound {
        kid: kid.clone(),
        issuer: issuer.to_string(),
    })?;

    // Set up validation parameters
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&[issuer]);
    // Disable built-in audience validation - validated separately via expected_claims
    validation.validate_aud = false;

    // Validate and decode the token. `exp` is enforced by `Validation`
    // (`validate_exp` is true by default), with jsonwebtoken's default 60s
    // clock-skew leeway.
    let token_data = decode::<serde_json::Value>(token, key, &validation)?;

    Ok(ExternalClaims::new(issuer.to_string(), token_data.claims))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signer::tests::create_test_signer;
    use jsonwebtoken::{encode, Header};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn test_verify_rise_jwt_rs256_is_ingress() {
        let signer = create_test_signer();
        let claims = RiseClaims {
            sub: "user456".to_string(),
            email: "user2@example.com".to_string(),
            name: None,
            groups: None,
            iat: now(),
            exp: now() + 3600,
            iss: "https://rise.test".to_string(),
            aud: "https://myapp.apps.rise.dev".to_string(),
            rise_uid: None,
            rise_identity_uid: None,
            rise_client: None,
            authorization_details: None,
            rise_grant: None,
        };
        let token = signer
            .sign_ingress_jwt(
                &serde_json::json!({"sub": claims.sub, "email": claims.email}),
                None,
                &claims.aud,
                Some(claims.exp),
            )
            .unwrap();

        match signer.verify_rise_jwt(&token).unwrap() {
            RiseToken::Ingress(c) => {
                assert_eq!(c.sub, "user456");
                assert_eq!(c.email, "user2@example.com");
                assert_eq!(c.aud, "https://myapp.apps.rise.dev");
            }
            other => panic!("expected Ingress, got {other:?}"),
        }
    }

    #[test]
    fn test_verify_rise_jwt_connector_round_trips() {
        let signer = create_test_signer();
        let grant = uuid::Uuid::new_v4();
        let (token, _) = signer
            .sign_connector_jwt(crate::ConnectorTokenSpec {
                subject: "user:alice",
                rise_uid: uuid::Uuid::new_v4(),
                identity_uid: uuid::Uuid::new_v4(),
                grant,
                client_id: "https://client.example/metadata.json",
                audience: "https://rise.test/mcp",
                ttl_secs: 60,
            })
            .unwrap();
        match signer.verify_rise_jwt(&token).unwrap() {
            RiseToken::Connector(c) => {
                assert_eq!(c.rise_grant, grant);
                assert_eq!(c.aud, "https://rise.test/mcp");
            }
            other => panic!("expected Connector, got {other:?}"),
        }
    }

    #[test]
    fn test_verify_rise_jwt_rejects_hs256_connector_typ() {
        let signer = create_test_signer();
        let session = signer
            .sign_user_jwt(
                &serde_json::json!({"sub": "user123", "email": "user@example.com"}),
                &session_user(),
                None,
                "https://rise.test",
                None,
            )
            .unwrap();
        // Re-sign the session's claims under the connector typ with the HS256 key.
        let claims: serde_json::Value = jsonwebtoken::dangerous::insecure_decode(&session)
            .unwrap()
            .claims;
        let mut header = jsonwebtoken::Header::new(Algorithm::HS256);
        header.typ = Some(RISE_CONNECTOR_TYP.to_string());
        let forged =
            jsonwebtoken::encode(&header, &claims, signer.hs256_encoding_key_for_tests()).unwrap();
        assert!(signer.verify_rise_jwt(&forged).is_err());
    }

    #[test]
    fn test_verify_rise_jwt_hs256_is_session() {
        let signer = create_test_signer();
        let token = signer
            .sign_user_jwt(
                &serde_json::json!({"sub": "user123", "email": "user@example.com"}),
                &session_user(),
                None,
                "https://rise.test",
                None,
            )
            .unwrap();

        match signer.verify_rise_jwt(&token).unwrap() {
            RiseToken::Session(c) => {
                assert_eq!(c.sub, session_user().subject);
                assert_eq!(c.rise_uid, Some(session_user().rise_uid));
                assert_eq!(c.rise_identity_uid, Some(session_user().identity_uid));
                assert_eq!(c.rise_client, Some(crate::SessionClient::Cli));
                assert_eq!(c.email, "user@example.com");
                assert_eq!(c.aud, "https://rise.test");
            }
            other => panic!("expected Session, got {other:?}"),
        }
    }

    #[test]
    fn test_verify_rise_jwt_rejects_workload_token() {
        // A workload identity token is RS256 and signed with the same key and
        // issuer as an ingress token; the ONLY thing preventing it from verifying
        // as `RiseToken::Ingress` is that `WorkloadClaims` carries no `email`
        // while `RiseClaims` requires one. Lock that separation so it cannot
        // silently break (e.g. if `email` is ever made `Option`/`#[serde(default)]`).
        let signer = create_test_signer();
        let token = signer
            .sign_workload_jwt(
                &crate::WorkloadSubjectInfo {
                    sub: "rise:proj:myapp:env:prod",
                    project: "myapp",
                    environment: "prod",
                    deployment_group: "default",
                    deployment_id: "20260101-000000",
                },
                "sts.amazonaws.com",
                900,
            )
            .unwrap();

        assert!(
            signer.verify_rise_jwt(&token).is_err(),
            "workload token must not verify as a Rise session/ingress token"
        );
    }

    #[test]
    fn test_verify_rs256_jwt_via_skip_aud_adapter() {
        let signer = create_test_signer();
        let token = signer
            .sign_ingress_jwt(
                &serde_json::json!({"sub": "user456", "email": "user2@example.com"}),
                None,
                "https://myapp.apps.rise.dev",
                None,
            )
            .unwrap();

        let verified_claims = signer.verify_jwt_skip_aud(&token).unwrap();
        assert_eq!(verified_claims.sub, "user456");
        assert_eq!(verified_claims.email, "user2@example.com");
        assert_eq!(verified_claims.aud, "https://myapp.apps.rise.dev");
    }

    #[test]
    fn test_verify_user_jwt_accepts_valid_hs256() {
        let signer = create_test_signer();
        let token = signer
            .sign_user_jwt(
                &serde_json::json!({"sub": "user123", "email": "user@example.com"}),
                &session_user(),
                None,
                "https://rise.test",
                None,
            )
            .unwrap();

        let verified = signer.verify_user_jwt(&token, "https://rise.test").unwrap();
        assert_eq!(verified.sub, session_user().subject);
        assert_eq!(verified.email, "user@example.com");
        assert_eq!(verified.aud, "https://rise.test");
    }

    #[test]
    fn test_verify_user_jwt_rejects_rs256() {
        let signer = create_test_signer();
        let claims = RiseClaims {
            sub: "user456".to_string(),
            email: "user2@example.com".to_string(),
            name: None,
            groups: None,
            iat: now(),
            exp: now() + 3600,
            iss: "https://rise.test".to_string(),
            aud: "https://rise.test".to_string(),
            rise_uid: None,
            rise_identity_uid: None,
            rise_client: None,
            authorization_details: None,
            rise_grant: None,
        };
        let token = signer
            .sign_ingress_jwt(
                &serde_json::json!({"sub": claims.sub, "email": claims.email}),
                None,
                &claims.aud,
                Some(claims.exp),
            )
            .unwrap();

        let result = signer.verify_user_jwt(&token, "https://rise.test");
        assert!(result.is_err());
    }

    #[test]
    fn test_verify_user_jwt_rejects_wrong_audience() {
        let signer = create_test_signer();
        let token = signer
            .sign_user_jwt(
                &serde_json::json!({"sub": "user789", "email": "user3@example.com"}),
                &session_user(),
                None,
                "https://myapp.apps.rise.dev",
                None,
            )
            .unwrap();

        let result = signer.verify_user_jwt(&token, "https://rise.test");
        assert!(matches!(
            result,
            Err(crate::error::JwtSignerError::AudienceMismatch)
        ));
    }

    /// The test signer is built from a known HS256 secret (`[0u8; 32]`), so a key
    /// reconstructed from the same bytes signs tokens that verify against it. This
    /// lets the tests hand-craft HS256 tokens with arbitrary `typ` / payloads.
    fn hs256_key() -> jsonwebtoken::EncodingKey {
        jsonwebtoken::EncodingKey::from_secret(&[0u8; 32])
    }

    fn session_claims() -> RiseClaims {
        RiseClaims {
            sub: "u".to_string(),
            email: "u@example.com".to_string(),
            name: None,
            groups: None,
            iat: now(),
            exp: now() + 3600,
            iss: "https://rise.test".to_string(),
            aud: "https://rise.test".to_string(),
            rise_uid: None,
            rise_identity_uid: None,
            rise_client: None,
            authorization_details: None,
            rise_grant: None,
        }
    }

    fn session_user() -> crate::SessionUser {
        crate::SessionUser {
            subject: "user:u-01jz0000000000000000000000".to_string(),
            rise_uid: uuid::Uuid::from_u128(7),
            identity_uid: uuid::Uuid::from_u128(8),
            client: crate::SessionClient::Cli,
            authorization_details: None,
            grant: None,
        }
    }

    fn controller_principal() -> crate::PrincipalClaims {
        crate::PrincipalClaims::Controller {
            name: "controller-example".to_string(),
            uid: uuid::Uuid::nil(),
        }
    }

    #[test]
    fn test_verify_rise_jwt_access_round_trip() {
        let signer = create_test_signer();
        let (token, minted) = signer
            .sign_access_jwt(
                "controller:controller-example",
                controller_principal(),
                "https://rise.test",
                600,
            )
            .unwrap();

        // Header carries the access typ.
        let header = jsonwebtoken::decode_header(&token).unwrap();
        assert_eq!(header.alg, Algorithm::HS256);
        assert_eq!(header.typ.as_deref(), Some(crate::RISE_ACCESS_TYP));

        match signer.verify_rise_jwt(&token).unwrap() {
            RiseToken::Access(c) => {
                assert_eq!(c.sub, "controller:controller-example");
                assert_eq!(c.aud, "https://rise.test");
                assert_eq!(c.iss, "https://rise.test");
                assert_eq!(c.jti, minted.jti);
                assert!(matches!(
                    c.principal,
                    crate::PrincipalClaims::Controller { .. }
                ));
            }
            other => panic!("expected Access, got {other:?}"),
        }
    }

    fn identity_spec<'a>(
        subject: &'a str,
        rise_uid: uuid::Uuid,
        act: Option<crate::ActorClaim>,
    ) -> crate::IdentityTokenSpec<'a> {
        crate::IdentityTokenSpec {
            subject,
            rise_uid,
            audience: "https://rise.test",
            ttl_secs: 600,
            authorization_details: None,
            act,
        }
    }

    /// ADR-0001 scenario 7
    /// ADR-0001 scenario 48
    #[test]
    fn test_verify_rise_jwt_identity_round_trip() {
        let signer = create_test_signer();
        let uid = uuid::Uuid::new_v4();
        let details = vec![serde_json::json!({
            "type": "rise.dev/rbac",
            "scope": "rise.dev/Project/acme/app",
            "permissions": [{"verbs": ["get"], "kinds": ["rise.dev/Deployment"]}],
        })];
        let actor = crate::ActorClaim {
            sub: "user:u-01".into(),
            rise_uid: uuid::Uuid::new_v4(),
            act: None,
        };
        let (token, minted) = signer
            .sign_identity_jwt(crate::IdentityTokenSpec {
                subject: "serviceaccount:acme/ci",
                rise_uid: uid,
                audience: "https://rise.test",
                ttl_secs: 600,
                authorization_details: Some(details.clone()),
                act: Some(actor.clone()),
            })
            .unwrap();

        let header = jsonwebtoken::decode_header(&token).unwrap();
        assert_eq!(header.alg, Algorithm::RS256);
        let published_kid = signer.generate_jwks().unwrap()["keys"][0]["kid"]
            .as_str()
            .map(str::to_owned);
        assert_eq!(header.kid, published_kid, "the kid is the JWKS's");
        assert_eq!(header.typ.as_deref(), Some(crate::RISE_IDENTITY_TYP));

        match signer.verify_rise_jwt(&token).unwrap() {
            RiseToken::Identity(c) => {
                assert_eq!(c.sub, "serviceaccount:acme/ci");
                assert_eq!(c.rise_uid, uid);
                assert_eq!(c.aud, "https://rise.test");
                assert_eq!(c.jti, minted.jti);
                assert_eq!(c.exp, c.iat + 600);
                assert_eq!(c.authorization_details, Some(details));
                assert_eq!(c.act, Some(actor));
                assert_eq!(c.delegation_depth(), 1);
            }
            other => panic!("expected Identity, got {other:?}"),
        }
    }

    /// An audience-bound identity token is the same kind of token, and an
    /// external verifier checks it with nothing but the published JWKS.
    #[test]
    fn test_identity_token_verifies_against_the_published_jwks() {
        let signer = create_test_signer();
        let uid = uuid::Uuid::new_v4();
        let (token, _) = signer
            .sign_identity_jwt(crate::IdentityTokenSpec {
                subject: "serviceaccount:acme/ci",
                rise_uid: uid,
                audience: "https://vault.example.com",
                ttl_secs: 600,
                authorization_details: None,
                act: None,
            })
            .unwrap();

        // What a third party does: pick the key by `kid` out of the JWKS and
        // verify signature, issuer, and its own audience.
        let jwks = signer.generate_jwks().unwrap();
        let header = jsonwebtoken::decode_header(&token).unwrap();
        let key = jwks["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|key| key["kid"].as_str() == header.kid.as_deref())
            .expect("the token's kid is published");
        let decoding_key = DecodingKey::from_rsa_components(
            key["n"].as_str().unwrap(),
            key["e"].as_str().unwrap(),
        )
        .unwrap();
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&["https://rise.test"]);
        validation.set_audience(&["https://vault.example.com"]);
        let external = decode::<crate::IdentityClaims>(&token, &decoding_key, &validation)
            .expect("an external verifier accepts the token for its audience");
        assert_eq!(external.claims.sub, "serviceaccount:acme/ci");
        assert_eq!(external.claims.rise_uid, uid);

        // Rise's own verifier classifies it too; the audience check that keeps
        // it off Rise's API is the middleware's.
        match signer.verify_rise_jwt(&token).unwrap() {
            RiseToken::Identity(c) => assert_eq!(c.aud, "https://vault.example.com"),
            other => panic!("expected Identity, got {other:?}"),
        }
    }

    #[test]
    fn test_hs256_token_with_identity_typ_is_rejected() {
        // Identity tokens are RS256 only. An HS256 token wearing the identity
        // typ, even one correctly signed with the session secret, is refused
        // rather than read as an identity or as a session.
        let claims = serde_json::json!({
            "iss": "https://rise.test",
            "aud": "https://rise.test",
            "sub": "serviceaccount:acme/ci",
            "rise_uid": uuid::Uuid::new_v4(),
            "iat": now(),
            "exp": now() + 600,
            "jti": "x",
        });
        let mut header = Header::new(Algorithm::HS256);
        header.typ = Some(crate::RISE_IDENTITY_TYP.to_string());
        let token = encode(&header, &claims, &hs256_key()).unwrap();
        assert!(create_test_signer().verify_rise_jwt(&token).is_err());
    }

    #[test]
    fn test_identity_token_rejected_by_legacy_adapters() {
        let signer = create_test_signer();
        let (token, _) = signer
            .sign_identity_jwt(identity_spec("controller:k8s", uuid::Uuid::new_v4(), None))
            .unwrap();

        assert!(
            signer.verify_user_jwt(&token, "https://rise.test").is_err(),
            "identity token must not verify as a user/session token"
        );
        assert!(
            signer.verify_jwt_skip_aud(&token).is_err(),
            "identity token must not verify on the ingress path"
        );
    }

    #[test]
    fn test_rise_uid_is_bound_to_the_session_typ() {
        let signer = create_test_signer();
        let key = hs256_key();
        let mut with_uid = serde_json::to_value(session_claims()).unwrap();
        with_uid["rise_uid"] = serde_json::json!(uuid::Uuid::new_v4());
        with_uid["rise_identity_uid"] = serde_json::json!(uuid::Uuid::new_v4());
        let without_uid = serde_json::to_value(session_claims()).unwrap();
        // Half the pair is as malformed as none of it.
        let mut user_only = with_uid.clone();
        user_only
            .as_object_mut()
            .unwrap()
            .remove("rise_identity_uid");
        let mut identity_only = with_uid.clone();
        identity_only.as_object_mut().unwrap().remove("rise_uid");
        let encode_hs256 = |typ: Option<&str>, claims: &serde_json::Value| {
            let mut header = Header::new(Algorithm::HS256);
            header.typ = typ.map(str::to_string);
            encode(&header, claims, &key).unwrap()
        };

        // A token without the session typ that carries `rise_uid` is not a
        // shape Rise mints: it is neither a legacy session nor a typed one.
        let untyped_with_uid = encode_hs256(None, &with_uid);
        assert!(signer.verify_rise_jwt(&untyped_with_uid).is_err());
        assert!(signer.verify_jwt_skip_aud(&untyped_with_uid).is_err());

        // The session typ without the pair is refused the same way.
        for claims in [&without_uid, &user_only, &identity_only] {
            let typed = encode_hs256(Some(crate::RISE_SESSION_TYP), claims);
            assert!(signer.verify_rise_jwt(&typed).is_err(), "{claims}");
            let untyped = encode_hs256(None, claims);
            if claims != &without_uid {
                assert!(signer.verify_rise_jwt(&untyped).is_err(), "{claims}");
            }
        }

        // The matching pair is a session.
        let typed = encode_hs256(Some(crate::RISE_SESSION_TYP), &with_uid);
        assert!(matches!(
            signer.verify_rise_jwt(&typed).unwrap(),
            RiseToken::Session(RiseClaims {
                rise_uid: Some(_),
                ..
            })
        ));

        // The ingress path takes the web UI's session as an app cookie, and no
        // other: not a CLI session, nor one that names no client.
        assert!(signer.verify_jwt_skip_aud(&typed).is_err());
        for (client, accepted) in [("browser", true), ("cli", false)] {
            let mut claims = with_uid.clone();
            claims["rise_client"] = serde_json::json!(client);
            let session = encode_hs256(Some(crate::RISE_SESSION_TYP), &claims);
            assert!(signer.verify_rise_jwt(&session).is_ok(), "{client}");
            assert_eq!(
                signer.verify_jwt_skip_aud(&session).is_ok(),
                accepted,
                "{client}"
            );
        }
    }

    #[test]
    fn test_authorization_details_ride_only_on_cli_sessions() {
        let signer = create_test_signer();
        let details = vec![serde_json::json!({"type": "rise.dev/rbac"})];

        // Minted on a CLI session, the ceiling survives verification as is.
        let scoped = crate::SessionUser {
            authorization_details: Some(details.clone()),
            ..session_user()
        };
        let token = signer
            .sign_user_jwt(
                &serde_json::json!({"sub": "u", "email": "u@example.com"}),
                &scoped,
                None,
                "https://rise.test",
                None,
            )
            .unwrap();
        match signer.verify_rise_jwt(&token).unwrap() {
            RiseToken::Session(claims) => {
                assert_eq!(claims.authorization_details, Some(details.clone()))
            }
            other => panic!("expected a session, got {other:?}"),
        }

        // A browser session is never scoped.
        let browser = crate::SessionUser {
            client: crate::SessionClient::Browser,
            authorization_details: Some(details.clone()),
            ..session_user()
        };
        assert!(signer
            .sign_user_jwt(
                &serde_json::json!({"sub": "u", "email": "u@example.com"}),
                &browser,
                None,
                "https://rise.test",
                None
            )
            .is_err());

        // Hand-crafted shapes Rise never mints are refused: a ceiling on a
        // browser session, an empty ceiling, or one on a legacy session.
        let key = hs256_key();
        let encode_hs256 = |typ: Option<&str>, claims: &serde_json::Value| {
            let mut header = Header::new(Algorithm::HS256);
            header.typ = typ.map(str::to_string);
            encode(&header, claims, &key).unwrap()
        };
        let mut typed = serde_json::to_value(session_claims()).unwrap();
        typed["rise_uid"] = serde_json::json!(uuid::Uuid::new_v4());
        typed["rise_identity_uid"] = serde_json::json!(uuid::Uuid::new_v4());
        let mut browser_scoped = typed.clone();
        browser_scoped["rise_client"] = serde_json::json!("browser");
        browser_scoped["authorization_details"] = serde_json::json!(details);
        let mut empty = typed.clone();
        empty["rise_client"] = serde_json::json!("cli");
        empty["authorization_details"] = serde_json::json!([]);
        for claims in [&browser_scoped, &empty] {
            let token = encode_hs256(Some(crate::RISE_SESSION_TYP), claims);
            assert!(signer.verify_rise_jwt(&token).is_err(), "{claims}");
        }
        let mut legacy = serde_json::to_value(session_claims()).unwrap();
        legacy["authorization_details"] = serde_json::json!(details);
        assert!(signer
            .verify_rise_jwt(&encode_hs256(None, &legacy))
            .is_err());
    }

    #[test]
    fn test_rise_client_is_bound_to_the_session_typ() {
        let signer = create_test_signer();
        let key = hs256_key();
        let mut legacy = serde_json::to_value(session_claims()).unwrap();
        legacy["rise_client"] = serde_json::json!("browser");
        let mut header = Header::new(Algorithm::HS256);
        header.typ = None;
        // A legacy (untyped) session never carried a client kind; one that
        // does is not a shape Rise mints.
        let token = encode(&header, &legacy, &key).unwrap();
        assert!(signer.verify_rise_jwt(&token).is_err());
        assert!(signer.verify_jwt_skip_aud(&token).is_err());

        // A typed session keeps its client kind through verification.
        let mut typed = legacy.clone();
        typed["rise_uid"] = serde_json::json!(uuid::Uuid::new_v4());
        typed["rise_identity_uid"] = serde_json::json!(uuid::Uuid::new_v4());
        header.typ = Some(crate::RISE_SESSION_TYP.to_string());
        let token = encode(&header, &typed, &key).unwrap();
        match signer.verify_rise_jwt(&token).unwrap() {
            RiseToken::Session(claims) => {
                assert_eq!(claims.rise_client, Some(crate::SessionClient::Browser))
            }
            other => panic!("expected Session, got {other:?}"),
        }
    }

    #[test]
    fn test_ingress_tokens_never_carry_rise_uid() {
        let signer = create_test_signer();
        let token = signer
            .sign_ingress_jwt(
                &serde_json::json!({"sub": "idp-sub", "email": "u@example.com"}),
                None,
                "https://myapp.apps.rise.dev",
                None,
            )
            .unwrap();
        // The app-facing token keeps the IdP's `sub` and gains no Rise UID.
        match signer.verify_rise_jwt(&token).unwrap() {
            RiseToken::Ingress(claims) => {
                assert_eq!(claims.sub, "idp-sub");
                assert_eq!(claims.rise_uid, None);
                assert_eq!(claims.rise_identity_uid, None);
                assert_eq!(claims.rise_client, None);
            }
            other => panic!("expected Ingress, got {other:?}"),
        }
    }

    #[test]
    fn test_sign_identity_jwt_refuses_overlong_delegation_chain() {
        let signer = create_test_signer();
        let mut chain: Option<Box<crate::ActorClaim>> = None;
        for depth in 0..crate::MAX_DELEGATION_DEPTH + 1 {
            chain = Some(Box::new(crate::ActorClaim {
                sub: format!("controller:c{depth}"),
                rise_uid: uuid::Uuid::new_v4(),
                act: chain,
            }));
        }
        let too_long = *chain.unwrap();
        assert_eq!(too_long.depth(), crate::MAX_DELEGATION_DEPTH + 1);
        let err = signer
            .sign_identity_jwt(identity_spec(
                "controller:k8s",
                uuid::Uuid::new_v4(),
                Some(too_long.clone()),
            ))
            .unwrap_err();
        assert!(matches!(err, crate::JwtSignerError::DelegationChainTooLong));

        // Exactly the limit is accepted.
        let at_limit = *too_long.act.unwrap();
        assert_eq!(at_limit.depth(), crate::MAX_DELEGATION_DEPTH);
        signer
            .sign_identity_jwt(identity_spec(
                "controller:k8s",
                uuid::Uuid::new_v4(),
                Some(at_limit),
            ))
            .expect("a chain at the platform limit is accepted");
    }

    #[test]
    fn test_access_token_rejected_by_legacy_adapters() {
        let signer = create_test_signer();
        let (token, _) = signer
            .sign_access_jwt(
                "controller:x",
                controller_principal(),
                "https://rise.test",
                600,
            )
            .unwrap();

        assert!(
            signer.verify_user_jwt(&token, "https://rise.test").is_err(),
            "access token must not verify as a user/session token"
        );
        assert!(
            signer.verify_jwt_skip_aud(&token).is_err(),
            "access token must not verify on the ingress path"
        );
    }

    #[test]
    fn test_verify_jwt_skip_aud_rejects_principal_claim() {
        // A token WITHOUT the access typ (default "JWT") but carrying a `principal`
        // claim deserializes as a session token (extra field ignored), so the typ
        // discriminator alone would not catch it. The ingress path must still
        // reject it (§4.1 hardening).
        let claims = serde_json::json!({
            "sub": "u",
            "email": "u@example.com",
            "iss": "https://rise.test",
            "aud": "https://rise.test",
            "iat": now(),
            "exp": now() + 3600,
            "principal": { "kind": "controller", "name": "x", "uid": "00000000-0000-0000-0000-000000000000" },
        });
        let header = Header::new(Algorithm::HS256); // default typ "JWT"
        let token = encode(&header, &claims, &hs256_key()).unwrap();

        let signer = create_test_signer();
        // It classifies as a Session (typ is "JWT", principal ignored)...
        assert!(matches!(
            signer.verify_rise_jwt(&token).unwrap(),
            RiseToken::Session(_)
        ));
        // ...but the ingress adapter rejects the principal-shaped payload.
        assert!(
            signer.verify_jwt_skip_aud(&token).is_err(),
            "a principal-carrying token must be rejected on the ingress path"
        );
    }

    /// Anti-drift: assert the `(alg, header-typ) → RiseToken variant / rejection`
    /// matrix against the real `verify_rise_jwt`, keeping the crate README table
    /// and the code from silently diverging.
    #[test]
    fn rise_token_disambiguation_matrix() {
        let signer = create_test_signer();
        let key = hs256_key();

        // Helper: encode session-shaped claims under HS256 with a chosen `typ`.
        let encode_hs256 = |typ: Option<&str>| {
            let mut header = Header::new(Algorithm::HS256);
            header.typ = typ.map(|t| t.to_string());
            encode(&header, &session_claims(), &key).unwrap()
        };

        // HS256 + access typ → Access (use the real signer so the payload is
        // AccessClaims-shaped).
        let (access_token, _) = signer
            .sign_access_jwt(
                "controller:x",
                controller_principal(),
                "https://rise.test",
                600,
            )
            .unwrap();
        assert!(matches!(
            signer.verify_rise_jwt(&access_token).unwrap(),
            RiseToken::Access(_)
        ));

        // RS256 + identity typ → Identity.
        let (identity_token, _) = signer
            .sign_identity_jwt(identity_spec(
                "serviceaccount:acme/ci",
                uuid::Uuid::new_v4(),
                None,
            ))
            .unwrap();
        assert!(matches!(
            signer.verify_rise_jwt(&identity_token).unwrap(),
            RiseToken::Identity(_)
        ));

        // HS256 + default "JWT" / missing / unknown typ → Session.
        for typ in [Some("JWT"), None, Some("unknown+jwt")] {
            let token = encode_hs256(typ);
            assert!(
                matches!(
                    signer.verify_rise_jwt(&token).unwrap(),
                    RiseToken::Session(_)
                ),
                "HS256 typ={typ:?} should classify as Session"
            );
        }

        // RS256 (any typ) → Ingress.
        let ingress = signer
            .sign_ingress_jwt(
                &serde_json::json!({"sub": "u", "email": "u@example.com"}),
                None,
                "https://myapp.apps.rise.dev",
                None,
            )
            .unwrap();
        assert!(matches!(
            signer.verify_rise_jwt(&ingress).unwrap(),
            RiseToken::Ingress(_)
        ));

        // HS384 → rejected (unsupported alg).
        let hs384 = encode(
            &Header::new(Algorithm::HS384),
            &session_claims(),
            &jsonwebtoken::EncodingKey::from_secret(&[0u8; 32]),
        )
        .unwrap();
        assert!(signer.verify_rise_jwt(&hs384).is_err());
    }

    #[test]
    fn test_verify_rise_jwt_rejects_other_algorithm() {
        let signer = create_test_signer();
        // Build a token with an unsupported alg in the header by hand-encoding
        // with ES256-style header is hard without a key; instead assert HS384 is
        // rejected via the signer's HS256 secret (alg mismatch yields error).
        let claims = RiseClaims {
            sub: "x".to_string(),
            email: "x@example.com".to_string(),
            name: None,
            groups: None,
            iat: now(),
            exp: now() + 3600,
            iss: "https://rise.test".to_string(),
            aud: "https://rise.test".to_string(),
            rise_uid: None,
            rise_identity_uid: None,
            rise_client: None,
            authorization_details: None,
            rise_grant: None,
        };
        let header = Header::new(Algorithm::HS384);
        // Sign with the wrong alg using a throwaway secret; verify must fail.
        let key = jsonwebtoken::EncodingKey::from_secret(&[0u8; 32]);
        let token = encode(&header, &claims, &key).unwrap();
        assert!(signer.verify_rise_jwt(&token).is_err());
    }
}
