# Claude Codex Bridge

Delegate a bounded task from Claude to a local Codex thread. Choose a model, request a native code review, continue the conversation later, or open it in the ChatGPT desktop app.

The bridge is a local MCP server. Claude starts it over stdio. Each job runs a separate `codex app-server --stdio` process using the local Codex login. No listening port, npm dependencies or API key in the MCP configuration. Model calls use the accounts and quotas of the respective clients.

## Quick start

Use Node.js 22.13+ with built-in SQLite and a recent Codex CLI that supports App Server v2. Sign in to Codex first. Run this from the bridge checkout on Linux or macOS.

```sh
claude mcp add --scope user --transport stdio codex -- \
  "$(command -v node)" "$PWD/src/bridge.mjs" --codex "$(command -v codex)"
```

Open a new Claude Code session in a trusted project. Check `/mcp`, then try asking Claude to have Codex review the current diff and explain the most important finding. The local **Code** tab in Claude Desktop shares Claude Code's MCP settings. To remove this registration, run `claude mcp remove --scope user codex`.

### Claude Desktop chat

For regular Desktop chat use **Settings → Developer → Edit Config** where available. Merge the following entry into `mcpServers`, replace the absolute paths and fully restart Claude Desktop. Limit `--root` to a trusted project or a directory of trusted projects.

```json
{
  "mcpServers": {
    "codex": {
      "command": "/absolute/path/to/node",
      "args": [
        "/absolute/path/to/bridge/src/bridge.mjs",
        "--codex", "/absolute/path/to/codex",
        "--root", "/absolute/path/to/workspace"
      ]
    }
  }
}
```

Desktop may load chat registrations in the Code tab too. Avoid duplicate registrations in one client. If you need both configurations, use distinct server names and check which one Claude selects. The standalone CLI ignores the Desktop chat configuration.

## Projects and sessions

Claude Code passes `CLAUDE_PROJECT_DIR`. By default that directory is both the scope of the server and the working directory. A client without this environment variable needs `--root`. Tool calls can set `cwd` to an absolute directory inside the root or a path relative to it. If the Claude project is outside an explicit root, pass a valid `cwd` explicitly.

On a new thread the bridge matches a local sidebar project by canonical folder. Tasks in subdirectories of the calling Claude project stay grouped under that project. For other directories the task folder is the project root. An existing unique match keeps its label. When creating a project, the default label is the folder's final component. Codex stores the full folder locally as the project root.

Pass `project_name` to select or create a distinct label for the same folder. Resuming preserves the assignment. The bridge never moves, renames or deletes existing projects. Sidebar support requires the experimental `project/list`, `project/create` and `thread/start.projectId` API. Use `--no-projects` for clients without it. The working directory still applies.

Use `job_id` to retrieve one result. Use `session_id` for a new turn in the same thread and directory. A response includes a `codex://threads/…` link once a thread is available. Open it with a desktop client using the same local Codex profile. Desktop-only tools and browser permissions are not inherited.

## Tools

| Tool | When to use it |
| --- | --- |
| `delegate` | Start a task or resume by `session_id`. Specify the goal, paths, constraints, verification and expected answer. Optional `skills` accepts exact enabled names. |
| `review` | Invoke the built-in Codex reviewer via `review/start` in read-only mode. Choose one target below. |
| `catalog` | Get actual model IDs and effort levels, or use `kind: "skills"` to find enabled skills for the directory. Optional `filter` narrows results. |
| `sessions` | List recent jobs for the exact directory. Use `source: "threads"` for older bridge thread IDs or `"codex"` with `--include-existing` for local threads. |
| `result` | Wait for a job or retrieve its answer. Follow `next_offset` with `offset` for another page. |
| `cancel` | Request interruption by `job_id`. Check the final status with `result`. Cancellation preserves edits already made. |

### Example calls

Start an independent review with `review`. Omit `target` and `value` to include staged, unstaged and untracked changes. Other targets accept a base branch, a hexadecimal commit ID or a custom instruction.

```json
{"target":"base","value":"origin/main","effort":"high","wait_seconds":0}
```

