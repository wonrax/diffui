//! Stopping the programs jj-lib runs for a job: `git push`, `git fetch`, and
//! the commit signer.
//!
//! jj-lib starts those itself and waits on them synchronously (`push_refs`,
//! `GitFetch`, `CommitBuilder::write` signing), and hands back no handle to
//! the child. A signer waiting on a prompt nobody sees, or a push stuck on a
//! dead connection, held the actor until it gave up on its own.
//!
//! What jj-lib does let us pick is the program: `git.executable-path` (per
//! call, with a per-call environment) and `signing.backends.*.program` (read
//! when the workspace loads). Both are pointed at this binary, which, started
//! that way ([`run_if_shim`]), runs the real program as its child and watches
//! a file: once the job is cancelled the file appears, and the shim kills the
//! child's whole process tree and exits non-zero. jj-lib sees a program that
//! failed, the job sees its cancel flag raised, and the actor answers
//! `Cancelled`.
//!
//! The alternatives were worse. Killing "the children this process started
//! since the job began" can't tell one actor's `git` from another's (an
//! auto-fetch on the next tab), and Windows records no creating thread. The
//! shim knows exactly one child, owns its handle (no pid reuse race), and works
//! the same wherever the actor runs: on a remote host `diffui-serve` runs the
//! same actor code and is its own shim.
//!
//! The signer's command line and environment are jj-lib's, so the job's place
//! travels in the program path instead: each actor writes small wrapper
//! scripts (`ssh.sh`, `ssh.cmd`) that set it and run the shim.
//!
//! A binary opts in by calling [`run_if_shim`] first thing in `main` and
//! [`enable`] with its own path. Without that (a library user that never
//! called it) nothing is wrapped and a cancel only lands between steps.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use jj_lib::git::GitSubprocessOptions;
use jj_lib::settings::UserSettings;

use crate::repo::{CancelFlag, JobId};

/// The actor's folder: the current job and its cancel file.
const DIR_ENV: &str = "DIFFUI_SHIM_DIR";
/// The program to run, for `git` (whose environment we set per call).
const REAL_ENV: &str = "DIFFUI_SHIM_REAL";
/// A file holding the program to run, for a signer (whose environment we
/// can't set, so the wrapper script names it).
const REAL_FILE_ENV: &str = "DIFFUI_SHIM_REAL_FILE";

/// How often the shim looks for its cancel file, and the actor at its flag.
const POLL: Duration = Duration::from_millis(50);

/// What the shim exits with once it killed its child: a shell's "interrupted".
const CANCELLED_EXIT: i32 = 130;

/// The signing backends jj knows, by their config table.
const SIGNING_BACKENDS: [&str; 3] = ["ssh", "gpg", "gpgsm"];

static EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();

/// Use `executable` (a binary that calls [`run_if_shim`] at start) as the
/// shim. The first call wins.
pub fn enable(executable: PathBuf) {
    let _ = EXECUTABLE.set(executable);
}

/// Be the shim, when this process was started as one: run the real program,
/// kill it if the job is cancelled, and return the exit code. `None` when it
/// wasn't started as one. Call it before anything else in `main`, ahead of
/// the askpass helper too: git's environment carries askpass variables, and
/// it reaches the shim before it reaches git.
pub fn run_if_shim() -> Option<i32> {
    let dir = std::env::var_os(DIR_ENV)?;
    let real = match std::env::var_os(REAL_ENV) {
        Some(real) => real,
        None => {
            let Some(file) = std::env::var_os(REAL_FILE_ENV) else {
                eprintln!("diffui: started as a shim without a program to run");
                return Some(2);
            };
            match std::fs::read(&file) {
                Ok(bytes) => OsString::from(String::from_utf8_lossy(&bytes).into_owned()),
                Err(error) => {
                    eprintln!("diffui: can't read {}: {error}", Path::new(&file).display());
                    return Some(2);
                }
            }
        }
    };
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    Some(shim(Path::new(&dir), &real, &args))
}

