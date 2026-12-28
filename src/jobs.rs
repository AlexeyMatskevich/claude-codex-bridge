use crate::Config;
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const RETENTION_MS: i64 = 7 * 86_400_000;

// A paused worker (for example during system suspend) still owns its file lock.
// The OS releases the lock even if the worker is killed after Claude disconnects.
pub struct WorkerLease {
    _file: File,
    path: PathBuf,
}

impl Drop for WorkerLease {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

const COLUMNS: &str = "id AS job_id, kind, access, cwd, external, project_id, project_name,
    session AS session_id, turn AS turn_id, model, effort, activity,
    strftime('%Y-%m-%dT%H:%M:%fZ', created / 1000.0, 'unixepoch') AS started,
    CASE WHEN status='running' AND output IS NOT NULL AND json_type(output,'$.browser')='text'
         THEN 'awaiting_browser'
         WHEN status='running' AND kind='first_use' AND output IS NOT NULL
         THEN 'awaiting_observation' ELSE status END AS status";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn digest(value: &Value) -> String {
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}

fn summary(row: &Row<'_>) -> rusqlite::Result<Value> {
    let mut result = json!({});
    for field in [
        "job_id",
        "status",
        "kind",
        "access",
        "project_id",
        "project_name",
        "session_id",
        "turn_id",
        "model",
        "effort",
        "started",
        "activity",
    ] {
        if let Some(value) = row.get::<_, Option<String>>(field)? {
            result[field] = Value::String(value);
        }
    }
    if let Some(session) = result["session_id"].as_str() {
        let mut link = String::from("codex://threads/");
        for byte in session.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                link.push(byte as char);
            } else {
                link.push_str(&format!("%{byte:02X}"));
            }
        }
        result["desktop"] = Value::String(link);
    }
    Ok(result)
}

pub struct Jobs {
    config: Config,
    db: Connection,
}

