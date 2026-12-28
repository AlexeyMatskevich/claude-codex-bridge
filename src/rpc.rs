use crate::{command, computer::Computer, Config, Control};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, VecDeque},
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Stdio},
    sync::mpsc::{sync_channel, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

pub fn info() -> Value {
    json!({"name":env!("CARGO_PKG_NAME"),"version":env!("CARGO_PKG_VERSION")})
}

pub struct Rpc<'a> {
    control: Option<&'a Control<'a>>,
    discovery_deadline: Instant,
    child: Child,
    input: Option<ChildStdin>,
    lines: Receiver<String>,
    seq: u64,
    early: VecDeque<Value>,
}

impl Drop for Rpc<'_> {
    fn drop(&mut self) {
        self.input.take();
        for _ in 0..40 {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl<'a> Rpc<'a> {
    pub fn start(
        config: &Config,
        cwd: &Path,
        experimental: bool,
        control: Option<&'a Control<'a>>,
    ) -> Result<Self> {
        let mut child = command(&config.codex)
            .args(["app-server", "--stdio", "--disable", "apps"])
            .current_dir(cwd)
            .stdout(Stdio::piped())
            .spawn()
            .context("Cannot start Codex. Check --codex and PATH")?;
        let input = child.stdin.take();
        let output = child.stdout.take().context("Missing Codex stdout")?;
        let (sender, lines) = sync_channel(32);
        thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut rpc = Self {
            control,
            discovery_deadline: Instant::now() + Duration::from_secs(30),
            child,
            input,
            lines,
            seq: 0,
            early: VecDeque::new(),
        };
        rpc.call("initialize",json!({"clientInfo":info(),"capabilities":{"experimentalApi":config.projects||experimental}}))?;
        rpc.send(&json!({"method":"initialized","params":{}}))?;
        Ok(rpc)
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let out = self.input.as_mut().context("Codex is closed")?;
        let mut bytes = serde_json::to_vec(message)?;
        bytes.push(b'\n');
        out.write_all(&bytes)?;
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<Value>> {
        let line = match self.lines.recv_timeout(Duration::from_millis(180)) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(_) => bail!("Codex disconnected. Check your CLI and login."),
        };
        let msg: Value = serde_json::from_str(&line).context("Invalid Codex response")?;
        if let (Some(id), Some(method)) = (msg.get("id"), msg["method"].as_str()) {
            if method == "item/tool/call" {
                return Ok(Some(msg));
            }
            // Other interactive grants require a human client.
            let reply = match method {
                "item/permissions/requestApproval" => {
                    json!({"id":id,"result":{"permissions":{},"scope":"turn"}})
                }
                "item/fileChange/requestApproval" | "item/commandExecution/requestApproval" => {
                    json!({"id":id,"result":{"decision":"decline"}})
                }
                _ => {
                    json!({"id":id,"error":{"code":-32601,"message":"Interactive request unavailable"}})
                }
            };
            self.send(&reply)?;
            return Ok(None);
        }
        Ok(Some(msg))
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        self.send(&json!({"id":self.seq,"method":method,"params":params}))?;
        // Only a synchronous MCP catalog/list request has a response budget.
        // Workers remain cancellable even before a turn ID is available.
        loop {
            if let Some(ctl) = self.control {
                ctl.check(method)?;
            } else if Instant::now() >= self.discovery_deadline {
                bail!("Codex discovery timed out.");
            }
            let Some(mut msg) = self.receive()? else {
                continue;
            };
            if msg["method"] == "item/tool/call" {
                if method == "turn/start" && self.early.len() < 64 {
                    self.early.push_back(msg);
                } else {
                    self.unavailable(&msg)?;
                }
                continue;
            }
            if msg["id"] == self.seq {
                if let Some(error) = msg.get("error") {
                    let hint = if method.starts_with("project/") {
                        " Check project support or configure --no-projects."
                    } else {
                        ""
                    };
                    bail!(
                        "{method}: {}{hint}",
                        error["message"].as_str().unwrap_or("Codex request failed")
                    )
                }
                return Ok(msg["result"].take());
            }
            if matches!(method, "turn/start" | "review/start")
                && matches!(
                    msg["method"].as_str(),
                    Some("turn/completed" | "item/completed" | "thread/tokenUsage/updated")
                )
            {
                self.early.push_back(msg);
            }
        }
    }

    pub fn list(&mut self, method: &str, mut params: Value, count: usize) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        params["limit"] = json!(100);
        loop {
            let mut page = self.call(method, params.clone())?;
            let data = page["data"]
                .as_array_mut()
                .context("Expected a list from Codex")?;
            items.append(data);
            if items.len() >= count || !page["nextCursor"].is_string() {
                break;
            }
            ensure!(
                page["nextCursor"] != params["cursor"],
                "Codex returned a repeated cursor"
            );
            params["cursor"] = page["nextCursor"].take();
        }
        Ok(items)
    }

    fn unavailable(&mut self, msg: &Value) -> Result<()> {
        self.send(&json!({"id":msg["id"],"result":{"success":false,"contentItems":[{"type":"inputText","text":"Tool unavailable for this turn."}]}}))
    }

    pub fn turn(
        &mut self,
        review: bool,
        params: Value,
        ctl: &Control,
        mut computer: Option<Computer<'_>>,
    ) -> Result<Value> {
        ctl.check("starting_turn")?;
        let thread_id = params["threadId"].clone();
        self.early.clear();
        let response = self.call(if review { "review/start" } else { "turn/start" }, params)?;
        let turn_id = response["turn"]["id"].as_str().context("Missing turn ID")?;
        ctl.record(&json!({"turn_id":turn_id}))?;
        let mut answer = None;
        let mut usage = Value::Null;
        let mut files = BTreeSet::new();
        let mut activity = String::from("in_progress");
        let mut check = Instant::now();
        loop {
            if Instant::now() >= check {
                if let Err(error) = ctl.check(&activity) {
                    self.seq += 1;
                    let _=self.send(&json!({"method":"turn/interrupt","id":self.seq,"params":{"threadId":thread_id,"turnId":turn_id}}));
                    let deadline = Instant::now() + Duration::from_secs(4);
                    while Instant::now() < deadline {
                        match self.receive() {
                            Ok(Some(m))
                                if m["method"] == "turn/completed"
                                    && m["params"]["turn"]["id"] == turn_id =>
                            {
                                break
                            }
                            Err(_) => break,
                            _ => {}
                        }
                    }
                    return Err(error);
                }
                check = Instant::now() + Duration::from_millis(200);
            }
            let msg = match self.early.pop_front() {
                Some(msg) => msg,
                None => match self.receive()? {
                    Some(msg) => msg,
                    None => continue,
                },
            };
            let p = &msg["params"];
            if msg["method"] == "item/tool/call" {
                if let Some(ui) = computer.as_mut().filter(|_| {
                    !msg["id"].is_null()
                        && p["threadId"] == thread_id
                        && p["turnId"] == turn_id
                        && p["namespace"].is_null()
                        && p["tool"] == "computer"
                }) {
                    let result = match ui.call(p, ctl) {
                        Ok(result) => result,
                        Err(error) => {
                            self.seq += 1;
                            let _ = self.send(&json!({"id":self.seq,"method":"turn/interrupt","params":{"threadId":thread_id,"turnId":turn_id}}));
                            return Err(error);
                        }
                    };
                    self.send(&json!({"id":msg["id"],"result":result}))?;
                } else {
                    self.unavailable(&msg)?;
                }
                continue;
            }
            if p["threadId"] != thread_id
                || p["turnId"].as_str().or_else(|| p["turn"]["id"].as_str()) != Some(turn_id)
            {
                continue;
            }
            let mut consume = |item: &Value| match item["type"].as_str() {
                Some("agentMessage")
                    if !review && (item["phase"].is_null() || item["phase"] == "final_answer") =>
                {
                    answer = item["text"].as_str().map(str::to_owned)
                }
                Some("exitedReviewMode") if review => {
                    answer = item["review"].as_str().map(str::to_owned)
                }
                Some("fileChange") if item["status"] == "completed" => {
                    for change in item["changes"].as_array().into_iter().flatten() {
                        if files.len() < 100 {
                            if let Some(path) = change["path"].as_str() {
                                files.insert(path.to_owned());
                            }
                        }
                    }
                }
                _ => {}
            };
            match msg["method"].as_str() {
                Some("item/started") => {
                    activity = p["item"]["type"]
                        .as_str()
                        .unwrap_or("in_progress")
                        .to_owned()
                }
                Some("item/completed") => consume(&p["item"]),
                Some("thread/tokenUsage/updated") => usage = p["tokenUsage"]["last"].clone(),
                Some("turn/completed") => {
                    let turn = &p["turn"];
                    ensure!(
                        turn["status"] == "completed",
                        "{}",
                        turn["error"]["message"]
                            .as_str()
                            .unwrap_or("Codex turn interrupted or failed")
                    );
                    for item in turn["items"].as_array().into_iter().flatten() {
                        consume(item)
                    }
                    let text = answer.filter(|a| !a.is_empty()).context(
                        "Codex returned no final answer. Inspect the session before retrying.",
                    )?;
                    let mut output = json!({"answer":text,"patch_files":files});
                    if !usage.is_null() {
                        output["usage"] = usage
                    }
                    if let Some(ui) = &computer {
                        ui.finish(&mut output)?;
                    }
                    return Ok(output);
                }
                _ => {}
            }
        }
    }
}
