# TeamAgents

[English](README.md) · [设计决策](docs/DECISIONS.md) · [架构图](docs/architecture.canvas) · [形式化规范](docs/FORMAL_SPEC.md)

TeamAgents 在本地工作区执行编程任务。用 `teamagents chat` 开始交互会话，或用 `teamagents exec TEXT` 提交单个任务。你可以在执行中查看进度、逐项审批编辑和 Shell 命令，也可以指定任务验收时必须通过的命令。

## 安装与启动

TeamAgents 直接在本地宿主机环境中运行工具和 Shell 命令，无需安装系统级沙箱依赖。

从源码安装需要 `rust-toolchain.toml` 指定的 Rust 工具链和 C 编译器（用于编译随包提供的 SQLite）。如果 TeamAgents 已在运行，先等在途工作结束，再在每个运行中的会话里执行 `teamagents stop`，然后更换程序。在源码目录运行 `cargo install --locked --path .` 或 `./install.sh`，把 Cargo 安装目录（通常是 `~/.cargo/bin`）加入 `PATH`，运行 `teamagents version` 确认安装成功。

启动会话守护进程前先选好模型服务，在需要处理的项目目录运行客户端。

**使用 ChatGPT 订阅。** 运行 `teamagents auth login`，用同一台机器上的浏览器打开终端给出的 OpenAI 登录链接，确认授权 TeamAgents 使用订阅额度，然后回到终端运行：

```sh
teamagents auth status
TEAMAGENTS_PROVIDER=chatgpt teamagents chat
```

守护进程通过 OpenAI 的[订阅 Responses API](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference) 调用模型。`TEAMAGENTS_MODEL` 指定初始模型。如果没有指定模型，则自动选择账户目录中的第一个可见模型。同一根任务的工作节点与汇报节点使用提交时锁定的模型服务。账户资格和额度由 OpenAI 决定。授权文件保存在工作区外的 `~/.teamagents-auth/`，`teamagents auth logout` 可清除本机授权。在交互会话（`chat` / TUI）中，可直接运行 `/model provider NAME [MODEL [EFFORT]]` 或在 TUI `/model` 弹窗中选择 `Provider:` 热切换模型服务而无需重启守护进程；独立执行 `TEAMAGENTS_PROVIDER=... teamagents exec` 时若与当前会话服务不一致，仍会拒绝提交以防止误扣费（可用 `/model provider ...` 切换或 `teamagents stop` 后重启）。

**自定义服务商（`providers.json` 与 `teamagents provider`）。** 可在 `${XDG_CONFIG_HOME:-$HOME/.config}/teamagents/providers.json`（或通过 `TEAMAGENTS_PROVIDERS_FILE` 指定路径）中追加自定义 `responses`、`chat_completions` 或 `anthropic` 服务端点。配置文件**只保存凭证环境变量名**（`--api-key-env VAR`），绝不将明文 API 密钥写入磁盘：

```sh
teamagents provider add openrouter --wire chat_completions \
  --base-url https://openrouter.ai/api/v1 \
  --api-key-env OPENROUTER_API_KEY --model openai/gpt-4.1-mini
teamagents provider list                 # 查看内建与自定义服务商及就绪状态
teamagents provider show openrouter      # 查看脱敏后的端点配置
teamagents provider default openrouter   # 设为全局默认（`default auto` 恢复自动优先级）
teamagents provider remove openrouter    # 移除自定义服务商
```

**API 密钥。** 通过密钥管理工具在守护进程的环境中设置凭据。非回环 API 地址需要 HTTPS 和密钥，回环地址允许使用 HTTP 和免密钥访问。

| `TEAMAGENTS_PROVIDER` | API | 凭据 | 端点覆盖变量 |
|---|---|---|---|
| `deepseek` | DeepSeek Responses（默认模型 `deepseek-flash`） | `DEEPSEEK_API_KEY` | `DEEPSEEK_BASE_URL` |
| `api` | OpenAI Chat Completions | `OPENAI_API_KEY` | `OPENAI_BASE_URL` |
| `responses` | OpenAI Responses | `OPENAI_API_KEY` | `OPENAI_BASE_URL` |
| `anthropic` | Anthropic Messages | `ANTHROPIC_API_KEY` | `ANTHROPIC_BASE_URL` |

