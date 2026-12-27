#!/usr/bin/env node
// Synthetic app-server for tests. Run from a fresh temporary directory.
import { randomUUID } from 'node:crypto';
import { mkdirSync, readFileSync, readdirSync, renameSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { createInterface } from 'node:readline';

const cwd = process.cwd();
const dir = join(cwd, '.fixture-threads');
mkdirSync(dir, { recursive: true });
const send = obj => process.stdout.write(JSON.stringify(obj) + '\n');
const now = () => Math.floor(Date.now() / 1000);
const load = id => {
  if (!/^[a-f0-9-]{36}$/.test(id)) throw Error('Unknown thread');
  return JSON.parse(readFileSync(join(dir, id), 'utf8'));
};
const save = record => {
  const file = join(dir, record.thread.id);
  writeFileSync(file + '.tmp', JSON.stringify(record));
  renameSync(file + '.tmp', file);
};
const models = ['mock-1', 'mock-2'].map((id, i) => ({
  id, model: id, displayName: id, isDefault: !i, hidden: false, description: 'Test model',
  defaultReasoningEffort: i ? 'low' : 'medium',
  supportedReasoningEfforts: (i ? ['low'] : ['low', 'medium', 'high'])
    .map(reasoningEffort => ({ reasoningEffort, description: reasoningEffort })),
}));
const skills = ['format', 'disabled'].map(name => ({
  name, enabled: name === 'format', scope: 'repo', description: 'Test skill',
  path: join(cwd, name, 'SKILL.md'),
}));

for await (const line of createInterface({ input: process.stdin })) {
  const { id, method, params: p = {} } = JSON.parse(line);
  if (id == null) continue;
  const reply = result => send({ id, result });
  try {
    if (method === 'initialize') reply({ userAgent: 'fixture/1' });
    else if (method === 'model/list') reply({ data: models, nextCursor: null });
    else if (method === 'skills/list') reply({ data: [{ cwd, skills, errors: [] }] });
    else if (method === 'project/list') {
      const projects = join(cwd, '.fixture-projects');
      reply({ data: readdirSync(cwd).includes('.fixture-projects') ? JSON.parse(readFileSync(projects)) : [], nextCursor: null });
    } else if (method === 'project/create') {
      const projects = join(cwd, '.fixture-projects');
      const list = readdirSync(cwd).includes('.fixture-projects') ? JSON.parse(readFileSync(projects)) : [];
      const project = { name: p.name, roots: p.roots, id: randomUUID() };
      writeFileSync(projects, JSON.stringify([...list, project]));
      reply({ project });
    } else if (method === 'thread/list') {
      const data = readdirSync(dir).filter(f => !f.endsWith('.tmp')).map(f => load(f).thread)
        .filter(t => !p.cwd || p.cwd === t.cwd).sort((a, b) => b.updatedAt - a.updatedAt)
        .map(t => ({ ...t, turns: [] }));
      reply({ data, nextCursor: null });
    } else if (method === 'thread/read') {
      const { thread } = load(p.threadId);
      reply({ thread: { ...thread, turns: p.includeTurns ? thread.turns : [] } });
    } else if (method === 'thread/start' || method === 'thread/resume') {
      const old = method === 'thread/resume' ? load(p.threadId) : {};
      const model = p.model ?? old.model ?? models[0].model;
      const reasoningEffort = p.config?.model_reasoning_effort ??
        (model === old.model ? old.reasoningEffort : models.find(m => m.model === model).defaultReasoningEffort);
      const sandbox = { type: p.sandbox === 'workspace-write' ? 'workspaceWrite' : 'readOnly',
        networkAccess: false, writableRoots: [] };
      const threadId = p.threadId ?? randomUUID();
      const thread = { id: threadId, sessionId: threadId, projectId: p.projectId ?? null, source: 'appServer',
        modelProvider: 'mock', cliVersion: '0.0.0', createdAt: now(), updatedAt: now(),
        ephemeral: false, preview: '', cwd: p.cwd ?? cwd, turns: [], status: { type: 'idle' },
        ...old.thread, model, reasoningEffort };
      const record = { thread, model, modelProvider: 'mock', reasoningEffort, cwd: thread.cwd,
        sandbox, approvalPolicy: 'never', approvalsReviewer: 'user' };
      save(record);
      reply({ ...record, thread: p.excludeTurns ? { ...thread, turns: [] } : thread });
    } else if (['turn/start', 'review/start', 'turn/interrupt'].includes(method)) {
      const record = load(p.threadId);
      const { thread, sandbox } = record;
      const notify = (method, params) => send({ method, params: { threadId: thread.id, ...params } });
      if (method === 'turn/interrupt') {
        const turn = thread.turns.find(t => t.id === p.turnId);
        turn.status = 'interrupted';
        thread.status = { type: 'idle' };
        save(record);
        reply({});
        notify('turn/completed', { turn });
        continue;
      }
      const input = p.input ?? [];
      const text = input.find(i => i.type === 'text')?.text;
      const previous = thread.turns.at(-1)?.items[0]?.content?.find(i => i.type === 'text')?.text ?? null;
      const model = record.model = thread.model = p.model ?? record.model;
      const effort = record.reasoningEffort = thread.reasoningEffort = p.effort ?? record.reasoningEffort;
      const turn = { id: randomUUID(), status: 'inProgress', items: [] };
      const review = method === 'review/start';
      const ack = { turn: structuredClone(turn), ...(review && { reviewThreadId: thread.id }) };
      if (text !== 'early') reply(ack);
      notify('turn/started', { turn });
      thread.turns.push(turn);
      thread.updatedAt = now();
      thread.preview ||= text ?? 'Review';
      turn.items.push({ type: 'userMessage', id: randomUUID(), content: input });
      if (text === 'slow') {
        thread.status = { type: 'active', activeFlags: [] };
        save(record);
        continue;
      }
      if (text === 'fail') {
        turn.status = 'failed';
        turn.error = { message: 'Synthetic failure' };
      } else {
        const item = review
          ? { id: randomUUID(), type: 'exitedReviewMode', review: JSON.stringify(p.target) }
          : { id: randomUUID(), type: 'agentMessage', phase: 'final_answer',
              text: JSON.stringify({ input, model, effort, sandbox, previous }) };
        turn.items.push(item);
        notify('item/completed', { turnId: turn.id, item });
        turn.status = 'completed';
      }
      save(record);
      notify('turn/completed', { turn });
      if (text === 'early') reply(ack);
    } else send({ id, error: { code: -32601, message: 'Unknown method' } });
  } catch {
    send({ id, error: { code: -32602, message: 'Invalid fixture request' } });
  }
}
