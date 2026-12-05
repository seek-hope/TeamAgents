# TeamAgents

[中文](README.zh-CN.md) · [Design decisions](docs/DECISIONS.md) · [Architecture diagram](docs/architecture.canvas) · [Formal specification](docs/FORMAL_SPEC.md)

TeamAgents runs coding tasks in a local workspace. Start with `teamagents chat` for an interactive session or `teamagents exec TEXT` for a single task. You can inspect the work as it runs, approve individual edits and shell commands, and require a command to pass before accepting the result.

## Install and start

TeamAgents executes tools and shell commands directly in your local host environment with no OS sandbox dependencies.

To build from source, use the pinned Rust toolchain and a C compiler for bundled SQLite. If TeamAgents is already running, let in-flight work finish and run `teamagents stop` in each running session before replacing the binary. From the checkout, run `cargo install --locked --path .` or `./install.sh`. Add Cargo's installation directory (usually `~/.cargo/bin`) to `PATH` and run `teamagents version` to check the installation.

Choose a model provider before starting the session daemon. Run the client in the project directory you want to work on.

**ChatGPT subscription.** Run `teamagents auth login` and open the printed OpenAI URL in a browser on the same machine. Approve plan usage for TeamAgents and return to the terminal. Then run:

```sh
teamagents auth status
TEAMAGENTS_PROVIDER=chatgpt teamagents chat
```

The daemon uses OpenAI's [subscription Responses API](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference). `TEAMAGENTS_MODEL` sets the initial model. With no selection, the daemon chooses the first visible model for your account. All workers and the reporter share the root's selected provider. Account eligibility and usage limits are set by OpenAI. TeamAgents keeps local authorization in `~/.teamagents-auth/`, outside the workspace. Use `teamagents auth logout` to remove local authorization. Inside an interactive session (`chat` / TUI), you can switch providers live without stopping the daemon via `/model provider NAME [MODEL [EFFORT]]` (or the `Provider:` bar in the `/model` dialog); standalone `TEAMAGENTS_PROVIDER=... teamagents exec` still refuses mismatches unless acknowledged or cleared with `teamagents stop` for billing safety.

**Custom providers (`providers.json` & `teamagents provider`).** You can register additional OpenAI Responses, OpenAI Chat Completions, or Anthropic Messages endpoints in `${XDG_CONFIG_HOME:-$HOME/.config}/teamagents/providers.json` (`TEAMAGENTS_PROVIDERS_FILE` overrides the path). Configuration files store only credential **environment variable names** (`--api-key-env VAR`), never raw API keys:

```sh
teamagents provider add openrouter --wire chat_completions \
  --base-url https://openrouter.ai/api/v1 \
  --api-key-env OPENROUTER_API_KEY --model openai/gpt-4.1-mini
teamagents provider list                 # inspect configured + built-in readiness
teamagents provider show openrouter      # show redacted endpoint settings
teamagents provider default openrouter   # set global default (or `default auto`)
teamagents provider remove openrouter    # remove a custom entry
```

**API keys.** Set credentials in the daemon environment through your secret manager. Non-loopback API endpoints require HTTPS and an API key. A loopback endpoint can use HTTP without a key.

| `TEAMAGENTS_PROVIDER` | API | Credential | Endpoint override |
|---|---|---|---|
| `deepseek` | DeepSeek Responses (default model `deepseek-flash`) | `DEEPSEEK_API_KEY` | `DEEPSEEK_BASE_URL` |
| `api` | OpenAI Chat Completions | `OPENAI_API_KEY` | `OPENAI_BASE_URL` |
| `responses` | OpenAI Responses | `OPENAI_API_KEY` | `OPENAI_BASE_URL` |
| `anthropic` | Anthropic Messages | `ANTHROPIC_API_KEY` | `ANTHROPIC_BASE_URL` |

A session provider override takes precedence. Otherwise the daemon uses `TEAMAGENTS_PROVIDER`, then the configured `provider default`. With neither set it selects DeepSeek when its key is present, then a signed-in ChatGPT subscription, then Anthropic in an Anthropic-only environment, falling back to `api`.

### Switch provider, model and reasoning effort in chat

