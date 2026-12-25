use anyhow::Result;
use obscura_core::{Browser, Page};
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use zeroize::{Zeroize, Zeroizing};

/// Per-gateway throttle for successful session snapshot writes.
#[derive(Clone, Default)]
pub struct SessionWriteTracker {
    last_successful_write: Arc<Mutex<HashMap<String, Instant>>>,
}
impl SessionWriteTracker {
    fn is_rate_limited(&self, provider: &str, now: Instant) -> bool {
        self.last_successful_write
            .lock()
            .ok()
            .and_then(|writes| writes.get(provider).copied())
            .is_some_and(|last| now.duration_since(last) < SESSION_WRITE_INTERVAL)
    }
    fn record_success(&self, provider: &str) {
        if let Ok(mut writes) = self.last_successful_write.lock() {
            writes.insert(provider.to_owned(), Instant::now());
        }
    }
}
const SESSION_WRITE_INTERVAL: Duration = Duration::from_secs(60);

/// Exact durability result of a post-send snapshot check. A changed snapshot
/// skipped by the write throttle is not on disk and is not a successful save.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSaveOutcome {
    Unchanged,
    DeferredRateLimited,
    Persisted,
}

/// Decide whether a snapshot requires no immediate disk write. Throttling a
/// missing prior snapshot would silently leave zero durable credentials even
/// though the caller observed an Ok result. Never suppress that first write.
fn nonpersisted_session_save_outcome(
    previous_hash: Option<&str>,
    current_hash: &str,
    rate_limited: bool,
) -> Option<SessionSaveOutcome> {
    if previous_hash == Some(current_hash) {
        Some(SessionSaveOutcome::Unchanged)
    } else if previous_hash.is_some() && rate_limited {
        Some(SessionSaveOutcome::DeferredRateLimited)
    } else {
        None
    }
}

#[derive(Serialize, Deserialize)]
pub struct SessionFile {
    pub local_storage: std::collections::HashMap<String, String>,
    pub cookies: Vec<Cookie>,
    pub ts: String,
}

fn zeroize_session_file_fields(session: &mut SessionFile) {
    for (mut key, mut value) in session.local_storage.drain() {
        key.zeroize();
        value.zeroize();
    }
    session.ts.zeroize();
}

impl Drop for SessionFile {
    fn drop(&mut self) {
        zeroize_session_file_fields(self);
        // Cookie::drop zeroizes each reusable credential value.
    }
}

#[cfg(test)]
mod vault_key_file_tests {
    use super::*;
    use std::io::Write;

