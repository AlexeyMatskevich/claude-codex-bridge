mod codex;
mod computer;
mod jobs;
mod mcp;
mod native;
mod prompts;
mod rpc;
mod tools;

use anyhow::{bail, ensure, Context, Result};
use jobs::Jobs;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    cell::Cell,
    env, io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

#[derive(Clone, Serialize, Deserialize)]
struct Config {
    root: PathBuf,
    cwd: PathBuf,
    state: PathBuf,
    codex: PathBuf,
    follow_claude: bool,
    projects: bool,
    write: bool,
    existing: bool,
    atspi: Option<PathBuf>,
    zenity: Option<PathBuf>,
    browser_relay: bool,
}

impl Config {
    fn parse() -> Result<Self> {
        let project = env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from);
        let mut root = project.clone();
        let mut codex = PathBuf::from("codex");
        let (mut write, mut existing, mut projects) = (false, false, true);
        let (mut atspi, mut zenity, mut browser_relay) = (None, None, false);
        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--root" => {
                    root = Some(PathBuf::from(args.next().context("Missing project root")?))
                }
                "--codex" => {
                    codex =
                        PathBuf::from(args.next().context("Missing Codex path")?).canonicalize()?
                }
                "--atspi" => {
                    atspi = Some(
                        PathBuf::from(args.next().context("Missing native helper path")?)
                            .canonicalize()?,
                    )
                }
                "--zenity" => {
                    zenity = Some(
                        PathBuf::from(args.next().context("Missing dialog path")?)
                            .canonicalize()?,
                    )
                }
                "--chatgpt" => {
                    let launcher =
                        PathBuf::from(args.next().context("Missing desktop launcher path")?)
                            .canonicalize()?;
                    let (driver, dialog) = native::packaged(&launcher)?;
                    atspi = Some(driver);
                    zenity = Some(dialog);
                }
                "--browser-relay" => browser_relay = true,
                "--allow-write" => write = true,
                "--include-existing" => existing = true,
                "--no-projects" => projects = false,
                "--version" => {
                    println!("{}", env!("CARGO_PKG_VERSION"));
                    std::process::exit(0)
                }
                "--help" => {
                    println!("claude-codex-bridge [--root DIR] [--codex PATH] [--allow-write] [--include-existing] [--no-projects] [--chatgpt PATH | --atspi PATH --zenity PATH] [--browser-relay]");
                    std::process::exit(0)
                }
                _ => bail!("Unknown option {arg}"),
            }
        }
        ensure!(
            atspi.is_some() == zenity.is_some(),
            "Configure both --atspi and --zenity"
        );
        let root = root
            .context("Supply --root when CLAUDE_PROJECT_DIR is unset")?
            .canonicalize()?;
        ensure!(
            root.is_dir() && root.parent().is_some(),
            "Select a project directory"
        );
        let state = env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/state")))
            .context("No state directory")?
            .join("claude-codex-bridge");
        let follow_claude = project.is_some();
        let cwd = project.unwrap_or_else(|| root.clone()).canonicalize()?;
        Ok(Self {
            root,
            cwd,
            state,
            codex,
            follow_claude,
            projects,
            write,
            existing,
            atspi,
            zenity,
            browser_relay,
        })
    }
    fn directory(&self, args: &Value) -> Result<PathBuf> {
        let dir = match args["cwd"].as_str() {
            Some(p) => self.root.join(p),
            None => self.cwd.clone(),
        }
        .canonicalize()?;
        ensure!(
            dir.is_dir() && dir.starts_with(&self.root),
            "Choose a directory inside the configured project root."
        );
        Ok(dir)
    }
}

