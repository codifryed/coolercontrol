// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::cc_fs;
use crate::cc_fs::sidecar_fs;
use crate::hashutil;
use anyhow::Result;
use argon2::{Argon2, PasswordHash, PasswordVerifier};
use chrono::{DateTime, Local};
use log::error;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::Permissions;
use std::ops::Not;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::paths;

const DIGEST_HEX_LEN: usize = 64;

fn default_write_access() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StoredToken {
    pub id: String,
    pub label: String,
    /// Argon2 hash of a token minted before 5.0.0 that has not been presented since. Read
    /// only by the legacy pass, and dropped once the token has a `digest`.
    /// DOWNGRADE-COMPAT(added 5.2.0, remove 5.3.0): 5.1.x requires a `hash` string but reads
    /// it only for a token without a digest, so an absent hash is written as "". See
    /// DEPRECATIONS.md.
    #[serde(
        default,
        serialize_with = "serialize_hash",
        deserialize_with = "deserialize_hash"
    )]
    pub hash: Option<String>,
    /// SHA-256 of the raw token, absent on tokens minted before 5.0.0. `TokenHandle::validate`
    /// upgrades those in place the first time they are presented.
    #[serde(default)]
    pub digest: Option<TokenDigest>,
    pub created_at: DateTime<Local>,
    pub expires_at: Option<DateTime<Local>>,
    pub last_used: Option<DateTime<Local>>,
    #[serde(default = "default_write_access")]
    pub write_access: bool,
}

// serde hands `serialize_with` a reference to the field's own type.
#[allow(clippy::ref_option)]
fn serialize_hash<S: serde::Serializer>(
    hash: &Option<String>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_str(hash.as_deref().unwrap_or_default())
}

fn deserialize_hash<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    let hash = Option::<String>::deserialize(deserializer)?;
    Ok(hash.filter(|hash| hash.is_empty().not()))
}

pub fn generate_token() -> String {
    format!("cc_{}", Uuid::new_v4().simple())
}

#[cfg(test)]
pub fn hash_token(token: &str) -> Result<String> {
    use argon2::PasswordHasher;
    let hash = Argon2::default()
        .hash_password(token.as_bytes())
        .map_err(|e| anyhow::anyhow!("Failed to hash token: {e}"))?;
    Ok(hash.to_string())
}

pub fn verify_token(raw: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(raw.as_bytes(), &parsed)
            .is_ok(),
        Err(err) => {
            error!("Failed to parse stored token hash: {err}");
            false
        }
    }
}

/// A distinct type from the raw token and from the argon2 `hash`, all three of which are
/// otherwise interchangeable strings. Only `digest_token` can produce one, so a digest
/// can never be compared against a raw secret by accident.
///
/// Serialized transparently, so the stored JSON stays a plain string.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(transparent)]
pub struct TokenDigest(String);

impl TokenDigest {
    /// Length is not secret, so checking it first is safe; the byte comparison itself must
    /// not short-circuit.
    fn matches(&self, other: &Self) -> bool {
        if self.0.len() != other.0.len() {
            return false;
        }
        self.0.as_bytes().ct_eq(other.0.as_bytes()).into()
    }
}

/// Tokens are `cc_` plus 122 bits of `Uuid::new_v4` randomness, so a password KDF's
/// cost factor buys nothing here: brute force is infeasible at any hash speed, and
/// there is no precomputable space for a salt to defend. A fast digest with a
/// constant-time compare is the correct primitive for a high-entropy secret, and it
/// keeps the pre-auth path from becoming a CPU amplifier.
pub fn digest_token(raw: &str) -> TokenDigest {
    let digest = Sha256::digest(raw.as_bytes());
    let hex = hashutil::to_lower_hex(&digest);
    debug_assert_eq!(hex.len(), DIGEST_HEX_LEN);
    TokenDigest(hex)
}

fn is_expired(token: &StoredToken, now: DateTime<Local>) -> bool {
    token.expires_at.is_some_and(|expires_at| now >= expires_at)
}

pub async fn load_tokens() -> Result<Vec<StoredToken>> {
    let tokens_path = paths::tokens_file();
    if tokens_path.exists() {
        let contents = sidecar_fs::read_txt(tokens_path).await?;
        let trimmed = contents.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let mut tokens: Vec<StoredToken> = serde_json::from_str(trimmed)?;
        drop_superseded_hashes(&mut tokens);
        sidecar_fs::set_permissions(tokens_path, Permissions::from_mode(cc_fs::PRIVATE_MODE))
            .await?;
        Ok(tokens)
    } else {
        Ok(Vec::new())
    }
}

