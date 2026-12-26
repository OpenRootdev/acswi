//! The public API used by the CLI and the desktop app.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::def::{AppDef, DesktopIdentity, Defs, DirMode, IdentitySpec, StateItem, Strategy};
use crate::error::{bail, Code, Error, Result};
use crate::expiry::{self, Expiry};
use crate::items::{self, MoveStore};
use crate::native::{self, NativeAccount};
use crate::paths::{expand, valid_name, Paths};
use crate::process::{self, Proc};
use crate::state::{write_atomic, PendingAdd, Profile, State};
use crate::vault::{Saved, Snapshot, Vault};

fn github_owner(snap: &Snapshot) -> Option<String> {
    let Saved::Credentials(creds) = snap.get("credentials GitHub - https://*")? else { return None };
    crate::desktop_identity::github(creds.iter().map(|c| c.target.as_str()))
}

// Credential Manager can change between the metadata lookup and capture.
fn check_captured(def: &AppDef, snap: &Snapshot, expected: Option<&str>) -> Result<()> {
    if def.identity.as_ref().and_then(|i| i.desktop) == Some(DesktopIdentity::GithubDesktop)
        && !matches!((github_owner(snap), expected), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b)) {
        bail!(IdentityMismatch, "GitHub Desktop account changed during capture. Nothing was saved.");
    }
    Ok(())
}

const CLOSE_GRACE: Duration = Duration::from_secs(6);

/// Who asked for a change; written to the audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    #[default]
    Cli,
    Ui,
    Agent,
}

