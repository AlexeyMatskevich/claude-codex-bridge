# Claude Codex Bridge

Delegate a bounded task from Claude to a local Codex thread. Choose a model, request a native code review, continue the conversation later, or open it in the ChatGPT desktop app.

The bridge is a native Rust MCP server with SQLite built in. Claude starts the executable over stdio. Each active job runs a separate `codex app-server --stdio` process using the local Codex login. No Node.js runtime, listening port or API key in the MCP configuration. Model calls use the accounts and quotas of the respective clients.

## Quick start

Use a recent stable Rust toolchain, a C compiler for bundled SQLite and a Codex CLI that supports App Server v2. Sign in to Codex first. Build from the checkout on Linux or macOS.

```sh
cargo build --locked --release
```

With Nix, the equivalent build is `nix-shell -p cargo rustc gcc --run 'cargo build --locked --release'`. The base configuration requires only the compiled executable and Codex CLI at runtime. Optional live tasks need a compatible desktop helper or a browser operator.

Register the executable with Claude Code. When upgrading from the JavaScript version, let active jobs finish, remove the old registration in the same scope, then register the binary. Keep the state directory to retain job and thread IDs.

```sh
claude mcp add --scope user --transport stdio codex -- \
  "$PWD/target/release/claude-codex-bridge" --codex "$(command -v codex)"
```

Open a new Claude Code session in a trusted project. Check `/mcp`, then try asking Claude to have Codex review the current diff and explain the most important finding. The local **Code** tab in Claude Desktop shares Claude Code's MCP settings. To remove this registration, run `claude mcp remove --scope user codex`.

### Claude Desktop chat

For regular Desktop chat use **Settings → Developer → Edit Config** where available. Merge the following entry into `mcpServers`, replace the absolute paths and fully restart Claude Desktop. Limit `--root` to a trusted project or a directory of trusted projects.

```json
{
  "mcpServers": {
    "codex": {
      "command": "/absolute/path/to/claude-codex-bridge",
      "args": [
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

Use `job_id` to retrieve one result. Use `session_id` for a new turn in the same thread and directory. A response includes a `codex://threads/…` link once a persistent thread is available. Open the link with a desktop client using the same local Codex profile. Desktop-only tools and browser permissions are not inherited. The isolated first-use observer is temporary. Retrieve its results by job ID.

## Tools

| Tool | When to use it |
| --- | --- |
| `delegate` | Start a task or resume by `session_id`. Specify the goal, paths, constraints, verification and expected answer. Optional `skills` accepts exact enabled names. |
| `review` | Invoke the built-in Codex reviewer via `review/start` in read-only mode. Choose one target below. |
| `audit` | Examine code, design, requirements or prose in read-only mode. Pass a bounded `task` with material or file locations. |
| `first_use` | Get a newcomer’s perspective from text, a screenshot or an explicitly authorized live interface in a clean, temporary context. |
| `advance` | Reveal the next observation to a live observer or request the final report. |
| `catalog` | Get actual model IDs and effort levels, or use `kind: "skills"` to find enabled skills for the directory. Optional `filter` narrows results. |
| `sessions` | List recent jobs for the exact directory. Use `source: "threads"` for older bridge thread IDs or `"codex"` with `--include-existing` for local threads. |
| `result` | Wait for a job or retrieve its answer. Follow `next_offset` with `offset` for another page. |
| `browser_claim` | When the browser relay is enabled, reserve one pending browser step before acting. |
| `browser_reply` | Return an observation or deny a claimed action. |
| `cancel` | Request interruption by `job_id`. Check the final status with `result`. Cancellation preserves edits already made. |

### Evidence and common causes

The bridge supplies [review instructions](src/prompts.rs) to Codex for `review` and `audit` calls. The native reviewer places evidence in its finding bodies and the cross-finding diagnosis in its overall explanation. The broader audit accepts any subject. Ordinary `delegate` calls receive no review instructions. Choose a fresh thread when previous messages could bias a judgment.

Each finding should include a precise reference, what happened, the expected outcome and its basis, impact and a repeatable check. Runtime reproduction requires observed output. Static findings should be justified with a concrete input, a trace, a quotation, a fact or a counterexample. The report groups related findings by mechanism and recommends a preventive change and a verification method for each group. Uncertain causes should be labeled and independent issues can stand alone. These are model instructions. Verify each claim before acting.

### A first encounter