/// 5.0.x and 5.1.x wrote the argon2 hash beside the digest. The digest alone validates.
fn drop_superseded_hashes(tokens: &mut [StoredToken]) {
    for token in tokens.iter_mut() {
        if token.digest.is_some() {
            token.hash = None;
        }
    }
}

pub async fn save_tokens(tokens: &[StoredToken]) -> Result<()> {
    save_tokens_at(paths::tokens_file(), tokens).await
}

async fn save_tokens_at(tokens_path: &Path, tokens: &[StoredToken]) -> Result<()> {
    let json = serde_json::to_string_pretty(tokens)?;
    sidecar_fs::write_private_atomic(tokens_path, json.into_bytes()).await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenMatch {
    pub id: String,
    pub write_access: bool,
    /// `Some` when the match came from the legacy argon2 path. The caller must persist
    /// it so this token never pays the KDF cost again.
    pub upgrade_digest: Option<TokenDigest>,
}

/// A token minted before 5.0.0, copied out of the store so its argon2 verify can run on a
/// blocking thread without holding the store's lock.
#[derive(Debug, Clone)]
pub struct LegacyToken {
    id: String,
    write_access: bool,
    hash: String,
}

/// The cheap pass: one constant-time compare of the hex digest per stored token.
pub fn match_digest(raw_token: &str, tokens: &[StoredToken]) -> Option<TokenMatch> {
    let now = Local::now();
    let presented = digest_token(raw_token);
    for token in tokens {
        if is_expired(token, now) {
            continue;
        }
        let Some(stored) = token.digest.as_ref() else {
            continue;
        };
        if presented.matches(stored) {
            return Some(TokenMatch {
                id: token.id.clone(),
                write_access: token.write_access,
                upgrade_digest: None,
            });
        }
    }
    None
}

/// The unexpired tokens still without a digest: the only ones the argon2 pass can match. A
/// set that empties itself as those tokens are used.
pub fn legacy_tokens(tokens: &[StoredToken]) -> Vec<LegacyToken> {
    let now = Local::now();
    tokens
        .iter()
        .filter(|token| token.digest.is_none())
        .filter(|token| is_expired(token, now).not())
        .filter_map(|token| {
            Some(LegacyToken {
                id: token.id.clone(),
                write_access: token.write_access,
                hash: token.hash.clone()?,
            })
        })
        .collect()
}

/// The argon2 pass matches against a snapshot, so its verdict must be confirmed against the
/// live store.
pub fn is_current(tokens: &[StoredToken], id: &str, now: DateTime<Local>) -> bool {
    debug_assert!(id.is_empty().not());
    tokens
        .iter()
        .any(|token| token.id == id && is_expired(token, now).not())
}

/// The expensive pass: one argon2 verify, milliseconds and 19 MiB each, per legacy token.
/// CPU-bound, so it belongs on a blocking thread, never the reactor.
pub fn match_legacy(raw_token: &str, legacy: &[LegacyToken]) -> Option<TokenMatch> {
    let token = legacy
        .iter()
        .find(|token| verify_token(raw_token, &token.hash))?;
    Some(TokenMatch {
        id: token.id.clone(),
        write_access: token.write_access,
        upgrade_digest: Some(digest_token(raw_token)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Not;

    /// A fixed hash of a fake token written by argon2 0.5.3: tokens minted before 5.0.0 must
    /// still verify after an argon2 upgrade.
    #[test]
    fn verify_token_accepts_argon2_0_5_hash() {
        let raw = "cc_0123456789abcdef0123456789abcdef";
        let stored = "$argon2id$v=19$m=19456,t=2,p=1$hsggU37Bkv8ioGErpB6VQQ\
                      $FxwMXvebuM4OjjACO84AUb5L/fFNQOaf5TGEVaHdm1c";
        assert!(verify_token(raw, stored));
        assert!(verify_token(&generate_token(), stored).not());
    }

    fn stored_token(raw: &str, write_access: bool) -> StoredToken {
        StoredToken {
            id: "test-id".to_string(),
            label: "Test Token".to_string(),
            hash: None,
            digest: Some(digest_token(raw)),
            created_at: Local::now(),
            expires_at: None,
            last_used: None,
            write_access,
        }
    }

    fn legacy_token(raw: &str, write_access: bool) -> StoredToken {
        StoredToken {
            hash: Some(hash_token(raw).unwrap()),
            digest: None,
            ..stored_token(raw, write_access)
        }
    }

    #[test]
    fn drop_superseded_hashes_keeps_only_undigested_hashes() {
        let raw = generate_token();
        let mut tokens = vec![
            StoredToken {
                hash: Some(hash_token(&raw).unwrap()),
                ..stored_token(&raw, true)
            },
            legacy_token(&raw, true),
        ];
        drop_superseded_hashes(&mut tokens);
        assert_eq!(tokens[0].hash, None);
        assert!(tokens[0].digest.is_some());
        assert!(tokens[1].hash.is_some());
        assert_eq!(tokens[1].digest, None);
    }

    /// Neither a digest nor a hash: no pass can match it, so the argon2 pass must not
    /// pay for it.
    #[test]
    fn legacy_tokens_skips_a_token_without_a_hash() {
        let raw = generate_token();
        let unmatchable = StoredToken {
            hash: None,
            ..legacy_token(&raw, true)
        };
        assert!(legacy_tokens(&[unmatchable]).is_empty());
        assert_eq!(legacy_tokens(&[legacy_token(&raw, true)]).len(), 1);
    }

    #[test]
    fn test_serialized_legacy_token_keeps_its_hash() {
        let raw = generate_token();
        let value = serde_json::to_value([legacy_token(&raw, true)]).unwrap();
        let hash = value[0]["hash"].as_str().unwrap();
        assert!(verify_token(&raw, hash));
        assert!(value[0]["digest"].is_null());
    }

    #[test]
    fn test_generate_token_format() {
        let token = generate_token();
        assert!(token.starts_with("cc_"));
        assert_eq!(token.len(), 35); // "cc_" (3) + uuid simple (32) = 35
        let uuid_part = &token[3..];
        assert!(uuid_part.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_generate_token_uniqueness() {
        let token1 = generate_token();
        let token2 = generate_token();
        assert_ne!(token1, token2);
    }

    #[test]
    fn test_hash_verify_roundtrip() {
        let token = generate_token();
        let hash = hash_token(&token).unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_token(&token, &hash));
    }

    #[test]
    fn test_wrong_token_fails_verification() {
        let token = generate_token();
        let hash = hash_token(&token).unwrap();
        let wrong_token = generate_token();
        assert!(verify_token(&wrong_token, &hash).not());
    }

    #[test]
    fn test_digest_token_shape_and_stability() {
        let raw = generate_token();
        let first = digest_token(&raw);
        assert_eq!(first.0.len(), DIGEST_HEX_LEN);
        assert!(first.0.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(first.0.chars().any(char::is_uppercase).not());
        assert_eq!(first, digest_token(&raw));
        assert_ne!(first, digest_token(&generate_token()));
    }

    /// A known vector, so a swapped hash algorithm cannot pass silently.
    #[test]
    fn test_digest_token_known_vector() {
        assert_eq!(
            digest_token("abc").0,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn test_digests_match() {
        let digest = digest_token("a");
        let short = TokenDigest("short".to_string());
        assert!(digest.matches(&digest));
        assert!(digest.matches(&digest_token("b")).not());
        assert!(digest.matches(&short).not());
        assert!(short.matches(&digest).not());
    }

    #[test]
    fn test_match_digest_finds_match() {
        let raw = generate_token();
        let result = match_digest(&raw, &[stored_token(&raw, false)]).unwrap();
        assert_eq!(result.id, "test-id");
        assert!(result.write_access.not());
        assert_eq!(result.upgrade_digest, None);
    }

    #[test]
    fn test_match_digest_finds_match_with_write_access() {
        let raw = generate_token();
        let result = match_digest(&raw, &[stored_token(&raw, true)]).unwrap();
        assert_eq!(result.id, "test-id");
        assert!(result.write_access);
        assert_eq!(result.upgrade_digest, None);
    }

    #[test]
    fn test_expired_token_matches_no_pass() {
        let raw = generate_token();
        let expired = StoredToken {
            expires_at: Some(Local::now() - chrono::Duration::hours(1)),
            ..stored_token(&raw, true)
        };
        assert_eq!(match_digest(&raw, std::slice::from_ref(&expired)), None);
        assert!(legacy_tokens(&[expired]).is_empty());
    }

    #[test]
    fn test_expired_legacy_token_is_not_a_candidate() {
        let raw = generate_token();
        let expired = StoredToken {
            expires_at: Some(Local::now() - chrono::Duration::hours(1)),
            ..legacy_token(&raw, true)
        };
        assert!(legacy_tokens(&[expired]).is_empty());
    }

    #[test]
    fn test_match_digest_accepts_non_expired() {
        let raw = generate_token();
        let valid = StoredToken {
            expires_at: Some(Local::now() + chrono::Duration::hours(1)),
            ..stored_token(&raw, true)
        };
        let result = match_digest(&raw, &[valid]).unwrap();
        assert_eq!(result.id, "test-id");
        assert!(result.write_access);
    }

    #[test]
    fn test_match_digest_no_match() {
        let raw = generate_token();
        let other = generate_token();
        assert_eq!(match_digest(&raw, &[stored_token(&other, false)]), None);
    }

    #[test]
    fn test_match_legacy_upgrades_legacy_token() {
        let raw = generate_token();
        let legacy = legacy_tokens(&[legacy_token(&raw, true)]);
        let result = match_legacy(&raw, &legacy).unwrap();
        assert_eq!(result.id, "test-id");
        assert!(result.write_access);
        assert_eq!(result.upgrade_digest, Some(digest_token(&raw)));
    }

    /// The `digest` is of token A but the `hash` is of token B. It must not be a legacy
    /// candidate, or presenting B would match B's hash.
    #[test]
    fn test_digest_bearing_token_never_falls_back_to_argon2() {
        let token_a = generate_token();
        let token_b = generate_token();
        let mismatched = StoredToken {
            hash: Some(hash_token(&token_b).unwrap()),
            digest: Some(digest_token(&token_a)),
            ..stored_token(&token_a, true)
        };
        assert_eq!(
            match_digest(&token_b, std::slice::from_ref(&mismatched)),
            None
        );
        assert!(legacy_tokens(&[mismatched]).is_empty());
    }

    /// An unrelated legacy token sits first in the store: a migrated token must never be
    /// delayed by someone else's KDF.
    #[test]
    fn test_digest_pass_skips_legacy_tokens() {
        let legacy_raw = generate_token();
        let digest_raw = generate_token();
        let tokens = vec![
            legacy_token(&legacy_raw, false),
            StoredToken {
                id: "digest-id".to_string(),
                ..stored_token(&digest_raw, true)
            },
        ];
        let result = match_digest(&digest_raw, &tokens).unwrap();
        assert_eq!(result.id, "digest-id");
        assert_eq!(result.upgrade_digest, None);
    }

    #[test]
    #[serial_test::serial(tokens_file)]
    fn saved_tokens_load_back_unchanged() {
        sidecar_fs::test_runtime(async {
            let raw = generate_token();
            let tokens = vec![StoredToken {
                id: "id1".to_string(),
                label: "Test".to_string(),
                ..stored_token(&raw, true)
            }];

            save_tokens(&tokens).await.unwrap();
            let loaded = load_tokens().await.unwrap();

            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0].id, "id1");
            assert_eq!(loaded[0].label, "Test");
            assert!(loaded[0].write_access);
            assert_eq!(loaded[0].digest, Some(digest_token(&raw)));
            assert_eq!(loaded[0].hash, None);
        });
    }

    /// A file created in place is readable at the umask mode until its chmod.
    #[cfg(feature = "gated-tests")]
    #[test]
    fn save_tokens_renames_a_private_file_into_place() {
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let tokens_path = dir.path().join(".tokens");
            std::fs::write(&tokens_path, "[]").unwrap();
            std::fs::set_permissions(&tokens_path, Permissions::from_mode(0o644)).unwrap();
            let watch = crate::cc_fs::CreateWatch::new(dir.path());

            let tokens = [stored_token(&generate_token(), true)];
            save_tokens_at(&tokens_path, &tokens).await.unwrap();

            let created_names = watch.created_names();
            assert!(created_names.iter().any(|name| name == ".tokens").not());
            let mode = std::fs::metadata(&tokens_path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, cc_fs::PRIVATE_MODE);
            let contents = std::fs::read_to_string(&tokens_path).unwrap();
            let loaded: Vec<StoredToken> = serde_json::from_str(&contents).unwrap();
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0].id, tokens[0].id);
        });
    }

    #[test]
    fn test_deserialize_without_write_access_defaults_to_true() {
        let json = r#"[{
            "id": "old-id",
            "label": "Old Token",
            "hash": "$argon2id$v=19$m=19456,t=2,p=1$fake$fake",
            "created_at": "2025-01-01T00:00:00+00:00",
            "expires_at": null,
            "last_used": null
        }]"#;
        let tokens: Vec<StoredToken> = serde_json::from_str(json).unwrap();
        assert_eq!(tokens.len(), 1);
        assert!(tokens[0].write_access);
    }

    /// Tokens from a file written before 5.0.0 must route to the legacy pass instead of
    /// silently failing to validate.
    #[test]
    fn test_deserialize_without_digest_defaults_to_none() {
        let json = r#"[{
            "id": "old-id",
            "label": "Old Token",
            "hash": "$argon2id$v=19$m=19456,t=2,p=1$fake$fake",
            "created_at": "2025-01-01T00:00:00+00:00",
            "expires_at": null,
            "last_used": null,
            "write_access": false
        }]"#;
        let tokens: Vec<StoredToken> = serde_json::from_str(json).unwrap();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].digest, None);
    }

    /// The fields 5.1.x requires of each saved token.
    #[derive(Deserialize)]
    struct TokenV51 {
        hash: String,
        digest: Option<String>,
    }

    #[test]
    fn test_serialized_token_stays_readable_by_5_1() {
        let raw = generate_token();
        let json = serde_json::to_string(&[stored_token(&raw, true)]).unwrap();
        let downgraded: Vec<TokenV51> = serde_json::from_str(&json).unwrap();
        assert_eq!(downgraded.len(), 1);
        assert!(downgraded[0].hash.is_empty());
        assert_eq!(
            downgraded[0].digest.as_deref(),
            Some(digest_token(&raw).0.as_str())
        );
        let reloaded: Vec<StoredToken> = serde_json::from_str(&json).unwrap();
        assert_eq!(reloaded[0].hash, None);
    }

    #[test]
    fn test_serialized_token_writes_an_absent_hash_empty() {
        let raw = generate_token();
        let json = serde_json::to_string(&[stored_token(&raw, true)]).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value[0]["hash"].as_str(), Some(""));
        // `TokenDigest` is a newtype only in Rust: on disk it stays a plain string, so a
        // daemon that predates the type still parses the file.
        assert_eq!(
            value[0]["digest"].as_str(),
            Some(digest_token(&raw).0.as_str())
        );
    }

    /// Properties of the pre-auth token match, which runs on any Bearer value a client sends.
    // Random inputs differ per run, so these run in CI only, not in distro builds.
    #[cfg(feature = "gated-tests")]
    mod properties {
        use super::*;
        use proptest::prelude::*;

        /// A token with a digest only: the match never reads the argon2 hash, and skipping it
        /// keeps each case fast.
        fn digest_only(index: usize, raw: &str) -> StoredToken {
            StoredToken {
                id: format!("id-{index}"),
                label: String::new(),
                hash: None,
                digest: Some(digest_token(raw)),
                created_at: Local::now(),
                expires_at: None,
                last_used: None,
                write_access: index.is_multiple_of(2),
            }
        }

        proptest! {
            #![proptest_config(crate::property::config())]

            #[test]
            fn any_value_digests_to_lower_hex(raw in any::<String>()) {
                let digest = digest_token(&raw);

                prop_assert_eq!(digest.0.len(), DIGEST_HEX_LEN);
                prop_assert!(digest
                    .0
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
            }

            #[test]
            fn only_the_exact_token_matches(
                raws in prop::collection::hash_set(any::<String>(), 1..6),
                presented in any::<String>(),
            ) {
                let raws: Vec<String> = raws.into_iter().collect();
                let tokens: Vec<StoredToken> =
                    raws.iter().enumerate().map(|(i, raw)| digest_only(i, raw)).collect();

                for (index, raw) in raws.iter().enumerate() {
                    let matched = match_digest(raw, &tokens).map(|m| (m.id, m.write_access));
                    prop_assert_eq!(
                        matched,
                        Some((format!("id-{index}"), index.is_multiple_of(2)))
                    );
                }
                if raws.contains(&presented).not() {
                    prop_assert!(match_digest(&presented, &tokens).is_none());
                }
            }
        }
    }
}
