# AGENTS.md — labcorp-cli

`labcorp` is a read-only CLI for a person's Labcorp lab results and report
PDFs, read from Labcorp Patient (patient.labcorp.com) signed in per profile,
for the household's medical-records system (`medrec import --from labcorp`
reads its `records-stream/v1`). It conforms to piekstra-cli/1 and the
`health-records/v1` and `documents/v1` profiles, on the `pk-cli-*` crates from
[cli-common](https://github.com/piekstra/cli-common) and `pk-med-records` and
`pk-med-fhir` from [medical-common](https://github.com/own-your-health/medical-common).
Every `pk-cli-*` stays on the cli-common tag medical-common pins.

## Layout

| File | Owns |
|---|---|
| `src/cli.rs` | the clap tree |
| `src/app.rs` | dispatch, and the commands that need no sign-in: `profiles` (`Host`, what they remove), `config`, `info`, `completions`, `self-update` |
| `src/auth.rs` | `auth login`, `status`, `logout` of one `--profile`, `auth reset` (`reset_done`, `auth-reset/v1`'s shared fields); the browser-profile seams. `auth key` is in `src/app.rs`; it and `auth reset` refuse `--profile` |
| `src/session.rs` | `SessionStore`: a profile's session in the vault, and the refresh lock around every write; the only code that knows where it lives |
| `src/site.rs` | the sign-in: what the capture reads from the Chrome window, and the read that confirms it (`SESSION_CHECK_PATH`, `judge`) |
| `src/client.rs` | the portal API reads: bearer, pacing, no redirects, answers to exit codes (`judge`), token renewal from Okta's session (`renew`); `Stored`, the session shared with other runs |
| `src/commands.rs` | the commands that read as a profile (`check_args` before anything is read); `Site`, the reads; `stream`, the export |
| `src/portal.rs` | the API's answers into the model: people (`household`, `Person::scope`), result headers, result detail |
| `src/fhir.rs` | the FHIR mapping (`docs/fhir.md`), ids from Labcorp's own (a person's a digest), decimals in their written spelling |
| `src/labels.rs` | `patients label`, and the people a read has listed, kept in the profile's settings by patient id with their labels |
| `src/time.rs` | the clock as Unix seconds and RFC 3339 |
| `docs/api.md` | how Labcorp data can be reached, Labcorp's own wording, the session, the reads, the traps |
| `docs/fhir.md` | what the export writes |

## Medical data rules

These come from the household's plan and are not negotiable.

- The repository carries no personal data, in code, fixtures, docs, commits,
  pull requests or issues. Fixtures are synthetic; `tests/no_personal_data.rs`
  scans every tracked file for the shapes personal data takes.
- Records and their contents are never sent to an outside service: no
  health-data aggregator, cloud OCR or other company's API. A Claude session
  is not one of these. A session may read real results when the work needs it
  (mapping the site, checking an export), but real data stays out of tracked
  files, commits, pull requests and issues, and out of messages to other
  sessions unless they need it. A raw capture is deleted from `/tmp` once it
  has served.
- No FHIR, SMART or DICOM libraries, no aggregators, no cloud OCR or AI. The
  household's own crates are not third party.
- Read-only. Nothing writes to Labcorp; `api` sends `GET` only. A write would
  need SPEC §1.3's confirmation gate and a change to this paragraph in the
  same commit.

## Profiles and the session

A profile is cli-common's (`pk_cli_config::profile`, DESIGN.md §2.5), and
`profiles` is its `ProfilesWithoutAdopt`. A command that uses a sign-in calls
`Ctx::profile` (`require_profile`) before any other work: a missing or
unknown `--profile` is exit 2, listing the configured names. Nothing else
picks one. A new command goes into the table in `tests/profile_required.rs`.

Pass the `StoredProfile` on, not its name: `storage()` is for keys, `name()`
for messages. A rename then moves nothing. Config writes go through
`ConfigStore::update`, with the request done before it.

A session is the vault entry `<storage name>/session`
(`pk_cli_auth::vault::Vault::for_binary("labcorp")`): the access token and
its expiry, the Okta cookies (`login-patient.labcorp.com`) and the API
host's cookies as `Cookie` headers, the browser's user agent, and when it
was captured and renewed. `auth login --browser` runs Chrome in the
profile's own kept browser profile (`Launch::profile_name`) with its site
storage cleared on launch, so no token sits on disk between sign-ins.

The portal API judges reads by its own session cookie, not the bearer
(`docs/api.md`, "The API session"). `client::Client` opens that session the
way the web app does, posting the access token to `site::API_LOGIN_PATH`,
when no API cookie is stored and once after a read answered 401 or 403 (not
again until a read passes). It renews an expired token, or one the API login
refuses, with Okta's session: an authorize request with `prompt=none`, the
Okta cookies and a fresh PKCE pair, the code read from the redirect's
`Location` without following it, then exchanged at the token endpoint. The
renewed session and new API cookies are written back at once. No password
is ever stored or sent by `labcorp`.

Every write and removal of a session goes through `SessionStore::lock`; the
lock is not re-entrant, and no hold is longer than another run waits (75 s):
a login to the API, the renewal and the login again are three holds. Under it a run reads the stored session again
(`Client::stored_now`) and uses what another run renewed. One with another
`captured_at` is a later sign-in, possibly another person's: it is neither
used nor overwritten. Only `Held::Lost` may be called damaged: a keychain that
refused, did not answer or is out of reach is an error, whatever its `reason`.
A key read without a terminal ends after 60 seconds (exit 3, `key_not_read`):
stop calling the command and tell the owner, since each run raises another
dialog.

Sign-in credentials for the household's accounts live in 1Password. A
session filling a sign-in reads them with `op read` and pipes them into the
page over stdin, never on argv or in output; the person still clicks every
consent, macOS dialog and texted code.

## The site

Be gentle with it: one request at a time, at least `client::PACE` apart, no
bulk crawling, no retry beyond the one after a new API session. Every URL
is built from the fixed API origin; `api` refuses another host. An API login
still refused after renewal and a read still answered 401 after a new API
session (`Reason::CredentialRefused`), and a read still answered 403 after
one (`Reason::Forbidden`), are exit 3,
404 is 4, the rest 5; a 429 or an answer with `Retry-After` is tagged
`client::RATE_LIMITED` and no answer `client::UNREACHABLE`. Every renewal
failure carries a reason (`client::RENEWAL_FAILED`, or
`client::API_LOGIN_FAILED` for the API login, when no other fits) and
is kept: the client asks Okta again only after a renewal that worked.

A run of reads (`records export`, `documents download --all`) stops at the
first failure every later read would meet too (`commands::ends_run`: a
refused session, a failed renewal or API login, a request to wait, no answer) and skips anything else,
a 403 included, with its code. A result is filed only under the person its
`pid` names (`commands::owner`); one naming nobody the login shows is left
out, never given to the only person.

`--patient` takes a person's patient id or their label (`commands::pick`,
medical-common DESIGN.md §1): never a name Labcorp shows, nor Labcorp's
own id. A patient id is a digest of Labcorp's (`fhir::patient_id`) and is
handled as that id: an error names a person by label or not at all, lists
no ids, and does not repeat the `--patient` value. A change to the
derivation splits every person a store holds, so it is breaking and the
CHANGELOG documents both derivations.

## Tests are offline, always

`cargo test` reads no real keychain item or browser profile, stores no
session, and contacts nothing beyond loopback. Every test that runs a
credential-reading command sets
`LABCORP_KEYCHAIN_SERVICE=piekstra.labcorp.hermetic-tests` (a service that
holds nothing) with a temp `XDG_CONFIG_HOME`: under it the vault is
`$XDG_CONFIG_HOME/labcorp/vault`, and labcorp leaves the kept browser
profiles alone. Unit tests use an in-memory vault and fill the profile seams
with `named_profile_exists_in` and `forget_named_profile_in` under a temp dir.

- `tests/cli_surface.rs`: every `--help`, exit codes, JSON errors, argument
  checks before anything is read, profile selection, `NO_COLOR`, a per-test
  `XDG_CONFIG_HOME`, and `patients label` end to end on a config.
- `tests/site_e2e.rs`: the reads and the export in-process against a
  loopback server answering with `tests/fixtures/site/` and playing Okta's
  renewal: the stream's resources, skips and spelling, the paths of a
  dependent's and a linked account's results, renewal from an expired
  token and from a 401, an ended Okta session, a refusal partway, a 403 on
  one result, a 429, `--since`, and a result whose `pid` names nobody in a
  one-person household; and the people a read lists kept in the config,
  with their labels reaching the stream header.
- `tests/no_personal_data.rs`: the shapes in every tracked file, and every
  identity field in the fixtures against `tests/fixtures/README.md`.

`make verify` = fmt-check, clippy, test, smoke. Every `make` target that
builds a binary signs it (cli-common's `dev-sign.sh`).
