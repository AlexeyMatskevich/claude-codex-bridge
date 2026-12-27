import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtempSync, mkdirSync, rmSync, symlinkSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { DatabaseSync } from 'node:sqlite';
import { project } from '../src/tools.mjs';
import { environment, sidebarProject } from '../src/codex.mjs';

const script = fileURLToPath(new URL('../src/bridge.mjs', import.meta.url));
const fixture = fileURLToPath(new URL('./fixture.mjs', import.meta.url));
const testCase = (name, fn) => test(name, { timeout: 25000 }, async t => {
  const temp = mkdtempSync(join(tmpdir(), 'bridge-'));
  const root = join(temp, 'project');
  mkdirSync(root);
  const clients = new Set();
  t.after(async () => {
    for (const c of clients) await c.close();
    rmSync(temp, { force: true, recursive: true });
  });
  async function connect(...flags) {
    const child = spawn(process.execPath, [script, '--root', root, '--codex', fixture, ...flags], {
      env: { ...environment(), XDG_STATE_HOME: temp }, cwd: root, stdio: ['pipe', 'pipe', 'inherit'],
    });
    let seq = 0;
    const pending = new Map();
    const lines = createInterface({ input: child.stdout });
    const closed = new Promise(resolve => child.once('exit', code => {
      for (const waiter of pending.values()) waiter.reject(new Error('Bridge exited: ' + code));
      resolve();
    }));
    lines.on('line', line => {
      const msg = JSON.parse(line);
      assert.equal(msg.jsonrpc, '2.0');
      pending.get(msg.id).resolve(msg);
      pending.delete(msg.id);
    });
    const send = data => child.stdin.write(JSON.stringify({ jsonrpc: '2.0', ...data }) + '\n');
    const rpc = (method, params) => new Promise((resolve, reject) => {
      pending.set(++seq, { resolve, reject });
      send({ id: seq, method, params });
    });
    const client = {
      rpc,
      async call(name, args = {}, fail = false) {
        const { result } = await rpc('tools/call', { name, arguments: args });
        const data = JSON.parse(result.content[0].text);
        assert.equal(result.isError, fail, JSON.stringify(data));
        return data;
      },
      async close() {
        child.stdin.end();
        await closed;
        clients.delete(client);
      },
    };
    clients.add(client);
    assert.equal((await rpc('unknown')).error.code, -32601);
    const { result } = await rpc('initialize', { protocolVersion: '2025-11-25' });
    assert.equal(result.protocolVersion, '2025-11-25');
    send({ method: 'notifications/initialized' });
    return client;
  }
  await fn({ connect, root, temp });
});

testCase('discovery, guidance, disabled skills and invalid arguments', async ({ connect }) => {
  const { rpc, call } = await connect();
  const { result } = await rpc('tools/list');
  assert.equal(result.tools.length, 6);
  const props = result.tools.find(t => t.name === 'delegate').inputSchema.properties;
  assert.match(props.effort.description, /latency/);
  assert.deepEqual(props.access.enum, ['read-only']);
  assert.deepEqual((await call('catalog', { filter: 'mock-2' })).items[0].efforts, ['low']);
  assert.deepEqual((await call('catalog', { kind: 'skills' })).items.map(s => s.name), ['format']);
  for (const args of [{}, { task: 'x', access: 'workspace-write' }, { task: 'x', cwd: '..' }, { task: 'x', unsafe: true }]) {
    await call('delegate', args, true);
  }
  for (const args of [{ model: 'unknown' }, { skills: ['disabled'] }, { model: 'mock-2', effort: 'high' }]) {
    assert.equal((await call('delegate', { task: 'x', ...args }, true)).status, 'failed');
  }
});

testCase('new thread, skill input, fresh client, resume and switch', async ({ connect, temp }) => {
  const a = await connect();
  const first = await a.call('delegate', { task: 'Sort a list', skills: ['format'], model: 'mock-1', effort: 'high' });
  assert.equal(first.status, 'completed');
  const { input, sandbox } = JSON.parse(first.answer);
  assert.equal(input[1].name, 'format');
  assert.match(input[0].text, /^\$format/);
  assert.equal(sandbox.type, 'readOnly');
  assert.equal(first.desktop, 'codex://threads/' + first.session_id);
  await a.close();
  const b = await connect('--include-existing');
  assert.equal((await b.call('sessions', { source: 'threads' })).items[0].session_id, first.session_id);
  const resumed = await b.call('delegate', { session_id: first.session_id, task: 'Explain' });
  assert.equal(JSON.parse(resumed.answer).previous, input[0].text);
  assert.equal(resumed.effort, 'high');
  assert.equal(resumed.project_id, first.project_id);
  const switched = await b.call('delegate', { session_id: first.session_id, task: 'Refine', model: 'mock-2' });
  assert.equal(switched.effort, 'low');
  assert.equal(switched.session_id, first.session_id);
  assert.equal((await b.call('sessions', { source: 'codex' })).items[0].session_id, first.session_id);
  assert.equal((await b.call('sessions', { limit: 1 })).next_offset, 1);
  assert.equal(statSync(join(temp, 'claude-codex-bridge', 'jobs.sqlite')).mode & 0o077, 0);
});

