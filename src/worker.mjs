import { execute } from './codex.mjs';
import { Jobs } from './jobs.mjs';
import { project } from './tools.mjs';

process.umask(0o077);
let data = '';
process.stdin.setEncoding('utf8');
for await (const chunk of process.stdin) data += chunk;
const { config, id, cwd, kind, args } = JSON.parse(data);
const jobs = new Jobs(config);
const deadline = jobs.get(id).created + config.timeout * 1000;
let stopped, activity = 'starting', lastBeat = 0;
const heartbeat = jobs.db.prepare("UPDATE jobs SET updated=?,activity=? WHERE id=? AND status IN ('running','cancelling')");
const status = jobs.db.prepare('SELECT status FROM jobs WHERE id=?');

const control = {
  update(details) {
    if (details.turn_id) activity = 'in_progress';
    jobs.record(id, details);
  },
  progress(type) { activity = type; },
  tick() {
    const now = Date.now();
    if (now - lastBeat > 2000) {
      heartbeat.run(now, activity, id);
      lastBeat = now;
    }
    if (status.get(id)?.status !== 'running') stopped ??= 'cancelled';
    if (now > deadline) stopped ??= 'timed_out';
    if (stopped) control.interrupt?.(stopped);
  },
  check() {
    control.tick();
    if (stopped) throw new Error(stopped);
  },
};
const timer = setInterval(control.tick, 350);
try {
  if (project(config, cwd) !== cwd) throw new Error('Project path changed.');
  control.check();
  const result = await execute(config, cwd, kind, args, control);
  jobs.finish(id, 'completed', result);
} catch (error) {
  jobs.finish(id, stopped || 'failed', null, error);
} finally {
  clearInterval(timer);
  jobs.db.close();
}