    fn write_key(path: &Path) {
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn vault_key_file_accepts_private_file_and_rejects_permissive_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-key-file-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("vault.key");
        write_key(&path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_vault_key_file(&path).is_ok());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_vault_key_file(&path).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn vault_key_file_rejects_changed_inode_and_permissions_before_read() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-key-file-swap-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("checked.key");
        let original = root.join("original.key");
        write_key(&path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let inspected = std::fs::symlink_metadata(&path).unwrap();
        let good = open_vault_key_file_no_follow(&path).unwrap();
        checked_vault_key_file_identity(&inspected, &good.metadata().unwrap()).unwrap();

        // Same-size replacement must fail even with identical content/mode.
        std::fs::rename(&path, &original).unwrap();
        write_key(&path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let replacement = open_vault_key_file_no_follow(&path).unwrap();
        assert_eq!(
            checked_vault_key_file_identity(&inspected, &replacement.metadata().unwrap())
                .unwrap_err()
                .to_string(),
            "CHAT_GATEWAY_VAULT_KEY_FILE changed during validation"
        );

        // A permission change between check and open must be verified from
        // the *opened* descriptor rather than the stale pathname metadata.
        let fresh = std::fs::symlink_metadata(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let permissive = open_vault_key_file_no_follow(&path).unwrap();
        assert_eq!(
            checked_vault_key_file_identity(&fresh, &permissive.metadata().unwrap())
                .unwrap_err()
                .to_string(),
            "CHAT_GATEWAY_VAULT_KEY_FILE must not be accessible by group or other users"
        );
        assert!(read_vault_key_file(&path).is_err());

        // Preserve the original precheck semantics too: a file that was
        // group-readable at inspection cannot be accepted by chmod'ing it
        // private just before open.
        let inspected_permissive = std::fs::symlink_metadata(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let later_private = open_vault_key_file_no_follow(&path).unwrap();
        assert_eq!(
            checked_vault_key_file_identity(
                &inspected_permissive,
                &later_private.metadata().unwrap(),
            )
            .unwrap_err()
            .to_string(),
            "CHAT_GATEWAY_VAULT_KEY_FILE must not be accessible by group or other users"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn vault_key_file_nofollow_and_nonblock_deny_fifo_or_symlink_swap() {
        use std::ffi::CString;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-key-file-nonblock-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("checked.key");
        let original = root.join("original.key");
        write_key(&path);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let inspected = std::fs::symlink_metadata(&path).unwrap();
        std::fs::rename(&path, &original).unwrap();

        // SAFETY: CString retains a valid NUL-terminated path pointer for
        // the duration of mkfifo. The unique test directory is private.
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let opened = open_vault_key_file_no_follow(&path).unwrap();
        assert_eq!(
            checked_vault_key_file_identity(&inspected, &opened.metadata().unwrap())
                .unwrap_err()
                .to_string(),
            "CHAT_GATEWAY_VAULT_KEY_FILE must be a bounded regular file"
        );
        std::fs::remove_file(&path).unwrap();
        // A symlink pointing to the *same* previous inode must still fail
        // O_NOFOLLOW even if a dev/inode equality check would allow it.
        symlink(&original, &path).unwrap();
        assert!(open_vault_key_file_no_follow(&path).is_err());
        assert!(read_vault_key_file(&path).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn vault_key_file_bounded_read_and_utf8_error_never_include_secret() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-key-file-bound-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("bounded.key");
        std::fs::write(&path, vec![b'1'; MAX_VAULT_KEY_FILE_BYTES as usize + 1]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let oversize = match read_vault_key_file(&path) {
            Ok(_) => panic!("oversized key must be rejected"),
            Err(error) => error.to_string(),
        };
        assert_eq!(
            oversize,
            "CHAT_GATEWAY_VAULT_KEY_FILE must be a bounded regular file"
        );
        std::fs::write(&path, vec![0xff; 64]).unwrap();
        let malformed = match read_vault_key_file(&path) {
            Ok(_) => panic!("malformed key must be rejected"),
            Err(error) => error.to_string(),
        };
        assert_eq!(malformed, "CHAT_GATEWAY_VAULT_KEY_FILE is not UTF-8");
        assert!(!oversize.contains("bounded.key"));
        assert!(!malformed.contains("bounded.key"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn vault_key_file_rejects_symlinks() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-key-link-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let real = root.join("real.key");
        write_key(&real);
        let link = root.join("link.key");
        symlink(&real, &link).unwrap();
        assert!(read_vault_key_file(&link).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod session_zeroization_tests {
    use super::*;

    #[test]
    fn session_drop_zeroizes_local_storage_keys_values_and_timestamp() {
        let mut session = SessionFile {
            local_storage: HashMap::from([(
                "access_token".to_owned(),
                "sensitive-value".to_owned(),
            )]),
            cookies: Vec::new(),
            ts: "sensitive-timestamp".to_owned(),
        };

        zeroize_session_file_fields(&mut session);

        assert!(session.local_storage.is_empty());
        assert!(session.ts.is_empty());
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(try_from = "CookieWire")]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
}

// Preserve the existing serialized Cookie representation, including legacy
// records with unrelated extra fields. Only the Chrome partition scope is
// unrepresentable in the pinned Obscura jar: reject it before vault persistence
// rather than silently accepting it as an unpartitioned bearer credential.
// IgnoredAny discards the top-level site without allocating or logging it.
#[derive(Deserialize)]
struct CookieWire {
    name: String,
    value: String,
    domain: String,
    path: String,
    secure: bool,
    http_only: bool,
    #[serde(default)]
    expires: Option<f64>,
    #[serde(default)]
    same_site: Option<String>,
    #[serde(default, alias = "partitionKey")]
    partition_key: Option<serde::de::IgnoredAny>,
}

impl TryFrom<CookieWire> for Cookie {
    type Error = &'static str;

    fn try_from(mut wire: CookieWire) -> std::result::Result<Self, Self::Error> {
        if wire.partition_key.is_some() {
            wire.name.zeroize();
            wire.value.zeroize();
            wire.domain.zeroize();
            wire.path.zeroize();
            if let Some(same_site) = wire.same_site.as_mut() {
                same_site.zeroize();
            }
            return Err("unsupported provider cookie partition scope");
        }
        Ok(Self {
            name: wire.name,
            value: wire.value,
            domain: wire.domain,
            path: wire.path,
            secure: wire.secure,
            http_only: wire.http_only,
            expires: wire.expires,
            same_site: wire.same_site,
        })
    }
}

impl Drop for Cookie {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}
impl Cookie {
    fn validate_browser_metadata(&self) -> Result<()> {
        if self.expires.is_some_and(|e| !e.is_finite() || e < -1.0) {
            anyhow::bail!("invalid cookie expiry");
        }
        if self
            .same_site
            .as_deref()
            .is_some_and(|s| !matches!(s, "Strict" | "Lax" | "None"))
        {
            anyhow::bail!("invalid cookie SameSite");
        }
        if self.same_site.as_deref() == Some("None") && !self.secure {
            anyhow::bail!("SameSite=None requires a secure cookie");
        }
        Ok(())
    }
}

#[cfg(test)]
mod browser_cookie_metadata_tests {
    use super::*;
    #[test]
    fn legacy_cookie_and_browser_attributes_roundtrip_without_forced_lax() {
        let mut cookie: Cookie = serde_json::from_value(serde_json::json!({
            "name":"fixture","value":"dummy","domain":"chatgpt.com","path":"/",
            "secure":true,"http_only":true
        }))
        .unwrap();
        assert!(cookie.expires.is_none());
        assert!(cookie.same_site.is_none());
        assert!(serde_json::to_value(&cookie)
            .unwrap()
            .get("expires")
            .is_none());
        cookie.expires = Some(2000000000.0);
        cookie.same_site = Some("Strict".into());
        cookie.validate_browser_metadata().unwrap();
        let roundtrip: Cookie =
            serde_json::from_value(serde_json::to_value(&cookie).unwrap()).unwrap();
        assert_eq!(roundtrip.expires, cookie.expires);
        assert_eq!(roundtrip.same_site, cookie.same_site);
        cookie.same_site = Some("unexpected".into());
        assert!(cookie.validate_browser_metadata().is_err());
        cookie.same_site = Some("None".into());
        cookie.secure = false;
        assert!(cookie.validate_browser_metadata().is_err());
    }
}

#[cfg(test)]
mod cookie_partition_rejection_tests {
    use super::*;

    fn fixture() -> serde_json::Value {
        serde_json::json!({
            "name": "synthetic",
            "value": "private-fixture-bearer",
            "domain": ".chatgpt.com",
            "path": "/",
            "secure": true,
            "http_only": true,
            "expires": 2000000000.0,
            "same_site": "Strict"
        })
    }

    #[test]
    fn both_partition_key_spellings_reject_without_reflecting_sensitive_scope() {
        for field in ["partitionKey", "partition_key"] {
            for metadata in [
                serde_json::json!({"topLevelSite":"https://private.example"}),
                serde_json::json!({"topLevelSite":"https://chatgpt.com","hasCrossSiteAncestor":true}),
                serde_json::json!({}),
                serde_json::json!("forged"),
                serde_json::json!(0),
            ] {
                let mut cookie = fixture();
                cookie[field] = metadata;
                let error = serde_json::from_value::<Cookie>(cookie).err().unwrap();
                assert_eq!(
                    error.to_string(),
                    "unsupported provider cookie partition scope"
                );
                for secret in ["private-fixture-bearer", "private.example", ".chatgpt.com"] {
                    assert!(!error.to_string().contains(secret));
                }
            }
        }
    }

    #[test]
    fn whole_relay_snapshot_rejects_partitioned_cookie_before_import() {
        let mut cookie = fixture();
        cookie["partitionKey"] = serde_json::json!({"topLevelSite":"https://private.example"});
        let value = serde_json::json!({
            "cookies": [cookie],
            "local_storage": {},
            "ts": "synthetic"
        });
        let error = serde_json::from_value::<SessionFile>(value).err().unwrap();
        assert_eq!(
            error.to_string(),
            "unsupported provider cookie partition scope"
        );
    }

    #[test]
    fn legacy_unpartitioned_cookies_keep_fidelity_and_canonical_wire_shape() {
        let mut cookie = fixture();
        cookie["partitionKey"] = serde_json::Value::Null;
        cookie["legacy_unrelated_flag"] = serde_json::json!("allowed");
        let parsed: Cookie = serde_json::from_value(cookie).unwrap();
        assert_eq!(parsed.expires, Some(2000000000.0));
        assert_eq!(parsed.same_site.as_deref(), Some("Strict"));
        let serialized = serde_json::to_value(&parsed).unwrap();
        assert!(serialized.get("partitionKey").is_none());
        assert!(serialized.get("partition_key").is_none());
        assert!(serialized.get("legacy_unrelated_flag").is_none());
        assert_eq!(
            serialized.get("value").and_then(|v| v.as_str()),
            Some("private-fixture-bearer")
        );
        let legacy: Cookie = serde_json::from_value(fixture()).unwrap();
        assert_eq!(serialized, serde_json::to_value(legacy).unwrap());
    }
}

impl From<obscura_core::Cookie> for Cookie {
    fn from(c: obscura_core::Cookie) -> Self {
        Self {
            name: c.name,
            value: c.value,
            domain: c.domain,
            path: c.path,
            secure: c.secure,
            http_only: c.http_only,
            expires: None,
            same_site: None,
        }
    }
}

pub fn session_path(provider: &str) -> Result<String> {
    // Provider IDs become filesystem path components. Keep the accepted set
    // aligned with the provider registry; never interpolate arbitrary config
    // or request strings into a path.
    const PROVIDERS: &[&str] = &[
        "qwen",
        "metaai",
        "claude",
        "chatgpt",
        "gemini",
        "grok",
        "mistral",
        "perplexity",
        "manus",
        "lumo",
    ];
    if !PROVIDERS.contains(&provider) {
        anyhow::bail!("unsupported provider identifier for session storage");
    }
    Ok(format!("sessions/{}.json", provider))
}

#[cfg(test)]
mod session_path_tests {
    use super::*;

    #[test]
    fn only_registered_provider_names_become_paths() {
        assert_eq!(session_path("chatgpt").unwrap(), "sessions/chatgpt.json");
        assert_eq!(session_path("manus").unwrap(), "sessions/manus.json");
        assert!(session_path("../manus").is_err());
        assert_eq!(
            session_path("perplexity").unwrap(),
            "sessions/perplexity.json"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_directory_is_hardened_to_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!(
            "chat-gateway-session-permissions-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        ensure_private_session_dir(&path).await.unwrap();

        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn rejects_path_traversal_and_unregistered_names() {
        assert!(session_path("../outside").is_err());
        assert!(session_path("chatgpt/../../outside").is_err());
        assert!(session_path("CHATGPT").is_err());
        assert!(session_path("").is_err());
    }
}

/// Storage abstraction for provider authentication state. The file store is
/// still the default; the encrypted vault can implement this seam without
/// changing browser warm-up or login call sites.
#[async_trait::async_trait(?Send)]
pub trait SessionStore {
    fn load(&self, provider: &str) -> Result<Option<SessionFile>>;
    async fn save_if_changed(
        &self,
        browser: &Browser,
        page: &Page,
        provider: &str,
        tracker: &SessionWriteTracker,
    ) -> Result<SessionSaveOutcome>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FileSessionStore;

#[async_trait::async_trait(?Send)]
impl SessionStore for FileSessionStore {
    fn load(&self, provider: &str) -> Result<Option<SessionFile>> {
        let path = session_path(provider)?;
        load_session_file_from_path(Path::new(&path))
    }

    async fn save_if_changed(
        &self,
        browser: &Browser,
        page: &Page,
        provider: &str,
        tracker: &SessionWriteTracker,
    ) -> Result<SessionSaveOutcome> {
        save_session_if_changed_file(browser, page, provider, tracker).await
    }
}

/// Encrypted on-disk session storage. Select it at runtime with
/// CHAT_GATEWAY_SESSION_STORE=vault and provide a 32-byte hex key through
/// CHAT_GATEWAY_VAULT_KEY or a private CHAT_GATEWAY_VAULT_KEY_FILE. Missing
/// or invalid keys fail closed.
#[derive(Debug, Clone, Copy, Default)]
pub struct VaultSessionStore;

#[async_trait::async_trait(?Send)]
impl SessionStore for VaultSessionStore {
    fn load(&self, provider: &str) -> Result<Option<SessionFile>> {
        let key = vault_key_from_env()?;
        let vault_path = session_vault_path(provider)?;
        let legacy_path = session_path(provider)?;
        load_vault_session_from_paths(
            provider,
            Path::new(&vault_path),
            Path::new(&legacy_path),
            &key,
        )
    }

    async fn save_if_changed(
        &self,
        browser: &Browser,
        page: &Page,
        provider: &str,
        tracker: &SessionWriteTracker,
    ) -> Result<SessionSaveOutcome> {
        let file = capture_session(browser, page, provider).await?;
        self.save_file_if_changed(file, provider, tracker).await
    }
}

/// Obscura's cookie snapshot exposes value, scope and flags but not
/// Chrome's expirationDate / SameSite metadata. If an unchanged cookie was
/// imported by the browser relay, retain its validated policy metadata when
/// a warm-page save refreshes the encrypted vault. Never copy attributes
/// across different values, domains, paths or security flags.
fn preserve_verified_cookie_metadata(captured: &mut SessionFile, previous: &SessionFile) {
    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    for cookie in &mut captured.cookies {
        if cookie.expires.is_some() && cookie.same_site.is_some() {
            continue;
        }
        if let Some(prior) = previous.cookies.iter().find(|prior| {
            prior.name == cookie.name
                && prior.value == cookie.value
                && prior.domain == cookie.domain
                && prior.path == cookie.path
                && prior.secure == cookie.secure
                && prior.http_only == cookie.http_only
                && prior.validate_browser_metadata().is_ok()
                && !prior
                    .expires
                    .is_some_and(|expiry| expiry >= 0.0 && expiry <= now_epoch)
        }) {
            // A partial browser snapshot may know one policy field but not
            // the other. Never replace a directly observed attribute.
            if cookie.expires.is_none() {
                cookie.expires = prior.expires;
            }
            if cookie.same_site.is_none() {
                cookie.same_site.clone_from(&prior.same_site);
            }
        }
    }
}

/// Explicit login saves also come from Obscura, which cannot export
/// SameSite or cookie expiry. Keep validated prior relay attributes for cookies
/// that have exactly the same value and scope, just like post-send saves.
/// An unreadable or old-key vault must never prevent an explicit fresh login.
fn preserve_cookie_metadata_from_existing_vault(
    file: &mut SessionFile,
    provider: &str,
    key: &[u8; 32],
    destination: &Path,
) {
    if let Ok(encrypted) = std::fs::read(destination) {
        let encrypted = Zeroizing::new(encrypted);
        if let Ok(previous) = decrypt_session_snapshot(&encrypted, provider, key) {
            preserve_verified_cookie_metadata(file, &previous);
        }
    }
}

impl VaultSessionStore {
    async fn save_session(
        &self,
        browser: &Browser,
        page: &Page,
        provider: &str,
        tracker: &SessionWriteTracker,
    ) -> Result<()> {
        let mut file = capture_session(browser, page, provider).await?;
        let key = vault_key_from_env()?;
        let destination = session_vault_path(provider)?;
        preserve_cookie_metadata_from_existing_vault(
            &mut file,
            provider,
            &key,
            Path::new(&destination),
        );
        ensure_private_session_dir(Path::new("sessions")).await?;
        let encrypted = encrypt_session_snapshot(&file, provider, &key)?;
        write_session_file_atomically(Path::new(&destination), &encrypted)?;
        remove_legacy_session_snapshot(provider)?;
        tracker.record_success(provider);
        tracing::info!(
            provider,
            cookies = file.cookies.len(),
            "encrypted session saved"
        );
        Ok(())
    }

    async fn save_file_if_changed(
        &self,
        mut file: SessionFile,
        provider: &str,
        tracker: &SessionWriteTracker,
    ) -> Result<SessionSaveOutcome> {
        let key = vault_key_from_env()?;
        let destination = session_vault_path(provider)?;
        let previous = match std::fs::read(&destination) {
            Ok(bytes) => Some(decrypt_session_snapshot(&bytes, provider, &key)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(previous) = previous.as_ref() {
            preserve_verified_cookie_metadata(&mut file, previous);
        }
        let current_hash = session_state_hash(&file)?;
        let previous_hash = previous.as_ref().map(session_state_hash).transpose()?;
        if let Some(previous) = previous
            .as_ref()
            .filter(|_| previous_hash.as_deref() != Some(current_hash.as_str()))
        {
            // Counts only, never names or values (#2196).
            let change = cookie_change_summary(previous, &file);
            tracing::info!(
                provider,
                value_changed = change.value_changed,
                expiry_only = change.expiry_only,
                other_metadata = change.other_metadata,
                added = change.added,
                removed = change.removed,
                local_storage_changed = previous.local_storage != file.local_storage,
                "relay session snapshot changed (counts only)"
            );
        }

        if let Some(outcome) = nonpersisted_session_save_outcome(
            previous_hash.as_deref(),
            &current_hash,
            tracker.is_rate_limited(provider, Instant::now()),
        ) {
            match outcome {
                SessionSaveOutcome::Unchanged => remove_legacy_session_snapshot(provider)?,
                SessionSaveOutcome::DeferredRateLimited => {
                    tracing::debug!(
                        provider,
                        "encrypted session changed but snapshot write is rate-limited"
                    );
                }
                SessionSaveOutcome::Persisted => {
                    unreachable!("a skipped write cannot be persisted")
                }
            }
            return Ok(outcome);
        }
        ensure_private_session_dir(Path::new("sessions")).await?;
        let encrypted = encrypt_session_snapshot(&file, provider, &key)?;
        write_session_file_atomically(Path::new(&destination), &encrypted)?;
        // Do not leave a plaintext copy behind once encrypted persistence works.
        remove_legacy_session_snapshot(provider)?;
        tracker.record_success(provider);
        tracing::info!(
            provider,
            cookies = file.cookies.len(),
            "encrypted session saved"
        );
        Ok(SessionSaveOutcome::Persisted)
    }
}

#[cfg(test)]
mod session_save_outcome_tests {
    use super::*;

    #[test]
    fn only_existing_changed_snapshots_can_be_deferred_by_throttle() {
        use SessionSaveOutcome::{DeferredRateLimited, Unchanged};
        assert_eq!(
            nonpersisted_session_save_outcome(Some("same"), "same", true),
            Some(Unchanged)
        );
        assert_eq!(
            nonpersisted_session_save_outcome(Some("same"), "same", false),
            Some(Unchanged)
        );
        assert_eq!(
            nonpersisted_session_save_outcome(Some("old"), "rotated", true),
            Some(DeferredRateLimited)
        );
        assert_eq!(
            nonpersisted_session_save_outcome(Some("old"), "rotated", false),
            None
        );
        assert_eq!(
            nonpersisted_session_save_outcome(None, "first-snapshot", true),
            None,
            "a missing session must still be persisted while the tracker is rate limited"
        );
        assert_eq!(
            nonpersisted_session_save_outcome(None, "first-snapshot", false),
            None
        );
    }

    #[test]
    fn corrupt_existing_file_is_not_a_missing_snapshot() {
        let path = std::env::temp_dir().join(format!(
            "chat-gateway-existing-snapshot-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, b"{ invalid session fixture").unwrap();
        assert!(
            load_session_file_from_path(&path).is_err(),
            "malformed owner state must not authorize a first-save overwrite"
        );
        std::fs::remove_file(&path).unwrap();
    }
}

#[cfg(test)]
mod preserve_cookie_metadata_tests {
    use super::*;

    fn cookie() -> Cookie {
        Cookie {
            name: "fixture".into(),
            value: "synthetic".into(),
            domain: ".google.com".into(),
            path: "/".into(),
            secure: true,
            http_only: true,
            expires: Some(2_000_000_000.0),
            same_site: Some("Strict".into()),
        }
    }

    fn snapshot(cookie: Cookie) -> SessionFile {
        SessionFile {
            local_storage: HashMap::new(),
            cookies: vec![cookie],
            ts: "fixture".into(),
        }
    }

    #[test]
    fn warm_capture_preserves_verified_cookie_expiry_and_same_site_only_if_identity_matches() {
        let previous = snapshot(cookie());
        let mut captured = cookie();
        captured.expires = None;
        captured.same_site = None;
        let mut identical = snapshot(captured.clone());
        preserve_verified_cookie_metadata(&mut identical, &previous);
        assert_eq!(identical.cookies[0].expires, previous.cookies[0].expires);
        assert_eq!(
            identical.cookies[0].same_site,
            previous.cookies[0].same_site
        );
        assert_eq!(
            session_state_hash(&identical).unwrap(),
            session_state_hash(&previous).unwrap()
        );

        for changed in [
            {
                let mut c = captured.clone();
                c.value = "rotated".into();
                c
            },
            {
                let mut c = captured.clone();
                c.domain = "google.com".into();
                c
            },
            {
                let mut c = captured.clone();
                c.path = "/other".into();
                c
            },
            {
                let mut c = captured.clone();
                c.http_only = false;
                c
            },
        ] {
            let mut snapshot = snapshot(changed);
            preserve_verified_cookie_metadata(&mut snapshot, &previous);
            assert!(snapshot.cookies[0].expires.is_none());
            assert!(snapshot.cookies[0].same_site.is_none());
        }
    }

    #[test]
    fn expired_or_invalid_old_metadata_is_not_carried_to_new_capture() {
        let mut previous_cookie = cookie();
        previous_cookie.expires = Some(1_000_000_000.0);
        let mut captured_cookie = cookie();
        captured_cookie.expires = None;
        captured_cookie.same_site = None;
        let mut captured = snapshot(captured_cookie.clone());
        preserve_verified_cookie_metadata(&mut captured, &snapshot(previous_cookie));
        assert!(captured.cookies[0].expires.is_none());
        assert!(captured.cookies[0].same_site.is_none());

        let mut invalid = cookie();
        invalid.same_site = Some("Unknown".into());
        let mut captured = snapshot(captured_cookie);
        preserve_verified_cookie_metadata(&mut captured, &snapshot(invalid));
        assert!(captured.cookies[0].same_site.is_none());
    }
}

#[cfg(test)]
mod explicit_save_cookie_metadata_tests {
    use super::*;

    #[test]
    fn explicit_login_save_preserves_same_session_attributes_but_not_rotated_cookies() {
        let dir = std::env::temp_dir().join(format!(
            "chat-gateway-explicit-save-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&dir).unwrap();
        let destination = dir.join("gemini.vault");
        let key = [13_u8; 32];
        let saved_cookie = Cookie {
            name: "synthetic".into(),
            value: "original".into(),
            domain: ".google.com".into(),
            path: "/".into(),
            secure: true,
            http_only: true,
            expires: Some(2_000_000_000.0),
            same_site: Some("Strict".into()),
        };
        let previous = SessionFile {
            local_storage: HashMap::new(),
            cookies: vec![saved_cookie.clone()],
            ts: "before".into(),
        };
        let encrypted = encrypt_session_snapshot(&previous, "gemini", &key).unwrap();
        std::fs::write(&destination, &encrypted).unwrap();

        let mut captured = SessionFile {
            local_storage: HashMap::new(),
            cookies: vec![saved_cookie.clone()],
            ts: "captured".into(),
        };
        captured.cookies[0].expires = None;
        captured.cookies[0].same_site = None;
        preserve_cookie_metadata_from_existing_vault(&mut captured, "gemini", &key, &destination);
        assert_eq!(captured.cookies[0].expires, saved_cookie.expires);
        assert_eq!(captured.cookies[0].same_site, saved_cookie.same_site);

        captured.cookies[0].value = "rotated".into();
        captured.cookies[0].expires = None;
        captured.cookies[0].same_site = None;
        preserve_cookie_metadata_from_existing_vault(&mut captured, "gemini", &key, &destination);
        assert_eq!(captured.cookies[0].expires, None);
        assert_eq!(captured.cookies[0].same_site, None);

        std::fs::write(&destination, b"corrupted-encrypted-vault").unwrap();
        preserve_cookie_metadata_from_existing_vault(&mut captured, "gemini", &key, &destination);
        assert_eq!(captured.cookies[0].expires, None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod partial_cookie_policy_preservation_tests {
    use super::*;

    fn fixture(cookie: Cookie) -> SessionFile {
        SessionFile {
            local_storage: HashMap::new(),
            cookies: vec![cookie],
            ts: "synthetic-only".into(),
        }
    }

    fn cookie() -> Cookie {
        Cookie {
            name: "fixture".into(),
            value: "synthetic-only".into(),
            domain: ".google.com".into(),
            path: "/".into(),
            secure: true,
            http_only: true,
            expires: Some(2_000_000_000.0),
            same_site: Some("Strict".into()),
        }
    }

    #[test]
    fn copies_only_missing_fields_for_the_same_valid_cookie() {
        let prior = fixture(cookie());

        let mut expiry_present = cookie();
        expiry_present.expires = Some(2_100_000_000.0);
        expiry_present.same_site = None;
        let mut captured = fixture(expiry_present);
        preserve_verified_cookie_metadata(&mut captured, &prior);
        assert_eq!(captured.cookies[0].expires, Some(2_100_000_000.0));
        assert_eq!(captured.cookies[0].same_site.as_deref(), Some("Strict"));

        let mut policy_present = cookie();
        policy_present.expires = None;
        policy_present.same_site = Some("Lax".into());
        let mut captured = fixture(policy_present);
        preserve_verified_cookie_metadata(&mut captured, &prior);
        assert_eq!(captured.cookies[0].expires, Some(2_000_000_000.0));
        assert_eq!(captured.cookies[0].same_site.as_deref(), Some("Lax"));
    }

    #[test]
    fn rotated_or_expired_cookie_never_inherits_stale_policy() {
        let original = fixture(cookie());
        let mut rotated = cookie();
        rotated.value = "synthetic-rotated".into();
        rotated.expires = None;
        rotated.same_site = None;
        let mut captured = fixture(rotated);
        preserve_verified_cookie_metadata(&mut captured, &original);
        assert_eq!(captured.cookies[0].expires, None);
        assert_eq!(captured.cookies[0].same_site, None);

        let mut expired = cookie();
        expired.expires = Some(1_000_000_000.0);
        let prior = fixture(expired);
        let mut captured = fixture(cookie());
        captured.cookies[0].expires = None;
        captured.cookies[0].same_site = None;
        preserve_verified_cookie_metadata(&mut captured, &prior);
        assert_eq!(captured.cookies[0].expires, None);
        assert_eq!(captured.cookies[0].same_site, None);
    }
}

#[cfg(test)]
mod relay_import_noop_tests {
    use super::*;

    fn storage_file(entries: &[(&str, &str)]) -> SessionFile {
        SessionFile {
            cookies: Vec::new(),
            local_storage: entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ts: "fixture".into(),
        }
    }

    #[test]
    fn lumo_imports_only_proton_session_slots_and_its_own_cookies() {
        assert!(relay_local_storage_allowlist("lumo").contains(&"ps-1"));
        assert!(!relay_local_storage_allowlist("lumo").contains(&"ps-10"));
        assert!(!relay_local_storage_allowlist("lumo").contains(&"token"));
        assert!(cookie_domain_allowed("lumo", "lumo.proton.me"));
        assert!(cookie_domain_allowed("lumo", ".lumo.proton.me"));
        // Proton's other apps share proton.me; their cookies stay out.
        assert!(!cookie_domain_allowed("lumo", ".proton.me"));
        assert!(!cookie_domain_allowed("lumo", "mail.proton.me"));
    }

    #[test]
    fn relay_local_storage_is_limited_to_the_reviewed_qwen_keys() {
        // #2084: Qwen's web sign-in lives in localStorage.
        let qwen = storage_file(&[
            ("qwen_access_token_state", "synthetic"),
            ("token", "synthetic"),
            ("at_expire_time", "1"),
        ]);
        assert!(ensure_relay_local_storage_allowed("qwen", &qwen).is_ok());
        assert!(ensure_relay_local_storage_allowed("qwen", &storage_file(&[])).is_ok());

        let extra = storage_file(&[("token", "synthetic"), ("settings", "synthetic")]);
        let error = ensure_relay_local_storage_allowed("qwen", &extra).unwrap_err();
        assert_eq!(
            error.to_string(),
            "relay session snapshot rejected: local_storage_key_not_allowed"
        );
        assert!(!error.to_string().contains("settings"));

        assert_eq!(
            error.downcast_ref::<RelaySnapshotRejected>(),
            Some(&RelaySnapshotRejected("local_storage_key_not_allowed"))
        );

        let huge = "x".repeat(RELAY_LOCAL_STORAGE_VALUE_MAX_BYTES + 1);
        let oversized = storage_file(&[("token", huge.as_str())]);
        assert!(ensure_relay_local_storage_allowed("qwen", &oversized).is_err());
    }

    #[test]
    fn providers_without_an_allowlist_still_refuse_relay_local_storage() {
        for provider in ["chatgpt", "metaai", "gemini", "claude"] {
            assert!(relay_local_storage_allowlist(provider).is_empty());
            let error =
                ensure_relay_local_storage_allowed(provider, &storage_file(&[("token", "x")]))
                    .unwrap_err();
            assert_eq!(
                error.to_string(),
                "relay session snapshot rejected: local_storage_not_allowed_for_provider"
            );
            assert!(ensure_relay_local_storage_allowed(provider, &storage_file(&[])).is_ok());
        }
    }

    #[test]
    fn unchanged_refresh_skips_reencryption_but_new_or_changed_snapshots_do_not() {
        let dir =
            std::env::temp_dir().join(format!("chat-gateway-relay-noop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("chatgpt.vault");
        let key = [7_u8; 32];
        let mut file = SessionFile {
            local_storage: HashMap::new(),
            cookies: vec![Cookie {
                name: "fixture".into(),
                value: "synthetic-only".into(),
                domain: ".chatgpt.com".into(),
                path: "/".into(),
                secure: true,
                http_only: true,
                expires: None,
                same_site: None,
            }],
            ts: "first".into(),
        };
        assert!(!relay_vault_snapshot_unchanged("chatgpt", &file, &key, &target).unwrap());
        let encrypted = encrypt_session_snapshot(&file, "chatgpt", &key).unwrap();
        std::fs::write(&target, &encrypted).unwrap();
        assert!(relay_vault_snapshot_unchanged("chatgpt", &file, &key, &target).unwrap());
        file.ts = "new timestamp only".into();
        assert!(relay_vault_snapshot_unchanged("chatgpt", &file, &key, &target).unwrap());
        file.cookies[0].value = "rotated-synthetic-only".into();
        assert!(!relay_vault_snapshot_unchanged("chatgpt", &file, &key, &target).unwrap());
        file.cookies[0].value = "synthetic-only".into();
        file.cookies[0].same_site = Some("Strict".into());
        assert!(!relay_vault_snapshot_unchanged("chatgpt", &file, &key, &target).unwrap());
        std::fs::write(&target, b"corrupt-envelope").unwrap();
        let error = relay_vault_snapshot_unchanged("chatgpt", &file, &key, &target).unwrap_err();
        assert_eq!(
            error.to_string(),
            "existing provider session vault cannot be authenticated"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"corrupt-envelope");
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn active_relay_preserves_existing_unreadable_vault_for_key_recovery() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-relay-vault-preservation-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let key = [17_u8; 32];
        let previous_key = [19_u8; 32];
        for (provider, domain) in [("chatgpt", ".chatgpt.com"), ("metaai", ".meta.ai")] {
            let incoming = SessionFile {
                local_storage: HashMap::new(),
                cookies: vec![Cookie {
                    name: "synthetic".into(),
                    value: "private-credential-fixture".into(),
                    domain: domain.into(),
                    path: "/".into(),
                    secure: true,
                    http_only: true,
                    expires: None,
                    same_site: None,
                }],
                ts: "fixture".into(),
            };
            let target = root.join(format!("{provider}.vault"));
            assert!(
                !relay_vault_snapshot_unchanged(provider, &incoming, &key, &target).unwrap(),
                "first link with no vault must remain allowed"
            );
            let valid = encrypt_session_snapshot(&incoming, provider, &key).unwrap();
            std::fs::write(&target, &valid).unwrap();
            assert!(relay_vault_snapshot_unchanged(provider, &incoming, &key, &target).unwrap());

            let different = SessionFile {
                local_storage: HashMap::new(),
                cookies: vec![],
                ts: "different".into(),
            };
            assert!(
                !relay_vault_snapshot_unchanged(provider, &different, &key, &target).unwrap(),
                "authenticated different snapshot must permit a normal update"
            );

            for invalid_bytes in [
                b"corrupt-envelope".to_vec(),
                encrypt_session_snapshot(&incoming, provider, &previous_key).unwrap(),
                encrypt_session_snapshot(
                    &incoming,
                    if provider == "chatgpt" {
                        "metaai"
                    } else {
                        "chatgpt"
                    },
                    &key,
                )
                .unwrap(),
            ] {
                std::fs::write(&target, &invalid_bytes).unwrap();
                let error =
                    relay_vault_snapshot_unchanged(provider, &incoming, &key, &target).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "existing provider session vault cannot be authenticated"
                );
                assert!(error
                    .downcast_ref::<RelayVaultAuthenticationError>()
                    .is_some());
                assert_eq!(
                    std::fs::read(&target).unwrap(),
                    invalid_bytes,
                    "failure must leave the exact prior vault bytes intact"
                );
                for private in [
                    "private-credential",
                    domain,
                    "key",
                    "chat-gateway-relay-vault",
                ] {
                    assert!(!error.to_string().contains(private));
                }
            }
            // Deferred provider behavior is unchanged; the fail-closed gate
            // applies only to the two signed-in account-recovery providers.
            std::fs::remove_file(&target).unwrap();
        }
        let deferred = root.join("gemini.vault");
        std::fs::write(&deferred, b"corrupt-deferred-record").unwrap();
        let empty = SessionFile {
            local_storage: HashMap::new(),
            cookies: Vec::new(),
            ts: "fixture".into(),
        };
        assert!(!relay_vault_snapshot_unchanged("gemini", &empty, &key, &deferred).unwrap());
        assert_eq!(
            std::fs::read(&deferred).unwrap(),
            b"corrupt-deferred-record"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod relay_vault_precommit_tests {
    use super::*;

    fn synthetic(domain: &str, value: &str) -> SessionFile {
        SessionFile {
            local_storage: HashMap::new(),
            cookies: vec![Cookie {
                name: "synthetic".into(),
                value: value.into(),
                domain: domain.into(),
                path: "/".into(),
                secure: true,
                http_only: true,
                expires: None,
                same_site: None,
            }],
            ts: "synthetic-only".into(),
        }
    }

    #[test]
    fn staged_encrypted_vault_must_verify_before_replacing_last_valid_snapshot() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-precommit-vault-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let key = [42_u8; 32];
        let wrong_key = [41_u8; 32];

        for (provider, domain, foreign) in [
            ("chatgpt", ".chatgpt.com", "metaai"),
            ("metaai", ".meta.ai", "chatgpt"),
        ] {
            let destination = root.join(format!("{provider}.vault"));
            let old = synthetic(domain, "old-synthetic-session");
            let new = synthetic(domain, "new-synthetic-session");
            let original_ciphertext = encrypt_session_snapshot(&old, provider, &key).unwrap();
            let updated_ciphertext = encrypt_session_snapshot(&new, provider, &key).unwrap();
            write_session_file_atomically(&destination, &original_ciphertext).unwrap();

            for failure in 0..5 {
                let failed = write_session_file_atomically_checked(
                    &destination,
                    if failure == 4 {
                        b"damaged-stage".as_slice()
                    } else {
                        updated_ciphertext.as_slice()
                    },
                    |staged| match failure {
                        0 => Err(anyhow::Error::new(RelayVaultPrecommitVerificationError)),
                        1 => verify_relay_vault_staging(staged, provider, &new, &wrong_key),
                        2 => verify_relay_vault_staging(staged, foreign, &new, &key),
                        3 => verify_relay_vault_staging(staged, provider, &old, &key),
                        _ => verify_relay_vault_staging(staged, provider, &new, &key),
                    },
                )
                .unwrap_err();
                assert!(failed
                    .downcast_ref::<RelayVaultPrecommitVerificationError>()
                    .is_some());
                assert_eq!(
                    failed.to_string(),
                    "session-vault precommit verification failed"
                );
                assert_eq!(std::fs::read(&destination).unwrap(), original_ciphertext);
                let entries = std::fs::read_dir(&root).unwrap().count();
                // One provider destination per iteration, never an orphaned
                // .tmp file after injected verification failure.
                assert_eq!(entries, 1);
            }

            write_session_file_atomically_checked(&destination, &updated_ciphertext, |staged| {
                verify_relay_vault_staging(staged, provider, &new, &key)
            })
            .unwrap();
            assert_eq!(std::fs::read(&destination).unwrap(), updated_ciphertext);
            let opened =
                decrypt_session_snapshot(&std::fs::read(&destination).unwrap(), provider, &key)
                    .unwrap();
            assert!(
                session_state_hash(&opened).unwrap() == session_state_hash(&new).unwrap(),
                "verified new vault must match the expected synthetic snapshot"
            );
            std::fs::remove_file(&destination).unwrap();
        }

        let fresh = root.join("fresh.vault");
        let err =
            write_session_file_atomically_checked(&fresh, b"synthetic-not-a-session", |_staged| {
                Err(anyhow::Error::new(RelayVaultPrecommitVerificationError))
            })
            .unwrap_err();
        assert!(err
            .downcast_ref::<RelayVaultPrecommitVerificationError>()
            .is_some());
        assert!(
            !fresh.exists(),
            "failed first-link verification must not publish a vault"
        );
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Migrate one legacy plaintext snapshot into the encrypted vault. Isolated
/// paths make migration failure handling testable without process-wide env or
/// working-directory changes.
/// Load a vault record or migrate a legacy snapshot using explicit paths.
/// If a vault record exists but cannot be authenticated, return the error and
/// leave the legacy source untouched; never fall back to plaintext on corruption.
fn load_vault_session_from_paths(
    provider: &str,
    vault_path: &Path,
    legacy_path: &Path,
    key: &[u8; 32],
) -> Result<Option<SessionFile>> {
    match std::fs::read(vault_path) {
        Ok(bytes) => {
            let session = decrypt_session_snapshot(&bytes, provider, key)?;
            match std::fs::remove_file(legacy_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            return Ok(Some(session));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    match std::fs::metadata(legacy_path) {
        Ok(_) => migrate_legacy_snapshot(legacy_path, vault_path, provider, key).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn migrate_legacy_snapshot(
    legacy_path: &Path,
    vault_path: &Path,
    provider: &str,
    key: &[u8; 32],
) -> Result<SessionFile> {
    migrate_legacy_snapshot_with_remover(legacy_path, vault_path, provider, key, |path| {
        std::fs::remove_file(path)
    })
}

// The injected remover makes the final destructive migration step testable:
// a failed unlink must preserve both the legacy source and verified vault copy.
fn migrate_legacy_snapshot_with_remover(
    legacy_path: &Path,
    vault_path: &Path,
    provider: &str,
    key: &[u8; 32],
    remove_legacy: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<SessionFile> {
    let legacy_bytes = Zeroizing::new(std::fs::read(legacy_path)?);
    let legacy = serde_json::from_slice::<SessionFile>(&legacy_bytes)?;
    let parent = vault_path.parent().unwrap_or_else(|| Path::new("sessions"));
    ensure_private_session_dir_sync(parent)?;
    let encrypted = encrypt_session_snapshot(&legacy, provider, key)?;
    write_session_file_atomically(vault_path, &encrypted)?;

    let verified = (|| -> Result<SessionFile> {
        let written = std::fs::read(vault_path)?;
        let restored = decrypt_session_snapshot(&written, provider, key)?;
        if session_state_hash(&restored)? != session_state_hash(&legacy)? {
            anyhow::bail!("session-vault read-back validation failed");
        }
        Ok(restored)
    })();
    let verified = match verified {
        Ok(session) => session,
        Err(error) => {
            let _ = std::fs::remove_file(vault_path);
            return Err(error);
        }
    };

    // A deletion failure leaves both copies intact and returns an error, rather
    // than reporting a completed migration with a plaintext source still present.
    remove_legacy(legacy_path)?;

    tracing::info!(provider, "migrated plaintext session into encrypted vault");
    Ok(verified)
}

/// A corrupt or old-key local vault is not evidence that the provider's
/// browser login expired. Preserve this fixed typed reason for owner-facing
/// diagnosis without exposing crypto internals or session material.
#[derive(Debug)]
pub struct RelayVaultAuthenticationError;

impl std::fmt::Display for RelayVaultAuthenticationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("existing provider session vault cannot be authenticated")
    }
}

impl std::error::Error for RelayVaultAuthenticationError {}

/// A periodic extension refresh often sends an identical cookie snapshot.
/// Decrypting and comparing the existing vault avoids an unnecessary nonce,
/// rewrite, fsync and read-back on every refresh. For the two active recovery
/// providers, an existing but unreadable vault must stop the refresh before
/// any overwrite: it may be recoverable with the previous key or backup.
fn relay_vault_snapshot_unchanged(
    provider: &str,
    incoming: &SessionFile,
    key: &[u8; 32],
    destination: &Path,
) -> Result<bool> {
    let ciphertext = match std::fs::read(destination) {
        Ok(bytes) => Zeroizing::new(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let existing = match decrypt_session_snapshot(&ciphertext, provider, key) {
        Ok(file) => file,
        Err(_) if matches!(provider, "chatgpt" | "metaai") => {
            // Existing ciphertext may belong to an earlier key or be damaged.
            // "Changed snapshot" would authorize write_session_file_atomically
            // to replace it with a periodic relay capture. Preserve the bytes
            // and keep the failure category independent of account validity.
            return Err(anyhow::Error::new(RelayVaultAuthenticationError));
        }
        Err(_) => return Ok(false),
    };
    Ok(session_state_hash(&existing)? == session_state_hash(incoming)?)
}

/// Fixed, source-neutral error for a staged relay-vault verification
/// failure. Neither filesystem paths nor decryption details may escape.
#[derive(Debug)]
pub struct RelayVaultPrecommitVerificationError;

impl std::fmt::Display for RelayVaultPrecommitVerificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session-vault precommit verification failed")
    }
}

impl std::error::Error for RelayVaultPrecommitVerificationError {}

fn verify_relay_vault_staging(
    staged: &Path,
    provider: &str,
    expected: &SessionFile,
    key: &[u8; 32],
) -> Result<()> {
    let verified = (|| -> Result<()> {
        let written = Zeroizing::new(std::fs::read(staged)?);
        let restored = decrypt_session_snapshot(&written, provider, key)?;
        anyhow::ensure!(
            session_state_hash(&restored)? == session_state_hash(expected)?,
            "private staged session mismatch"
        );
        Ok(())
    })();
    verified.map_err(|_| anyhow::Error::new(RelayVaultPrecommitVerificationError))
}

/// A credential-free capture cannot establish a linked browser session.
/// Carry a fixed, redacted error type so the relay can give a specific action
/// rather than incorrectly suggesting a vault configuration problem.
#[derive(Debug)]
pub struct RelayMissingCookiesError;

impl std::fmt::Display for RelayMissingCookiesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("relay session has no provider cookies; complete login before linking")
    }
}

impl std::error::Error for RelayMissingCookiesError {}

/// Why a browser relay snapshot was refused, as a fixed category. The reason
/// never contains a cookie name, value, domain or storage key, so it may be
/// logged and returned to the extension (#2176: a Lumo link was refused with
/// only a generic message that blamed permissions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelaySnapshotRejected(pub &'static str);

impl std::fmt::Display for RelaySnapshotRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "relay session snapshot rejected: {}", self.0)
    }
}

impl std::error::Error for RelaySnapshotRejected {}

fn snapshot_rejected(reason: &'static str) -> anyhow::Error {
    anyhow::Error::new(RelaySnapshotRejected(reason))
}

/// Reviewed localStorage keys a browser relay may import per provider. Every
/// other key, and every key for a provider not listed here, is refused.
///
/// Qwen's web app keeps its sign-in only in localStorage (the cookie token is
/// read solely by its native app), so cookies alone cannot authenticate the
/// embedded page (#2084). These are its access-token state keys and nothing
/// else.
pub(crate) fn relay_local_storage_allowlist(provider: &str) -> &'static [&'static str] {
    match provider {
        "qwen" => &["qwen_access_token_state", "token", "at_expire_time"],
        // Proton keeps a signed-in session as `ps-<localID>`: an encrypted
        // blob whose key the server returns only to that session's cookies.
        // The extension sends just the slot of the owner's open Lumo tab.
        "lumo" => LUMO_PERSISTED_SESSION_KEYS,
        _ => &[],
    }
}

/// Proton persisted-session slots `ps-0`..`ps-9` (one per signed-in account).
const LUMO_PERSISTED_SESSION_KEYS: &[&str] = &[
    "ps-0", "ps-1", "ps-2", "ps-3", "ps-4", "ps-5", "ps-6", "ps-7", "ps-8", "ps-9",
];

/// A token state entry is a few KiB; anything far larger is not one.
const RELAY_LOCAL_STORAGE_VALUE_MAX_BYTES: usize = 64 * 1024;

fn ensure_relay_local_storage_allowed(provider: &str, file: &SessionFile) -> Result<()> {
    let allowed = relay_local_storage_allowlist(provider);
    if allowed.is_empty() && !file.local_storage.is_empty() {
        return Err(snapshot_rejected("local_storage_not_allowed_for_provider"));
    }
    // Key names are fixed provider identifiers; still never echo them.
    if file
        .local_storage
        .keys()
        .any(|key| !allowed.contains(&key.as_str()))
    {
        return Err(snapshot_rejected("local_storage_key_not_allowed"));
    }
    if file
        .local_storage
        .values()
        .any(|value| value.len() > RELAY_LOCAL_STORAGE_VALUE_MAX_BYTES)
    {
        return Err(snapshot_rejected("local_storage_value_too_large"));
    }
    Ok(())
}

/// Import a browser-linked session directly into the encrypted vault.
/// localStorage is accepted only for keys on the provider's reviewed
/// allowlist (`relay_local_storage_allowlist`).
pub fn import_relay_session(provider: &str, file: &SessionFile) -> Result<()> {
    ensure_relay_local_storage_allowed(provider, file)?;
    // The relay cannot restore localStorage credentials, so an empty cookie
    // capture cannot authenticate a browser session. Fail before touching the
    // vault: a successful empty import would otherwise look falsely linked.
    if file.cookies.is_empty() {
        return Err(anyhow::Error::new(RelayMissingCookiesError));
    }
    // Two different credentials for the exact same scope are ambiguous.
    // Reject before normalization or any encrypted vault write.
    ensure_unambiguous_same_scope_cookie_values(&file.cookies, provider)?;
    let (cookies, dropped) = resolve_cookie_scope_duplicates(&file.cookies);
    if dropped > 0 {
        // Counts only: cookie names, domains and values are credentials.
        tracing::info!(
            provider,
            cookies_dropped = dropped,
            "resolved duplicate relay cookie scopes before import"
        );
    }
    // Only allowlisted keys reach this point (checked above).
    let file = SessionFile {
        cookies,
        local_storage: file.local_storage.clone(),
        ts: file.ts.clone(),
    };
    for cookie in &file.cookies {
        cookie
            .validate_browser_metadata()
            .map_err(|_| snapshot_rejected("cookie_metadata_invalid"))?;
    }
    if !matches!(
        std::env::var("CHAT_GATEWAY_SESSION_STORE").as_deref(),
        Ok("vault")
    ) {
        anyhow::bail!("browser relay requires CHAT_GATEWAY_SESSION_STORE=vault");
    }
    if file.cookies.len() > 512 {
        return Err(snapshot_rejected("too_many_cookies"));
    }
    for cookie in &file.cookies {
        if !cookie_domain_allowed(provider, &cookie.domain) {
            return Err(snapshot_rejected("cookie_domain_not_allowed"));
        }
        if let Some(reason) = restored_cookie_field_problem(cookie) {
            return Err(snapshot_rejected(reason));
        }
    }
    let key = vault_key_from_env()?;
    let destination = session_vault_path(provider)?;
    ensure_private_session_dir_sync(Path::new("sessions"))?;
    if relay_vault_snapshot_unchanged(provider, &file, &key, Path::new(&destination))? {
        // The browser worker still runs activation, so a saved-but-inactive
        // session can recover without rewriting the same encrypted snapshot.
        remove_legacy_session_snapshot(provider)?;
        tracing::debug!(
            provider,
            "identical relay session snapshot; vault write skipped"
        );
        return Ok(());
    }
    let encrypted = encrypt_session_snapshot(&file, provider, &key)?;
    // Verify the complete encrypted staging file BEFORE its atomic rename.
    // On failure, the writer removes only its owned temporary file; it must
    // never delete a previously valid destination to signal readback failure.
    write_session_file_atomically_checked(Path::new(&destination), &encrypted, |staged| {
        verify_relay_vault_staging(staged, provider, &file, &key)
    })?;
    remove_legacy_session_snapshot(provider)?;

    tracing::info!(
        provider,
        cookies = file.cookies.len(),
        "browser relay session imported into encrypted vault"
    );
    Ok(())
}

fn cookie_expiration_header(cookie: &Cookie) -> Result<String> {
    // A browser cookie with an implicit root path can be revoked with Path=/.
    // Snapshot *restore* still requires a normalized explicit path, but unlink
    // must not strand a valid browser-jar cookie before reaching this fallback.
    // __Host- cookies require an explicit / path; do not synthesize it for
    // prefix-constrained credentials.
    if cookie.path.is_empty() && cookie_has_prefix(&cookie.name, "__Host-") {
        anyhow::bail!("provider cookie prefix constraints prevent safe revocation");
    }
    let mut normalized = cookie.clone();
    if normalized.path.is_empty() {
        normalized.path = "/".to_owned();
    }
    if !restored_cookie_fields_safe(&normalized) {
        anyhow::bail!("provider cookie has invalid fields and could not be safely revoked");
    }
    let path = normalized.path.as_str();
    let host_prefix = cookie_has_prefix(&cookie.name, "__Host-");
    if (host_prefix && (path != "/" || !cookie.secure))
        || (cookie_has_prefix(&cookie.name, "__Secure-") && !cookie.secure)
    {
        anyhow::bail!("provider cookie prefix constraints prevent safe revocation");
    }
    let mut expired = format!("{}=; Max-Age=0; Path={}", cookie.name, path);
    // An exported domain without a leading dot denotes a host-only cookie.
    // Adding Domain while revoking it would target a different cookie scope.
    if !host_prefix && cookie.domain.starts_with('.') {
        expired.push_str(&format!("; Domain={}", cookie.domain));
    }
    if cookie.secure {
        expired.push_str("; Secure");
    }
    if cookie.http_only {
        expired.push_str("; HttpOnly");
    }
    Ok(expired)
}

/// A host-only cookie (example.com) and a domain-scoped cookie
/// (.example.com) are distinct revocation targets, even if name/path match.
/// DNS host spelling is case-insensitive, but scope's leading dot is not.
fn same_revocation_cookie_scope(target: (&str, &str, &str), remaining: (&str, &str, &str)) -> bool {
    target.0 == remaining.0 && target.1.eq_ignore_ascii_case(remaining.1) && target.2 == remaining.2
}

/// Operator diagnostics must not treat the browser-wide cookie jar as
/// provider replay evidence. Count only the requested provider's approved
/// domains, and cap the count without revealing names, values or URL paths.
/// A matching cookie is still NOT proof that the snapshot was correctly
/// restored or that the first-party account is authenticated.
fn count_provider_cookie_domains<'a>(
    provider: &str,
    domains: impl Iterator<Item = &'a str>,
) -> usize {
    domains
        .filter(|domain| cookie_domain_allowed(provider, domain))
        .take(513)
        .count()
        .min(512)
}

pub(crate) fn provider_cookie_count(browser: &Browser, provider: &str) -> usize {
    let cookies = browser.cookies().get_all();
    count_provider_cookie_domains(
        provider,
        cookies.iter().map(|cookie| cookie.domain.as_str()),
    )
}

#[cfg(test)]
mod provider_cookie_count_tests {
    use super::*;

    #[test]
    fn provider_scopes_do_not_count_other_providers_or_lookalike_domains() {
        let domains = [
            "chatgpt.com",
            ".chatgpt.com",
            "login.chatgpt.com",
            "openai.com",
            ".meta.ai",
            "www.meta.ai",
            "chatgpt.com.attacker.invalid",
            "meta.ai.attacker.invalid",
            "not a valid domain",
        ];
        assert_eq!(
            count_provider_cookie_domains("chatgpt", domains.iter().copied()),
            4
        );
        assert_eq!(
            count_provider_cookie_domains("metaai", domains.iter().copied()),
            2
        );
        assert_eq!(
            count_provider_cookie_domains("unknown", domains.iter().copied()),
            0
        );
    }

    #[test]
    fn provider_material_count_is_bounded_without_exposing_cookie_values() {
        assert_eq!(
            count_provider_cookie_domains("chatgpt", std::iter::repeat_n("chatgpt.com", 600)),
            512
        );
        assert_eq!(
            count_provider_cookie_domains(
                "chatgpt",
                ["CHATGPT.COM", ".chatgpt.com", "chatgpt.com.evil.invalid"].into_iter()
            ),
            2
        );
    }

    #[test]
    fn actual_obscura_jar_count_is_provider_scoped_not_shared_jar_size() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        browser
            .cookies()
            .set("synthetic-chat=one; Path=/; Secure", "https://chatgpt.com/")
            .unwrap();
        browser
            .cookies()
            .set("synthetic-meta=two; Path=/; Secure", "https://www.meta.ai/")
            .unwrap();
        assert_eq!(browser.cookies().get_all().len(), 2);
        assert_eq!(provider_cookie_count(&browser, "chatgpt"), 1);
        assert_eq!(provider_cookie_count(&browser, "metaai"), 1);
        assert_eq!(provider_cookie_count(&browser, "perplexity"), 0);
    }
}

/// Wipe the bearer while preserving only the scope needed for an expiry
/// header. Keep this explicit: String::clear would defeat Cookie::drop's
/// effective initialized-byte zeroization.
fn wipe_cookie_for_revocation(cookie: &mut Cookie) {
    cookie.value.zeroize();
}

/// Remove cookies for one provider from Obscura's shared browser jar.
/// Every deletion is verified; failure aborts unlink before persistent records
/// are deleted, preventing a false success response for live credentials.
pub fn clear_provider_cookies(browser: &Browser, provider: &str) -> Result<usize> {
    let store = browser.cookies();
    let cookies = store.get_all();
    let mut cleared = 0;
    for browser_cookie in cookies {
        let mut cookie = Cookie::from(browser_cookie);
        // The old value is never written back. Explicitly wipe the owned
        // bearer before constructing a revocation header: String::clear
        // merely reduces length, leaving its previous allocation unwiped
        // when Cookie::drop subsequently zeroizes an empty string.
        wipe_cookie_for_revocation(&mut cookie);
        if !cookie_domain_allowed(provider, &cookie.domain) {
            continue;
        }
        let expired = cookie_expiration_header(&cookie)?;
        let path = if cookie.path.is_empty() {
            "/"
        } else {
            cookie.path.as_str()
        };
        let url = format!(
            "https://{}{}",
            cookie.domain.trim_start_matches('.'),
            if path.starts_with('/') { path } else { "/" }
        );
        store.set(&expired, &url)?;
        if store.get_all().iter().any(|remaining| {
            same_revocation_cookie_scope(
                (&cookie.name, &cookie.domain, &cookie.path),
                (&remaining.name, &remaining.domain, &remaining.path),
            )
        }) {
            anyhow::bail!("provider cookie remained in the browser jar after revocation");
        }
        cleared += 1;
    }
    Ok(cleared)
}

#[cfg(test)]
mod cookie_revocation_scope_tests {
    use super::same_revocation_cookie_scope;

    #[test]
    fn unlink_cookie_value_is_wiped_before_revocation_header_formatting() {
        use super::{cookie_expiration_header, wipe_cookie_for_revocation, Cookie};

        let mut cookie = Cookie {
            name: "synthetic-sid".into(),
            value: "synthetic-private-bearer".into(),
            domain: ".chatgpt.com".into(),
            path: "/".into(),
            secure: true,
            http_only: true,
            expires: None,
            same_site: None,
        };
        // Exercise the exact helper used by the production unlink loop.
        wipe_cookie_for_revocation(&mut cookie);
        assert!(cookie.value.is_empty());
        let expired = cookie_expiration_header(&cookie).unwrap();
        assert!(expired.starts_with("synthetic-sid=; Max-Age=0; Path=/"));
        assert!(expired.contains("Domain=.chatgpt.com"));
        assert!(expired.contains("; Secure"));
        assert!(expired.contains("; HttpOnly"));
        assert!(!expired.contains("synthetic-private-bearer"));
    }

    #[test]
    fn host_only_and_domain_scoped_cookies_are_distinct_revocation_targets() {
        let host_only = ("SID", "google.com", "/");
        let domain_scoped = ("SID", ".google.com", "/");
        // A surviving domain-scoped cookie must not be mistaken for a failed
        // deletion of the host-only cookie, or vice versa.
        assert!(!same_revocation_cookie_scope(host_only, domain_scoped));
        assert!(!same_revocation_cookie_scope(domain_scoped, host_only));
        assert!(same_revocation_cookie_scope(
            host_only,
            ("SID", "GOOGLE.COM", "/")
        ));
        assert!(same_revocation_cookie_scope(
            domain_scoped,
            ("SID", ".GOOGLE.COM", "/")
        ));
        assert!(!same_revocation_cookie_scope(
            host_only,
            ("OTHER", "google.com", "/")
        ));
        assert!(!same_revocation_cookie_scope(
            host_only,
            ("SID", "google.com", "/account")
        ));
    }
}

pub fn delete_session_snapshot(provider: &str) -> Result<bool> {
    let vault_path = session_vault_path(provider)?;
    let legacy_path = session_path(provider)?;
    delete_session_snapshot_from_paths(Path::new(&vault_path), Path::new(&legacy_path))
}

fn delete_session_snapshot_from_paths(vault_path: &Path, legacy_path: &Path) -> Result<bool> {
    let mut removed = false;
    // Remove plaintext first. If this fails, retain the encrypted vault rather than
    // deleting the only usable copy and leaving a plaintext record behind.
    for path in [legacy_path, vault_path] {
        match std::fs::remove_file(path) {
            Ok(()) => removed = true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(removed)
}

/// Non-secret status returned by the explicit vault inventory command.
#[derive(Debug, Clone)]
pub struct VaultSessionInfo {
    pub provider: String,
    pub status: &'static str,
}

/// List configured provider vault records without exposing cookie or storage values.
/// A malformed or wrong-key record is reported as "unreadable", never as plaintext.
pub fn list_vault_sessions() -> Result<Vec<VaultSessionInfo>> {
    let key = vault_key_from_env()?;
    const PROVIDERS: &[&str] = &[
        "qwen",
        "metaai",
        "claude",
        "chatgpt",
        "gemini",
        "grok",
        "mistral",
        "perplexity",
        "manus",
        "chatgpt-oauth",
    ];
    let mut entries = Vec::with_capacity(PROVIDERS.len());
    for provider in PROVIDERS {
        let path = session_vault_path(provider)?;
        let status = match std::fs::read(&path) {
            Ok(bytes) => {
                if decrypt_session_snapshot(&bytes, provider, &key).is_ok() {
                    "valid"
                } else {
                    "unreadable"
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if *provider == "chatgpt-oauth" {
                    entries.push(VaultSessionInfo {
                        provider: (*provider).into(),
                        status: "missing",
                    });
                    continue;
                }
                match std::fs::metadata(session_path(provider)?) {
                    Ok(_) => "legacy-plaintext",
                    Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => "missing",
                    Err(other) => return Err(other.into()),
                }
            }
            Err(error) => return Err(error.into()),
        };
        entries.push(VaultSessionInfo {
            provider: (*provider).to_string(),
            status,
        });
    }
    Ok(entries)
}

/// Restore an encrypted pre-rotation backup. Configure the old key in
/// CHAT_GATEWAY_VAULT_KEY, then pass the printed backup directory.
pub fn restore_vault_backup(backup_dir: &str) -> Result<usize> {
    let path = Path::new(backup_dir);
    if !path.is_dir()
        || !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".vault-rotation-"))
        || path.parent() != Some(Path::new("sessions"))
    {
        anyhow::bail!("backup directory must be a sessions/.vault-rotation-* directory");
    }
    let _oauth_lock = crate::chatgpt_oauth::storage::try_lock()?;
    let key = vault_key_from_env()?;
    const PROVIDERS: &[&str] = &[
        "qwen",
        "metaai",
        "claude",
        "chatgpt",
        "gemini",
        "grok",
        "mistral",
        "perplexity",
        "manus",
        "chatgpt-oauth",
    ];
    let mut backups = Vec::new();
    for provider in PROVIDERS {
        let backup_path = path.join(format!("{provider}.vault"));
        let bytes = match std::fs::read(&backup_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        decrypt_session_snapshot(&bytes, provider, &key).map_err(|_| {
            anyhow::anyhow!("backup record for {provider} is not valid with the configured key")
        })?;
        backups.push((session_vault_path(provider)?, bytes));
    }
    if backups.is_empty() {
        anyhow::bail!("no valid provider vault backups found in the specified directory");
    }
    restore_vault_backup_records(backups)
}

/// Restore a preflighted set of vault records without leaving a mixed-key
/// state if a later replacement fails. Existing records are captured before
/// any write; newly-created destinations are removed during rollback.
fn restore_vault_backup_records(backups: Vec<(String, Vec<u8>)>) -> Result<usize> {
    let mut originals = Vec::with_capacity(backups.len());
    for (destination, _) in &backups {
        let original = match std::fs::read(destination) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        originals.push((destination.clone(), original));
    }

    for (index, (destination, bytes)) in backups.iter().enumerate() {
        if let Err(error) = write_session_file_atomically(Path::new(destination), bytes) {
            let mut rollback_failed = false;
            for (rollback_path, original) in originals.iter().take(index).rev() {
                let rollback = match original {
                    Some(bytes) => write_session_file_atomically(Path::new(rollback_path), bytes),
                    None => match std::fs::remove_file(rollback_path) {
                        Ok(()) => Ok(()),
                        Err(remove_error)
                            if remove_error.kind() == std::io::ErrorKind::NotFound =>
                        {
                            Ok(())
                        }
                        Err(remove_error) => Err(remove_error.into()),
                    },
                };
                if rollback.is_err() {
                    rollback_failed = true;
                }
            }
            if rollback_failed {
                anyhow::bail!(
                    "vault backup restore failed and rollback was incomplete; re-run restore from the encrypted backup after fixing filesystem errors"
                );
            }
            return Err(error.context("vault backup restore failed; prior records were restored"));
        }
    }
    Ok(backups.len())
}

type VaultRotationInput = (String, String, Vec<u8>);
type PreparedVaultRotationRecord = (String, Vec<u8>, Vec<u8>);

/// Validate and prepare every replacement before a rotation writes any
/// live file. The returned records retain original encrypted bytes for
/// rollback and verified replacement bytes for commit.
fn prepare_vault_rotation_records(
    records: Vec<VaultRotationInput>,
    old_key: &[u8; 32],
    new_key: &[u8; 32],
) -> Result<Vec<PreparedVaultRotationRecord>> {
    let mut prepared = Vec::with_capacity(records.len());
    for (provider, path, original) in records {
        let session = decrypt_session_snapshot(&original, &provider, old_key).map_err(|_| {
            anyhow::anyhow!(
                "cannot rotate vault: {provider} record is unreadable with the current key"
            )
        })?;
        let replacement = encrypt_session_snapshot(&session, &provider, new_key)?;
        let verified = decrypt_session_snapshot(&replacement, &provider, new_key)?;
        if session_state_hash(&verified)? != session_state_hash(&session)? {
            anyhow::bail!("vault rotation verification failed for provider {provider}");
        }
        prepared.push((path, original, replacement));
    }
    Ok(prepared)
}

/// Validate all existing encrypted records before migration can mutate any
/// legacy plaintext snapshots. This makes a corrupt later provider fail the
/// rotation before an earlier provider's legacy file is migrated.
fn preflight_existing_vault_records(
    records: Vec<(String, Vec<u8>)>,
    old_key: &[u8; 32],
) -> Result<()> {
    for (provider, bytes) in records {
        decrypt_session_snapshot(&bytes, &provider, old_key).map_err(|_| {
            anyhow::anyhow!(
                "cannot rotate vault: {provider} record is unreadable with the current key"
            )
        })?;
    }
    Ok(())
}

/// Replace preflighted rotation records and roll back every completed write
/// if a later destination fails. Records are restored in reverse commit order.
fn apply_vault_rotation_records(
    records: &[PreparedVaultRotationRecord],
    backup_dir: &str,
) -> Result<usize> {
    let mut replaced = 0usize;
    for (path, _, replacement) in records {
        if let Err(error) = write_session_file_atomically(Path::new(path), replacement) {
            let mut rollback_failed = false;
            for (rollback_path, original, _) in records.iter().take(replaced).rev() {
                if write_session_file_atomically(Path::new(rollback_path), original).is_err() {
                    rollback_failed = true;
                }
            }
            if rollback_failed {
                anyhow::bail!(
                    "vault key rotation failed and automatic rollback was incomplete; encrypted recovery copies are in {backup_dir}"
                );
            }
            anyhow::bail!(
                "vault key rotation failed; prior records were restored and encrypted recovery copies remain in {backup_dir}: {error}"
            );
        }
        replaced += 1;
    }
    Ok(replaced)
}

/// Rotate all encrypted vault records as one best-effort transaction.
/// Every input is decrypted and every replacement authenticated before any
/// live record is replaced. Encrypted old records are retained in a private
/// backup directory so an interrupted deployment can be recovered with the
/// old key. Runtime write failures trigger rollback of already-replaced files.
pub fn rotate_vault_key(new_key: &[u8; 32]) -> Result<(usize, String)> {
    let _oauth_lock = crate::chatgpt_oauth::storage::try_lock()?;
    let old_key = vault_key_from_env()?;
    if old_key.as_ref() == new_key {
        anyhow::bail!("new vault key must differ from the current key");
    }

    const PROVIDERS: &[&str] = &[
        "qwen",
        "metaai",
        "claude",
        "chatgpt",
        "gemini",
        "grok",
        "mistral",
        "perplexity",
        "manus",
        "chatgpt-oauth",
    ];
    // A rotation preflight must not migrate any plaintext files before we know
    // every already-encrypted provider record authenticates with the old key.
    let mut existing_vault_records = Vec::new();
    for provider in PROVIDERS {
        let path = session_vault_path(provider)?;
        match std::fs::read(path) {
            Ok(bytes) => existing_vault_records.push(((*provider).to_owned(), bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    preflight_existing_vault_records(existing_vault_records, &old_key)?;

    // Migrate remaining legacy plaintext snapshots only after existing vault
    // records have passed authentication. The loader verifies the replacement
    // before removing the plaintext source.
    for provider in PROVIDERS.iter().filter(|name| **name != "chatgpt-oauth") {
        let _ = VaultSessionStore.load(provider)?;
    }
    let mut records: Vec<(String, String, Vec<u8>)> = Vec::new();
    for provider in PROVIDERS {
        let path = session_vault_path(provider)?;
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        records.push(((*provider).to_string(), path, bytes));
    }
    // Prepare and authenticate every replacement before writing any live
    // record. Keeping this phase pure makes the all-record preflight testable.
    let originals = prepare_vault_rotation_records(records, &old_key, new_key)?;

    if originals.is_empty() {
        return Ok((0, String::new()));
    }

    let backup_dir = format!("sessions/.vault-rotation-{}", uuid::Uuid::new_v4());
    ensure_private_session_dir_sync(Path::new(&backup_dir))?;
    for (path, original, _) in &originals {
        let name = Path::new(path)
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("invalid vault path during key rotation"))?;
        write_session_file_atomically(&Path::new(&backup_dir).join(name), original)?;
    }

    let replaced = apply_vault_rotation_records(&originals, &backup_dir)?;
    Ok((replaced, backup_dir))
}

fn session_vault_path(provider: &str) -> Result<String> {
    if provider == "chatgpt-oauth" {
        return Ok("sessions/chatgpt-oauth.vault".into());
    }
    let legacy = session_path(provider)?;
    Ok(Path::new(&legacy)
        .with_extension("vault")
        .to_string_lossy()
        .into_owned())
}

fn remove_legacy_session_snapshot(provider: &str) -> Result<()> {
    let legacy_path = session_path(provider)?;
    match std::fs::remove_file(&legacy_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub fn parse_vault_key(encoded: &str) -> Result<Zeroizing<[u8; 32]>> {
    if encoded.len() != 64 || !encoded.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        anyhow::bail!("vault key must be exactly 64 hexadecimal characters");
    }
    let mut key = [0_u8; 32];
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&encoded[index * 2..index * 2 + 2], 16)
            .map_err(|_| anyhow::anyhow!("vault key contains invalid hexadecimal"))?;
    }
    Ok(Zeroizing::new(key))
}

const MAX_VAULT_KEY_FILE_BYTES: u64 = 4096;

/// Never trust a second pathname lookup as the file that passed lstat. The
/// opened descriptor must be the same regular, private object, not a symlink,
/// FIFO or same-length replacement. No key bytes are read before this gate.
fn checked_vault_key_file_identity(
    inspected: &std::fs::Metadata,
    opened: &std::fs::Metadata,
) -> Result<()> {
    if !inspected.is_file()
        || inspected.file_type().is_symlink()
        || inspected.len() > MAX_VAULT_KEY_FILE_BYTES
        || !opened.is_file()
        || opened.len() > MAX_VAULT_KEY_FILE_BYTES
    {
        anyhow::bail!("CHAT_GATEWAY_VAULT_KEY_FILE must be a bounded regular file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if inspected.dev() != opened.dev() || inspected.ino() != opened.ino() {
            anyhow::bail!("CHAT_GATEWAY_VAULT_KEY_FILE changed during validation");
        }
        if inspected.permissions().mode() & 0o077 != 0 || opened.permissions().mode() & 0o077 != 0 {
            anyhow::bail!(
                "CHAT_GATEWAY_VAULT_KEY_FILE must not be accessible by group or other users"
            );
        }
    }
    #[cfg(not(unix))]
    anyhow::bail!("CHAT_GATEWAY_VAULT_KEY_FILE platform validation unavailable");
    Ok(())
}

fn open_vault_key_file_no_follow(path: &Path) -> Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| anyhow::anyhow!("cannot read CHAT_GATEWAY_VAULT_KEY_FILE"))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        anyhow::bail!("CHAT_GATEWAY_VAULT_KEY_FILE platform validation unavailable");
    }
}

fn read_vault_key_file(path: &Path) -> Result<Zeroizing<String>> {
    use std::io::Read;
    let inspected = std::fs::symlink_metadata(path)
        .map_err(|_| anyhow::anyhow!("cannot inspect CHAT_GATEWAY_VAULT_KEY_FILE"))?;
    if inspected.file_type().is_symlink() || !inspected.is_file() {
        anyhow::bail!("CHAT_GATEWAY_VAULT_KEY_FILE must be a regular, non-symlink file");
    }
    let file = open_vault_key_file_no_follow(path)?;
    let opened = file
        .metadata()
        .map_err(|_| anyhow::anyhow!("cannot inspect CHAT_GATEWAY_VAULT_KEY_FILE"))?;
    checked_vault_key_file_identity(&inspected, &opened)?;

    // Bounded, zeroized bytes: a file can grow between metadata and read.
    // Never keep an unbounded String or reflect OS/UTF-8 errors with key data.
    let mut key_bytes = Zeroizing::new(Vec::with_capacity(opened.len() as usize + 1));
    file.take(MAX_VAULT_KEY_FILE_BYTES + 1)
        .read_to_end(&mut key_bytes)
        .map_err(|_| anyhow::anyhow!("cannot read CHAT_GATEWAY_VAULT_KEY_FILE"))?;
    if key_bytes.len() as u64 > MAX_VAULT_KEY_FILE_BYTES {
        anyhow::bail!("CHAT_GATEWAY_VAULT_KEY_FILE exceeds the size limit");
    }
    let utf8 = std::str::from_utf8(&key_bytes)
        .map_err(|_| anyhow::anyhow!("CHAT_GATEWAY_VAULT_KEY_FILE is not UTF-8"))?;
    Ok(Zeroizing::new(utf8.to_owned()))
}

pub fn validate_encrypted_store_configuration() -> Result<()> {
    if std::env::var("CHAT_GATEWAY_SESSION_STORE").as_deref() == Ok("vault") {
        // Parse only in the gateway process. Do not open any session file.
        let _key = vault_key_from_env()?;
    }
    Ok(())
}

pub(crate) fn vault_key_from_env() -> Result<Zeroizing<[u8; 32]>> {
    let encoded = if let Ok(value) = std::env::var("CHAT_GATEWAY_VAULT_KEY") {
        Zeroizing::new(value)
    } else if let Ok(path) = std::env::var("CHAT_GATEWAY_VAULT_KEY_FILE") {
        read_vault_key_file(Path::new(&path))?
    } else {
        anyhow::bail!(
            "CHAT_GATEWAY_VAULT_KEY or CHAT_GATEWAY_VAULT_KEY_FILE is required for encrypted session storage"
        );
    };
    parse_vault_key(encoded.trim())
        .map_err(|_| anyhow::anyhow!("session vault key must be exactly 64 hexadecimal characters"))
}

fn vault_aad(provider: &str) -> String {
    format!("chat-gateway/session-vault/v1/{provider}")
}

pub(crate) fn encrypt_session_snapshot(
    file: &SessionFile,
    provider: &str,
    key_bytes: &[u8; 32],
) -> Result<Vec<u8>> {
    const MAGIC: &[u8; 6] = b"CGSV1\0";
    let mut nonce_bytes = [0_u8; 12];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| anyhow::anyhow!("could not generate session-vault nonce"))?;
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, key_bytes)
        .map_err(|_| anyhow::anyhow!("invalid AES-256-GCM vault key"))?;
    let key = aead::LessSafeKey::new(unbound);
    let mut ciphertext = Zeroizing::new(serde_json::to_vec(file)?);
    key.seal_in_place_append_tag(
        aead::Nonce::assume_unique_for_key(nonce_bytes),
        aead::Aad::from(vault_aad(provider).as_bytes()),
        &mut *ciphertext,
    )
    .map_err(|_| anyhow::anyhow!("could not encrypt session snapshot"))?;
    let mut output = Vec::with_capacity(MAGIC.len() + nonce_bytes.len() + ciphertext.len());
    output.extend_from_slice(MAGIC);
    output.extend_from_slice(&nonce_bytes);
    output.extend_from_slice(&ciphertext);
    Ok(output)
}

pub(crate) fn decrypt_session_snapshot(
    bytes: &[u8],
    provider: &str,
    key_bytes: &[u8; 32],
) -> Result<SessionFile> {
    const MAGIC: &[u8; 6] = b"CGSV1\0";
    const NONCE_LEN: usize = 12;
    const TAG_LEN: usize = 16;
    if bytes.len() < MAGIC.len() + NONCE_LEN + TAG_LEN || !bytes.starts_with(MAGIC) {
        anyhow::bail!("invalid encrypted session-vault envelope");
    }
    let nonce_start = MAGIC.len();
    let nonce_end = nonce_start + NONCE_LEN;
    let nonce_bytes: [u8; NONCE_LEN] = bytes[nonce_start..nonce_end]
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid session-vault nonce"))?;
    let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, key_bytes)
        .map_err(|_| anyhow::anyhow!("invalid AES-256-GCM vault key"))?;
    let key = aead::LessSafeKey::new(unbound);
    let mut ciphertext = Zeroizing::new(bytes[nonce_end..].to_vec());
    let plaintext = key
        .open_in_place(
            aead::Nonce::assume_unique_for_key(nonce_bytes),
            aead::Aad::from(vault_aad(provider).as_bytes()),
            &mut ciphertext,
        )
        .map_err(|_| anyhow::anyhow!("session-vault authentication failed"))?;
    Ok(serde_json::from_slice(plaintext)?)
}

pub(crate) fn ensure_private_session_dir_sync(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Load a saved session file, if one exists, using the default file store.
pub fn load_session_file(provider: &str) -> Result<Option<SessionFile>> {
    if matches!(
        std::env::var("CHAT_GATEWAY_SESSION_STORE").as_deref(),
        Ok("vault")
    ) {
        VaultSessionStore.load(provider)
    } else {
        FileSessionStore.load(provider)
    }
}

fn load_session_file_from_path(path: &Path) -> Result<Option<SessionFile>> {
    let data = match std::fs::read(path) {
        Ok(data) => Zeroizing::new(data),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    Ok(Some(serde_json::from_slice(&data)?))
}

/// Conservative provider-domain allowlist for persisted authentication cookies.
/// Keep these families narrow: session files contain reusable credentials.
/// Set-Cookie Domain accepts normalized ASCII DNS names only. Reject
/// control characters, empty labels and extra dots rather than normalizing
/// malformed persisted snapshots into a permitted provider suffix.
fn valid_cookie_domain_syntax(domain: &str) -> bool {
    let name = domain.strip_prefix('.').unwrap_or(domain);
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn cookie_domain_allowed(provider: &str, domain: &str) -> bool {
    if !valid_cookie_domain_syntax(domain) {
        return false;
    }
    let domain = domain.trim_start_matches('.').to_ascii_lowercase();
    let allowed: &[&str] = match provider {
        "qwen" => &["qwen.ai", "aliyun.com"],
        "metaai" => &["meta.ai", "facebook.com", "fbcdn.net"],
        "claude" => &["claude.ai", "anthropic.com"],
        "chatgpt" => &["chatgpt.com", "openai.com"],
        "gemini" => &["gemini.google.com", "google.com", "googleusercontent.com"],
        "grok" => &["grok.com", "x.com", "twitter.com", "x.ai"],
        "mistral" => &["mistral.ai"],
        "perplexity" => &["perplexity.ai"],
        "manus" => &["manus.im"],
        // Only Lumo's own host: Proton's other apps share proton.me.
        "lumo" => &["lumo.proton.me"],
        _ => return false,
    };
    allowed
        .iter()
        .any(|base| domain == *base || domain.ends_with(&format!(".{base}")))
}

/// Validate cookie fields from disk before interpolating them into a Set-Cookie-style string.
/// Session files can be stale or manually modified, so domain validation alone is insufficient.
fn cookie_has_prefix(name: &str, prefix: &str) -> bool {
    name.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn restored_cookie_fields_safe(cookie: &Cookie) -> bool {
    restored_cookie_field_problem(cookie).is_none()
}

/// The first restore-safety rule a cookie breaks, as a fixed category.
fn restored_cookie_field_problem(cookie: &Cookie) -> Option<&'static str> {
    let valid_domain = valid_cookie_domain_syntax(&cookie.domain);
    let valid_name = !cookie.name.is_empty()
        && cookie
            .name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    // The pinned browser jar preserves quotes as opaque value data. Keep
    // browser-exported values byte-for-byte; stripping or encoding quotes can
    // invalidate a session. Like Chrome, accept commas, inner spaces and
    // backslashes (Proton's Lumo cookies carry them, #2176): the restore
    // string is split only at `;`, and the Cookie request header allows them.
    // The attribute separator, controls and non-ASCII bytes stay forbidden,
    // and so does outer whitespace, which the jar would trim away.
    let value_non_ascii = !cookie.value.is_ascii();
    let value_padded = cookie.value.starts_with(' ') || cookie.value.ends_with(' ');
    let valid_value = cookie
        .value
        .bytes()
        .all(|b| (0x20..=0x7e).contains(&b) && b != b';');
    let valid_path = cookie.path.starts_with('/')
        && !cookie
            .path
            .bytes()
            .any(|b| b.is_ascii_control() || b == b';');
    let valid_prefix = (!cookie_has_prefix(&cookie.name, "__Host-")
        || (cookie.secure && cookie.path == "/" && !cookie.domain.starts_with('.')))
        && (!cookie_has_prefix(&cookie.name, "__Secure-") || cookie.secure);
    [
        (valid_domain, "cookie_domain_invalid"),
        (valid_name, "cookie_name_invalid"),
        (!value_non_ascii, "cookie_value_non_ascii"),
        (!value_padded, "cookie_value_padded"),
        (valid_value, "cookie_value_charset_invalid"),
        (valid_path, "cookie_path_invalid"),
        (valid_prefix, "cookie_prefix_rule_broken"),
    ]
    .into_iter()
    .find_map(|(valid, reason)| (!valid).then_some(reason))
}
fn parse_local_storage_snapshot(
    value: serde_json::Value,
) -> Result<std::collections::HashMap<String, String>> {
    // localStorage may hold reusable authentication material. Never include
    // untrusted Serde diagnostics in logs or caller-visible error chains.
    serde_json::from_value(value)
        .map_err(|_| anyhow::anyhow!("provider_local_storage_snapshot_invalid"))
}

/// Ensure the directory holding reusable provider credentials is private.
/// Existing directories are hardened too; relying only on the process umask is
/// insufficient because it varies by deployment environment.
async fn ensure_private_session_dir(path: &Path) -> Result<()> {
    tokio::fs::create_dir_all(path).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
    }
    Ok(())
}
/// Cookies valid for longer than this ignore expiry changes when deciding
/// whether a synced snapshot must rebuild the provider page (#2196).
const ACTIVATION_EXPIRY_HORIZON_SECS: f64 = 24.0 * 60.0 * 60.0;

/// Seconds since the Unix epoch, as Chrome cookie expiry values use.
pub(crate) fn unix_now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// Fingerprint that decides whether a synced snapshot must rebuild the live
/// provider page. Unlike [`session_state_hash`] (exact; vault integrity), it
/// ignores the expiry of cookies that stay valid beyond the horizon: a site
/// that slides a long-lived cookie's expiry on every response (Proton, about
/// every 30 s, #2196) would otherwise rebuild the page on every sync. Values,
/// scope, flags and the expiry of cookies close to expiring still count, so
/// a cookie the live page could lose is still re-applied.
pub(crate) fn session_activation_fingerprint(file: &SessionFile, now_secs: f64) -> Result<String> {
    let mut cookies = file.cookies.clone();
    for cookie in &mut cookies {
        if cookie
            .expires
            .is_some_and(|expires| expires - now_secs > ACTIVATION_EXPIRY_HORIZON_SECS)
        {
            // Never a real expiry, and distinct from a session cookie (None).
            cookie.expires = Some(-1.0);
        }
    }
    let normalized = SessionFile {
        local_storage: file.local_storage.clone(),
        cookies,
        ts: String::new(),
    };
    session_state_hash(&normalized)
}

/// Content-free counts of how a saved snapshot differs from the previous one.
#[derive(Debug, Default, PartialEq, Eq)]
struct CookieChangeSummary {
    value_changed: usize,
    expiry_only: usize,
    other_metadata: usize,
    added: usize,
    removed: usize,
}

fn cookie_change_summary(previous: &SessionFile, current: &SessionFile) -> CookieChangeSummary {
    let key = |cookie: &Cookie| {
        (
            cookie.domain.clone(),
            cookie.name.clone(),
            cookie.path.clone(),
        )
    };
    let before: std::collections::HashMap<_, &Cookie> = previous
        .cookies
        .iter()
        .map(|cookie| (key(cookie), cookie))
        .collect();
    let after: std::collections::HashMap<_, &Cookie> = current
        .cookies
        .iter()
        .map(|cookie| (key(cookie), cookie))
        .collect();
    let mut summary = CookieChangeSummary::default();
    for (identity, new) in &after {
        let Some(old) = before.get(identity) else {
            summary.added += 1;
            continue;
        };
        let flags_changed = old.secure != new.secure
            || old.http_only != new.http_only
            || old.same_site != new.same_site;
        if old.value != new.value {
            summary.value_changed += 1;
        } else if flags_changed {
            summary.other_metadata += 1;
        } else if old.expires != new.expires {
            summary.expiry_only += 1;
        }
    }
    summary.removed = before
        .keys()
        .filter(|identity| !after.contains_key(*identity))
        .count();
    summary
}

pub(crate) fn session_state_hash(file: &SessionFile) -> Result<String> {
    // Ignore ts and normalize ordering so a cookie jar with unchanged values
    // produces the same fingerprint across snapshots.
    let local_storage: BTreeMap<&String, &String> = file.local_storage.iter().collect();
    let mut cookies = file.cookies.clone();
    // This is an order-independent snapshot fingerprint, not replay
    // authorization. Conflicting same-scope metadata is rejected separately
    // by preflight_cookie_restore before import or replay.
    cookies.sort_by(|left, right| {
        use std::cmp::Ordering;

        // The fingerprint serializes every Cookie field. Identity/value alone
        // is not a total order: equal-key cookies with different security or
        // expiry metadata would otherwise retain input order and hash
        // differently when the jar enumeration is permuted.
        (&left.domain, &left.name, &left.path, &left.value)
            .cmp(&(&right.domain, &right.name, &right.path, &right.value))
            .then_with(|| left.secure.cmp(&right.secure))
            .then_with(|| left.http_only.cmp(&right.http_only))
            .then_with(|| match (left.expires, right.expires) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Less,
                (Some(_), None) => Ordering::Greater,
                (Some(left), Some(right)) => left.total_cmp(&right),
            })
            .then_with(|| left.same_site.cmp(&right.same_site))
    });
    let serialized = Zeroizing::new(serde_json::to_vec(&(local_storage, cookies))?);
    let digest = Sha256::digest(&*serialized);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod session_activation_fingerprint_tests {
    use super::*;

    const NOW: f64 = 1_800_000_000.0;
    const DAY: f64 = 86_400.0;

    fn snapshot(cookies: &[(&str, &str, Option<f64>)]) -> SessionFile {
        SessionFile {
            local_storage: std::collections::HashMap::new(),
            cookies: cookies
                .iter()
                .map(|(name, value, expires)| Cookie {
                    name: (*name).to_owned(),
                    value: (*value).to_owned(),
                    domain: "lumo.proton.me".to_owned(),
                    path: "/".to_owned(),
                    secure: true,
                    http_only: true,
                    expires: *expires,
                    same_site: None,
                })
                .collect(),
            ts: "synthetic".to_owned(),
        }
    }

    fn fingerprint(file: &SessionFile) -> String {
        session_activation_fingerprint(file, NOW).unwrap()
    }

    #[test]
    fn sliding_a_long_lived_expiry_does_not_rebuild_the_page() {
        let before = snapshot(&[("a", "1", Some(NOW + 30.0 * DAY)), ("s", "2", None)]);
        let slid = snapshot(&[("a", "1", Some(NOW + 30.0 * DAY + 30.0)), ("s", "2", None)]);
        assert_eq!(fingerprint(&before), fingerprint(&slid));
        // The vault keeps the exact hash: the stored snapshot still updates.
        assert_ne!(
            session_state_hash(&before).unwrap(),
            session_state_hash(&slid).unwrap()
        );
    }

    #[test]
    fn values_and_short_lived_expiry_still_rebuild_the_page() {
        let base = snapshot(&[("a", "1", Some(NOW + 3_600.0))]);
        for changed in [
            snapshot(&[("a", "2", Some(NOW + 3_600.0))]),
            snapshot(&[("a", "1", Some(NOW + 7_200.0))]),
            snapshot(&[("a", "1", Some(NOW + 2.0 * DAY))]),
            snapshot(&[("a", "1", None)]),
            snapshot(&[("a", "1", Some(NOW + 3_600.0)), ("b", "1", None)]),
            snapshot(&[]),
        ] {
            assert_ne!(fingerprint(&base), fingerprint(&changed));
        }
        // A long-lived cookie is still distinct from a session cookie.
        assert_ne!(
            fingerprint(&snapshot(&[("a", "1", Some(NOW + 30.0 * DAY))])),
            fingerprint(&snapshot(&[("a", "1", None)]))
        );
    }

    #[test]
    fn change_summary_counts_without_names_or_values() {
        let before = snapshot(&[
            ("value", "1", None),
            ("slide", "1", Some(NOW + DAY)),
            ("gone", "1", None),
            ("same", "1", None),
        ]);
        let after = snapshot(&[
            ("value", "2", None),
            ("slide", "1", Some(NOW + 2.0 * DAY)),
            ("new", "1", None),
            ("same", "1", None),
        ]);
        assert_eq!(
            cookie_change_summary(&before, &after),
            CookieChangeSummary {
                value_changed: 1,
                expiry_only: 1,
                other_metadata: 0,
                added: 1,
                removed: 1,
            }
        );
    }
}

#[cfg(test)]
mod session_state_hash_canonical_cookie_tests {
    use super::*;

    fn cookie(
        secure: bool,
        http_only: bool,
        expires: Option<f64>,
        same_site: Option<&str>,
    ) -> Cookie {
        Cookie {
            name: "same-name".into(),
            value: "same-synthetic-value".into(),
            domain: ".example.test".into(),
            path: "/".into(),
            secure,
            http_only,
            expires,
            same_site: same_site.map(str::to_owned),
        }
    }

    fn snapshot(cookies: Vec<Cookie>, entries: &[(&str, &str)], ts: &str) -> SessionFile {
        SessionFile {
            local_storage: entries
                .iter()
                .map(|(key, value)| ((*key).into(), (*value).into()))
                .collect(),
            cookies,
            ts: ts.into(),
        }
    }

    #[test]
    fn cookie_permutations_and_timestamp_or_map_order_do_not_change_fingerprint() {
        let first = cookie(true, true, Some(1_900_000_000.25), Some("Strict"));
        let second = cookie(false, false, Some(1_900_000_000.5), Some("Lax"));
        let left = snapshot(
            vec![first.clone(), second.clone()],
            &[("z-key", "z-value"), ("a-key", "a-value")],
            "first-timestamp",
        );
        let right = snapshot(
            vec![second, first],
            &[("a-key", "a-value"), ("z-key", "z-value")],
            "different-timestamp",
        );
        assert_eq!(
            session_state_hash(&left).unwrap(),
            session_state_hash(&right).unwrap()
        );
    }

    #[test]
    fn every_serialized_cookie_metadata_field_changes_fingerprint() {
        let baseline_cookie = cookie(true, true, Some(1_900_000_000.25), Some("Strict"));
        let baseline = snapshot(vec![baseline_cookie.clone()], &[], "same-timestamp");
        let baseline_hash = session_state_hash(&baseline).unwrap();

        for changed in [
            cookie(false, true, Some(1_900_000_000.25), Some("Strict")),
            cookie(true, false, Some(1_900_000_000.25), Some("Strict")),
            cookie(true, true, Some(1_900_000_001.25), Some("Strict")),
            cookie(true, true, Some(1_900_000_000.25), Some("Lax")),
        ] {
            let changed = snapshot(vec![changed], &[], "same-timestamp");
            assert_ne!(session_state_hash(&changed).unwrap(), baseline_hash);
        }

        // total_cmp supplies a deterministic total ordering even for the
        // distinct IEEE-754 encodings of negative and positive zero.
        let negative_zero = snapshot(
            vec![cookie(true, true, Some(-0.0), Some("Strict"))],
            &[],
            "same-timestamp",
        );
        let positive_zero = snapshot(
            vec![cookie(true, true, Some(0.0), Some("Strict"))],
            &[],
            "same-timestamp",
        );
        assert_ne!(
            session_state_hash(&negative_zero).unwrap(),
            session_state_hash(&positive_zero).unwrap()
        );
    }
}

/// Capturing storage from a redirected SSO/challenge document would save a
/// different security principal's data as ChatGPT/Meta AI credentials. Use the
/// same strict source-owned HTTPS policy as replay; never trust the observed
/// URL to determine the expected origin or include it in any error.
fn expected_active_capture_origin(provider: &str, current_url: &str) -> Result<Option<String>> {
    if !matches!(provider, "chatgpt" | "metaai") {
        return Ok(None);
    }
    let home = crate::providers::Provider::from_name(provider)
        .ok_or_else(|| anyhow::anyhow!("provider_session_capture_origin_mismatch"))?
        .login_url();
    if !crate::browser::pool_policy::provider_thread_url_is_same_origin(current_url, home) {
        anyhow::bail!("provider_session_capture_origin_mismatch");
    }
    let expected = crate::browser::pool_policy::provider_storage_origin(home)
        .ok_or_else(|| anyhow::anyhow!("provider_session_capture_origin_mismatch"))?;
    Ok(Some(expected))
}

/// A synchronous in-page check before any storage enumeration prevents a
/// navigation race between host Page.url() and Page.evaluate(). The script
/// contains only a source-owned public origin, never credential material.
/// Enumerate into own data-properties, not normal assignment into a
/// dictionary inheriting Object.prototype. The string `__proto__` is a valid
/// localStorage key: `o[k] = value` on a regular object can invoke the special
/// prototype setter and silently omit that key from the saved snapshot.
/// Using defineProperty also avoids null-prototype object serialization
/// differences in the pinned JS-to-JSON bridge.
fn storage_capture_script(expected_origin: Option<&str>) -> Result<Zeroizing<String>> {
    let guard = if let Some(origin) = expected_origin {
        let literal = serde_json::to_string(origin)
            .map_err(|_| anyhow::anyhow!("provider_session_capture_origin_mismatch"))?;
        format!("if (location.origin !== {literal}) return null; ")
    } else {
        String::new()
    };
    Ok(Zeroizing::new(format!(
        "(function(){{ {guard}const o = {{}}; for (let i = 0; i < localStorage.length; i++) {{ const k = localStorage.key(i); Object.defineProperty(o, k, {{ value: localStorage.getItem(k), enumerable: true, writable: true, configurable: true }}); }} return o; }})()"
    )))
}

fn active_storage_capture_script(expected_origin: &str) -> Result<Zeroizing<String>> {
    storage_capture_script(Some(expected_origin))
}

#[cfg(test)]
mod prototype_storage_capture_fidelity_tests {
    use super::*;

    #[tokio::test]
    async fn literal_prototype_property_keys_round_trip_through_pinned_obscura_json() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<body>synthetic-storage-fidelity</body>")
            .await
            .unwrap();
        let keys = [
            "__proto__",
            "constructor",
            "toString",
            "key\\\"with\\backslash\\nand-newline",
        ];
        let values = [
            "value-proto",
            "value-constructor",
            "value-tostring",
            "synthetic-escaped\\\"();throw new Error('no execution')//",
        ];
        let keys_json = serde_json::to_string(&keys).unwrap();
        let values_json = serde_json::to_string(&values).unwrap();

        // An ordinary Object's "__proto__" assignment can invoke its
        // setter rather than creating the desired own string property.
        // Both the strict ChatGPT capture and the deferred/legacy capture
        // must instead retain *every* exact storage key and value.
        for expected_origin in [Some("https://chatgpt.com"), None] {
            let script = storage_capture_script(expected_origin).unwrap();
            assert!(script.contains("Object.defineProperty(o, k,"));
            let evaluation = format!(
                "(() => {{ const location = {{ origin: 'https://chatgpt.com' }}; const keys = {keys_json}; const values = {values_json}; const localStorage = {{ length: keys.length, key: i => keys[i], getItem: key => values[keys.indexOf(key)] }}; return {}; }})()",
                script.as_str()
            );
            let output = page.evaluate(&evaluation);
            let captured = parse_local_storage_snapshot(output).unwrap();
            assert_eq!(captured.len(), keys.len());
            for (key, value) in keys.iter().zip(values.iter()) {
                assert_eq!(captured.get(*key).map(String::as_str), Some(*value));
            }
        }
    }

    #[tokio::test]
    async fn guarded_capture_rejects_foreign_origin_before_reading_special_keys() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<body>foreign-source</body>")
            .await
            .unwrap();
        let script = active_storage_capture_script("https://chatgpt.com").unwrap();
        let evaluation = format!(
            "(() => {{ const location = {{ origin: 'https://evil.example' }}; let reads = 0; const localStorage = {{ get length() {{ reads++; return 1; }}, key: () => '__proto__', getItem: () => 'private-value' }}; const result = {}; return {{ result, reads }}; }})()",
            script.as_str()
        );
        let denial = page.evaluate(&evaluation);
        assert!(denial.get("result").is_some_and(serde_json::Value::is_null));
        assert_eq!(
            denial.get("reads").and_then(serde_json::Value::as_u64),
            Some(0)
        );
        assert!(
            script.find("location.origin !==").unwrap()
                < script.find("localStorage.length").unwrap()
        );
    }
}

#[cfg(test)]
mod active_storage_capture_tests {
    use super::*;

    #[test]
    fn active_provider_capture_requires_exact_source_owned_https_origin() {
        for (provider, actual, expected) in [
            (
                "chatgpt",
                "https://chatgpt.com/c/thread?private=fixture",
                "https://chatgpt.com",
            ),
            ("metaai", "https://www.meta.ai/chat/", "https://www.meta.ai"),
        ] {
            assert_eq!(
                expected_active_capture_origin(provider, actual)
                    .unwrap()
                    .as_deref(),
                Some(expected)
            );
        }
        // Only active providers enforce this new capture fence. Do not
        // silently broaden auth classifications for deferred adapters.
        assert_eq!(
            expected_active_capture_origin("claude", "data:text/html,legacy").unwrap(),
            None
        );
    }

    #[test]
    fn foreign_redirects_and_ambiguous_authorities_are_fixed_redacted_failures() {
        for (provider, url) in [
            (
                "chatgpt",
                "https://accounts.google.com/login?token=private-fixture",
            ),
            ("chatgpt", "https://chatgpt.com.evil.example/c/thread"),
            ("chatgpt", "https://chatgpt.com@evil.example/"),
            ("chatgpt", "http://chatgpt.com/"),
            ("chatgpt", "data:text/html,foreign"),
            ("metaai", "https://meta.ai/"),
            ("metaai", "https://www.meta.ai.evil.example/"),
            (
                "metaai",
                "https://www.facebook.com/login?account=private-fixture",
            ),
            ("metaai", "https://www.meta.ai%2eattacker.example/"),
        ] {
            let err = expected_active_capture_origin(provider, url).unwrap_err();
            assert_eq!(err.to_string(), "provider_session_capture_origin_mismatch");
            assert!(!err.to_string().contains("private"));
            assert!(!err.to_string().contains("evil"));
        }
    }

    #[tokio::test]
    async fn in_page_origin_guard_runs_before_any_local_storage_enumeration() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<body>capture-source-only-fixture</body>")
            .await
            .unwrap();
        let script = active_storage_capture_script("https://chatgpt.com").unwrap();

        // These synthetic lexical bindings simulate the first-party document.
        // This is intentionally NOT a live HTTP/Chrome account proof.
        let valid = format!(
            "(() => {{ const location = {{ origin: 'https://chatgpt.com' }}; const localStorage = {{ length: 1, key: () => 'fixture-key', getItem: () => 'synthetic-value' }}; return {}; }})()",
            script.as_str()
        );
        let positive = page.evaluate(&valid);
        assert_eq!(
            positive
                .get("fixture-key")
                .and_then(serde_json::Value::as_str),
            Some("synthetic-value")
        );

        let foreign = format!(
            "(() => {{ let reads = 0; const location = {{ origin: 'https://evil.example' }}; const localStorage = {{ get length() {{ reads++; return 1; }}, key: () => 'secret-key', getItem: () => 'private-secret' }}; const result = {}; return {{ result, reads }}; }})()",
            script.as_str()
        );
        let denial = page.evaluate(&foreign);
        assert_eq!(
            denial.get("reads").and_then(serde_json::Value::as_u64),
            Some(0)
        );
        assert!(denial.get("result").is_some_and(serde_json::Value::is_null));
        assert!(
            script.find("location.origin !==").unwrap()
                < script.find("localStorage.length").unwrap()
        );
    }

    #[tokio::test]
    async fn off_provider_page_cannot_capture_or_persist_active_session_material() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<body>wrong-origin-page</body>")
            .await
            .unwrap();
        for provider in ["chatgpt", "metaai"] {
            let error = match capture_session(&browser, &page, provider).await {
                Ok(_) => panic!("off-origin storage cannot be captured"),
                Err(error) => error,
            };
            assert_eq!(
                error.to_string(),
                "provider_session_capture_origin_mismatch"
            );
            assert!(!error.to_string().contains("wrong-origin"));
        }
    }
}

async fn capture_session(browser: &Browser, page: &Page, provider: &str) -> Result<SessionFile> {
    let expected_origin = expected_active_capture_origin(provider, &page.url())?;
    let script = match expected_origin.as_deref() {
        Some(origin) => active_storage_capture_script(origin)?,
        // Deferred adapters retain their original origin policy; use the same
        // lossless dictionary enumeration to preserve arbitrary string keys.
        None => storage_capture_script(None)?,
    };
    let ls_value = page.evaluate(&script);
    if expected_origin.is_some() {
        // A null result means the in-page origin fence refused the read or
        // script evaluation was unavailable. Never persist empty evidence.
        if ls_value.is_null()
            || expected_active_capture_origin(provider, &page.url())? != expected_origin
        {
            anyhow::bail!("provider_session_capture_origin_mismatch");
        }
    }
    let local_storage = parse_local_storage_snapshot(ls_value).map_err(|error| {
        if expected_origin.is_some() {
            anyhow::anyhow!("provider_session_capture_storage_unavailable")
        } else {
            error
        }
    })?;
    // Obscura's cookie store is browser-wide. Persist only cookies in the
    // provider's known domain family; otherwise saving one provider can copy
    // unrelated logged-in sessions into every other provider's session file.
    let cookies: Vec<Cookie> = browser
        .cookies()
        .get_all()
        .into_iter()
        .filter(|cookie| cookie_domain_allowed(provider, &cookie.domain))
        .map(Cookie::from)
        .collect();
    Ok(SessionFile {
        local_storage,
        cookies,
        ts: chrono::Utc::now().to_rfc3339(),
    })
}

/// Capture cookies (from the browser's CookieStore) and localStorage into
/// sessions/<provider>.json. Login completion deliberately forces a save.
pub async fn save_session(
    browser: &Browser,
    page: &Page,
    provider: &str,
    tracker: &SessionWriteTracker,
) -> Result<()> {
    if matches!(
        std::env::var("CHAT_GATEWAY_SESSION_STORE").as_deref(),
        Ok("vault")
    ) {
        VaultSessionStore
            .save_session(browser, page, provider, tracker)
            .await
    } else {
        let file = capture_session(browser, page, provider).await?;
        write_session_snapshot(file, provider, tracker).await
    }
}

/// Persist a post-send snapshot only when the provider-scoped session changed.
/// Writes are atomic and capped at one per provider per minute. A skipped
/// changed snapshot will be retried after the interval on the next successful send.
pub async fn save_session_if_changed(
    browser: &Browser,
    page: &Page,
    provider: &str,
    tracker: &SessionWriteTracker,
) -> Result<SessionSaveOutcome> {
    if matches!(
        std::env::var("CHAT_GATEWAY_SESSION_STORE").as_deref(),
        Ok("vault")
    ) {
        VaultSessionStore
            .save_if_changed(browser, page, provider, tracker)
            .await
    } else {
        FileSessionStore
            .save_if_changed(browser, page, provider, tracker)
            .await
    }
}

async fn save_session_if_changed_file(
    browser: &Browser,
    page: &Page,
    provider: &str,
    tracker: &SessionWriteTracker,
) -> Result<SessionSaveOutcome> {
    let file = capture_session(browser, page, provider).await?;
    let current_hash = session_state_hash(&file)?;
    let destination = session_path(provider)?;
    // A malformed or unreadable existing snapshot is NOT a missing one.
    // Preserve it and fail closed rather than overwriting owner state under
    // the first-write throttle exception. The shared loader distinguishes
    // genuine NotFound from I/O and parsing errors without logging secrets.
    let previous_hash = load_session_file_from_path(Path::new(&destination))?
        .as_ref()
        .map(session_state_hash)
        .transpose()?;

    if let Some(outcome) = nonpersisted_session_save_outcome(
        previous_hash.as_deref(),
        &current_hash,
        tracker.is_rate_limited(provider, Instant::now()),
    ) {
        if outcome == SessionSaveOutcome::DeferredRateLimited {
            tracing::debug!(
                provider,
                "session changed but snapshot write is rate-limited"
            );
        }
        return Ok(outcome);
    }
    write_session_snapshot(file, provider, tracker).await?;
    Ok(SessionSaveOutcome::Persisted)
}

async fn write_session_snapshot(
    file: SessionFile,
    provider: &str,
    tracker: &SessionWriteTracker,
) -> Result<()> {
    ensure_private_session_dir(Path::new("sessions")).await?;
    let destination = session_path(provider)?;
    let serialized = Zeroizing::new(serde_json::to_vec_pretty(&file)?);

    // Session files contain reusable authentication cookies. Create them
    // privately on Unix and replace the destination atomically.
    write_session_file_atomically(Path::new(&destination), &serialized)?;
    tracker.record_success(provider);
    tracing::info!(
        provider = provider,
        cookies = file.cookies.len(),
        "session saved"
    );
    Ok(())
}

pub(crate) fn write_session_file_atomically(destination: &Path, serialized: &[u8]) -> Result<()> {
    write_session_file_atomically_checked(destination, serialized, |_| Ok(()))
}

/// Commit a fully synced, uniquely owned staging file only after its verifier
/// accepts it. This never replaces the last good vault on verify failure.
fn write_session_file_atomically_checked(
    destination: &Path,
    serialized: &[u8],
    verify_staged: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let temp_path = format!(
        "{}.tmp-{}-{}",
        destination.display(),
        std::process::id(),
        uuid::Uuid::new_v4()
    );
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Do not remove the path if create_new fails: in that case the temp path
    // may belong to another process and was not created by this invocation.
    let mut output = options.open(&temp_path)?;
    let write_result = (|| -> Result<()> {
        output.write_all(serialized)?;
        output.sync_all()?;
        Ok(())
    })();
    drop(output);

    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(error) = verify_staged(Path::new(&temp_path)) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp_path, destination) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error.into());
    }
    Ok(())
}

/// The pinned browser jar indexes cookies by normalized domain, name and path,
/// so a host-only cookie and a domain-scoped cookie with the same identity
/// cannot both survive. Chrome can hold both, so resolve the duplicate
/// deterministically instead of rejecting the entire provider session:
/// - keep host-only cookies for `__Host-` names because the prefix forbids a
///   Domain attribute;
/// - otherwise keep the domain-scoped cookie, which is sent to both the exact
///   host and its subdomains, so the provider origin stays authenticated.
///
/// This never broadens a kept cookie's scope: it selects one of the scopes
/// already present in the relay snapshot and drops only the shadowed copy.
/// Chrome can contain both host-only and domain-scoped cookies with the same
/// name/path; those are intentionally resolved below. However, two *different*
/// values in one exact scope cannot both represent the current credential. Do
/// not silently choose the first arbitrary snapshot entry. This is checked
/// before import writes or browser-jar mutation; the diagnostic never reveals
/// cookie names, domains or values.
fn ensure_unambiguous_same_scope_cookie_values(cookies: &[Cookie], provider: &str) -> Result<()> {
    let mut seen: HashMap<(String, String, String, bool), &Cookie> = HashMap::new();
    let strict_metadata = matches!(provider, "chatgpt" | "metaai");
    for cookie in cookies {
        if !cookie_domain_allowed(provider, &cookie.domain) {
            continue;
        }
        let identity = (
            cookie.name.clone(),
            cookie.domain.trim_matches('.').to_ascii_lowercase(),
            cookie.path.clone(),
            cookie.domain.starts_with('.'),
        );
        if let Some(existing) = seen.insert(identity, cookie) {
            if existing.value != cookie.value {
                return Err(snapshot_rejected("conflicting_cookie_values"));
            }
            // The legacy duplicate normalizer chooses the first copy for
            // an exact scope. With identical values but different policy or
            // expiry, a change in ordering changes the replayed credential
            // metadata. Reject before import or jar mutation, not as a no-op.
            if strict_metadata
                && (existing.secure != cookie.secure
                    || existing.http_only != cookie.http_only
                    || existing.expires.map(f64::to_bits) != cookie.expires.map(f64::to_bits)
                    || existing.same_site != cookie.same_site)
            {
                return Err(snapshot_rejected("conflicting_cookie_metadata"));
            }
        }
    }
    Ok(())
}

fn resolve_cookie_scope_duplicates(cookies: &[Cookie]) -> (Vec<Cookie>, usize) {
    let mut resolved: Vec<Cookie> = Vec::with_capacity(cookies.len());
    let mut positions: HashMap<(String, String, String), usize> = HashMap::new();
    let mut dropped = 0usize;
    for cookie in cookies {
        let identity = (
            cookie.name.clone(),
            cookie.domain.trim_matches('.').to_ascii_lowercase(),
            cookie.path.clone(),
        );
        match positions.get(&identity).copied() {
            Some(position) => {
                dropped += 1;
                let existing = &resolved[position];
                let prefer_candidate = if cookie_has_prefix(&cookie.name, "__Host-") {
                    existing.domain.starts_with('.') && !cookie.domain.starts_with('.')
                } else {
                    !existing.domain.starts_with('.') && cookie.domain.starts_with('.')
                };
                if prefer_candidate {
                    resolved[position] = cookie.clone();
                }
            }
            None => {
                positions.insert(identity, resolved.len());
                resolved.push(cookie.clone());
            }
        }
    }
    (resolved, dropped)
}

fn ensure_cookie_restore_complete(failed_writes: usize) -> Result<()> {
    if failed_writes > 0 {
        anyhow::bail!("failed to restore {failed_writes} provider session cookie(s)");
    }
    Ok(())
}

#[cfg(test)]
mod cookie_restore_result_tests {
    use super::*;
    #[test]
    fn session_state_hash_ignores_timestamp_and_cookie_order() {
        let mut first = SessionFile {
            local_storage: [("token".to_string(), "value".to_string())]
                .into_iter()
                .collect(),
            cookies: vec![
                Cookie {
                    name: "b".into(),
                    value: "2".into(),
                    domain: ".claude.ai".into(),
                    path: "/".into(),
                    secure: true,
                    http_only: true,
                    expires: None,
                    same_site: None,
                },
                Cookie {
                    name: "a".into(),
                    value: "1".into(),
                    domain: ".claude.ai".into(),
                    path: "/".into(),
                    secure: true,
                    http_only: true,
                    expires: None,
                    same_site: None,
                },
            ],
            ts: "old".into(),
        };
        let first_hash = session_state_hash(&first).unwrap();
        first.ts = "new".into();
        first.cookies.reverse();
        assert_eq!(first_hash, session_state_hash(&first).unwrap());
    }

    #[test]
    fn active_replay_rejects_conflicting_same_scope_cookie_metadata() {
        for (provider, domain) in [("chatgpt", ".chatgpt.com"), ("metaai", ".meta.ai")] {
            let primary = Cookie {
                name: "synthetic".into(),
                value: "not-a-real-session".into(),
                domain: domain.into(),
                path: "/".into(),
                secure: true,
                http_only: true,
                expires: Some(2_000_000_000.0),
                same_site: Some("Strict".into()),
            };
            let mutations: [fn(&mut Cookie); 4] = [
                |c| c.secure = false,
                |c| c.http_only = false,
                |c| c.expires = Some(2_000_000_001.0),
                |c| c.same_site = Some("Lax".into()),
            ];
            for mutate in mutations {
                let mut conflict = primary.clone();
                mutate(&mut conflict);
                for cookies in [
                    vec![primary.clone(), conflict.clone()],
                    vec![conflict.clone(), primary.clone()],
                ] {
                    let file = SessionFile {
                        local_storage: HashMap::new(),
                        cookies,
                        ts: "synthetic-only".into(),
                    };
                    let preflight = preflight_cookie_restore(&file, provider).unwrap_err();
                    assert_eq!(
                        preflight.to_string(),
                        "relay session snapshot rejected: conflicting_cookie_metadata"
                    );
                    let import = import_relay_session(provider, &file).unwrap_err();
                    assert_eq!(import.to_string(), preflight.to_string());
                    for secret in ["not-a-real-session", domain, "synthetic"] {
                        assert!(!import.to_string().contains(secret));
                    }
                }
                let original = SessionFile {
                    local_storage: HashMap::new(),
                    cookies: vec![primary.clone(), conflict.clone()],
                    ts: "older".into(),
                };
                let reversed = SessionFile {
                    local_storage: HashMap::new(),
                    cookies: vec![conflict, primary.clone()],
                    ts: "newer".into(),
                };
                // Fingerprinting is canonical for the same cookie multiset,
                // but the independent preflight above still rejects both orders.
                assert_eq!(
                    session_state_hash(&original).unwrap(),
                    session_state_hash(&reversed).unwrap(),
                    "cookie enumeration order must not change the snapshot fingerprint"
                );
            }

            // Exact same-policy copies remain a safe no-op; distinct
            // host-only vs domain scopes retain their prior preference.
            let identical = SessionFile {
                local_storage: HashMap::new(),
                cookies: vec![primary.clone(), primary.clone()],
                ts: "safe-duplicate".into(),
            };
            assert!(preflight_cookie_restore(&identical, provider).is_ok());
            let (normalized, count) = resolve_cookie_scope_duplicates(&identical.cookies);
            assert_eq!(count, 1);
            assert_eq!(normalized.len(), 1);

            let mut host_only = primary.clone();
            host_only.domain = domain.trim_start_matches('.').into();
            host_only.same_site = Some("Lax".into());
            let separate_scopes = SessionFile {
                local_storage: HashMap::new(),
                cookies: vec![primary.clone(), host_only],
                ts: "host-domain".into(),
            };
            assert!(preflight_cookie_restore(&separate_scopes, provider).is_ok());
        }
    }

    #[test]
    fn session_state_hash_changes_when_cookie_value_rotates() {
        let mut file = SessionFile {
            local_storage: std::collections::HashMap::new(),
            cookies: vec![Cookie {
                name: "session".into(),
                value: "old".into(),
                domain: ".claude.ai".into(),
                path: "/".into(),
                secure: true,
                http_only: true,
                expires: None,
                same_site: None,
            }],
            ts: "now".into(),
        };
        let old_hash = session_state_hash(&file).unwrap();
        file.cookies[0].value = "rotated".into();
        assert_ne!(old_hash, session_state_hash(&file).unwrap());
    }

    #[test]
    fn post_send_session_write_rate_limit_is_sixty_seconds() {
        let now = Instant::now();
        let tracker = SessionWriteTracker::default();
        if let Ok(mut writes) = tracker.last_successful_write.lock() {
            writes.insert("test-provider".to_owned(), now);
        }
        assert!(tracker.is_rate_limited("test-provider", now + Duration::from_secs(59)));
        assert!(!tracker.is_rate_limited("test-provider", now + Duration::from_secs(60)));
    }

    #[test]
    fn session_write_throttles_are_isolated_per_gateway_and_provider() {
        let first_gateway = SessionWriteTracker::default();
        let second_gateway = SessionWriteTracker::default();
        first_gateway.record_success("chatgpt");
        let check_at = Instant::now() + Duration::from_secs(1);

        assert!(first_gateway.is_rate_limited("chatgpt", check_at));
        assert!(!first_gateway.is_rate_limited("claude", check_at));
        assert!(
            !second_gateway.is_rate_limited("chatgpt", check_at),
            "one gateway's successful write must not throttle another gateway"
        );
    }

    #[test]
    fn cookie_restore_succeeds_when_all_eligible_cookies_are_written() {
        assert!(ensure_cookie_restore_complete(0).is_ok());
    }

    #[test]
    fn cookie_restore_fails_when_any_cookie_cannot_be_restored() {
        let error = ensure_cookie_restore_complete(1).unwrap_err();
        assert!(error.to_string().contains("1 provider session cookie(s)"));
    }

    #[test]
    fn cookie_restore_reports_multiple_failures_without_cookie_contents() {
        let error = ensure_cookie_restore_complete(2).unwrap_err();
        assert!(error.to_string().contains("2 provider session cookie(s)"));
        assert!(!error.to_string().contains("secret"));
    }
}

/// Read-only evidence of material *eligible* for the chosen provider.
/// Presence of cookies or origin storage is not proof of account validity.
/// All counts are bounded; no names, domains, values or stable hashes escape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReplayMaterialCoverage {
    eligible_cookies: u16,
    excluded_cookies: u16,
    invalid_provider_cookies: u16,
    normalized_scopes: u16,
    observed_storage_entries: u16,
}

impl ReplayMaterialCoverage {
    fn category(self) -> &'static str {
        if self.eligible_cookies > 0 {
            "eligible_cookie_material_unverified"
        } else if self.observed_storage_entries > 0 {
            "storage_only_presence_unverified"
        } else {
            "no_applicable_provider_material"
        }
    }
}

fn bounded_material_count(count: usize) -> u16 {
    count.min(512) as u16
}

pub(crate) fn provider_replay_material_coverage(
    file: &SessionFile,
    provider: &str,
    now_epoch: f64,
) -> ReplayMaterialCoverage {
    // Active-provider restoration filters expired cookies before duplicate
    // scope resolution; evidence must use the same candidate ordering.
    // Count expired rows separately as invalid, never as eligible account
    // proof, and do not reveal any cookie identity or contents.
    let expiry_aware = expiry_aware_replay(provider);
    let mut expired_provider_rows = 0usize;
    let mut excluded = 0usize;
    // The browser may have unrelated providers' cookies in a legacy import.
    // Count those excluded rows, but never let foreign scope twins contribute
    // to the selected provider's normalization or eligible-material evidence.
    let candidates: Vec<Cookie> = file
        .cookies
        .iter()
        .filter(|cookie| {
            if !cookie_domain_allowed(provider, &cookie.domain) {
                excluded += 1;
                return false;
            }
            let expired = expiry_aware
                && cookie
                    .expires
                    .is_some_and(|expiry| expiry >= 0.0 && expiry <= now_epoch);
            if expired {
                expired_provider_rows += 1;
            }
            !expired
        })
        .cloned()
        .collect();
    let (cookies, normalized) = resolve_cookie_scope_duplicates(&candidates);
    let mut eligible = 0usize;
    let mut invalid = expired_provider_rows;
    for cookie in cookies {
        if !restored_cookie_fields_safe(&cookie)
            || cookie.validate_browser_metadata().is_err()
            || cookie
                .expires
                .is_some_and(|expiry| expiry >= 0.0 && expiry <= now_epoch)
        {
            invalid += 1;
        } else {
            eligible += 1;
        }
    }
    ReplayMaterialCoverage {
        eligible_cookies: bounded_material_count(eligible),
        excluded_cookies: bounded_material_count(excluded),
        invalid_provider_cookies: bounded_material_count(invalid),
        normalized_scopes: bounded_material_count(normalized),
        // Origin-storage keys are not allowlisted for the extension relay.
        // This field means "observed", not "eligible authenticated state".
        observed_storage_entries: bounded_material_count(file.local_storage.len()),
    }
}

/// A nonempty saved snapshot might contain *only foreign-provider cookies*.
/// In that case there is nothing eligible to apply to this provider's page.
/// The same bounded, expiry-aware coverage calculation used by the canonical
/// restore path supplies this conservative admission policy. Origin storage
/// is observed-only material, never authenticated account proof.
pub(crate) fn replay_candidate_has_applicable_material(file: &SessionFile, provider: &str) -> bool {
    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let coverage = provider_replay_material_coverage(file, provider, now_epoch);
    coverage.eligible_cookies > 0 || coverage.observed_storage_entries > 0
}

/// A saved session was present, but contains no credentials applicable to
/// the selected recovery provider. This is not proof of a rejected account
/// and must not be reclassified as a generic Obscura refresh failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProviderSnapshotNoApplicableMaterialError;

impl std::fmt::Display for ProviderSnapshotNoApplicableMaterialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider_session_no_applicable_material")
    }
}

impl std::error::Error for ProviderSnapshotNoApplicableMaterialError {}

/// Providers whose replay drops genuinely expired cookies instead of failing
/// the whole restore. Gemini and Qwen joined the recovery providers for their
/// bring-up (#2083): a stale saved session must read as "no live material",
/// not as an opaque cookie-restore failure.
fn expiry_aware_replay(provider: &str) -> bool {
    matches!(provider, "chatgpt" | "metaai" | "gemini" | "qwen")
}

/// Plan replay without mutating saved credentials or the shared cookie jar.
/// Expired cookies are not credentials to restore. Only the two recovery
/// providers opt into expiry-aware replay; malformed metadata still fails closed.
fn planned_cookie_replay(
    file: &SessionFile,
    provider: &str,
    now_epoch: f64,
) -> Result<(Vec<Cookie>, usize)> {
    let expiry_aware = expiry_aware_replay(provider);
    // A genuinely expired ancillary cookie is never reintroduced to the
    // active provider jar. Discard it before validating the fields that
    // would only matter when constructing a Set-Cookie header. Otherwise
    // an obsolete malformed entry could block usable nonexpired sessions.
    // NaN/nonfinite/negative expiry is NOT a genuine expired cookie and
    // still fails through validate_browser_metadata below.
    let expired = |cookie: &Cookie| {
        cookie
            .expires
            .is_some_and(|expiry| expiry >= 0.0 && expiry <= now_epoch)
    };
    let invalid = file
        .cookies
        .iter()
        .filter(|cookie| {
            cookie_domain_allowed(provider, &cookie.domain)
                && !(expiry_aware && expired(cookie))
                && (!restored_cookie_fields_safe(cookie)
                    || cookie.validate_browser_metadata().is_err())
        })
        .count();
    ensure_cookie_restore_complete(invalid)?;
    let candidates: Vec<Cookie> = file
        .cookies
        .iter()
        .filter(|cookie| {
            // ChatGPT/Meta AI replay is provider-scoped. Do not copy unrelated
            // credential values into the plan or count foreign scope twins as
            // this provider's normalization. Deferred adapters retain legacy
            // inclusion so their existing restore ordering stays unchanged.
            if expiry_aware && !cookie_domain_allowed(provider, &cookie.domain) {
                return false;
            }
            !expiry_aware || !expired(cookie)
        })
        .cloned()
        .collect();
    if expiry_aware {
        let had_expired = file
            .cookies
            .iter()
            .any(|cookie| cookie_domain_allowed(provider, &cookie.domain) && expired(cookie));
        let has_live = candidates
            .iter()
            .any(|cookie| cookie_domain_allowed(provider, &cookie.domain));
        // A previously captured first-party origin-storage snapshot may
        // still be replayable even when its ancillary cookies expired. This
        // is only candidate material, never authentication proof.
        anyhow::ensure!(
            !had_expired || has_live || !file.local_storage.is_empty(),
            "no live provider cookies remain in saved session"
        );
        // Isolated staging already rejects an inapplicable candidate, but the
        // startup/lazy/refresh callers can invoke direct cookie restore. A
        // saved snapshot containing no applicable material must not yield a
        // vacuous "restored" result and activate an anonymous provider page.
        if !has_live && file.local_storage.is_empty() {
            return Err(ProviderSnapshotNoApplicableMaterialError.into());
        }
    }
    ensure_unambiguous_same_scope_cookie_values(&candidates, provider)?;
    let (cookies, dropped) = resolve_cookie_scope_duplicates(&candidates);
    let invalid = cookies
        .iter()
        .filter(|cookie| cookie_domain_allowed(provider, &cookie.domain) && expired(cookie))
        .count();
    ensure_cookie_restore_complete(invalid)?;
    Ok((cookies, dropped))
}

/// Validate the complete replay plan before any shared-jar mutation.
pub(crate) fn preflight_cookie_restore(file: &SessionFile, provider: &str) -> Result<()> {
    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    planned_cookie_replay(file, provider, now_epoch).map(|_| ())
}

/// Build one Set-Cookie restore header without exposing its credential value in
/// logs. Chrome reports expirationDate as Unix seconds; Max-Age preserves the
/// remaining lifetime, while absence of expiry keeps session cookies ephemeral.
fn cookie_restore_header(cookie: &Cookie, now_epoch: f64) -> Result<Zeroizing<String>> {
    cookie.validate_browser_metadata()?;
    if !restored_cookie_fields_safe(cookie) {
        anyhow::bail!("provider cookie has invalid persisted fields");
    }
    let mut header = Zeroizing::new(format!("{}={}", cookie.name, cookie.value));
    if cookie.domain.starts_with('.') && !cookie_has_prefix(&cookie.name, "__Host-") {
        header.push_str(&format!("; Domain={}", cookie.domain));
    }
    header.push_str(&format!("; Path={}", cookie.path));
    if cookie.secure {
        header.push_str("; Secure");
    }
    if cookie.http_only {
        header.push_str("; HttpOnly");
    }
    if let Some(same_site) = cookie.same_site.as_deref() {
        header.push_str("; SameSite=");
        header.push_str(same_site);
    }
    if let Some(expiry) = cookie.expires.filter(|expiry| *expiry >= 0.0) {
        if expiry <= now_epoch {
            anyhow::bail!("provider session cookie expired before restoration");
        }
        let remaining = ((expiry - now_epoch).ceil().min(i64::MAX as f64) as i64).max(1);
        header.push_str(&format!("; Max-Age={remaining}"));
    }
    Ok(header)
}

#[cfg(test)]
mod replay_fidelity_limits_tests {
    use super::*;

    fn scoped(domain: &str, path: &str) -> Cookie {
        Cookie {
            name: "fixture".into(),
            value: "secret=do-not-log".into(),
            domain: domain.into(),
            path: path.into(),
            secure: true,
            http_only: true,
            expires: None,
            same_site: None,
        }
    }

    #[test]
    fn host_only_and_domain_twins_are_reported_as_normalized() {
        let source = vec![scoped("chatgpt.com", "/"), scoped(".chatgpt.com", "/")];
        let (resolved, dropped) = resolve_cookie_scope_duplicates(&source);
        assert_eq!(dropped, 1);
        assert_eq!(resolved.len(), 1);
        let evidence = replay_fidelity_limits(&source, dropped);
        assert_eq!(evidence.scope, "scope_normalized");
        assert_eq!(evidence.expiry, "expiry_not_provided");
        assert_eq!(evidence.same_site, "same_site_not_provided");
    }

    #[test]
    fn same_names_with_distinct_paths_remain_distinct() {
        let source = vec![
            scoped(".chatgpt.com", "/"),
            scoped(".chatgpt.com", "/settings"),
        ];
        let (resolved, dropped) = resolve_cookie_scope_duplicates(&source);
        assert_eq!(resolved.len(), 2);
        assert_eq!(dropped, 0);
        assert_eq!(
            replay_fidelity_limits(&source, dropped).scope,
            "no_scope_normalization_observed"
        );
    }

    #[test]
    fn explicit_expiry_and_same_site_cannot_be_confirmed_by_current_jar() {
        let mut cookie = scoped(".chatgpt.com", "/");
        cookie.expires = Some(2_000_000_000.0);
        cookie.same_site = Some("Strict".into());
        let evidence = replay_fidelity_limits(&[cookie], 0);
        assert_eq!(evidence.expiry, "expiry_unobservable_in_jar_readback");
        assert_eq!(evidence.same_site, "same_site_unobservable_in_jar_readback");
    }

    #[test]
    fn evidence_never_contains_credential_fields() {
        let mut cookie = scoped(".chatgpt.com", "/private");
        cookie.value = "private-cookie-bearer-token".into();
        cookie.name = "private-cookie-name".into();
        let evidence = replay_fidelity_limits(&[cookie], 0);
        let redacted = format!(
            "{}:{}:{}",
            evidence.scope, evidence.expiry, evidence.same_site
        );
        assert!(!redacted.contains("private"));
        assert!(!redacted.contains("bearer"));
        assert!(!redacted.contains(".chatgpt.com"));
    }
}

#[cfg(test)]
mod restored_cookie_attribute_tests {
    use super::*;

    fn sample() -> Cookie {
        Cookie {
            name: "synthetic".into(),
            value: "not-a-real-session".into(),
            domain: ".google.com".into(),
            path: "/".into(),
            secure: true,
            http_only: true,
            expires: Some(1_700_000_120.0),
            same_site: Some("None".into()),
        }
    }

    #[test]
    fn same_site_and_remaining_expiry_survive_restore_header_construction() {
        let header = cookie_restore_header(&sample(), 1_700_000_000.0).unwrap();
        assert!(header.contains("; Domain=.google.com"));
        assert!(header.contains("; SameSite=None"));
        assert!(header.contains("; Max-Age=120"));
        let mut session_cookie = sample();
        session_cookie.expires = None;
        session_cookie.same_site = Some("Strict".into());
        let header = cookie_restore_header(&session_cookie, 1_700_000_000.0).unwrap();
        assert!(header.contains("; SameSite=Strict"));
        assert!(!header.contains("Max-Age="));
    }

    #[test]
    fn invalid_and_expired_metadata_cannot_construct_restored_credentials() {
        let mut expired = sample();
        expired.expires = Some(1_699_999_999.0);
        assert!(cookie_restore_header(&expired, 1_700_000_000.0).is_err());
        let mut insecure = sample();
        insecure.secure = false;
        assert!(cookie_restore_header(&insecure, 1_700_000_000.0).is_err());
        let mut unknown = sample();
        unknown.same_site = Some("NotValid".into());
        assert!(cookie_restore_header(&unknown, 1_700_000_000.0).is_err());
    }
}

/// Readback from this pinned Obscura CookieStore has no expiry/SameSite
/// fields. A successful six-field jar match is not full replay parity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReplayFidelityLimits {
    scope: &'static str,
    scope_readback: &'static str,
    expiry: &'static str,
    same_site: &'static str,
}

fn replay_fidelity_limits(source: &[Cookie], normalized_count: usize) -> ReplayFidelityLimits {
    ReplayFidelityLimits {
        scope: if normalized_count > 0 {
            "scope_normalized"
        } else {
            "no_scope_normalization_observed"
        },
        // Pinned Obscura get_all() normalizes the leading-dot Domain marker:
        // a successful readback cannot certify host-only vs Domain delivery.
        scope_readback: if source.is_empty() {
            "no_cookie_scope_to_compare"
        } else {
            "host_only_domain_scope_unobservable_in_jar_readback"
        },
        expiry: if source.iter().any(|cookie| cookie.expires.is_some()) {
            "expiry_unobservable_in_jar_readback"
        } else {
            "expiry_not_provided"
        },
        same_site: if source.iter().any(|cookie| cookie.same_site.is_some()) {
            "same_site_unobservable_in_jar_readback"
        } else {
            "same_site_not_provided"
        },
    }
}

/// Only verifies six-field *material presence* in the pinned Obscura jar.
/// Domain-scoped and host-only cookies are indistinguishable on its get_all()
/// readback, so normalizing DNS here is a compatibility check, NEVER proof
/// that the browser restored the original delivery scope.
fn restored_cookie_material_matches(expected: &Cookie, actual: &Cookie) -> bool {
    expected.name == actual.name
        && expected.value == actual.value
        && expected
            .domain
            .trim_start_matches('.')
            .eq_ignore_ascii_case(actual.domain.trim_start_matches('.'))
        && expected.path == actual.path
        && expected.secure == actual.secure
        && expected.http_only == actual.http_only
}

#[cfg(test)]
mod restored_cookie_readback_scope_tests {
    use super::*;

    fn cookie(domain: &str) -> Cookie {
        Cookie {
            name: "synthetic-session".into(),
            value: "synthetic-secret-bearer".into(),
            domain: domain.into(),
            path: "/".into(),
            secure: true,
            http_only: true,
            expires: None,
            same_site: None,
        }
    }

    #[test]
    fn readback_material_match_does_not_certify_host_only_vs_domain_scope() {
        let host = cookie("chatgpt.com");
        let scoped = cookie(".chatgpt.com");
        assert!(restored_cookie_material_matches(&host, &host));
        assert!(restored_cookie_material_matches(&scoped, &scoped));
        assert!(restored_cookie_material_matches(&host, &scoped));
        assert!(restored_cookie_material_matches(&scoped, &host));

        let same_host_different_case = cookie("CHATGPT.COM");
        assert!(restored_cookie_material_matches(
            &host,
            &same_host_different_case
        ));
        assert_eq!(
            replay_fidelity_limits(&[host, scoped], 0).scope_readback,
            "host_only_domain_scope_unobservable_in_jar_readback"
        );
        assert_eq!(
            replay_fidelity_limits(&[], 0).scope_readback,
            "no_cookie_scope_to_compare"
        );
    }

    #[test]
    fn pinned_obscura_cookie_jar_readback_does_not_prove_original_scope() {
        // Separate disposable browsers avoid the pinned jar's normalized
        // name/domain/path collision, and require no provider login/network.
        let host = Browser::builder().stealth(false).build().unwrap();
        let domain = Browser::builder().stealth(false).build().unwrap();
        host.cookies()
            .set(
                "synthetic-session=synthetic-secret-bearer; Path=/; Secure; HttpOnly",
                "https://chatgpt.com/",
            )
            .unwrap();
        domain
            .cookies()
            .set(
                "synthetic-session=synthetic-secret-bearer; Domain=.chatgpt.com; Path=/; Secure; HttpOnly",
                "https://chatgpt.com/",
            )
            .unwrap();
        let host_readback: Vec<Cookie> = host
            .cookies()
            .get_all()
            .into_iter()
            .map(Cookie::from)
            .collect();
        let domain_readback: Vec<Cookie> = domain
            .cookies()
            .get_all()
            .into_iter()
            .map(Cookie::from)
            .collect();
        assert_eq!(host_readback.len(), 1);
        assert_eq!(domain_readback.len(), 1);
        // The pinned jar's readback of a Domain cookie can retain or omit
        // the leading dot depending on its internal storage path. Domain
        // spelling is not evidence that the original host-only/Domain scope
        // was preserved. Check only the comparable normalized host, while
        // reporting the original delivery scope as unobservable.
        assert_eq!(
            host_readback[0].domain.trim_start_matches('.'),
            domain_readback[0].domain.trim_start_matches('.')
        );
        assert!(restored_cookie_material_matches(
            &cookie("chatgpt.com"),
            &host_readback[0]
        ));
        assert!(restored_cookie_material_matches(
            &cookie(".chatgpt.com"),
            &domain_readback[0]
        ));
        assert_eq!(
            replay_fidelity_limits(&[cookie(".chatgpt.com")], 0).scope_readback,
            "host_only_domain_scope_unobservable_in_jar_readback"
        );
    }

    #[test]
    fn readback_requires_exact_name_path_value_and_security_flags() {
        let expected = cookie(".chatgpt.com");
        let mut actual = expected.clone();
        actual.name = "different-name".into();
        assert!(!restored_cookie_material_matches(&expected, &actual));
        actual = expected.clone();
        actual.path = "/other".into();
        assert!(!restored_cookie_material_matches(&expected, &actual));
        actual = expected.clone();
        actual.value = "other-synthetic-secret".into();
        assert!(!restored_cookie_material_matches(&expected, &actual));
        actual = expected.clone();
        actual.secure = false;
        assert!(!restored_cookie_material_matches(&expected, &actual));
        actual = expected.clone();
        actual.http_only = false;
        assert!(!restored_cookie_material_matches(&expected, &actual));
        assert!(restored_cookie_material_matches(&expected, &expected));
    }
}

/// Providers whose Cloudflare bot-management cookies are not replayed into
/// Obscura (#810, #2182). Those cookies attest that the owner's Chrome passed
/// a bot check; replayed from a different client they no longer match it, and
/// on Le Chat every app script was then challenged. Obscura presents itself
/// as itself and receives its own, or a visible challenge the gateway reports.
const PROVIDERS_WITHOUT_REPLAYED_BOT_CLEARANCE: &[&str] = &["mistral"];

/// Cloudflare bot-management cookie names (clearance, bot score, challenge
/// state). Sign-in cookies are never matched.
fn is_bot_management_cookie(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "cf_clearance" || name == "__cf_bm" || name.starts_with("cf_chl_")
}

fn skips_replayed_bot_clearance(provider: &str, name: &str) -> bool {
    PROVIDERS_WITHOUT_REPLAYED_BOT_CLEARANCE.contains(&provider) && is_bot_management_cookie(name)
}

/// Restore step 1 (BEFORE goto): put the saved cookies into the browser's
/// cookie store so the first navigation is already authenticated.
pub fn restore_cookies(browser: &Browser, file: &SessionFile, provider: &str) -> Result<()> {
    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let (cookies, dropped) = planned_cookie_replay(file, provider, now_epoch)?;
    let store = browser.cookies();
    let coverage = provider_replay_material_coverage(file, provider, now_epoch);
    // This is not a verification verdict. A successful restore can still
    // have zero in-scope provider cookies, especially in legacy snapshots.
    tracing::debug!(
        provider,
        category = coverage.category(),
        eligible_cookies = coverage.eligible_cookies,
        excluded_cookies = coverage.excluded_cookies,
        invalid_provider_cookies = coverage.invalid_provider_cookies,
        normalized_scopes = coverage.normalized_scopes,
        observed_storage_entries = coverage.observed_storage_entries,
        "provider snapshot material coverage before cookie replay"
    );
    let mut failed_writes = 0usize;
    let mut skipped_bot_clearance = 0usize;
    let mut expected_restores = Vec::new();
    // Active-provider fidelity describes only the cookies selected for that
    // provider. Preserve the historical full-source diagnostic for deferred
    // providers, whose replay planning remains intentionally unchanged.
    let fidelity = if matches!(provider, "chatgpt" | "metaai") {
        replay_fidelity_limits(&cookies, dropped)
    } else {
        replay_fidelity_limits(&file.cookies, dropped)
    };
    if dropped > 0 {
        // Counts only: cookie names, domains and values are credentials.
        tracing::info!(
            provider,
            cookies_dropped = dropped,
            "resolved duplicate provider cookie scopes before restore"
        );
    }
    if !file.cookies.is_empty() {
        // Fixed labels only. Never log cookie names, domains, expiry times,
        // values or stable hashes. This cannot establish valid account login.
        tracing::debug!(
            provider,
            scope = fidelity.scope,
            scope_readback = fidelity.scope_readback,
            expiry = fidelity.expiry,
            same_site = fidelity.same_site,
            "provider cookie replay fidelity is partially unobservable"
        );
    }
    for c in &cookies {
        // Session files are local files and may have been edited or created by
        // an older version. Apply the same provider-domain allowlist at restore
        // time, not just when saving, to avoid cross-provider cookie injection.
        if !cookie_domain_allowed(provider, &c.domain) {
            tracing::warn!(
                provider,
                "skipping cookie outside provider domain allowlist"
            );
            continue;
        }
        if skips_replayed_bot_clearance(provider, &c.name) {
            skipped_bot_clearance += 1;
            continue;
        }
        if !restored_cookie_fields_safe(c) {
            failed_writes += 1;
            tracing::warn!(
                provider,
                "provider session cookie has invalid persisted fields"
            );
            continue;
        }
        // Keep the temporary credential header in zeroizing memory. Metadata
        // was preflighted before any writes; still fail closed if it expires
        // between preflight and restoration.
        let s = match cookie_restore_header(c, now_epoch) {
            Ok(header) => header,
            Err(_) => {
                failed_writes += 1;
                continue;
            }
        };
        let url = if c.domain.is_empty() {
            "https://localhost/".to_string()
        } else {
            format!(
                "https://{}{}",
                c.domain.trim_start_matches('.'),
                if c.path.is_empty() {
                    "/".to_string()
                } else {
                    c.path.clone()
                }
            )
        };
        if store.set(&s, &url).is_err() {
            failed_writes += 1;
            tracing::warn!(provider, "provider session cookie restore failed");
        } else {
            expected_restores.push(c);
        }
    }
    if skipped_bot_clearance > 0 {
        // Count only: cookie names and values stay private.
        tracing::info!(
            provider,
            skipped_bot_clearance,
            "browser bot-management cookies not replayed into Obscura"
        );
    }
    // set() only validates the URL; jar policy can silently discard a cookie.
    // Verify material presence before reporting jar application. The pinned
    // jar does NOT expose host-only/Domain scope parity, expiry or SameSite.
    // Our Cookie wrapper zeroizes the temporary readback values on drop.
    let restored: Vec<Cookie> = store.get_all().into_iter().map(Cookie::from).collect();
    for cookie in expected_restores {
        if !restored
            .iter()
            .any(|actual| restored_cookie_material_matches(cookie, actual))
        {
            failed_writes += 1;
        }
    }
    ensure_cookie_restore_complete(failed_writes)
}

/// Restore step 2 (AFTER goto): localStorage is origin-scoped, so it can
/// only be injected once the page sits on the provider origin.
fn local_storage_restore_script(key: &str, value: &str) -> Option<Zeroizing<String>> {
    local_storage_restore_script_with_origin(key, value, None)
}

/// The active-provider variant checks the actual page JS origin *inside the
/// same evaluation* as setItem. A page-level URL check alone can race with a
/// redirect between the host's navigation observation and this evaluation.
fn local_storage_restore_script_with_origin(
    key: &str,
    value: &str,
    expected_origin: Option<&str>,
) -> Option<Zeroizing<String>> {
    // Serialized localStorage values may contain access tokens. Zeroize both
    // intermediate JSON literals and the final script after page evaluation.
    let key = Zeroizing::new(serde_json::to_string(key).ok()?);
    let value = Zeroizing::new(serde_json::to_string(value).ok()?);
    let guard = if let Some(origin) = expected_origin {
        let expected = serde_json::to_string(origin).ok()?;
        format!("if (location.origin !== {expected}) return false; ")
    } else {
        String::new()
    };
    // A setter which does not throw can still silently drop or alter the
    // value. Read it back within the same JS evaluation and return only an
    // equality boolean, never a key or credential-bearing value.
    Some(Zeroizing::new(format!(
        "(() => {{ try {{ {guard}const key = {}; const value = {}; localStorage.setItem(key, value); return localStorage.getItem(key) === value; }} catch (_error) {{ return false; }} }})()",
        key.as_str(),
        value.as_str()
    )))
}

fn restore_local_storage_inner(
    page: &Page,
    file: &SessionFile,
    expected_origin: Option<&str>,
) -> Result<()> {
    for (k, v) in &file.local_storage {
        let script = match expected_origin {
            Some(origin) => local_storage_restore_script_with_origin(k, v, Some(origin)),
            None => local_storage_restore_script(k, v),
        }
        .ok_or_else(|| {
            anyhow::anyhow!("failed to serialize provider localStorage restore script")
        })?;
        let restored = page.evaluate(&script);
        if restored != serde_json::Value::Bool(true) {
            return Err(anyhow::anyhow!(
                "failed to restore provider localStorage entry"
            ));
        }
    }
    Ok(())
}

/// Active-provider replay must never write credential-bearing storage to a
/// redirected/foreign document. The caller additionally validates the host
/// Page URL before this call; each in-page script independently validates the
/// *current* origin just before writing. No origin or storage values appear
/// in error output.
pub fn restore_local_storage_for_origin(
    page: &Page,
    file: &SessionFile,
    expected_origin: &str,
) -> Result<()> {
    if !expected_origin.starts_with("https://") {
        anyhow::bail!("provider_storage_origin_mismatch");
    }
    restore_local_storage_inner(page, file, Some(expected_origin))
}

pub fn restore_local_storage(page: &Page, file: &SessionFile) -> Result<()> {
    restore_local_storage_inner(page, file, None)
}

#[cfg(test)]
mod local_storage_snapshot_tests {
    use super::*;

    #[test]
    fn parses_valid_local_storage_string_map() {
        let value = serde_json::json!({"theme": "dark", "locale": "en-US"});
        let parsed = parse_local_storage_snapshot(value).unwrap();
        assert_eq!(parsed.get("theme").map(String::as_str), Some("dark"));
        assert_eq!(parsed.get("locale").map(String::as_str), Some("en-US"));
    }

    #[test]
    fn rejects_invalid_local_storage_snapshot_instead_of_silently_emptying_it() {
        for invalid in [
            serde_json::json!(["unexpected"]),
            serde_json::json!({"theme": 42}),
            serde_json::json!({"access_token": 1234567890123456_u64}),
            serde_json::json!({"secret-key": {"bearer":"synthetic-private-secret"}}),
        ] {
            let err = parse_local_storage_snapshot(invalid).unwrap_err();
            assert_eq!(err.to_string(), "provider_local_storage_snapshot_invalid");
            let diagnostic = format!("{err:#}");
            for sensitive in [
                "access_token",
                "1234567890123456",
                "secret-key",
                "synthetic-private-secret",
                "bearer",
                "unexpected",
            ] {
                assert!(!diagnostic.contains(sensitive));
            }
        }
    }

    #[test]
    fn reserved_keys_keep_their_exact_values_in_valid_local_storage() {
        let valid = serde_json::json!({
            "__proto__":"synthetic-private-value",
            "constructor":"synthetic-other-value",
            "prototype":"kept",
        });
        let parsed = parse_local_storage_snapshot(valid).unwrap();
        assert_eq!(
            parsed.get("__proto__").map(String::as_str),
            Some("synthetic-private-value")
        );
        assert_eq!(
            parsed.get("constructor").map(String::as_str),
            Some("synthetic-other-value")
        );
        assert_eq!(parsed.get("prototype").map(String::as_str), Some("kept"));
    }
}

#[cfg(test)]
mod session_file_read_tests {
    use super::*;

    #[test]
    fn missing_session_file_returns_none() {
        let dir = std::env::temp_dir().join(format!(
            "chat-gateway-session-read-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let result = load_session_file_from_path(&dir.join("missing.json"));
        std::fs::remove_dir_all(dir).unwrap();
        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn malformed_session_file_returns_error() {
        let dir = std::env::temp_dir().join(format!(
            "chat-gateway-session-invalid-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("invalid.json");
        std::fs::write(&path, b"not-json").unwrap();
        let result = load_session_file_from_path(&path);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod replay_storage_origin_tests {
    use super::*;

    fn snapshot() -> SessionFile {
        serde_json::from_value(serde_json::json!({
            "ts": "synthetic",
            "local_storage": {"secret-key": "private-storage-bearer-never-output"},
            "cookies": []
        }))
        .unwrap()
    }

    #[test]
    fn origin_check_precedes_storage_write_in_secret_bearing_script() {
        let script = local_storage_restore_script_with_origin(
            "token\\nquoted",
            "private-storage-bearer-never-output\\\" );fetch('https://evil.example')",
            Some("https://chatgpt.com"),
        )
        .unwrap();
        let guard = script.find("location.origin !==").unwrap();
        let write = script.find("localStorage.setItem(").unwrap();
        assert!(guard < write);
        assert!(script.contains("https://chatgpt.com"));
        assert!(script.contains(&serde_json::to_string("token\\nquoted").unwrap()));
        assert!(script.contains("return false"));
    }

    #[tokio::test]
    async fn foreign_or_opaque_page_never_receives_replayed_storage_values() {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<body>foreign-opaque-fixture</body>")
            .await
            .unwrap();
        let error = restore_local_storage_for_origin(&page, &snapshot(), "https://chatgpt.com")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "failed to restore provider localStorage entry"
        );
        assert!(!error.to_string().contains("private-storage"));
        let invalid = restore_local_storage_for_origin(&page, &snapshot(), "null").unwrap_err();
        assert_eq!(invalid.to_string(), "provider_storage_origin_mismatch");
    }
}

#[cfg(test)]
mod replay_storage_readback_tests {
    use super::*;
    use serde_json::{json, Value};

    fn synthetic_snapshot() -> SessionFile {
        serde_json::from_value(json!({
            "ts": "synthetic",
            "local_storage": {
                "fixture-token": "private-storage-value-do-not-log"
            },
            "cookies": []
        }))
        .unwrap()
    }

    async fn mock_storage_page() -> (obscura_core::Browser, Page) {
        let browser = obscura_core::Browser::builder()
            .stealth(false)
            .build()
            .unwrap();
        let mut page = browser.new_page().await.unwrap();
        page.goto("data:text/html,<body>storage-fixture</body>")
            .await
            .unwrap();
        (browser, page)
    }

    fn install_storage_shim(page: &Page, implementation: &str) {
        let script = format!(
            "(() => {{ Object.defineProperty(globalThis, 'localStorage', {{ configurable: true, value: {{ {implementation} }} }}); return typeof localStorage.getItem === 'function'; }})()"
        );
        assert_eq!(page.evaluate(&script), Value::Bool(true));
    }

    #[tokio::test]
    async fn readback_accepts_a_real_same_document_string_roundtrip() {
        let (_owner, page) = mock_storage_page().await;
        install_storage_shim(
            &page,
            "setItem(k,v) { this.saved = {k:String(k),v:String(v)}; }, getItem(k) { return this.saved?.k === String(k) ? this.saved.v : null; }",
        );
        restore_local_storage(&page, &synthetic_snapshot()).unwrap();
        assert_eq!(
            page.evaluate("localStorage.getItem('fixture-token')"),
            json!("private-storage-value-do-not-log")
        );
    }

    #[tokio::test]
    async fn noop_corrupted_and_throwing_readbacks_fail_with_fixed_error() {
        for implementation in [
            "setItem(_k,_v) {}, getItem(_k) { return null; }",
            "setItem(k,v) { this.saved = String(v)+'-tampered'; }, getItem(_k) { return this.saved; }",
            "setItem(k,v) { this.saved = String(v); }, getItem(_k) { throw new Error('private-js-message'); }",
        ] {
            let (_owner, page) = mock_storage_page().await;
            install_storage_shim(&page, implementation);
            let error = restore_local_storage(&page, &synthetic_snapshot()).unwrap_err();
            assert_eq!(error.to_string(), "failed to restore provider localStorage entry");
            assert!(!error.to_string().contains("private"));
            assert!(!error.to_string().contains("fixture-token"));
        }
    }

    #[tokio::test]
    async fn wrong_origin_rejects_before_even_a_mocked_storage_setter_runs() {
        let (_owner, page) = mock_storage_page().await;
        install_storage_shim(
            &page,
            "setItem(k,v) { globalThis.__writes = (globalThis.__writes || 0) + 1; }, getItem(_k) { return 'untrusted'; }",
        );
        let error =
            restore_local_storage_for_origin(&page, &synthetic_snapshot(), "https://chatgpt.com")
                .unwrap_err();
        assert_eq!(
            error.to_string(),
            "failed to restore provider localStorage entry"
        );
        assert_eq!(
            page.evaluate("globalThis.__writes || 0").as_f64(),
            Some(0.0)
        );
    }

    #[test]
    fn guard_before_both_set_and_get_with_json_literal_escaped_credentials() {
        let key = "key\\\";globalThis.__pwned=true;//";
        let value = "private\\nsecret\\\";fetch('https://bad.example')//";
        let script =
            local_storage_restore_script_with_origin(key, value, Some("https://chatgpt.com"))
                .unwrap();
        let guard = script.find("location.origin !==").unwrap();
        let setter = script.find("localStorage.setItem").unwrap();
        let getter = script.find("localStorage.getItem").unwrap();
        assert!(guard < setter && setter < getter);
        assert!(script.contains(&serde_json::to_string(key).unwrap()));
        assert!(script.contains(&serde_json::to_string(value).unwrap()));
        assert!(script.contains("=== value"));
    }
}

#[cfg(test)]
mod local_storage_script_tests {
    use super::*;

    #[test]
    fn restore_script_uses_json_string_literals_for_keys_and_values() {
        let key = "key\"\\\n雪";
        let value = "\");alert(1);//\nline two\\tail";
        let script = local_storage_restore_script(key, value).unwrap();

        assert!(script.contains(&serde_json::to_string(key).unwrap()));
        assert!(script.contains(&serde_json::to_string(value).unwrap()));
        assert!(script.contains("localStorage.setItem("));
        assert!(script.contains("return localStorage.getItem(key) === value"));
        assert!(script.contains("return false"));
        assert!(script.contains("catch"));
        assert!(script.ends_with(")"));
    }

    #[test]
    fn restore_script_keeps_injection_shaped_values_inside_json_literal() {
        let value = "\");fetch('https://attacker.example')//";
        let script = local_storage_restore_script("session", value).unwrap();
        let literal = serde_json::to_string(value).unwrap();

        assert!(script.contains(&literal));
        assert_eq!(serde_json::from_str::<String>(&literal).unwrap(), value);
    }
}

#[cfg(test)]
mod cookie_scope_tests {
    use super::*;

    fn cookie(name: &str, value: &str, path: &str) -> Cookie {
        Cookie {
            name: name.to_string(),
            value: value.to_string(),
            domain: ".chatgpt.com".to_string(),
            path: path.to_string(),
            secure: true,
            http_only: true,
            expires: None,
            same_site: None,
        }
    }

    #[test]
    fn each_unsafe_cookie_field_has_its_own_fixed_reason() {
        assert_eq!(restored_cookie_field_problem(&cookie("s", "v", "/")), None);
        // Chrome keeps commas, inner spaces and backslashes in values (#2176).
        for value in ["a,b", "two words", "back\\slash", "{\"k\":1,\"v\":2}"] {
            assert_eq!(
                restored_cookie_field_problem(&cookie("s", value, "/")),
                None,
                "{value}"
            );
        }
        let cases = [
            (cookie("bad name", "v", "/"), "cookie_name_invalid"),
            (cookie("s", "a;b", "/"), "cookie_value_charset_invalid"),
            (cookie("s", "a\tb", "/"), "cookie_value_charset_invalid"),
            (cookie("s", "caf\u{e9}", "/"), "cookie_value_non_ascii"),
            (cookie("s", " padded", "/"), "cookie_value_padded"),
            (cookie("s", "v", "relative"), "cookie_path_invalid"),
            (cookie("__Host-s", "v", "/"), "cookie_prefix_rule_broken"),
        ];
        for (item, reason) in cases {
            assert_eq!(restored_cookie_field_problem(&item), Some(reason));
            assert!(!restored_cookie_fields_safe(&item));
        }
    }

    #[test]
    fn cookie_expiration_preserves_secure_cookie_prefix_requirements() {
        let mut host_cookie = cookie("__Host-session", "value", "/");
        host_cookie.domain = "chatgpt.com".to_string();
        assert!(cookie_expiration_header(&host_cookie)
            .unwrap()
            .contains("Max-Age=0; Path=/; Secure"));
        host_cookie.path = "/nested".to_string();
        assert!(cookie_expiration_header(&host_cookie).is_err());

        let mut secure_cookie = cookie("__Secure-session", "value", "/");
        secure_cookie.secure = false;
        assert!(cookie_expiration_header(&secure_cookie).is_err());
    }

    #[test]
    fn implicit_root_browser_cookie_can_be_revoked_without_relaxing_restore_policy() {
        let mut item = cookie("session", "private-value", "/");
        item.domain = "google.com".into();
        item.path.clear();
        assert!(!restored_cookie_fields_safe(&item));
        let expired = cookie_expiration_header(&item).unwrap();
        assert!(expired.starts_with("session=; Max-Age=0; Path=/"));
        assert!(!expired.contains("private-value"));
        assert!(
            !expired.contains("Domain="),
            "host-only scope must remain host-only"
        );

        item.name = "__Host-session".into();
        assert!(
            cookie_expiration_header(&item).is_err(),
            "__Host- requires explicit Path=/"
        );
        item.path = "/safe; Domain=.google.com".into();
        item.name = "session".into();
        assert!(
            cookie_expiration_header(&item).is_err(),
            "attribute injection must fail closed"
        );
    }

    #[test]
    fn malformed_dns_domains_cannot_be_used_for_provider_cookie_headers() {
        for domain in [
            ".bad\\r\\n.google.com",
            ".bad\\n.google.com",
            ".bad;HttpOnly.google.com",
            "..google.com",
            "google.com.",
            "bad..google.com",
            "bad_.google.com",
            "-bad.google.com",
            "bad-.google.com",
            "google.com:443",
            "google.com/redirect",
        ] {
            let mut item = cookie("fixture", "synthetic", "/");
            item.domain = domain.to_string();
            assert!(!cookie_domain_allowed("gemini", domain), "{domain:?}");
            assert!(!restored_cookie_fields_safe(&item), "{domain:?}");
            assert!(cookie_restore_header(&item, 1_700_000_000.0).is_err());
        }
        for domain in [".google.com", "gemini.google.com", "GOOGLE.COM"] {
            let mut item = cookie("fixture", "synthetic", "/");
            item.domain = domain.to_string();
            assert!(cookie_domain_allowed("gemini", domain), "{domain:?}");
            assert!(restored_cookie_fields_safe(&item), "{domain:?}");
        }
    }

    #[test]
    fn restored_cookie_fields_reject_injection_and_malformed_paths() {
        assert!(restored_cookie_fields_safe(&cookie(
            "__Secure-session",
            "abc_123-xyz",
            "/"
        )));
        assert!(!restored_cookie_fields_safe(&cookie(
            "bad;name", "value", "/"
        )));
        assert!(!restored_cookie_fields_safe(&cookie(
            "session",
            "value; Secure",
            "/"
        )));
        assert!(!restored_cookie_fields_safe(&cookie(
            "session",
            "value\r\nX-Evil: yes",
            "/"
        )));
        assert!(!restored_cookie_fields_safe(&cookie(
            "session",
            "value",
            "relative/path"
        )));
        assert!(!restored_cookie_fields_safe(&cookie(
            "session",
            "value",
            "/safe\r\nInjected: yes"
        )));
    }

    #[test]
    fn cookie_free_relay_capture_is_rejected_before_vault_persistence() {
        let file = SessionFile {
            cookies: Vec::new(),
            local_storage: HashMap::new(),
            ts: "synthetic".into(),
        };
        let error = import_relay_session("gemini", &file).unwrap_err();
        assert!(error.downcast_ref::<RelayMissingCookiesError>().is_some());
        assert_eq!(
            error.to_string(),
            "relay session has no provider cookies; complete login before linking"
        );
        // No host, cookie names, values, or vault paths are in this error.
        assert!(!error.to_string().contains("token"));
    }

    #[test]
    fn two_different_credentials_for_one_exact_scope_are_rejected_before_import_or_restore() {
        let mut first = cookie("fixture", "private-first", "/");
        first.domain = ".google.com".into();
        let mut second = first.clone();
        second.value = "private-second".into();
        second.domain = ".GOOGLE.COM".into();
        let file = SessionFile {
            cookies: vec![first, second],
            local_storage: HashMap::new(),
            ts: "synthetic".into(),
        };
        let restore = preflight_cookie_restore(&file, "gemini").unwrap_err();
        assert_eq!(
            restore.to_string(),
            "relay session snapshot rejected: conflicting_cookie_values"
        );
        let import = import_relay_session("gemini", &file).unwrap_err();
        assert_eq!(import.to_string(), restore.to_string());
        assert!(!import.to_string().contains("private-first"));
        assert!(!import.to_string().contains("private-second"));
    }

    #[test]
    fn same_value_duplicates_and_distinct_host_domain_scopes_remain_supported() {
        let mut domain = cookie("fixture", "synthetic-domain", "/");
        domain.domain = ".google.com".into();
        let same = domain.clone();
        let mut host = domain.clone();
        host.domain = "google.com".into();
        host.value = "synthetic-host".into();
        let file = SessionFile {
            cookies: vec![domain, same, host],
            local_storage: HashMap::new(),
            ts: "synthetic".into(),
        };
        assert!(ensure_unambiguous_same_scope_cookie_values(&file.cookies, "gemini").is_ok());
        assert!(preflight_cookie_restore(&file, "gemini").is_ok());
        let (resolved, dropped) = resolve_cookie_scope_duplicates(&file.cookies);
        assert_eq!(resolved.len(), 1);
        assert_eq!(dropped, 2);
        assert_eq!(resolved[0].domain, ".google.com");
    }

    #[test]
    fn unrelated_provider_cookies_do_not_block_this_providers_restore() {
        let mut first = cookie("fixture", "first", "/");
        first.domain = ".claude.ai".into();
        let mut second = first.clone();
        second.value = "second".into();
        let file = SessionFile {
            cookies: vec![first, second],
            local_storage: HashMap::new(),
            ts: "synthetic".into(),
        };
        assert!(preflight_cookie_restore(&file, "mistral").is_ok());
        // Expiry-aware providers (Gemini since #2083) ignore the foreign
        // conflict and report the typed "no applicable material" instead.
        let error = preflight_cookie_restore(&file, "gemini").unwrap_err();
        assert!(error
            .downcast_ref::<ProviderSnapshotNoApplicableMaterialError>()
            .is_some());
    }

    #[tokio::test]
    async fn conflicting_cookie_scopes_resolve_to_the_domain_scope_before_browser_restore() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        browser
            .cookies()
            .set("preserved=dummy; Secure; Path=/", "https://google.com/")
            .unwrap();
        let mut a = cookie("fixture", "first-private-value", "/");
        a.domain = ".google.com".into();
        let mut b = a.clone();
        b.domain = "google.com".into();
        b.value = "second-private-value".into();
        let file = SessionFile {
            cookies: vec![a, b],
            local_storage: HashMap::new(),
            ts: "fixture".into(),
        };
        let (resolved, dropped) = resolve_cookie_scope_duplicates(&file.cookies);
        assert_eq!(dropped, 1);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].domain, ".google.com");
        restore_cookies(&browser, &file, "gemini").unwrap();
        let restored = browser.cookies().get_all();
        assert_eq!(
            restored.len(),
            2,
            "the preserved cookie plus one resolved copy"
        );
        assert!(restored.iter().any(|cookie| cookie.name == "preserved"));
        let fixture = restored
            .iter()
            .find(|cookie| cookie.name == "fixture")
            .unwrap();
        assert_eq!(fixture.value, "first-private-value");
    }

    #[test]
    fn host_prefixed_cookie_scope_conflicts_keep_the_host_only_copy() {
        let mut domain_copy = cookie("__Host-fixture", "domain-value", "/");
        domain_copy.domain = ".chatgpt.com".into();
        let mut host_copy = domain_copy.clone();
        host_copy.domain = "chatgpt.com".into();
        host_copy.value = "host-value".into();
        let (resolved, dropped) =
            resolve_cookie_scope_duplicates(&[domain_copy, host_copy.clone()]);
        assert_eq!(dropped, 1);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].domain, "chatgpt.com");
        assert_eq!(resolved[0].value, "host-value");
        assert!(restored_cookie_fields_safe(&resolved[0]));
    }

    #[test]
    fn distinct_cookie_paths_names_and_domains_remain_importable() {
        let mut a = cookie("fixture", "one", "/");
        a.domain = ".google.com".into();
        let mut b = a.clone();
        b.path = "/nested".into();
        let mut c = a.clone();
        c.domain = "gemini.google.com".into();
        let mut d = a.clone();
        d.name = "other".into();
        let file = SessionFile {
            cookies: vec![a, b, c, d],
            local_storage: HashMap::new(),
            ts: "fixture".into(),
        };
        let (resolved, dropped) = resolve_cookie_scope_duplicates(&file.cookies);
        assert_eq!(dropped, 0);
        assert_eq!(resolved.len(), 4);
    }

    #[tokio::test]
    async fn invalid_prefix_cookie_restore_fails_without_credential_details() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        for name in [
            "__Host-synthetic",
            "__host-synthetic",
            "__Secure-synthetic",
            "__secure-synthetic",
        ] {
            let mut item = cookie(name, "private-dummy-value", "/");
            item.secure = false;
            let file = SessionFile {
                cookies: vec![item],
                local_storage: HashMap::new(),
                ts: "fixture".into(),
            };
            let error = restore_cookies(&browser, &file, "chatgpt")
                .unwrap_err()
                .to_string();
            assert_eq!(error, "failed to restore 1 provider session cookie(s)");
            assert!(browser.cookies().get_all().is_empty());
        }
    }

    #[tokio::test]
    async fn recovery_replay_ignores_expired_ancillary_without_rewriting_snapshot() {
        for (provider, domain) in [("chatgpt", "chatgpt.com"), ("metaai", "www.meta.ai")] {
            let browser = Browser::builder().stealth(false).build().unwrap();
            let mut live = cookie("session", "live-fixture", "/");
            live.domain = domain.into();
            live.expires = None;
            let mut old = live.clone();
            old.name = "ancillary".into();
            old.expires = Some(1.0);
            let file = SessionFile {
                cookies: vec![old, live],
                local_storage: HashMap::new(),
                ts: "fixture".into(),
            };
            preflight_cookie_restore(&file, provider).unwrap();
            restore_cookies(&browser, &file, provider).unwrap();
            let restored = browser.cookies().get_all();
            assert_eq!(restored.len(), 1);
            assert_eq!(restored[0].name, "session");
            assert_eq!(restored[0].value, "live-fixture");
            assert_eq!(file.cookies.len(), 2, "saved snapshot is not rewritten");
        }
    }

    #[tokio::test]
    async fn recovery_replay_all_expired_or_malformed_is_atomic() {
        for malformed in [false, true] {
            let browser = Browser::builder().stealth(false).build().unwrap();
            browser
                .cookies()
                .set("preserved=dummy; Secure; Path=/", "https://chatgpt.com/")
                .unwrap();
            let mut old = cookie("old", "private-fixture", "/");
            old.domain = "chatgpt.com".into();
            old.expires = Some(1.0);
            let mut cookies = vec![old];
            if malformed {
                let mut live = cookie("live", "private-fixture", "/");
                live.domain = "chatgpt.com".into();
                cookies.push(live);
                // Only a malformed *nonexpired* cookie must reject the full
                // plan; expired ancillary fields are never replayed.
                cookies[1].path = "/bad;inject".into();
            }
            let file = SessionFile {
                cookies,
                local_storage: HashMap::new(),
                ts: "fixture".into(),
            };
            let error = restore_cookies(&browser, &file, "chatgpt")
                .unwrap_err()
                .to_string();
            assert!(!error.contains("private-fixture"));
            let remaining = browser.cookies().get_all();
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].name, "preserved");
        }
    }

    #[tokio::test]
    async fn expired_provider_cookies_do_not_block_storage_only_candidate_replay() {
        for (provider, domain) in [("chatgpt", "chatgpt.com"), ("metaai", "www.meta.ai")] {
            let browser = Browser::builder().stealth(false).build().unwrap();
            let mut old = cookie("ancillary", "sensitive-stale-fixture", "/");
            old.domain = domain.into();
            old.expires = Some(1.0);
            let file = SessionFile {
                cookies: vec![old],
                local_storage: HashMap::from([(
                    "provider-storage".to_owned(),
                    "sensitive-storage-fixture".to_owned(),
                )]),
                ts: "fixture".into(),
            };
            preflight_cookie_restore(&file, provider).unwrap();
            restore_cookies(&browser, &file, provider).unwrap();
            assert!(browser.cookies().get_all().is_empty());
            assert_eq!(
                file.cookies.len(),
                1,
                "encrypted source must not be rewritten"
            );
            assert_eq!(file.local_storage.len(), 1);
            assert_eq!(
                provider_replay_material_coverage(&file, provider, 1000.0).category(),
                "storage_only_presence_unverified",
                "candidate material is never account verification"
            );
        }
    }

    #[tokio::test]
    async fn genuinely_expired_malformed_ancillary_is_discarded_before_jar_writes() {
        for (provider, domain) in [("chatgpt", "chatgpt.com"), ("metaai", "meta.ai")] {
            let browser = Browser::builder().stealth(false).build().unwrap();
            browser
                .cookies()
                .set(
                    "preserved=dummy; Secure; Path=/",
                    &format!("https://{domain}/"),
                )
                .unwrap();
            let mut old = cookie("ancillary", "secret-stale-fixture", "/");
            old.domain = domain.into();
            old.path = "/bad;inject".into();
            old.same_site = Some("Unknown".into());
            old.expires = Some(1.0);
            let mut live = cookie("live-session", "synthetic-live", "/");
            live.domain = domain.into();
            let file = SessionFile {
                cookies: vec![old.clone(), live],
                local_storage: HashMap::new(),
                ts: "fixture".into(),
            };
            preflight_cookie_restore(&file, provider).unwrap();
            let (planned, _) = planned_cookie_replay(&file, provider, 1000.0).unwrap();
            assert_eq!(planned.len(), 1);
            assert_eq!(planned[0].name, "live-session");
            restore_cookies(&browser, &file, provider).unwrap();
            assert_eq!(browser.cookies().get_all().len(), 2);
            assert!(browser
                .cookies()
                .get_all()
                .iter()
                .all(|item| item.name != "ancillary"));

            // A malformed nonexpired credential still rejects the complete
            // plan before any new jar writes; no implicit login inference.
            old.expires = None;
            let invalid_file = SessionFile {
                cookies: vec![old],
                local_storage: HashMap::new(),
                ts: "fixture".into(),
            };
            let error = preflight_cookie_restore(&invalid_file, provider).unwrap_err();
            assert_eq!(
                error.to_string(),
                "failed to restore 1 provider session cookie(s)"
            );
        }
    }

    #[test]
    fn storage_only_snapshot_without_cookies_remains_eligible_but_unverified() {
        let file = SessionFile {
            cookies: Vec::new(),
            local_storage: HashMap::from([("key".to_owned(), "value".to_owned())]),
            ts: "fixture".into(),
        };
        for provider in ["chatgpt", "metaai"] {
            let (planned, _) = planned_cookie_replay(&file, provider, 1000.0).unwrap();
            assert!(planned.is_empty());
            assert_eq!(
                provider_replay_material_coverage(&file, provider, 1000.0).category(),
                "storage_only_presence_unverified"
            );
        }
    }

    #[test]
    fn expired_malformed_cookie_filter_never_accepts_invalid_expiry_or_empty_replay() {
        for (provider, domain) in [("chatgpt", "chatgpt.com"), ("metaai", "meta.ai")] {
            let mut expired = cookie("old-invalid", "do-not-emit", "/bad;inject");
            expired.domain = domain.into();
            expired.expires = Some(1.0);
            let file = SessionFile {
                cookies: vec![expired.clone()],
                local_storage: HashMap::new(),
                ts: "fixture".into(),
            };
            assert_eq!(
                planned_cookie_replay(&file, provider, 1000.0)
                    .err()
                    .expect("all expired without storage must fail")
                    .to_string(),
                "no live provider cookies remain in saved session"
            );
            // SessionFile owns zeroizing credential fields and implements
            // Drop but deliberately is not Clone. Moving the *whole* file
            // preserves its single owner and zeroizing Drop implementation.
            let mut with_storage = file;
            with_storage
                .local_storage
                .insert("key".into(), "private-test-storage".into());
            let (planned, _) = planned_cookie_replay(&with_storage, provider, 1000.0).unwrap();
            assert!(
                planned.is_empty(),
                "storage-only candidate is not authenticated proof"
            );

            for bad_expiry in [f64::NAN, f64::INFINITY, -2.0] {
                expired.expires = Some(bad_expiry);
                let malformed = SessionFile {
                    cookies: vec![expired.clone()],
                    local_storage: HashMap::new(),
                    ts: "fixture".into(),
                };
                let err = planned_cookie_replay(&malformed, provider, 1000.0)
                    .err()
                    .expect("malformed active expiry must be rejected");
                assert_eq!(
                    err.to_string(),
                    "failed to restore 1 provider session cookie(s)"
                );
                assert!(!err.to_string().contains("do-not-emit"));
            }
        }
        // Expiry-aware omission is a scoped recovery policy, not permission
        // for the seven deferred provider parsers to ignore invalid metadata.
        let mut deferred = cookie("old-invalid", "private-deferred", "/bad;inject");
        deferred.domain = "claude.ai".into();
        deferred.expires = Some(1.0);
        let file = SessionFile {
            cookies: vec![deferred],
            local_storage: HashMap::new(),
            ts: "fixture".into(),
        };
        assert_eq!(
            planned_cookie_replay(&file, "claude", 1000.0)
                .err()
                .expect("deferred malformed cookie must remain rejected")
                .to_string(),
            "failed to restore 1 provider session cookie(s)"
        );
    }

    #[test]
    fn gemini_and_qwen_drop_expired_cookies_instead_of_failing_the_restore() {
        // #2083: a stale saved Gemini session used to fail as an opaque
        // "failed to restore N provider session cookie(s)".
        for (provider, domain) in [("gemini", ".google.com"), ("qwen", ".qwen.ai")] {
            let mut stale = cookie("stale", "private-expired", "/");
            stale.domain = domain.into();
            stale.expires = Some(10.0);
            let mut live = cookie("live", "private-live", "/");
            live.domain = domain.into();
            live.expires = Some(5000.0);
            let file = SessionFile {
                cookies: vec![stale.clone(), live],
                local_storage: HashMap::new(),
                ts: "fixture".into(),
            };
            let (planned, _) = planned_cookie_replay(&file, provider, 1000.0).unwrap();
            assert_eq!(planned.len(), 1, "{provider}");
            assert_eq!(planned[0].name, "live");

            let only_stale = SessionFile {
                cookies: vec![stale],
                local_storage: HashMap::new(),
                ts: "fixture".into(),
            };
            let error = planned_cookie_replay(&only_stale, provider, 1000.0)
                .err()
                .expect("an all-expired session has no live material");
            assert!(
                !error.to_string().contains("failed to restore"),
                "{provider}"
            );
        }
    }

    #[test]
    fn recovery_replay_filters_expiry_before_resolving_scope() {
        let mut old = cookie("same", "expired-fixture", "/");
        old.domain = ".chatgpt.com".into();
        old.expires = Some(1.0);
        let mut live = old.clone();
        live.domain = "chatgpt.com".into();
        live.value = "live-fixture".into();
        live.expires = None;
        let file = SessionFile {
            cookies: vec![old, live],
            local_storage: HashMap::new(),
            ts: "fixture".into(),
        };
        let (plan, _) = planned_cookie_replay(&file, "chatgpt", 1000.0).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].domain, "chatgpt.com");
        assert_eq!(plan[0].value, "live-fixture");
    }

    #[tokio::test]
    async fn late_invalid_cookie_rejects_entire_restore_without_partial_mutation() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        browser
            .cookies()
            .set("preserved=dummy; Secure; Path=/", "https://chatgpt.com/")
            .unwrap();
        let mut valid = cookie("session", "new-private-value", "/");
        valid.domain = "chatgpt.com".into();
        let mut invalid = cookie("invalid", "new-private-value", "/");
        invalid.domain = "chatgpt.com".into();
        invalid.path = "/bad;inject".into();
        let file = SessionFile {
            cookies: vec![valid, invalid],
            local_storage: HashMap::new(),
            ts: "fixture".into(),
        };
        let err = preflight_cookie_restore(&file, "chatgpt").unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to restore 1 provider session cookie(s)"
        );
        let err = restore_cookies(&browser, &file, "chatgpt").unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to restore 1 provider session cookie(s)"
        );
        let remaining = browser.cookies().get_all();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].name, "preserved");
        assert_eq!(remaining[0].value, "dummy");
    }

    #[tokio::test]
    async fn host_prefixed_relay_cookie_survives_restore_without_subdomain_scope() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        for name in ["__Host-synthetic", "__host-synthetic", "__hOsT-synthetic"] {
            let mut item = cookie(name, "dummy", "/");
            item.domain = "chatgpt.com".into();
            let file = SessionFile {
                cookies: vec![item],
                local_storage: HashMap::new(),
                ts: "fixture".into(),
            };
            restore_cookies(&browser, &file, "chatgpt").unwrap();
            let at_host = browser
                .cookies()
                .get_for_url("https://chatgpt.com/")
                .unwrap();
            assert_eq!(
                at_host.len(),
                1,
                "host-prefixed cookie must not be silently discarded"
            );
            assert_eq!(at_host[0].value, "dummy");
            assert!(browser
                .cookies()
                .get_for_url("https://child.chatgpt.com/")
                .unwrap()
                .is_empty());
            assert_eq!(clear_provider_cookies(&browser, "chatgpt").unwrap(), 1);
            assert!(browser.cookies().get_all().is_empty());
        }
    }

    #[tokio::test]
    async fn gemini_host_only_cookie_never_expands_to_google_subdomains() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut item = cookie("session-fixture", "private-test", "/");
        item.domain = "google.com".into();
        let file = SessionFile {
            cookies: vec![item],
            local_storage: HashMap::new(),
            ts: "fixture".into(),
        };
        restore_cookies(&browser, &file, "gemini").unwrap();
        assert_eq!(
            browser
                .cookies()
                .get_for_url("https://google.com/")
                .unwrap()
                .len(),
            1
        );
        assert!(
            browser
                .cookies()
                .get_for_url("https://gemini.google.com/")
                .unwrap()
                .is_empty(),
            "host-only Google credentials must never be sent to Gemini subdomains"
        );
        assert_eq!(clear_provider_cookies(&browser, "gemini").unwrap(), 1);
        assert!(browser.cookies().get_all().is_empty());
    }

    #[tokio::test]
    async fn gemini_domain_cookie_retains_subdomain_scope_and_revokes() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let mut item = cookie("session-fixture", "private-test", "/");
        item.domain = ".google.com".into();
        let file = SessionFile {
            cookies: vec![item],
            local_storage: HashMap::new(),
            ts: "fixture".into(),
        };
        restore_cookies(&browser, &file, "gemini").unwrap();
        assert_eq!(
            browser
                .cookies()
                .get_for_url("https://gemini.google.com/")
                .unwrap()
                .len(),
            1,
            "explicit domain-scoped Google cookies should remain available to Gemini"
        );
        assert_eq!(clear_provider_cookies(&browser, "gemini").unwrap(), 1);
        assert!(browser.cookies().get_all().is_empty());
    }

    #[tokio::test]
    async fn mistral_restores_sign_in_cookies_but_not_chrome_bot_clearance() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let named = |name: &str| {
            let mut item = cookie(name, "synthetic", "/");
            item.domain = ".mistral.ai".into();
            item
        };
        let file = SessionFile {
            cookies: vec![
                named("synthetic_session"),
                named("cf_clearance"),
                named("__cf_bm"),
                named("cf_chl_rc_m"),
            ],
            local_storage: HashMap::new(),
            ts: "synthetic".into(),
        };
        restore_cookies(&browser, &file, "mistral").unwrap();
        let names: Vec<String> = browser
            .cookies()
            .get_all()
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(names, vec!["synthetic_session".to_owned()]);

        // Other providers keep replaying every synced cookie (#2182 is open).
        let other = Browser::builder().stealth(false).build().unwrap();
        let chatgpt = SessionFile {
            cookies: file
                .cookies
                .iter()
                .map(|item| {
                    let mut item = item.clone();
                    item.domain = ".chatgpt.com".into();
                    item
                })
                .collect(),
            local_storage: HashMap::new(),
            ts: "synthetic".into(),
        };
        restore_cookies(&other, &chatgpt, "chatgpt").unwrap();
        assert_eq!(other.cookies().get_all().len(), 4);
        assert!(is_bot_management_cookie("CF_Clearance"));
        assert!(!is_bot_management_cookie("cf_session"));
    }

    #[test]
    fn host_prefixed_cookie_with_domain_scope_is_rejected() {
        let mut item = cookie("__Host-synthetic", "private-test", "/");
        item.domain = ".google.com".into();
        assert!(!restored_cookie_fields_safe(&item));
        assert!(cookie_expiration_header(&item).is_err());
    }

    #[tokio::test]
    async fn quoted_relay_values_survive_vault_browser_restore_and_revocation() {
        let browser = Browser::builder().stealth(false).build().unwrap();
        let values = [
            r#""synthetic-session""#,
            r#"prefix"suffix"#,
            r#"{"id":"synthetic"}"#,
            // Chrome-accepted characters seen in Proton cookies (#2176).
            r#"{"a":1,"b":"two words"}"#,
            r#"back\slash"#,
        ];
        for provider in ["grok", "mistral"] {
            let domain = format!(
                ".{provider}.{}",
                if provider == "grok" { "com" } else { "ai" }
            );
            let cookies = values
                .iter()
                .enumerate()
                .map(|(index, value)| {
                    let mut item = cookie(&format!("fixture_{index}"), value, "/");
                    item.domain = domain.clone();
                    item
                })
                .collect();
            let snapshot = SessionFile {
                cookies,
                local_storage: HashMap::new(),
                ts: "synthetic".to_owned(),
            };
            let encrypted = encrypt_session_snapshot(&snapshot, provider, &[0x42; 32]).unwrap();
            let restored = decrypt_session_snapshot(&encrypted, provider, &[0x42; 32]).unwrap();
            restore_cookies(&browser, &restored, provider).unwrap();
            let sent = browser
                .cookies()
                .get_for_url(&format!("https://{}/", domain.trim_start_matches('.')))
                .unwrap();
            assert_eq!(sent.len(), values.len());
            for (index, expected) in values.iter().enumerate() {
                assert_eq!(
                    sent.iter()
                        .find(|item| item.name == format!("fixture_{index}"))
                        .unwrap()
                        .value,
                    *expected
                );
            }
        }
        assert_eq!(
            clear_provider_cookies(&browser, "grok").unwrap(),
            values.len()
        );
        assert_eq!(
            browser.cookies().get_all().len(),
            values.len(),
            "Grok revocation must preserve Mistral cookies"
        );
        assert_eq!(
            clear_provider_cookies(&browser, "mistral").unwrap(),
            values.len()
        );
        assert!(browser.cookies().get_all().is_empty());
    }

    #[test]
    fn quoted_values_still_reject_header_delimiters_and_non_ascii() {
        for value in [
            "quote\"; Secure",
            "quote\"\r\nInjected: yes",
            "quote\"\tvalue",
            "quote\"\u{7f}value",
            "quote\"é",
        ] {
            assert!(!restored_cookie_fields_safe(&cookie("fixture", value, "/")));
        }
        // Chrome stores these, and the restore string splits only at `;`.
        for value in ["quote\",value", "quote\"\\value", "quote\" value"] {
            assert!(restored_cookie_fields_safe(&cookie("fixture", value, "/")));
        }
    }

    #[test]
    fn provider_cookie_allowlist_rejects_cross_provider_and_suffix_spoofing() {
        assert!(!cookie_domain_allowed("chatgpt", "claude.ai"));
        assert!(!cookie_domain_allowed("chatgpt", "notopenai.com"));
        assert!(!cookie_domain_allowed(
            "chatgpt",
            "openai.com.attacker.example"
        ));
        assert!(!cookie_domain_allowed("claude", "chatgpt.com"));
        assert!(!cookie_domain_allowed("unknown", "openai.com"));
    }

    #[test]
    fn persists_only_cookies_from_configured_provider_domain_families() {
        assert!(cookie_domain_allowed("chatgpt", ".chatgpt.com"));
        assert!(cookie_domain_allowed("chatgpt", "auth.openai.com"));
        assert!(!cookie_domain_allowed("chatgpt", "claude.ai"));
        assert!(!cookie_domain_allowed("claude", "chatgpt.com"));
        assert!(cookie_domain_allowed("gemini", ".google.com"));
        assert!(!cookie_domain_allowed("gemini", "attacker-google.com"));
        assert!(cookie_domain_allowed("manus", "manus.im"));
        assert!(cookie_domain_allowed("manus", ".api.manus.im"));
        assert!(!cookie_domain_allowed("manus", "manus.im.evil.example"));
        assert!(!cookie_domain_allowed("manus", "evilmanus.im"));
        assert!(!cookie_domain_allowed("manus", "chatgpt.com"));
    }

    #[test]
    fn rejects_unknown_provider_and_malformed_cookie_domains() {
        assert!(!cookie_domain_allowed("unknown", "example.com"));
        assert!(!cookie_domain_allowed("chatgpt", ""));
        assert!(!cookie_domain_allowed("chatgpt", "openai.com/path"));
        assert!(!cookie_domain_allowed("chatgpt", "openai.com:443"));
    }
}

#[cfg(all(test, unix))]
mod session_directory_permissions_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn private_session_directory_is_created_and_existing_mode_is_hardened() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-session-dir-permissions-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();

        let existing = root.join("existing");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_session_dir(&existing).await.unwrap();
        assert_eq!(
            std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let new_dir = root.join("new");
        ensure_private_session_dir(&new_dir).await.unwrap();
        assert_eq!(
            std::fs::metadata(&new_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod atomic_session_write_tests {
    use super::*;

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "chat-gateway-atomic-session-write-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn writes_session_atomically_and_uses_private_unix_file_mode() {
        let dir = temp_dir();
        let destination = dir.join("chatgpt.json");
        write_session_file_atomically(&destination, br#"{"session":"new"}"#).unwrap();
        assert_eq!(
            std::fs::read(&destination).unwrap(),
            br#"{"session":"new"}"#
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&destination)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn removes_temporary_session_file_when_atomic_replace_fails() {
        let dir = temp_dir();
        let destination = dir.join("destination-is-a-directory");
        std::fs::create_dir(&destination).unwrap();
        assert!(write_session_file_atomically(&destination, b"secret").is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod vault_tests {
    use super::*;
    #[test]
    fn oauth_metadata_namespace_cannot_be_loaded_as_browser_cookies() {
        let key = [71u8; 32];
        let encrypted = encrypt_session_snapshot(&sample_session(), "chatgpt-oauth", &key).unwrap();
        assert!(decrypt_session_snapshot(&encrypted, "chatgpt-oauth", &key).is_ok());
        assert!(decrypt_session_snapshot(&encrypted, "chatgpt", &key).is_err());
        assert!(session_path("chatgpt-oauth").is_err());
        assert_eq!(
            session_vault_path("chatgpt-oauth").unwrap(),
            "sessions/chatgpt-oauth.vault"
        );
    }

    fn sample_session() -> SessionFile {
        SessionFile {
            local_storage: HashMap::from([(
                "access_token".to_owned(),
                "sensitive-value".to_owned(),
            )]),
            cookies: vec![Cookie {
                name: "session".to_owned(),
                value: "cookie-secret".to_owned(),
                domain: "example.com".to_owned(),
                path: "/".to_owned(),
                secure: true,
                http_only: true,
                expires: None,
                same_site: None,
            }],
            ts: "2026-10-27T00:00:00Z".to_owned(),
        }
    }

    #[test]
    fn invalid_existing_vault_fails_closed_and_preserves_legacy_source() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-no-plaintext-fallback-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let legacy_path = root.join("chatgpt.json");
        let vault_path = root.join("chatgpt.vault");
        let legacy_bytes = serde_json::to_vec(&sample_session()).unwrap();
        std::fs::write(&legacy_path, &legacy_bytes).unwrap();
        let encrypted =
            encrypt_session_snapshot(&sample_session(), "chatgpt", &[0x37; 32]).unwrap();
        std::fs::write(&vault_path, encrypted).unwrap();

        let result =
            load_vault_session_from_paths("chatgpt", &vault_path, &legacy_path, &[0x5a; 32]);

        assert!(
            result.is_err(),
            "an unreadable vault record must fail closed"
        );
        assert_eq!(
            std::fs::read(&legacy_path).unwrap(),
            legacy_bytes,
            "failed vault decryption must not delete or silently load the plaintext source"
        );
        assert!(
            vault_path.is_file(),
            "failed decryption must preserve the corrupt vault record for diagnosis"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migration_preserves_plaintext_source_when_encrypted_write_fails() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-migration-write-failure-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let legacy_path = root.join("legacy.json");
        let vault_path = root.join("vault.vault");
        std::fs::write(&legacy_path, serde_json::to_vec(&sample_session()).unwrap()).unwrap();
        std::fs::create_dir(&vault_path).unwrap();
        assert!(
            migrate_legacy_snapshot(&legacy_path, &vault_path, "chatgpt", &[0x5a; 32]).is_err()
        );
        assert!(legacy_path.is_file());
        assert!(vault_path.is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migration_rejects_malformed_legacy_source_without_deleting_it() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-migration-malformed-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let legacy_path = root.join("legacy.json");
        let vault_path = root.join("vault.vault");
        let malformed = b"{not-json";
        std::fs::write(&legacy_path, malformed).unwrap();
        assert!(
            migrate_legacy_snapshot(&legacy_path, &vault_path, "chatgpt", &[0x5a; 32]).is_err()
        );
        assert_eq!(std::fs::read(&legacy_path).unwrap(), malformed);
        assert!(!vault_path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migration_delete_failure_preserves_both_recoverable_copies() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-migration-delete-failure-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let legacy_path = root.join("legacy.json");
        let vault_path = root.join("vault.vault");
        let legacy_bytes = serde_json::to_vec(&sample_session()).unwrap();
        let key = [0x5a; 32];
        std::fs::write(&legacy_path, &legacy_bytes).unwrap();

        let result = migrate_legacy_snapshot_with_remover(
            &legacy_path,
            &vault_path,
            "chatgpt",
            &key,
            |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected legacy deletion failure",
                ))
            },
        );

        assert!(result.is_err());
        assert_eq!(
            std::fs::read(&legacy_path).unwrap(),
            legacy_bytes,
            "plaintext source must remain recoverable when deletion fails"
        );
        let encrypted = std::fs::read(&vault_path).unwrap();
        let restored = decrypt_session_snapshot(&encrypted, "chatgpt", &key).unwrap();
        assert_eq!(
            restored.local_storage.get("access_token").unwrap(),
            "sensitive-value"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migration_deletes_plaintext_only_after_authenticated_readback() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-migration-success-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let legacy_path = root.join("legacy.json");
        let vault_path = root.join("vault.vault");
        let sample = sample_session();
        std::fs::write(&legacy_path, serde_json::to_vec(&sample).unwrap()).unwrap();
        let restored =
            migrate_legacy_snapshot(&legacy_path, &vault_path, "chatgpt", &[0x5a; 32]).unwrap();
        assert!(!legacy_path.exists());
        assert!(vault_path.is_file());
        assert_eq!(
            session_state_hash(&restored).unwrap(),
            session_state_hash(&sample).unwrap()
        );
        let encrypted = std::fs::read(&vault_path).unwrap();
        assert!(decrypt_session_snapshot(&encrypted, "chatgpt", &[0x5a; 32]).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn multiple_provider_vault_records_restore_independently_after_restart() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-multi-provider-restart-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let key = [0x37; 32];
        let provider_a = sample_session();
        let mut provider_b = sample_session();
        provider_b
            .local_storage
            .insert("access_token".to_owned(), "provider-b-token".to_owned());
        provider_b.cookies[0].value = "provider-b-cookie".to_owned();

        for (provider, session) in [("provider-a", &provider_a), ("provider-b", &provider_b)] {
            let path = root.join(format!("{provider}.vault"));
            let encrypted = encrypt_session_snapshot(session, provider, &key).unwrap();
            write_session_file_atomically(&path, &encrypted).unwrap();
            assert!(
                !std::fs::read(&path)
                    .unwrap()
                    .windows(b"provider-b-token".len())
                    .any(|window| window == b"provider-b-token"),
                "vault records must not contain plaintext session values"
            );
        }

        // Re-open the persisted records using only the key, as a new process
        // would after gateway restart; provider-bound AAD prevents cross-loads.
        let restored_a = decrypt_session_snapshot(
            &std::fs::read(root.join("provider-a.vault")).unwrap(),
            "provider-a",
            &key,
        )
        .unwrap();
        let restored_b = decrypt_session_snapshot(
            &std::fs::read(root.join("provider-b.vault")).unwrap(),
            "provider-b",
            &key,
        )
        .unwrap();
        assert_eq!(
            restored_a.local_storage.get("access_token").unwrap(),
            "sensitive-value"
        );
        assert_eq!(
            restored_b.local_storage.get("access_token").unwrap(),
            "provider-b-token"
        );
        assert_eq!(restored_a.cookies[0].value, "cookie-secret");
        assert_eq!(restored_b.cookies[0].value, "provider-b-cookie");
        assert!(decrypt_session_snapshot(
            &std::fs::read(root.join("provider-a.vault")).unwrap(),
            "provider-b",
            &key,
        )
        .is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rotation_preflights_existing_vaults_before_legacy_migration() {
        let old_key = [0x5a; 32];
        let valid = encrypt_session_snapshot(&sample_session(), "chatgpt", &old_key).unwrap();
        let corrupt = b"not-an-authenticated-vault-record".to_vec();

        let result = preflight_existing_vault_records(
            vec![
                ("chatgpt".into(), valid.clone()),
                ("claude".into(), corrupt.clone()),
            ],
            &old_key,
        );

        assert!(result.unwrap_err().to_string().contains("claude"));
        assert!(decrypt_session_snapshot(&valid, "chatgpt", &old_key).is_ok());
        assert_eq!(corrupt.as_slice(), b"not-an-authenticated-vault-record");
    }

    #[test]
    fn rotation_preflights_all_records_before_any_live_replacement() {
        let old_key = [0x5a; 32];
        let new_key = [0x6b; 32];
        let valid = encrypt_session_snapshot(&sample_session(), "chatgpt", &old_key).unwrap();
        let corrupt = b"not-an-authenticated-vault-record".to_vec();

        let result = prepare_vault_rotation_records(
            vec![
                (
                    "chatgpt".into(),
                    "sessions/chatgpt.vault".into(),
                    valid.clone(),
                ),
                (
                    "claude".into(),
                    "sessions/claude.vault".into(),
                    corrupt.clone(),
                ),
            ],
            &old_key,
            &new_key,
        );

        assert!(result.unwrap_err().to_string().contains("claude"));
        // The preflight helper performs no writes: valid old records remain
        // readable with the old key, and the corrupted record is unchanged.
        assert!(decrypt_session_snapshot(&valid, "chatgpt", &old_key).is_ok());
        assert!(decrypt_session_snapshot(&valid, "chatgpt", &new_key).is_err());
        assert_eq!(corrupt.as_slice(), b"not-an-authenticated-vault-record");
    }

    #[test]
    fn rotation_prepares_each_provider_for_new_key_without_mutating_originals() {
        let old_key = [0x5a; 32];
        let new_key = [0x6b; 32];
        let chatgpt = encrypt_session_snapshot(&sample_session(), "chatgpt", &old_key).unwrap();
        let claude = encrypt_session_snapshot(&sample_session(), "claude", &old_key).unwrap();

        let prepared = prepare_vault_rotation_records(
            vec![
                (
                    "chatgpt".into(),
                    "sessions/chatgpt.vault".into(),
                    chatgpt.clone(),
                ),
                (
                    "claude".into(),
                    "sessions/claude.vault".into(),
                    claude.clone(),
                ),
            ],
            &old_key,
            &new_key,
        )
        .expect("all valid records should be prepared for rotation");

        assert_eq!(prepared.len(), 2);
        for (provider, original, replacement) in [
            ("chatgpt", &chatgpt, &prepared[0].2),
            ("claude", &claude, &prepared[1].2),
        ] {
            assert!(decrypt_session_snapshot(original, provider, &old_key).is_ok());
            assert!(
                decrypt_session_snapshot(replacement, provider, &new_key).is_ok(),
                "replacement for {provider} must authenticate with the new key"
            );
            assert!(
                decrypt_session_snapshot(replacement, provider, &old_key).is_err(),
                "replacement for {provider} must no longer authenticate with the old key"
            );
        }
        // Preparation is side-effect free; callers only replace live records after
        // every provider has passed authentication and encrypted backup creation.
        assert_eq!(prepared[0].0, "sessions/chatgpt.vault");
        assert_eq!(prepared[1].0, "sessions/claude.vault");
        assert_ne!(prepared[0].1, prepared[0].2);
        assert_ne!(prepared[1].1, prepared[1].2);
    }

    #[test]
    fn rotation_preflight_rejects_corrupt_record_before_returning_replacements() {
        let old_key = [0x5a; 32];
        let new_key = [0x6b; 32];
        let valid = encrypt_session_snapshot(&sample_session(), "chatgpt", &old_key).unwrap();
        let valid_before = valid.clone();

        let result = prepare_vault_rotation_records(
            vec![
                (
                    "chatgpt".into(),
                    "sessions/chatgpt.vault".into(),
                    valid.clone(),
                ),
                (
                    "claude".into(),
                    "sessions/claude.vault".into(),
                    b"corrupt encrypted record".to_vec(),
                ),
            ],
            &old_key,
            &new_key,
        );

        assert!(
            result.is_err(),
            "rotation must fail closed if any provider record cannot authenticate"
        );
        assert_eq!(
            valid, valid_before,
            "preflight must not mutate source bytes"
        );
        assert!(
            decrypt_session_snapshot(&valid, "chatgpt", &old_key).is_ok(),
            "a later provider's corruption must not invalidate the original earlier record"
        );
        assert!(
            decrypt_session_snapshot(&valid, "chatgpt", &new_key).is_err(),
            "preflight failure must not leave a partially rotated first record"
        );
    }

    #[test]
    fn rotation_write_failure_restores_every_previously_replaced_record() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-rotation-rollback-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let first = root.join("first.vault");
        let second = root.join("missing").join("second.vault");
        let original = encrypt_session_snapshot(&sample_session(), "chatgpt", &[0x5a; 32]).unwrap();
        let replacement =
            encrypt_session_snapshot(&sample_session(), "chatgpt", &[0x6b; 32]).unwrap();
        std::fs::write(&first, &original).unwrap();

        let records = vec![
            (
                first.to_string_lossy().into_owned(),
                original.clone(),
                replacement,
            ),
            (
                second.to_string_lossy().into_owned(),
                b"unused-original".to_vec(),
                b"replacement".to_vec(),
            ),
        ];

        let error = apply_vault_rotation_records(&records, "sessions/.vault-rotation-test")
            .expect_err("the missing second parent must fail the second write");

        assert!(error.to_string().contains("prior records were restored"));
        assert_eq!(
            std::fs::read(&first).unwrap(),
            original,
            "the first provider must be restored to its original encrypted bytes"
        );
        assert!(!second.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn vault_key_parser_accepts_only_32_byte_hex_keys() {
        assert_eq!(*parse_vault_key(&"ab".repeat(32)).unwrap(), [0xab; 32]);
        assert!(parse_vault_key("abcd").is_err());
        assert!(parse_vault_key(&"xz".repeat(32)).is_err());
        assert!(parse_vault_key(&"ab".repeat(31)).is_err());
    }

    #[test]
    fn encrypted_vault_round_trips_without_storing_plaintext() {
        let session = sample_session();
        let key = [0x5a; 32];
        let encrypted = encrypt_session_snapshot(&session, "provider-a", &key).unwrap();
        assert!(encrypted.starts_with(b"CGSV1\0"));
        assert!(!encrypted
            .windows(b"sensitive-value".len())
            .any(|w| w == b"sensitive-value"));
        let restored = decrypt_session_snapshot(&encrypted, "provider-a", &key).unwrap();
        assert_eq!(
            restored.local_storage.get("access_token").unwrap(),
            "sensitive-value"
        );
        assert_eq!(restored.cookies[0].value, "cookie-secret");
    }

    #[test]
    fn encrypted_vault_rejects_tampering_and_wrong_provider() {
        let key = [0x21; 32];
        let encrypted = encrypt_session_snapshot(&sample_session(), "provider-a", &key).unwrap();
        assert!(decrypt_session_snapshot(&encrypted, "provider-b", &key).is_err());
        let mut tampered = encrypted;
        let last = tampered.len() - 1;
        tampered[last] ^= 0x80;
        assert!(decrypt_session_snapshot(&tampered, "provider-a", &key).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn vault_directory_and_atomic_snapshot_permissions_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-permissions-{}",
            uuid::Uuid::new_v4()
        ));
        ensure_private_session_dir_sync(&root).unwrap();
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let destination = root.join("chatgpt.vault");
        write_session_file_atomically(&destination, b"encrypted-test-payload").unwrap();
        assert_eq!(
            std::fs::metadata(&destination)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn encrypted_vault_rejects_nonce_tampering() {
        let key = [0x37; 32];
        let encrypted = encrypt_session_snapshot(&sample_session(), "provider-a", &key).unwrap();
        let mut tampered_nonce = encrypted;
        // The six-byte magic header is followed by the 12-byte GCM nonce.
        tampered_nonce[6] ^= 0x01;
        assert!(decrypt_session_snapshot(&tampered_nonce, "provider-a", &key).is_err());
    }

    #[test]
    fn vault_backup_restore_rolls_back_earlier_replacements_on_write_failure() {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-vault-restore-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let first = root.join("first.vault");
        std::fs::write(&first, b"original-first").unwrap();
        let missing_parent_destination = root.join("missing").join("second.vault");

        let result = restore_vault_backup_records(vec![
            (
                first.to_string_lossy().into_owned(),
                b"restored-first".to_vec(),
            ),
            (
                missing_parent_destination.to_string_lossy().into_owned(),
                b"restored-second".to_vec(),
            ),
        ]);

        assert!(result.is_err());
        assert_eq!(std::fs::read(&first).unwrap(), b"original-first");
        assert!(!missing_parent_destination.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn encrypted_vault_rejects_wrong_key_and_truncated_envelopes() {
        let encrypted =
            encrypt_session_snapshot(&sample_session(), "provider-a", &[0x44; 32]).unwrap();
        assert!(decrypt_session_snapshot(&encrypted, "provider-a", &[0x45; 32]).is_err());
        assert!(decrypt_session_snapshot(&encrypted[..10], "provider-a", &[0x44; 32]).is_err());
        let mut unknown_version = encrypted;
        unknown_version[5] = b'2';
        assert!(decrypt_session_snapshot(&unknown_version, "provider-a", &[0x44; 32]).is_err());
    }
}

#[cfg(test)]
mod session_snapshot_delete_tests {
    use super::*;

    fn fixture() -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "chat-gateway-session-delete-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let vault = root.join("provider.vault");
        let legacy = root.join("provider.json");
        (root, vault, legacy)
    }

    #[test]
    fn delete_removes_legacy_and_encrypted_snapshots() {
        let (root, vault, legacy) = fixture();
        std::fs::write(&vault, b"encrypted").unwrap();
        std::fs::write(&legacy, b"plaintext").unwrap();

        assert!(delete_session_snapshot_from_paths(&vault, &legacy).unwrap());
        assert!(!vault.exists());
        assert!(!legacy.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn delete_missing_snapshots_is_idempotent() {
        let (root, vault, legacy) = fixture();

        assert!(!delete_session_snapshot_from_paths(&vault, &legacy).unwrap());
        assert!(!delete_session_snapshot_from_paths(&vault, &legacy).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_delete_failure_preserves_encrypted_snapshot() {
        let (root, vault, legacy) = fixture();
        std::fs::write(&vault, b"encrypted").unwrap();
        // A directory at the legacy path forces remove_file to fail before the
        // encrypted record is touched.
        std::fs::create_dir(&legacy).unwrap();

        assert!(delete_session_snapshot_from_paths(&vault, &legacy).is_err());
        assert!(vault.is_file(), "encrypted recovery copy must be retained");
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod replay_material_coverage_tests {
    use super::*;

    fn fixture(name: &str, value: &str, domain: &str) -> Cookie {
        Cookie {
            name: name.to_owned(),
            value: value.to_owned(),
            domain: domain.to_owned(),
            path: "/".to_owned(),
            secure: true,
            http_only: true,
            expires: None,
            same_site: None,
        }
    }

    fn snapshot(cookies: Vec<Cookie>, storage: &[(&str, &str)]) -> SessionFile {
        SessionFile {
            cookies,
            local_storage: storage
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ts: "synthetic".to_owned(),
        }
    }

    #[test]
    fn coverage_never_confuses_unrelated_cookie_records_with_provider_replay() {
        let foreign = fixture("SID", "secret-meta", ".meta.ai");
        let empty = provider_replay_material_coverage(&snapshot(vec![], &[]), "chatgpt", 1000.0);
        assert_eq!(empty.category(), "no_applicable_provider_material");
        assert_eq!(empty.eligible_cookies, 0);

        let unrelated = provider_replay_material_coverage(
            &snapshot(vec![foreign.clone()], &[]),
            "chatgpt",
            1000.0,
        );
        assert_eq!(unrelated.category(), "no_applicable_provider_material");
        assert_eq!(unrelated.excluded_cookies, 1);
        assert_eq!(unrelated.eligible_cookies, 0);

        let mixed = provider_replay_material_coverage(
            &snapshot(
                vec![foreign, fixture("SID", "secret-chat", ".chatgpt.com")],
                &[],
            ),
            "chatgpt",
            1000.0,
        );
        assert_eq!(mixed.category(), "eligible_cookie_material_unverified");
        assert_eq!(mixed.eligible_cookies, 1);
        assert_eq!(mixed.excluded_cookies, 1);
        assert!(!format!("{mixed:?}").contains("secret"));
    }

    #[test]
    fn unrelated_cookie_scope_twins_do_not_inflate_provider_normalization() {
        let foreign_domain = fixture("SID", "foreign-private-value", ".meta.ai");
        let mut foreign_host = foreign_domain.clone();
        foreign_host.domain = "meta.ai".to_owned();
        let chatgpt = fixture("SID", "chatgpt-private-value", ".chatgpt.com");

        let foreign_only = provider_replay_material_coverage(
            &snapshot(vec![foreign_domain.clone(), foreign_host.clone()], &[]),
            "chatgpt",
            1000.0,
        );
        assert_eq!(foreign_only.eligible_cookies, 0);
        assert_eq!(foreign_only.excluded_cookies, 2);
        assert_eq!(foreign_only.normalized_scopes, 0);
        assert_eq!(foreign_only.category(), "no_applicable_provider_material");

        let mixed = provider_replay_material_coverage(
            &snapshot(vec![foreign_domain, chatgpt.clone(), foreign_host], &[]),
            "chatgpt",
            1000.0,
        );
        assert_eq!(mixed.eligible_cookies, 1);
        assert_eq!(mixed.excluded_cookies, 2);
        assert_eq!(mixed.normalized_scopes, 0);
        assert_eq!(mixed.category(), "eligible_cookie_material_unverified");

        let mut chatgpt_host = chatgpt.clone();
        chatgpt_host.domain = "chatgpt.com".to_owned();
        let with_provider_twin = provider_replay_material_coverage(
            &snapshot(vec![chatgpt, chatgpt_host], &[]),
            "chatgpt",
            1000.0,
        );
        assert_eq!(with_provider_twin.eligible_cookies, 1);
        assert_eq!(with_provider_twin.normalized_scopes, 1);
        for result in [foreign_only, mixed, with_provider_twin] {
            let safe = format!("{result:?}");
            assert!(!safe.contains("private"));
            assert!(!safe.contains("meta.ai"));
            assert!(!safe.contains("chatgpt.com"));
            assert!(!safe.contains("SID"));
        }
    }

    #[test]
    fn storage_only_and_expired_cookie_evidence_remain_unverified() {
        let storage_only = provider_replay_material_coverage(
            &snapshot(vec![], &[("bearer", "secret-access-token")]),
            "chatgpt",
            1000.0,
        );
        assert_eq!(storage_only.category(), "storage_only_presence_unverified");
        assert_eq!(storage_only.observed_storage_entries, 1);
        assert!(!format!("{storage_only:?}").contains("bearer"));

        let mut expired = fixture("SID", "expired-private", ".chatgpt.com");
        expired.expires = Some(50.0);
        let expired =
            provider_replay_material_coverage(&snapshot(vec![expired], &[]), "chatgpt", 1000.0);
        assert_eq!(expired.category(), "no_applicable_provider_material");
        assert_eq!(expired.invalid_provider_cookies, 1);
        assert_eq!(expired.eligible_cookies, 0);
    }

    #[test]
    fn source_scope_normalization_does_not_claim_an_extra_cookie() {
        let domain = fixture("SID", "same-private", ".chatgpt.com");
        let mut host = domain.clone();
        host.domain = "chatgpt.com".to_owned();
        let coverage = provider_replay_material_coverage(
            &snapshot(vec![domain, host], &[]),
            "chatgpt",
            1000.0,
        );
        assert_eq!(coverage.eligible_cookies, 1);
        assert_eq!(coverage.normalized_scopes, 1);
        assert_eq!(coverage.category(), "eligible_cookie_material_unverified");
    }

    #[tokio::test]
    async fn direct_active_restore_rejects_foreign_or_empty_material_before_cookie_writes() {
        for (provider, own_host, foreign_domain) in [
            ("chatgpt", "chatgpt.com", ".meta.ai"),
            ("metaai", "www.meta.ai", ".chatgpt.com"),
        ] {
            let foreign = fixture("SID", "foreign-private-value", foreign_domain);
            let mut foreign_host = foreign.clone();
            foreign_host.domain = foreign_domain.trim_start_matches('.').to_owned();
            for cookies in [
                vec![],
                vec![foreign.clone()],
                vec![foreign.clone(), foreign_host.clone()],
            ] {
                let file = snapshot(cookies, &[]);
                let error = planned_cookie_replay(&file, provider, 1000.0)
                    .err()
                    .expect("an inapplicable saved session must fail");
                assert!(error
                    .downcast_ref::<ProviderSnapshotNoApplicableMaterialError>()
                    .is_some());
                assert_eq!(error.to_string(), "provider_session_no_applicable_material");
                assert_eq!(
                    preflight_cookie_restore(&file, provider)
                        .unwrap_err()
                        .to_string(),
                    "provider_session_no_applicable_material"
                );

                let browser = Browser::builder().stealth(false).build().unwrap();
                browser
                    .cookies()
                    .set(
                        "preserved=unchanged; Secure; Path=/",
                        &format!("https://{own_host}/"),
                    )
                    .unwrap();
                let error = restore_cookies(&browser, &file, provider).unwrap_err();
                assert_eq!(error.to_string(), "provider_session_no_applicable_material");
                let retained = browser.cookies().get_all();
                assert_eq!(retained.len(), 1);
                assert_eq!(retained[0].name, "preserved");
                assert_eq!(retained[0].value, "unchanged");
                assert!(!error.to_string().contains("foreign-private-value"));
            }

            let own = fixture("OWN", "own-private-value", own_host);
            let mixed = snapshot(vec![foreign.clone(), own], &[]);
            preflight_cookie_restore(&mixed, provider).unwrap();
            let with_storage = snapshot(
                vec![foreign.clone()],
                &[("provider-store", "fake-storage-secret")],
            );
            // Origin storage only is eligible for application, never a
            // source-backed authenticated account verdict.
            assert!(planned_cookie_replay(&with_storage, provider, 1000.0).is_ok());
            preflight_cookie_restore(&with_storage, provider).unwrap();
        }

        // Preserve legacy deferred-provider behavior: unrelated cookies have
        // historically been ignored by the later restore loop.
        let deferred = snapshot(vec![fixture("SID", "private", ".meta.ai")], &[]);
        assert!(planned_cookie_replay(&deferred, "claude", 1000.0).is_ok());
    }

    #[test]
    fn active_replay_plan_does_not_normalize_or_copy_foreign_cookie_twins() {
        for (provider, own_domain, foreign_domain) in [
            ("chatgpt", ".chatgpt.com", ".meta.ai"),
            ("metaai", ".meta.ai", ".chatgpt.com"),
        ] {
            let foreign = fixture("SID", "private-foreign", foreign_domain);
            let mut foreign_host = foreign.clone();
            foreign_host.domain = foreign_domain.trim_start_matches('.').to_owned();
            let own = fixture("SID", "private-own", own_domain);

            // Current main rejects foreign-only material before attempting any
            // cookie replay; this must remain fail-closed, not a vacuous success.
            let source = snapshot(vec![foreign.clone(), foreign_host.clone()], &[]);
            assert!(planned_cookie_replay(&source, provider, 1000.0).is_err());

            // Applicable origin storage permits a scoped zero-cookie plan;
            // foreign twins must still not be copied or counted as drops.
            let source = snapshot(
                vec![foreign.clone(), foreign_host.clone()],
                &[("synthetic-preference", "not-a-credential")],
            );
            let (planned, dropped) = planned_cookie_replay(&source, provider, 1000.0).unwrap();
            assert!(planned.is_empty());
            assert_eq!(dropped, 0, "foreign twins cannot normalize this provider");

            let source = snapshot(vec![foreign, own.clone(), foreign_host], &[]);
            let (planned, dropped) = planned_cookie_replay(&source, provider, 1000.0).unwrap();
            assert_eq!(planned.len(), 1);
            assert_eq!(planned[0].value, "private-own");
            assert_eq!(dropped, 0);

            let mut own_host = own.clone();
            own_host.domain = own_domain.trim_start_matches('.').to_owned();
            let source = snapshot(vec![own, own_host], &[]);
            let (planned, dropped) = planned_cookie_replay(&source, provider, 1000.0).unwrap();
            assert_eq!(planned.len(), 1);
            assert_eq!(dropped, 1, "actual provider scope twin must count");
        }

        // Deferred providers retain the historical all-cookie replay plan,
        // even though the later restore loop ignores out-of-scope material.
        let foreign = fixture("SID", "private-deferred", ".meta.ai");
        let mut foreign_host = foreign.clone();
        foreign_host.domain = "meta.ai".to_owned();
        let source = snapshot(vec![foreign, foreign_host], &[]);
        let (legacy, dropped) = planned_cookie_replay(&source, "claude", 1000.0).unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!(dropped, 1);
    }

    #[test]
    fn replay_fidelity_labels_follow_selected_provider_not_foreign_metadata() {
        let mut foreign = fixture("SID", "foreign-private-value", ".meta.ai");
        foreign.expires = Some(2_000_000_000.0);
        foreign.same_site = Some("Strict".to_owned());
        let own = fixture("SID", "selected-private-value", ".chatgpt.com");
        let file = snapshot(vec![foreign, own], &[]);
        let (planned, normalized) = planned_cookie_replay(&file, "chatgpt", 1000.0).unwrap();

        assert_eq!(planned.len(), 1);
        assert_eq!(normalized, 0);
        let fidelity = replay_fidelity_limits(&planned, normalized);
        assert_eq!(fidelity.expiry, "expiry_not_provided");
        assert_eq!(fidelity.same_site, "same_site_not_provided");
        // The old full-snapshot input would have mislabeled the selected
        // provider as having cookie expiry and SameSite replay limitations.
        let unrelated = replay_fidelity_limits(&file.cookies, normalized);
        assert_eq!(unrelated.expiry, "expiry_unobservable_in_jar_readback");
        assert_eq!(
            unrelated.same_site,
            "same_site_unobservable_in_jar_readback"
        );

        let redacted = format!("{fidelity:?}");
        for private in [
            "SID",
            "foreign-private-value",
            "selected-private-value",
            "meta.ai",
        ] {
            assert!(!redacted.contains(private));
        }
    }

    #[test]
    fn expiry_first_coverage_matches_actual_live_scope_replay() {
        for (provider, root) in [("chatgpt", "chatgpt.com"), ("metaai", "meta.ai")] {
            let mut expired_preferred = fixture("SID", "expired-private", &format!(".{root}"));
            expired_preferred.expires = Some(50.0);
            let live = fixture("SID", "live-private", root);
            for cookies in [
                vec![expired_preferred.clone(), live.clone()],
                vec![live.clone(), expired_preferred.clone()],
            ] {
                let file = snapshot(cookies, &[]);
                let coverage = provider_replay_material_coverage(&file, provider, 1000.0);
                let (planned, normalized) = planned_cookie_replay(&file, provider, 1000.0).unwrap();
                assert_eq!(coverage.eligible_cookies, 1);
                assert_eq!(coverage.invalid_provider_cookies, 1);
                assert_eq!(coverage.normalized_scopes, normalized as u16);
                assert_eq!(coverage.normalized_scopes, 0);
                assert_eq!(coverage.category(), "eligible_cookie_material_unverified");
                assert_eq!(planned.len(), 1);
                assert_eq!(planned[0].value, "live-private");
                assert!(!format!("{coverage:?}").contains("private"));
                assert!(!format!("{coverage:?}").contains(root));
            }
        }
    }

    #[test]
    fn deferred_provider_coverage_retains_legacy_scope_order() {
        let mut expired_preferred = fixture("SID", "expired-private", ".claude.ai");
        expired_preferred.expires = Some(50.0);
        let live = fixture("SID", "live-private", "claude.ai");
        let coverage = provider_replay_material_coverage(
            &snapshot(vec![live, expired_preferred], &[]),
            "claude",
            1000.0,
        );
        assert_eq!(coverage.eligible_cookies, 0);
        assert_eq!(coverage.invalid_provider_cookies, 1);
        assert_eq!(coverage.normalized_scopes, 1);
    }

    #[test]
    fn bounded_aggregate_counts_cannot_expand_untrusted_snapshot_cardinality() {
        assert_eq!(bounded_material_count(0), 0);
        assert_eq!(bounded_material_count(12), 12);
        assert_eq!(bounded_material_count(usize::MAX), 512);
    }
}
