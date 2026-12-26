//! Finding, closing and starting app processes.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::error::{Code, Error, Result};
use crate::paths::{expand, which};

#[derive(Debug, Clone, Serialize)]
pub struct Proc {
    pub pid: u32,
    pub name: String,
    pub path: String,
    /// Has a visible window (Windows only; always false elsewhere).
    pub window: bool,
    #[serde(skip)]
    pub parent: u32,
    /// When it started, in the system's own units; 0 if unknown. Tells a real parent from an
    /// unrelated process that got a dead parent's pid.
    #[serde(skip)]
    pub started: u64,
}

impl Proc {
    fn child_of(&self, p: &Proc) -> bool {
        self.parent == p.pid && self.pid != p.pid && (self.started == 0 || p.started == 0 || self.started >= p.started)
    }
}

/// `*` wildcard match, case-insensitive.
pub(crate) fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == t[ti] || p[pi] == '?') {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

fn matches(spec: &str, p: &Proc) -> bool {
    if spec.contains(['\\', '/']) {
        let spec = expand(spec).to_string_lossy().into_owned();
        !p.path.is_empty() && wildcard(&spec, &p.path)
    } else {
        wildcard(spec, &p.name)
    }
}

fn matching(all: &[Proc], specs: &[String]) -> Vec<Proc> {
    if specs.is_empty() {
        return Vec::new();
    }
    let me = std::process::id();
    all.iter().filter(|p| p.pid != me && specs.iter().any(|s| matches(s, p))).cloned().collect()
}

/// Running processes that match any of the definition's process specs.
pub fn find(specs: &[String]) -> Vec<Proc> {
    if specs.is_empty() {
        return Vec::new();
    }
    matching(&sys::snapshot(), specs)
}

/// The processes that make up the running app: the matching ones and everything they
/// started. Only goes down the tree, never up: a matching process's parent may be a terminal
/// or the desktop shell. Roots (whose parent is not part of the app) come first.
pub fn tree(all: &[Proc], specs: &[String]) -> Vec<Proc> {
    let me = std::process::id();
    let mut set = matching(all, specs);
    let mut i = 0;
    while i < set.len() {
        let parent = set[i].clone();
        for c in all.iter().filter(|c| c.child_of(&parent) && c.pid != me) {
            if !set.iter().any(|s| s.pid == c.pid) {
                set.push(c.clone());
            }
        }
        i += 1;
    }
    let (mut roots, rest): (Vec<Proc>, Vec<Proc>) =
        set.iter().cloned().partition(|p| !set.iter().any(|q| p.child_of(q)));
    roots.extend(rest);
    roots
}

/// The running app's processes ([`tree`]), from a fresh look at what runs.
pub fn running(specs: &[String]) -> Vec<Proc> {
    if specs.is_empty() {
        return Vec::new();
    }
    tree(&sys::snapshot(), specs)
}

/// The process `pid` and its ancestors, nearest first.
fn ancestry(all: &[Proc], pid: u32) -> Vec<Proc> {
    let mut out: Vec<Proc> = Vec::new();
    let mut cur = all.iter().find(|p| p.pid == pid);
    while let Some(p) = cur {
        out.push(p.clone());
        cur = all.iter().find(|q| p.child_of(q) && !out.iter().any(|o| o.pid == q.pid));
    }
    out
}

/// The outermost process of `set` that `pid` runs inside (the app, not the shell it started).
fn host_of(all: &[Proc], pid: u32, set: &[Proc]) -> Option<Proc> {
    ancestry(all, pid).into_iter().skip(1).rfind(|a| set.iter().any(|p| p.pid == a.pid))
}

/// What closing an app took.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Closed {
    /// Processes that were running.
    pub processes: usize,
    /// Processes that did not close when asked and were ended.
    pub forced: usize,
    /// None of them had a window: the app was running in the background.
    pub background: bool,
}

fn describe(p: &Proc) -> String {
    format!("{} (pid {})", p.name, p.pid)
}

