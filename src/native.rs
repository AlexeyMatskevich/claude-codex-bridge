//! One consent-gated AT-SPI helper, one window and one job.
use crate::Control;
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    io::{BufRead, BufReader, Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{sync_channel, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

// Read a trusted package wrapper as data. Never evaluate shell syntax.
pub fn packaged(launcher: &Path) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    let prefix = launcher
        .parent()
        .and_then(Path::parent)
        .context("Missing package root")?;
    let helper = prefix.join("libexec/atspi").canonicalize()?;
    ensure!(
        helper.is_file() && launcher.metadata()?.len() <= 16384,
        "Unexpected desktop package"
    );
    let wrapper = std::fs::read_to_string(launcher)?;
    let dialog = wrapper
        .split_ascii_whitespace()
        .map(|token| Path::new(token.trim_matches('"')))
        .find(|path| path.is_absolute() && path.ends_with("bin/zenity") && path.is_file())
        .context("No dialog helper in this desktop package. Configure --atspi and --zenity.")?;
    Ok((helper, dialog.canonicalize()?))
}

const MAX_FRAME: u64 = 4 * 1024 * 1024;
const MAX_VIEW: usize = 48 * 1024;

#[derive(Deserialize, PartialEq)]
struct Window {
    id: u64,
    app: String,
    trusted_app: Option<String>,
}

pub struct Native {
    child: Child,
    responses: Receiver<Vec<u8>>,
    seq: u64,
    ready: bool,
    window: Option<Window>,
    targets: HashMap<String, Vec<&'static str>>,
}

impl Drop for Native {
    fn drop(&mut self) {
        // The helper owns a new process group. Also close any outstanding
        // permission dialog on cancellation, before reaping its group leader.
        let pid = self.child.id() as libc::pid_t;
        if pid > 1 {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
        let _ = self.child.wait();
    }
}

fn matches_app(window: &Value, requested: &str) -> bool {
    let Some(name) = window["app"].as_str() else {
        return false;
    };
    let actual = name.to_lowercase();
    // The helper verifies the process. A title or generic toolkit name
    // cannot establish which application owns the window.
    actual == requested
        || matches!(
            (requested, actual.as_str(), window["trusted_app"].as_str()),
            ("obsidian", "electron", Some("obsidian"))
                | ("chrome", "google chrome", Some("chrome"))
        )
}

fn select_window(windows: &Value, app: &str, title: Option<&str>) -> Result<Window> {
    let windows = windows.as_array().context("Invalid window inventory")?;
    let app = app.to_lowercase();
    let title = title.map(str::to_lowercase);
    let matches: Vec<_> = windows
        .iter()
        .filter(|w| {
            matches_app(w, &app)
                && title.as_ref().is_none_or(|part| {
                    w["title"]
                        .as_str()
                        .is_some_and(|name| name.to_lowercase().contains(part))
                })
        })
        .collect();
    let selected = match matches.as_slice() {
        [] => bail!(
            "No visible window for that application. Check AT-SPI and the exact application name."
        ),
        [single] => *single,
        _ => {
            let mut focused = matches.iter().filter(|w| w["focused"] == true);
            let only = focused
                .next()
                .context("Multiple windows. Focus the intended window first.")?;
            ensure!(focused.next().is_none(), "Ambiguous focused window");
            *only
        }
    };
    let window = Window::deserialize(selected).context("Invalid native window")?;
    ensure!(window.id > 0, "Invalid window ID");
    Ok(window)
}

impl Native {
    pub fn start(
        driver: &Path,
        zenity: &Path,
        app: &str,
        title: Option<&str>,
        ctl: &mut Control<'_>,
    ) -> Result<Self> {
        ensure!(
            driver.is_absolute() && zenity.is_absolute(),
            "Specify absolute native helper and dialog paths"
        );
        ensure!(
            !app.trim().is_empty() && !app.chars().any(char::is_control),
            "Choose an application"
        );
        if let Some(part) = title {
            ensure!(
                !part.trim().is_empty() && !part.chars().any(char::is_control),
                "Choose a valid window title filter"
            );
        }
        ctl.check("computer")?;
        let mut child = Command::new(driver)
            .arg("--zenity")
            .arg(zenity)
            .arg("server")
            .current_dir("/")
            .env_clear()
            .envs(env::vars_os().filter(|(key, _)| {
                matches!(
                    key.to_str(),
                    Some(
                        "HOME"
                            | "PATH"
                            | "LANG"
                            | "LC_ALL"
                            | "DISPLAY"
                            | "WAYLAND_DISPLAY"
                            | "XAUTHORITY"
                            | "XDG_RUNTIME_DIR"
                            | "XDG_DATA_DIRS"
                            | "XDG_SESSION_TYPE"
                            | "DBUS_SESSION_BUS_ADDRESS"
                            | "AT_SPI_BUS_ADDRESS"
                    )
                )
            }))
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Cannot start the native accessibility helper")?;
        let output = child.stdout.take().expect("piped native output");
        let (sender, responses) = sync_channel(1);
        let mut native = Self {
            child,
            responses,
            seq: 0,
            ready: true,
            window: None,
            targets: HashMap::new(),
        };
        thread::spawn(move || {
            let mut reader = BufReader::new(output);
            loop {
                let mut line = Vec::new();
                if reader
                    .by_ref()
                    .take(MAX_FRAME)
                    .read_until(b'\n', &mut line)
                    .is_err()
                    || line.last() != Some(&b'\n')
                    || sender.send(line).is_err()
                {
                    break;
                }
            }
        });
        let mut selector = json!({"requested_app":app});
        if let Some(part) = title {
            selector["requested_title"] = json!(part);
        }
        let inventory = native.request("list_windows", selector, ctl)?;
        native.window = Some(select_window(&inventory, app, title)?);
        Ok(native)
    }

    fn request(&mut self, command: &str, input: Value, ctl: &mut Control<'_>) -> Result<Value> {
        ensure!(self.ready, "Native access closed for this job");
        ctl.check("computer")?;
        self.seq += 1;
        let mut frame =
            serde_json::to_vec(&json!({"id":self.seq,"command":command,"input":input}))?;
        frame.push(b'\n');
        ensure!(frame.len() <= 4096, "Native input too long");
        // Leave the helper unusable on denial, protocol errors or timeout.
        self.ready = false;
        self.child
            .stdin
            .as_mut()
            .context("Missing helper input")?
            .write_all(&frame)?;
        let deadline = Instant::now() + Duration::from_secs(90);
        let line = loop {
            ctl.check("computer")?;
            ensure!(Instant::now() < deadline, "Native access timed out");
            match self.responses.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => break line,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(_) => bail!("Native helper disconnected or reply too large. Check AT-SPI."),
            }
        };
        let mut reply: Value = serde_json::from_slice(&line).context("Invalid native response")?;
        ensure!(reply["id"] == self.seq, "Unexpected native response");
        if reply["ok"] != true {
            match reply["error"].as_str() {
                Some("User denied window access" | "User denied access to window names") => {
                    bail!("Native access denied. Stop this task.")
                }
                Some(
                    "AT-SPI target does not support this action"
                    | "Element changed or disabled. Refresh getAXState()"
                    | "Hidden, stale or protected element",
                ) => {
                    self.ready = true;
                    bail!("Target unavailable or action unsupported. Request a fresh view.")
                }
                _ => bail!("Native access closed. The window may have changed."),
            }
        }
        ensure!(reply.get("output").is_some(), "Missing native result");
        self.ready = true;
        Ok(reply["output"].take())
    }

    pub fn can_refresh(&self) -> bool {
        self.ready
    }

    pub fn act(&mut self, action: &Value, ctl: &mut Control<'_>) -> Result<Value> {
        let targets = std::mem::take(&mut self.targets);
        let id = self.window.as_ref().context("Missing native window")?.id;
        let mut input = json!({"window":{"id":id}});
        let op = action["action"].as_str().context("Missing native action")?;
        match op {
            "view" => {
                let mut state = self.request("get_window_state", input, ctl)?;
                self.ready = false;
                let observed =
                    Window::deserialize(&state["window"]).context("Invalid native window")?;
                ensure!(
                    self.window.as_ref() == Some(&observed) && state["ax_tree_source"] == "at_spi",
                    "Unexpected native window"
                );
                // Don't echo the OS window title. Only the selected window's
                // accessible content is part of the observation.
                if state["ax_tree"]["name"].is_string()
                    && state["ax_tree"]["name"] == state["window"]["title"]
                {
                    state["ax_tree"]["name"] = Value::Null;
                }
                let mut view = View::default();
                view.add(&state["ax_tree"], 0)?;
                self.targets = view.targets;
                self.ready = true;
                Ok(json!({"elements":view.elements,"truncated":view.truncated}))
            }
            "click" | "type" => {
                let element = action["element"]
                    .as_str()
                    .context("Select a viewed element")?;
                ensure!(
                    targets.get(element).is_some_and(|ops| ops.contains(&op)),
                    "Action unavailable. Request a fresh view and use a listed action."
                );
                input["element_id"] = json!(element);
                let command = if op == "type" {
                    let text = action["text"].as_str().context("Missing text")?;
                    ensure!(
                        !text.is_empty() && text.len() <= 2048 && !text.contains('\0'),
                        "Invalid text input"
                    );
                    input["text"] = json!(text);
                    "type_text"
                } else {
                    "click"
                };
                ensure!(
                    self.request(command, input, ctl)?.is_null(),
                    "Unexpected native action result"
                );
                Ok(json!({"ok":true,"view_required":true}))
            }
            _ => bail!("Unsupported native action"),
        }
    }
}

#[derive(Default)]
struct View {
    elements: Vec<Value>,
    targets: HashMap<String, Vec<&'static str>>,
    bytes: usize,
    truncated: bool,
}

impl View {
    fn add(&mut self, node: &Value, depth: usize) -> Result<()> {
        let role = node["role"].as_str().context("Missing native role")?;
        let states = node["states"].as_array().context("Missing native states")?;
        let has = |state: &str| states.iter().any(|s| s == state);
        // The helper already filters sensitive fields by role and attributes.
        if role.to_ascii_lowercase().contains("password") || !has("visible") || !has("showing") {
            return Ok(());
        }
        let mut actions = Vec::new();
        if has("enabled") {
            if node["actions"].as_array().is_some_and(|a| {
                a.iter().filter_map(Value::as_str).any(|s| {
                    matches!(
                        s.to_ascii_lowercase().as_str(),
                        "click" | "press" | "activate" | "toggle" | "dodefault"
                    )
                })
            }) {
                actions.push("click");
            }
            if has("editable") {
                actions.push("type");
            }
        }
        let name = node["name"].as_str().unwrap_or_default();
        let text = node["value"].as_str().unwrap_or_default();
        if !actions.is_empty() || !name.is_empty() || !text.is_empty() {
            let mut item = json!({"role":role,"depth":depth});
            if !name.is_empty() {
                item["name"] = json!(name);
            }
            if !text.is_empty() && text != name {
                item["text"] = json!(text);
            }
            let flags: Vec<_> = ["focused", "selected", "checked", "expanded"]
                .into_iter()
                .filter(|s| has(s))
                .collect();
            if !flags.is_empty() {
                item["states"] = json!(flags);
            }
            if !actions.is_empty() {
                let id = node["id"].as_str().context("Missing native element")?;
                ensure!(
                    id.strip_prefix("atspi:")
                        .is_some_and(|s| s.parse::<u64>().is_ok()),
                    "Invalid native element"
                );
                item["element"] = json!(id);
                item["actions"] = json!(actions);
            }
            self.bytes += serde_json::to_vec(&item)?.len() + 1;
            if self.bytes > MAX_VIEW || self.elements.len() >= 1000 {
                self.truncated = true;
                return Ok(());
            }
            if let Some(id) = item["element"].as_str() {
                ensure!(
                    self.targets.insert(id.to_owned(), actions).is_none(),
                    "Duplicate native element"
                );
            }
            self.elements.push(item);
        }
        if let Some(children) = node["children"].as_array() {
            for child in children {
                if self.truncated {
                    break;
                }
                self.add(child, depth + 1)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_require_verified_identity_and_matching_application() {
        for (app, alias) in [("electron", "obsidian"), ("Google Chrome", "chrome")] {
            let mut windows = json!([{"id":7, "app":app, "title":alias}]);
            assert!(select_window(&windows, app, None).is_ok());
            assert!(select_window(&windows, alias, Some(alias)).is_err());
            windows[0]["trusted_app"] = json!("other");
            assert!(select_window(&windows, alias, None).is_err());
            windows[0]["trusted_app"] = json!(alias);
            let selected = select_window(&windows, &alias.to_uppercase(), None).unwrap();
            assert_eq!(selected.id, 7);
            assert_eq!(selected.app, app);
            assert!(select_window(&windows, alias, Some("other")).is_err());
            windows[0]["app"] = json!("other");
            assert!(select_window(&windows, alias, None).is_err());
        }
    }
}
