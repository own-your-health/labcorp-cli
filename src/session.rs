//! Where a profile's Labcorp Patient session is kept: the one seam that
//! knows.
//!
//! A [`Session`] is what the web app itself holds once signed in: Okta's
//! access token for the portal API, the Okta session cookies that renew it
//! without a password (docs/api.md, "The session"), and the API host's own
//! cookies. It is kept as one JSON entry per profile, `<storage name>/session`, in
//! labcorp's vault (`pk_cli_auth::vault`, cli-common DESIGN.md §2.5): each
//! entry an encrypted owner-only file under `~/.config/labcorp/vault/`, all
//! under one key, the keychain item `vault-key` in `piekstra.labcorp`. A new
//! build of labcorp asks the keychain once, however many profiles are signed
//! in, and a run with nothing stored reads no keychain item at all.
//!
//! [`KEYCHAIN_SERVICE_ENV`] names another keychain service for the key, for
//! the tests and the smoke run, and moves the vault under
//! `$XDG_CONFIG_HOME/labcorp/vault`, which must then be set: a test's vault
//! is never the owner's. While it is set ([`hermetic`]) nothing touches the
//! real browser profiles either.

use std::path::PathBuf;

use pk_cli_auth::profile::{remove_vault_leftover, vault_leftovers};
use pk_cli_auth::refresh_lock::RefreshLock;
use pk_cli_auth::vault::{self, Vault, KEY_UNUSABLE};
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{ProfileName, StoredProfile};
use pk_cli_core::{CliError, Reason};
use pk_cli_secrets::{CredentialStore, Secret};
use serde::{Deserialize, Serialize};

use crate::cli::BIN;

/// Names the keychain service holding the vault's key instead of
/// `piekstra.labcorp`, and moves the vault under `$XDG_CONFIG_HOME`. For the
/// tests and the smoke run only.
pub const KEYCHAIN_SERVICE_ENV: &str = "LABCORP_KEYCHAIN_SERVICE";

/// The stored session. The token and the cookie headers are secrets; the
/// rest is what `auth status` reports.
pub struct Session {
    /// The Okta access token the portal API takes as a bearer.
    pub access_token: Secret,
    /// When the access token expires, Unix seconds (its `exp`).
    pub expires_at: u64,
    /// The `Cookie` header Okta's sign-in host takes: its session, which
    /// renews the access token with `prompt=none` and no password.
    pub okta_cookies: Option<Secret>,
    /// The `Cookie` header of the portal API's own host, if it set one.
    pub api_cookies: Option<Secret>,
    /// The browser's user agent, sent on every read.
    pub user_agent: Option<String>,
    /// When the browser sign-in captured it, RFC 3339 UTC.
    pub captured_at: String,
    /// When the access token was last renewed, RFC 3339 UTC.
    pub renewed_at: Option<String>,
}

#[derive(Serialize)]
struct EntryOut<'a> {
    access_token: &'a str,
    expires_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    okta_cookies: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_cookies: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_agent: Option<&'a str>,
    captured_at: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    renewed_at: Option<&'a str>,
}

#[derive(Deserialize)]
struct EntryIn {
    access_token: String,
    expires_at: u64,
    #[serde(default)]
    okta_cookies: Option<String>,
    #[serde(default)]
    api_cookies: Option<String>,
    #[serde(default)]
    user_agent: Option<String>,
    captured_at: String,
    #[serde(default)]
    renewed_at: Option<String>,
}

impl Session {
    fn entry(&self) -> EntryOut<'_> {
        EntryOut {
            access_token: self.access_token.expose(),
            expires_at: self.expires_at,
            okta_cookies: self.okta_cookies.as_ref().map(Secret::expose),
            api_cookies: self.api_cookies.as_ref().map(Secret::expose),
            user_agent: self.user_agent.as_deref(),
            captured_at: &self.captured_at,
            renewed_at: self.renewed_at.as_deref(),
        }
    }

    /// The session an entry holds; `None` for one with an empty token.
    fn from_entry(read: EntryIn) -> Option<Session> {
        let nonempty = |v: Option<String>| v.filter(|s| !s.is_empty()).map(Secret::new);
        (!read.access_token.is_empty()).then(|| Session {
            access_token: Secret::new(read.access_token),
            expires_at: read.expires_at,
            okta_cookies: nonempty(read.okta_cookies),
            api_cookies: nonempty(read.api_cookies),
            user_agent: read.user_agent,
            captured_at: read.captured_at,
            renewed_at: read.renewed_at,
        })
    }

    /// Whether the access token is past its expiry, or within `skew`
    /// seconds of it, at `now` (Unix seconds).
    pub fn expired(&self, now: u64, skew: u64) -> bool {
        now.saturating_add(skew) >= self.expires_at
    }
}