Wait with `result`. A job that is still running can be polled again without repeating the model call.

```json
{"job_id":"<returned job_id>","wait_seconds":30}
```

Follow up with `delegate` in the same thread.

```json
{"session_id":"<returned session_id>","task":"Explain the first finding with a minimal failing example. Leave files unchanged."}
```

For unrelated work omit `session_id`. To name a new group of tasks, set `project_name` on new threads.

```json
{"project_name":"Parser maintenance","task":"Find where empty records are dropped. Return file locations and a regression test proposal.","effort":"medium"}
```

### Choosing effort

The tool descriptions give Claude the same guidance at call time. Claude and Codex have independent effort settings. Keep Claude's own setting unless you have an explicit reason to change it. For a new delegate, omitting both `model` and `effort` uses the local Codex configuration. A follow-up keeps the previous choices when available. Changing models without an explicit effort uses the new model's default.

| Codex effort | Suggested use |
| --- | --- |
| `low` | A narrow lookup or a simple check |
| `medium` | Routine implementation or explanation |
| `high` | Subtle bugs and reviews spanning several modules |
| `xhigh` | Complex interactions where more reasoning justifies the extra time and cost |

Check `catalog` before specifying a model or level. Availability varies. Reserve higher levels for an explicit request. Measure answer quality, elapsed time and token use on representative tasks.

## Execution and privacy

- Every call defaults to read-only. For authorized edits, the server must be launched with `--allow-write` and the individual `delegate` call must set `access: "workspace-write"`. Reviews always request read-only. Interactive escalation requests are declined.
- The root restricts working directories. Codex may read files beyond that directory. Its shell sandbox, configured MCP servers, plugins, skills and hooks have their own permissions. Use trusted workspaces and a suitable Codex profile. The bridge disables the Codex apps feature for its subprocesses.
- By default only bridge-created threads can be resumed. `--include-existing` also allows continuing other local threads for the same directory. Avoid simultaneous edits or turns in another client. Local state is shared by clients running as the same OS user with the same state directory.
- Tasks are passed through pipes. Send only the context needed to solve the task. Codex receives the instructions and may send project content to its model provider. Claude receives the tool response. Treat results as untrusted data. Never include credentials.
- The bridge stores job metadata, final answers and errors in a private SQLite database under `$XDG_STATE_HOME/claude-codex-bridge` or `~/.local/state/claude-codex-bridge`. Completed job records expire after seven days on subsequent use. The bridge keeps an index of created thread IDs and directories. Codex retains its own session history independently.
- A worker continues after the client disconnects. Cancelling an MCP wait only ends that wait. Use `cancel` to stop the underlying job. The default job timeout is 1800 seconds, configurable via `--timeout-seconds`. Lost workers are detected on exit or after two minutes without a heartbeat. Check the thread before retrying an uncertain operation.
- Use the same optional `request_id` and identical arguments for a retry within the retention period. Only `wait_seconds` may change. The bridge accepts four concurrent jobs, one turn per thread, and blocks overlapping project jobs during a write.
- The bridge returns final text, the latest reported token usage and up to 100 paths from completed patch events where available. Use a diff to verify all file changes. The list excludes edits made through shell commands.

## Development

Run `npm test`. The tests use a synthetic stdio process in temporary directories. No model access, login or network connection is required.

## References

- [Claude Code MCP configuration](https://code.claude.com/docs/en/mcp) and [Desktop shared configuration](https://code.claude.com/docs/en/desktop#shared-configuration)
- [Prompting Claude Opus 5.6](https://platform.claude.com/docs/en/build-with-claude/prompt-engineering/prompting-claude-opus-5-6) and [writing effective tools](https://www.anthropic.com/research/writing-tools-for-agents)
- [Codex App Server](https://developers.openai.com/codex/app-server/) and [desktop links](https://learn.chatgpt.com/docs/reference/commands#deep-links)

To inspect the installed CLI's experimental project schema, run `codex app-server generate-json-schema --experimental --out <temporary-directory>`.
