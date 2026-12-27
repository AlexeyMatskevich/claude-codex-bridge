import { basename } from 'node:path';
import { createHash } from 'node:crypto';
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
import { realpathSync } from 'node:fs';
import { inside, reviewTarget } from './tools.mjs';

export const info = { name: 'claude-codex-bridge', version: '0.1.0' };

// Keep the local Codex login, but do not forward another agent's credentials or IPC handles.
export function environment() {
  const keys = /^(HOME|PATH|USER|LOGNAME|SHELL|TMPDIR|LANG|LC_.*|XDG_.*|CODEX_HOME|SYSTEMROOT|SystemRoot|USERPROFILE|APPDATA|LOCALAPPDATA|TEMP|TMP|SSL_CERT_FILE|SSL_CERT_DIR|NIX_SSL_CERT_FILE|HTTPS?_PROXY|NO_PROXY|DBUS_SESSION_BUS_ADDRESS)$/;
  return Object.fromEntries(Object.entries(process.env).filter(([key]) => keys.test(key)));
}

class Server {
  pending = new Map();
  seq = 0;
  notify = () => {};
  disconnected = () => {};

  constructor(config, cwd) {
    this.child = spawn(config.codex, ['app-server', '--stdio', '--disable', 'apps'], {
      cwd, stdio: ['pipe', 'pipe', 'ignore'], env: environment(), windowsHide: true,
    });
    this.child.on('error', error => this.fail(error));
    this.child.stdin.on('error', error => this.fail(error));
    this.child.on('close', code => this.fail(new Error('Codex disconnected (' + code + '). Check the CLI version and login.')));
    const lines = createInterface({ input: this.child.stdout });
    lines.on('line', line => {
      try { this.receive(JSON.parse(line)); }
      catch (error) { this.fail(error); }
    });
  }

  send(message) {
    if (this.error) throw this.error;
    this.child.stdin.write(JSON.stringify(message) + '\n');
  }

  receive({ id, method, params, result, error }) {
    if (method && id == null) return this.notify(method, params);
    if (method) {
      // Never approve escalation, elicitation or dynamic tool requests on the user's behalf.
      if (method === 'item/permissions/requestApproval') return this.send({ id, result: { permissions: {}, scope: 'turn' } });
      if (method === 'item/commandExecution/requestApproval' || method === 'item/fileChange/requestApproval') {
        return this.send({ id, result: { decision: 'decline' } });
      }
      return this.send({ id, error: { code: -32601, message: 'Interactive request not supported by this bridge' } });
    }
    const request = this.pending.get(id);
    if (!request) return;
    this.pending.delete(id);
    clearTimeout(request.timer);
    if (error) {
      const hint = request.method.startsWith('project/') ? ' Check Codex project support or configure --no-projects.' : '';
      request.reject(new Error(request.method + ': ' + error.message + hint));
    }
    else request.resolve(result);
  }

  call(method, params = {}) {
    return new Promise((resolve, reject) => {
      const id = ++this.seq;
      this.send({ method, params, id });
      const timer = setTimeout(() => this.fail(new Error(method + ' timed out. Check sessions before retrying.')), 30000);
      this.pending.set(id, { method, resolve, reject, timer });
    });
  }

  fail(error) {
    if (this.error) return;
    this.error = error;
    for (const request of this.pending.values()) {
      clearTimeout(request.timer);
      request.reject(error);
    }
    this.pending.clear();
    this.disconnected(error);
  }

  close() {
    this.child.stdin.end();
    const kill = setTimeout(() => this.child.kill('SIGKILL'), 2500);
    kill.unref();
    this.child.once('close', () => clearTimeout(kill));
  }

  async list(method, params = {}, count = Infinity) {
    const items = [];
    let cursor;
    do {
      const page = await this.call(method, { ...params, cursor, limit: 100 });
      items.push(...page.data);
      cursor = page.nextCursor;
    } while (cursor && items.length < count);
    return items;
  }

  async skills(cwd) {
    const { data } = await this.call('skills/list', { cwds: [cwd] });
    return (data.find(group => group.cwd === cwd)?.skills ?? []).filter(s => s.enabled);
  }
}

export async function withServer(config, cwd, fn) {
  const rpc = new Server(config, cwd);
  try {
    await rpc.call('initialize', { clientInfo: info, capabilities: { experimentalApi: !!config.projects } });
    rpc.send({ method: 'initialized', params: {} });
    return await fn(rpc);
  } finally {
    rpc.close();
  }
}

export function paginate(items, { offset = 0, limit = 15 }) {
  return { items: items.slice(offset, offset + limit), next_offset: items.length > offset + limit ? offset + limit : undefined };
}