守护进程优先采用会话中指定的服务商，其次是 `TEAMAGENTS_PROVIDER`，再其次是 `provider default` 配置。均未指定时，先选已配置密钥的 DeepSeek，再选已登录的 ChatGPT 订阅；仅配置 Anthropic 时选 Anthropic，其余情况使用 `api`。

### 在对话中切换服务商、模型和思考强度

| 对话命令 | 作用 |
|---|---|
| `/model` | 查看下一个任务将使用的服务、模型和思考强度（TUI 中打开配置面板）。 |
| `/model providers` / `/provider` | 列出内建与自定义模型服务及其就绪状态。 |
| `/model provider NAME [MODEL [EFFORT]]` | 在运行中的守护进程上热切换当前会话的默认服务商，无需重启（`/model provider default` 恢复默认优先级；等价命令 `/provider use NAME`）。 |
| `/provider add \| show \| remove \| default` | 在对话/TUI 中追加、查看、删除自定义服务商或修改全局默认服务商。 |
| `/model list` | 查询当前服务商可用的模型 ID（ChatGPT 账户目录或 `/models` 接口）。 |
| `/model MODEL [EFFORT]` | 为当前服务商选择模型。省略强度时使用该模型的默认值。如果模型 ID 恰好也是命令名（如 `default`），可用 `/model set MODEL [EFFORT]`。 |
| `/model effort high` | 仅修改思考强度。`/model effort default` 恢复模型默认强度。 |
| `/model default` | 恢复当前服务商的默认模型和默认强度。 |

TeamAgents 接受 `none`、`minimal`、`low`、`medium`、`high`、`xhigh` 和 `max`，每个模型支持的档位由服务商决定。`default` 表示由服务商选择。服务商选择与模型设置按会话及各服务商分别保存，从下一次通过 `chat` 或 `exec` 提交任务时生效；正在运行或已提交的根任务及其子节点、修复节点、最终汇报均锁定使用各自提交时的 `(provider, model, effort)` 快照。

### 交互式 TUI 与纯文本对话

在交互式终端中运行 `teamagents` 或 `teamagents chat [--review] [--plain]` 会直接进入空白的**新会话** TUI（历史会话保留在左侧边栏中可供查看、继续或删除）；使用管道输入、`--json` 或 `--plain` 时回退为纯文本行模式（同样默认开启新会话）。使用 `teamagents tui [--review]` 或 `teamagents resume [TASK_ID]` 可显式启动/恢复 TUI。当查看运行中的非历史根会话时，输入区直接发送消息会作为轮中引导指令（`steer`）注入下一轮请求；输入 `@` 可触发工作区文件模糊补全（`Tab`/`Enter` 插入 `@path`）。Summary 面板会实时显示流式思考/说明、活跃工具、Shell 输出尾部以及 `update_plan` 计划清单。TUI 中快捷键负责导航、布局与直接操作，斜杠命令负责配置与工作流控制：

| 快捷键 | 作用（导航、布局与直接条目操作） |
|---|---|
| `Tab` / `BackTab` | 补全 `/命令` 或 `@文件`，或在焦点面板（输入区、侧栏、详情检查器）间切换 |
| `Ctrl+N` | 切换到空白新会话（也可点击 `+New` 或执行 `/new`） |
| `Ctrl+B` | 显示/隐藏左侧边栏 |
| `Ctrl+P` | 打开待审批队列（`a` 批准，`d` 拒绝） |
| `Alt+1`–`5` / `1`–`5` | 切换检查器标签页（`Summary`、`Evidence`、`Tree`、`Log`、`Board`） |
| `[` / `]` | 切换侧栏视图（`Sessions` 会话 / `Agents` 智能体） |
| `a` / `d` / `r` / `x` | 批准 / 拒绝 / 回复澄清问题 / 取消运行中任务 |
| 连续两次 `Del` | 选中会话后第一次触发删除确认提示，第二次执行删除 |
| `Enter` / `Shift+Enter` | 提交新任务、引导运行中会话或继续唯一叶节点/汇总节点 / 插入换行 |
| `F1` / `Ctrl+Q` | 打开快捷键与命令参考 / 退出 TUI（守护进程继续后台运行） |