#[derive(Debug, Clone, Default)]
pub struct SwitchOptions {
    /// Close the app if it is running (otherwise fail with `app_running`).
    pub close: bool,
    /// Start the app again afterwards if it was running.
    pub relaunch: bool,
    /// Save even if the signed-in account does not match the profile.
    pub force: bool,
    pub actor: Actor,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileView {
    pub name: String,
    pub active: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub normal_folder: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// Native accounts the app knows that have no acswi profile yet are listed with
    /// `saved: false`; they can still be switched to by name.
    pub saved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used: Option<chrono::DateTime<Utc>>,
    /// When this sign-in stops working, if the app's definition says how to tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry: Option<Expiry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppView {
    pub id: String,
    pub name: String,
    pub strategy: Strategy,
    pub installed: bool,
    pub running: bool,
    /// Running with no window: closing it ends whatever it is doing in the background.
    pub background: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    pub profiles: Vec<ProfileView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_add: Option<String>,
    /// Signed in, but that account is not saved as a profile yet (swap apps).
    pub unsaved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SwitchReport {
    pub app: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    pub closed: bool,
    /// Processes that did not close when asked and were ended.
    #[serde(skip_serializing_if = "is_zero")]
    pub forced: usize,
    /// The app was running in the background with no window when acswi closed it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    pub relaunched: bool,
    pub changed: bool,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusView {
    pub app: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    /// Who the app says is signed in now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_identity: Option<String>,
    /// Identity recorded for the active profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_identity: Option<String>,
    /// Unknown for folder launchers, which never inspect the sign-in.
    pub signed_in: Option<bool>,
    pub in_sync: bool,
    pub running: Vec<Proc>,
    /// Accounts of this app that have expired or expire soon.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub expiring: Vec<ExpiringView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExpiringView {
    pub profile: String,
    #[serde(flatten)]
    pub expiry: Expiry,
}

/// What the caller must do to finish `add`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "next", rename_all = "snake_case")]
pub enum AddStep {
    /// Run this sign-in command in a terminal, then call `add_finish`.
    RunLogin { command: Vec<String>, env: Vec<(String, String)> },
    /// The app was opened; sign in there, then call `add_finish`.
    SignInApp,
    /// Nothing to do: the profile was created from an existing account.
    Done { profile: String },
}

fn login_env(def: &AppDef, mut env: Vec<(String, String)>) -> Vec<(String, String)> {
    env.extend(def.login_env.iter().map(|(k, v)| (k.clone(), v.clone())));
    env
}

#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    app: String,
    from: Option<String>,
    to: Option<String>,
    phase: Phase,
    started: chrono::DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// Live state is being saved; undo = put moved folders back.
    Saving,
    /// Saved; live state is being replaced; redo = clear and restore again.
    Restoring,
}

pub struct Acswi {
    pub paths: Paths,
    pub defs: Defs,
}

struct Lock(#[allow(dead_code)] File);

impl Acswi {
    pub fn open() -> Result<Acswi> {
        Self::with_paths(Paths::from_env()?)
    }

    pub fn with_paths(paths: Paths) -> Result<Acswi> {
        fs::create_dir_all(&paths.root).map_err(|e| Error::io(paths.root.display(), e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&paths.root, fs::Permissions::from_mode(0o700))
                .map_err(|e| Error::io(paths.root.display(), e))?;
        }
        let defs = Defs::load(&paths.user_defs);
        Ok(Acswi { paths, defs })
    }

    fn lock(&self) -> Result<Lock> {
        let path = self.paths.lock_file();
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| Error::io(path.display(), e))?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Lock(file)),
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => bail!(Busy, "Another acswi switch is in progress"),
            }
        }
    }

    fn state(&self) -> Result<State> {
        State::load(&self.paths.state_file())
    }

    fn save_state(&self, s: &State) -> Result<()> {
        s.save(&self.paths.state_file())
    }

    fn audit(&self, actor: Actor, event: serde_json::Value) {
        let mut line = serde_json::json!({ "time": Utc::now(), "actor": actor });
        if let (Some(obj), Some(ev)) = (line.as_object_mut(), event.as_object()) {
            obj.extend(ev.clone());
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(self.paths.audit_file()) {
            let _ = writeln!(f, "{line}");
        }
    }

    pub fn def(&self, app: &str) -> Result<&AppDef> {
        self.defs.get(app)
    }

    // ------------------------------------------------------------------ views

    /// All apps (or one), their profiles and which is active. Cheap: no app commands run
    /// except the native list commands.
    pub fn overview(&self, only: Option<&str>) -> Result<Vec<AppView>> {
        let state = self.state()?;
        let defs: Vec<&AppDef> = match only {
            Some(id) => vec![self.def(id)?],
            None => self.defs.apps.values().collect(),
        };
        // Native list commands take ~1s each (az is Python), so look at apps in parallel.
        Ok(std::thread::scope(|scope| {
            let handles: Vec<_> = defs.iter().map(|def| scope.spawn(|| self.view(def, &state))).collect();
            handles.into_iter().map(|h| h.join().expect("view thread")).collect()
        }))
    }

    fn view(&self, def: &AppDef, state: &State) -> AppView {
        let app_state = state.app(&def.id).cloned().unwrap_or_default();
        let installed = def.installed();
        let mut warning = None;
        let mut active = app_state.active.clone();
        let mut profiles: Vec<ProfileView> = app_state
            .profiles
            .iter()
            .map(|(name, p)| ProfileView {
                name: name.clone(),
                normal_folder: def.strategy == Strategy::UserDataDir && p.folder.is_none(),
                active: false,
                identity: p.identity.clone().or_else(|| p.account.clone()),
                saved: true,
                last_used: p.used,
                expiry: None,
            })
            .collect();
        if def.strategy == Strategy::Native && installed {
            match def.native.as_ref().map(native::list).transpose() {
                Ok(Some(accounts)) => {
                    active = None;
                    for acc in &accounts {
                        let bound = app_state
                            .profiles
                            .iter()
                            .find(|(_, p)| p.account.as_deref() == Some(&acc.account))
                            .map(|(n, _)| n.clone());
                        if acc.active {
                            active = Some(bound.clone().unwrap_or_else(|| acc.account.clone()));
                        }
                        if bound.is_none() {
                            profiles.push(ProfileView {
                                name: acc.account.clone(),
                                normal_folder: false,
                                active: false,
                                identity: Some(acc.account.clone()),
                                saved: false,
                                last_used: None,
                                expiry: None,
                            });
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => warning = Some(e.message),
            }
        }
        for p in &mut profiles {
            p.active = active.as_deref() == Some(p.name.as_str());
        }
        if let Some(spec) = &def.expiry {
            for pv in profiles.iter_mut().filter(|p| p.saved) {
                let Some(p) = app_state.profiles.get(&pv.name) else { continue };
                // The signed-in account's date is read fresh; it moves on every token refresh.
                let stored = if pv.active && def.strategy == Strategy::Swap {
                    expiry::read_live(spec).or(p.expires)
                } else {
                    p.expires
                };
                // An account in use is not idle.
                let idle_since = if pv.active { None } else { [p.left, p.saved, p.used].into_iter().flatten().max() };
                pv.expiry = expiry::combine(spec, stored, idle_since);
            }
        }
        let running = if def.strategy == Strategy::UserDataDir {
            self.running(def).unwrap_or_else(|e| {
                warning = Some(e.message);
                Vec::new()
            })
        } else { process::find(&def.processes) };
        let unsaved = def.strategy == Strategy::Swap
            && installed
            && active.is_none()
            && app_state.pending.is_none()
            && self.has_live_state(def).unwrap_or(false);
        AppView {
            id: def.id.clone(),
            name: def.name.clone(),
            strategy: def.strategy,
            installed,
            running: !running.is_empty(),
            background: !running.is_empty() && !running.iter().any(|p| p.window),
            active,
            profiles,
            pending_add: app_state.pending.map(|p| p.profile),
            unsaved,
            notes: def.notes.clone(),
            warning,
        }
    }

    /// Like `overview` for one app, plus who the app says is signed in right now.
    pub fn status(&self, app: &str) -> Result<StatusView> {
        let def = self.def(app)?;
        let state = self.state()?;
        let view = self.view(def, &state);
        let mut expected = view.active.as_ref().and_then(|a| {
            state.app(&def.id).and_then(|s| s.profiles.get(a)).and_then(|p| p.identity.clone().or(p.account.clone()))
        });
        // Profiles saved before the definition had an identity have none recorded.
        if let (None, Some(spec), Some(a)) = (&expected, &def.identity, &view.active) {
            expected = self.saved_login(def, spec, a).ok().flatten().flatten();
        }
        let live = self.live_identity(def)?;
        let signed_in = match def.strategy {
            Strategy::Swap => def.state.iter().map(items::present).collect::<Result<Vec<_>>>()?.into_iter().any(|b| b),
            _ => view.active.is_some() || live.is_some(),
        };
        let in_sync = match (&live, &expected) {
            (Some(l), Some(e)) => l.eq_ignore_ascii_case(e),
            _ => true,
        };
        let expiring = view
            .profiles
            .iter()
            .filter_map(|p| p.expiry.clone().filter(|e| e.level != expiry::Level::Ok).map(|e| ExpiringView { profile: p.name.clone(), expiry: e }))
            .collect();
        Ok(StatusView {
            app: def.id.clone(),
            expiring,
            active: view.active,
            live_identity: live,
            expected_identity: expected,
            signed_in: (def.strategy != Strategy::UserDataDir).then_some(signed_in),
            in_sync,
            running: if def.strategy == Strategy::UserDataDir {
                self.running(def)?
            } else { process::find(&def.processes) },
        })
    }

    fn live_identity(&self, def: &AppDef) -> Result<Option<String>> {
        match def.strategy {
            Strategy::Native => Ok(def
                .native
                .as_ref()
                .map(native::list)
                .transpose()?
                .and_then(|l| l.into_iter().find(|a| a.active).map(|a| a.account))),
            _ => match &def.identity {
                Some(spec) => native::identity(spec).or(Ok(None)),
                None => Ok(None),
            },
        }
    }

    // ------------------------------------------------------------------ switch

    pub fn switch(&self, app: &str, profile: &str, opts: &SwitchOptions) -> Result<SwitchReport> {
        let def = self.def(app)?.clone();
        if !def.installed() {
            bail!(NotInstalled, "{} is not installed", def.name);
        }
        let _lock = self.lock()?;
        self.recover_app(&def)?;
        let report = match def.strategy {
            Strategy::Native => self.switch_native(&def, profile)?,
            Strategy::Swap => self.switch_swap(&def, profile, opts)?,
            Strategy::UserDataDir => {
                let mut state = self.state()?;
                self.open_folder(&def, profile, opts, &mut state)?
            }
            Strategy::Env => self.switch_env(&def, profile)?,
        };
        if report.changed {
            self.audit(
                opts.actor,
                serde_json::json!({ "action": "use", "app": def.id, "from": report.from, "to": report.to }),
            );
        }
        Ok(report)
    }

    fn native_accounts(&self, def: &AppDef) -> Result<Vec<NativeAccount>> {
        native::list(def.native.as_ref().expect("validated"))
    }

    fn switch_native(&self, def: &AppDef, profile: &str) -> Result<SwitchReport> {
        let mut state = self.state()?;
        let accounts = self.native_accounts(def)?;
        let app_state = state.app_mut(&def.id);
        // A profile name, or directly an account label the app knows.
        let account = match app_state.profiles.get(profile).and_then(|p| p.account.clone()) {
            Some(a) => a,
            None => accounts
                .iter()
                .find(|a| a.account.eq_ignore_ascii_case(profile))
                .map(|a| a.account.clone())
                .ok_or_else(|| self.unknown_profile(def, profile))?,
        };
        let target = accounts.iter().find(|a| a.account == account).ok_or_else(|| {
            Error::new(
                Code::UnknownProfile,
                format!("{} no longer knows the account {account}. Sign in again with `acswi add {} {profile}`.", def.name, def.id),
            )
        })?;
        let from = accounts.iter().find(|a| a.active).map(|a| self.native_name(def, &a.account));
        let changed = !target.active;
        if changed {
            native::switch(def.native.as_ref().unwrap(), &target.value)?;
        }
        let name = self.native_name(def, &account);
        let app_state = state.app_mut(&def.id);
        if let Some(p) = app_state.profiles.get_mut(&name) {
            p.used = Some(Utc::now());
        }
        if let Some(p) = from.as_ref().filter(|_| changed).and_then(|f| app_state.profiles.get_mut(f)) {
            p.left = Some(Utc::now());
        }
        self.save_state(&state)?;
        Ok(SwitchReport {
            app: def.id.clone(),
            from,
            to: name,
            identity: Some(account),
            closed: false,
            forced: 0,
            background: false,
            relaunched: false,
            changed,
        })
    }

    /// The profile name bound to a native account, or the account label itself.
    fn native_name(&self, def: &AppDef, account: &str) -> String {
        self.state()
            .ok()
            .and_then(|s| {
                s.app(&def.id).and_then(|a| {
                    a.profiles.iter().find(|(_, p)| p.account.as_deref() == Some(account)).map(|(n, _)| n.clone())
                })
            })
            .unwrap_or_else(|| account.to_string())
    }

    fn unknown_profile(&self, def: &AppDef, profile: &str) -> Error {
        let names: Vec<String> = self
            .overview(Some(&def.id))
            .ok()
            .and_then(|mut v| v.pop())
            .map(|v| v.profiles.into_iter().map(|p| p.name).collect())
            .unwrap_or_default();
        Error::new(
            Code::UnknownProfile,
            format!("{} has no profile {profile:?}. Known: {}", def.name, if names.is_empty() { "none".into() } else { names.join(", ") }),
        )
        .with(serde_json::json!({ "profiles": names }))
    }

    fn folder_path(&self, def: &AppDef, key: u64) -> std::path::PathBuf {
        self.paths.app_profiles_dir(&def.id).join(format!("{key:016x}"))
    }

    fn desktop_dirs(&self, def: &AppDef) -> Result<Vec<String>> {
        let state = self.state()?;
        Ok(state.app(&def.id).into_iter().flat_map(|a| a.profiles.values())
            .filter_map(|p| p.folder).map(|key| self.folder_path(def, key).to_string_lossy().into_owned()).collect())
    }

    fn open_folder(&self, def: &AppDef, profile: &str, opts: &SwitchOptions, state: &mut State) -> Result<SwitchReport> {
        let app = state.app_mut(&def.id);
        let target = app.profiles.get_mut(profile).ok_or_else(|| self.unknown_profile(def, profile))?;
        let mut cmd = vec![def.detect.iter().find(|d| crate::paths::which(d).is_some())
            .ok_or_else(|| Error::new(Code::NotInstalled, format!("Cannot find {}", def.name)))?.clone()];
        let mut created = None;
        if let Some(key) = target.folder {
            let path = self.folder_path(def, key);
            if !path.is_absolute() {
                bail!(Io, "Set ACSWI_HOME to an absolute path before adding folders.");
            }
            if target.used.is_none() {
                let parent = self.paths.app_profiles_dir(&def.id);
                fs::create_dir_all(&parent).map_err(|e| Error::io(parent.display(), e))?;
                fs::create_dir(&path).map_err(|e| Error::io(path.display(), e))?;
                created = Some(path.clone());
            } else if !path.is_dir() {
                bail!(Io, "The profile folder is missing. Restore it before switching.");
            }
            cmd.push(format!("--user-data-dir={}", path.display()));
        }
        // Launching is the switch itself. A future ordinary launch always uses the default.
        let closed = self.ensure_closed(def, opts).and_then(|closed| process::launch(&cmd).map(|_| closed))
            .inspect_err(|_| {
                if let Some(path) = created {
                    let _ = fs::remove_dir(path);
                }
            })?;
        target.used = Some(Utc::now());
        let from = app.active.replace(profile.into());
        self.save_state(state)?;
        Ok(SwitchReport {
            app: def.id.clone(), from, to: profile.into(), identity: None,
            closed: closed.processes > 0, forced: closed.forced, background: closed.background,
            relaunched: true, changed: true,
        })
    }

    /// The processes a switch would ask to close.
    pub fn running(&self, def: &AppDef) -> Result<Vec<Proc>> {
        if def.strategy == Strategy::UserDataDir {
            process::desktop_running(&def.processes, &self.desktop_dirs(def)?)
        } else {
            Ok(process::running(&def.processes))
        }
    }

    fn ensure_closed(&self, def: &AppDef, opts: &SwitchOptions) -> Result<process::Closed> {
        let running = self.running(def)?;
        if running.is_empty() {
            return Ok(process::Closed::default());
        }
        if !opts.close {
            let message = if running.iter().any(|p| p.window) {
                format!("{} is running. Close it first, or pass --close to let acswi close it.", def.name)
            } else {
                format!(
                    "{} is running in the background with no window ({} processes). acswi can end it with --close, which also stops anything it is doing in the background, such as automations or agents.",
                    def.name,
                    running.len()
                )
            };
            return Err(Error::new(Code::AppRunning, message).with(serde_json::to_value(&running).unwrap()));
        }
        let dirs = (def.strategy == Strategy::UserDataDir).then(|| self.desktop_dirs(def)).transpose()?;
        process::close_scoped(&def.processes, CLOSE_GRACE, dirs.as_deref()).map_err(|e| Error { message: format!("{}: {}", def.name, e.message), ..e })
    }

    fn switch_swap(&self, def: &AppDef, profile: &str, opts: &SwitchOptions) -> Result<SwitchReport> {
        let mut state = self.state()?;
        let app_state = state.app_mut(&def.id);
        if let Some(p) = &app_state.pending {
            bail!(AddPending, "Adding {:?} is not finished. Run `acswi add {} {} --finish` or `--cancel`.", p.profile, def.id, p.profile);
        }
        if !app_state.profiles.contains_key(profile) {
            return Err(self.unknown_profile(def, profile));
        }
        let from = app_state.active.clone();
        if from.as_deref() == Some(profile) {
            return Ok(SwitchReport {
                app: def.id.clone(),
                from: from.clone(),
                to: profile.into(),
                identity: app_state.profiles[profile].identity.clone(),
                closed: false,
                forced: 0,
                background: false,
                relaunched: false,
                changed: false,
            });
        }
        if from.is_none() && self.has_live_state(def)? {
            return Err(self.unsaved(def));
        }
        // Refuse before closing anything; `save_live` checks again once the app has stopped.
        if let Some(from) = from.as_ref().filter(|_| opts.close) {
            self.check_identity(def, from, opts.force)?;
        }
        let closed = self.ensure_closed(def, opts)?;
        let was_running = closed.processes > 0;

        if let Some(from) = &from {
            self.save_live(def, from, Some(profile), opts.force)?;
        } else {
            self.write_journal(&Journal { app: def.id.clone(), from: None, to: Some(profile.into()), phase: Phase::Restoring, started: Utc::now() })?;
        }
        self.restore_profile(def, profile)?;

        let identity = match &def.identity {
            Some(spec) => native::identity(spec).unwrap_or(None),
            None => None,
        };
        let mut state = self.state()?;
        let app_state = state.app_mut(&def.id);
        app_state.active = Some(profile.into());
        if let Some(p) = app_state.profiles.get_mut(profile) {
            p.used = Some(Utc::now());
            if p.identity.is_none() {
                p.identity = identity.clone();
            }
        }
        self.save_state(&state)?;
        self.clear_journal();

        let relaunched = was_running && opts.relaunch && !def.launch.is_empty() && process::launch(&def.launch).is_ok();
        Ok(SwitchReport {
            app: def.id.clone(),
            from,
            to: profile.into(),
            identity,
            closed: was_running,
            forced: closed.forced,
            background: closed.background,
            relaunched,
            changed: true,
        })
    }

    fn unsaved(&self, def: &AppDef) -> Error {
        Error::new(
            Code::UnsavedSession,
            format!(
                "{} is signed in but that account is not saved yet. Save it first: `acswi save {} <name>`",
                def.name, def.id
            ),
        )
    }

    fn has_live_state(&self, def: &AppDef) -> Result<bool> {
        for item in &def.state {
            if items::present(item)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Read the owner from a vaulted file, credential target or parked directory.
    /// None means there is no separate copy. Some(None) means its owner is unknown.
    fn saved_login(&self, def: &AppDef, spec: &IdentitySpec, profile: &str) -> Result<Option<Option<String>>> {
        if spec.desktop == Some(DesktopIdentity::GithubDesktop) {
            let snap = Vault::open(&self.paths)?.read(&def.id, profile)?;
            return Ok(snap.as_ref().map(github_owner));
        }
        let Some(file) = &spec.file else { return Ok(None) };
        if let Some(reader) = spec.desktop {
            // While active, a moved directory normally has no parked copy.
            let pdir = self.paths.profile_dir(&def.id, profile);
            let store = MoveStore { profile_dir: &pdir };
            for item in &def.state {
                if let StateItem::Dir { mode: DirMode::Move, path, .. } = item {
                    if let Ok(relative) = expand(file).strip_prefix(expand(path)) {
                        let slot = store.slot(item);
                        if slot.try_exists().map_err(|e| Error::io(slot.display(), e))? {
                            return Ok(Some(crate::desktop_identity::read(reader, Some(&slot.join(relative)))));
                        }
                    }
                }
            }
            return Ok(None);
        }
        if !spec.command.is_empty() {
            return Ok(None);
        }
        let item = StateItem::File { path: file.clone() };
        if !def.state.iter().any(|i| i.describe() == item.describe()) {
            return Ok(None);
        }
        let snap = Vault::open(&self.paths)?.read(&def.id, profile)?;
        Ok(match snap.as_ref().and_then(|s| s.get(&item.describe())) {
            Some(Saved::File(Some(bytes))) => Some(native::identity_in(spec, &String::from_utf8_lossy(bytes))),
            _ => None,
        })
    }

    fn identity_for_save(&self, def: &AppDef) -> Result<Option<String>> {
        let Some(spec) = &def.identity else { return Ok(None) };
        let live = native::identity(spec).unwrap_or(None);
        if spec.desktop.is_some() && live.is_none() {
            bail!(IdentityMismatch, "Cannot identify one signed-in account for {}. Nothing was saved. Open {}, sign in to one account, then quit it completely (including the tray) and retry. If this continues, use the app to change accounts.", def.name, def.name);
        }
        Ok(live)
    }

    /// Refuses to file one account's tokens under another account's profile: fails with
    /// `identity_mismatch` if the app is signed in to a different account than the one
    /// `profile` holds. Returns who is signed in now.
    fn check_identity(&self, def: &AppDef, profile: &str, force: bool) -> Result<Option<String>> {
        let Some(spec) = &def.identity else { return Ok(None) };
        let live = self.identity_for_save(def)?;
        if force && spec.desktop.is_none() {
            return Ok(live);
        }
        let recorded = self.state()?.app(&def.id).and_then(|a| a.profiles.get(profile)).and_then(|p| p.identity.clone());
        let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        let saved = self.saved_login(def, spec, profile)?;
        if spec.desktop.is_some() && matches!(saved, Some(None)) {
            bail!(IdentityMismatch, "Cannot identify the saved account for {profile:?}. Nothing was saved. Verify the current sign-in and save it under a new profile name.");
        }
        if force {
            return Ok(live);
        }
        if spec.desktop.is_some() && saved.is_none() && recorded.is_none() {
            // In 0.2 the active moved folder was the only copy. Bind its readable
            // owner on first switch, but never infer ownership of a parked copy.
            if matches!(spec.desktop, Some(DesktopIdentity::CursorEmail | DesktopIdentity::DiscordUser))
                && self.state()?.app(&def.id).and_then(|a| a.active.as_deref()) == Some(profile)
            {
                if let Some(snap) = Vault::open(&self.paths)?.read(&def.id, profile)? {
                    if def.state.iter().any(|item| matches!(item, StateItem::Dir { path, mode: DirMode::Move, .. }
                        if spec.file.as_ref().is_some_and(|f| expand(f).starts_with(expand(path))))
                        && matches!(snap.get(&item.describe()), Some(Saved::Moved(true)))) {
                        return Ok(live);
                    }
                }
            }
            bail!(IdentityMismatch, "Cannot verify the owner of {profile:?} for {}. Nothing was saved. Save under a new name or verify the account before using --force.", def.name);
        }
        let (differs, owner) = match saved {
            // The sign-in file itself is compared, so "names nobody" counts as a difference.
            // Signed out (no file) is not another account.
            Some(saved) => {
                let signed_in = spec.desktop.is_some() || spec.file.as_ref().is_some_and(|f| expand(f).is_file());
                let equal = match (&saved, &live) {
                    (Some(s), Some(l)) => same(s, l),
                    (s, l) => s.is_none() && l.is_none(),
                };
                (signed_in && !equal, saved)
            }
            None => (matches!((&recorded, &live), (Some(r), Some(l)) if !same(r, l)), recorded),
        };
        if differs {
            let who = live.map(|l| format!("as {l}")).unwrap_or_else(|| "to an account acswi cannot identify".into());
            let owner = owner.map(|o| format!("belongs to {o}")).unwrap_or_else(|| "holds a different sign-in".into());
            return Err(Error::new(
                Code::IdentityMismatch,
                format!(
                    "{} is signed in {who}, but the active profile {profile:?} {owner}. Nothing was changed. \
                     Save this account under its own name with `acswi save {} <name>`, or pass --force to `acswi use` to overwrite {profile:?}.",
                    def.name, def.id
                ),
            ));
        }
        Ok(live)
    }

    /// Whether the app is signed in to exactly the account `profile` holds.
    fn signed_in_as(&self, def: &AppDef, profile: &str, live: Option<&str>) -> Result<bool> {
        let Some(spec) = &def.identity else { return Ok(false) };
        let saved = match self.saved_login(def, spec, profile)? {
            Some(s) => s,
            None => self.state()?.app(&def.id).and_then(|a| a.profiles.get(profile)).and_then(|p| p.identity.clone()),
        };
        Ok(matches!((saved, live), (Some(s), Some(l)) if s.eq_ignore_ascii_case(l)))
    }

    /// Signed out in the app: the saved sign-in of `profile` is worth more than the nothing
    /// that is there now. Moved folders are the profile itself, so they are always taken.
    fn keeps_saved(&self, def: &AppDef, profile: &str) -> Result<bool> {
        let moves = def.state.iter().any(|i| matches!(i, StateItem::Dir { mode: DirMode::Move, .. }));
        Ok(!moves && !self.has_live_state(def)? && self.paths.vault_blob(&def.id, profile).exists())
    }

    /// Saves the live state into `profile` and clears it from the live location.
    /// `next` is only recorded in the journal.
    fn save_live(&self, def: &AppDef, profile: &str, next: Option<&str>, force: bool) -> Result<()> {
        let mut journal = Journal {
            app: def.id.clone(),
            from: Some(profile.into()),
            to: next.map(Into::into),
            phase: Phase::Saving,
            started: Utc::now(),
        };
        let live_identity = self.check_identity(def, profile, force)?;
        let live_expiry = def.expiry.as_ref().and_then(expiry::read_live);
        let keep = self.keeps_saved(def, profile)?;

        self.write_journal(&journal)?;
        let pdir = self.paths.profile_dir(&def.id, profile);
        let store = MoveStore { profile_dir: &pdir };
        let vault = Vault::open(&self.paths)?;
        let mut snap = Snapshot { app: def.id.clone(), saved: Utc::now(), items: Vec::new() };
        let captured: Result<()> = (|| {
            if keep {
                return Ok(());
            }
            for item in &def.state {
                snap.items.push((item.describe(), items::capture(item, &store)?));
            }
            check_captured(def, &snap, live_identity.as_deref())?;
            vault.write(&vault.path(&def.id, profile), &snap)
        })();
        if let Err(e) = captured {
            for item in &def.state {
                let _ = items::rollback_moved(item, &store);
            }
            self.clear_journal();
            return Err(e);
        }
        for item in &def.state {
            items::commit_moved(item, &store)?;
        }
        journal.phase = Phase::Restoring;
        self.write_journal(&journal)?;
        for item in &def.state {
            items::clear(item)?;
        }
        let mut state = self.state()?;
        let app_state = state.app_mut(&def.id);
        if let Some(p) = app_state.profiles.get_mut(profile).filter(|_| !keep) {
            p.saved = Some(Utc::now());
            p.left = p.saved;
            if live_expiry.is_some() {
                p.expires = live_expiry;
            }
            if p.identity.is_none() || force {
                p.identity = live_identity;
            }
        }
        app_state.active = None;
        self.save_state(&state)
    }

    fn restore_profile(&self, def: &AppDef, profile: &str) -> Result<()> {
        let vault = Vault::open(&self.paths)?;
        let snap = vault.read(&def.id, profile)?;
        let pdir = self.paths.profile_dir(&def.id, profile);
        let store = MoveStore { profile_dir: &pdir };
        for item in &def.state {
            let saved = snap.as_ref().and_then(|s| s.get(&item.describe()));
            let legacy = match (saved, item, &snap) {
                (None, StateItem::JsonKey { path, keys }, Some(s)) => items::keys_from_file_snapshot(s, path, keys)?,
                _ => None,
            };
            items::restore(item, saved.or(legacy.as_ref()), &store)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ env strategy

    fn switch_env(&self, def: &AppDef, profile: &str) -> Result<SwitchReport> {
        let spec = def.env.as_ref().expect("validated");
        let mut state = self.state()?;
        let app_state = state.app_mut(&def.id);
        if !app_state.profiles.contains_key(profile) {
            return Err(self.unknown_profile(def, profile));
        }
        let from = app_state.active.clone();
        let dir = self.paths.profile_dir(&def.id, profile);
        crate::envvar::set_user(&spec.var, &dir.to_string_lossy())?;
        app_state.active = Some(profile.into());
        if let Some(p) = app_state.profiles.get_mut(profile) {
            p.used = Some(Utc::now());
        }
        self.save_state(&state)?;
        Ok(SwitchReport {
            app: def.id.clone(),
            changed: from.as_deref() != Some(profile),
            from,
            to: profile.into(),
            identity: None,
            closed: false,
            forced: 0,
            background: false,
            relaunched: false,
        })
    }

    // ------------------------------------------------------------------ add / save

    /// Saves the account that is signed in right now as `profile` (and makes it active).
    /// For native apps, binds the active account to the name.
    pub fn save(&self, app: &str, profile: &str, actor: Actor) -> Result<()> {
        let def = self.def(app)?.clone();
        check_name(profile)?;
        let _lock = self.lock()?;
        let mut state = self.state()?;
        let app_state = state.app_mut(&def.id);
        match def.strategy {
            Strategy::Native => {
                let active = self
                    .native_accounts(&def)?
                    .into_iter()
                    .find(|a| a.active)
                    .ok_or_else(|| Error::new(Code::UnknownProfile, format!("{} has no signed-in account", def.name)))?;
                app_state.profiles.retain(|_, p| p.account.as_deref() != Some(&active.account));
                let p = app_state.profiles.entry(profile.into()).or_default();
                p.account = Some(active.account.clone());
                p.identity = Some(active.account);
                self.save_state(&state)?;
            }
            Strategy::UserDataDir | Strategy::Env => bail!(Unsupported, "{} uses one folder per profile; use `acswi add`", def.name),
            Strategy::Swap => {
                if !self.has_live_state(&def)? {
                    bail!(UnknownProfile, "{} is not signed in, so there is nothing to save", def.name);
                }
                let identity = match app_state.active.clone() {
                    Some(active) if active == profile => self.check_identity(&def, profile, false)?,
                    active => {
                        // Another account was signed in to outside acswi: it may get its own
                        // name, and the active profile keeps its saved sign-in.
                        if let Some(active) = active {
                            match self.check_identity(&def, &active, false) {
                                Err(e) if e.code == Code::IdentityMismatch => {}
                                Err(e) => return Err(e),
                                Ok(_) => bail!(
                                    ProfileExists,
                                    "{} is already saved as {active:?}. Use `acswi rename {} {active} {profile}` to rename it.",
                                    def.name,
                                    def.id
                                ),
                            }
                        }
                        // An existing profile is only updated with its own account.
                        let live = self.identity_for_save(&def)?;
                        if app_state.profiles.contains_key(profile) && !self.signed_in_as(&def, profile, live.as_deref())? {
                            bail!(ProfileExists, "{profile:?} already exists for {}", def.name);
                        }
                        live
                    }
                };
                self.snapshot_into(&def, profile, identity.as_deref())?;
                let mut state = self.state()?;
                let app_state = state.app_mut(&def.id);
                let p = app_state.profiles.entry(profile.into()).or_default();
                p.saved = Some(Utc::now());
                p.expires = def.expiry.as_ref().and_then(expiry::read_live).or(p.expires);
                if identity.is_some() {
                    p.identity = identity;
                }
                app_state.active = Some(profile.into());
                self.save_state(&state)?;
            }
        }
        self.audit(actor, serde_json::json!({ "action": "save", "app": def.id, "profile": profile }));
        Ok(())
    }

    /// Copies live state into the vault without clearing it (moved folders are not touched).
    fn snapshot_into(&self, def: &AppDef, profile: &str, identity: Option<&str>) -> Result<()> {
        let vault = Vault::open(&self.paths)?;
        let mut snap = Snapshot { app: def.id.clone(), saved: Utc::now(), items: Vec::new() };
        let pdir = self.paths.profile_dir(&def.id, profile);
        let store = MoveStore { profile_dir: &pdir };
        for item in &def.state {
            if let StateItem::Dir { mode: DirMode::Move, .. } = item {
                // Lives in place while active; moved into the profile store on switch.
                snap.items.push((item.describe(), Saved::Moved(items::present(item)?)));
                continue;
            }
            snap.items.push((item.describe(), items::capture(item, &store)?));
        }
        check_captured(def, &snap, identity)?;
        vault.write(&vault.path(&def.id, profile), &snap)
    }

    /// Refreshes the active profile's saved copy from the live state (e.g. after a token
    /// refresh). Safe to call any time the app is closed.
    pub fn refresh(&self, app: &str) -> Result<Option<String>> {
        let def = self.def(app)?.clone();
        if def.strategy != Strategy::Swap {
            return Ok(None);
        }
        let _lock = self.lock()?;
        let state = self.state()?;
        let Some(active) = state.app(&def.id).and_then(|a| a.active.clone()) else { return Ok(None) };
        if self.keeps_saved(&def, &active)? {
            return Ok(None);
        }
        let identity = self.check_identity(&def, &active, false)?;
        self.snapshot_into(&def, &active, identity.as_deref())?;
        let mut state = self.state()?;
        if let Some(p) = state.app_mut(&def.id).profiles.get_mut(&active) {
            p.saved = Some(Utc::now());
            if p.identity.is_none() {
                p.identity = identity;
            }
            p.expires = def.expiry.as_ref().and_then(expiry::read_live).or(p.expires);
        }
        self.save_state(&state)?;
        Ok(Some(active))
    }

    /// Starts adding a new account as `profile`.
    pub fn add_begin(&self, app: &str, profile: &str, opts: &SwitchOptions) -> Result<AddStep> {
        let def = self.def(app)?.clone();
        check_name(profile)?;
        if !def.installed() {
            bail!(NotInstalled, "{} is not installed", def.name);
        }
        let _lock = self.lock()?;
        self.recover_app(&def)?;
        let mut state = self.state()?;
        let app_state = state.app_mut(&def.id);
        if app_state.profiles.contains_key(profile) {
            bail!(ProfileExists, "{profile:?} already exists for {}", def.name);
        }
        if let Some(p) = &app_state.pending {
            bail!(AddPending, "Adding {:?} is not finished yet. Finish or cancel it first.", p.profile);
        }
        match def.strategy {
            Strategy::Native => {
                let before: Vec<String> = self.native_accounts(&def)?.into_iter().map(|a| a.account).collect();
                app_state.pending = Some(PendingAdd { profile: profile.into(), previous: Some(before.join("\n")), started: Utc::now() });
                self.save_state(&state)?;
                Ok(AddStep::RunLogin { command: def.login.clone(), env: login_env(&def, vec![]) })
            }
            Strategy::UserDataDir => {
                let mut p = Profile::new();
                if app_state.profiles.values().any(|p| p.folder.is_none()) {
                    let mut bytes = [0; 8];
                    getrandom::getrandom(&mut bytes).map_err(|e| Error::new(Code::Crypto, e.to_string()))?;
                    p.folder = Some(u64::from_le_bytes(bytes));
                }
                app_state.profiles.insert(profile.into(), p);
                self.open_folder(&def, profile, opts, &mut state)?;
                Ok(AddStep::Done { profile: profile.into() })
            }
            Strategy::Env => {
                let spec = def.env.as_ref().unwrap();
                let dir = self.paths.profile_dir(&def.id, profile);
                fs::create_dir_all(&dir).map_err(|e| Error::io(dir.display(), e))?;
                app_state.pending = Some(PendingAdd { profile: profile.into(), previous: app_state.active.clone(), started: Utc::now() });
                self.save_state(&state)?;
                Ok(AddStep::RunLogin {
                    command: def.login.clone(),
                    env: login_env(&def, vec![(spec.var.clone(), dir.to_string_lossy().into_owned())]),
                })
            }
            Strategy::Swap => {
                let previous = app_state.active.clone();
                if previous.is_none() && self.has_live_state(&def)? {
                    return Err(self.unsaved(&def));
                }
                if let Some(prev) = previous.as_ref().filter(|_| opts.close) {
                    self.check_identity(&def, prev, opts.force)?;
                }
                self.ensure_closed(&def, opts)?;
                if let Some(prev) = &previous {
                    self.save_live(&def, prev, None, opts.force)?;
                    self.clear_journal();
                }
                let mut state = self.state()?;
                state.app_mut(&def.id).pending = Some(PendingAdd { profile: profile.into(), previous, started: Utc::now() });
                self.save_state(&state)?;
                if def.login.is_empty() {
                    process::launch(&def.launch)?;
                    Ok(AddStep::SignInApp)
                } else {
                    Ok(AddStep::RunLogin { command: def.login.clone(), env: login_env(&def, vec![]) })
                }
            }
        }
    }

    /// Captures the newly signed-in account into the pending profile.
    pub fn add_finish(&self, app: &str, opts: &SwitchOptions) -> Result<String> {
        let def = self.def(app)?.clone();
        let _lock = self.lock()?;
        let mut state = self.state()?;
        let pending = state
            .app(&def.id)
            .and_then(|a| a.pending.clone())
            .ok_or_else(|| Error::new(Code::UnknownProfile, format!("No account is being added for {}", def.name)))?;
        let profile = pending.profile.clone();
        match def.strategy {
            Strategy::Native => {
                let before: Vec<&str> = pending.previous.as_deref().unwrap_or("").lines().collect();
                let accounts = self.native_accounts(&def)?;
                let Some(new) = accounts.iter().find(|a| !before.contains(&a.account.as_str())) else {
                    // Signing in to an account the app already had is not an add; keep the
                    // pending add so the person can sign in to a different one and retry.
                    let active = accounts.iter().find(|a| a.active).map(|a| a.account.as_str()).unwrap_or("an existing account");
                    bail!(
                        CommandFailed,
                        "{} is still signed in to {active}, which acswi already has. Sign in to a different account, then finish again (or cancel).",
                        def.name
                    );
                };
                let app_state = state.app_mut(&def.id);
                app_state.profiles.retain(|_, p| p.account.as_deref() != Some(&new.account));
                let mut p = Profile::new();
                p.account = Some(new.account.clone());
                p.identity = Some(new.account.clone());
                p.used = Some(Utc::now());
                app_state.profiles.insert(profile.clone(), p);
                app_state.pending = None;
                self.save_state(&state)?;
            }
            Strategy::UserDataDir => bail!(Unsupported, "Folder profiles do not need a finish step."),
            Strategy::Env => {
                let app_state = state.app_mut(&def.id);
                app_state.profiles.insert(profile.clone(), Profile::new());
                app_state.pending = None;
                self.save_state(&state)?;
                drop(_lock);
                self.switch_env(&def, &profile)?;
            }
            Strategy::Swap => {
                if !self.has_live_state(&def)? {
                    bail!(CommandFailed, "{} is not signed in yet. Sign in, then finish again (or cancel).", def.name);
                }
                let was_running = self.ensure_closed(&def, &SwitchOptions { close: true, ..opts.clone() })?.processes > 0;
                let identity = self.identity_for_save(&def)?;
                let app_state = state.app_mut(&def.id);
                if app_state.profiles.contains_key(&profile) {
                    bail!(ProfileExists, "{profile:?} already exists for {}", def.name);
                }
                self.snapshot_into(&def, &profile, identity.as_deref())?;
                let mut p = Profile::new();
                p.identity = identity;
                p.saved = Some(Utc::now());
                p.used = p.saved;
                p.expires = def.expiry.as_ref().and_then(expiry::read_live);
                app_state.profiles.insert(profile.clone(), p);
                app_state.active = Some(profile.clone());
                app_state.pending = None;
                self.save_state(&state)?;
                if was_running && opts.relaunch {
                    let _ = process::launch(&def.launch);
                }
            }
        }
        self.audit(opts.actor, serde_json::json!({ "action": "add", "app": def.id, "profile": profile }));
        Ok(profile)
    }

    /// Abandons an unfinished add and puts the previous account back.
    pub fn add_cancel(&self, app: &str, opts: &SwitchOptions) -> Result<Option<String>> {
        let def = self.def(app)?.clone();
        let _lock = self.lock()?;
        let mut state = self.state()?;
        let Some(pending) = state.app(&def.id).and_then(|a| a.pending.clone()) else { return Ok(None) };
        state.app_mut(&def.id).pending = None;
        self.save_state(&state)?;
        if def.strategy != Strategy::Swap {
            return Ok(None);
        }
        self.ensure_closed(&def, &SwitchOptions { close: true, ..opts.clone() })?;
        for item in &def.state {
            if !matches!(item, crate::def::StateItem::Dir { mode: crate::def::DirMode::Move, .. }) {
                items::clear(item)?;
            } else {
                // Discard the half-made sign-in folder.
                let live = expand(match item {
                    crate::def::StateItem::Dir { path, .. } => path,
                    _ => unreachable!(),
                });
                if live.exists() {
                    fs::remove_dir_all(&live).map_err(|e| Error::io(live.display(), e))?;
                }
            }
        }
        if let Some(prev) = &pending.previous {
            self.restore_profile(&def, prev)?;
            let mut state = self.state()?;
            state.app_mut(&def.id).active = Some(prev.clone());
            self.save_state(&state)?;
        }
        Ok(pending.previous)
    }

    // ------------------------------------------------------------------ manage

    pub fn rename(&self, app: &str, old: &str, new: &str) -> Result<()> {
        let def = self.def(app)?.clone();
        check_name(new)?;
        let _lock = self.lock()?;
        let mut state = self.state()?;
        if def.strategy == Strategy::Native && !state.app(&def.id).is_some_and(|a| a.profiles.contains_key(old)) {
            // Give a name to an account the app knows but acswi has not saved yet.
            let acc = self
                .native_accounts(&def)?
                .into_iter()
                .find(|a| a.account.eq_ignore_ascii_case(old))
                .ok_or_else(|| self.unknown_profile(&def, old))?;
            let app_state = state.app_mut(&def.id);
            if app_state.profiles.contains_key(new) {
                bail!(ProfileExists, "{new:?} already exists for {}", def.name);
            }
            let mut p = Profile::new();
            p.identity = Some(acc.account.clone());
            p.account = Some(acc.account);
            app_state.profiles.insert(new.into(), p);
            return self.save_state(&state);
        }
        let app_state = state.app_mut(&def.id);
        if app_state.profiles.contains_key(new) {
            bail!(ProfileExists, "{new:?} already exists for {}", def.name);
        }
        let p = app_state.profiles.remove(old).ok_or_else(|| self.unknown_profile(&def, old))?;
        app_state.profiles.insert(new.into(), p);
        if app_state.active.as_deref() == Some(old) {
            app_state.active = Some(new.into());
        }
        if def.strategy == Strategy::UserDataDir {
            return self.save_state(&state);
        }
        let (vo, vn) = (self.paths.vault_blob(&def.id, old), self.paths.vault_blob(&def.id, new));
        if vo.exists() {
            fs::rename(&vo, &vn).map_err(|e| Error::io(vo.display(), e))?;
        }
        let (po, pn) = (self.paths.profile_dir(&def.id, old), self.paths.profile_dir(&def.id, new));
        if po.exists() {
            fs::rename(&po, &pn).map_err(|e| Error::io(po.display(), e))?;
        }
        self.save_state(&state)
    }

    /// Forgets a profile and deletes its saved state. The active profile cannot be removed
    /// (switch away first) so a live sign-in is never lost by accident.
    pub fn remove(&self, app: &str, profile: &str, actor: Actor) -> Result<()> {
        let def = self.def(app)?.clone();
        let _lock = self.lock()?;
        let mut state = self.state()?;
        let app_state = state.app_mut(&def.id);
        if !app_state.profiles.contains_key(profile) {
            return Err(self.unknown_profile(&def, profile));
        }
        if def.strategy != Strategy::Native && app_state.active.as_deref() == Some(profile) {
            bail!(Unsupported, "{profile:?} is in use. Switch to another profile first.");
        }
        let removed = app_state.profiles.remove(profile).unwrap();
        self.save_state(&state)?;
        let dir = if def.strategy == Strategy::UserDataDir {
            removed.folder.map(|key| self.folder_path(&def, key))
        } else {
            let _ = fs::remove_file(self.paths.vault_blob(&def.id, profile));
            Some(self.paths.profile_dir(&def.id, profile))
        };
        if let Some(dir) = dir.filter(|d| d.exists()) {
            fs::remove_dir_all(&dir).map_err(|e| Error::io(dir.display(), e))?;
        }
        self.audit(actor, serde_json::json!({ "action": "remove", "app": def.id, "profile": profile }));
        Ok(())
    }

    // ------------------------------------------------------------------ recovery

    fn write_journal(&self, j: &Journal) -> Result<()> {
        write_atomic(&self.paths.journal_file(), &serde_json::to_vec_pretty(j).unwrap())
    }

    fn clear_journal(&self) {
        let _ = fs::remove_file(self.paths.journal_file());
    }

    /// Finishes or undoes a switch that was interrupted (crash, power loss).
    /// Returns a description of what was done.
    pub fn recover(&self) -> Result<Option<String>> {
        let _lock = self.lock()?;
        let Some(j) = self.read_journal()? else { return Ok(None) };
        let def = self.def(&j.app)?.clone();
        self.recover_with(&def, j)
    }

    fn read_journal(&self) -> Result<Option<Journal>> {
        match fs::read(self.paths.journal_file()) {
            Ok(b) => Ok(serde_json::from_slice(&b).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io("journal", e)),
        }
    }

    fn recover_app(&self, def: &AppDef) -> Result<()> {
        if let Some(j) = self.read_journal()? {
            if j.app == def.id {
                self.recover_with(def, j)?;
            }
        }
        Ok(())
    }

    fn recover_with(&self, def: &AppDef, j: Journal) -> Result<Option<String>> {
        let msg = match j.phase {
            Phase::Saving => {
                if let Some(from) = &j.from {
                    let pdir = self.paths.profile_dir(&def.id, from);
                    let store = MoveStore { profile_dir: &pdir };
                    for item in &def.state {
                        items::rollback_moved(item, &store)?;
                    }
                }
                format!("Undid an interrupted switch of {}; {:?} is still active.", def.name, j.from)
            }
            Phase::Restoring => {
                let mut state = self.state()?;
                match &j.to {
                    Some(to) => {
                        for item in &def.state {
                            items::clear(item)?;
                        }
                        self.restore_profile(def, to)?;
                        state.app_mut(&def.id).active = Some(to.clone());
                        self.save_state(&state)?;
                        format!("Finished an interrupted switch of {} to {to:?}.", def.name)
                    }
                    None => {
                        state.app_mut(&def.id).active = None;
                        self.save_state(&state)?;
                        format!("{} was signed out by an interrupted add; its previous account is saved.", def.name)
                    }
                }
            }
        };
        self.clear_journal();
        Ok(Some(msg))
    }
}

fn check_name(name: &str) -> Result<()> {
    if !valid_name(name) {
        bail!(InvalidName, "{name:?} is not a valid profile name (letters, digits, - _ . @; up to 64 characters)");
    }
    Ok(())
}

#[cfg(test)]
mod desktop_identity_tests {
    use super::*;
    use crate::credman::Credential;

    #[test]
    fn github_desktop_checks_the_captured_target() {
        let def = AppDef::parse(include_str!("../../../defs/github-desktop.toml"), None).unwrap();
        assert_eq!(def.identity.as_ref().unwrap().desktop, Some(DesktopIdentity::GithubDesktop));
        let snapshot = |targets: &[&str]| {
            let creds = targets.iter().map(|name| Credential {
                target: name.to_string(), user: "unrelated".into(), comment: String::new(),
                alias: String::new(), persist: 0, flags: 0, blob: vec![], attributes: vec![], last_written: 0,
            }).collect();
            Snapshot {
                app: def.id.clone(), saved: Utc::now(),
                items: vec![(def.state[0].describe(), Saved::Credentials(creds))],
            }
        };
        let alice = "GitHub - https://api.github.com/Alice-2";
        let bob = "GitHub - https://api.github.com/bob";
        let saved = snapshot(&[alice]);
        assert_eq!(github_owner(&saved).as_deref(), Some("Alice-2"));
        check_captured(&def, &saved, Some("alice-2")).unwrap();
        assert_eq!(check_captured(&def, &saved, Some("bob")).unwrap_err().code, Code::IdentityMismatch);
        for unknown in [snapshot(&[]), snapshot(&[alice, bob]), snapshot(&["GitHub - https://example.org/bob"]),
                        snapshot(&["GitHub - https://api.github.com/"]), snapshot(&["GitHub - https://api.github.com/bob/data"])] {
            assert_eq!(github_owner(&unknown), None);
            assert!(check_captured(&def, &unknown, Some("bob")).is_err());
        }
    }
}
