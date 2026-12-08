// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::Path;

use crate::api::CCError;
use crate::cc_fs;
use crate::cc_fs::sidecar_fs;
use anyhow::{anyhow, Result};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use log::{debug, error, info, warn};
use sha2::{Digest, Sha512};
use std::fs::Permissions;
use std::ops::Not;
use std::os::unix::fs::PermissionsExt;
use subtle::ConstantTimeEq;
use tower_sessions::cookie::Key;

use crate::paths;
pub const DEFAULT_PASS: &str = "coolAdmin";

pub async fn match_passwd(passwd: &str) -> Result<bool> {
    match_passwd_at(paths::passwd_file(), passwd).await
}

async fn match_passwd_at(passwd_path: &Path, passwd: &str) -> Result<bool> {
    let Some(stored_hash) = read_stored_hash(passwd_path).await? else {
        // Nothing stored, so only the default matches. It is public, so comparing against it
        // needs no argon2.
        return Ok(passwd.as_bytes().ct_eq(DEFAULT_PASS.as_bytes()).into());
    };
    let is_legacy = is_legacy_hash(&stored_hash);
    let is_match = verify_stored_hash(passwd, stored_hash).await;
    if is_legacy {
        if is_match {
            if let Err(err) = migrate_to_argon2(passwd_path, passwd).await {
                error!("Failed to migrate password hash to Argon2id: {err}");
            }
        }
    }
    Ok(is_match)
}

/// Whether `passwd` matches `stored_hash`, a legacy SHA-512 hash or an argon2 one.
async fn verify_stored_hash(passwd: &str, stored_hash: String) -> bool {
    if is_legacy_hash(&stored_hash) {
        let legacy_hash = hash_passwd_sha512(passwd.as_bytes());
        let input_bytes = legacy_hash.as_bytes();
        let stored_bytes = stored_hash.as_bytes();
        return input_bytes.len() == stored_bytes.len() && input_bytes.ct_eq(stored_bytes).into();
    }
    // Argon2 verify is CPU-bound (~8 ms). Run it on the sidecar's blocking pool so it does not
    // stall the sidecar's single async reactor, and so a burst of login attempts cannot
    // monopolize it. All callers already run on the sidecar runtime.
    let passwd = passwd.to_owned();
    tokio::task::spawn_blocking(move || verify_password_argon2(&passwd, &stored_hash))
        .await
        .unwrap_or_else(|err| {
            error!("Argon2 verify task failed to join: {err}");
            false
        })
}

/// Answers whether the admin password is still the default, which `/verify-session` asks on
/// every UI load. Remembers the verdict for one stored hash, so argon2 runs once per hash, not
/// per call. Every save or reset writes a fresh salt, so a changed file, the CLI's
/// `--reset-password` included, is verified again.
#[derive(Default)]
pub struct DefaultPasswdCheck {
    verdict: Option<DefaultVerdict>,
}

struct DefaultVerdict {
    stored_hash: String,
    is_default: bool,
}

impl DefaultPasswdCheck {
    /// What `match_passwd(DEFAULT_PASS)` answers, without migrating a legacy hash: the next
    /// login with the default does that.
    pub async fn is_default(&mut self, passwd_path: &Path) -> bool {
        let stored_hash = match read_stored_hash(passwd_path).await {
            Ok(Some(stored_hash)) => stored_hash,
            // Nothing stored, so the default applies.
            Ok(None) => return true,
            // Startup logs it, and each login answers with it.
            Err(err) => {
                debug!("{err}");
                return false;
            }
        };
        if let Some(verdict) = self
            .verdict
            .as_ref()
            .filter(|verdict| verdict.stored_hash == stored_hash)
        {
            return verdict.is_default;
        }
        let is_default = verify_stored_hash(DEFAULT_PASS, stored_hash.clone()).await;
        self.verdict = Some(DefaultVerdict {
            stored_hash,
            is_default,
        });
        is_default
    }
}

