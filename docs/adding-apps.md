# Adding an app

acswi knows an app from a short TOML file. The built-in ones are in [`defs/`](../defs). Put your own
in `%APPDATA%\acswi\apps\` on Windows or `~/.config/acswi/apps/` on Linux (the desktop app's …
menu opens the folder); a file with the same `id` as a built-in one replaces it.

```toml
id = "slack"
name = "Slack"
strategy = "swap"                       # swap | native | env | user_data_dir
detect = ['%LOCALAPPDATA%\slack\slack.exe']
processes = ["slack.exe"]                # closed before swapping, with everything they started;
                                         # a path pattern like '*\WindowsApps\Vendor.App_*'
                                         # matches by install folder
launch = ['%LOCALAPPDATA%\slack\slack.exe']
# login = ["tool", "login"]             # CLI tools: how to sign in a new account
# login_env = { TOOL_NO_PROMPT = "1" }  # environment for the sign-in command only

[identity]                               # optional; who is signed in (never a secret)
command = ["tool", "whoami", "--json"]
pointer = "/email"

[[state]]
kind = "dir"
path = '%APPDATA%\Slack\Network'
mode = "move"

[[state]]
kind = "dir"
path = '%APPDATA%\Slack\Local Storage'
mode = "move"
```

## Identity

With `[identity]`, acswi checks who is signed in before it saves over a profile, and refuses
(`identity_mismatch`) if that is not the account the profile holds. Without it, an account
signed in outside acswi is filed under whichever profile was active and replaces its saved
login, so give a swap app an identity whenever it can tell.

| field | meaning |
|---|---|
| `command` or `file` | where to look: a command's output, or a file |
| `pointer` | JSON pointer to the account label; without it the first output line is used |
| `jwt` | JSON pointer to a JWT, such as an ID token: `pointer` and `workspace` then read its claims. The token is never shown or stored |
| `workspace` | JSON pointer to a workspace or organization id, for apps where one e-mail has several accounts. Its first 8 characters are added to the label |
| `desktop` | `cursor_email` reads the SQLite database at `file`. `discord_user` reads the LevelDB directory at `file`. `github_desktop` checks the single matching GitHub.com credential name and takes no path. |

These three readers stop a save or switch when the live account cannot be identified, even
with `--force`. Moved folders live in place while active. If an app has already changed
those files, acswi cannot reconstruct the old login from the profile name.

A `/` inside a key is written `~1`. Codex's definition, [`codex.toml`](../defs/codex.toml):

```toml
[identity]
file = "~/.codex/auth.json"
jwt = "/tokens/id_token"
pointer = "/email"
workspace = "/https:~1~1api.openai.com~1auth/chatgpt_account_id"
```

When `file` is also a `file` state item, acswi compares against the saved copy of that file, so
profiles saved before the definition had an identity are covered, and a sign-in that names
nobody (an API key) does not pass for a named account.

## State kinds

| kind | fields | saved as |
|---|---|---|
| `file` | `path` | encrypted copy |
| `dir` | `path`, `mode = "encrypt"` (default) or `"move"`, `exclude = ["*.log"]` | `encrypt`: files packed into the encrypted vault, excluded files stay shared. `move`: the folder is moved aside as-is (for big app folders) |
| `credential` | `pattern` (Credential Manager target, `*`/`?` allowed). Windows only | encrypted copy |
| `registry` | `key` under HKCU. Windows only | encrypted copy |
| `json_key` | `path`, `keys = ["/oauthAccount"]` (JSON pointers) | only those keys; the rest of the file is left alone. A `*` in the last part (`"/mcpOAuth/notion\|*"`) takes every matching key of that object |

## Expiry

An optional `[expiry]` table tells acswi when a saved sign-in stops working, so it can warn
before it does (see `acswi check` in [usage.md](usage.md#sign-ins-that-expire)):

```toml
[expiry]
file = "~/.tool/credentials.json"        # a date stored with the sign-in...
pointer = "/oauth/refreshTokenExpiresAt" # seconds or milliseconds since 1970, or an RFC 3339 date
idle_days = 90                           # ...and/or: the provider signs out accounts unused this long
```

acswi reads only that date from the file, never a token. For the active account it reads it live;
for the others it uses the date recorded when it last saved them. With both, the earlier one wins.

## Other strategies

For Electron apps that accept `--user-data-dir=<folder>`, list launchers in
preference order. Use specific Desktop executable paths if a CLI shares the name.

```toml
strategy = "user_data_dir"
detect = ["example-desktop"]
processes = ["example-desktop"]
```

The first profile launches without a flag. Each extra one gets a stable folder
under acswi's profiles directory. Only matching main processes using the default
or a registered folder are closed. See [Claude Desktop](../defs/claude-desktop.toml).

```toml
strategy = "native"         # the app keeps several accounts itself
[native]
list = ["tool", "accounts", "--json"]    # or list_file = "~/.tool/accounts.json"
items = "/accounts"                      # pointer to the array ("" = root)
account = "/email"                       # label per item
active = "/current"                      # boolean per item
value = "/id"                            # passed to switch as {value} (default: label)
switch = ["tool", "use", "{value}"]

strategy = "env"            # Windows only: one config folder per profile, picked by a user variable
[env]
var = "TOOL_CONFIG_DIR"     # only programs started after the switch see it
```

## Windows and Linux

Paths and process names usually differ between systems. An `[os.linux]` (or `[os.windows]`) table
replaces fields for that system only: `detect`, `processes`, `launch`, `login`, `login_env`,
`identity`, `state`, `native`, `env` and `notes`. `platforms` limits a definition to some systems;
on the others it is not shown.

```toml
detect = ['%LOCALAPPDATA%\slack\slack.exe']
processes = ["slack.exe"]
# platforms = ["windows", "linux"]      # default: every system

[os.linux]
detect = ["slack"]
processes = ["slack"]
launch = ["slack"]

[[os.linux.state]]
kind = "dir"
path = "~/.config/Slack/Local Storage"
mode = "move"
```

On Linux a process name is the executable's file name (`slack`, not `slack.exe`); a pattern with
`/` matches the full path, e.g. `'*/.local/share/claude/versions/*'`.

## `acswi learn`

If you don't know where an app keeps its sign-in:

```
acswi learn slack
```

acswi looks for folders named like the app in AppData, your home folder and Microsoft Store app
folders (`%LOCALAPPDATA%\Packages`), and for registry keys named like it under `HKCU\Software`. On
Linux it looks in `~/.config`, `~/.local/share`, dot-folders in your home folder, and Flatpak and
Snap folders. It asks you to close the app, sign in, and close it again (and checks that you did),
then shows what changed: files, Electron session folders and, on Windows, registry keys and
Credential Manager entries.
Caches, logs and extension folders are ignored. It writes a draft definition for you to check before
saving. Remove anything that is not sign-in data. A `Cache` folder in a profile only costs space;
a settings file means settings switch with the account.