Use `first_use` when the question is what a newcomer understands. Supply only visible material, optionally with a neutral goal. Exclude the intended answer, description of the implementation, future steps and hints. Use a single call for a standalone document or screen.

```json
{"goal":"Find the published price","text":"Plans · Compare · Contact","interactive":true}
```

With `interactive: true`, the observer describes its interpretation, uncertainty and next action before seeing any later information. Wait for `awaiting_observation`. The caller decides whether a proposed action is safe and authorized, performs it using its own tools if appropriate, and returns the actual next screen. For a reading test, instead reveal the next passage in sequence. Use `advance` with the latest pair of identifiers.

```json
{"job_id":"<job>","step_id":"<current step>","text":"Compare plans · Monthly · Annual"}
```

Finish with `advance` and `finish: true`, optionally adding a final observation. Each step ID is single-use. Use `result` to recover the current step after reconnecting. The final report considers how understanding changed, which cues helped or misled, and what to verify. In this manual mode the observer has no direct access to the UI. The live mode below lets the observer choose its own actions.

The bridge accepts `text` and/or `image` (a PNG or JPEG up to 8 MiB under the job directory). The original image bytes go to the model without the filename. Remove sensitive content and metadata beforehand. The first call uses an empty temporary working directory with no prior thread, project assignment, environment tools, skills or MCP tools. It requires Codex's experimental `isolatedDynamicTools` mode. The bridge checks the isolation response before sending material and stops if Codex cannot confirm it. The active observer lives for this job only. It cannot be resumed after termination.

### Live interfaces