/// Reading a stored file resets its permissions to 0600. A bad file fails only logins, so
/// it must not stop fan control.
pub async fn check_passwd_on_startup() {
    check_passwd_on_startup_at(paths::passwd_file()).await;
}

async fn check_passwd_on_startup_at(passwd_path: &Path) {
    if let Err(err) = read_stored_hash(passwd_path).await {
        error!("{err:#}");
    }
}

/// Only an absent file means the default. Any other read error refuses logins, with a
/// `ConfigFileInvalid` the login screen shows, and keeps the file for a reset to replace.
async fn read_stored_hash(passwd_path: &Path) -> Result<Option<String>> {
    let contents = match sidecar_fs::read_txt(passwd_path).await {
        Ok(contents) => contents,
        Err(err) if crate::config_health::is_not_found(&err) => return Ok(None),
        Err(err) => {
            return Err(CCError::ConfigFileInvalid {
                msg: format!(
                    "{} cannot be read, so logins are refused. The file was left untouched: \
                    {err:#}. Reset the password with `coolercontrold --reset-password`.",
                    passwd_path.display()
                ),
            }
            .into());
        }
    };
    sidecar_fs::set_permissions(passwd_path, Permissions::from_mode(cc_fs::PRIVATE_MODE)).await?;
    Ok(Some(contents.trim().to_owned()))
}

pub async fn save_passwd(password: &str) -> Result<()> {
    save_passwd_at(paths::passwd_file(), password).await
}

/// Only `reset_passwd` replaces a file that cannot be read.
async fn save_passwd_at(passwd_path: &Path, password: &str) -> Result<()> {
    read_stored_hash(passwd_path).await?;
    write_passwd(passwd_path, password).await
}

pub async fn reset_passwd() -> Result<()> {
    write_passwd(paths::passwd_file(), DEFAULT_PASS).await?;
    clear_sessions().await;
    Ok(())
}

async fn write_passwd(passwd_path: &Path, password: &str) -> Result<()> {
    let passwd = hash_password(password).await?;
    sidecar_fs::write_private_atomic(passwd_path, passwd.into_bytes()).await
}

/// Clears all persisted session files so that old sessions authenticated with
/// the previous password are invalidated.
async fn clear_sessions() {
    clear_session_files(paths::sessions_dir()).await;
}

pub async fn clear_session_files(sessions_dir: &Path) {
    if let Ok(entries) = cc_fs::read_dir(sessions_dir) {
        for entry in entries.flatten() {
            let _ = sidecar_fs::remove_file(entry.path()).await;
        }
    }
    debug!("Cleared all persisted sessions");
}

/// Loads or generates a persistent session encryption key.
///
/// The key is stored at `/etc/coolercontrol/.session_key` as base64-encoded
/// 64 bytes. On first run, a new key is generated and saved. On subsequent
/// runs, the existing key is loaded. This ensures session cookies survive
/// daemon restarts.
///
/// A key file that cannot be used is replaced, since it holds nothing a user could repair
/// and the API cannot start without a key. Every session then has to log in again.
pub async fn load_or_generate_session_key() -> Result<Key> {
    load_or_generate_session_key_at(paths::session_key_file()).await
}

async fn load_or_generate_session_key_at(key_path: &Path) -> Result<Key> {
    if key_path.exists() {
        match read_session_key(key_path).await {
            Ok(key) => {
                debug!("Session key loaded.");
                return Ok(key);
            }
            Err(err) => warn!(
                "The session key {} is unusable and is replaced; all sessions are logged \
                out: {err}",
                key_path.display()
            ),
        }
    }
    let key = Key::generate();
    let encoded = BASE64.encode(key.master());
    // Private from its first byte, also when it replaces a key file left readable.
    sidecar_fs::write_private_atomic(key_path, encoded.into_bytes()).await?;
    debug!("Session key generated and saved.");
    Ok(key)
}

/// Fails on an unreadable file, on text that is not base64, and on a key that is too
/// short, which `Key::from` would panic on.
async fn read_session_key(key_path: &Path) -> Result<Key> {
    let encoded = sidecar_fs::read_txt(key_path).await?;
    let bytes = BASE64.decode(encoded.trim())?;
    Ok(Key::try_from(bytes.as_slice())?)
}