/// What is still running of `set`, plus anything matching `specs` that started since.
fn remaining(specs: &[String], set: &[Proc], dirs: Option<&[String]>) -> Result<Vec<Proc>> {
    let now = sys::snapshot();
    if let Some(dirs) = dirs {
        return desktop_processes(&now, specs, dirs, sys::arguments);
    }
    let mut out = tree(&now, specs);
    for p in now.iter().filter(|p| set.iter().any(|s| s.pid == p.pid && s.started == p.started)) {
        if !out.iter().any(|o| o.pid == p.pid) {
            out.push(p.clone());
        }
    }
    Ok(out)
}

// Only the browser process owns the session. Never follow descendants here:
// an app can start terminals, agents and entirely independent app instances.
fn desktop_processes(all: &[Proc], specs: &[String], dirs: &[String], arguments: impl Fn(&Proc) -> Option<Vec<String>>) -> Result<Vec<Proc>> {
    let mut owned = Vec::new();
    for p in matching(all, specs) {
        // A wildcard for a version must never span directories into bundled CLI tools.
        if !specs.iter().any(|spec| matches(spec, &p) && (!spec.contains(['/', '\\'])
            || expand(spec).components().count() == std::path::Path::new(&p.path).components().count())) {
            continue;
        }
        let args = arguments(&p).filter(|_| p.started != 0).ok_or_else(||
            Error::new(Code::Busy, "Cannot verify the app's data folder. Quit it manually and retry."))?;
        let mut dir = None;
        let mut skip = false;
        for arg in &args {
            let lower = arg.to_ascii_lowercase();
            if lower.starts_with("--type=") {
                skip = true;
            }
            if lower.starts_with("--user-data-dir") || lower.starts_with("-user-data-dir") || lower.starts_with("/user-data-dir") {
                if dir.is_some() {
                    skip = true;
                }
                // Unknown, split or duplicate switches cannot establish ownership.
                dir = Some(arg.strip_prefix("--user-data-dir=").unwrap_or(""));
            }
        }
        if !skip && dir.is_none_or(|d| dirs.iter().any(|known| known == d)) {
            owned.push(p);
        }
    }
    Ok(owned)
}

pub(crate) fn desktop_running(specs: &[String], dirs: &[String]) -> Result<Vec<Proc>> {
    desktop_processes(&sys::snapshot(), specs, dirs, sys::arguments)
}

/// Asks the app to close (like clicking X on each of its windows, or SIGTERM), waits, then
/// ends whatever is left of it, starting with the processes that started the rest so a
/// supervisor can't start its children again.
pub fn close(specs: &[String], grace: Duration) -> Result<Closed> {
    close_scoped(specs, grace, None)
}

