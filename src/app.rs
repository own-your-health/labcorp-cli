//! The command dispatch, and the commands that need no sign-in: `profiles`,
//! `config`, `info`, `completions`, `self-update`. The commands that read
//! Labcorp Patient are in [`crate::commands`].

use clap::{CommandFactory, Parser};
use pk_cli_config::profile::command::{run_without_adopt, update_in, Change, DropEntry, ProfileHost};
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{Profiles, StoredProfile};
use pk_cli_config::ConfigStore;
use pk_cli_core::info::{AuthInfo, CliInfo};
use pk_cli_core::{output, CliError};
use pk_cli_selfupdate::Updater;
use pk_med_records::{refuse_profile, require_profile, EarlierSignIns};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::cli::*;

const REPO: &str = "own-your-health/labcorp-cli";
/// `info`'s profiles: health-records/v1 and documents/v1.
pub const PROFILES: &[&str] = &[pk_med_records::PROFILE, pk_cli_documents::PROFILE];

/// The config file: the profiles by name, and in each profile's settings
/// the people a read has listed, by patient id, with the household's labels
/// for them ([`crate::labels`]). No secret, Labcorp id or name is in it.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    /// The Labcorp Patient logins, one per account (`labcorp profiles add
    /// <NAME>`).
    #[serde(default, skip_serializing_if = "Profiles::is_empty")]
    pub profiles: Profiles,
}

pub(crate) struct Ctx<'a> {
    pub cli: &'a Cli,
    pub store: ConfigStore,
}

impl Ctx<'_> {
    pub fn json(&self) -> bool {
        self.cli.common.json
    }

    pub fn quiet(&self) -> bool {
        self.cli.common.quiet
    }

    pub fn note(&self, msg: &str) {
        if !self.cli.common.quiet {
            eprintln!("{msg}");
        }
    }

    pub fn profiles(&self) -> Result<Profiles, CliError> {
        configured(&self.store)
    }

    /// The profile a login command reads as: `--profile`, which must be given
    /// and configured. There is no default. labcorp has had profiles from its
    /// first sign-in.
    fn profile(&self) -> Result<StoredProfile, CliError> {
        let given = self.cli.profile.profile.as_deref();
        require_profile(given, &self.profiles()?, BIN, EarlierSignIns::Never)
    }

    /// For a command that uses no one profile's sign-in: `--profile` is exit 2.
    fn no_profile(&self, command: &str) -> Result<(), CliError> {
        refuse_profile(self.cli.profile.profile.as_deref(), BIN, command)
    }
}

pub fn main() {
    // A reader that closes the pipe early (`labcorp results list | head`)
    // ends the process quietly, as it does any Unix tool, instead of a panic
    // in println!.
    #[cfg(unix)]
    // SAFETY: called first, before any thread starts; it only resets the
    // disposition Rust's runtime set for SIGPIPE back to the default.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    match run(&cli) {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(e) => {
            // An export that failed before its stream began: after the line
            // people read, its `--json` document as stderr's last line, for
            // medrec to read its reason (medical-common v0.6.20). One that
            // failed after the header ended its stream already.
            if let Command::Records(RecordsCmd::Export(a)) = &cli.command {
                if a.ndjson && !cli.common.json {
                    std::process::exit(pk_med_records::fail_before_header(&e));
                }
            }
            std::process::exit(output::fail(&e, cli.common.json));
        }
    }
}

/// `auth key`: the vault's key read past every cache, with a lost key naming
/// `auth reset`, as every other read does. Its report is printed here, and its
/// exit code returned for `main` to end with.
pub fn auth_key(cli: &Cli, args: &pk_cli_auth::key::KeyArgs) -> Result<i32, CliError> {
    refuse_profile(cli.profile.profile.as_deref(), BIN, "auth key")?;
    let store = crate::session::SessionStore::open()?;
    let check = store.vault().check_key(args)?.map_failure(crate::session::lost_key);
    Ok(check.emit(cli.common.json))
}