互补的 TUI 与对话斜杠命令：`/model`、`/provider`、`/to`、`/check`、`/review [on|off]`、`/review code [REF]`、`/plan TEXT`、`/diff [REF]`、`/steer TEXT`、`/compact`、`/skills`、`/mcp`、`/status`、`/wb`、`/new [TEXT]`、`/answer ROOT_ID TEXT`、`/clear`、`/stop`。

## 项目指令、技能与 MCP 扩展

**项目指令。** 根任务会收到 Git 和环境信息，以及从仓库根目录到工作区逐层读取的项目指令。每层优先读取 `AGENTS.override.md`，其次是 `AGENTS.md`。全局指令来自 `${XDG_CONFIG_HOME:-$HOME/.config}/teamagents/AGENTS.md` 或 `TEAMAGENTS_GLOBAL_INSTRUCTIONS_FILE` 指定的文件。

### 编写与选择技能

每个技能包是一个包含 `SKILL.md` 的目录。例如，`.agents/skills/release-check/SKILL.md` 可以这样写：

```markdown
---
name: release-check
description: 根据项目清单检查发布准备情况。
---
阅读 references/checklist.md，报告尚未完成的事项。
```

运行 `teamagents skills` 可查看名称、完整 ID 和来源路径。在 TUI 中，`/skills` 打开技能选择器，输入 `$` 可补全技能名。仅指定名称时，按以下顺序取第一个匹配项。

1. 从工作区**向上**逐层查找到 Git 根目录，每层先查 `.teamagents/skills/`，再查 `.agents/skills/`。在 Git 仓库外，这一步只查当前工作区。
2. 依次查找 `~/.teamagents/skills/`、`~/.agents/skills/`、`~/.codex/skills/`、`${XDG_CONFIG_HOME:-$HOME/.config}/teamagents/skills/` 和 `/etc/codex/skills/`。设置 `TEAMAGENTS_SKILLS_DIRS` 可以替换这第二组目录，用冒号分隔，先列出的优先。

运行 `teamagents exec '$release-check 检查本次发布'` 可显式选择技能，单引号保留 Shell 中的 `$`。同名技能可用列表中的完整 `$name@hash` 指定。所选技能的指令会进入本轮上下文，各子阶段继承使用权限。如果下一轮仍需该技能，请在 `teamagents continue` 中重新选择。

可选文件 `agents/openai.yaml` 支持 `interface` 展示信息和 `dependencies.tools` 依赖声明。设置 `policy: {allow_implicit_invocation: false}` 可要求用户显式选择。所需的依赖和 MCP 服务须另行安装和注册。

`read_skill` 默认读取 `SKILL.md`，也可指定 `references/checklist.md` 等包内相对路径来读取文本。`run_skill_script` 直接在宿主机以工作区为当前目录运行 `scripts/` 下经过校验的脚本（参数逐项传入），`--review` 同样覆盖脚本执行审批。

### 配置与使用 MCP

守护进程读取 `${XDG_CONFIG_HOME:-$HOME/.config}/teamagents/mcp.json`，可用 `TEAMAGENTS_MCP_FILE` 指定其他文件。请将配置保存在工作区外的可信位置，使用只有一个硬链接的普通文件，路径各级均须避开符号链接。

stdio 服务以当前用户身份在宿主机上运行。查询工具列表就可能启动服务程序。请选择可信的程序和工作目录（`--cwd`），并用 `--env VAR` 按需转发环境变量。Streamable HTTP 请求也从宿主机发出。除回环地址外，端点必须使用 HTTPS。`--bearer-token-env VAR` 和 `--header-env HEADER=VAR` 接受环境变量名。命令、参数和 URL 中请勿填写密钥。