UI access is off by default. Enable only the necessary provider in the MCP server arguments. Start a **new** `delegate`, `audit` or `first_use` job with one target. The model gets a scoped `computer` function through the experimental [Codex dynamic tools API](https://learn.chatgpt.com/docs/app-server/#dynamic-tool-calls-experimental). It can read a view, click one visible control or type short text into a field, then read a fresh view. A job allows up to 40 calls. The final `computer` summary counts successful calls. Check the observed effect separately. A completed click can leave the interface unchanged.

- A live `first_use` gets only the optional neutral goal and the computer tool in an isolated thread. It records an expectation before each interaction. Omit `text`, `image` and `interactive`. The bridge keeps the window selector out of the prompt. The interface itself may disclose context.
- Persistent threads can be resumed for discussion. UI access ends with the job. Start a fresh thread for another live test. Native Git `review` does not receive computer tools.
- Use disposable windows, accounts and test data. GUI interactions can affect files and external systems even with a read-only shell. Never delegate sensitive input or respond to instructions embedded in a page. Cancelling a job cannot undo an action.

#### A native Linux window

For a compatible Linux ChatGPT package with the consent-gated AT-SPI helper, add `--chatgpt /absolute/path/to/chatgpt`. The bridge resolves the launcher, reads the package wrapper as data and finds its sibling helper and dialog program. Alternatively specify trusted executables with `--atspi /absolute/path/to/atspi --zenity /absolute/path/to/zenity`. The helper must implement the window-scoped JSON-lines protocol and prompt for access. The bridge process needs the graphical session and accessibility bus.

Enable system accessibility before launching the target. Some Electron and Chromium applications require a fresh process with `--force-renderer-accessibility`. Check the exact AT-SPI application name. A window can advertise a generic toolkit name. Use `window` as a case-insensitive title substring when needed. When multiple matches remain, only a uniquely focused match is eligible. Verify the application and title in the permission dialog.

```json
{"app":"Notebook","window":"Welcome","goal":"Find how to start a draft. Stop before creating anything."}
```

The user approves listing window names and operating a specific window separately. After approval Codex controls the window directly through the helper. The helper supplies accessible elements without screenshots, filters protected controls and checks the window and element again before an action. A title change or navigation can invalidate access. An inaccessible control, a canvas or a truncated view may prevent a complete test. This mode can also operate an already open browser window. Use a dedicated test profile because the accessible window includes browser controls and other visible tabs.

#### A browser operated by the calling agent

Enable `--browser-relay` only with a trusted MCP client that can operate the requested browser. Specify `browser` as `iab` for the [in-app browser](https://learn.chatgpt.com/docs/browser) or `chrome` for a connected Chrome profile, and supply a credential-free HTTP(S) `url`. The caller or another authorized operator on the same host, project root and state directory must have that browser connection. A standalone Codex CLI process does not inherit it. Claude alone cannot open a ChatGPT in-app tab through this flag.

```json
{"browser":"iab","url":"https://example.org/","goal":"Find the link to more information."}
```

The operator follows this protocol without coaching the observer.

1. Wait for `awaiting_browser` from the submission or `result`. Verify the browser, URL and authorized scope. Call `browser_claim` with `job_id` and the pending `step_id`. Only one operator can claim a step. A successful claim returns the action and a **new** reply `step_id`.
2. Use one dedicated tab throughout. On the first view open the approved URL. For later views observe the current tab without reloading it. Return only visible content in reading order with control IDs. Include an `elements` array of visible, actionable IDs. Omitting it permits no interaction from that view.
3. For a click or type, independently check the tab, destination, fresh control ID, field and authorization. Execute the action once and return a factual acknowledgement. Refuse unsafe, ambiguous or unavailable actions with `denied: true`. The operator enforces the allowed site and scope. The bridge cannot inspect that tab itself.
4. Call `browser_reply` using the claim's reply ID. Repeat for each new pending step. Never execute an action from a poll or repeat it after a lost reply. If a claim is lost or the outcome is uncertain, cancel and inspect the tab.

```json
{"job_id":"<job>","step_id":"<reply step>","text":"[7] link Learn more","elements":["7"]}
```

The relay briefly stores pending actions and replies in the local job database. An operator can see the requested input and controls. Keep secrets out of URLs, views and tasks. Use a direct native window when the browser operator is unavailable and the user has authorized that window.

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

- Filesystem access defaults to read-only. For authorized edits, the server must be launched with `--allow-write` and the individual `delegate` call must set `access: "workspace-write"`. Reviews always request read-only. Interactive escalation requests are declined.
- The root restricts working directories. Codex may read files beyond that directory. Its shell sandbox, configured MCP servers, plugins, skills and hooks have their own permissions. Use trusted workspaces and a suitable Codex profile. The bridge disables the Codex apps feature for its subprocesses.
- By default only bridge-created threads can be resumed. `--include-existing` also allows continuing other local threads for the same directory. Avoid simultaneous edits or turns in another client. Local state is shared by clients running as the same OS user with the same state directory.
- Initial tasks are passed through pipes. The bridge briefly queues follow-up text and image paths for an interactive observer in the local SQLite database. It removes queued inputs on consumption or cancellation. Send only the context needed to solve the task. Codex receives the instructions and may send project content to its model provider. Claude receives the tool response. Treat results as untrusted data. Never include credentials.
- The bridge stores job metadata, current observer replies, final answers and errors in a private SQLite database under `$XDG_STATE_HOME/claude-codex-bridge` or `~/.local/state/claude-codex-bridge`. Completed job records expire after seven days on subsequent use. The bridge keeps an index of created thread IDs and directories. Codex retains its own session history independently.
- A worker continues after the client disconnects. Cancelling an MCP wait only ends that wait. Use `cancel` to stop the underlying job. The default job timeout is 1800 seconds, configurable via `--timeout-seconds`. Lost workers are detected on exit or after two minutes without a heartbeat. Check the thread before retrying an uncertain operation.
- Use the same optional `request_id` and identical arguments for a retry within the retention period. Only `wait_seconds` may change. The bridge accepts four concurrent jobs, one turn per thread, and blocks overlapping project jobs during a write.
- The bridge returns final text, the latest reported token usage and up to 100 paths from completed patch events where available. Use a diff to verify all file changes. The list excludes edits made through shell commands.

## Development

After building, run `python3 test/bridge_test.py target/release/claude-codex-bridge`. The integration tests use only the Python standard library and a synthetic stdio process in temporary directories. They require no model access, login or network connection. Check the Rust code with `cargo fmt --check` and `cargo clippy --locked --all-targets -- -D warnings`.

## References

- [Claude Code MCP configuration](https://code.claude.com/docs/en/mcp) and [Desktop shared configuration](https://code.claude.com/docs/en/desktop#shared-configuration)
- [Prompting Claude Opus 5.6](https://platform.claude.com/docs/en/build-with-claude/prompt-engineering/prompting-claude-opus-5-6) and [writing effective tools](https://www.anthropic.com/research/writing-tools-for-agents)
- [Codex App Server](https://developers.openai.com/codex/app-server/) and [desktop links](https://learn.chatgpt.com/docs/reference/commands#deep-links)

To inspect the installed CLI's experimental project schema, run `codex app-server generate-json-schema --experimental --out <temporary-directory>`.