pub(crate) fn close_scoped(specs: &[String], grace: Duration, dirs: Option<&[String]>) -> Result<Closed> {
    let all = sys::snapshot();
    let set = match dirs {
        Some(dirs) => desktop_processes(&all, specs, dirs, sys::arguments)?,
        None => tree(&all, specs),
    };
    if set.is_empty() {
        return Ok(Closed::default());
    }
    // From a terminal inside the app (an agent's shell in Codex or Cursor), closing the app
    // would end acswi halfway through a switch.
    if let Some(host) = host_of(&all, std::process::id(), &set) {
        return Err(Error::new(
            Code::AppRunning,
            format!(
                "acswi is running inside the app ({}), so closing the app would end acswi too. \
                 Run acswi from a terminal outside the app, or quit the app yourself first.",
                describe(&host)
            ),
        )
        .with(serde_json::to_value(&set).unwrap()));
    }
    let background = !set.iter().any(|p| p.window);
    sys::ask_to_close(&set, dirs.is_some());
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if remaining(specs, &set, dirs)?.is_empty() {
            return Ok(Closed { processes: set.len(), forced: 0, background });
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    let survivors = remaining(specs, &set, dirs)?;
    let mut failed: Vec<(u32, String)> = Vec::new();
    for p in &survivors {
        if let Err(why) = sys::kill(p.pid, dirs.map(|_| p.started)) {
            failed.push((p.pid, why));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let still = remaining(specs, &survivors, dirs)?;
        if still.is_empty() {
            // Give the OS a moment to release file handles.
            std::thread::sleep(Duration::from_millis(300));
            return Ok(Closed { processes: set.len(), forced: survivors.len(), background });
        }
        if Instant::now() >= deadline {
            let reasons: Vec<String> = still
                .iter()
                .take(4)
                .map(|p| match failed.iter().find(|(pid, _)| *pid == p.pid) {
                    Some((_, why)) => format!("{} could not be ended: {why}", describe(p)),
                    None if !survivors.iter().any(|s| s.pid == p.pid) => {
                        format!("{} started again after acswi ended the app (something restarts it)", describe(p))
                    }
                    None => format!("{} was ended but has not exited yet", describe(p)),
                })
                .collect();
            let more = if still.len() > 4 { format!(" ({} more processes)", still.len() - 4) } else { String::new() };
            return Err(Error::new(Code::AppRunning, format!("The app did not close: {}{more}.", reasons.join("; ")))
                .with(serde_json::to_value(&still).unwrap()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Starts a GUI app detached from acswi.
pub fn launch(cmd: &[String]) -> Result<()> {
    let Some((prog, args)) = cmd.split_first() else { return Ok(()) };
    let path = which(prog).unwrap_or_else(|| expand(prog));
    let mut command = Command::new(&path);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    sys::detach(&mut command);
    let child = command
        .spawn()
        .map_err(|e| Error::new(Code::CommandFailed, format!("could not start {}: {e}", path.display())))?;
    sys::reap(child);
    Ok(())
}

pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs a command without a console window and captures its output.
pub fn run(cmd: &[String]) -> Result<Output> {
    let Some((prog, args)) = cmd.split_first() else {
        return Err(Error::new(Code::InvalidDefinition, "empty command"));
    };
    let path = which(prog).ok_or_else(|| Error::new(Code::NotInstalled, format!("{prog} was not found on PATH")))?;
    let mut command = Command::new(&path);
    command.args(args).stdin(Stdio::null());
    sys::no_window(&mut command);
    let out = command.output().map_err(|e| Error::new(Code::CommandFailed, format!("{prog}: {e}")))?;
    Ok(Output {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Runs an interactive command (sign-in) attached to the current terminal.
pub fn run_interactive(cmd: &[String], env: &[(String, String)]) -> Result<bool> {
    let Some((prog, args)) = cmd.split_first() else { return Ok(true) };
    let path = which(prog).ok_or_else(|| Error::new(Code::NotInstalled, format!("{prog} was not found on PATH")))?;
    let status = Command::new(&path)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .status()
        .map_err(|e| Error::new(Code::CommandFailed, format!("{prog}: {e}")))?;
    Ok(status.success())
}

#[cfg(windows)]
mod sys {
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, FILETIME, HWND, INVALID_HANDLE_VALUE, LPARAM};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    };

    use super::Proc;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    pub fn snapshot() -> Vec<Proc> {
        let mut out = Vec::new();
        let windowed = visible_window_pids();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return out;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snap, &mut entry);
            while ok != 0 {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                let pid = entry.th32ProcessID;
                let (path, started) = image_info(pid);
                out.push(Proc { pid, name, path, window: windowed.contains(&pid), parent: entry.th32ParentProcessID, started });
                ok = Process32NextW(snap, &mut entry);
            }
            CloseHandle(snap);
        }
        out
    }

    pub fn arguments(p: &Proc) -> Option<Vec<String>> {
        use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
        use windows_sys::Win32::Foundation::{LocalFree, UNICODE_STRING};
        use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

        // Query only matching images. Never store command lines in Proc or error details.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, p.pid);
            if h.is_null() {
                return None;
            }
            let mut buf = vec![0usize; 65536 / size_of::<usize>() + 8];
            let mut len = 0;
            let status = NtQueryInformationProcess(h, ProcessCommandLineInformation, buf.as_mut_ptr().cast(),
                size_of_val(buf.as_slice()) as u32, &mut len);
            CloseHandle(h);
            if status < 0 || len < size_of::<UNICODE_STRING>() as u32 || len as usize > size_of_val(buf.as_slice()) {
                return None;
            }
            let line = &*buf.as_ptr().cast::<UNICODE_STRING>();
            let offset = (line.Buffer as usize).checked_sub(buf.as_ptr() as usize)?;
            if line.Length == 0 || !offset.is_multiple_of(2) || offset.checked_add(line.Length as usize)? > len as usize {
                return None;
            }
            let mut wide = std::slice::from_raw_parts(line.Buffer, line.Length as usize / 2).to_vec();
            wide.push(0);
            let mut count = 0;
            let argv = CommandLineToArgvW(wide.as_ptr(), &mut count);
            if argv.is_null() {
                return None;
            }
            let mut args = Vec::new();
            for index in 1..count {
                let arg = *argv.add(index as usize);
                let mut n = 0;
                while *arg.add(n) != 0 { n += 1; }
                args.push(String::from_utf16_lossy(std::slice::from_raw_parts(arg, n)));
            }
            LocalFree(argv.cast());
            (count > 0).then_some(args)
        }
    }

    fn filetime(ft: FILETIME) -> u64 {
        ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
    }

    /// The executable's path and when the process started (empty and 0 if it can't be opened).
    fn image_info(pid: u32) -> (String, u64) {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return (String::new(), 0);
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let path = if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0 {
                String::from_utf16_lossy(&buf[..len as usize])
            } else {
                String::new()
            };
            let mut times: [FILETIME; 4] = std::mem::zeroed();
            let [created, exited, kernel, user] = &mut times;
            let started = if GetProcessTimes(h, created, exited, kernel, user) != 0 { filetime(*created) } else { 0 };
            CloseHandle(h);
            (path, started)
        }
    }

    unsafe extern "system" fn collect_visible(hwnd: HWND, lparam: LPARAM) -> i32 {
        let pids = &mut *(lparam as *mut Vec<u32>);
        if IsWindowVisible(hwnd) != 0 {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            pids.push(pid);
        }
        1
    }

    fn visible_window_pids() -> Vec<u32> {
        let mut pids: Vec<u32> = Vec::new();
        unsafe {
            EnumWindows(Some(collect_visible), &mut pids as *mut Vec<u32> as LPARAM);
        }
        pids
    }

    unsafe extern "system" fn post_close(hwnd: HWND, lparam: LPARAM) -> i32 {
        let (set, scoped) = &*(lparam as *const (&[Proc], bool));
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        // Hidden windows too: a tray app's main window is hidden while it runs in the background.
        if set.iter().any(|p| p.pid == pid && (!scoped || image_info(pid).1 == p.started)) {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        1
    }

    /// Sends WM_CLOSE to the processes' top-level windows.
    pub fn ask_to_close(set: &[Proc], scoped: bool) {
        let context = (set, scoped);
        unsafe {
            EnumWindows(Some(post_close), &context as *const (&[Proc], bool) as LPARAM);
        }
    }

    pub fn kill(pid: u32, expected: Option<u64>) -> Result<(), String> {
        fn reason(code: u32) -> String {
            match code {
                5 => "access denied (it may run as administrator or as a service)".into(),
                n => format!("Windows error {n}"),
            }
        }
        unsafe {
            let access = if expected.is_some() { PROCESS_QUERY_LIMITED_INFORMATION } else { 0 };
            let h = OpenProcess(PROCESS_TERMINATE | access, 0, pid);
            if h.is_null() {
                // 87: no such process any more.
                return match GetLastError() {
                    87 => Ok(()),
                    n => Err(reason(n)),
                };
            }
            if let Some(started) = expected {
                let [mut c, mut e, mut k, mut u]: [FILETIME; 4] = std::mem::zeroed();
                if GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) == 0 || filetime(c) != started {
                    CloseHandle(h);
                    return Err("process changed".into());
                }
            }
            let ok = TerminateProcess(h, 1);
            let err = GetLastError();
            CloseHandle(h);
            if ok == 0 {
                return Err(reason(err));
            }
        }
        Ok(())
    }

    pub fn detach(cmd: &mut Command) {
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    pub fn reap(_child: Child) {}

    pub fn no_window(cmd: &mut Command) {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

#[cfg(unix)]
mod sys {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    use super::Proc;

    /// This user's processes. Linux reads `/proc`; elsewhere `ps` is asked.
    #[cfg(target_os = "linux")]
    pub fn snapshot() -> Vec<Proc> {
        use std::os::unix::fs::MetadataExt;
        let uid = unsafe { libc::getuid() };
        let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
        let mut out = Vec::new();
        for e in entries.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            if e.metadata().map_or(true, |m| m.uid() != uid) {
                continue;
            }
            let dir = e.path();
            // The executable's real path; an updated app shows " (deleted)" until it restarts.
            let path = std::fs::read_link(dir.join("exe"))
                .map(|p| p.to_string_lossy().trim_end_matches(" (deleted)").to_string())
                .unwrap_or_default();
            let name = match path.rsplit('/').next() {
                Some(n) if !n.is_empty() => n.to_string(),
                _ => std::fs::read_to_string(dir.join("comm")).unwrap_or_default().trim_end().to_string(),
            };
            // Parent and start time follow the command name, which may itself contain ") ".
            let stat = std::fs::read_to_string(dir.join("stat")).unwrap_or_default();
            let fields: Vec<&str> = stat.rsplit_once(") ").map(|(_, rest)| rest.split(' ').collect()).unwrap_or_default();
            // A zombie has exited and only waits for its parent to collect it.
            if fields.first() == Some(&"Z") {
                continue;
            }
            let parent = fields.get(1).and_then(|f| f.parse().ok()).unwrap_or(0);
            let started = fields.get(19).and_then(|f| f.parse().ok()).unwrap_or(0);
            if !name.is_empty() {
                out.push(Proc { pid, name, path, window: false, parent, started });
            }
        }
        out
    }

    #[cfg(not(target_os = "linux"))]
    pub fn snapshot() -> Vec<Proc> {
        let uid = unsafe { libc::getuid() }.to_string();
        let Ok(out) = Command::new("ps").args(["-x", "-U", &uid, "-o", "pid=,ppid=,comm="]).output() else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let pid = parts.next()?.parse().ok()?;
                let parent = parts.next()?.parse().ok()?;
                let path = parts.collect::<Vec<_>>().join(" ");
                let name = path.rsplit('/').next().unwrap_or(&path).to_string();
                Some(Proc { pid, name, path, window: false, parent, started: 0 })
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    pub fn arguments(p: &Proc) -> Option<Vec<String>> {
        let bytes = std::fs::read(format!("/proc/{}/cmdline", p.pid)).ok()?;
        if bytes.is_empty() { return None; }
        Some(bytes.split(|&b| b == 0).skip(1).map(|a| String::from_utf8_lossy(a).into_owned()).collect())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn arguments(_: &Proc) -> Option<Vec<String>> { None }

    /// SIGTERM, which GUI toolkits and CLIs treat as a polite request to quit.
    pub fn ask_to_close(set: &[Proc], scoped: bool) {
        let now = scoped.then(snapshot);
        for p in set {
            let pid = p.pid;
            if now.as_ref().is_some_and(|all| !all.iter().any(|q| q.pid == pid && q.started == p.started)) {
                continue;
            }
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        }
    }

    pub fn kill(pid: u32, expected: Option<u64>) -> Result<(), String> {
        if expected.is_some_and(|start| !snapshot().iter().any(|p| p.pid == pid && p.started == start)) {
            return Err("process changed".into());
        }
        if unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ESRCH) => Ok(()),
            Some(libc::EPERM) => Err("not allowed (it belongs to another user)".into()),
            _ => Err(e.to_string()),
        }
    }

    /// Own process group, so closing the terminal acswi ran in doesn't take the app with it.
    pub fn detach(cmd: &mut Command) {
        cmd.process_group(0);
    }

    /// Waits for the app in the background so it doesn't linger as a zombie while the
    /// desktop app (which launched it) keeps running.
    pub fn reap(mut child: Child) {
        std::thread::spawn(move || child.wait());
    }

    pub fn no_window(_cmd: &mut Command) {}
}

#[cfg(test)]
mod tests {
    use super::{host_of, tree, wildcard, Proc};

    fn proc(pid: u32, parent: u32, name: &str, started: u64) -> Proc {
        Proc { pid, name: name.into(), path: format!("/apps/{name}"), window: false, parent, started }
    }

    #[test]
    fn tree_goes_down_from_the_app_only() {
        let all = vec![
            proc(1, 0, "explorer.exe", 1),
            proc(10, 1, "ChatGPT.exe", 10),
            proc(11, 10, "ChatGPT.exe", 11),
            proc(12, 10, "codex.exe", 12),
            proc(13, 12, "node.exe", 13),
            proc(20, 1, "terminal.exe", 5),
            // Got the pid of a process that ended before it started: not the app's child.
            proc(14, 99, "other.exe", 3),
            proc(99, 1, "late.exe", 50),
            // Started before pid 12 existed, so 12 is a reused pid, not its parent.
            proc(15, 12, "stale.exe", 2),
        ];
        let set = tree(&all, &["ChatGPT.exe".into()]);
        let pids: Vec<u32> = set.iter().map(|p| p.pid).collect();
        assert_eq!(pids[0], 10, "the root comes first");
        let mut sorted = pids.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, [10, 11, 12, 13]);
        // A CLI started from a terminal: its terminal is never part of it.
        let set = tree(&all, &["codex.exe".into()]);
        assert_eq!(set.iter().map(|p| p.pid).collect::<Vec<_>>(), [12, 13]);
    }

    #[test]
    fn refuses_to_close_the_app_acswi_runs_in() {
        let all = vec![proc(10, 1, "Codex.exe", 10), proc(30, 10, "pwsh.exe", 30), proc(31, 30, "acswi.exe", 31)];
        let set = tree(&all, &["Codex.exe".into()]);
        assert_eq!(host_of(&all, 31, &set).map(|p| p.pid), Some(10));
        assert!(host_of(&all, 31, &tree(&all, &["Other.exe".into()])).is_none());
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn only_desktop_main_processes_using_known_folders_are_closed() {
        let defs = crate::def::Defs::load(std::path::Path::new("does-not-exist"));
        let def = defs.get("Claude Desktop").unwrap();
        assert_ne!(def.id, defs.get("claude").unwrap().id);
        let mut all: Vec<_> = (10..=16).map(|id| {
            let mut p = proc(id, if id == 10 { 1 } else { 10 }, if cfg!(windows) { "claude.exe" } else { "claude-desktop" }, id as u64);
            p.path = crate::paths::expand(if cfg!(windows) {
                if id == 10 { "%ProgramFiles%/WindowsApps/Claude_1.2_x64__pzs8sxrjxfjjc/app/Claude.exe" }
                else { "%LOCALAPPDATA%/AnthropicClaude/app-1.2/claude.exe" }
            } else { "/usr/bin/claude-desktop" }).to_string_lossy().into_owned();
            p
        }).collect();
        all[1].path = crate::paths::expand("~/.local/bin/claude.exe").to_string_lossy().into_owned();
        if cfg!(target_os = "linux") { all[1].name = "claude".into(); }
        let dirs = ["our folder".to_string()];
        let set = super::desktop_processes(&all, &def.processes, &dirs, |p| Some(match p.pid {
            10 => vec![],
            12 => vec!["--user-data-dir=acorch".into()],
            13 => vec!["--user-data-dir=our folder".into()],
            14 => vec!["--user-data-dir".into(), "acorch".into()],
            15 => vec!["--type=renderer".into()],
            16 => vec!["--user-data-dir=our folder".into(), "--user-data-dir=other".into()],
            _ => panic!("must never inspect Claude Code"),
        })).unwrap();
        assert_eq!(set.iter().map(|p| p.pid).collect::<Vec<_>>(), [10, 13]);
        assert!(super::desktop_processes(&all, &def.processes, &dirs, |_| None).is_err());
    }

    #[test]
    fn wildcards() {
        assert!(wildcard("*\\.local\\bin\\claude.exe", "C:\\Users\\k\\.local\\bin\\Claude.exe"));
        assert!(!wildcard("*\\.local\\bin\\claude.exe", "C:\\Program Files\\Claude\\claude.exe"));
        assert!(wildcard("discord.exe", "Discord.exe"));
        assert!(wildcard("git*.exe", "GitHubDesktop.exe"));
        assert!(wildcard("*/.local/share/claude/versions/*", "/home/k/.local/share/claude/versions/2.1.3"));
    }

    /// A windowless app whose main process ignores requests to close and starts its child
    /// again whenever it ends, like a tray app with a supervisor. acswi must end the whole
    /// tree, parent first.
    #[test]
    fn ends_a_windowless_app_that_restarts_its_child() {
        let tmp = tempfile::tempdir().unwrap();
        let (parent, child) = if cfg!(windows) {
            ("acswi-test-parent.exe", "acswi-test-child.exe")
        } else {
            ("acswi-test-parent", "acswi-test-child")
        };
        let (parent_exe, child_exe) = (tmp.path().join(parent), tmp.path().join(child));
        let mut cmd;
        if cfg!(windows) {
            let sys = std::path::PathBuf::from(std::env::var("SystemRoot").unwrap()).join("System32");
            std::fs::copy(sys.join("cmd.exe"), &parent_exe).unwrap();
            std::fs::copy(sys.join("PING.EXE"), &child_exe).unwrap();
            cmd = std::process::Command::new(&parent_exe);
            cmd.args(["/d", "/c"]);
            // cmd.exe reads its own quoting, so the loop goes in as written; no window.
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.raw_arg(format!("\"for /l %i in () do @\"{}\" -n 60 127.0.0.1 >nul\"", child_exe.display()));
                cmd.creation_flags(0x0800_0000);
            }
        } else {
            std::fs::copy(crate::paths::which("sh").unwrap(), &parent_exe).unwrap();
            std::fs::copy(crate::paths::which("sleep").unwrap(), &child_exe).unwrap();
            cmd = std::process::Command::new(&parent_exe);
            // Ignored signals stay ignored in the child, so SIGTERM leaves both running.
            cmd.args(["-c", &format!("trap '' TERM; while true; do '{}' 60; done", child_exe.display())]);
        }
        let mut app = cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).spawn().unwrap();
        // Only target the executable created by this test, even during concurrent runs.
        let spec = vec![parent_exe.to_string_lossy().into_owned()];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let set = loop {
            let set = super::running(&spec);
            if set.iter().any(|p| p.name.eq_ignore_ascii_case(child)) || std::time::Instant::now() > deadline {
                break set;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        assert_eq!(set.first().map(|p| p.pid), Some(app.id()), "the parent is the root");
        assert!(set.iter().any(|p| p.name.eq_ignore_ascii_case(child)), "its child is part of the app: {set:?}");
        assert!(!set.iter().any(|p| p.window));
        let closed = super::close(&spec, std::time::Duration::from_millis(800)).unwrap();
        let _ = app.wait();
        assert!(closed.background);
        assert!(closed.forced >= 2, "{closed:?}");
        assert!(super::running(&spec).is_empty());
        assert!(super::find(&[child.to_string()]).is_empty(), "the child was ended too");
    }

    #[cfg(unix)]
    #[test]
    fn finds_and_closes_a_process() {
        // A copy with its own name, so no other `sleep` of this user is touched.
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("acswi-test-sleeper");
        std::fs::copy(crate::paths::which("sleep").unwrap(), &exe).unwrap();
        let mut child = std::process::Command::new(&exe).arg("30").spawn().unwrap();
        let spec = vec!["acswi-test-sleeper".to_string()];
        assert!(super::find(&spec).iter().any(|p| p.pid == child.id()));
        // `sleep` exits on SIGTERM, so nothing has to be force-closed.
        std::thread::spawn(move || child.wait());
        assert_eq!(super::close(&spec, std::time::Duration::from_secs(3)).unwrap().forced, 0);
    }
}