| Chat command | Effect |
|---|---|
| `/model` | Show the provider, model selection and reasoning effort for the next task (or open the `/model` selector in TUI). |
| `/model providers` / `/provider` | List available built-in and custom providers with readiness status. |
| `/model provider NAME [MODEL [EFFORT]]` | Switch the session's active provider live without restarting the daemon (`/model provider default` clears the session override; alias `/provider use NAME`). |
| `/provider add \| show \| remove \| default` | Add, inspect, remove, or set default custom providers inside chat/TUI. |
| `/model list` | Query visible model IDs from the active provider (ChatGPT catalog or `/models` API endpoint). |
| `/model MODEL [EFFORT]` | Choose a model for the active provider. Omitting the effort uses that model's default. Use `/model set MODEL [EFFORT]` for an ID such as `default` that also names a command. |
| `/model effort high` | Change only the effort. `/model effort default` restores the model's default. |
| `/model default` | Restore the active provider's default model and reasoning effort. |

TeamAgents accepts `none`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`. Each model supports its own subset. `default` lets the provider choose. Provider choice and model/effort overrides are saved per session (and per provider) and take effect on the next `chat` or `exec` submission. In-flight or settled roots keep the provider, model and effort snapshot captured at submission for all children, repair stages, and the final reporter.

### Interactive TUI and plain chat

Running `teamagents` or `teamagents chat [--review] [--plain]` on an interactive terminal opens the TUI directly into a blank **New Session** (previous sessions stay accessible in the sidebar); piped input, `--json`, or `--plain` uses the line-oriented chat REPL (also starting in a fresh session). Use `teamagents tui [--review]` (or `teamagents resume [TASK_ID]`) to open or resume in the TUI. While a non-legacy root session is running in the TUI, typing plain text in the composer queues mid-turn steering guidance (`steer`), and typing `@` opens fuzzy workspace file completion (`Tab`/`Enter` inserts `@path`). Live reasoning/commentary, active tools, streaming shell tails, and `update_plan` checklists update continuously in the Summary inspector. Shortcuts handle navigation, layout, item actions, and exit, while `/` commands configure workflows without overlap:

| Shortcut | Action (navigation, layout & direct item control) |
|---|---|
| `Tab` / `BackTab` | Complete `/` command or `@file`, or cycle focus (`Composer`, `Sidebar`, `Inspector`) |
| `Ctrl+N` | Switch to a blank New Session (or click `+New` / run `/new`) |
| `Ctrl+B` | Toggle sidebar rail |
| `Ctrl+P` | Open pending approvals queue (`a` approve, `d` deny) |
| `Alt+1`–`5` / `1`–`5` | Switch inspector tabs (`Summary`, `Evidence`, `Tree`, `Log`, `Board`) |
| `[` / `]` | Switch sidebar tabs (`Sessions`, `Agents`) |
| `a` / `d` / `r` / `x` | Approve / deny / reply clarification / cancel selected task |
| `Del` ×2 | Arm and confirm deleting the selected root session (idle/settled only) |
| `Enter` / `Shift+Enter` | Submit prompt, steer running root, continue settled leaf/summarizer, or insert newline |
| `F1` / `Ctrl+Q` | Open reference sheet / leave TUI (daemon keeps running) |

Complementary TUI & chat slash commands: `/model`, `/provider`, `/to`, `/check`, `/review [on|off]`, `/review code [REF]`, `/plan TEXT`, `/diff [REF]`, `/steer TEXT`, `/compact`, `/skills`, `/mcp`, `/status`, `/wb`, `/new [TEXT]`, `/answer ROOT_ID TEXT`, `/clear`, and `/stop`.

## Workspace instructions, skills, and MCP

**Project instructions.** The root task receives Git/environment context and project instructions from the repository root down to the workspace. At each level, `AGENTS.override.md` takes precedence over `AGENTS.md`. Global instructions come from `${XDG_CONFIG_HOME:-$HOME/.config}/teamagents/AGENTS.md` or the file selected by `TEAMAGENTS_GLOBAL_INSTRUCTIONS_FILE`.

### Package and select a skill

A skill is a directory containing `SKILL.md`. For example, `.agents/skills/release-check/SKILL.md` could contain:

```markdown
---
name: release-check
description: Review a release against the project's checklist.
---
Read references/checklist.md and report any missing items.
```

Run `teamagents skills` to see names, qualified IDs and source paths. In the TUI, `/skills` opens a picker and `$` completes skill names in the composer. For a bare name, the first match wins.

1. From the workspace **up** to the Git root, `.teamagents/skills/` then `.agents/skills/` at each level. Outside Git, only the workspace is searched at this step.
2. `~/.teamagents/skills/`, `~/.agents/skills/`, `~/.codex/skills/`, `${XDG_CONFIG_HOME:-$HOME/.config}/teamagents/skills/`, then `/etc/codex/skills/`. Setting `TEAMAGENTS_SKILLS_DIRS` replaces this second group with the colon-separated directories you specify, in order.

Use `teamagents exec '$release-check review this release'` to select the skill explicitly. Single quotes preserve `$` in the shell. For duplicate names, use the full `$name@hash` shown in the listing. The selected instructions enter the round's context and descendant stages inherit permission to use the skill. Select it again in `teamagents continue` if the next round needs it.

The optional `agents/openai.yaml` accepts `interface` metadata, `dependencies.tools` declarations, and `policy: {allow_implicit_invocation: false}` to require explicit selection. Install dependencies and register any needed MCP servers separately.

`read_skill` loads `SKILL.md` by default or a relative text file such as `references/checklist.md`. `run_skill_script` runs a validated file under `scripts/` with separate arguments directly on the local host (with the workspace as working directory), and `--review` covers script execution.

### Configure and use MCP

The daemon reads `${XDG_CONFIG_HOME:-$HOME/.config}/teamagents/mcp.json`. `TEAMAGENTS_MCP_FILE` selects a different file. Use a trusted, single-link regular file outside the workspace, with no symlinks in its path.

Stdio servers run as your host user. Discovery alone can start the program. Choose a trusted executable and working directory (`--cwd`), and forward only the environment variables it needs (`--env VAR`). Streamable HTTP requests also originate on the host. Use HTTPS except on loopback. `--bearer-token-env VAR` and `--header-env HEADER=VAR` take environment variable names. Keep secrets out of commands, arguments and URLs.

```sh
teamagents mcp add docs --command /opt/bin/docs-mcp --allow-tool search
teamagents mcp add catalog --url https://mcp.example.org/catalog --bearer-token-env CATALOG_TOKEN
teamagents mcp list                    # inspect config without connecting
teamagents mcp tools docs              # query the server's tools
teamagents mcp resources catalog       # list resource URIs
teamagents mcp templates catalog       # list URI templates
teamagents mcp read catalog 'docs://guide/install'
```

A native JSON entry looks like `{"servers":{"docs":{"transport":"stdio","command":"/opt/bin/docs-mcp"}}}`. To import Codex TOML, inspect the file first, then run `teamagents mcp import-codex ~/.codex/config.toml`. Import reads only `[mcp_servers]` and copies validated entries into the native config. A name collision, unsupported server setting or inline `env`/`http_headers` value rejects the whole import. A relative `cwd` in TOML resolves against the source file's directory. TeamAgents does not auto-load project MCP configs.

```toml
[mcp_servers.handbook]
url = "https://mcp.example.org/handbook"
env_http_headers = { X-Tenant = "HANDBOOK_TENANT" }
enabled_tools = ["search"]
tool_timeout_sec = 45
```

**OAuth for an HTTP server.** Register the endpoint without a bearer or `Authorization` header environment variable. If the service issued a public client ID, pass `--oauth-client-id ID` to `mcp add`. Otherwise the server must support dynamic public-client registration for login. Run `teamagents mcp login NAME` and open the printed URL on the same machine. Login uses an authorization code with PKCE and a loopback callback. Grants are kept per server under `~/.teamagents-auth/mcp/` and can be refreshed when the issuer supplies a refresh token. `teamagents mcp logout NAME` removes the local grant. Use the issuer's controls for remote revocation.

Workers can receive permitted tools directly (for example, `mcp__docs__search`) or use `mcp_list` and `mcp_call`. `mcp_resources` lists resources or URI templates, and `mcp_read_resource` reads a URI. `--deny-tool` takes precedence over `--allow-tool`. Add `--required` if discovery should fail when that enabled server is unavailable. Use `teamagents mcp disable NAME` and `teamagents mcp enable NAME` to change its availability.

With `--review`, each model-requested MCP tool call needs approval. Changing the server config invalidates an outstanding call for that server. A fresh request captures the new settings. If the reply is lost after dispatch, inspect the server for side effects before authorizing another call.

## Submit work and verify the result

New tasks run unattended. `exec` waits for a final report or a clarification question. Add `--jsonl` to `exec`, `continue`, or `review` to stream `submitted`, `live`, `plan`, `input`, `approval`, `timeout`, and `completed` events. Use `--check` to supply an acceptance command.

```sh
teamagents exec --check 'test "$(sh greet.sh Ada)" = "Hello, Ada!"' \
  'Fix greet.sh so it greets its argument by name.'
