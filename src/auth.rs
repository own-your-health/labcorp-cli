//! `auth login`, `auth status`, `auth logout` and `auth reset`, and what
//! `profiles remove` removes: a Labcorp Patient session per profile, kept
//! through [`SessionStore`], which alone knows where.
//!
//! A `--browser` sign-in runs Chrome in the profile's own kept browser
//! profile (`Launch::profile_name`), so Labcorp remembers each account's
//! device apart and one account's window never opens signed in as another;
//! `auth logout --profile <NAME>` removes the session, then that browser
//! profile. While `LABCORP_KEYCHAIN_SERVICE` points the store elsewhere
//! ([`session::hermetic`]), nothing touches the real browser profiles: `auth
//! status` does not report them, `auth logout` leaves them in place, and
//! `auth login --browser` signs in through a fresh one.

use pk_cli_auth::profile::{browser_signin, remove_with_browser};
use pk_cli_auth::refresh_lock::RefreshLock;
use pk_cli_auth::vault::KEY_UNUSABLE;
use pk_cli_auth::{AuthLogin, AuthMethod, AuthStatus};
use pk_cli_browser::BrowserError;
use pk_cli_config::profile::command::DropEntry;
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{ProfileName, Profiles, StorageName, StoredProfile};
use pk_cli_core::{output, CliError};
use serde_json::{json, Value};
use std::cell::Cell;

use crate::cli::{LoginCmd, BIN};
use crate::session::{self, Held, Session, SessionStore, KEYCHAIN_SERVICE_ENV};
use crate::site;

// ----------------------------------------------------------------- login

/// `load` reads the profiles as they are now: a sign-in whose profile was
/// removed meanwhile stores nothing.
pub fn login(
    cmd: &LoginCmd,
    signed_in: &StoredProfile,
    json: bool,
    quiet: bool,
    load: impl Fn() -> Result<Profiles, CliError>,
) -> Result<(), CliError> {
    let profile = signed_in.name();
    if !cmd.browser.browser {
        return Err(CliError::Usage(format!(
            "pass --browser: `{BIN} auth login --browser --profile {profile}` opens a Chrome window on \
             patient.labcorp.com, where the account signs in on Labcorp's own page"
        )));
    }
    let capture = |scratch| site::browser_session(signed_in, scratch, !cmd.no_verify, quiet);
    login_in(&SessionStore::open()?, cmd, signed_in, json, quiet, load, capture)
}

/// [`login`] into `store`, with `capture` the sign-in in the browser.
fn login_in(
    store: &SessionStore,
    cmd: &LoginCmd,
    signed_in: &StoredProfile,
    json: bool,
    quiet: bool,
    load: impl Fn() -> Result<Profiles, CliError>,
    capture: impl FnOnce(bool) -> Result<Session, CliError>,
) -> Result<(), CliError> {
    let profile = signed_in.name();
    let verify = !cmd.no_verify;
    // Before Chrome opens, so no sign-in is spent on a session that would not
    // be stored.
    // The key is read whoever's entry is there: without it nothing can be
    // stored, for a profile that has no session yet either. Not with an empty
    // vault, though its keychain item can still be there (`auth logout` leaves
    // it): then the first read of the key is the one that stores.
    store.check_key()?;
    let stored = match store.held(signed_in)? {
        Held::Nothing => false,
        Held::Session(_) => true,
        Held::Lost(_) => true,
    };
    if stored && !cmd.overwrite {
        return Err(CliError::Usage(format!(
            "a Labcorp Patient session is already stored for profile `{profile}`; pass --overwrite to \
             replace it (`{BIN} auth logout --profile {profile}` removes it)"
        )));
    }
    let scratch = cmd.browser.fresh_profile || session::hermetic();
    if scratch && !cmd.browser.fresh_profile && !quiet {
        eprintln!(
            "{KEYCHAIN_SERVICE_ENV} is set, so this sign-in uses a fresh browser profile and leaves the kept one alone"
        );
    }
    browser_signin(
        &store.lock,
        load,
        signed_in,
        || capture(scratch),
        |_, session| store.put(signed_in, &session),
        forget_browser,
    )?;
    if verify {
        if !quiet {
            eprintln!("Labcorp Patient session stored for profile `{profile}`");
        }
    } else {
        // Even under -q: the session is stored with nothing to show it works.
        eprintln!(
            "warning: the session was stored unverified (--no-verify): no read checked it. \
             `{BIN} auth login --browser --profile {profile} --overwrite` replaces it"
        );
    }
    if json {
        output::json(&AuthLogin::stored(verify).to_json());
    }
    Ok(())
}

