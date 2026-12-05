// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::Json;
use crate::api::{handle_error, is_forbidden_name_char, AppState, CCError, MAX_NAME_CHARS};
use axum::extract::{Path, State};
use chrono::{DateTime, Local};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreateTokenRequest {
    #[schemars(pattern(crate::api::TRIMMED_NAME_PATTERN))]
    pub label: String,
    pub expires_at: Option<DateTime<Local>>,
    pub write_access: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreateTokenResponse {
    pub id: String,
    pub label: String,
    pub token: String,
    pub created_at: DateTime<Local>,
    pub expires_at: Option<DateTime<Local>>,
    pub write_access: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TokenInfo {
    pub id: String,
    pub label: String,
    pub created_at: DateTime<Local>,
    pub expires_at: Option<DateTime<Local>>,
    pub last_used: Option<DateTime<Local>>,
    pub write_access: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TokenListResponse {
    pub tokens: Vec<TokenInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TokenPath {
    pub token_id: String,
}

pub async fn create(
    State(AppState { token_handle, .. }): State<AppState>,
    Json(body): Json<CreateTokenRequest>,
) -> Result<Json<CreateTokenResponse>, CCError> {
    let label = validate_label(&body.label)?;
    if let Some(expires_at) = body.expires_at {
        if expires_at <= Local::now() {
            return Err(CCError::UserError {
                msg: "Expiry date must be in the future.".to_string(),
            });
        }
    }
    let (stored, raw_token) = token_handle
        .create(label, body.expires_at, body.write_access)
        .await
        .map_err(handle_error)?;
    Ok(Json(CreateTokenResponse {
        id: stored.id,
        label: stored.label,
        token: raw_token,
        created_at: stored.created_at,
        expires_at: stored.expires_at,
        write_access: stored.write_access,
    }))
}

/// Trims a token label and holds it to the name rules: labels are shown and logged like names.
fn validate_label(label: &str) -> Result<String, CCError> {
    let label = label.trim();
    if label.is_empty() {
        return Err(CCError::UserError {
            msg: "Token label cannot be empty.".to_string(),
        });
    }
    if label.chars().count() > MAX_NAME_CHARS {
        return Err(CCError::UserError {
            msg: format!("Token label cannot be longer than {MAX_NAME_CHARS} characters."),
        });
    }
    if let Some(c) = label.chars().find(|c| is_forbidden_name_char(*c)) {
        return Err(CCError::UserError {
            msg: format!("Token label cannot contain the control or formatting character {c:?}."),
        });
    }
    Ok(label.to_string())
}

pub async fn list(
    State(AppState { token_handle, .. }): State<AppState>,
) -> Result<Json<TokenListResponse>, CCError> {
    let tokens = token_handle.list().await.map_err(handle_error)?;
    Ok(Json(TokenListResponse {
        tokens: tokens
            .into_iter()
            .map(|t| TokenInfo {
                id: t.id,
                label: t.label,
                created_at: t.created_at,
                expires_at: t.expires_at,
                last_used: t.last_used,
                write_access: t.write_access,
            })
            .collect(),
    }))
}

pub async fn delete(
    Path(path): Path<TokenPath>,
    State(AppState { token_handle, .. }): State<AppState>,
) -> Result<(), CCError> {
    token_handle
        .delete(path.token_id)
        .await
        .map_err(handle_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal: labels follow the name rules after trimming: not blank, at most 50 characters in
    /// any script, and no control or formatting characters.
    /// Method: validate a padded label, the length limit in a multibyte script, and each
    /// refused kind.
    #[test]
    fn labels_follow_the_name_rules() {
        assert_eq!(validate_label("  ci runner ").unwrap(), "ci runner");
        assert!(validate_label(&"水".repeat(50)).is_ok());
        assert!(validate_label(&"水".repeat(51)).is_err());
        assert!(validate_label("   ").is_err());
        assert!(validate_label("evil\nlog line").is_err());
        assert!(validate_label("name\u{202E}gnp").is_err());
    }
}