/// What the vault has for a profile.
pub enum Held {
    Nothing,
    Session(Box<Session>),
    /// An entry that can never be read: the vault's key is lost or no key
    /// ([`KEY_UNUSABLE`]), or the entry itself is damaged. It can only be
    /// removed.
    Lost(CliError),
}

/// The sessions, one per profile.
pub struct SessionStore {
    vault: Vault,
    /// Held around every write and removal of a session.
    pub lock: RefreshLock,
}

impl SessionStore {
    /// The store every command uses: the vault of `piekstra.labcorp`, or
    /// with [`KEYCHAIN_SERVICE_ENV`] a test's ([`hermetic`]).
    pub fn open() -> Result<SessionStore, CliError> {
        let vault = match service_override(service_env().as_deref()) {
            None => Vault::for_binary(BIN)?,
            Some(service) => Vault::new(CredentialStore::new(service), test_vault_dir()?),
        };
        let lock = match hermetic() {
            false => RefreshLock::for_binary(BIN)?,
            true => lock_beside(&vault),
        };
        Ok(SessionStore { vault, lock })
    }

    /// A store over `vault`: the tests' in-memory one
    /// (`Vault::new(MemoryKeys::new(), dir)`).
    pub fn with_vault(vault: Vault) -> SessionStore {
        let lock = lock_beside(&vault);
        SessionStore { vault, lock }
    }

    /// The vault: `auth key` reads its key.
    pub fn vault(&self) -> &Vault {
        &self.vault
    }

    /// What is stored for the profile. An entry that can never be read is
    /// [`Held::Lost`], which names the profile and the command that removes it,
    /// never what it holds. A keychain that refused, did not answer or is out
    /// of reach is an error: the entry is fine, and the same command works
    /// later.
    pub fn held(&self, profile: &StoredProfile) -> Result<Held, CliError> {
        let raw = match self.vault.get(&entry(profile)) {
            Ok(Some(raw)) => raw,
            Ok(None) => return Ok(Held::Nothing),
            // Told apart by these two, never by `CredentialUnreadable`: a
            // dialog that nobody answered has that reason too.
            Err(e) if e.remedy() == Some(vault::REMEDY_DELETE_ENTRY) || e.reason() == Some(KEY_UNUSABLE) => {
                return Ok(Held::Lost(remedied(e, profile.name())))
            }
            Err(e) => return Err(e),
        };
        let read = serde_json::from_str::<EntryIn>(raw.expose()).ok();
        Ok(match read.and_then(Session::from_entry) {
            Some(session) => Held::Session(Box::new(session)),
            None => Held::Lost(unreadable(profile.name())),
        })
    }

    /// [`held`](Self::held), with a lost entry as an error.
    pub fn get(&self, profile: &StoredProfile) -> Result<Option<Session>, CliError> {
        match self.held(profile)? {
            Held::Nothing => Ok(None),
            Held::Session(session) => Ok(Some(*session)),
            Held::Lost(e) => Err(e),
        }
    }

    /// The profile's session, for a command that reads the site: none
    /// stored is exit 3, with the sign-in that stores one.
    pub fn load(&self, profile: &StoredProfile) -> Result<Session, CliError> {
        let name = profile.name();
        self.get(profile)?.ok_or_else(|| {
            CliError::Auth(format!("no Labcorp Patient session is stored for profile `{name}`"))
                .because(Reason::NoCredential)
                .with_remedy(format!("{BIN} auth login --browser --profile {name}"))
        })
    }

    pub fn put(&self, profile: &StoredProfile, session: &Session) -> Result<(), CliError> {
        self.vault
            .put_json(&entry(profile), &session.entry())
            .map_err(|e| remedied(e, profile.name()))
    }

    /// Exit 5 when the keychain is out of reach, which [`delete`](Self::delete)
    /// would meet only after the browser profile is gone. It reads nothing and
    /// raises no dialog.
    pub fn reachable(&self) -> Result<(), CliError> {
        self.vault.reachable()
    }

    /// Delete the profile's session, which is all labcorp keeps for it in the
    /// vault. Whether there was one. By name, not by listing the vault
    /// (`Vault::remove_owned`), so it needs no key: `profiles remove` and
    /// `auth logout` work with the key lost and raise no keychain dialog.
    pub fn delete(&self, profile: &StoredProfile) -> Result<bool, CliError> {
        Ok(self.vault.remove_entries(profile.storage(), &[SESSION])? > 0)
    }

    /// The vault's part of `profiles leftovers`.
    pub fn leftovers(&self, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
        vault_leftovers(&self.vault, args, &[], found).map_err(lost_key)
    }