// ---------------------------------------------------------------- status

/// `auth status`: local facts only, no request.
pub fn status(stored_profile: &StoredProfile, json: bool, quiet: bool) -> Result<(), CliError> {
    let profile = stored_profile.name();
    let store = SessionStore::open()?;
    let (stored, session) = match store.held(stored_profile)? {
        Held::Nothing => (false, None),
        Held::Session(session) => (true, Some(*session)),
        Held::Lost(e) if e.reason() == Some(KEY_UNUSABLE) => return Err(e),
        Held::Lost(e) => {
            eprintln!("warning: {}", e.message());
            (true, None)
        }
    };
    let mut status = AuthStatus::new(true, session.is_some(), AuthMethod::BrowserSession);
    status.account = Some(profile.as_str().to_string());
    status.credential_in_keychain = Some(stored);
    let (kept, line) = browser_profile_status(session::hermetic(), || {
        pk_cli_browser::named_profile_exists(BIN, stored_profile.storage())
    });
    status.browser_profile = kept;
    if let (Some(line), false) = (line, quiet) {
        eprintln!("{line}");
    }
    let mut extra = serde_json::Map::new();
    if let Some(s) = &session {
        extra.insert("captured_at".into(), json!(s.captured_at));
        if let Some(at) = &s.renewed_at {
            extra.insert("renewed_at".into(), json!(at));
        }
        extra.insert("token_expires_at".into(), json!(crate::time::rfc3339(s.expires_at)));
        extra.insert("renewable".into(), json!(s.okta_cookies.is_some()));
    }
    if json {
        let mut v = status.to_json();
        for (k, val) in extra {
            v[k] = val;
        }
        output::json(&v);
    } else {
        status.render();
        if let Some(s) = &session {
            println!("Captured:      {}", s.captured_at);
            if let Some(at) = &s.renewed_at {
                println!("Renewed:       {at}");
            }
            println!("Token until:   {}", crate::time::rfc3339(s.expires_at));
            println!(
                "Renewable:     {}",
                if s.okta_cookies.is_some() {
                    "while Labcorp's sign-in session lasts"
                } else {
                    "no"
                }
            );
        }
    }
    Ok(())
}

/// `auth status`'s browser field: whether a `--browser` sign-in keeps a
/// profile here, not whether it is signed in, and any line for stderr. A
/// profile that needs repair is a warning and leaves the field out, and so
/// does [`KEYCHAIN_SERVICE_ENV`], under which nothing reads the real profile.
/// The check is passed in: the binary binds it to `named_profile_exists`, the
/// tests to `named_profile_exists_in` under a temp dir.
fn browser_profile_status(
    overridden: bool,
    exists: impl FnOnce() -> Result<bool, BrowserError>,
) -> (Option<bool>, Option<String>) {
    if overridden {
        return (
            None,
            Some(format!(
                "{KEYCHAIN_SERVICE_ENV} is set, so the kept browser profile is not reported"
            )),
        );
    }
    match exists() {
        Ok(kept) => (Some(kept), None),
        Err(e) => (None, Some(format!("warning: {e}"))),
    }
}

// ---------------------------------------------------------------- logout

pub fn logout(profile: &StoredProfile, json: bool, quiet: bool) -> Result<(), CliError> {
    let done = forget_login(profile)?;
    if json {
        output::json(&done.to_json());
    } else if !quiet {
        eprintln!("{}", done.line());
    }
    Ok(())
}

/// What a login keeps, removed: the profile's session, then the browser
/// profile its `--browser` sign-in keeps (`forget_named_profile`), which
/// [`session::hermetic`] leaves alone.
fn forget_login(profile: &StoredProfile) -> Result<LoggedOut, CliError> {
    let store = SessionStore::open()?;
    let forget = (!session::hermetic()).then_some(|| pk_cli_browser::forget_named_profile(BIN, profile.storage()));
    run_logout(&store.lock, || store.delete(profile), forget, profile.name())
}

/// `profiles remove`: the browser profile, the session and the config entry,
/// in that order; refused while Chrome is open on the profile.
pub fn remove_login(gone: &StoredProfile, drop_entry: DropEntry<'_>) -> Result<(), CliError> {
    remove_from(&SessionStore::open()?, gone, forget_browser, drop_entry)
}

/// [`remove_login`] over `store`. It reads no keychain item.
fn remove_from(
    store: &SessionStore,
    gone: &StoredProfile,
    forget_browser: impl Fn(&StorageName) -> Result<bool, BrowserError>,
    drop_entry: DropEntry<'_>,
) -> Result<(), CliError> {
    remove_with_browser(
        &store.lock,
        gone,
        || store.reachable(),
        forget_browser,
        || store.delete(gone),
        drop_entry,
    )
    .map(drop)
}