fn shim(dir: &Path, real: &OsString, args: &[OsString]) -> i32 {
    let job = std::fs::read_to_string(dir.join("current")).unwrap_or_default();
    let cancel = cancel_file(dir, job.trim());
    // Cancelled before jj-lib got this far: don't start it at all.
    if cancel.exists() {
        eprintln!("cancelled by diffui");
        return CANCELLED_EXIT;
    }
    let mut command = Command::new(real);
    command
        .args(args)
        .env_remove(DIR_ENV)
        .env_remove(REAL_ENV)
        .env_remove(REAL_FILE_ENV);
    hide_console(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "diffui: failed to run {}: {error}",
                Path::new(real).display()
            );
            return 127;
        }
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return exit_code(status),
            Ok(None) => {}
            Err(error) => {
                eprintln!(
                    "diffui: lost track of {}: {error}",
                    Path::new(real).display()
                );
                return 1;
            }
        }
        if cancel.exists() {
            kill_tree(&mut child);
            eprintln!("cancelled by diffui");
            return CANCELLED_EXIT;
        }
        std::thread::sleep(POLL);
    }
}

fn cancel_file(dir: &Path, job: &str) -> PathBuf {
    dir.join(format!("cancel-{job}"))
}

fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

/// Started from a GUI process, a console program gets a console window of its
/// own unless told not to.
fn hide_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

/// Kill `child` and everything under it: `git push` runs `ssh` (or
/// `git-remote-https`), and a signer can start a helper of its own.
fn kill_tree(child: &mut std::process::Child) {
    let pid = child.id();
    #[cfg(windows)]
    {
        let mut taskkill = Command::new("taskkill");
        taskkill
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        hide_console(&mut taskkill);
        let _ = taskkill.status();
    }
    #[cfg(unix)]
    {
        // Read the tree before killing anything: a dead parent's children are
        // handed to init and can't be found by their parent any more.
        let descendants = descendants(pid);
        if !descendants.is_empty() {
            let _ = Command::new("kill")
                .arg("-KILL")
                .args(descendants.iter().map(u32::to_string))
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Every process below `root`, from `ps` (on Linux and macOS alike).
#[cfg(unix)]
fn descendants(root: u32) -> Vec<u32> {
    let Ok(output) = Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .output()
    else {
        return Vec::new();
    };
    let pairs: Vec<(u32, u32)> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
        })
        .collect();
    let mut found = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for &(pid, ppid) in &pairs {
            if ppid == parent && !found.contains(&pid) {
                found.push(pid);
                frontier.push(pid);
            }
        }
    }
    found
}

/// One actor's side of the shim: its folder, the wrappers for its signers, and
/// the switch a cancel flips.
#[derive(Debug)]
pub(crate) struct JobShim {
    executable: PathBuf,
    dir: PathBuf,
}

impl JobShim {
    /// A shim for one actor, or `None` when no binary enabled one (or its
    /// folder can't be made: then a cancel waits for the program as before).
    pub fn new() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let executable = EXECUTABLE.get()?.clone();
        let dir = std::env::temp_dir().join(format!(
            "diffui-shim-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        if let Err(error) = std::fs::create_dir_all(&dir) {
            tracing::warn!(%error, dir = %dir.display(), "no shim folder; a cancel can't stop git or the signer");
            return None;
        }
        Some(Self { executable, dir })
    }