    /// Read the vault's key, if the vault has any entry, whoever's: a session
    /// cannot be stored, or a leftover deleted, without it. So a keychain that
    /// refuses or does not answer, or a lost key, stops a command before it
    /// starts. With nothing stored it reads nothing.
    pub fn check_key(&self) -> Result<(), CliError> {
        self.vault.names().map(drop).map_err(lost_key)
    }

    /// Delete the entries counted in `left`, which no profile has.
    pub fn remove_leftover(&self, left: &Leftover) -> Result<(), CliError> {
        let removed = self.lock.forget(|| remove_vault_leftover(&self.vault, left));
        removed.map(drop).map_err(lost_key)
    }

    /// Remove every session and the vault's key, for every `--config`
    /// (`auth reset`). How many entries were removed. Through the lock, as
    /// every removal is, so a read or a sign-in that is finishing cannot put
    /// its session back.
    pub fn clear(&self) -> Result<usize, CliError> {
        self.lock.forget(|| self.vault.clear())
    }
}

/// The one entry labcorp keeps in the vault for a profile.
const SESSION: &str = "session";

/// The vault entry of a profile's session.
fn entry(profile: &StoredProfile) -> String {
    profile.storage().entry(SESSION)
}

/// The vault's errors with labcorp's own commands as their remedies.
fn remedied(e: CliError, profile: &ProfileName) -> CliError {
    match e.remedy() {
        Some(vault::REMEDY_DELETE_ENTRY) => e
            .with_remedy(format!("{BIN} auth logout --profile {profile}, then sign in again"))
            .because(Reason::CredentialUnreadable),
        _ => lost_key(e),
    }
}

/// The error of a lost key, naming labcorp's own way out.
pub fn lost_key(e: CliError) -> CliError {
    match e.remedy() {
        Some(vault::REMEDY_CLEAR) => e.with_remedy(format!(
            "{BIN} auth reset removes every session and the key, for every --config; then sign in again"
        )),
        _ => e,
    }
}

fn unreadable(profile: &ProfileName) -> CliError {
    CliError::Keychain(format!(
        "the session stored for profile `{profile}` is not the shape this labcorp writes"
    ))
    .because(Reason::CredentialUnreadable)
    .with_remedy(format!("{BIN} auth logout --profile {profile}, then sign in again"))
}

/// Whether [`KEYCHAIN_SERVICE_ENV`] points the store elsewhere: a test or
/// the smoke run, under which nothing reads or removes the owner's kept
/// browser profiles.
pub fn hermetic() -> bool {
    service_override(service_env().as_deref()).is_some()
}

/// A test's vault: under `$XDG_CONFIG_HOME/labcorp`, which must be set, so a
/// test never opens the owner's `~/.config/labcorp/vault`.
fn test_vault_dir() -> Result<PathBuf, CliError> {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(base) => Ok(PathBuf::from(base).join(BIN).join("vault")),
        None => Err(CliError::Usage(format!(
            "{KEYCHAIN_SERVICE_ENV} is for tests and goes with XDG_CONFIG_HOME, so a test's vault is never the \
             owner's"
        ))),
    }
}

/// The variable's value. One that is not UTF-8 still counts as set, so it
/// never falls back to the real service.
fn service_env() -> Option<String> {
    std::env::var_os(KEYCHAIN_SERVICE_ENV).map(|v| v.to_string_lossy().into_owned())
}

