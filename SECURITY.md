# Security

Report a vulnerability privately through GitHub's "Report a vulnerability"
(Security tab), not in an issue.

## What labcorp touches

- Contacts no server except GitHub, for `self-update`, and Labcorp's:
  `https://patient.labcorp.com` in the Chrome window `auth login --browser`
  opens, where the person signs in on Labcorp's own page;
  `https://portal-api.patient.cws.labcorp.com` for the reads, every one a
  `GET`, and the one `POST` that opens the API's session the way the web
  app does (the access token to `/protected/patients/current/login`, no
  body; the cookies it sets are kept with the session), one at a time and
  at least 400 ms apart, with a 30-second limit and no redirect followed;
  and `https://login-patient.labcorp.com` to renew an expired access token
  from the sign-in session (an authorize request with `prompt=none` and
  PKCE, then the token exchange). `labcorp api` is held to
  the same: `GET` only, on the API's origin only, checked before anything is
  sent.
- Stores one credential per profile, its session: the access token and its
  expiry, the sign-in and API cookies, the browser's user agent and the
  capture time, as the vault entry `<storage name>/session`. The vault
  (`pk_cli_auth::vault`) is encrypted owner-only files under
  `~/.config/labcorp/vault/`, with one key in the keychain (service
  `piekstra.labcorp`, account `vault-key`). A session never goes on a command
  line or into a log; errors name a path without its query and never quote
  an answer's body.
- Keeps one Chrome profile per labcorp profile for `auth login --browser`,
  so Labcorp remembers the device:
  `~/Library/Application Support/piekstra.labcorp/browser-profile-<storage name>`
  (under `$XDG_DATA_HOME` on Linux), owner-only. Its site storage, where the
  web app keeps its tokens, is cleared on each launch; the cookies stay,
  encrypted by Chrome. `--fresh-profile` signs in without it.
- `auth logout --profile <NAME>` removes the profile's session, then its
  Chrome profile. With Chrome open on it the session is gone and the Chrome
  profile stays, and the command says so. With the keychain out of reach both
  stay.
- `profiles remove <NAME>` asks whether the keychain can be reached, then
  removes the Chrome profile, then the session, then the profile with its
  people and labels from the config. With Chrome open on it, or the keychain
  out of reach (exit 5), it refuses and removes nothing.
- Neither needs the vault's key. With the key lost, `profiles leftovers`
  stops with an error, and `auth reset` is the way out: it removes every
  session and the key, for every `--config`, since all of them share the
  vault.
- None of these tells Labcorp. A removed session's token lapses when it
  expires, and its sign-in session when Labcorp ends it.
- Every command that uses a sign-in must name its profile with `--profile`. No
  variable, setting or default stands in for it. A command stays with the
  sign-in it started with: it never goes on with a later one, which can be
  another person's account, and never writes its own over that.
- The config file (`0600`) holds the profile names and, per profile, the
  patient ids and labels of the people a read has listed: no Labcorp id,
  no name, no secret. A patient id is a digest of Labcorp's id and is
  handled as that id, so the file is identifying. `config show` prints how
  many people each profile has listed and labelled, not their ids or
  labels. The first storage name written to it leaves a copy of the file as it
  was beside it, `config.json.before-storage-names` (owner-only), for going
  back to a release before.
- A keychain dialog nobody answers: at a terminal the command waits for it;
  without one, it ends after 60 seconds with exit 3 (`key_not_read`), and
  `LABCORP_KEYCHAIN_WAIT` sets another wait.

## What labcorp never does

- Writes to Labcorp, or stores or sends a password.
- Sends a result or its contents anywhere: the output goes to stdout or a
  file you name.