```sh
teamagents mcp add docs --command /opt/bin/docs-mcp --allow-tool search
teamagents mcp add catalog --url https://mcp.example.org/catalog --bearer-token-env CATALOG_TOKEN
teamagents mcp list                    # 只查看配置
teamagents mcp tools docs              # 向服务查询工具列表
teamagents mcp resources catalog       # 列出资源 URI
teamagents mcp templates catalog       # 列出 URI 模板
teamagents mcp read catalog 'docs://guide/install'
```

原生 JSON 示例为 `{"servers":{"docs":{"transport":"stdio","command":"/opt/bin/docs-mcp"}}}`。导入 Codex TOML 前先检查文件，再运行 `teamagents mcp import-codex ~/.codex/config.toml`。导入只读取 `[mcp_servers]`，将校验通过的条目复制到原生配置。名称冲突、不支持的服务设置、内联的 `env` 或 `http_headers` 都会使整次导入失败。TOML 中的相对 `cwd` 以源文件所在目录为基准。项目内的 MCP 配置必须显式选用。

```toml
[mcp_servers.handbook]
url = "https://mcp.example.org/handbook"
env_http_headers = { X-Tenant = "HANDBOOK_TENANT" }
enabled_tools = ["search"]
tool_timeout_sec = 45
```

**HTTP 服务的 OAuth 登录。** 为端点选择 OAuth 时，省略 bearer 令牌及 `Authorization` 请求头的环境变量。如果服务已分配公共客户端 ID，在 `mcp add` 时传入 `--oauth-client-id ID`。否则，登录需要服务支持动态注册公共客户端。运行 `teamagents mcp login NAME`，在同一台机器上用浏览器打开终端给出的 URL。登录采用授权码、PKCE 和回环回调。本机授权按服务保存在 `~/.teamagents-auth/mcp/` 下。如果签发方提供刷新令牌，客户端可续期。`teamagents mcp logout NAME` 删除本机授权，远端撤销授权请使用签发方提供的功能。

工作节点可以直接使用获准的工具（如 `mcp__docs__search`），也可通过 `mcp_list` 和 `mcp_call` 发现和调用工具。`mcp_resources` 列出资源或 URI 模板，`mcp_read_resource` 读取指定 URI。`--deny-tool` 优先于 `--allow-tool`。若启用的服务不可用时应让工具发现失败，可在添加服务时传入 `--required`。`teamagents mcp disable NAME` 与 `teamagents mcp enable NAME` 可禁用和重新启用服务。

`--review` 要求逐项审批模型请求的 MCP 工具调用。更改服务配置后，该服务尚待执行的调用会失效，新发起的请求使用新配置。如果请求发出后未能收到回执，请先检查服务端是否已经执行，再决定是否授权另一次调用。

## 提交任务并验证结果

新任务默认无人值守，`exec` 等待最终报告或澄清问题。在 `exec`、`continue` 或 `review` 中添加 `--jsonl` 可逐行接收 `submitted`、`live`、`plan`、`input`、`approval`、`timeout`、`completed` 事件。用 `--check` 指定验收命令。

```sh
teamagents exec --check 'test "$(sh greet.sh Ada)" = "Hello, Ada!"' \
  '修复 greet.sh，让它按传入的名字问候用户。'
```

**一轮任务如何运行。** 每个阶段可以自行结束，也可以通过一次 `handoff` 把工作分给 1 至 64 个子阶段并结束自身。同一成员在每轮至多承担一个阶段。同级叶节点可在根任务的白板上交换笔记（`teamagents whiteboard ROOT_ID` 或 `/wb`）。单个终结叶节点直接给出结果。多个叶节点则交由汇总节点读取各自的报告和白板快照。白板内容属于未经验证的协作笔记。`teamagents continue TASK_ID TEXT` 将唯一叶节点或汇总节点提升为下一轮子树的根。

**提及叶节点。** 模型可以在 `wb_write` 中添加 `"mentions":["@tests"]` 提醒特定节点，或用 `["@all"]` 提醒本轮其他所有活动叶节点。`wb_read` 会列出可提及的对象和任务 ID。接收者在下一次模型回合看到提醒，即使正在通过 `wb_wait` 等待另一个键也可以被唤醒。白板内容对整棵树可见。在 CLI 或 `/wb` 中可重复使用 `--mention` 指定多个接收者：

