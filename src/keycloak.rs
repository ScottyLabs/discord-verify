use anyhow::Result;
use jsonwebtoken::jwk::{Jwk, JwkSet};
use keycloak::{KeycloakAdmin, KeycloakError, KeycloakServiceAccountAdminTokenRetriever, types::*};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Rate limit for refetching signing keys on an unknown key ID
const SIGNING_KEYS_REFETCH_INTERVAL: Duration = Duration::from_secs(60);

pub struct KeycloakClient {
    admin: KeycloakAdmin<KeycloakServiceAccountAdminTokenRetriever>,
    realm: String,
    url: String,
    http: reqwest::Client,
    signing_keys: Mutex<SigningKeys>,
}

struct SigningKeys {
    keys: JwkSet,
    fetched_at: Option<Instant>,
}

impl KeycloakClient {
    pub async fn new(url: &str, realm: &str, client_id: &str, client_secret: &str) -> Result<Self> {
        let http_client = reqwest::Client::new();

        // Automatically acquires fresh tokens when needed
        let token_supplier = KeycloakServiceAccountAdminTokenRetriever::create_with_custom_realm(
            client_id,
            client_secret,
            realm,
            http_client.clone(),
        );

        let admin = KeycloakAdmin::new(url, token_supplier, http_client.clone());
        let client = Self {
            admin,
            realm: realm.to_string(),
            url: url.to_string(),
            http: http_client,
            signing_keys: Mutex::new(SigningKeys {
                keys: JwkSet { keys: Vec::new() },
                fetched_at: None,
            }),
        };

        // Test the admin client by trying to get realm info
        match client.admin.realm_get(&client.realm).await {
            Ok(_) => tracing::info!("Keycloak admin client validated successfully"),
            Err(e) => tracing::warn!("Keycloak admin client validation failed: {:?}", e),
        }

        Ok(client)
    }

    pub fn issuer(&self) -> String {
        format!("{}/realms/{}", self.url, self.realm)
    }

    /// The realm signing key with this ID, refetching the realm's keys when it isn't cached
    pub async fn signing_key(&self, kid: &str) -> Result<Option<Jwk>> {
        let mut cached = self.signing_keys.lock().await;
        if let Some(jwk) = cached.keys.find(kid) {
            return Ok(Some(jwk.clone()));
        }
        if cached
            .fetched_at
            .is_some_and(|at| at.elapsed() < SIGNING_KEYS_REFETCH_INTERVAL)
        {
            return Ok(None);
        }

        let body = self
            .http
            .get(format!("{}/protocol/openid-connect/certs", self.issuer()))
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        cached.keys = serde_json::from_slice(&body)?;
        cached.fetched_at = Some(Instant::now());

        Ok(cached.keys.find(kid).cloned())
    }

    pub async fn get_federated_identities(
        &self,
        user_id: &str,
    ) -> Result<Vec<FederatedIdentityRepresentation>> {
        Ok(self
            .admin
            .realm_users_with_user_id_federated_identity_get(&self.realm, user_id)
            .await?)
    }

    pub async fn delete_federated_identity(&self, user_id: &str, provider: &str) -> Result<()> {
        self.admin
            .realm_users_with_user_id_federated_identity_with_provider_delete(
                &self.realm,
                user_id,
                provider,
            )
            .await?;
        Ok(())
    }

    pub async fn get_user(&self, user_id: &str) -> Result<UserRepresentation> {
        Ok(self
            .admin
            .realm_users_with_user_id_get(&self.realm, user_id, None)
            .await?)
    }

    pub async fn find_user_by_andrewid(
        &self,
        andrew_id: &str,
    ) -> Result<Option<UserRepresentation>> {
        let users = self
            .admin
            .realm_users_get(
                &self.realm,
                Some(true),
                None,
                None,
                None,
                None,
                None,
                Some(true),
                None,
                None,
                None,
                None,
                None,
                Some(1),
                None,
                None,
                Some(andrew_id.to_string()),
            )
            .await?;

        Ok(users.into_iter().next())
    }

    /// Discord account ID linked to a Keycloak user, or `None` if unlinked or the user no longer exists
    pub async fn get_discord_link(&self, user_id: &str) -> Result<Option<String>> {
        let identities = match self
            .admin
            .realm_users_with_user_id_federated_identity_get(&self.realm, user_id)
            .await
        {
            Ok(identities) => identities,
            Err(KeycloakError::HttpFailure { status: 404, .. }) => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        Ok(identities
            .into_iter()
            .find(|i| i.identity_provider.as_deref() == Some("discord"))
            .and_then(|i| i.user_id))
    }
}
