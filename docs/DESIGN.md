# acswi — design

`acswi` keeps several signed-in accounts per app or CLI on one computer (Windows or Linux) and switches which
one the app uses, without signing in again. It is one account at a time per app, not
side-by-side sessions.

## Principles

1. **Generic first.** The engine knows nothing about specific apps. Each app is described by
   an *app definition* (TOML) that says where its sign-in state lives. Built-in definitions
   ship for common apps; anyone can add more without writing code.
2. **Native when it exists.** If an app already keeps several accounts (`gh auth switch`,
   `az account set`), a definition can use that instead of swapping files. Same CLI, same UI.
3. **Never lose a session.** Before switching away, the live state is saved back to the
   active profile, so rotated refresh tokens are kept. Swaps happen only while the app is
   closed, and each switch is journaled so an interrupted one can be finished or rolled back.
4. **As safe as the app itself, or safer.** Saved state is encrypted for this user on this
   computer (DPAPI on Windows, a keyring-held key on Linux). The CLI has no command that prints
   a secret.
5. **Simple to use.** `acswi gh work` switches. `acswi` alone shows everything.

## App definition

```toml
id       = "codex"
name     = "Codex"
strategy = "swap"                      # swap | native | env | user_data_dir
processes = ["codex.exe"]              # must be closed before swapping
launch    = ""                         # relaunch after switching (GUI apps)
login     = ["codex", "login"]         # how to sign in a new account

[identity]                             # optional: who is signed in (never a secret)
file = "~/.codex/auth.json"            # or: command = ["tool", "whoami", "--json"]
jwt = "/tokens/id_token"               # optional: pointers below read this token's claims
pointer = "/email"
workspace = "/https:~1~1api.openai.com~1auth/chatgpt_account_id"   # optional

[[state]]                              # where sign-in state lives
kind = "file"                          # file | dir | credential | registry | json_key
path = "~/.codex/auth.json"

# [expiry]                             # optional: when a saved sign-in stops working
# idle_days = 90                       # the provider's limit for unused accounts, and/or
# file = "...", pointer = "/..."       # a date stored with the sign-in (Claude Code has one)
```

Expiry: `state.json` records per profile when acswi last switched away from it (`left`) and the
stored expiry date at the last save (`expires`), never a token. Views compute an `expiry`
(`at`, `estimated`, `level` = ok/soon/expired) from those, reading the date live for the active
account. `acswi check` lists them and exits 7 if any is soon or expired.

MCP: `acswi mcp` reads the remote MCP servers of Claude Code (`mcpServers` in `~/.claude.json`,
sign-ins under `mcpOAuth` in `~/.claude/.credentials.json`) and Codex (`mcp_servers` in
`config.toml`, sign-ins in Credential Manager as `<server>|<hash>.Codex MCP Credentials` or in
`.credentials.json`). `acswi mcp add` writes a swap definition with just that server's item and
`login = [client, "mcp", "login", server]`, so each server's sign-in has profiles of its own.

State kinds:

| kind | live location | how it is stored per profile |
|---|---|---|
| `file` | one file | encrypted in the vault |
| `dir` | a folder | `mode = "encrypt"`: packed + encrypted (small config dirs, with `exclude` globs); `mode = "move"`: the folder is moved aside unencrypted (large Electron profiles whose secrets the app already encrypts with DPAPI or the keyring) |
| `credential` | Windows Credential Manager targets matching a pattern (`gh:github.com:*`); Windows only | encrypted in the vault |
| `registry` | an `HKCU` key, recursively; Windows only | encrypted in the vault |
| `json_key` | one key inside a shared JSON file (e.g. `oauthAccount` in `~/.claude.json`); the rest of the file is left alone | encrypted in the vault |

Strategies:

- **swap**: close the app → save live state into the active profile → clear live state →
  restore the target profile → relaunch.
- **native**: list accounts with a command, switch with a command. Accounts the tool already
  knows show up as profiles automatically; `acswi rename` gives them friendly names.
- **user_data_dir** launches the first profile normally and passes a stable folder to Chromium for each additional account. Rename only changes the label.
- **env**: each profile gets its own config folder; switching sets a user environment variable
  (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, …). Nothing is copied, but settings and history are
  per-profile too, and only newly started programs see the change.