```sh
teamagents wb ROOT_ID set contract:api '响应字段为 items。' --mention @tests
```

**复核内容是否过期。** 新条目标记为 `up-to-date`。发布节点主动执行 `wb_read` 或 `wb_write` 时，需逐条判断自己发布的内容是否仍然有效。第一次判为 `outdated` 时保留条目并显示 `1/2`。若内容未变，发布者在下一次主动访问时再次判为 `outdated`，才会删除。中间一次访问漏评该条，连续计数就会中断。判为 `up-to-date` 或内容发生变更时清零。分批补交判断、收到提及、等待白板和用户通过 CLI 查看白板都不增加计数。用 `set` 替换条目后，由新的写入者负责复核。`append` 和 `resolve` 保留原发布者。发布节点已结束或内容由用户发布时，条目保留到显式修改或删除。

**怎样判定验收成功。** `--check` 授权执行当前轮次你指定的原样命令。所有执行分支结束后，带检查的轮次须通过该命令才能最终成功结算（多叶节点时须先通过检查，再交由汇总节点生成报告）。检查失败时，运行时可以把诊断交给新的阶段来修复问题。**单轮内包括首次执行在内，检查最多运行十次**。未指定 `--check` 时，即使模型主动运行的命令成功，`verification` 仍为 `not_requested`。

**跟踪根任务并回答问题。** `exec --detach --json` 立即返回根任务 ID。`exec --timeout SECONDS` 只限制客户端等待时间。重新连接时使用同一会话和工作区。如果缺少必要信息，首个执行阶段可以在调用工具或分派前向你提问。`exec` 会打印问题并以非零状态码退出，收到答复后任务才会继续。例如，它询问该实现哪种问候语时，可以用根任务 ID 查看问题并作答。

```sh
teamagents status ROOT_ID --json
teamagents answer ROOT_ID '请使用完整的问候语。'
teamagents whiteboard ROOT_ID set contract:greeting '按第一个参数的名字输出问候语。'
```

`teamagents status ROOT_ID` 显示整次运行的状况。有分支时，它会用树形结构列出各阶段的状态、协同白板内容和任务 ID。在 JSON 中，`status` 表示整体状态，`stage_status` 表示首个阶段的状态，可能已是 `done`。`tree_nodes` 列出各阶段，`leaf_results` 包含叶子状态及报告，`whiteboard_seq` / `whiteboard` 展示协同白板条目，`subtree_receipts` 列出实际操作的回执摘要。用 `teamagents status TASK_ID` 查看阶段证据。结果较大时，用 `teamagents evidence TASK_ID [CURSOR]` 分页读取完整记录。验收回执标明操作、任务、根任务和轮次。

用 `teamagents steer TASK_ID TEXT` 引导正在运行的任务，`teamagents compact TASK_ID` 压缩历史，`teamagents resume TASK_ID` 重新连接。`teamagents diff` 显示工作区变更，`teamagents review` 发起代码审查。两者均支持 `--base REF` 或 `--commit SHA`。

离开对话或等待超时后，任务仍会运行。`cancel TASK_ID` 请求取消任务，`delete ROOT_ID` 删除已结束或空闲的任务树及其白板，`stop` 关闭空闲的守护进程并保留会话。运行 `teamagents help` 查看全部命令和选项。

**如需逐项审批模型请求的 shell 命令或文件编辑**，使用 `teamagents exec --review '…'` 或 `teamagents chat --review`。子任务继承根任务的策略。在同一会话中用 `teamagents tasks` 查找待审批任务，用 `teamagents status TASK_ID` 阅读具体操作，再将该操作的 `approval_id` 传给 `teamagents approve APPROVAL_ID` 或 `teamagents deny APPROVAL_ID`。`--check` 指定的原样命令已在提交时获得授权。

在 `--jsonl` 模式下，等待任务的客户端会为观察到的每个待审批操作发出一条 `approval` 事件，子阶段也包括在内。`id` 是根任务 ID，`task_id` 是操作所在阶段的 ID。安装 `jq` 后，在第一个终端运行下面的第一条命令。在使用同一工作区和会话的第二个终端里，等审批事件出现后列出事件，粘贴要审阅的操作 ID。