export async function discover(config, cwd, args) {
  return withServer(config, cwd, async rpc => {
    if (args.source === 'codex') {
      const threads = await rpc.list('thread/list', {
        cwd, archived: false, currentAccountOnly: true, sourceKinds: ['cli', 'vscode', 'appServer', 'exec'],
      }, (args.offset ?? 0) + (args.limit ?? 15) + 1);
      return paginate(threads.filter(t => t.cwd === cwd).map(t => ({
        session_id: t.id, updated: t.updatedAt, model: t.model, effort: t.reasoningEffort, status: t.status.type,
      })), args);
    }
    const skills = args.kind === 'skills';
    const entries = skills ? (await rpc.skills(cwd)).map(s => ({
      name: s.name, description: (s.shortDescription || s.description).slice(0, 240),
    })) : (await rpc.list('model/list')).map(m => ({
      model: m.model, name: m.displayName, description: m.description.slice(0, 240), default: m.isDefault,
      default_effort: m.defaultReasoningEffort, efforts: m.supportedReasoningEfforts.map(e => e.reasoningEffort),
    }));
    const filter = args.filter?.toLowerCase() || '';
    return paginate(entries.filter(e => [e.model, e.name, e.description].join(' ').toLowerCase().includes(filter)), args);
  });
}

async function inputFor(rpc, cwd, args) {
  const names = args.skills || [];
  const catalog = names.length ? await rpc.skills(cwd) : [];
  const skills = names.map(name => {
    const matches = catalog.filter(entry => entry.name === name);
    if (matches.length !== 1) throw new Error('Unknown, disabled or ambiguous skill: ' + name + '. Check catalog for this directory.');
    return { type: 'skill', name, path: matches[0].path };
  });
  const text = [...names.map(name => '$' + name), args.task].join('\n');
  return [{ type: 'text', text, text_elements: [] }, ...skills];
}

// Match by canonical folder, never by display name alone. An explicit label
// can separate multiple work streams rooted at the same directory.
export async function sidebarProject(rpc, config, cwd, label) {
  if (!config.projects) {
    if (label) throw new Error('Sidebar projects are disabled by --no-projects.');
    return;
  }
  const root = config.followClaude && inside(config.cwd, cwd) && inside(config.root, config.cwd) ? config.cwd : cwd;
  const name = label || basename(root);
  const projects = await rpc.list('project/list');
  const matches = projects.filter(p => p.roots.some(r => {
    try { return realpathSync(r.path) === root; }
    catch { return false; }
  }));
  const exact = matches.filter(p => p.name === name);
  if (exact.length === 1) return exact[0];
  if (!label && matches.length === 1) return matches[0];
  if (exact.length || (!label && matches.length > 1)) {
    throw new Error('Ambiguous sidebar project. Specify a unique project_name for this folder.');
  }
  const key = createHash('sha256').update(JSON.stringify([root, name])).digest('hex');
  const { project } = await rpc.call('project/create', {
    name, roots: [{ path: root }], idempotencyKey: 'bridge-' + key,
  });
  return project;
}

function checkIdle(thread, cwd) {
  if (realpathSync(thread.cwd) !== cwd) throw new Error('Session belongs to another directory.');
  if (thread.status?.type === 'active') throw new Error('Thread is busy. Wait for the current turn.');
}

function checkPolicy(response, cwd, write) {
  const policy = response.sandbox;
  if (realpathSync(response.cwd) !== cwd || policy?.type !== (write ? 'workspaceWrite' : 'readOnly') ||
      policy.networkAccess || policy.writableRoots?.some(path => !inside(cwd, realpathSync(path)))) {
    throw new Error('Codex did not apply the requested sandbox or workspace. No turn submitted.');
  }
}