Definitions are loaded from the built-ins and from `%APPDATA%\acswi\apps\*.toml`
(`~/.config/acswi/apps/*.toml` on Linux); user definitions win. An `[os.<system>]` table
replaces fields on that system and `platforms` hides a definition elsewhere, so the engine only
ever sees the definition for the system it runs on.

## Adding a new app without knowing where it stores things: `acswi learn`

`acswi learn <name>` records a fingerprint of likely locations (folders in `%APPDATA%`,
`%LOCALAPPDATA%`, `~/.config` and `~/.local/share`, dot-folders in the home folder, Credential
Manager targets on Windows), asks you to
sign in to the app, then shows what changed and writes a draft definition for you to review.

## Storage — `%LOCALAPPDATA%\acswi\`, `~/.local/share/acswi/` on Linux

| path | contents |
|---|---|
| `state.json` | profiles, active profile per app, recorded identities, timestamps — no secrets |
| `vault\<app>\<profile>.bin` | encrypted state, bound to the per-install `entropy` value |
| `key` or `key-in-keyring` | Linux: the vault key, or a marker saying it is in the keyring |
| `profiles\<app>\<profile>\` | moved folders (`mode = "move"`) and folders for `env` and `user_data_dir` |
| `journal.json` | in-progress switch, used to recover after a crash |
| `audit.log` | one line per switch: time, app, from, to, who (cli / ui / agent) |
| `lock` | one switch at a time across CLI, UI and agents |

## Switch, step by step (swap strategy)

1. Take the lock. Load the definition, find running processes.
2. If the app is running: the CLI stops with `app_running` unless `--close`; the UI asks.
   Closing sends a normal close first, then force-closes after a timeout.
3. Write the journal: `{app, from, to, phase}`.
4. **Save**: read every live state item; if an identity is defined, check it matches the
   active profile (otherwise stop with `identity_mismatch` rather than file one account's
   tokens under another's name). `save` makes the same check, and lets an account that differs
   from the active profile's be saved under another name. Encrypt and write to the vault
   atomically. If the app is signed out (no state item is there), the profile keeps the copy
   it has; a definition with `move` folders is always saved.
5. **Clear** the live items, **restore** the target's items.
6. Check the identity of the restored state, update `state.json`, append to the audit log,
   delete the journal, relaunch.

## Security

- Windows: DPAPI `CurrentUser` with an extra per-install entropy value. Linux:
  XChaCha20-Poly1305 with the entropy as associated data and a random key in the Secret Service
  keyring, stored only when the keyring is already unlocked so acswi never causes a password
  prompt; otherwise in a 0600 key file. Secrets are wiped from memory after use (`zeroize`).
- No `show`/`get-token` command. JSON output contains profile names and identities only.
- `add`, `learn` and `remove` need an interactive terminal; agents get `needs_human`.
- Limit: a program running as you can still decrypt the vault or run `gh auth token`
  itself. This matches what the apps themselves offer: most CLIs keep tokens in plain files
  or in Credential Manager. A stronger wall (a broker running as a separate Windows account)
  is possible later but out of scope.

## What can't be swapped

| case | examples | outcome |
|---|---|---|
| Device-bound tokens (Microsoft WAM / PRT, TPM) | Office, new Teams, OneDrive, az with WAM | can't be copied; use native multi-account (az) or the app's own switcher |
| Electron `safeStorage` (DPAPI key in `Local State`) | Discord, Notion, Slack, GitHub Desktop, VS Code | works on this PC and Windows user; a profile can't be moved to another PC |
| Rotating refresh tokens with reuse detection | Claude Code, Codex, many OAuth apps | works because the live state is saved before every switch; never run the same profile from two places |
| Chromium app-bound encryption | Chrome / Edge cookies | not supported; use browser profiles |
| Store (MSIX) apps | `%LOCALAPPDATA%\Packages\…` | possible but fragile; not targeted |

## Layout

```
crates/acswi-core      engine, definitions, vault, state stores, processes (Rust)
crates/acswi-cli       `acswi` command
apps/acswi-desktop     Tauri v2 window + tray (no frontend framework)
defs/                 built-in app definitions (embedded in the binaries)
```