```sh
teamagents exec --review --jsonl '运行 `git status --short` 并汇报输出。' > review.jsonl

jq -c 'select(.type == "approval") | {task_id, approval_id, action}' review.jsonl
IFS= read -r approval_id
event=$(jq -c --arg id "$approval_id" 'select(.type == "approval" and .approval_id == $id)' review.jsonl)
if [ -n "$event" ]; then
  task_id=$(printf '%s\n' "$event" | jq -r '.task_id')
  teamagents status "$task_id"
  printf '%s\n' "$event" | jq '.action'
fi
```

核对选中的操作后，在同一终端批准它。

```sh
teamagents approve "$approval_id"
```

## 本地宿主机访问与工具边界

TeamAgents 直接在本地宿主机环境中运行工具和 Shell 命令（不启用系统沙箱），默认以项目工作区作为工作目录，并继承宿主机的完整环境变量（`PATH`、`HOME`、本地工具链、Git、SSH 与网络）。

`read_file`、`edit_lines`、`edit_file`、`apply_patch`、`list_dir` 与 `grep_files` 支持工作区相对路径、绝对路径及 `~/...` 路径，并可直接访问符号链接与 `.git` 目录。`read_file` 默认输出每页 400 行 / 32 KiB 的 `LINE:HASH|` 行哈希锚点分页内容（`line_numbers:false` 返回上限 8 MiB 的原始文本）；`edit_lines` 按行哈希锚点执行原子批编辑，`edit_file`（支持 `replace_all`）与 `apply_patch` 单文件上限 8 MiB 并采用原子写回；`grep_files` 支持 `regex`（需要 `PATH` 中有 `rg`；字面量搜索无需 `rg`）、`context`（0–5）、`files_only` 与 `rg` 快速路径，`list_dir` 支持 `glob` 过滤。

Shell 命令支持模型自选 `timeout_ms`（`100..=600_000` 毫秒，默认 60 秒；超时返回 `exit 124` 及部分输出），在退出或超时时清理整个进程组，清理 ANSI 控制序列，并对 stdout / stderr 采用各流 128 KiB 的首尾保留中间截断（前 64 KiB + 后 64 KiB），输出截断后命令仍可继续运行。

**处理不可信输入时请启用 `--review`。** Shell 与文件工具拥有当前宿主机用户的完整本地文件、凭据与网络访问权限。需要逐项把关时，请传入 `--review` 对模型请求的 Shell 命令、文件修改、技能脚本及 MCP 工具调用执行逐项审批。

## 会话与运行时边界

`--workspace DIR` 选择工作区，默认使用当前目录。其规范路径决定会话位置 `${XDG_STATE_HOME:-$HOME/.local/state}/teamagents-swarm/sessions/<workspace-hash>`，也可以用 `--session DIR` 指定会话目录。重新连接时沿用同一对路径。会话目录必须由当前用户所有，不允许组或其他用户写入，也不能与工作区重叠。

模型轮数和会话成员数均无限制，并发数默认也不限。如需控制资源占用，可在守护进程启动前将 `TEAMAGENTS_MAX_MODEL_JOBS`（模型调用）或 `TEAMAGENTS_MAX_SHELL_JOBS`（Shell 及验收命令）设为正整数。等待审批或白板更新的节点不占用这两类执行名额。完整数值见[当前运行时边界](docs/DECISIONS.md)。

每个会话只有一个守护进程写 SQLite，使用 WAL 和 `synchronous=FULL`。已启动的工具如果没有持久化结果，其效果未知，守护进程不会自动重放。开始新任务前请检查工作区及可能发生的外部操作。取消任务不会撤销已有操作，也不能证明命令已经停止。模型调用次数和并发数都不等同于 token 费用上限。

开发时，`make build` 生成 `target/debug/teamagents`，`make fmt` 格式化代码，`make check` 检查格式、运行 Clippy 和测试。`make package` 在 `target/dist/` 生成当前主机的二进制压缩包及 `SHA256SUMS`。