/// Hashes `passwd` with Argon2id off the async reactor, on the sidecar's blocking pool. Argon2 is
/// intentionally CPU-bound (~8 ms) and the sidecar runs a single async thread, so hashing inline
/// would stall the REST API/SSE. Must be awaited on the sidecar Tokio runtime (every caller is).
async fn hash_password(passwd: &str) -> Result<String> {
    let passwd = passwd.to_owned();
    tokio::task::spawn_blocking(move || hash_password_argon2(&passwd))
        .await
        .map_err(|err| anyhow!("Argon2 hash task failed to join: {err}"))?
}

/// Sync Argon2id hash. CPU-bound; prefer `hash_password` in async contexts. Used directly by tests.
fn hash_password_argon2(passwd: &str) -> Result<String> {
    let hash = Argon2::default()
        .hash_password(passwd.as_bytes())
        .map_err(|e| anyhow!("Failed to hash password: {e}"))?;
    Ok(hash.to_string())
}

/// Sync Argon2id verify; a malformed stored hash is logged and treated as a non-match. CPU-bound,
/// so `match_passwd` runs it via `spawn_blocking`.
fn verify_password_argon2(passwd: &str, stored_hash: &str) -> bool {
    match PasswordHash::new(stored_hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(passwd.as_bytes(), &parsed)
            .is_ok(),
        Err(err) => {
            error!("Failed to parse stored password hash: {err}");
            false
        }
    }
}

fn is_legacy_hash(stored: &str) -> bool {
    stored.starts_with("$argon2").not()
}

fn hash_passwd_sha512(passwd: &[u8]) -> String {
    let mut hasher = Sha512::new();
    hasher.update(passwd);
    crate::hashutil::to_lower_hex(&hasher.finalize())
}