```

**How a round runs.** Each stage can finish or hand off assignments to 1–64 children. A handoff closes the sender. Each member takes at most one stage per round. Sibling leaves can exchange notes on the root’s whiteboard (`teamagents whiteboard ROOT_ID` or `/wb`). A single terminal leaf supplies the result directly. Multiple leaves feed a summarizer that reads their reports and a whiteboard snapshot. Treat those notes as unverified. `teamagents continue TASK_ID TEXT` promotes the sole leaf or summarizer to root of the next round.

**Mention a leaf.** Agents can add `"mentions":["@tests"]` to `wb_write`, or use `["@all"]` for all other active leaves in the current round. `wb_read` lists eligible recipients and their task IDs. A mention alerts the recipient on its next model turn and can wake an unrelated `wb_wait`. Board entries remain visible to the whole tree. From the CLI or `/wb`, repeat `--mention` to address several leaves:

```sh
teamagents wb ROOT_ID set contract:api 'The response field is items.' --mention @tests
```

**Review board freshness.** New entries are `up-to-date`. On an explicit `wb_read` or `wb_write`, the publishing node checks its entries and returns a judgment for each version. One `outdated` judgment leaves the entry on the board as `outdated` (1/2). A second `outdated` judgment on the publisher’s next explicit visit deletes the entry if the content is unchanged. Skipping the entry on an intervening visit breaks the sequence. An `up-to-date` judgment or a content change resets the count. Completing a review in batches, receiving a mention, waiting and reading the board from the CLI do not advance the count. Replacing an entry with `set` transfers review responsibility to the writer. `append` and `resolve` preserve the publisher. An inactive publisher’s entries and user-authored entries remain until explicitly changed or deleted.

**What counts as verified.** `--check` authorizes the exact shell command you supplied for the active round. Once execution leaves finish, a checked round must pass that command before settling (with 2+ leaves, before the summarizer writes the report). A failed check can start a new repair stage with the diagnostics. The limit is **ten check attempts total** per round. Without `--check`, even a successful model-requested shell command leaves `verification` set to `not_requested`.

**Follow a root or answer a question.** Use `exec --detach --json` to get the root ID immediately. `exec --timeout SECONDS` limits only the client's wait. To reconnect, use the same session and workspace. The first stage can ask for a missing decision before it uses tools or hands off. `exec` prints the question and exits with a nonzero status. Work resumes when you answer. For example, if the agent asks which greeting to implement, inspect the root and reply.

```sh
teamagents status ROOT_ID --json
teamagents answer ROOT_ID 'Use the long greeting.'
teamagents whiteboard ROOT_ID set contract:greeting 'Greet first argument by name.'
```

`teamagents status ROOT_ID` shows the whole run, including a tree outline with stage statuses, whiteboard state, and task IDs once it branches. In JSON, `status` is the aggregate outcome and `stage_status` tracks the first stage, which may already be `done`. `tree_nodes` lists the stages, `leaf_results` contains leaf statuses and reports, `whiteboard_seq` / `whiteboard` show collaborative entries, and `subtree_receipts` indexes observed operations. Inspect `teamagents status TASK_ID` for a stage’s evidence. For large results use `teamagents evidence TASK_ID [CURSOR]` to retrieve the full record in pages. Verification receipts identify the operation, task, root and round.

Use `teamagents steer TASK_ID TEXT` to guide active work, `teamagents compact TASK_ID` to compact its history, or `teamagents resume TASK_ID` to reconnect. `teamagents diff` shows workspace changes and `teamagents review` starts a code review. Both accept `--base REF` or `--commit SHA`.

Leaving chat or timing out keeps the task running. `cancel TASK_ID` requests cancellation, `delete ROOT_ID` removes a settled or idle tree and its board, and `stop` closes an idle daemon while keeping the session. Run `teamagents help` for all commands and flags.

**To review each model-requested shell command or edit**, submit with `teamagents exec --review '…'` or start `teamagents chat --review`. Children inherit the root's policy. In the same session, use `teamagents tasks` to find pending work, then `teamagents status TASK_ID` to read the proposed operation. Pass its `approval_id` to `teamagents approve APPROVAL_ID` or `teamagents deny APPROVAL_ID`. The exact `--check` command was authorized at submission.

A `--jsonl` waiter emits one `approval` event per observed operation, including child operations. `id` identifies the root and `task_id` identifies the stage. With `jq` installed, run the first command in one terminal. In a second terminal using the same workspace and session, wait for an approval event, list the events, then paste the ID of the operation you want to inspect.

```sh
teamagents exec --review --jsonl 'Run `git status --short` and report its output.' > review.jsonl