/// What `profiles leftovers` looks at: the vault, and the browser profiles
/// unless [`session::hermetic`].
pub fn leftovers(args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
    SessionStore::open()?.leftovers(args, found)?;
    if !session::hermetic() {
        for storage in pk_cli_browser::named_profiles(BIN)? {
            found.browser_profile(storage);
        }
    }
    Ok(())
}

/// The steps that can refuse come first, with everything then left in place:
/// the keychain, then the browser profile (a Chrome still open on it).
pub fn remove_leftover(left: &Leftover) -> Result<(), CliError> {
    remove_leftover_from(&SessionStore::open()?, left, forget_browser)
}

/// [`remove_leftover`] over `store`.
fn remove_leftover_from(
    store: &SessionStore,
    left: &Leftover,
    forget_browser: impl Fn(&StorageName) -> Result<bool, BrowserError>,
) -> Result<(), CliError> {
    if left.entries > 0 {
        store.check_key()?;
    }
    forget_browser(&left.storage_name)?;
    store.remove_leftover(left)
}

/// The kept browser profile, which [`session::hermetic`] leaves alone.
fn forget_browser(storage: &StorageName) -> Result<bool, BrowserError> {
    if session::hermetic() {
        return Ok(false);
    }
    pk_cli_browser::forget_named_profile(BIN, storage)
}

/// What `auth logout` removed (`auth-logout/v1`).
#[derive(Debug, PartialEq, Eq)]
pub struct LoggedOut {
    pub session_removed: bool,
    /// `None` when the profile was left alone ([`KEYCHAIN_SERVICE_ENV`]).
    pub browser_profile_removed: Option<bool>,
}

impl LoggedOut {
    fn to_json(&self) -> Value {
        let mut v = json!({ "schema": "auth-logout/v1", "session_removed": self.session_removed });
        if let Some(removed) = self.browser_profile_removed {
            v["browser_profile_removed"] = removed.into();
        }
        v
    }

    fn line(&self) -> String {
        format!(
            "logged out: {}; {}",
            session_said(self.session_removed),
            profile_said(self.browser_profile_removed)
        )
    }
}

fn session_said(removed: bool) -> &'static str {
    if removed {
        "the session was removed from the vault"
    } else {
        "no session was stored"
    }
}

fn profile_said(removed: Option<bool>) -> String {
    match removed {
        Some(true) => "the browser profile was removed".into(),
        Some(false) => "no browser profile was kept".into(),
        None => format!("{KEYCHAIN_SERVICE_ENV} is set, so the kept browser profile was left alone"),
    }
}

/// `auth logout`'s two removals: the session first, under `lock`, then the
/// browser profile (`None` leaves it alone). A session that could not be
/// deleted stops it, with the browser profile left too. One that was deleted
/// while another process kept the lock does not: the browser profile goes as
/// well, and the error then says what to do about a renewal in flight. The
/// removals are passed in, so a test never removes the owner's session or
/// profile.
fn run_logout(
    lock: &RefreshLock,
    delete_session: impl Fn() -> Result<bool, CliError>,
    forget_profile: Option<impl FnOnce() -> Result<bool, BrowserError>>,
    who: &ProfileName,
) -> Result<LoggedOut, CliError> {
    let again = format!("run `{BIN} auth logout --profile {who}` again");
    // Whether there was a session, once a delete has gone through.
    let deleted = Cell::new(None);
    let settled = lock.forget(|| {
        let found = delete_session()?;
        deleted.set(Some(deleted.get().unwrap_or(false) || found));
        Ok(())
    });
    let Some(session_removed) = deleted.get() else {
        return Err(match settled {
            Err(e) if e.remedy().is_none() => e.with_remedy(format!("the browser profile was left in place; {again}")),
            Err(e) => e,
            Ok(()) => CliError::Other("the session was not deleted".into()),
        });
    };
    let browser = forget_profile.map(|forget| forget()).transpose();
    if let Err(e) = settled {
        // The lock's error first: a renewal in flight can store the session
        // again, so the browser profile is not all that is left.
        let said = match browser {
            Ok(removed) => profile_said(removed),
            Err(b) => {
                eprintln!("warning: {b}");
                "the browser profile was left in place".into()
            }
        };
        return Err(match e.remedy() {
            None => e.with_remedy(format!("{said}; {again}")),
            Some(_) => e,
        });
    }
    let browser_profile_removed = browser.map_err(|e| {
        CliError::from(e).with_remedy(format!(
            "{}; the browser profile is all that is left: {again}",
            session_said(session_removed)
        ))
    })?;
    Ok(LoggedOut {
        session_removed,
        browser_profile_removed,
    })
}

