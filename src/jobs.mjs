import { spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { mkdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { setTimeout as sleep } from 'node:timers/promises';
import { discover, environment, paginate } from './codex.mjs';
import { inside, project } from './tools.mjs';

const running = "status IN ('running','cancelling')";
const busy = row => ['running', 'cancelling'].includes(row.status);
const digest = value => createHash('sha256').update(JSON.stringify(value)).digest('hex');
const worker = fileURLToPath(new URL('./worker.mjs', import.meta.url));

export class Jobs {
  constructor(config) {
    this.config = config;
    mkdirSync(config.state, { recursive: true, mode: 0o700 });
    this.db = new DatabaseSync(join(config.state, 'jobs.sqlite'));
    this.db.exec(`
      PRAGMA busy_timeout = 5000;
      PRAGMA journal_mode = WAL;
      CREATE TABLE IF NOT EXISTS jobs (
        id TEXT PRIMARY KEY, cwd TEXT NOT NULL, kind TEXT NOT NULL, access TEXT NOT NULL,
        session TEXT, turn TEXT, model TEXT, effort TEXT, status TEXT NOT NULL,
        created INTEGER NOT NULL, updated INTEGER NOT NULL, retry TEXT UNIQUE, fingerprint TEXT,
        activity TEXT, output TEXT, error TEXT, external INTEGER NOT NULL, project_id TEXT, project_name TEXT
      );
      CREATE UNIQUE INDEX IF NOT EXISTS busy_thread ON jobs(session) WHERE ${running};
      CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, cwd TEXT NOT NULL);
    `);
    this.sweep();
  }

  sweep() {
    const now = Date.now();
    this.db.prepare(`UPDATE jobs SET status='lost', error='Worker stopped reporting. Inspect the session before retrying.' WHERE ${running} AND updated < ?`).run(now - 120000);
    this.db.prepare(`DELETE FROM jobs WHERE NOT (${running}) AND updated < ?`).run(now - 7 * 86400000);
  }

  get(id) {
    const row = this.db.prepare('SELECT * FROM jobs WHERE id=?').get(id);
    if (!row || !inside(this.config.root, row.cwd) || (row.external && !this.config.existing)) throw new Error('Job unavailable. Check sessions in the correct project.');
    return row;
  }

  record(id, { session_id, turn_id, model, effort, project_id, project_name }) {
    const row = this.get(id);
    if (session_id) {
      this.db.prepare(`UPDATE jobs SET session=?,model=?,effort=?,project_id=?,project_name=?,updated=? WHERE id=? AND ${running}`)
        .run(session_id, model, effort ?? null, project_id ?? null, project_name ?? null, Date.now(), id);
      if (!row.session) this.db.prepare('INSERT OR IGNORE INTO sessions VALUES (?,?)').run(session_id, row.cwd);
    }
    if (turn_id) this.db.prepare('UPDATE jobs SET turn=?,updated=? WHERE id=?').run(turn_id, Date.now(), id);
  }

  finish(id, status, output, error) {
    this.db.prepare(`UPDATE jobs SET updated=?,status=?,output=?,error=?,activity=NULL WHERE id=? AND ${running}`)
      .run(Date.now(), status, output ? JSON.stringify(output) : null, error?.message?.slice(0, 1500) ?? null, id);
  }

  reserve(cwd, kind, args) {
    const { session_id: session, request_id: key, wait_seconds, ...params } = args;
    const retry = key ? digest([cwd, key]) : null;
    const fingerprint = key ? digest([kind, session, Object.entries(params).sort(([a], [b]) => a.localeCompare(b))]) : null;
    const id = randomUUID();
    const access = args.access || 'read-only';
    this.sweep();
    this.db.exec('BEGIN IMMEDIATE');
    try {
      if (retry) {
        const prior = this.db.prepare('SELECT * FROM jobs WHERE retry=?').get(retry);
        if (prior) {
          if (prior.fingerprint !== fingerprint) throw new Error('request_id already used with different arguments.');
          this.db.exec('COMMIT');
          return { id: prior.id, fresh: false };
        }
      }
      const external = session && !this.db.prepare('SELECT 1 FROM sessions WHERE id=? AND cwd=?').get(session, cwd);
      if (session) {
        if (!this.config.existing && external) {
          throw new Error('Unknown session for this directory. Use sessions or enable --include-existing for local threads.');
        }
        if (this.db.prepare(`SELECT 1 FROM jobs WHERE session=? AND ${running}`).get(session)) {
          throw new Error('This session is busy. Wait for the current job.');
        }
      }
      const active = this.db.prepare(`SELECT cwd,access FROM jobs WHERE ${running}`).all();
      if (active.length >= 4) throw new Error('Four jobs already running. Wait for a result.');
      if (active.some(r => (access === 'workspace-write' || r.access === 'workspace-write') && (inside(cwd, r.cwd) || inside(r.cwd, cwd)))) {
        throw new Error('A writer needs exclusive access. Wait for overlapping project jobs.');
      }
      const now = Date.now();
      this.db.prepare(`INSERT INTO jobs (id,cwd,kind,access,session,status,created,updated,retry,fingerprint,external)
          VALUES (?,?,?,?,?,'running',?,?,?,?,?)`).run(id, cwd, kind, access, session ?? null, now, now, retry, fingerprint, external ? 1 : 0);
      this.db.exec('COMMIT');
      return { id, fresh: true };
    } catch (error) {
      this.db.exec('ROLLBACK');
      throw error;
    }
  }

  async start(cwd, kind, args) {
    const { id, fresh } = this.reserve(cwd, kind, args);
    if (!fresh) return id;
    try {
      // A worker survives the MCP client's disconnect. Only its input pipe carries the task.
      const child = spawn(process.execPath, [worker], {
        detached: true, cwd, env: environment(), stdio: ['pipe', 'ignore', 'ignore'], windowsHide: true,
      });
      child.once('exit', (code, signal) => {
        if (code !== 0) this.finish(id, 'lost', null, new Error('Worker exited (' + (signal ?? code) + '). Inspect the session before retrying.'));
      });
      await new Promise((resolve, reject) => {
        child.once('error', reject);
        child.stdin.on('error', reject);
        child.stdin.end(JSON.stringify({ config: this.config, id, kind, args, cwd }), resolve);
      });
      child.unref();
    } catch (error) {
      this.finish(id, 'failed', null, error);
    }
    return id;
  }

  summary(row) {
    return {
      job_id: row.id, status: row.status, kind: row.kind, access: row.access,
      project_id: row.project_id ?? undefined, project_name: row.project_name ?? undefined,
      session_id: row.session ?? undefined, turn_id: row.turn ?? undefined,
      desktop: row.session ? 'codex://threads/' + encodeURIComponent(row.session) : undefined,
      model: row.model ?? undefined, effort: row.effort ?? undefined,
      started: new Date(row.created).toISOString(), activity: row.activity ?? undefined,
    };
  }

  list(cwd, args) {
    const count = (args.offset ?? 0) + (args.limit ?? 15) + 1;
    if (args.source === 'threads') {
      const rows = this.db.prepare('SELECT id AS session_id FROM sessions WHERE cwd=? ORDER BY rowid DESC LIMIT ?').all(cwd, count);
      return paginate(rows, args);
    }
    const jobs = this.db.prepare('SELECT id,kind,access,session,turn,status,model,effort,created,activity,project_id,project_name FROM jobs WHERE cwd=? AND external<=? ORDER BY created DESC, rowid DESC LIMIT ?').all(cwd, Number(this.config.existing), count);
    return paginate(jobs.map(row => this.summary(row)), args);
  }

  async result(id, seconds, { offset = 0, max_chars = 12000 } = {}, signal) {
    const end = Date.now() + seconds * 1000;
    let row = this.get(id);
    while (busy(row) && Date.now() < end) {
      await sleep(Math.min(300, Math.max(0, end - Date.now())), undefined, { signal });
      row = this.get(id);
    }
    const summary = this.summary(row);
    if (!row.output) return { ...summary, error: row.error ?? undefined };
    const { answer, ...details } = JSON.parse(row.output);
    const chars = Array.from(answer);
    return { ...summary, ...details, answer: chars.slice(offset, offset + max_chars).join(''),
      next_offset: offset + max_chars < chars.length ? offset + max_chars : undefined };
  }

  async dispatch(name, args, signal) {
    this.sweep();
    if (name === 'result') return this.result(args.job_id, args.wait_seconds ?? 20, args, signal);
    if (name === 'cancel') {
      const row = this.get(args.job_id);
      if (busy(row)) this.db.prepare("UPDATE jobs SET status='cancelling' WHERE id=? AND status='running'").run(row.id);
      return this.summary(this.get(row.id));
    }
    const cwd = project(this.config, args.cwd);
    if (name === 'catalog' || args.source === 'codex') return discover(this.config, cwd, args);
    if (name === 'sessions') return this.list(cwd, args);
    const id = await this.start(cwd, name, args);
    return this.result(id, args.wait_seconds ?? 10, {}, signal);
  }
}