// Forward the local Codex login location. Keep the caller's credentials and IPC handles out.
fn command(path: &Path) -> Command {
    let mut cmd = Command::new(path);
    cmd.env_clear().envs(env::vars_os().filter(|(k, _)| {
        let key = k.to_string_lossy();
        key.starts_with("LC_")
            || key.starts_with("XDG_")
            || matches!(
                key.as_ref(),
                "HOME"
                    | "PATH"
                    | "USER"
                    | "LOGNAME"
                    | "SHELL"
                    | "TMPDIR"
                    | "LANG"
                    | "CODEX_HOME"
                    | "SSL_CERT_FILE"
                    | "SSL_CERT_DIR"
                    | "NIX_SSL_CERT_FILE"
                    | "HTTPS_PROXY"
                    | "HTTP_PROXY"
                    | "NO_PROXY"
                    | "DBUS_SESSION_BUS_ADDRESS"
            )
    }));
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

#[derive(Serialize, Deserialize)]
struct Work {
    config: Config,
    id: String,
    kind: String,
    args: Value,
    cwd: PathBuf,
}

fn launch(work: Work) -> Result<()> {
    let lease = Jobs::worker_lease(&work.config, &work.id)?;
    let mut worker = command(&env::current_exe()?);
    if work.config.atspi.is_some() && work.args["app"].is_string() {
        worker.envs(env::vars_os().filter(|(key, _)| {
            matches!(
                key.to_str(),
                Some("DISPLAY" | "WAYLAND_DISPLAY" | "XAUTHORITY" | "AT_SPI_BUS_ADDRESS")
            )
        }));
    }
    // A client may terminate its stdio server or foreground process group on exit.
    // SAFETY: setsid is async-signal-safe and runs only in the child before exec.
    unsafe {
        worker.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = worker.arg("--worker").spawn()?;
    let mut input = child.stdin.take().context("Worker input unavailable")?;
    let result = serde_json::to_writer(&mut input, &work);
    drop(input);
    let Work { config, id, .. } = work;
    thread::spawn(move || {
        let _lease = lease;
        if !child.wait().is_ok_and(|s| s.success()) {
            if let Ok(store) = Jobs::open(&config) {
                let _ = store.finish(
                    &id,
                    "lost",
                    None,
                    Some("Worker exited. Check the session before retrying."),
                );
            }
        }
    });
    Ok(result?)
}

struct Control<'a> {
    jobs: &'a Jobs,
    id: &'a str,
    cancelled: Cell<bool>,
}
impl Control<'_> {
    fn check(&self, activity: &str) -> Result<()> {
        if !self.jobs.tick(self.id, activity)? {
            self.cancelled.set(true);
            bail!("cancelled")
        }
        Ok(())
    }
    fn record(&self, fields: &Value) -> Result<()> {
        self.jobs.record(self.id, fields)
    }
}

fn worker() -> Result<()> {
    let work: Work = serde_json::from_reader(io::stdin().lock())?;
    let _lease = Jobs::worker_lease(&work.config, &work.id)?;
    let jobs = Jobs::open(&work.config)?;
    let control = Control {
        jobs: &jobs,
        id: &work.id,
        cancelled: Cell::new(false),
    };
    let run = || -> Result<Value> {
        ensure!(
            work.config.directory(&work.args)? == work.cwd,
            "Project directory changed"
        );
        control.check("starting")?;
        codex::execute(&work, &control)
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(Ok(output)) => jobs.finish(&work.id, "completed", Some(&output), None),
        Ok(Err(_)) if control.cancelled.get() => jobs.finish(&work.id, "cancelled", None, None),
        Ok(Err(err)) => jobs.finish(&work.id, "failed", None, Some(&format!("{err:#}"))),
        Err(_) => jobs.finish(
            &work.id,
            "failed",
            None,
            Some("Worker error. Inspect the session before retrying."),
        ),
    }
}

fn main() -> Result<()> {
    // Set the process umask before initializing worker threads.
    unsafe {
        libc::umask(0o077);
    }
    if env::args().nth(1).as_deref() == Some("--worker") {
        worker()
    } else {
        mcp::serve(Config::parse()?)
    }
}