// ----------------------------------------------------------------- reset

/// What `auth reset` asks. One vault serves every `--config`, so it names
/// how many sessions no profile of this one has, when the vault can be
/// listed without a keychain dialog; its key is often why one resets it.
fn reset_question(store: &SessionStore, load: impl FnOnce() -> Result<Profiles, CliError>) -> String {
    let quietly = LeftoversArgs {
        no_dialog: true,
        ..Default::default()
    };
    let others = load().and_then(|profiles| {
        let mut found = Leftovers::new(BIN, &profiles)?;
        store.leftovers(&quietly, &mut found)?;
        Ok(found.list().leftovers.iter().map(|l| l.entries).sum::<usize>())
    });
    let others = match others {
        Ok(0) | Err(_) => String::new(),
        Ok(1) => ", 1 of them of no profile in this config".into(),
        Ok(n) => format!(", {n} of them of no profile in this config"),
    };
    format!(
        "Remove every Labcorp Patient session in {BIN}'s vault{others}, and the vault's key? Labcorp is not told. Every --config \
         shares the vault. Each profile signs in again after"
    )
}

/// `auth reset`: every session in the vault and its key, whichever `--config`
/// they are of, removed under the refresh lock and the vault's key lock
/// (`SessionStore::clear`). For a key that is lost or damaged, when no
/// session reads; the profiles and the kept browser profiles stay.
/// Destructive, so it asks on a terminal and needs `--force` otherwise
/// (exit 6), decided before the vault is opened.
pub fn reset(
    force: bool,
    interactive: bool,
    json: bool,
    quiet: bool,
    load: impl FnOnce() -> Result<Profiles, CliError>,
) -> Result<(), CliError> {
    let what = "remove every --config's Labcorp Patient sessions and the vault's key";
    pk_cli_core::confirm::require_confirmable(force, interactive, what)?;
    let store = SessionStore::open()?;
    if !force {
        pk_cli_core::confirm::confirm(force, &reset_question(&store, load))?;
    }
    let v = reset_done(&store)?;
    if json {
        output::json(&v);
    } else if !quiet {
        eprintln!("{}", reset_text(&v));
    }
    Ok(())
}

/// The reset itself, once asked, and its `auth-reset/v1` document: the
/// family's (cli-common DESIGN §2.5), `entries_removed` and
/// `ended_at_provider`. `sessions_removed` is the earlier name for the count,
/// deprecated, and goes at the next minor.
pub fn reset_done(store: &SessionStore) -> Result<Value, CliError> {
    let removed = store.clear()?;
    Ok(json!({
        "schema": "auth-reset/v1",
        "entries_removed": removed,
        "sessions_removed": removed,
        "ended_at_provider": false,
        "remedy": format!("sign in again: `{BIN} auth login --browser --profile <NAME>`"),
    }))
}