impl Jobs {
    pub fn open(config: &Config) -> Result<Self> {
        let mut dir = DirBuilder::new();
        let mut file = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            dir.mode(0o700);
            file.mode(0o600);
        }
        dir.recursive(true).create(&config.state)?;
        let path = config.state.join("jobs.sqlite");
        file.create(true).append(true).open(&path)?;
        let db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY, cwd TEXT NOT NULL, kind TEXT NOT NULL, access TEXT NOT NULL,
                session TEXT, turn TEXT, model TEXT, effort TEXT, status TEXT NOT NULL,
                created INTEGER NOT NULL, updated INTEGER NOT NULL, retry TEXT UNIQUE, fingerprint TEXT,
                activity TEXT, output TEXT, error TEXT, external INTEGER NOT NULL, project_id TEXT, project_name TEXT
             );
             CREATE UNIQUE INDEX IF NOT EXISTS busy_thread ON jobs(session)
                WHERE status IN ('running','cancelling');
             CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, cwd TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS mcp_tasks (job TEXT PRIMARY KEY);
             CREATE TRIGGER IF NOT EXISTS clear_task AFTER DELETE ON jobs BEGIN
                 DELETE FROM mcp_tasks WHERE job=OLD.id;
             END;
             CREATE TABLE IF NOT EXISTS observations (job TEXT PRIMARY KEY, payload TEXT NOT NULL);
             CREATE TRIGGER IF NOT EXISTS clear_observation AFTER UPDATE OF status ON jobs
                WHEN NEW.status != 'running' BEGIN
                    DELETE FROM observations WHERE job=NEW.id;
                END;",
        )?;
        let jobs = Self {
            config: config.clone(),
            db,
        };
        jobs.sweep()?;
        Ok(jobs)
    }

    fn lease_path(config: &Config, id: &str) -> Result<PathBuf> {
        Ok(config.state.join(format!("{}.lock", Uuid::parse_str(id)?)))
    }

    pub fn worker_lease(config: &Config, id: &str) -> Result<WorkerLease> {
        let path = Self::lease_path(config, id)?;
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        // The launcher and worker may both hold this lock. Only the sweeper
        // needs exclusive ownership to confirm that neither is still running.
        file.try_lock_shared()?;
        Ok(WorkerLease { _file: file, path })
    }

    fn sweep(&self) -> Result<()> {
        let now = now_ms();
        // The grace period covers startup and workers from older versions.
        // A stale heartbeat alone never expires a live worker.
        let stale = now - 120_000;
        let mut stmt = self.db.prepare(
            "SELECT id FROM jobs WHERE status IN ('running','cancelling') AND updated < ?",
        )?;
        let ids = stmt
            .query_map([stale], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            let path = Self::lease_path(&self.config, &id)?;
            let _lease = match File::options().write(true).open(&path) {
                Ok(file) => {
                    if file.try_lock().is_err() {
                        continue;
                    }
                    Some(WorkerLease { _file: file, path })
                }
                Err(err) if err.kind() == ErrorKind::NotFound => None,
                Err(err) => return Err(err.into()),
            };
            self.db.execute(
                "UPDATE jobs SET status='lost', output=NULL, activity=NULL, updated=?,
                 error='Worker exited. Inspect the session before retrying.'
                 WHERE id=? AND status IN ('running','cancelling') AND updated < ?",
                params![now, id, stale],
            )?;
        }
        self.db.execute(
            "DELETE FROM jobs WHERE status NOT IN ('running','cancelling') AND updated < ?",
            [now - RETENTION_MS],
        )?;
        Ok(())
    }

    // Scope every client-supplied ID before returning a result or changing a job.
    fn get(&self, id: &str) -> Result<Value> {
        let sql = format!(
            "SELECT {COLUMNS}, output, error, created, updated,
            strftime('%Y-%m-%dT%H:%M:%fZ', updated / 1000.0, 'unixepoch') AS modified
            FROM jobs WHERE id=?"
        );
        let mut stmt = self.db.prepare_cached(&sql)?;
        let mut rows = stmt.query([id])?;
        let unavailable = "Job unavailable. Check sessions in the correct project.";
        let row = rows.next()?.context(unavailable)?;
        let cwd: String = row.get("cwd")?;
        let external: bool = row.get("external")?;
        ensure!(
            Path::new(&cwd).starts_with(&self.config.root) && (!external || self.config.existing),
            "{unavailable}"
        );
        let mut result = summary(row)?;
        let created: i64 = row.get("created")?;
        let updated: i64 = row.get("updated")?;
        result["updated"] = json!(row.get::<_, String>("modified")?);
        let active = matches!(
            result["status"].as_str(),
            Some("running" | "cancelling" | "awaiting_observation" | "awaiting_browser")
        );
        let end = if active { now_ms() } else { updated };
        result["elapsed_ms"] = json!((end - created).max(0));
        if result["status"] == "running" {
            result["time_hint"] = json!(crate::tools::time_hint(result["effort"].as_str()));
        }
        ensure!(
            result["status"] != "awaiting_browser" || self.config.browser_relay,
            "This job requires a browser relay."
        );
        if let Some(output) = row.get::<_, Option<String>>("output")? {
            let output: Value = serde_json::from_str(&output)?;
            for (k, v) in output.as_object().context("Invalid job output")? {
                if result.get(k).is_none() {
                    result[k.as_str()] = v.clone();
                }
            }
        }
        if let Some(error) = row.get::<_, Option<String>>("error")? {
            result["error"] = Value::String(error);
        }
        Ok(result)
    }

    pub fn reserve(
        &self,
        cwd: &Path,
        kind: &str,
        args: &Value,
        task: bool,
    ) -> Result<(String, bool)> {
        ensure!(
            cwd.starts_with(&self.config.root),
            "Directory outside project root."
        );
        let folder = cwd.to_str().context("Expected UTF-8 directory")?;
        let session = args["session_id"].as_str();
        let access = args["access"].as_str().unwrap_or("read-only");
        ensure!(
            access == "read-only"
                || (kind == "delegate" && self.config.write && access == "workspace-write"),
            "Access not enabled for this task."
        );
        // Preserve the original retry key and canonical sorted-parameter representation.
        let retry = args["request_id"]
            .as_str()
            .map(|key| digest(&json!([folder, key])));
        let fingerprint = retry.as_ref().map(|_| {
            let mut entries: Vec<_> = args
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| {
                    !matches!(k.as_str(), "session_id" | "request_id" | "wait_seconds")
                })
                .collect();
            entries.sort_by_key(|(key, _)| *key);
            digest(&json!([kind, session, entries]))
        });
        self.sweep()?;
        // Serialize admission across independent clients and workers sharing this database.
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        if let Some(key) = &retry {
            let prior: Option<(String, Option<String>, bool)> = tx
                .query_row(
                    "SELECT id,fingerprint,external FROM jobs WHERE retry=?",
                    [key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let Some((id, saved, external)) = prior {
                ensure!(
                    !external || self.config.existing,
                    "External session access is disabled."
                );
                ensure!(
                    saved == fingerprint,
                    "request_id already used with different arguments."
                );
                if task {
                    tx.execute("INSERT OR IGNORE INTO mcp_tasks(job) VALUES (?)", [&id])?;
                }
                tx.commit()?;
                return Ok((id, false));
            }
        }
        let external = if let Some(sid) = session {
            let known: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND cwd=?)",
                params![sid, folder],
                |r| r.get(0),
            )?;
            ensure!(
                known || self.config.existing,
                "Unknown session for this directory. Check sessions or enable --include-existing."
            );
            let busy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE session=? AND status IN ('running','cancelling'))",
                [sid], |r| r.get(0),
            )?;
            ensure!(!busy, "This session is busy. Wait for the current job.");
            !known
        } else {
            false
        };
        {
            let mut stmt =
                tx.prepare("SELECT cwd,access FROM jobs WHERE status IN ('running','cancelling')")?;
            let mut rows = stmt.query([])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                count += 1;
                ensure!(count < 4, "Four jobs already running. Wait for a result.");
                let dir: String = row.get(0)?;
                let other = Path::new(&dir);
                let writing =
                    access == "workspace-write" || row.get::<_, String>(1)? == "workspace-write";
                ensure!(
                    !writing || !(other.starts_with(cwd) || cwd.starts_with(other)),
                    "A writer needs exclusive access. Wait for overlapping project jobs."
                );
            }
        }
        let id = Uuid::new_v4().to_string();
        let now = now_ms();
        tx.execute(
            "INSERT INTO jobs (id,cwd,kind,access,session,status,created,updated,retry,fingerprint,external,effort)
             VALUES (?,?,?,?,?,'running',?,?,?,?,?,?)",
            params![id, folder, kind, access, session, now, now, retry, fingerprint, external, args["effort"].as_str()],
        )?;
        if task {
            tx.execute("INSERT INTO mcp_tasks(job) VALUES (?)", [&id])?;
        }
        tx.commit()?;
        Ok((id, true))
    }

    pub fn record(&self, id: &str, details: &Value) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let sid = details["session_id"].as_str();
        if let Some(session) = sid {
            // Resuming another client's thread must never register it as a bridge-created thread.
            tx.execute(
                "INSERT OR IGNORE INTO sessions(id,cwd)
                 SELECT ?,cwd FROM jobs WHERE id=? AND session IS NULL AND external=0
                 AND kind!='first_use' AND status IN ('running','cancelling')",
                params![session, id],
            )?;
        }
        tx.execute(
            "UPDATE jobs SET session=COALESCE(session,?),turn=COALESCE(?,turn),
             model=COALESCE(?,model),effort=COALESCE(?,effort),project_id=COALESCE(?,project_id),
             project_name=COALESCE(?,project_name),updated=?
             WHERE id=? AND status IN ('running','cancelling')",
            params![
                sid,
                details["turn_id"].as_str(),
                details["model"].as_str(),
                details["effort"].as_str(),
                details["project_id"].as_str(),
                details["project_name"].as_str(),
                now_ms(),
                id
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish(
        &self,
        id: &str,
        status: &str,
        output: Option<&Value>,
        error: Option<&str>,
    ) -> Result<()> {
        let error = error.map(|e| e.chars().take(1500).collect::<String>());
        self.db.execute(
            "UPDATE jobs SET updated=?,status=?,output=?,error=?,activity=NULL
             WHERE id=? AND status IN ('running','cancelling')",
            params![now_ms(), status, output.map(Value::to_string), error, id],
        )?;
        Ok(())
    }

    pub fn tick(&self, id: &str, activity: &str) -> Result<bool> {
        let now = now_ms();
        let current: Option<(String, i64, Option<String>)> = self
            .db
            .query_row(
                "SELECT status,updated,activity FROM jobs WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((status, updated, prior)) = current else {
            return Ok(false);
        };
        if status != "running" {
            return Ok(false);
        }
        if now - updated < 30_000 && prior.as_deref() == Some(activity) {
            return Ok(true);
        }
        Ok(self.db.execute(
            "UPDATE jobs SET updated=?,activity=? WHERE id=? AND status='running'",
            params![now, activity, id],
        )? == 1)
    }

    pub fn result(
        &self,
        id: &str,
        args: &Value,
        seconds: u64,
        abort: &AtomicBool,
    ) -> Result<Value> {
        let end = Instant::now() + Duration::from_secs(seconds);
        let mut result = loop {
            ensure!(!abort.load(Ordering::Relaxed), "Wait cancelled.");
            let job = self.get(id)?;
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero()
                || !matches!(job["status"].as_str(), Some("running" | "cancelling"))
            {
                break job;
            }
            thread::sleep(remaining.min(Duration::from_millis(250)));
        };
        if result["status"] == "awaiting_browser" {
            let fields = result.as_object_mut().context("Invalid pending action")?;
            fields.remove("action");
            if fields.get("claimed") == Some(&Value::Bool(true)) {
                fields.remove("step_id");
            }
        }
        if let Some(answer) = result["answer"].as_str() {
            let offset = args["offset"].as_u64().unwrap_or(0) as usize;
            let size = args["max_chars"].as_u64().unwrap_or(12000) as usize;
            let mut chars = answer.chars().skip(offset);
            let page: String = chars.by_ref().take(size).collect();
            if chars.next().is_some() {
                result["next_offset"] = json!(offset + size);
            }
            result["answer"] = Value::String(page);
        }
        Ok(result)
    }

    pub fn task(&self, id: &str) -> Result<Value> {
        let known: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM mcp_tasks WHERE job=?)",
            [id],
            |r| r.get(0),
        )?;
        ensure!(known, "Unknown task.");
        // Reuse the ordinary project, external-thread and answer pagination checks.
        self.result(id, &Value::Null, 0, &AtomicBool::new(false))
    }

    pub fn list(&self, cwd: &Path, args: &Value) -> Result<Value> {
        ensure!(
            cwd.starts_with(&self.config.root),
            "Directory outside project root."
        );
        let offset = args["offset"].as_i64().unwrap_or(0);
        let limit = args["limit"].as_i64().unwrap_or(15);
        let folder = cwd.to_str().context("Expected UTF-8 directory")?;
        let threads = args["source"] == "threads";
        let sql = if threads {
            "SELECT id AS session_id FROM sessions WHERE cwd=?1 ORDER BY rowid DESC LIMIT ?3 OFFSET ?4".to_owned()
        } else {
            format!("SELECT {COLUMNS} FROM jobs WHERE cwd=?1 AND external<=?2 ORDER BY created DESC,rowid DESC LIMIT ?3 OFFSET ?4")
        };
        let mut stmt = self.db.prepare(&sql)?;
        let mut rows = stmt.query(params![folder, self.config.existing, limit + 1, offset])?;
        let mut items = Vec::new();
        let mut result = json!({});
        while let Some(row) = rows.next()? {
            if items.len() == limit as usize {
                result["next_offset"] = json!(offset + limit);
                break;
            }
            items.push(if threads {
                json!({"session_id": row.get::<_, String>(0)?})
            } else {
                summary(row)?
            });
        }
        result["items"] = Value::Array(items);
        Ok(result)
    }

    pub fn cancel(&self, id: &str) -> Result<Value> {
        self.get(id)?;
        self.db.execute(
            "UPDATE jobs SET status='cancelling',output=NULL,activity=NULL,updated=? WHERE id=? AND status='running'",
            params![now_ms(), id],
        )?;
        let sql = format!("SELECT {COLUMNS} FROM jobs WHERE id=?");
        Ok(self.db.query_row(&sql, [id], summary)?)
    }

    // Waiting for a new observation keeps the job active for locking and cancellation.
    pub fn wait_input(&self, id: &str, interim: &Value) -> Result<()> {
        ensure!(
            !interim["step_id"].is_null() && interim["answer"].is_string(),
            "Invalid observation step."
        );
        let count = self.db.execute(
            "UPDATE jobs SET updated=?,output=?,activity='awaiting_observation'
             WHERE id=? AND kind='first_use' AND status='running' AND output IS NULL
             AND NOT EXISTS(SELECT 1 FROM observations WHERE job=?)",
            params![now_ms(), interim.to_string(), id, id],
        )?;
        ensure!(count == 1, "Job cannot accept another observation step.");
        Ok(())
    }

    pub fn advance(&self, id: &str, args: &Value) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let current = self.get(id)?;
        ensure!(
            current["kind"] == "first_use" && current["status"] == "awaiting_observation",
            "Job is not awaiting an observation. Check result."
        );
        ensure!(
            !args["step_id"].is_null() && args["step_id"] == current["step_id"],
            "Stale step_id. Get the current step from result."
        );
        let mut input = json!({});
        for key in ["text", "image", "finish"] {
            if let Some(value) = args.get(key) {
                input[key] = value.clone();
            }
        }
        ensure!(
            input["finish"] == true || input["text"].is_string() || input["image"].is_string(),
            "Supply a new observation or finish the review."
        );
        tx.execute(
            "INSERT INTO observations(job,payload) VALUES (?,?)",
            params![id, input.to_string()],
        )?;
        tx.execute(
            "UPDATE jobs SET output=NULL,activity='in_progress',updated=? WHERE id=?",
            params![now_ms(), id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn wait_browser(&self, id: &str, request: &Value) -> Result<()> {
        ensure!(self.config.browser_relay, "Browser relay disabled");
        let count = self.db.execute(
            "UPDATE jobs SET updated=?,output=?,activity='awaiting_browser'
             WHERE id=? AND status='running' AND output IS NULL
             AND NOT EXISTS(SELECT 1 FROM observations WHERE job=?)",
            params![now_ms(), request.to_string(), id, id],
        )?;
        ensure!(count == 1, "Job cannot accept another browser action.");
        Ok(())
    }

    // Reserve once before revealing an action. Rotate the step ID and keep the
    // reply ID out of all polls. A lost claim must never cause an implicit retry.
    pub fn browser_claim(&self, id: &str, args: &Value) -> Result<Value> {
        ensure!(self.config.browser_relay, "Browser relay disabled");
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let current = self.get(id)?;
        ensure!(
            current["status"] == "awaiting_browser"
                && current["claimed"] != true
                && current["step_id"] == args["step_id"],
            "No pending step or already claimed. Never replay an action."
        );
        let step = Uuid::new_v4().to_string();
        let changed=tx.execute(
            "UPDATE jobs SET output=json_set(output,'$.claimed',json('true'),'$.step_id',?),updated=?
             WHERE id=? AND status='running'",params![step,now_ms(),id])?;
        ensure!(changed == 1, "Job no longer active");
        tx.commit()?;
        Ok(
            json!({"job_id":id,"step_id":step,"action":current["action"],"url":current["url"],"browser":current["browser"]}),
        )
    }

    pub fn browser_reply(&self, id: &str, args: &Value) -> Result<()> {
        ensure!(self.config.browser_relay, "Browser relay disabled");
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let current = self.get(id)?;
        ensure!(
            current["status"] == "awaiting_browser"
                && current["claimed"] == true
                && current["step_id"] == args["step_id"],
            "No matching browser action. Check result and do not repeat an action."
        );
        ensure!(
            args["elements"].is_null()
                || (current["action"]["action"] == "view" && args["denied"] != true),
            "Element IDs apply only to a successful view."
        );
        let payload = json!({"denied":args["denied"] == true, "text":args["text"], "elements":args["elements"]});
        tx.execute(
            "INSERT INTO observations(job,payload) VALUES (?,?)",
            params![id, payload.to_string()],
        )?;
        tx.execute(
            "UPDATE jobs SET output=NULL,activity='in_progress',updated=? WHERE id=?",
            params![now_ms(), id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn take_input(&self, id: &str) -> Result<Option<Value>> {
        let payload: Option<String> = self
            .db
            .query_row(
                "DELETE FROM observations WHERE job=? RETURNING payload",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(payload
            .map(|text| serde_json::from_str(&text))
            .transpose()?)
    }
}