jq -c 'select(.type == "approval") | {task_id, approval_id, action}' review.jsonl
IFS= read -r approval_id
event=$(jq -c --arg id "$approval_id" 'select(.type == "approval" and .approval_id == $id)' review.jsonl)
if [ -n "$event" ]; then
  task_id=$(printf '%s\n' "$event" | jq -r '.task_id')
  teamagents status "$task_id"
  printf '%s\n' "$event" | jq '.action'
fi
```

After reviewing the selected action, approve it from the same terminal.

```sh
teamagents approve "$approval_id"
```

## Local host access and tool bounds

TeamAgents runs tools and shell commands directly in your local host environment (with no OS sandbox), using the project workspace as the default working directory and inheriting your host environment variables (`PATH`, `HOME`, toolchains, Git, SSH, and network access).

`read_file`, `edit_lines`, `edit_file`, `apply_patch`, `list_dir`, and `grep_files` resolve paths relative to the workspace as well as absolute paths and `~/...` paths, and can follow symlinks and access `.git` directly. `read_file` defaults to `LINE:HASH|` anchored lines capped at 400 lines / 32 KiB per page (`line_numbers:false` reads raw text up to 8 MiB). `edit_lines` applies atomic hash-anchored line edits, `edit_file` (`replace_all` supported) and `apply_patch` handle files up to 8 MiB atomically, `grep_files` supports `regex` (requires `rg` on `PATH`; literal search works without it), `context` (0–5), `files_only`, and an `rg` fast-path, and `list_dir` supports `glob` filtering.

Shell commands accept an optional model-specified `timeout_ms` (`100..=600_000`, default `60s`; timeouts report `exit 124` and partial output), terminate their process group on exit or timeout, strip ANSI escapes, and apply middle truncation to stdout/stderr at 128 KiB per stream (`64 KiB` head + `64 KiB` tail) without aborting on large output.

**Use `--review` when working with untrusted inputs.** Shells and file tools have full local user access to the filesystem, credentials, and network. Pass `--review` to require per-operation approval before executing model-requested shell commands, edits, skill scripts, or MCP tool calls.

## Sessions and runtime bounds

`--workspace DIR` selects the project (default: current directory). Its canonical path selects a session under `${XDG_STATE_HOME:-$HOME/.local/state}/teamagents-swarm/sessions/<workspace-hash>`. `--session DIR` overrides that location. Use the same pair of paths to reconnect. The session directory must be owned by you, must not be group- or world-writable, and cannot overlap the workspace.

Model turns and session members are unlimited. Concurrent execution is also unlimited by default. To limit resource use, set either `TEAMAGENTS_MAX_MODEL_JOBS` (model calls) or `TEAMAGENTS_MAX_SHELL_JOBS` (shell commands and verification checks) to a positive integer before starting the daemon. A node waiting for approval or a whiteboard update uses neither slot. See [current runtime bounds](docs/DECISIONS.md).

One daemon writes each session's SQLite database with WAL and `synchronous=FULL`. If a started tool lacks a durable result, its outcome is unknown. Inspect the workspace and any external effects before starting new work. The daemon never replays an unknown operation. Cancellation cannot undo effects or prove that a command stopped. Call counts and concurrency do not bound token charges.

For development, `make build` builds `target/debug/teamagents`, `make fmt` formats the crate, and `make check` runs format checks, Clippy and tests. `make package` writes a host binary archive and `SHA256SUMS` under `target/dist/`.
