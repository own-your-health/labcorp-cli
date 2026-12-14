# Changelog

## v0.5.0

On cli-common v0.57.0 and medical-common v0.6.21 (from v0.56.0 and v0.6.19).

- **Breaking: a command that nobody watches no longer waits for ever for the
  keychain.** Without a terminal it ends after 60 seconds with exit 3
  (`key_not_read`). Do not run it again at once, since each run raises another
  dialog: answer the dialog, or run `labcorp auth key` at the screen and choose
  Always Allow. `LABCORP_KEYCHAIN_WAIT` sets another wait in seconds, `0` for
  none.
- **Breaking:** a missing, unknown or malformed `--profile` has `error.reason`
  `profile_required`, `profile_unknown` or `profile_invalid`. Exit 2, as before.
- `auth-reset/v1` is the family's document: `entries_removed`,
  `ended_at_provider: false` and a `remedy`. `sessions_removed`, the same count,
  is deprecated and goes at the next minor version.
- New: `auth key` reads the vault's key past every cache and says whether macOS
  asked (`auth-key/v1`). It takes no `--profile`.
- `records export --ndjson` without `--json` that fails before its stream begins
  prints its error document as stderr's last line, for medrec to read the
  reason.

Going back to v0.4.0 works: nothing stored changes.

## v0.4.0

On cli-common v0.56.0 and medical-common v0.6.19 (from v0.55.0 and v0.6.16).

- **Breaking:** a keychain that did not give the vault's key has
  `error.reason` `key_not_read`: exit 1 for a denied dialog, exit 3 for a
  refusal or a dialog nobody answered within labcorp's wait. A lost key is
  `vault_key_unusable`, a keychain out of reach `keychain_unreachable` (exit
  5). `credential_unreadable` is only a stored session that is damaged.
- **Breaking:** `profiles remove` with the keychain out of reach changes
  nothing (exit 5). It deleted the browser profile before it stopped, or,
  with no session stored, removed the profile.

Going back to v0.3.0 works: nothing stored changes.

## v0.3.0

- **Breaking: `LABCORP_PROFILE` is no longer read.** Every command that uses a
  sign-in names its profile with `--profile <NAME>`; without it the command is
  exit 2, listing the configured profiles, before the Keychain is read or a
  request made.
- **Breaking: `profiles add` and `profiles remove` print `profile-change/v1`**
  (`action`, `name`). `profile-add/v1` and `profile-remove/v1`, with their
  `profile`, `added`, `session_removed` and `browser_profile_removed`, are
  gone.
  - Adding a configured profile is exit 2 (it was 0). A setup step that may
    run twice checks `profiles list --json` first, and adds only a name that is
    not in it.
  - Removing an unknown one is exit 2 with `--force` or at a terminal (it was
    4). From a script without `--force` it is exit 6, as before.
- `profiles rename <FROM> <TO>`: the profile stays signed in and keeps its
  people, labels and browser profile. Nothing but the config changes.
- `profiles leftovers` lists the sessions and browser profiles that no profile
  in the config has; `--remove <STORAGE_NAME>` deletes one after asking.
  Another `--config` of yours may still use a listed one.
- A profile added from now on keeps its session and browser profile under a
  storage name of its own (`storage_name` in the config). So a profile removed
  and added again, or a config made anew, starts signed out.
- Fixed: a command that renewed its token wrote its session over an `auth
  login` that had finished meanwhile, so the next command read the earlier
  account. A command now stays with the sign-in it started with and leaves a
  later one as it is.
- Two runs that find the same expired token renew it once; the second uses
  what the first stored. A run stores nothing for a profile that was removed
  meanwhile, and `auth login` neither.
- `profiles remove` deletes the browser profile first, and with Chrome open on
  it changes nothing. `auth logout` leaves the browser profile when the session
  could not be deleted, and removes it when only the refresh lock was not had.
- A keychain that denies the read, does not answer or is out of reach stops a
  sign-in and the removal of a leftover with nothing changed. `auth logout` and
  `profiles remove` read no key. With the keychain out of reach `auth logout`
  leaves both the session and the browser profile; `profiles remove` deletes
  the browser profile before it stops (exit 5), and running it again finishes.