testCase('native review targets, read-only after an edit', async ({ connect }) => {
  const { call } = await connect('--allow-write');
  const job = await call('delegate', { task: 'Edit', access: 'workspace-write' });
  assert.equal(JSON.parse(job.answer).sandbox.type, 'workspaceWrite');
  for (const [args, expected] of [
    [{}, { type: 'uncommittedChanges' }],
    [{ target: 'base', value: 'origin/main' }, { type: 'baseBranch', branch: 'origin/main' }],
    [{ target: 'commit', value: 'abcdef9' }, { type: 'commit', sha: 'abcdef9' }],
    [{ target: 'custom', value: 'Check sorting' }, { type: 'custom', instructions: 'Check sorting' }],
  ]) {
    const result = await call('review', { ...args, session_id: job.session_id });
    assert.equal(result.access, 'read-only');
    assert.deepEqual(JSON.parse(result.answer), expected);
  }
  await call('review', { target: 'base', value: '-h' }, true);
  await call('review', { value: 'ignored' }, true);
  await call('review', { target: 'commit', value: 'main' }, true);
});

testCase('worker survives reconnect, concurrent resume refused and cancellation correlated', async ({ connect }) => {
  const a = await connect();
  const job = await a.call('delegate', { task: 'slow', request_id: 'unique', wait_seconds: 0 });
  await a.close();
  const b = await connect();
  const c = await connect();
  const running = await b.call('result', { job_id: job.job_id, wait_seconds: 1 });
  assert.equal(running.status, 'running');
  assert.ok(running.turn_id);
  const same = await c.call('delegate', { task: 'slow', request_id: 'unique', wait_seconds: 0 });
  assert.equal(same.job_id, job.job_id);
  await c.call('delegate', { task: 'different', request_id: 'unique' }, true);
  await c.call('delegate', { task: 'more', session_id: running.session_id }, true);
  const waiting = b.call('result', { job_id: job.job_id });
  await sleep(20);
  await c.call('cancel', { job_id: job.job_id });
  assert.equal((await waiting).status, 'cancelled');
  const next = await c.call('delegate', { task: 'early', session_id: running.session_id });
  assert.equal(next.status, 'completed');
});

testCase('pages, failures, path boundaries and unknown sessions', async ({ connect, root, temp }) => {
  symlinkSync(temp, join(root, 'outside'));
  const { call } = await connect();
  await call('delegate', { cwd: 'outside', task: 'x' }, true);
  await call('delegate', { task: 'x', session_id: 'unknown' }, true);
  const long = await call('delegate', { task: '🌱'.repeat(14000) });
  const tail = await call('result', { job_id: long.job_id, offset: long.next_offset });
  assert.equal(JSON.parse(long.answer + tail.answer).input[0].text, '🌱'.repeat(14000));
  const failure = await call('delegate', { task: 'fail' }, true);
  assert.match(failure.error, /Synthetic/);
});

testCase('sidebar assignment, explicit names and opt-out', async ({ connect, root, temp }) => {
  const { call } = await connect();
  const a = await call('delegate', { task: 'Draft' });
  assert.equal(a.project_name, 'project');
  assert.ok(a.project_id);
  const b = await call('review');
  assert.equal(b.project_id, a.project_id);
  const c = await call('delegate', { task: 'Plan', project_name: 'Exploration' });
  assert.notEqual(a.project_id, c.project_id);
  assert.equal(c.project_name, 'Exploration');
  assert.equal((await call('delegate', { task: 'More', project_name: 'Exploration' })).project_id, c.project_id);
  await call('review', { project_name: '/wrong/path' }, true);
  await call('delegate', { task: 'Follow-up', session_id: a.session_id, project_name: 'Move' }, true);
  const off = await connect('--no-projects');
  assert.equal((await off.call('review')).project_id, undefined);
  assert.throws(() => project({ root, cwd: temp }), /outside/);
});

testCase('a nested task follows the calling project, no merging by name alone', async ({ root, temp }) => {
  const cwd = join(root, 'module');
  mkdirSync(cwd);
  const config = { root: temp, cwd: root, followClaude: true, projects: true };
  const rpc = {
    list: async () => [{ name: 'project', roots: [{ path: temp }] }],
    call: async (method, params) => {
      assert.equal(method, 'project/create');
      assert.equal(params.name, 'project');
      assert.deepEqual(params.roots, [{ path: root }]);
      return { project: { id: 'created' } };
    },
  };
  assert.equal((await sidebarProject(rpc, config, cwd)).id, 'created');
});

testCase('using an external thread does not grant future access', async ({ connect, temp }) => {
  const a = await connect('--include-existing');
  const original = await a.call('delegate', { task: 'First' });
  const db = new DatabaseSync(join(temp, 'claude-codex-bridge', 'jobs.sqlite'));
  db.exec('DELETE FROM sessions; DELETE FROM jobs');
  db.close();
  const args = { session_id: original.session_id, task: 'Continue' };
  const imported = await a.call('delegate', args);
  const b = await connect();
  assert.deepEqual((await b.call('sessions')).items, []);
  await b.call('result', { job_id: imported.job_id }, true);
  await b.call('delegate', args, true);
});