/// What `auth reset` says on stderr without `--json`.
pub fn reset_text(v: &Value) -> String {
    format!(
        "reset: {} stored session(s) and the vault's key removed, and labcorp was not told; {}",
        v["entries_removed"],
        v["remedy"].as_str().unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> ProfileName {
        ProfileName::parse("home").unwrap()
    }

    fn storage() -> StorageName {
        StorageName::parse("home").unwrap()
    }

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("labcorp-auth-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// A refresh lock of the caller's own: tests run at once, and one that
    /// finds its lock held deletes twice.
    fn own_lock() -> RefreshLock {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("labcorp-auth-lock-{}-{n}", std::process::id());
        RefreshLock::at(std::env::temp_dir().join(name).join("token-refresh.lock"))
    }

    #[test]
    fn auth_status_reports_the_kept_browser_profile() {
        let root = temp_root("status");
        let (kept, line) = browser_profile_status(false, || {
            pk_cli_browser::named_profile_exists_in(&root, BIN, &storage())
        });
        assert_eq!(kept, Some(false));
        assert!(line.is_none());
        let (kept, line) = browser_profile_status(true, || unreachable!("never read under the override"));
        assert_eq!(kept, None);
        assert!(line.unwrap().contains(KEYCHAIN_SERVICE_ENV));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn logout_removes_the_session_then_the_kept_profile() {
        let root = temp_root("logout");
        let done = run_logout(
            &own_lock(),
            || Ok(true),
            Some(|| pk_cli_browser::forget_named_profile_in(&root, BIN, &storage())),
            &home(),
        )
        .unwrap();
        assert_eq!(
            done,
            LoggedOut {
                session_removed: true,
                browser_profile_removed: Some(false)
            }
        );
        assert_eq!(done.to_json()["schema"], "auth-logout/v1");
        let left = run_logout(
            &own_lock(),
            || Ok(false),
            None::<fn() -> Result<bool, BrowserError>>,
            &home(),
        )
        .unwrap();
        assert_eq!(left.browser_profile_removed, None);
        assert!(left.line().contains(KEYCHAIN_SERVICE_ENV));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_logout_that_fails_halfway_says_what_was_done() {
        let untouched = || -> Result<bool, BrowserError> { panic!("the browser profile was touched") };
        let e = run_logout(
            &own_lock(),
            || Err(CliError::Keychain("dummy refusal".into())),
            Some(untouched),
            &home(),
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 1);
        let in_use = || Err(BrowserError::ProfileInUse("a Chrome has it".into()));
        let e = run_logout(&own_lock(), || Ok(true), Some(in_use), &home()).unwrap_err();
        let remedy = e.remedy().unwrap();
        assert!(remedy.contains("the session was removed"), "{remedy}");
        assert!(remedy.contains("auth logout --profile home"), "{remedy}");
    }

    /// A sign-in stores under the config as it is once the person is done:
    /// nothing for a profile removed meanwhile, also when one of its name was
    /// added again, and the same entry for one renamed.
    #[test]
    fn a_sign_in_whose_profile_is_gone_stores_nothing() {
        use pk_cli_auth::vault::{MemoryKeys, Vault};
        use pk_cli_secrets::Secret;
        let root = temp_root("signin");
        let store = SessionStore::with_vault(Vault::new(MemoryKeys::new(), root.join("vault")));
        let now = std::cell::RefCell::new(Profiles::new());
        now.borrow_mut().add(home());
        let cmd = LoginCmd {
            browser: Default::default(),
            overwrite: false,
            no_verify: true,
        };
        let sign_in = |who: &StoredProfile, meanwhile: &dyn Fn(&mut Profiles)| {
            let capture = |_| {
                meanwhile(&mut now.borrow_mut());
                Ok(Session {
                    access_token: Secret::new("dummy"),
                    expires_at: 1,
                    okta_cookies: None,
                    api_cookies: None,
                    user_agent: None,
                    captured_at: "2026-01-02T03:04:05Z".into(),
                    renewed_at: None,
                })
            };
            login_in(&store, &cmd, who, false, true, || Ok(now.borrow().clone()), capture)
        };
        let stored = |name: &str| now.borrow().stored(&ProfileName::parse(name).unwrap()).unwrap();
        for again in [false, true] {
            let who = stored("home");
            let gone = |p: &mut Profiles| {
                p.remove(&home());
                if again {
                    p.add(home());
                }
            };
            assert_eq!(sign_in(&who, &gone).unwrap_err().exit_code(), 1);
            assert!(store.get(&who).unwrap().is_none());
            now.borrow_mut().add(home());
        }
        let who = stored("home");
        sign_in(&who, &|p| {
            p.rename(&home(), &ProfileName::parse("work").unwrap()).unwrap()
        })
        .unwrap();
        assert!(store.get(&stored("work")).unwrap().is_some());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// One vault serves every `--config`: the question says so, with how many
    /// sessions are of no profile here. With the key lost it cannot tell.
    #[test]
    fn a_reset_says_what_it_takes_from_other_configs() {
        use pk_cli_auth::vault::{MemoryKeys, Vault};
        let dir = std::env::temp_dir().join(format!("labcorp-auth-reset-{}", std::process::id()));
        let keys = std::sync::Arc::new(MemoryKeys::new());
        let vault = || Vault::new(keys.clone(), dir.join("vault"));
        for entry in ["adult1/session", "adult2/session"] {
            vault().put(entry, &pk_cli_secrets::Secret::new("{}")).unwrap();
        }
        let asked = |profiles: &str| {
            let profiles: Profiles = serde_json::from_str(profiles).unwrap();
            reset_question(&SessionStore::with_vault(vault()), || Ok(profiles))
        };
        let both = asked(r#"{"adult1":{},"adult2":{}}"#);
        assert!(!both.contains("of them"), "{both}");
        let one = asked(r#"{"adult1":{}}"#);
        assert!(one.contains("vault, 1 of them of no profile"), "{one}");
        keys.forget();
        let lost = asked(r#"{"adult1":{}}"#);
        assert!(!lost.contains("of them"), "{lost}");
        assert!(lost.contains("Every --config shares the vault"), "{lost}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `auth reset` takes every session, and its document is the family's
    /// `auth-reset/v1`: `entries_removed`, with `sessions_removed` kept for this
    /// version (deprecated), `ended_at_provider`, and the command to sign in
    /// again, which its text says too.
    #[test]
    fn a_reset_takes_every_session_and_says_the_shared_fields() {
        use pk_cli_auth::vault::{MemoryKeys, Vault};
        let dir = std::env::temp_dir().join(format!("labcorp-auth-reset-done-{}", std::process::id()));
        let keys = std::sync::Arc::new(MemoryKeys::new());
        let vault = || Vault::new(keys.clone(), dir.join("vault"));
        for entry in ["adult1/session", "adult2/session"] {
            vault().put(entry, &pk_cli_secrets::Secret::new("{}")).unwrap();
        }
        let v = reset_done(&SessionStore::with_vault(vault())).unwrap();
        assert_eq!(v["schema"], "auth-reset/v1", "{v}");
        assert_eq!(v["entries_removed"], 2, "{v}");
        assert_eq!(v["sessions_removed"], v["entries_removed"], "{v}");
        assert_eq!(v["ended_at_provider"], false, "{v}");
        let remedy = "sign in again: `labcorp auth login --browser --profile <NAME>`";
        assert_eq!(v["remedy"], remedy, "{v}");
        assert!(vault().names().unwrap().is_empty());
        assert_eq!(
            reset_text(&v),
            format!("reset: 2 stored session(s) and the vault's key removed, and labcorp was not told; {remedy}")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Counting the other configs' sessions asks the person nothing: with a
    /// keychain that would show a dialog, the question leaves the number out.
    #[test]
    fn a_resets_question_raises_no_keychain_dialog() {
        use pk_cli_auth::vault::{KeyStore, MemoryKeys, Vault};
        use pk_cli_secrets::{QuietRead, Secret};
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use std::sync::Arc;

        /// A keychain whose item opens only through a dialog, as after an
        /// upgrade: each `get` is one.
        struct Asks(MemoryKeys, AtomicUsize);
        impl KeyStore for Asks {
            fn get(&self, account: &str) -> Result<Option<Secret>, CliError> {
                self.1.fetch_add(1, SeqCst);
                self.0.get(account)
            }
            fn set(&self, account: &str, value: &Secret) -> Result<(), CliError> {
                self.0.set(account, value)
            }
            fn delete(&self, account: &str) -> Result<bool, CliError> {
                self.0.delete(account)
            }
            fn get_quiet(&self, _: &str) -> Result<QuietRead, CliError> {
                Ok(QuietRead::NeedsPerson)
            }
        }

        let dir = std::env::temp_dir().join(format!("labcorp-auth-quiet-{}", std::process::id()));
        let keys = Arc::new(Asks(MemoryKeys::new(), AtomicUsize::new(0)));
        let vault = || Vault::new(keys.clone(), dir.join("vault"));
        vault().put("adult9/session", &Secret::new("{}")).unwrap();
        keys.1.store(0, SeqCst);
        let asked = reset_question(&SessionStore::with_vault(vault()), || Ok(Profiles::default()));
        assert!(!asked.contains("of them"), "{asked}");
        assert_eq!(keys.1.load(SeqCst), 0, "a dialog");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `profiles remove` deletes the profile's session and no other's with
    /// the vault's key lost, and without a read that could raise a dialog.
    #[test]
    fn removing_a_profile_needs_no_key() {
        use pk_cli_auth::vault::{KeyStore, MemoryKeys, Vault};
        use pk_cli_secrets::Secret;

        /// A keychain that would ask: any use of it fails the test.
        struct WouldAsk;
        impl KeyStore for WouldAsk {
            fn get(&self, _: &str) -> Result<Option<Secret>, CliError> {
                panic!("the keychain was read")
            }
            fn set(&self, _: &str, _: &Secret) -> Result<(), CliError> {
                panic!("the keychain was written")
            }
            fn delete(&self, _: &str) -> Result<bool, CliError> {
                panic!("the keychain was written")
            }
        }

        let dir = std::env::temp_dir().join(format!("labcorp-auth-remove-{}", std::process::id()));
        let profiles: Profiles = serde_json::from_str(r#"{"adult1":{},"adult2":{}}"#).unwrap();
        let gone = profiles.stored(&ProfileName::parse("adult1").unwrap()).unwrap();
        for lost in [true, false] {
            let keys = std::sync::Arc::new(MemoryKeys::new());
            let open = || Vault::new(keys.clone(), dir.join("vault"));
            for entry in ["adult1/session", "adult2/session"] {
                open().put(entry, &Secret::new("{}")).unwrap();
            }
            let later = if lost {
                keys.forget();
                open()
            } else {
                Vault::new(WouldAsk, dir.join("vault"))
            };
            let reads = keys.reads();
            let dropped = std::cell::Cell::new(false);
            let drop_entry = || {
                dropped.set(true);
                Ok(())
            };
            remove_from(&SessionStore::with_vault(later), &gone, |_| Ok(true), &drop_entry).unwrap();
            assert!(dropped.get() && keys.reads() == reads, "lost: {lost}");
            assert!(!open().contains("adult1/session").unwrap());
            assert!(open().contains("adult2/session").unwrap());
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// A keychain that denies the read, refuses it, does not answer or is out
    /// of reach has lost nothing: a new sign-in and the removal of a leftover
    /// stop before the browser or stdin is touched, with every file as it was,
    /// also for a profile with no session beside another's. `auth logout` reads
    /// no key, and stops only where nothing can be deleted.
    #[test]
    fn a_keychain_that_refuses_stops_with_nothing_changed() {
        use pk_cli_auth::vault::{KeyStore, MemoryKeys, Refusal, Vault};
        use pk_cli_core::Reason;
        use pk_cli_secrets::Secret;
        use std::sync::Arc;
        use std::time::Duration;
        const WAIT: Duration = Duration::from_millis(300);
        /// A dialog that nobody answers within labcorp's wait.
        struct Unanswered(Arc<MemoryKeys>);
        impl KeyStore for Unanswered {
            fn get(&self, account: &str) -> Result<Option<Secret>, CliError> {
                std::thread::sleep(WAIT * 3);
                self.0.get(account)
            }
            fn set(&self, account: &str, value: &Secret) -> Result<(), CliError> {
                self.0.set(account, value)
            }
            fn delete(&self, account: &str) -> Result<bool, CliError> {
                self.0.delete(account)
            }
        }
        let dir = std::env::temp_dir().join(format!("labcorp-auth-refused-{}", std::process::id()));
        let keys = Arc::new(MemoryKeys::new());
        let open = |keys: Arc<dyn KeyStore>| {
            SessionStore::with_vault(Vault::new(keys, dir.join("vault")).bound_key_reads(WAIT))
        };
        let profiles: Profiles = serde_json::from_str(r#"{"adult1":{},"adult3":{}}"#).unwrap();
        let stored = |name: &str| profiles.stored(&ProfileName::parse(name).unwrap()).unwrap();
        let (held, new) = (stored("adult1"), stored("adult3"));
        let cmd = LoginCmd {
            browser: Default::default(),
            overwrite: true,
            no_verify: true,
        };
        let sign_in = |store: &SessionStore, who: &StoredProfile| {
            let capture = |_| panic!("the browser was opened");
            login_in(store, &cmd, who, false, true, || Ok(profiles.clone()), capture)
        };
        for entry in ["adult1/session", "adult2/session"] {
            let vault = Vault::new(keys.clone(), dir.join("vault"));
            vault.put(entry, &Secret::new("{}")).unwrap();
        }
        let left = Leftover {
            storage_name: StorageName::parse("adult2").unwrap(),
            entries: 1,
            browser_profile: true,
            files: 0,
        };
        let files = || {
            let all = std::fs::read_dir(dir.join("vault")).unwrap();
            let mut all: Vec<_> = all.map(|f| f.unwrap().path()).collect();
            all.sort();
            let read = |f: std::path::PathBuf| (f.clone(), std::fs::read(f).unwrap());
            all.into_iter().map(read).collect::<Vec<_>>()
        };
        let before = files();
        // As cli-common's own stand-in refuses (`MemoryKeys::refuse`): denied
        // (exit 1) and refused by macOS (exit 3), both `key_not_read`; then a
        // dialog nobody answers (exit 3) and a keychain out of reach (exit 5).
        let refusals: [(i32, Option<Refusal>, Arc<dyn KeyStore>); 4] = [
            (1, Some(Refusal::Denied), keys.clone()),
            (3, Some(Refusal::Refused), keys.clone()),
            (3, None, Arc::new(Unanswered(keys.clone()))),
            (5, None, keys.clone()),
        ];
        let touched = |_: &StorageName| -> Result<bool, BrowserError> { panic!("the browser profile was touched") };
        for (code, refusal, refusing) in refusals {
            if let Some(how) = refusal {
                keys.refuse(how);
            }
            if code == 5 {
                keys.cut_off();
                let forget = Some(|| touched(held.storage()));
                let store = open(refusing.clone());
                let e = run_logout(&store.lock, || store.delete(&held), forget, held.name()).unwrap_err();
                assert_eq!((e.exit_code(), files()), (code, before.clone()));
            } else {
                // No key is read, so it goes through.
                let store = open(refusing.clone());
                let forget = Some(|| Ok(true));
                let done = run_logout(&store.lock, || store.delete(&held), forget, held.name()).unwrap();
                assert!(done.session_removed && done.browser_profile_removed == Some(true));
                assert_eq!(files().len(), before.len() - 1);
                for (path, bytes) in &before {
                    std::fs::write(path, bytes).unwrap();
                }
            }
            // With a session to replace, and beside another profile's.
            for who in [&held, &new] {
                let e = sign_in(&open(refusing.clone()), who).unwrap_err();
                assert_eq!((e.exit_code(), files()), (code, before.clone()), "{e}");
            }
            // What `auth status` goes by: refused is not damaged.
            let e = open(refusing.clone()).held(&held).err().unwrap();
            assert_eq!((e.exit_code(), files()), (code, before.clone()), "{e}");
            if code < 5 {
                assert_eq!(e.reason(), Some(Reason::KeyNotRead), "{e}");
            }
            let e = remove_leftover_from(&open(refusing), &left, touched).unwrap_err();
            assert_eq!((e.exit_code(), files()), (code, before.clone()));
            keys.reconnect();
        }
        remove_leftover_from(&open(keys.clone()), &left, |_| Ok(true)).unwrap();
        assert_eq!(files().len(), before.len() - 1);
        // An entry that does not parse is lost, not refused: damaged.
        match open(keys.clone()).held(&held) {
            Ok(Held::Lost(e)) => {
                assert_eq!(e.reason(), Some(Reason::CredentialUnreadable), "{e}")
            }
            _ => panic!("a damaged entry did not read as lost"),
        }
        // With the key lost nothing could be stored: each names the way out.
        keys.forget();
        let before = files();
        let mut found = Leftovers::new(BIN, &profiles).unwrap();
        let listed = open(keys.clone()).leftovers(&LeftoversArgs::default(), &mut found);
        let lost = [
            sign_in(&open(keys.clone()), &held),
            sign_in(&open(keys.clone()), &new),
            remove_leftover_from(&open(keys.clone()), &left, touched),
            listed,
        ];
        for e in lost.map(Result::unwrap_err) {
            assert_eq!((e.exit_code(), files()), (1, before.clone()));
            assert!(e.remedy().unwrap().starts_with("labcorp auth reset"), "{e}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A session that was deleted while another process kept the refresh lock:
    /// the browser profile goes too, and the error is the lock's. A session
    /// that stayed keeps the browser profile, and an error with no remedy of
    /// its own names the command to run again.
    #[test]
    fn a_logout_without_the_lock_removes_the_browser_profile_too() {
        let lock = own_lock().wait_at_most(std::time::Duration::from_millis(50));
        let forgotten = Cell::new(false);
        let browser = || {
            forgotten.set(true);
            Ok(true)
        };
        let held = |f: &dyn Fn() -> Result<LoggedOut, CliError>| RefreshLock::at(lock.path()).hold(|| Ok(f())).unwrap();
        let e = held(&|| run_logout(&lock, || Ok(true), Some(browser), &home())).unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(forgotten.replace(false), "the browser profile stayed");
        let remedy = e.remedy().unwrap();
        assert!(remedy.contains("the browser profile was removed"), "{remedy}");
        assert!(remedy.contains(&format!("{BIN} auth logout --profile")), "{remedy}");

        // A Chrome open on the browser profile as well does not replace it.
        let in_use = || Err(BrowserError::ProfileInUse("a Chrome has it".into()));
        let e = held(&|| run_logout(&lock, || Ok(true), Some(in_use), &home())).unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        let remedy = e.remedy().unwrap();
        assert!(remedy.contains("the browser profile was left in place"), "{remedy}");

        let stays = || Err(CliError::Other("deleting the entry: no".into()));
        let e = run_logout(&lock, stays, Some(browser), &home()).unwrap_err();
        assert!(!forgotten.get());
        let remedy = e.remedy().unwrap();
        assert!(remedy.contains("left in place"), "{remedy}");
        assert!(
            remedy.contains(&format!("{BIN} auth logout --profile {}", home())),
            "{remedy}"
        );
    }
}