- `auth login` reads the key before the window opens, whoever's sessions the
  vault has. With nothing stored for any profile it reads the key only to store
  the session.
- `auth reset` says that it covers every `--config`, since they share the
  vault, and that Labcorp is not told.
- cli-common v0.55.0 and medical-common v0.6.16 (were v0.33.5 and v0.6.10).

Upgrading: nothing to do for sign-ins. The profiles you have keep their names,
sessions, browser profiles and labels. As after any upgrade, macOS may ask once
for the Keychain item.

Going back to v0.2.2 works as long as no profile was added or renamed since the
upgrade. After that v0.2.2 refuses the config (exit 1, "was written by a newer
version") and changes nothing. Before you install it, remove each profile added
since and rename each renamed one back, with this release; or put back a copy
of the config made before the first such change.

## v0.2.2

This release and later ones are licensed AGPL-3.0-only; v0.2.1 and earlier
were MIT OR Apache-2.0.

- Sign-in works against the live site. The portal API judges a read by its
  own session cookie, which the web app gets by posting its access token to
  `/protected/patients/current/login`, and refuses a read without
  `Origin: https://patient.labcorp.com`. `auth login --browser` now checks
  the session with the API host's cookies and that origin. Before, the check
  sent the bearer alone, was answered 403 and never finished.
- Reads open an API session the same way when none is stored, and once
  more after a 401 or 403, renewing the access token first if the login
  refuses it. A session stored by an earlier version keeps working.
- The API host's cookie header carries each name once.

## v0.2.1

The repository moved to `own-your-health/labcorp-cli`, and medical-common to
`own-your-health/medical-common`. GitHub redirects the old URLs.

- `self-update` reads releases from `own-your-health/labcorp-cli`.
- medical-common is fetched from its new URL, at the same v0.6.10 commit.
- The FHIR coding and identifier systems labcorp writes keep their
  `https://github.com/piekstra/labcorp-cli/...` URIs. They are identifiers
  that stored records already carry, not links.

## v0.2.0

Breaking: a person's patient id, and what `--patient` takes (medical-common
DESIGN.md §1 and §1.3).

- A person's `Patient.id`, the id `patients list` prints and a stream
  header's `patient.id`, is now a one-way digest of Labcorp's patient id:
  `l` and the first 16 hex digits of SHA-256 over `7:labcorp` and the
  patient id, written as its length in bytes, `:` and the id. Before, it
  was `lcp-` and Labcorp's patient id as written (characters outside
  `[A-Za-z0-9.-]` made `.`; one over 64 characters became `lcp-` and 40
  hex digits of the SHA-256 of the id). A store that filed a person under
  the old id files them again under the new one; the two are the same
  person, and `Patient.identifier` (system
  `https://patient.labcorp.com/fhir/patient-id`) carries Labcorp's id in
  both.
- `--patient` takes a patient id or a label. It no longer takes a first
  name, which stays in shell history and in an agent's transcript, or
  Labcorp's own id.
- Errors no longer list the people's ids or repeat the `--patient` value.
  They say how many people the login shows and that `labcorp patients list`
  lists them, and name a person by label when they have one.
- `patients label --profile <NAME> --patient <ID> (<WHO> | --clear)` sets
  or clears the household's own name for one person. `--patient` then
  takes the label. It makes no request: every read of the account keeps the
  people it lists in the profile's settings, by patient id and with no
  name. `info` lists the `patient-labels` capability. `patients list` and
  the stream header carry the label.
- medical-common v0.6.10, with every `pk-cli-*` on cli-common v0.33.5. The
  `--json` error now carries `reason` and `remedy`.

## v0.1.2

The report PDF's `Binary` and `DocumentReference` carry the date Labcorp
lists the report with; every other resource the time it was read
(medical-common v0.6.5 §1.4).

## v0.1.1

`meta.lastUpdated` on every resource (medical-common v0.6.3).

## v0.1.0

The first release: `profiles`, `auth`, `patients list`, `results`,
`documents`, `records export`, `api` and `info` over Labcorp Patient.
