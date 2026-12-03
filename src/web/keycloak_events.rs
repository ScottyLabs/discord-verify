use crate::state::AppState;
use anyhow::{anyhow, ensure};
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
};
use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, dangerous::insecure_decode_claims, decode, decode_header,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

/// Claims of the bearer token keycloak-events signs each webhook request with
#[derive(Deserialize)]
struct WebhookClaims {
    request_body_sha256: String,
}

#[derive(Deserialize)]
struct IssuerClaim {
    iss: String,
}

enum Sender {
    OurRealm,
    OtherRealm(String),
}

/// keycloak-events webhook payload
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeycloakEvent {
    #[serde(rename = "type")]
    event_type: String,
    resource_path: Option<String>,
    error: Option<String>,
    #[serde(default)]
    details: HashMap<String, String>,
    auth_details: Option<AuthDetails>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthDetails {
    user_id: Option<String>,
}

/// Receive a keycloak-events webhook and queue a check of the affected user's Discord link
pub async fn receive(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    match verify_request(&state, &headers, &body).await {
        Ok(Sender::OurRealm) => {}
        Ok(Sender::OtherRealm(issuer)) => {
            tracing::debug!("Ignoring Keycloak webhook from {}", issuer);
            return StatusCode::NO_CONTENT;
        }
        Err(e) => {
            tracing::warn!("Rejected Keycloak webhook: {:#}", e);
            return StatusCode::UNAUTHORIZED;
        }
    }

    let event: KeycloakEvent = match serde_json::from_slice(&body) {
        Ok(event) => event,
        Err(e) => {
            tracing::warn!("Unreadable Keycloak webhook: {}", e);
            return StatusCode::BAD_REQUEST;
        }
    };

    if let Some(keycloak_user_id) = unlinked_user(&event) {
        tracing::info!(
            "Keycloak reported {} for user {}",
            event.event_type,
            keycloak_user_id
        );
        if let Err(e) = state.unlink_tx.send(keycloak_user_id) {
            tracing::error!("Failed to queue Discord unlink: {}", e);
            return StatusCode::SERVICE_UNAVAILABLE;
        }
    }

    StatusCode::NO_CONTENT
}

/// Verify the bearer token, skipping other realms' events by their unverified issuer
async fn verify_request(
    state: &AppState,
    headers: &HeaderMap,
    body: &[u8],
) -> anyhow::Result<Sender> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| anyhow!("missing bearer token"))?;

    let issuer = state.keycloak.issuer();
    let claimed_issuer = insecure_decode_claims::<IssuerClaim>(token)?.iss;
    if claimed_issuer != issuer {
        return Ok(Sender::OtherRealm(claimed_issuer));
    }

    let kid = decode_header(token)?
        .kid
        .ok_or_else(|| anyhow!("token has no key ID"))?;
    let jwk = state
        .keycloak
        .signing_key(&kid)
        .await?
        .ok_or_else(|| anyhow!("token signed with unknown key {kid}"))?;

    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&[&issuer]);
    validation.set_audience(&[&state.config.app_url]);
    let claims = decode::<WebhookClaims>(token, &DecodingKey::from_jwk(&jwk)?, &validation)?.claims;

    let body_sha256 = format!("{:x}", Sha256::digest(body));
    ensure!(
        claims.request_body_sha256 == body_sha256,
        "token was issued for a different body"
    );

    Ok(Sender::OurRealm)
}

/// The Keycloak user whose Discord link an event may have removed
fn unlinked_user(event: &KeycloakEvent) -> Option<String> {
    if event.error.is_some() {
        return None;
    }

    match event.event_type.as_str() {
        "access.REMOVE_FEDERATED_IDENTITY"
            if event.details.get("identity_provider").map(String::as_str) == Some("discord") =>
        {
            event.auth_details.as_ref()?.user_id.clone()
        }
        "access.DELETE_ACCOUNT" => event.auth_details.as_ref()?.user_id.clone(),
        "admin.USER-DELETE" => {
            let path = event.resource_path.as_deref()?.strip_prefix("users/")?;
            match path.split_once('/') {
                None => Some(path.to_string()),
                Some((user_id, "federated-identity/discord")) => Some(user_id.to_string()),
                Some(_) => None,
            }
        }
        _ => None,
    }
}