/// The command; `Ok` with the exit code to end with: a report's own (`auth
/// key`), else 0.
pub fn run(cli: &Cli) -> Result<i32, CliError> {
    let ctx = Ctx {
        cli,
        store: ConfigStore::new(BIN).with_override(cli.config.clone()),
    };
    let done = match &cli.command {
        Command::Auth(cmd) => match cmd {
            AuthCmd::Key(args) => return auth_key(cli, args),
            AuthCmd::Reset { force } => {
                ctx.no_profile("auth reset")?;
                crate::auth::reset(
                    *force,
                    cli.common.interactive(),
                    cli.common.json,
                    cli.common.quiet,
                    || ctx.profiles(),
                )
            }
            AuthCmd::Login(args) => {
                crate::auth::login(args, &ctx.profile()?, ctx.json(), ctx.quiet(), || ctx.profiles())
            }
            AuthCmd::Status => crate::auth::status(&ctx.profile()?, ctx.json(), ctx.quiet()),
            AuthCmd::Logout => crate::auth::logout(&ctx.profile()?, ctx.json(), ctx.quiet()),
        },
        Command::Profiles(cmd) => {
            ctx.no_profile("profiles")?;
            run_without_adopt(cmd, &Host(&ctx.store), &cli.common)
        }
        Command::Config(cmd) => {
            ctx.no_profile("config")?;
            config(&ctx, cmd)
        }
        Command::Patients(PatientsCmd::Label(args)) => {
            // The profile's settings alone: no vault, no request.
            let profile = ctx.profile()?;
            crate::labels::run(&ctx.store, &profile, args, ctx.json(), ctx.quiet())
        }
        Command::Patients(_) | Command::Records(_) | Command::Results(_) | Command::Documents(_) | Command::Api(_) => {
            // The command's own arguments first, so a bad one reaches neither
            // the vault nor the site.
            crate::commands::check_args(cli)?;
            let profile = ctx.profile()?;
            crate::commands::run(&ctx, &profile)
        }
        Command::SelfUpdate(args) => {
            ctx.no_profile("self-update")?;
            Updater {
                repo: REPO.into(),
                binary: BIN.into(),
                target: env!("BUILD_TARGET").into(),
                current: env!("CARGO_PKG_VERSION").into(),
            }
            .run(args, cli.common.json, cli.common.quiet)
        }
        Command::Completions { shell } => {
            ctx.no_profile("completions")?;
            clap_complete::generate(*shell, &mut Cli::command(), BIN, &mut std::io::stdout());
            Ok(())
        }
        Command::Info => {
            ctx.no_profile("info")?;
            output::json(&serde_json::to_value(info()).expect("CliInfo serializes"));
            Ok(())
        }
    };
    done.map(|()| 0)
}

/// `info`: cli-info/v1, with the health-records/v1 and documents/v1
/// profiles, `login-profiles` since every command that reads records takes
/// `--profile`, and `patient-labels` for `patients label`.
pub fn info() -> CliInfo {
    CliInfo::new(
        BIN,
        env!("CARGO_PKG_VERSION"),
        &format!("https://github.com/{REPO}"),
        AuthInfo {
            required: true,
            method: "browser-session".into(),
            login_hint: Some(format!("{BIN} auth login --browser --profile <NAME>")),
        },
        &[
            "profiles",
            "patients",
            "records",
            "results",
            "documents",
            "api",
            pk_med_records::LOGIN_PROFILES,
            pk_med_records::PATIENT_LABELS,
        ],
    )
    .with_profiles(PROFILES)
}

// -------------------------------------------------------------- profiles

/// The profiles in the config as it is now.
pub(crate) fn configured(store: &ConfigStore) -> Result<Profiles, CliError> {
    Ok(store.load::<Config>()?.profiles)
}

/// What labcorp keeps for a profile beside its config entry, which holds
/// the people it has read: the vault entry and the browser profile, under
/// its storage name.
struct Host<'a>(&'a ConfigStore);

impl ProfileHost for Host<'_> {
    type Help = crate::cli::Help;
    fn bin(&self) -> &str {
        BIN
    }
    fn load(&self) -> Result<Profiles, CliError> {
        configured(self.0)
    }
    fn save(&self, profiles: &Profiles) -> Result<(), CliError> {
        self.update(&mut |now| {
            *now = profiles.clone();
            Ok(())
        })
    }
    fn update(&self, change: Change<'_>) -> Result<(), CliError> {
        update_in(self.0, |cfg: &mut Config| &mut cfg.profiles, change)
    }
    fn remove_data(&self, gone: &StoredProfile, drop_entry: DropEntry<'_>) -> Result<(), CliError> {
        crate::auth::remove_login(gone, drop_entry)
    }
    fn leftovers(&self, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
        crate::auth::leftovers(args, found)
    }
    fn remove_leftover(&self, left: &Leftover) -> Result<(), CliError> {
        crate::auth::remove_leftover(left)
    }
}

// ---------------------------------------------------------------- config

fn config(ctx: &Ctx, cmd: &ConfigCmd) -> Result<(), CliError> {
    match cmd {
        ConfigCmd::Path => {
            let path = ctx.store.path()?;
            if ctx.json() {
                output::json(&json!({ "schema": "config-path/v1", "path": path.display().to_string() }));
            } else {
                println!("{}", path.display());
            }
            Ok(())
        }
        ConfigCmd::Show => {
            let cfg: Config = ctx.store.load()?;
            let mut v = serde_json::to_value(&cfg).unwrap_or_default();
            crate::labels::summarize(&mut v);
            if ctx.json() {
                v["schema"] = "config/v1".into();
                output::json(&v);
            } else if v.as_object().is_some_and(|o| o.is_empty()) {
                ctx.note(&format!("no settings (`{BIN} profiles add <NAME>` adds a profile)"));
            } else {
                output::render(&v);
            }
            Ok(())
        }
    }
}