    /// `settings` with each signing program replaced by a wrapper that runs it
    /// under the shim. jj-lib reads the program once, when the workspace is
    /// loaded, so this has to be the settings it is loaded with.
    pub fn wrap_signing(&self, settings: &UserSettings) -> UserSettings {
        let mut layer =
            jj_lib::config::ConfigLayer::empty(jj_lib::config::ConfigSource::CommandArg);
        for backend in SIGNING_BACKENDS {
            let key = format!("signing.backends.{backend}.program");
            let Ok(real) = settings.get_string(["signing", "backends", backend, "program"]) else {
                continue;
            };
            match self.write_wrapper(backend, &real) {
                Ok(wrapper) => {
                    if let Err(error) = layer.set_value(
                        ["signing", "backends", backend, "program"],
                        wrapper.to_string_lossy().into_owned(),
                    ) {
                        tracing::warn!(%error, "failed to point {key} at the shim");
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to write the {backend} signer's wrapper; a cancel can't stop it");
                }
            }
        }
        let mut config = settings.config().clone();
        config.add_layer(layer);
        match settings.with_new_config(config) {
            Ok(wrapped) => wrapped,
            Err(error) => {
                tracing::warn!(%error, "failed to wrap the signing programs");
                settings.clone()
            }
        }
    }

    /// Run git under the shim, with the program `options` named.
    pub fn wrap_git(&self, options: &mut GitSubprocessOptions) {
        let real = std::mem::replace(&mut options.executable_path, self.executable.clone());
        options
            .environment
            .insert(DIR_ENV.into(), self.dir.clone().into_os_string());
        options
            .environment
            .insert(REAL_ENV.into(), real.into_os_string());
    }

    /// Make `job` the one this actor's shims answer to, until the returned
    /// guard drops. A raised `flag` reaches them within [`POLL`].
    pub fn arm(&self, job: JobId, flag: &CancelFlag) -> Armed {
        if let Err(error) = std::fs::write(self.dir.join("current"), job.0.to_string()) {
            tracing::warn!(%error, "failed to arm the shim; a cancel can't stop git or the signer");
        }
        let cancel = cancel_file(&self.dir, &job.0.to_string());
        let stop = CancelFlag::default();
        let (flag, stopped, file) = (flag.clone(), stop.clone(), cancel.clone());
        let watcher = std::thread::Builder::new()
            .name("diffui-job-shim".to_owned())
            .spawn(move || {
                while !stopped.is_cancelled() {
                    if flag.is_cancelled() {
                        if let Err(error) = std::fs::write(&file, b"") {
                            tracing::warn!(%error, "failed to signal the shim");
                        }
                        return;
                    }
                    std::thread::park_timeout(POLL);
                }
            })
            .map_err(|error| tracing::warn!(%error, "failed to start the shim's watcher"))
            .ok();
        Armed {
            stop,
            watcher,
            cancel,
        }
    }

    fn write_wrapper(&self, backend: &str, real: &str) -> std::io::Result<PathBuf> {
        let real_file = self.dir.join(format!("{backend}.real"));
        std::fs::write(&real_file, real)?;
        let dir = self.dir.display();
        let exe = self.executable.display();
        let real_file = real_file.display();
        #[cfg(windows)]
        {
            // jj-lib's `Command::new` runs a `.cmd` through cmd.exe, quoting
            // each argument for it; `%*` hands them on as they came.
            let path = self.dir.join(format!("{backend}.cmd"));
            let script = format!(
                "@echo off\r\nset \"{DIR_ENV}={dir}\"\r\nset \"{REAL_FILE_ENV}={real_file}\"\r\n\"{exe}\" %*\r\nexit /b %ERRORLEVEL%\r\n"
            );
            std::fs::write(&path, script)?;
            Ok(path)
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let quote = |value: String| format!("'{}'", value.replace('\'', r"'\''"));
            let path = self.dir.join(format!("{backend}.sh"));
            let script = format!(
                "#!/bin/sh\n{DIR_ENV}={} {REAL_FILE_ENV}={} exec {} \"$@\"\n",
                quote(dir.to_string()),
                quote(real_file.to_string()),
                quote(exe.to_string()),
            );
            std::fs::write(&path, script)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
            Ok(path)
        }
    }
}

impl Drop for JobShim {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A job's hold on its actor's shim: while it lives, a cancel of the job kills
/// whatever the shim is running for it.
#[derive(Debug)]
pub(crate) struct Armed {
    stop: CancelFlag,
    watcher: Option<std::thread::JoinHandle<()>>,
    cancel: PathBuf,
}

impl Drop for Armed {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(watcher) = self.watcher.take() {
            watcher.thread().unpark();
            let _ = watcher.join();
        }
        let _ = std::fs::remove_file(&self.cancel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shim_started_after_the_cancel_runs_nothing() {
        let dir = std::env::temp_dir().join(format!("diffui-shim-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("current"), "7").unwrap();
        std::fs::write(cancel_file(&dir, "7"), "").unwrap();
        let code = shim(&dir, &OsString::from("diffui-no-such-program"), &[]);
        assert_eq!(code, CANCELLED_EXIT);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
