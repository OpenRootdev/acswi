# Release notes

## 0.3.0 (unreleased)

- Run the command line, window and tray on Linux x86-64. See the [system requirements](README.md#what-you-need).
- See which saved sign-ins are expiring in the window, tray or terminal. Run `acswi check` to review all accounts. Some apps provide no expiry date.
- Switch accounts for individual remote MCP servers in Claude Code and Codex without changing the client's main account.
- Fixed `--close` for apps that keep running without a window and restart their helpers.
- Codex now checks the email and workspace when available so an outside sign-in doesn't overwrite another saved account. Desktop web data can remain after a switch.
- Cursor, Discord and GitHub Desktop check the email, user ID or GitHub username before saving. If the account is unclear, saving and switching stop to protect the previous copy.
- Added `claude-desktop` on Windows and Linux. The first profile uses the normal folder in place. Sign in once per extra folder. Settings and local history stay separate.
- Updated the Rust `cookie` dependency to 0.18.3.