async fn migrate_to_argon2(passwd_path: &Path, passwd: &str) -> Result<()> {
    info!("Migrating password hash from SHA-512 to Argon2id");
    write_passwd(passwd_path, passwd).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    fn test_argon2_hash_format() {
        let result = hash_password_argon2("password").unwrap();
        assert!(result.starts_with("$argon2id$"));
    }

    /// Goal: hashes stored by older daemons still verify after an argon2 upgrade.
    /// Method: a fixed hash of "password" written by argon2 0.5.3.
    #[test]
    fn verify_password_argon2_accepts_argon2_0_5_hash() {
        let stored = "$argon2id$v=19$m=19456,t=2,p=1$/welf19R5nQytNbtza9q0A\
                      $jfYZea+W6JfB07j2lyCijxWejW4Wv+1wIl9xay608xA";
        assert!(verify_password_argon2("password", stored));
        assert!(!verify_password_argon2("wrong", stored));
    }

    #[test]
    fn test_argon2_verify() {
        let hash = hash_password_argon2("password").unwrap();
        let parsed = PasswordHash::new(&hash).unwrap();
        assert!(Argon2::default()
            .verify_password(b"password", &parsed)
            .is_ok());
    }

    #[test]
    fn verify_password_argon2_matches_rejects_and_survives_garbage() {
        // Goal: the extracted sync verify accepts the right password, rejects a wrong one, and
        // treats a malformed stored hash as a non-match (not a panic), since `match_passwd` feeds it
        // whatever is on disk.
        let hash = hash_password_argon2("password").unwrap();
        assert!(verify_password_argon2("password", &hash));
        assert!(!verify_password_argon2("wrong", &hash));
        assert!(!verify_password_argon2(
            "password",
            "not-a-valid-argon2-hash"
        ));
    }

    #[test]
    fn test_argon2_wrong_password() {
        let hash = hash_password_argon2("password").unwrap();
        let parsed = PasswordHash::new(&hash).unwrap();
        assert!(Argon2::default()
            .verify_password(b"wrong", &parsed)
            .is_err());
    }

    #[test]
    fn test_argon2_different_hashes() {
        let hash1 = hash_password_argon2("password").unwrap();
        let hash2 = hash_password_argon2("password").unwrap();
        // Same password produces different hashes (different salts)
        assert_ne!(hash1, hash2);
    }

    #[test]
    fn test_argon2_empty_password() {
        let result = hash_password_argon2("").unwrap();
        assert!(result.starts_with("$argon2id$"));
    }

    #[test]
    fn test_legacy_hash_detection() {
        let legacy = "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e";
        assert!(is_legacy_hash(legacy));

        let argon2_hash = hash_password_argon2("test").unwrap();
        assert!(!is_legacy_hash(&argon2_hash));
    }

    #[test]
    fn test_legacy_sha512_hash() {
        let result = hash_passwd_sha512(b"password");
        let expected = "b109f3bbbc244eb82441917ed06d618b9008dd09b3befd1b5e07394c706a8bb980b1d7785e5976ec049b46df5f1326af5a2ea6d103fd07c95385ffab0cacbc86";
        assert_eq!(result, expected);
    }

    #[test]
    fn test_argon2_hash_and_verify_roundtrip() {
        let password = "mySecurePass123!";
        let hash = hash_password_argon2(password).unwrap();
        let parsed = PasswordHash::new(&hash).unwrap();
        assert!(Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok());
        assert!(Argon2::default()
            .verify_password(b"wrongPassword", &parsed)
            .is_err());
    }

    #[test]
    fn test_argon2_verify_after_rehash() {
        let original = "originalPass";
        let new_pass = "newPass456!";
        let original_hash = hash_password_argon2(original).unwrap();
        let new_hash = hash_password_argon2(new_pass).unwrap();

        // Original password should not match new hash
        let parsed_new = PasswordHash::new(&new_hash).unwrap();
        assert!(Argon2::default()
            .verify_password(original.as_bytes(), &parsed_new)
            .is_err());

        // New password should match new hash
        assert!(Argon2::default()
            .verify_password(new_pass.as_bytes(), &parsed_new)
            .is_ok());

        // New password should not match original hash
        let parsed_original = PasswordHash::new(&original_hash).unwrap();
        assert!(Argon2::default()
            .verify_password(new_pass.as_bytes(), &parsed_original)
            .is_err());
    }

    #[test]
    #[serial]
    fn default_check_without_a_file_is_default() {
        // Goal: with no password file the default applies, with nothing hashed or remembered.
        // Method: point the check at a path that does not exist.
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let mut check = DefaultPasswdCheck::default();
            assert!(check.is_default(&dir.path().join(".passwd")).await);
            assert!(check.verdict.is_none());
        });
    }

    #[test]
    #[serial]
    fn read_stored_hash_fails_closed_on_unreadable_file() {
        // Goal: only an absent file means the default password; a file that cannot be read
        // is an error, so login and the default check fail closed. Method: read an absent
        // path, then a file of invalid UTF-8, which every user, root included, fails to read.
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let passwd_path = dir.path().join(".passwd");
            assert!(read_stored_hash(&passwd_path).await.unwrap().is_none());

            std::fs::write(&passwd_path, [0xff, 0xfe]).unwrap();
            assert!(read_stored_hash(&passwd_path).await.is_err());
            let mut check = DefaultPasswdCheck::default();
            assert!(check.is_default(&passwd_path).await.not());
            assert!(check.verdict.is_none());
        });
    }

    /// Goal: an unreadable file refuses logins with an error naming the file and the reset,
    /// and only a reset replaces it. Method: plant invalid UTF-8, try a login and a save,
    /// then write the default as a reset does and log in with it.
    #[test]
    fn unreadable_file_refuses_logins_and_is_kept_until_reset() {
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let passwd_path = dir.path().join(".passwd");
            let unreadable = [0xff, 0xfe];
            std::fs::write(&passwd_path, unreadable).unwrap();

            let err = match_passwd_at(&passwd_path, DEFAULT_PASS)
                .await
                .expect_err("an unreadable file refuses the login");
            let Some(CCError::ConfigFileInvalid { msg }) = err.downcast_ref::<CCError>() else {
                panic!("{err:#}");
            };
            assert!(msg.contains(&passwd_path.display().to_string()), "{msg}");
            assert!(msg.contains("coolercontrold --reset-password"), "{msg}");

            let err = save_passwd_at(&passwd_path, "custom")
                .await
                .expect_err("a save keeps an unreadable file");
            assert!(matches!(
                err.downcast_ref::<CCError>(),
                Some(CCError::ConfigFileInvalid { .. })
            ));
            assert_eq!(std::fs::read(&passwd_path).unwrap(), unreadable);

            write_passwd(&passwd_path, DEFAULT_PASS).await.unwrap();
            assert!(match_passwd_at(&passwd_path, DEFAULT_PASS).await.unwrap());
        });
    }

    /// Goal: an unreadable file does not stop startup and is kept for a reset.
    /// Method: plant invalid UTF-8 and run the startup check.
    #[test]
    fn startup_check_survives_an_unreadable_file() {
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let passwd_path = dir.path().join(".passwd");
            let unreadable = [0xff, 0xfe];
            std::fs::write(&passwd_path, unreadable).unwrap();

            check_passwd_on_startup_at(&passwd_path).await;

            assert_eq!(std::fs::read(&passwd_path).unwrap(), unreadable);
        });
    }

    /// Goal: a hash never sits in a file created in place, which is readable at the umask
    /// mode until its chmod. Method: watch the directory while a hash replaces a readable
    /// file; the file must only be renamed in, private, with the new hash.
    #[cfg(feature = "gated-tests")]
    #[test]
    fn write_passwd_renames_a_private_file_into_place() {
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let passwd_path = dir.path().join(".passwd");
            std::fs::write(&passwd_path, "old").unwrap();
            std::fs::set_permissions(&passwd_path, Permissions::from_mode(0o644)).unwrap();
            let watch = cc_fs::CreateWatch::new(dir.path());

            write_passwd(&passwd_path, "custom").await.unwrap();

            let created_names = watch.created_names();
            assert!(created_names.iter().any(|name| name == ".passwd").not());
            let mode = std::fs::metadata(&passwd_path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, cc_fs::PRIVATE_MODE);
            let stored_hash = read_stored_hash(&passwd_path).await.unwrap().unwrap();
            assert!(verify_password_argon2("custom", &stored_hash));
        });
    }

    #[test]
    #[serial]
    fn default_check_verifies_each_stored_hash_once() {
        // Goal: a remembered verdict answers for the same stored hash, and a changed file is
        // verified again. Method: plant a wrong verdict for the stored hash; getting it back
        // shows the call skipped argon2. Then rewrite the file as a save or reset would.
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let passwd_path = dir.path().join(".passwd");
            let custom_hash = hash_password_argon2("custom").unwrap();
            std::fs::write(&passwd_path, &custom_hash).unwrap();
            let mut check = DefaultPasswdCheck::default();
            assert!(check.is_default(&passwd_path).await.not());

            check.verdict = Some(DefaultVerdict {
                stored_hash: custom_hash,
                is_default: true,
            });
            assert!(check.is_default(&passwd_path).await);

            std::fs::write(&passwd_path, hash_password_argon2("custom").unwrap()).unwrap();
            assert!(check.is_default(&passwd_path).await.not());
            std::fs::write(&passwd_path, hash_password_argon2(DEFAULT_PASS).unwrap()).unwrap();
            assert!(check.is_default(&passwd_path).await);
        });
    }

    #[test]
    #[serial]
    fn default_check_matches_a_legacy_hash_without_migrating() {
        // Goal: a legacy SHA-512 hash of the default is recognized and left as stored, since
        // the next login with the default migrates it. Method: check it, then compare the file.
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let passwd_path = dir.path().join(".passwd");
            let legacy_hash = hash_passwd_sha512(DEFAULT_PASS.as_bytes());
            std::fs::write(&passwd_path, &legacy_hash).unwrap();
            let mut check = DefaultPasswdCheck::default();
            assert!(check.is_default(&passwd_path).await);
            assert_eq!(std::fs::read_to_string(&passwd_path).unwrap(), legacy_hash);
        });
    }

    #[test]
    fn test_default_password_is_not_empty() {
        assert!(!DEFAULT_PASS.is_empty());
    }

    #[test]
    fn test_session_key_generate_produces_valid_key() {
        let key = Key::generate();
        assert_eq!(key.master().len(), 64);
    }

    #[test]
    fn test_session_key_roundtrip() {
        let key = Key::generate();
        let encoded = BASE64.encode(key.master());
        let decoded = BASE64.decode(encoded.trim()).unwrap();
        let restored = Key::from(&decoded);
        assert_eq!(key.master(), restored.master());
    }

    #[test]
    #[serial]
    fn test_clear_session_files_removes_all() {
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let sessions_dir = dir.path().join("sessions");
            std::fs::create_dir_all(&sessions_dir).unwrap();

            // Create some fake session files
            std::fs::write(sessions_dir.join("session1"), "data1").unwrap();
            std::fs::write(sessions_dir.join("session2"), "data2").unwrap();
            assert_eq!(std::fs::read_dir(&sessions_dir).unwrap().count(), 2);

            clear_session_files(&sessions_dir).await;

            assert_eq!(std::fs::read_dir(&sessions_dir).unwrap().count(), 0);
        });
    }

    #[test]
    #[serial]
    fn test_clear_session_files_handles_missing_dir() {
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let sessions_dir = dir.path().join("nonexistent");
            // Should not panic when directory doesn't exist
            clear_session_files(&sessions_dir).await;
        });
    }

    /// Goal: a session key file that cannot be used never stops the API: it is replaced by
    /// a fresh key that then loads again. Method: load junk text, a key that is too short,
    /// and invalid UTF-8, each in a readable file, and check each call returns a key the
    /// next call reads back, in a private file.
    #[test]
    fn unusable_session_key_is_replaced() {
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let key_path = dir.path().join(".session_key");
            let short_key = BASE64.encode([7_u8; 16]);
            let unusable: [&[u8]; 3] = [b"not base64 !!", short_key.as_bytes(), &[0xff, 0xfe]];
            for contents in unusable {
                std::fs::write(&key_path, contents).unwrap();
                std::fs::set_permissions(&key_path, Permissions::from_mode(0o644)).unwrap();

                let key = load_or_generate_session_key_at(&key_path).await.unwrap();

                let mode = std::fs::metadata(&key_path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, cc_fs::PRIVATE_MODE);

                let reloaded = load_or_generate_session_key_at(&key_path).await.unwrap();
                assert_eq!(key.master(), reloaded.master());
                assert_ne!(std::fs::read(&key_path).unwrap(), contents);
            }
        });
    }

    /// Goal: a usable key is loaded as it is and the file is left alone. Method: write a
    /// generated key, load it, and compare the key and the file.
    #[test]
    fn usable_session_key_is_kept() {
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let key_path = dir.path().join(".session_key");
            let key = Key::generate();
            let encoded = BASE64.encode(key.master());
            std::fs::write(&key_path, &encoded).unwrap();

            let loaded = load_or_generate_session_key_at(&key_path).await.unwrap();

            assert_eq!(loaded.master(), key.master());
            assert_eq!(std::fs::read_to_string(&key_path).unwrap(), encoded);
        });
    }

    #[test]
    #[serial]
    fn test_load_or_generate_session_key_creates_file() {
        sidecar_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let key_path = dir.path().join(".session_key");

            // Simulate by writing a key manually, then reading
            let key = Key::generate();
            let encoded = BASE64.encode(key.master());
            sidecar_fs::write_string(&key_path, encoded).await.unwrap();

            let loaded_encoded = sidecar_fs::read_txt(&key_path).await.unwrap();
            let bytes = BASE64.decode(loaded_encoded.trim()).unwrap();
            let loaded_key = Key::from(&bytes);
            assert_eq!(key.master(), loaded_key.master());
        });
    }
}
