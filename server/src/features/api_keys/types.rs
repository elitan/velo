use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

pub use crate::db::{ApiKey, ApiKeyRole};

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListApiKeysOutput {
    pub keys: Vec<ApiKey>,
    pub allow_open_api: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateApiKeyInput {
    pub name: String,
    /// Defaults to `admin`.
    #[serde(default)]
    #[ts(optional)]
    pub role: Option<ApiKeyRole>,
    /// Only allow this project. Defaults to every project.
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<Uuid>,
    /// Only allow branches whose slug starts with this. Defaults to every branch.
    #[serde(default)]
    #[ts(optional)]
    pub branch_prefix: Option<String>,
    /// Defaults to never.
    #[serde(default)]
    #[ts(optional)]
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreateApiKeyOutput {
    pub key: ApiKey,
    /// Plaintext secret returned once on creation (`kvist_...`).
    pub token: String,
}

// Written by hand to keep secrets out of logs.
impl std::fmt::Debug for CreateApiKeyOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateApiKeyOutput")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RevokeApiKeyInput {
    pub id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RevokeApiKeyOutput {
    pub revoked: bool,
}