/// A blank value names no service.
fn service_override(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// A test's lock, beside its vault.
fn lock_beside(vault: &Vault) -> RefreshLock {
    RefreshLock::at(vault.dir().join("../token-refresh.lock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pk_cli_auth::vault::MemoryKeys;
    use std::sync::Arc;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("labcorp-session-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("vault")
    }

    fn stored(name: &str) -> StoredProfile {
        let p: pk_cli_config::profile::Profiles = serde_json::from_str(&format!(r#"{{"{name}":{{}}}}"#)).unwrap();
        p.stored(&ProfileName::parse(name).unwrap()).unwrap()
    }

    fn home() -> StoredProfile {
        stored("home")
    }

    fn dummy() -> Session {
        Session {
            access_token: Secret::new("dummy.access.token"),
            expires_at: 2_000_000_000,
            okta_cookies: Some(Secret::new("dummy_idx=1")),
            api_cookies: None,
            user_agent: Some("Mozilla/5.0 (test)".into()),
            captured_at: "2026-01-02T03:04:05Z".into(),
            renewed_at: None,
        }
    }

    #[test]
    fn a_blank_service_names_none() {
        assert_eq!(service_override(None), None);
        assert_eq!(service_override(Some("  ")), None);
        assert_eq!(
            service_override(Some("piekstra.labcorp.hermetic-tests")),
            Some("piekstra.labcorp.hermetic-tests")
        );
    }

    /// One entry per profile; storing one profile's session leaves another's
    /// alone, a store with nothing in it reads no key, and no secret is on
    /// disk in the clear.
    #[test]
    fn each_profile_has_its_own_entry() {
        let dir = temp_dir("entries");
        let keys = Arc::new(MemoryKeys::new());
        let store = SessionStore::with_vault(Vault::new(keys.clone(), &dir));
        let work = stored("work");
        assert!(store.get(&home()).unwrap().is_none());
        assert_eq!(keys.reads(), 0, "nothing stored, nothing read");
        assert_eq!(entry(&home()), "home/session");

        store.put(&home(), &dummy()).unwrap();
        let read = store.get(&home()).unwrap().unwrap();
        assert_eq!(read.access_token.expose(), "dummy.access.token");
        assert_eq!(read.expires_at, 2_000_000_000);
        assert_eq!(read.okta_cookies.as_ref().map(Secret::expose), Some("dummy_idx=1"));
        assert!(read.api_cookies.is_none());
        assert_eq!(read.user_agent.as_deref(), Some("Mozilla/5.0 (test)"));
        assert!(store.get(&work).unwrap().is_none());

        for file in std::fs::read_dir(&dir).unwrap() {
            let bytes = std::fs::read(file.unwrap().path()).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("dummy.access") && !text.contains("dummy_idx"));
        }
        assert!(store.delete(&home()).unwrap());
        assert!(!store.delete(&home()).unwrap());
        assert!(store.load(&home()).err().unwrap().is_auth());
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn expiry_counts_the_skew() {
        let s = dummy();
        assert!(!s.expired(1_999_999_000, 60));
        assert!(s.expired(1_999_999_950, 60));
        assert!(s.expired(2_000_000_001, 0));
    }

    /// An entry of another shape names the profile and the command that
    /// removes it, never what it holds.
    #[test]
    fn an_unreadable_entry_is_named_not_quoted() {
        let dir = temp_dir("unreadable");
        let vault = Vault::new(MemoryKeys::new(), &dir);
        vault
            .put("home/session", &Secret::new(r#"{"token":"dummy_secret"}"#))
            .unwrap();
        vault
            .put(
                "work/session",
                &Secret::new(r#"{"access_token":"","expires_at":1,"captured_at":"x"}"#),
            )
            .unwrap();
        let store = SessionStore::with_vault(vault);
        for name in ["home", "work"] {
            let e = store.get(&stored(name)).err().unwrap();
            assert_eq!(e.reason(), Some(Reason::CredentialUnreadable), "{name}");
            assert!(!e.to_string().contains("dummy"), "{e}");
            assert!(
                e.remedy().unwrap().contains(&format!("auth logout --profile {name}")),
                "{e}"
            );
        }
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    /// A read writes its session back while `auth reset` runs: the reset
    /// waits for it and removes that one too.
    #[test]
    fn a_reset_during_a_write_back_leaves_no_session() {
        let dir = temp_dir("reset");
        let keys = Arc::new(MemoryKeys::new());
        let open = || SessionStore::with_vault(Vault::new(keys.clone(), &dir));
        let (who, reading) = (stored("adult1"), open());
        reading.put(&who, &dummy()).unwrap();
        std::thread::scope(|s| {
            let reset = reading
                .lock
                .hold(|| {
                    let reset = s.spawn(|| open().clear());
                    // The reset's first removal, which does not wait.
                    let started = std::time::Instant::now();
                    while reading.vault.contains(&entry(&who))? {
                        assert!(started.elapsed().as_secs() < 10, "the reset removed nothing");
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    reading.put(&who, &dummy())?;
                    Ok(reset)
                })
                .unwrap();
            assert_eq!(reset.join().unwrap().unwrap(), 1);
        });
        assert!(open().get(&who).unwrap().is_none());
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    /// `profiles leftovers` lists and deletes sessions no profile has, and
    /// leaves a configured profile's.
    #[test]
    fn leftovers_are_sessions_no_profile_has() {
        let dir = temp_dir("leftovers");
        let store = SessionStore::with_vault(Vault::new(MemoryKeys::new(), &dir));
        for name in ["adult1", "adult2"] {
            store.put(&stored(name), &dummy()).unwrap();
        }
        let profiles: pk_cli_config::profile::Profiles = serde_json::from_str(r#"{"adult1":{}}"#).unwrap();
        let list = || {
            let mut found = Leftovers::new(BIN, &profiles).unwrap();
            store.leftovers(&LeftoversArgs::default(), &mut found).unwrap();
            found.list().leftovers
        };
        let left = list();
        assert_eq!((left.len(), left[0].storage_name.as_str()), (1, "adult2"));
        store.remove_leftover(&left[0]).unwrap();
        assert!(list().is_empty());
        assert!(store.get(&stored("adult1")).unwrap().is_some());
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }
}