export async function execute(config, cwd, kind, args, control) {
  return withServer(config, cwd, async rpc => {
    const reviewing = kind === 'review';
    const write = !reviewing && args.access === 'workspace-write' && config.write;
    const existing = args.session_id;
    let prior;
    if (existing) {
      prior = (await rpc.call('thread/read', { threadId: existing, includeTurns: false })).thread;
      checkIdle(prior, cwd);
    }
    const input = reviewing ? undefined : await inputFor(rpc, cwd, args);
    const model = args.model || prior?.model;
    const models = await rpc.list('model/list');
    const selected = models.find(m => m.model === model);
    if (model && !selected) throw new Error('Model unavailable. Call catalog and choose an available model ID.');
    const effort = args.effort || (model === prior?.model && prior?.reasoningEffort) || selected?.defaultReasoningEffort;
    const validateEffort = m => {
      if (effort && !m?.supportedReasoningEfforts.some(e => e.reasoningEffort === effort)) {
        throw new Error('Unsupported effort for this model. See catalog for allowed levels.');
      }
    };
    if (selected) validateEffort(selected);
    if (!selected && effort && !models.some(m => m.supportedReasoningEfforts.some(e => e.reasoningEffort === effort))) {
      throw new Error('Unknown effort. See catalog for allowed levels.');
    }
    control.check();
    const sidebar = existing ? undefined : await sidebarProject(rpc, config, cwd, args.project_name);
    control.check();
    const response = await rpc.call(existing ? 'thread/resume' : 'thread/start', {
      cwd, model, ...(sidebar ? { projectId: sidebar.id } : {}), sandbox: write ? 'workspace-write' : 'read-only', approvalPolicy: 'never',
      config: {
        ...(effort && { model_reasoning_effort: effort }),
        ...(reviewing && model && { review_model: model }),
        sandbox_workspace_write: { network_access: false, writable_roots: [], exclude_tmpdir_env_var: true, exclude_slash_tmp: true },
      },
      ...(existing ? { threadId: existing, excludeTurns: true } : { ephemeral: false }),
    });
    checkIdle(response.thread, cwd);
    checkPolicy(response, cwd, write);
    const threadId = response.thread.id;
    if (sidebar && response.thread.projectId !== sidebar.id) throw new Error('Sidebar assignment failed. Check Codex project support or configure --no-projects.');
    if (existing && threadId !== existing) throw new Error('Unexpected resumed thread.');
    if (model && model !== response.model) throw new Error('Codex selected another model. Check catalog.');
    validateEffort(models.find(m => m.model === response.model));
    if (effort && reviewing && response.reasoningEffort !== effort) throw new Error('Codex did not apply the requested review effort.');
    control.update({ session_id: threadId, project_id: response.thread.projectId, project_name: sidebar?.name,
      model: response.model, effort: effort || response.reasoningEffort });
    control.check();
    const request = reviewing ? { threadId, target: reviewTarget(args), delivery: 'inline' }
      : { threadId, input, model: response.model, effort: effort || response.reasoningEffort || undefined };
    return runTurn(rpc, reviewing, request, control);
  });
}

// Some servers deliver notifications before acknowledging the turn. Buffer only
// the relevant events, then correlate both IDs before exposing any text.
async function runTurn(rpc, reviewing, request, control) {
  const { threadId } = request;
  const early = [];
  const files = new Set();
  let turnId, final, review, usage, stopReason, timer;
  const done = Promise.withResolvers();
  done.promise.catch(() => {});
  rpc.disconnected = done.reject;
  function itemDone(item) {
    if (item.type === 'agentMessage' && (!item.phase || item.phase === 'final_answer')) final = item.text;
    if (item.type === 'exitedReviewMode') review = item.review;
    if (item.type === 'fileChange' && item.status === 'completed') {
      for (const change of item.changes) if (files.size < 100) files.add(change.path);
    }
  }
  rpc.notify = (method, p) => {
    if (p?.threadId !== threadId || !['item/started', 'item/completed', 'thread/tokenUsage/updated', 'turn/completed'].includes(method)) return;
    if (!turnId) { early.push([method, p]); return; }
    if ((p.turnId ?? p.turn?.id) !== turnId) return;
    if (method === 'item/started') control.progress(p.item.type);
    if (method === 'item/completed') itemDone(p.item);
    if (method === 'thread/tokenUsage/updated') usage = p.tokenUsage?.last;
    if (method === 'turn/completed') {
      for (const item of p.turn.items ?? []) itemDone(item);
      if (p.turn.status === 'interrupted') return done.reject(new Error(stopReason || 'Interrupted by Codex.'));
      if (p.turn.status !== 'completed') return done.reject(new Error(p.turn.error?.message || 'Codex turn failed.'));
      const answer = reviewing ? review : final;
      if (!answer) return done.reject(new Error('No final answer received. Check the thread before retrying.'));
      done.resolve({ answer, usage, patch_files: [...files] });
    }
  };
  try {
    const { turn } = await rpc.call(reviewing ? 'review/start' : 'turn/start', request);
    turnId = turn.id;
    control.update({ turn_id: turnId });
    for (const event of early) rpc.notify(...event);
    early.length = 0;
    control.interrupt = reason => {
      if (stopReason) return;
      stopReason = reason;
      timer = setTimeout(() => done.reject(new Error(reason)), 4000);
      rpc.call('turn/interrupt', { threadId, turnId }).catch(() => done.reject(new Error(reason)));
    };
    control.tick();
    return await done.promise;
  } finally {
    clearTimeout(timer);
    control.interrupt = undefined;
  }
}
