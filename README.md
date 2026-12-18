# ccc

`ccc` runs an *agent type* as a one-shot subprocess on Claude Code, Codex or
Goose. The
caller names the type; `ccc` decides the harness, the model, the reasoning
effort and — for Claude — which account to spend, from live usage data, if you
have more than one account. Goose runs agents on self-hosted models, confined
to the directories and subagents the operator grants (see
[Goose](#goose)).

This allows both Claude Code and Codex to invoke one another as subagents,
without even knowing which they're invoking. And for those who are juggling
multiple Claude subscription accounts, it allows one long-running workflow to
balance subagents between different accounts on the fly, based on current quota
levels and window reset deadlines in each account.

```
ccc run    <agent-type> [--cwd DIR] [--prompt-file F] [--profile NAME] [--harness claude|codex|goose]
           [--cache-ttl 5m|1h] [--allow-read DIR]... [--allow-write DIR]... [--allow-exec DIR]... [--json] [PROMPT | -]
ccc resume <session-id | trace-prefix> [--fork] [--prompt-file F] [--profile NAME] [--cache-ttl 5m|1h] [--json] [PROMPT | -]
ccc status [--trace PREFIX] [--json]
ccc kill   <TARGET>... [--all] [--trace PREFIX] [--now] [--grace SECS] [--no-wait] [--json]
ccc which  <agent-type> [--harness H] [--json]
ccc launch <agent-type> [--cwd DIR] [--profile NAME [--force-unbudgeted]] [--harness H] [--cache-ttl 5m|1h] [--allow-read|--allow-write|--allow-exec DIR]... [-- harness args...]
ccc launch --resume <session-id | trace-prefix> [--fork] [--profile NAME [--force-unbudgeted]] [--cache-ttl 5m|1h] [-- harness args...]
ccc launch [--cwd DIR] [--profile NAME [--force-unbudgeted]] [--model M] [--effort E] [--cache-ttl 5m|1h] [-- harness args...]
ccc log    [TRACE-PREFIX | --latest] [--flat] [--verbose] [--json]
```

For ready-made multi-agent workflows on top of `ccc` — a review chain that
designs, implements and reviews a change, and a TODO triage/burndown pair — see
[ccc-agentgen](https://github.com/rnortman/ccc-agentgen).

## Install

Requirements:

- **Linux.** Process management reads `/proc`; `ccc` builds on other Unix
  systems, but there process liveness can remain unknown (see [Process
  management](#process-management)).
- **A Rust toolchain** ([rustup](https://rustup.rs)). The project builds and
  tests with the toolchain `rust-toolchain.toml` pins (1.97.1); no minimum
  supported version is declared.
- **A C compiler, and `cmake`** where the TLS stack's `aws-lc-sys` build falls
  back to it (it arrives through the usage client's MQTT dependency).
  Debian/Ubuntu: `build-essential cmake`; Fedora: `gcc make cmake`.
- **The Claude Code CLI, `claude`, logged in and on `PATH`.** Claude is the
  default harness. `codex` is needed only for agents routed to Codex, and
  [`goose`](https://github.com/aaif-goose/goose) only for agents routed to
  Goose. `CCC_CLAUDE_BIN`, `CCC_CODEX_BIN` and `CCC_GOOSE_BIN` override the
  `PATH` lookup.
- **For Goose agents that read, write or run commands:
  [bubblewrap](https://github.com/containers/bubblewrap)** (`bwrap`) 0.8 or
  later, with `--bind-fd`/`--ro-bind-fd`, and unprivileged user namespaces
  enabled. Their tools run inside a bwrap sandbox (see [Goose
  box](#goose-box)). Every such run first starts the sandbox once with
  `/bin/true`, and fails with exit 2 naming bwrap when that does not work.
  The box needs a host that lets bwrap create namespaces and mount a fresh
  `/proc`; an unprivileged container commonly does not, so there the
  preflight refuses Goose agents that need a box, and the test suite skips
  its real-box tests.
- Optional: [claude-usage-mqtt](https://github.com/rnortman/claude-usage-mqtt)
  and an MQTT broker, only to choose between several Claude accounts by live
  usage (`[claude] profiles`, see [Account selection](#account-selection)). A
  single-account user needs neither.

Then one of:

```sh
cargo install --locked ccc-harness                                  # from crates.io
cargo install --locked --git https://github.com/rnortman/ccc        # latest main
cargo install --locked --path .                                     # from a clone
```

The crate is `ccc-harness`; it installs one binary, `ccc`. No route installs
agent definitions — the [Quick start](#quick-start) puts one in place.

## Quick start

1. **Put an agent definition where `ccc` looks for it**, `~/.config/ccc/agents/`
   (`$XDG_CONFIG_HOME/ccc/agents` when that is set). From a clone, copy the
   four example stubs in `agents/`:

   ```sh
   mkdir -p ~/.config/ccc && cp -r agents ~/.config/ccc/
   ```

   After a crates.io or `--git` install, fetch
   [`agents/explorer.md`](agents/explorer.md) from this repository into
   `~/.config/ccc/agents/`, or write your own: the file stem must equal its
   `name`, and it needs a `description`, one of `model` / `codex_model`, and a
   non-empty body (see [Agent definitions](#agent-definitions)). ccc-agentgen
   installs its own definitions under `~/.config/ccc/agents/<variant>/`.

   To keep definitions elsewhere, point `agents_dir` in
   `~/.config/ccc/agents.toml` at them:

   ```toml
   agents_dir = "~/src/my-agents"
   ```

2. **No config file is needed.** A missing `config.toml` or `agents.toml` at
   the default path means every default. Check what `ccc` will do:

   ```sh
   ccc which explorer
   ```

   It prints both config paths marked `(missing, defaults)`, the harness and
   model the agent resolves to, and `ambient login ([claude] profiles is
   empty)`: Claude runs on your own `claude` login.

3. **Run it.** Two things to know first. Subagents run with
   `--permission-mode auto` unless `[claude] permission_mode` says otherwise
   (see [Configuration](#configuration)): Claude's classifier decides each
   action, and a denial comes back to the agent as a failed tool call. Where
   Claude Code reports auto mode unavailable, subagents cannot do their work
   under this default and need that line set: `bypassPermissions` spawns
   every subagent with Claude's permission checks bypassed. And every Claude
   spawn marks its working directory trusted in the account's `.claude.json` (see
   [Account selection](#account-selection)), so `--cwd` is a statement that you
   trust that checkout's hooks and MCP servers.

   ```sh
   ccc run explorer "What does this repository do?" --cwd ~/src/some-repo
   ```

   The answer goes to stdout, followed by a `[ccc] session=…` trailer;
   diagnostics go to stderr.

4. **Look at what happened.** `ccc log` lists runs from the audit log under
   `~/.local/state/ccc/audit/`; session records live beside it in
   `~/.local/state/ccc/sessions/`. `ccc resume <session-id> "follow-up"`
   continues a run.

5. **Next:** [ccc-agentgen](https://github.com/rnortman/ccc-agentgen) for
   complete workflows; [Configuration](#configuration) for routing agents
   between Claude and Codex, and [Account selection](#account-selection) for
   several Claude accounts.

## Using it from a parent agent

The prompt is an inline `PROMPT` argument, `--prompt-file F`, or stdin — via
`-` in either position (`ccc run explorer - <<'EOF'`), or by omitting it.

`ccc run` writes the subagent's final message to stdout, then a blank line, then
one trailer:

```
[ccc] session=9f22dd1b-… harness=claude model=claude-opus-5-5[1M] effort=low profile=personal
```

Every diagnostic — the account chosen, warnings, fallbacks — goes to stderr, so
stdout is only ever the subagent's message. `--json` replaces both with one
object: `{session, harness, model, effort, profile, agent, cwd, result, native}`.

Feed a follow-up question to the same context with `ccc resume <session-id>`
(or a trace, invocation or session id prefix from `ccc log`, see [Resuming
what `ccc log` lists](#resuming-what-ccc-log-lists)); the session keeps its harness, model, effort, prompt-cache TTL, working directory and sandbox
(`--cache-ttl` replaces the TTL for that turn; on a subscription account
`[claude] force_1h_cache_on_subscription` sets a `5m` aside, see
[Prompt-cache TTL](#account-selection)).
`ccc resume <session-id> --fork` starts a new session from the recorded
transcript instead; the original is left untouched and the new id is printed
in the trailer. `ccc launch --resume <session-id>` opens the same session
interactively instead; add `--fork` to sit down at a copy and leave the
subagent's own session untouched.

Exit codes:

| code | meaning |
|------|---------|
| 0 | the turn succeeded |
| 1 | the harness ran and reported a failed turn; the message is on stderr, and in text mode also on stdout |
| 2 | a usage, config or agent-definition error, before anything was spawned |
| 3 | the harness produced no usable result (crash, no final message, unparsable output, termination by `ccc kill` or a signal to `ccc`, or incomplete prompt delivery); the session id is retained when available |
| 4 | the Claude account hit a usage limit and no other profile could continue the session (see [Usage limits](#usage-limits)); the message and the session id are printed as for exit 1, so the caller can `ccc resume` later |

A subagent can easily outlive a parent's foreground shell-tool timeout (Claude
Code's Bash tool caps at 10 minutes), so run `ccc run` in the background and
collect its output when it finishes.

## Agent definitions

One `<type>.md` per agent type in `agents_dir` (default `~/.config/ccc/agents`);
the repo ships `agents/` with four stubs, one of them the read-only Goose
explorer `goose-explorer`. The file stem is the type and must
equal `name`:

```yaml
---
name: explorer
description: Answers a few related questions about a codebase, with citations.
model: claude-opus-5-5[1M]        # Claude model, passed to --model verbatim
effort: low                       # Claude --effort; optional
cache_ttl: 5m                     # Claude prompt-cache TTL, 5m | 1h; optional
tools: Read, Grep, Glob, Bash     # Claude tool list; optional
disallowed_tools: Agent, RemoteTrigger   # Claude tools denied at launch; optional
allowed_mcp_servers: forgejo   # Claude MCP servers allowed to load; optional
harness: claude, codex            # allowed harnesses; first is the preference
# harness: [claude, codex]         # YAML-list form is equivalent
codex_model: gpt-5.6-terra
codex_effort: low                 # -> model_reasoning_effort; optional
codex_sandbox: read-only          # read-only | workspace-write
---
The body is the system prompt: Claude gets it as the agent's `prompt`, Codex as
`developer_instructions`.
```

`harness` accepts a case-insensitive scalar, comma-separated string, or YAML
list. Entries are trimmed, must be unique, and form an ordered allowed set;
the first is the definition preference. Without a policy, at least one of
`model` / `codex_model` is required. With one, at least one allowed harness
must have its corresponding model (an override may supply the other model).
The base body is required. Optional body-only overlays named
`<type>.claude.md` and `<type>.codex.md` are loaded when present; their whole
contents become that harness's prompt, with surrounding whitespace removed.
Overlays have no frontmatter: a leading `---` is rejected, and keys belong in
the base `<type>.md`.
Agent type names ending in `.claude` or `.codex` are reserved for these
overlays; a definition whose type name ends in one is refused.

`disallowed_tools` is Claude only: ccc passes it to Claude Code as one
`--disallowed-tools=<entries joined by commas>` argument, on every run,
resume, fork and launch. It applies with or without `tools`. Entries are
built-in tool names (`Agent`, `RemoteTrigger`) or MCP patterns: `mcp__*`
(every MCP tool), `mcp__<server>` or `mcp__<server>__*` (one server's tools),
`mcp__<server>__<tool>` (one tool). ccc does not check the names, and Claude
Code ignores a name it does not have, so a misspelt entry denies nothing. A
list entry containing a comma is refused. An operator's own
`--disallowed-tools=<list>` in `[claude] extra_args` adds to the list. Write
it as that one `=` element: the flag is variadic, so in the two-element form
a following positional argument, such as a `ccc launch` passthrough prompt
after `--`, is taken as more entries.

`allowed_mcp_servers` is Claude only: ccc passes it to Claude Code as
`allowedMcpServers` in the JSON of ccc's `--settings`, one `serverName` entry
per name, in order. Absent, every configured MCP server loads; `[]` (or `""`)
loads none. Entries are configured server names: letters, digits, hyphens and
underscores, anything else refused. Some servers skip Claude Code's
allowlist check and load whatever the list says (Claude Code's managed-MCP
docs, "Servers that skip the allowlist check"); `disallowed_tools: mcp__*`
removes their tools too. A claude.ai connector cannot be named, so it is
dropped whenever the key is set, `[]` included. An `allowedMcpServers` in
the operator's own Claude settings files broadens the list. A `--settings`
in `[claude] extra_args`, or passed through after `--` on `ccc launch`,
replaces ccc's, and with it this list (and, on a launch, ccc's Stop hook).

ccc records both keys with the session: a resume or fork uses the lists its
record holds, not the definition's current ones. Neither key reaches Codex
or Goose, and both are accepted whatever `harness` lists.

A Goose agent names `goose` in `harness` and adds three keys:

```yaml
---
name: goose-explorer
description: Answers questions about a codebase on a self-hosted model.
harness: goose
goose_model: qwen3-coder-30b      # passed to goose --model verbatim; required
goose_tools: read, ccc            # any of read, write, shell, ccc; default read
goose_agents: explorer            # agent types its ccc tools may run
---
```

- `goose_tools` is what the agent may do, and nothing else: `read` reads and
  searches files, `write` writes and edits them, `shell` runs commands, and
  `ccc` runs the agent types in `goose_agents` through `ccc`. Where each may
  act is set per run (see [Goose confinement](#goose-confinement)).
- `goose_agents` is required with `ccc` and refused without it. Its entries are
  not checked at load; a missing agent fails when the tool runs it.
- A `goose_*` key on a definition whose `harness` does not list `goose` is
  refused, and so is a `goose` entry without `goose_model`.
- Goose is opt-in: a definition with no `harness` policy allows Claude and
  Codex only. `CCC_HARNESS_ALL=goose` and `[agents."*"] harness = "goose"` skip
  it with a note, and `--harness goose` on it is refused, so no definition runs
  under a Goose policy its author never chose.
- Goose has no effort setting, and the trailer prints `effort=-`.
- `<type>.goose.md` is the Goose body overlay, and type names ending in
  `.goose` are reserved, as for the other two.

## Configuration

ccc reads two TOML files with disjoint keys:

| | Site config | Agents config |
|---|---|---|
| Path | `CCC_CONFIG`, else `~/.config/ccc/config.toml` | `CCC_AGENTS_CONFIG`, else `~/.config/ccc/agents.toml` |
| Keys | `[claude]`, `[codex]`, `[goose]`, `[mqtt]`, `[bus]`, `[process]`, `[launch]` | `agents_dir`, `default_harness`, `[agents.*]` |

The site config describes the machine and the operator: accounts and how they
are scored, Codex approval, the usage broker, kill grace, roleless-launch
defaults. The agents config describes one set of agent definitions and how to
route them, so a workflow tool can switch it with `CCC_AGENTS_CONFIG` without
touching the site config. `~/.config` in these paths stands for
`$XDG_CONFIG_HOME` when it is set.

A missing file at a default path means every default for that file. A path
named by `CCC_CONFIG` or `CCC_AGENTS_CONFIG` must exist; a missing one is an
error (exit 2) naming the variable. An empty variable counts as unset.

A key that belongs in the other file is refused, naming both files:

```
parsing config /home/u/.config/ccc/config.toml (default):
  `agents` belongs in the agents config, not the site config.
  agents config: /home/u/.config/ccc/agents.toml (default)
```

A key in the wrong file is fixed by moving it to the file the message names.
Misspelled keys are refused as `unknown field`.

Agents config:

```toml
agents_dir = "~/.config/ccc/agents"
default_harness = "claude"

[agents.explorer]          # per-agent overrides; "*" is the wildcard key
harness = "codex"
model = "..."              # Claude model
effort = "..."
cache_ttl = "5m"           # Claude prompt-cache TTL: 5m | 1h
codex_model = "..."
codex_effort = "..."
goose_model = "..."
```

Site config:

```toml
[launch]                    # a `ccc launch` with no agent type; Claude only
model = "opus"              # an alias below or a full model string; default "opus"
effort = "high"             # Claude --effort; optional, default: Claude's own
[launch.aliases]            # layered over the built-ins; an entry here wins
opus = "opus[1m]"
fable = "fable[1m]"

[claude]
auth = "config-dir"        # config-dir: CLAUDE_CONFIG_DIR=<profiles_dir>/<profile>
                           # token: CLAUDE_CODE_OAUTH_TOKEN from <token_dir>/<profile>.token
profiles = ["personal", "work"]   # preference order; default empty: the ambient login
permission_mode = "auto"   # acceptEdits | auto | bypassPermissions | manual | dontAsk | plan
token_dir = "~/.claude-tokens"
profiles_dir = "~/.claude-profiles"
extra_args = []            # appended to the claude argv verbatim
force_1h_cache_on_subscription = true  # subscription turns: no 5m prompt cache; see Prompt-cache TTL

[claude.selection]
five_hour_floor_pct = 1.0   # 5-hour window percent *remaining*: util5 99
five_hour_knee_pct = 15.0   # util5 85
min_time_left_h = 0.1
# weekly_reset_earlier_h = 2.0   # default for every profile; 0 <= h < 168; unset: none
stale_grace_s = 3600
fable_models = ["*fable*"]                        # globs over the resolved model
general_windows = ["seven_day", "7-day_opus*"]    # globs over snapshot window keys
fable_windows = ["7-day_fable*"]
fable_general_ratio = 0.5   # 1% of the Fable bucket costs this much of the general one
reserve_general_for_fable = true
stage_order = ["quota", "api-key", "fable-reserve"]   # or ["quota", "fable-reserve", "api-key"]
interactive_reserve_profiles = []   # profiles that may hold the interactive reserve; empty: off
interactive_reserve_pct = 15.0      # points of one account's general bucket; > 0 and <= 100

[claude.selection.profile.work]   # per-profile override; every key optional, empty by default
five_hour_knee_pct = 60.0   # ramp from util5 40
five_hour_floor_pct = 20.0  # excluded from util5 80
weight = 1.5                # 1e-6 to 1e6; default 1; multiplies the score
weekly_reset_earlier_h = 36.0   # 0 <= h < 168; or an absolute time:
# weekly_reset_at = 2026-11-14T08:00:00Z   # a date-time with an offset, quoted or not

[[claude.selection.profile.work.by_model]]   # first match wins
models = ["*fable*"]        # required, non-empty; globs over the resolved model
weight = 3.0                # weight and/or weekly_reset_*; at least one
weekly_reset_at = "2026-11-14T08:00:00Z"

[claude.api_keys.team]      # a Platform API key with a monthly budget; see "API key accounts"
key_file = "~/.config/ccc/keys/team.key"
budget_usd = 420.0
models = ["*fable*"]
weight = 2.0                # 1e-6 to 1e6; default 1; orders keys among themselves
ahead_models = []           # globs; a match is tried ahead of quota under the pace line; empty: last resort only
pace_end_earlier_h = 0.0    # 0 <= h < 672; the pace line reaches the budget this long before month end

[mqtt]                      # absent: the usage client's own config discovery
config = "~/.config/claude-usage-mqtt/config.toml"
timeout_ms = 3000           # > 0; the most the first read waits for the connection and the broker's retained data

[bus]                       # publishing to the agent tree; see "Bus"
enabled = false

[codex]
approval = "never"
extra_args = []

[goose]
provider = "openai"         # goose --provider; "openai" is any OpenAI-compatible server
root = "~/.local/state/ccc/goose"   # GOOSE_PATH_ROOT; default <state home>/ccc/goose
tool_wait_s = 240           # one ccc_run, ccc_wait or shell call, 1..=280 seconds
max_turns = 200             # goose --max-turns; absent: Goose's own default
extra_args = []             # appended to every goose argv, headless and launch
bwrap = "bwrap"             # a bare name looked up on PATH, or an absolute path
box_ro = []                 # extra read-only mounts in the box, e.g. ["~/.cargo", "~/.rustup"]
box_path = "/usr/local/bin:/usr/bin:/bin"   # PATH inside the box

[goose.env]                 # set in goose's environment, verbatim
OPENAI_BASE_URL = "http://127.0.0.1:8080/v1"

[goose.models."qwen3-coder-30b"]   # per-model overlay, winning over [goose.env]
env = { OPENAI_BASE_URL = "http://127.0.0.1:8081/v1" }
```

ccc does not model Goose's providers: endpoint settings are Goose's own
environment variables (`OPENAI_BASE_URL`, `OPENAI_API_KEY`, `OLLAMA_HOST`,
…), set through `[goose.env]` or inherited from ccc's own environment, so a
secret need not be in the file. The exception is `ANTHROPIC_API_KEY` when an
API key account is configured: ccc then removes it from every Goose child
(see "API key accounts"), and a Goose provider that needs it must have it set
in `[goose.env]`. Every inherited `GOOSE_*` variable is removed,
together with `EXTENSIONS`, `PLUGINS`, `SLASH_COMMANDS`, `CONTEXT_FILE_NAMES`
and `SECURITY_PROMPT_ENABLED`, because Goose reads its config keys from the
environment first. ccc sets `GOOSE_PATH_ROOT`, `GOOSE_MODE=auto` and
`GOOSE_DISABLE_KEYRING=1`, and a `[goose.env]` entry naming one of these wins.

Goose telemetry is always off. ccc sets `GOOSE_TELEMETRY_OFF=1` (PostHog) and
`OTEL_SDK_DISABLED=true` (OpenTelemetry export, including an endpoint in
`/etc/goose/config.yaml`), and removes `LANGFUSE_PUBLIC_KEY`,
`LANGFUSE_SECRET_KEY`, `LANGFUSE_INIT_PROJECT_PUBLIC_KEY` and
`LANGFUSE_INIT_PROJECT_SECRET_KEY` (Langfuse upload). A `[goose.env]` or
per-model `env` entry naming `GOOSE_TELEMETRY_OFF`, `GOOSE_TELEMETRY_ENABLED`,
`OTEL_SDK_DISABLED` or any `LANGFUSE_*` variable is an error. The `goose`
process runs on the host, not in the box, so the box does not block its
network.

ccc runs Goose with `HOME=<root>/home`, an empty directory ccc creates, so
Goose loads no skills, agents or settings from your home. ccc points Goose's
HTTPS at a sink (`HTTPS_PROXY` and `https_proxy` set to
`http://127.0.0.1:9`) and removes an inherited `NO_PROXY`/`no_proxy`. This
stops the download of the models.dev model catalog that Goose 1.57.0 makes on
every start with no off switch; Goose then uses the catalog compiled into it.
ccc also removes an inherited `HTTP_PROXY` and `ALL_PROXY`, in either case, so
an `http://` endpoint is reached directly and model traffic never goes
through a site proxy by default; to reach an endpoint through a proxy, set
`HTTP_PROXY` or `ALL_PROXY` in `[goose.env]`. An `https://` endpoint needs its
host in `[goose.env] NO_PROXY`; a `NO_PROXY` that covers models.dev lets that
download through. An endpoint reachable only through an HTTPS proxy is not
supported. `HOME`, `HTTPS_PROXY`, `https_proxy` and `CCC_GOOSE_HOST_ENV` in a
`[goose.env]` or per-model `env` table are an error. The `ccc` processes
Goose starts — the tool servers and the launch hooks — get your `HOME` and
proxy settings back, carried in `CCC_GOOSE_HOST_ENV`, so `ccc_run` children
run as they would from a shell.

`root` and `box_ro` entries must be absolute or start
with `~/`; a `box_ro` entry is checked to be an existing directory when a Goose
run needs the box. The `root` keeps Goose's config, sessions and plugins apart
from your own `~/.config/goose`; a machine-wide `/etc/goose/config.yaml` is
still merged by Goose, and is yours to keep free of settings ccc does not set.

Environment overrides beat the config file. Each has a per-agent and an `_ALL`
form, with the agent type upper-cased and non-alphanumerics turned into `_`
(`comment-rewriter` → `CCC_MODEL_COMMENT_REWRITER`):

```
CCC_HARNESS_<AGENT>       CCC_HARNESS_ALL
CCC_MODEL_<AGENT>         CCC_MODEL_ALL
CCC_EFFORT_<AGENT>        CCC_EFFORT_ALL
CCC_CODEX_MODEL_<AGENT>   CCC_CODEX_MODEL_ALL
CCC_CODEX_EFFORT_<AGENT>  CCC_CODEX_EFFORT_ALL
CCC_GOOSE_MODEL_<AGENT>   CCC_GOOSE_MODEL_ALL
CCC_CACHE_TTL_<AGENT>     CCC_CACHE_TTL_ALL
```

`inherit`, `default`, `-` and the empty string mean "no override".

Harness routing walks these seven rungs: `--harness`,
`CCC_HARNESS_<AGENT>`, `CCC_HARNESS_ALL`, `[agents.<type>]`,
`[agents."*"]`, the definition preference, and `default_harness`. A
disallowed choice from the first, per-agent environment, or per-agent config
is rejected. A disallowed population default (`_ALL`, wildcard config, or
global default) is skipped with a diagnostic note. Other fields retain the
same per-agent, `_ALL`, specific-config, wildcard-config, definition order.
`ccc which <type>` prints the result and reports the selected prompt source.
Before its routing notes it prints the two config files on stderr, each with
`(CCC_CONFIG)` / `(CCC_AGENTS_CONFIG)` or `(default)`, and
`(missing, defaults)` when a default path does not exist:

```
config: /home/u/.config/ccc/config.toml (default)
agents config: /home/u/.config/ccc/configs/review/default.toml (CCC_AGENTS_CONFIG)
```

`--json` carries the same two paths as `config` and `agents_config`.

## Account selection

With `[claude] profiles` empty — the default — and no `--profile`, a Claude
run uses the caller's own login: `ccc` exports neither `CLAUDE_CONFIG_DIR` nor
`CLAUDE_CODE_OAUTH_TOKEN`, reads no usage data and selects nothing. It still
removes `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` and `CLAUDE_CODE_USE_*`, so
the child runs on the Claude Code login rather than an API key or cloud
provider, and says on stderr which of them it removed. The trailer says
`profile=-`, the session sidecar records no profile, a resume stays on the
ambient login, and a usage limit ends in exit 4 with nothing to continue on.
An inherited `CLAUDE_CONFIG_DIR` is left in place, and the trust marker below
goes to `$CLAUDE_CONFIG_DIR/.claude.json` when it is set (a relative value
is taken from the agent's directory, as the child takes it),
`$HOME/.claude.json` otherwise. `ccc which` prints `ambient login ([claude] profiles is
empty)` in place of the candidate table. `[mqtt]` and `[claude.selection]` are
inert in this mode, but a `[claude.selection.profile.<name>]` table is still
refused, as it is for any name not in `profiles`. `--profile NAME` works as
below.

Whatever the account, a one-shot Claude child (`ccc run`, `ccc resume`) runs
with `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=0`, so Claude Code does not stop a
subagent's background tasks ten minutes after its last turn; `ccc`
overwrites an inherited value. A `ccc launch` session does not get it. The
child then waits for every background task it left running, including a
background shell or monitor with no deadline of its own (a shell has none
when Claude Code's background deadlines are turned off), so such a task keeps
`ccc run` from returning until it ends or `ccc kill` stops the child.

**Prompt-cache TTL.** Claude Code caches a conversation's prefix for 5
minutes or for 1 hour. A 1-hour cache write costs 2x the input rate and a
5-minute one 1.25x, so on an API key the 1-hour TTL pays only for a session
that waits between 5 and 60 minutes before its next request. Claude Code keeps
two TTLs: the main conversation's (`CLAUDE_CODE_PROMPT_CACHE_TTL`), and one
for everything else — subagents, workflows, forks, compaction and session
titles (`CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL`). Its defaults are 1h for the
main conversation on a subscription within its plan usage, 5m for it on an
API key account or past the plan limit, and 5m for everything else.

`cache_ttl` (`5m` or `1h`) sets the main conversation's TTL for a Claude
child. For a one-shot run the first hit wins: `--cache-ttl`,
`CCC_CACHE_TTL_<AGENT>`, `CCC_CACHE_TTL_ALL`, `[agents.<type>] cache_ttl`,
`[agents."*"] cache_ttl`, the definition's `cache_ttl`; with none of them the
child runs on Claude Code's default. The result is saved with the session, and
`ccc resume` uses the saved value; `--cache-ttl` on a resume applies to that
turn only. `ccc launch`, in all three forms and on every account, takes the
TTL from `--cache-ttl` alone: a session a human paces waits between requests,
which is the case the 1-hour TTL pays for, so the definition's and the
operator's settings, chosen for subagents, do not reach it.

`[claude] force_1h_cache_on_subscription` (default `true`) changes what that
value does on a subscription turn: a `[claude] profiles` login or the ambient
login, never a `[claude.api_keys]` account. There a `5m` from any of the
above, `--cache-ttl` included, is set aside and the main conversation's
variable is removed, so Claude Code's subscription default applies: 1h within
plan usage, and Claude Code's own drop to 5m past the limit. stderr says so:
`note: cache_ttl 5m replaced by Claude Code's subscription default (1h within
plan usage) on <profile> ([claude] force_1h_cache_on_subscription)`. A `1h` is
kept as set. The other bucket is set to `1h`
(`CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL=1h`), which ccc sets on no other turn.
On an API key turn the value applies unchanged and the subagent variable is
removed. The value saved with the session is the one resolved above, not the
forced one, so a resume on another kind of account gets that account's rule.
Two cases pay the 1-hour write rate on the subagent bucket while the knob is
on, since Claude Code holds that explicit `1h` whatever the billing: a
subscription past its plan limit, drawing on usage credits; and an ambient
login or `auth = "config-dir"` profile that is in fact signed in to a Console
(API-billed) account, which ccc cannot tell from a subscription. Such a user
sets the knob to `false`, which restores the behaviour above on every account.

`ccc which` shows both values the account it picks would get, for a one-shot
run, as `cache_ttl=` and `subagent_cache_ttl=` (`-` for none, meaning Claude
Code's own default; `cache_ttl` and `subagent_cache_ttl`, a string or `null`,
with `--json`), not what a launch would use. The audit log's `spawn` record
carries the two TTLs the child was built with as `cache_ttl` and
`subagent_cache_ttl`, and the `start` record the flag as `cache_ttl_arg`. A
non-null `subagent_cache_ttl`, in either, marks a forced subscription turn. A
Claude child given no value for a variable has an inherited one removed, so it
never runs on the TTL of the agent or shell above it; set `CCC_CACHE_TTL_ALL`
instead of exporting the variable. `default` in an override means "no
override", not Claude Code's default: over a definition's `5m` the way back is
`1h`, which also holds where Claude Code's own default is 5m. A bad value
fails `ccc run`, `ccc launch` and `ccc which` for that agent, naming
`cache_ttl`, when it resolves to Claude; Codex and Goose have no such setting
and never read it, and `--cache-ttl` given to one is ignored with a note.
`FORCE_PROMPT_CACHING_5M` in the environment still wins inside Claude Code,
on a forced turn too; so does an operator's own `promptCacheTtl` setting for
the main conversation wherever ccc removes its variable. Both variables'
behaviour was checked against Claude Code 2.1.346.

A non-empty `profiles` list turns on everything that follows. With a profile,
under either `auth`, `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` and
`CLAUDE_CODE_USE_*` are removed from the child as well, without a note. For a
Claude run without `--profile`, `ccc` reads the `claude/usage/#` snapshots
from its broker connection and scores every configured profile that has a
local credential:

```
gate5   = clamp(((100 - util5) - floor) / (knee - floor), 0, 1)
hours_x = max(effective_reset_x - now, min_time_left_h)
rate_x  = (100 - util_x) / hours_x

hold_i  = the profile's interactive hold, points of general (see "Interactive reserve")
rate_g' = max(0, (100 - util_g) - hold_i) / hours_g

fable model:  score = weight × gate5 × min(rate_f, rate_g' / ratio)
otherwise:    score = weight × gate5 × max(0, (100 - util_g) - ratio × (100 - util_f) - hold_i) / hours_g
either:       score = 0 when hold_i > 0 and hold_i >= 100 - util_g

tier    = 1 if gate5 == 1 and score > 0, else 2
stages  = api-key-paced, quota, then the rest of stage_order, then interactive-reserve:
          api-key-paced        an API key under its pace line whose ahead_models match the model
          quota                a profile scoring > 0 with both reserves in force
          api-key              an API key that may be spent (see "API key accounts")
          fable-reserve        a profile scoring > 0 once the Fable reserve is ignored
          interactive-reserve  a profile scoring > 0 once both reserves are ignored
winner  = the first stage with a member; within a profile stage, lowest tier,
          then highest score, then earliest in profiles
```

A published utilization above 99.9 % counts as 99.9 % in every `util_x`
above: the usage endpoint rounds, and a 100 % reading can come before the
refusal. A bucket is taken out only by the exhausted flag a refusal raises
(see "Usage limits"), so an account read at 100 % keeps a 0.1-point remainder
until a turn on it is refused.

`hold_i` is 0 for a profile holding no interactive reserve, and for every
profile while the feature is off; the last line is the bar, which zeroes a
holder whose whole general remainder is held, for every model and whatever
`fable_general_ratio` says, 0 included.

`floor` and `knee` are percent of the 5-hour window *remaining*, so
`util5 = 100 - remaining`; each profile uses its own
`[claude.selection.profile.<name>]` values where set and the global ones
otherwise. `weight` and `effective_reset_x` come from the priority knobs
below; with none set, the weight is 1 and the effective reset is the bucket's
own.

Fable work spends both weekly buckets, so it is scored by whichever runs out
first; other work is scored against the general remainder net of what the Fable
remainder will need, so both buckets can be spent by the end of the week. The
reserve term is zero for an account with no Fable bucket — there is nothing to
hold quota back for. The reserve is held until the stage order says otherwise:
when it zeroes every usable candidate, the default
`stage_order = ["quota", "api-key", "fable-reserve"]` tries the API keys first
and spends the reserve only when no key takes the turn, while
`["quota", "fable-reserve", "api-key"]` spends the reserve first and leaves
the keys last. `quota` must come first and every stage must be named once.
`api-key-paced` always comes before `quota` and may not be named in
`stage_order`; it takes nothing until a key names models in `ahead_models`
(see "API key accounts"), so with none named the `api-key` stage spends a key
only when no profile has quota outside the Fable reserve.
Either way the reserve is spent only for non-Fable work, only with
`reserve_general_for_fable = true`, and only on a profile that scores above
zero without it; its rows carry the note `scored without the Fable reserve (it
zeroed every candidate)`, and `ccc which` and the spawn record add `no profile
has general quota beyond the Fable reserve; <profile> spends into it`. The
`fable-reserve` stage releases the Fable reserve only: the interactive reserve
stays held through it, and is spent only in the `interactive-reserve` stage,
which always comes after every stage in `stage_order` and may not be named in
it (see "Interactive reserve"). A row
the reserve alone zeroed says `general quota is held for Fable`;
`ccc which --json` names the stage that
supplied the account in its top-level `stage` (`api-key-paced`, `quota`,
`api-key`, `fable-reserve`, `interactive-reserve`, or `null` when none did and
the last resort below chose).
When no stage supplies an account, the best usable profile takes the turn,
else preference order does. A profile is excluded outright when it carries an
exhausted flag for a bucket the model draws on (see "Usage limits"), its auth
is not `ok`, its reading is stale or carried forward, or its 5-hour window is
at or below its floor. An account above its knee with a positive score (tier 1) beats any
account in its 5-hour ramp or scoring zero (tier 2), however their weekly
rates compare: running out of 5-hour window mid-session is a hard failure, an
uneven weekly burn a soft one. Within a tier the highest score wins, ties go
to `profiles` order.

A standard seat's 5-hour window moves about five times faster than a premium
(5×) seat's for the same work, and the snapshot can be minutes behind the
sessions already started on it, so such an account wants a higher knee and
floor than the global ones; the per-profile table above is where they go. A
table naming a profile that is not in `profiles` is refused.

### Priority knobs

Two knobs steer selection toward an account, each set on the profile's
`[claude.selection.profile.<name>]` table and, per model, in its
`[[claude.selection.profile.<name>.by_model]]` rules (see "Configuration").
The weekly-reset override can also be set for every profile at once, as
`[claude.selection] weekly_reset_earlier_h`; `weight` cannot.
Each knob resolves on its own: the first `by_model` rule whose `models` glob
matches the resolved model (case-insensitive, the same string `fable_models`
sees), if that rule sets the knob; else the profile table; else the default.
The weekly-reset override's default is `[claude.selection]
weekly_reset_earlier_h` when set, else none, for every selection. A
profile opts out of it with its own `weekly_reset_earlier_h = 0`, which moves
nothing; a profile's `weekly_reset_at` likewise replaces it, also in a week
where that time is not applied.
Only the first matching rule is consulted — a knob it leaves unset falls back
to the profile table, not to a later rule. A rule must set at least one knob,
since a rule that set nothing would still stop every later rule from matching.

- **`weight`** (default 1, from 0.000001 to 1000000) multiplies the score.
- **The weekly-reset override** pretends the weekly buckets reset earlier,
  so the `1 / hours_x` term pulls the account forward, harder as the pretend
  reset nears. `weekly_reset_earlier_h = H` (0 to below 168) moves each
  bucket's reset H hours earlier, every week. `weekly_reset_at = <time>` moves
  it to that time, but only within the week the time falls in: it applies to
  a bucket whose reset is at or after the time and less than 168 hours past
  it, and is otherwise reported as not applied — once the real reset passes
  and the bucket refills, an absolute time stops counting, and a time later
  than the reset may be next week's intent. A table or rule sets one form or
  the other. The general and the Fable bucket are each moved against their
  own reset (or the fallback used for a window published without one).

Once a moved reset has passed, `hours_x` sits at `min_time_left_h` until the
snapshot reports the next real reset, so the account keeps its pull for as
long as it has quota left; `min_time_left_h` therefore sets how strong that
pull is.

**Draining accounts before they reset.** An account's last fraction of a
percent scores `remaining / min_time_left_h` at best, so without help it
loses to any ordinary mid-week account and resets with that remainder unspent.
The one line

```toml
[claude.selection]
weekly_reset_earlier_h = 2   # or another number of hours
```

with the floor's default of 0.1 makes every account the clear choice for
one-shot turns in its last two hours while it has quota (it scores `10 ×
remaining`), so it is spent down before it resets. The floor is the other
half: raising `min_time_left_h` weakens the drain in proportion. The Fable
reserve still applies: with `reserve_general_for_fable = true`, the default, a
non-Fable turn sees only the general remainder above `fable_general_ratio ×`
the Fable remainder, and a nearly spent account usually has none, so it scores
0 (`general quota is held for Fable`) and only Fable turns drain it.
`reserve_general_for_fable = false` lets every turn drain it, and gives up the
reserve everywhere. The cost:

- Every one-shot turn running on the account when it crosses its limit is
  refused and continued once on another account (see "Usage limits"), each
  resuming its session there. The refusal normally flags the bucket
  exhausted, after which selection skips the account. The continuation is
  chosen like any one-shot turn, so another draining account can take it. A
  continuation refused there is not continued again: it ends in exit 4, and
  whatever started the turn resumes it.
- `ccc launch` uses the reset default and the floor like every selection: in
  an account's last hours a small remainder can win a launch. A launch that
  hits a limit is not continued and raises no flag. A 100 % reading counts
  as 0.1 points left (see the scoring above), so in its last
  `weekly_reset_earlier_h` hours a drained account outscores any account
  with an ordinary remainder: it takes the launches there, and every `ccc
  launch --resume <id>` is drawn back to it. If the account is truly spent,
  each of those launches meets Claude Code's limit message at once. This
  lasts until a one-shot turn's refusal flags the account or it resets.
  Relaunch with `--profile <other>`.

Neither knob can turn a zero score positive or a positive one zero,
so they reorder candidates within a tier and never move one across tiers,
and they do not change when an API key may spend or which stage a candidate
is in. The fallback to `profiles`
order has no scores and ignores them. `ccc which` notes each knob that did
something on the candidate's row (`weight 1.5`, `general reset moved 36 h
earlier, to <time>`, `weekly_reset_at <time> not applied to the Fable bucket:
…`, each with ` (by_model rule <n>)` when a rule set it, or ` ([claude.selection]
weekly_reset_earlier_h)` when the global default did), and its `--json`
adds each candidate's `weight` and effective resets `resets_g`/`resets_f`.
`--profile` bypasses selection, and with it the knobs. The knobs do not
change which account holds the interactive reserve: the weekly-reset override
does not move the reset its fill orders by.

### Interactive reserve

A `ccc launch` never runs on an API key, so once every subscription's general
bucket is spent, subagents carry on on a key while a root interactive session
has nothing left to run on. The interactive reserve holds a slice of general
quota back from automatic selection so that such a session can still be
launched:

```toml
[claude.selection]
interactive_reserve_profiles = ["work", "personal"]   # default []: off
interactive_reserve_pct = 15.0                        # default 15; > 0 and <= 100
```

Every name must be in `[claude] profiles`, once; a `pct` outside `(0, 100]`
is refused. The percentage is points of each account's own general bucket, as
everywhere in selection, so on accounts of different sizes a spill (below)
moves points, not equal amounts of work.

**Who holds it.** At each selection, a listed profile is a possible holder
when it is a candidate (credentialed, not set aside after a usage limit), its
reading has auth `ok` and is neither stale nor carried forward, and it has no
`general` exhausted flag. Its
5-hour window and its Fable bucket play no part, so the holds are the same for
every model. The holders are ordered by the general bucket's real reset,
farthest first — the published reset, before any weekly-reset override, or
now + 168 h for a window published without one — ties in list order. Walking
that order, each holds as much as it has left, up to what is still needed, so
the whole reserve sits on one account whenever one has that much left, and
spills to the next only for what it lacks. When another listed account
resets, it becomes the farthest and takes the hold, and the old holder's slice
goes back to ordinary selection before its own reset. Automatic selection
never spends a holder below its hold, so when the holder is spent below it —
by a `--profile` session — the next account holds the rest.

**What a hold does.** The hold comes off the holder's general remainder in
its score, for every model and in every stage but the last (see the formula
in "Account selection"). Fable work never draws on the held part: a holder
whose whole remainder is held scores 0 for a Fable model too, whatever
`fable_general_ratio` says, its Fable quota notwithstanding. Such a row reads
`general quota is held for interactive sessions`, and a key note names it the
same way. The `interactive-reserve` stage, last, scores again with both
reserves released; its rows carry `scored without the interactive reserve (no
other stage supplied an account)`, and `ccc which` and the spawn record add
`no profile has general quota beyond the interactive reserve; <profile> spends
into it`. So a subagent turn reaches the reserve only when no key can take
it, and a plain `ccc launch`, which never considers keys, reaches it only when
no other account has quota for it.

**Spending it on purpose.** `--profile` bypasses selection and with it the
hold: `ccc launch --profile <holder>` is how a session runs on the reserve
while other accounts still have quota. `ccc which` names the holder, after
the candidate table:

```
interactive reserve: work holds 15.0 % of general (real general reset 2026-12-10T08:00:00Z)
```

with holders joined by `; ` in fill order, or `interactive reserve: nothing
held` when nothing is held. The candidate table gives each listed profile's
reason, and stderr names a listed profile with no credential. There is no
line with the feature off. `--json` carries the same as a top-level `interactive_reserve`,
an array of `{"profile", "held_pct", "real_resets_g"}` in fill order (`[]`
when nothing is held or the feature is off). `real general reset` and
`real_resets_g` are the published reset, unlike a candidate's `resets_g` and
its `general reset moved …` note, which are the reset after the weekly-reset
override; they say when the hold will move, which is when the account to pass
to `--profile` changes. A holder whose general window was published without a
reset reads `(no published general reset)` in the line and `null` in
`real_resets_g`. `ccc which` previews a one-shot turn, but the holds do
not depend on keys, so the line holds for a launch too.

**It is soft.** When even the `interactive-reserve` stage finds nobody above
zero, the last resort still takes the best usable profile, and with the usage
data unavailable the fallback takes the first unflagged profile in `profiles`
order, which can be a holder: nothing is known of the holds without data.
Listing the reserve accounts late in `profiles` keeps that fallback off them.
A turn already running can carry a holder below its hold; the next selection
moves the shortfall to the next listed account.

A missing 5-hour window is an unspent one: every account has that window. A
missing weekly window is a bucket the account does not have — an entitled
account with an unspent bucket publishes it at 0% — so a model that spends
that bucket cannot use the account, and the profile is excluded with the
missing bucket named as the reason.

Nothing here can block a spawn: an unreachable broker, an offline daemon or a
table of unusable candidates falls back to the first credentialed profile in
`profiles` order with no exhausted flag for the model — the first one when
every profile has one — and says so on stderr. `ccc which <type>` prints the whole
table — utilisations, hours, gate, tier, score and the reason for each
exclusion, or why a candidate is in tier 2 — and `--json` adds each profile's
resolved floor and knee.

The selection knobs are validated when the config is read: a floor above the
knee, a percentage outside 0–100, a negative ratio, a zero
`min_time_left_h`/`mqtt_*_ms`, a weight outside 0.000001–1000000, an offset outside
0–168 h, a `weekly_reset_at` without a time and an offset, both reset forms in
one table, or a `by_model` rule with no `models` or setting nothing is refused
by name rather than quietly producing scores that cannot be compared.

Before every Claude spawn, `ccc` marks the working directory trusted in the
account's Claude Code config — `<profiles_dir>/<profile>/.claude.json` under
`auth = "config-dir"`, `$HOME/.claude.json` under `auth = "token"`, the
ambient login's as above — by setting
`projects[<cwd>].hasTrustDialogAccepted` to `true` and leaving everything else
in the file alone. That is what lets `ccc launch` skip the trust dialog instead
of blocking on a human, and what lets `ccc run` load the workspace's own hooks
and MCP servers rather than silently ignoring them. `--cwd` is the operator's
statement of trust, so there is no knob; the home directory is never marked,
because Claude Code keeps its trust for the session only. A config file that
cannot be read or written leaves the spawn as it was and says so on stderr.

The marker is persistent and account-wide: it outlives the run and a later
interactive `claude` in that directory under the same account does not ask
either. Pointing `ccc` at a checkout you have not read is therefore a decision
to let that checkout's hooks and MCP servers run under the account's
credentials.

`ccc resume` and `ccc launch --resume`, forks included, select the Claude
account anew on every turn, exactly as a fresh run does: the best-scoring
credentialed profile right now, under the currently configured `auth`, or the
first credentialed profile in `profiles` order when the usage data cannot
decide. The account and auth the session last ran under are recorded in its
sidecar for reference but play no part in the choice, so a session moves off a
still-usable account whenever another ranks higher. `--profile NAME` on either
form uses that account instead, bypassing the usage data; it must have a
credential under the configured `auth` and need not be listed in `profiles`.
A Codex session ignores `--profile`.

Moving a session between accounts relies on every profile reading one shared
transcript store: profiles created by `claude-profile` (a script that ships
with [claude-usage-mqtt](https://github.com/rnortman/claude-usage-mqtt)) share
it — each profile dir's `projects` is a symlink into `~/.claude` — so any
account can read the session. `ccc` assumes that layout and neither creates
nor checks it. On a profile directory outside it the resumed turn fails with
Claude's own "no conversation found"; retry with `--profile` naming an account
that can read the transcript.

### Usage limits

A one-shot Claude turn runs `claude -p --output-format stream-json --verbose`,
and `ccc` reads the event lines once the child exits. A failed result
(`is_error: true`) is a **usage limit** when it carries `api_error_status:
429`. A result without that field — an older Claude Code — is one when its
message starts `You've hit your` or `You've reached your` and names a limit,
or names a `usage limit`. The provider's own account of the refusal, the
`rejected` rate-limit object of the turn's `rate_limit_event` (or of its
refused assistant message), gives the limit's type and reset time. The end
record of a failed turn shows `terminal_reason`, `api_error_status`,
`api_error` and that object in its native report.

A limited turn is continued once on another account: `ccc` sets the limited profile aside,
selects again, and when another profile wins outright it resumes the session
there with the prompt `Your previous turn was cut off by a usage limit on
another account. Continue from where you stopped.` That turn's result and
trailer — its profile — are the invocation's, and stderr names the hand-off
(`ccc: <profile> hit a usage limit: <message>; continuing session <id> on
<other>`). There is no retry when `--profile` was given, when no other profile
has a credential, or when selection could only fall back to `profiles` order;
nor for a retry that is limited in turn. Those end in exit 4, with the session
id in the trailer and `ccc: <profile> hit a usage limit: <message>; <why it was
not continued>` on stderr; a hand-off that could not start says so instead.
The same lines go into the invocation's `end` audit record as warnings,
together, after a hand-off, with the limited turn's native report. A
continuation that ran but whose result could not be written fails as that
write failure, not as exit 4. Codex limits are not recognised and stay
exit 1.

**Exhausted flags.** A limited turn on a profile — run, resume, continuation
or `--profile` alike — raises an **exhausted flag** on one of the account's
three quotas, its **buckets**, when the refusal gave a reset time in the
future, or, without one, when the usage reading shows the bucket's weekly
window spent (below):

| Limit type | Fable model | other model |
|---|---|---|
| `five_hour` | `five_hour` | `five_hour` |
| `seven_day` | `general` | `general` |
| anything else, or none | `fable` | `general` |

The flag records the time, the invocation id, the message, the reset time as
`until` and the limit type, and expires at `until` by itself. A refusal with
no future reset time, or one recognised only by its message, is handed off,
and `ccc` checks the profile's current usage reading:

- If the bucket's weekly window reads 99.9 % or more and publishes a reset
  still ahead, that bucket is flagged until that reset, with `<profile> was
  flagged <bucket> exhausted until <until>: the limit carried no reset time
  and its <bucket> window reads at least 99.9 %` among the warnings.
- A refusal on a Fable model whose Fable window is not at that level flags
  `general` when the general window is.
- Otherwise — the window below 99.9 %, no reset published, or no usable
  reading — nothing is flagged, with `<profile> was not flagged exhausted:
  the limit carried no reset time` among the warnings. When there was no
  usable reading — the broker could not be read, the usage daemon reports
  itself offline, it publishes no snapshot for the profile, or the snapshot
  is one selection would not score (login not ok, carried forward, or older
  than `stale_grace_s`) — `<profile> had no usable usage reading to check
  its weekly window: <reason>` follows it.
- A 5-hour limit with no reset time never flags from a reading.

Selection treats a profile flagged
for a bucket the model draws on as unusable — `five_hour` and `general` for
every model, `fable` for Fable models — with the reason `<bucket> exhausted
until <until> (flagged <at>)`, ahead of anything its usage snapshot says and
whether or not there is one: `ccc which` shows it, and its `--json` `out` is
`five-hour-exhausted` or `weekly-exhausted`. A flag holds against a snapshot
that disagrees: it records a refusal, the snapshot a poll. With the bus
enabled every host honours every host's flags (see "Bus"); `ccc budget clear
<profile>` lifts them early (see "Budget"), and `--profile` ignores them, so
it is the way to test an account.

## API key accounts

A Claude Platform API key with a monthly dollar budget — a Team plan's
included API credit, say — can sit beside the subscription profiles. By
default it is a last resort, the stage before the Fable reserve: `ccc` spends
it only when no profile can take a turn without spending general quota the
Fable bucket needs. A key that names models in `ahead_models` is also tried
ahead of every profile for those models, at a monthly pace (see "Ahead of
quota, at a pace" below). Either way `ccc` keeps its own
estimate of what the key has spent this month, and stops using it when that
estimate reaches the budget or when the Platform refuses a turn for spend.

```toml
[claude.api_keys.team]
key_file = "~/.config/ccc/keys/team.key"   # required; mode 0600, one non-empty line
budget_usd = 420.0                         # required; > 0
models = ["*fable*"]                       # required; globs over the resolved model
reserve_usd = 20.0                         # default 0; stop this far short of the budget
reset_tz = "UTC"                           # default "UTC"; IANA zone of the monthly refill
exhausted_patterns = ["*credit balance is too low*"]   # default as shown; globs over a failed turn's message
weight = 2.0                               # default 1; 1e-6 to 1e6; keys are tried by weight, highest first
ahead_models = ["*fable*"]                 # default []; globs over the resolved model tried ahead of quota
pace_end_earlier_h = 24.0                  # default 0; 0 <= h < 672; the pace line ends this long before month end

[[claude.api_keys.team.by_model]]          # first match wins; weight only
models = ["*opus*"]                        # required, non-empty
weight = 0.5                               # required; 1e-6 to 1e6
```

The table name (`team`) names the key everywhere: in the trailer's
`profile=`, in `--json`, in the session sidecar and the audit log, where
`auth` is `api-key`. It must be made of `[A-Za-z0-9._-]` and must not also be
in `[claude] profiles`. `budget_usd` must be finite and positive,
`reserve_usd` at least 0 and below `budget_usd`, `models` and
`exhausted_patterns` non-empty, and `reset_tz` a known zone; each is refused
by name at load. `models` has no default: nothing spends money on a model
class you did not name. `[claude] auth = "api-key"` is refused — a key is an
account of its own, not a way to authenticate profiles.

`reset_tz` sets the month the budget counts: the included credit is assumed
to refill at the start of the calendar month in UTC. Nothing in `ccc` checks
that. If the Platform console shows the credit refilling at midnight in
another zone, set `reset_tz` to that zone.

**A key turn** runs `claude` with `ANTHROPIC_API_KEY` set to the key (an
inherited one is overwritten) and with `ANTHROPIC_AUTH_TOKEN`,
`CLAUDE_CODE_USE_*`, `CLAUDE_CODE_OAUTH_TOKEN` and `CLAUDE_CONFIG_DIR`
removed, so the child uses `~/.claude` — the transcript store every profile
shares — and a session moves between a profile and the key in either
direction. The trust marker goes to `$HOME/.claude.json`. A key file that is
missing, not mode 0600 or not exactly one non-empty line fails the turn with
exit 2 before anything runs.

**Ahead of quota, at a pace.** Nothing in this paragraph happens until a key
names models in `ahead_models`; with the default empty list the key is a last
resort only. Each key has a pace line: it starts at 0 at the start of the
calendar month in `reset_tz` and rises evenly to `budget_usd - reserve_usd`
at `pace_end_earlier_h` hours before the month's end, then stays there. So
with `pace_end_earlier_h = 24` the line reaches the spendable budget a day
before the month ends, and the key is spent out just before the refill rather
than leaving money unused. In a month of 744 hours, a $555 budget with no
reserve and a 24-hour offset rises at $555 / 720 h, about $0.77 an hour. The
line follows the calendar month in `reset_tz`; a Platform cycle anchored
elsewhere makes it wrong, as it makes the ledger's month wrong. A zone's
midnight lies within 14 hours of UTC midnight, so an offset of at least 14
hours ends the line before the month's end whatever zone the Platform uses.

Before any profile is scored for a turn, the `api-key-paced` stage tries the
keys whose `ahead_models` match the model, in the order below, and takes the
first that passes the same gates as the `api-key` stage (not set aside, key
file present, `models` matching — a model `ahead_models` matches but `models`
does not never goes to the key), is in budget, and is **under its pace line**:
its spent figure across every host is below the line. With the bus on and the
broker unreadable, the other hosts' spend is unknown and the stage passes the
key over; with the bus off and the broker unreadable, the host's own ledger
is the whole picture. The note reads `API key <name> takes <model> ahead of
quota: $<spent> of $<pace> pace line ($<budget> budget, line ends <time>)`.
This stage spends money: for an `ahead_models` model, on every selection
while the all-hosts spend is below the line, even with every profile full of
quota. It reads no usage data, so it decides the same when the broker or the
usage daemon is down. A continuation after a usage limit and every
`ccc resume` turn go through it too, so a session moves to the key while it
is under its line and back to a profile when it is over. Selection for
`ccc launch` never runs it.

As a last resort the pace line does not apply. In the `api-key` stage a key
is taken whenever it is in budget, for any model its `models` match, with or
without `ahead_models` and above its line or not: running work that no
profile can take means the key should be spent. To keep a key off some work,
narrow its `models`; to keep it off all work, remove its
`[claude.api_keys.<name>]` table. A long dry spell can therefore spend the
key before the month's end. Last-resort spend counts against the same line,
so spend it carries above the line keeps the paced stage from taking the key
until the line catches up.

Each selection reads spend at that moment and turns in flight are not
counted, so several turns selected together while the key is just under its
line all take it, and spend can end above the line by their cost; the paced
stage then passes the key over until the line catches up. No stage spends past
`budget_usd - reserve_usd`, and `reserve_usd` remains the allowance for turns
in flight.

**When a key is spent.** `--profile <key>` on `ccc run` or `ccc resume` runs
the turn on that key, with no selection, no budget check and no exhausted
check; the turn is still charged and can still raise the exhausted flag.
Without `--profile`, besides the `api-key-paced` stage above, a key is
considered in the `api-key` stage whenever no profile can take the turn,
which means no profile scores above zero with the Fable reserve in force. A
profile whose general remainder is all held for Fable cannot take it
(`general quota is held for Fable`); with
`stage_order = ["quota", "fable-reserve", "api-key"]` such a profile spends
the reserve first, as before, and the key is considered only when no profile
is usable with a score above zero even without the reserve. A profile whose
general remainder is all held for interactive sessions cannot take it either
(`general quota is held for interactive sessions`), and under either
`stage_order` the key is tried before that reserve is spent (see
"Interactive reserve"). Being set
aside after a usage limit, having no credential, an exhausted flag for a
bucket the model draws on, the 5-hour floor, and a
stale, carried-forward or missing reading all mean a profile cannot take it.
The one exception is when the usage data is unavailable entirely (broker
unreachable, daemon offline) and some profile has no exhausted flag for the
model: then no key is considered and selection falls back to preference order
among the unflagged profiles. That exception governs the `api-key` stage
only: the `api-key-paced` stage reads no usage data. When every profile is flagged, the flags —
read from this host's own files whether or not the broker answers — say no
profile can take the turn, and a key is considered as usual.

Keys are tried by `weight`, highest first — the first `by_model` rule
whose `models` match the model sets it, else the key's own `weight`, else 1 —
and then in name order. A key takes no weekly-reset override, in its table or
its rules: it has no weekly bucket and no score for an earlier reset to pull
forward, so `weekly_reset_*` there is refused as an unknown field. The first
key that is not set aside, has its key
file, has a `models` glob matching the model, and is in budget takes the
turn, with a note: `no profile can take <model> (<reasons>); using API key
<name>: $<spent> of $<budget> spent this month`. A key is **in budget** when
it has no exhausted flag for the current month, its ledger can be read, and
its spent figure is below `budget_usd - reserve_usd`. Turns in flight are not
counted; `reserve_usd` is the allowance for them and for estimate drift.
Otherwise selection ends as it would without keys, with a note saying why
each key was passed over.

So `models = ["*fable*"]` gives the key to Fable work only, when every
account's Fable or general bucket is spent, and leaves non-Fable work to
spend the Fable reserve; `models = ["*"]` gives it to whichever class runs
dry first. A key whose `models` match non-Fable models is what protects the
Fable quota: non-Fable work moves to it once every profile's general
remainder is held for Fable. A subscription usage limit (see "Usage
limits") continues the session on a key when the rule holds over the profiles
left, including in a one-profile setup; a key turn refused for spend
continues on a profile that can take it, or ends in exit 4.

`ccc launch` uses a key only when asked twice. `ccc` does not measure what
an interactive session spends, so `--profile <key>` alone is exit 2 (`API key
account <name> is not budgeted at the terminal: ccc does not measure what an
interactive session spends; pass --force-unbudgeted to launch anyway`).
`--profile <key> --force-unbudgeted` launches the session on the key, Claude
only — an agent or recorded session on Codex or Goose is exit 2 (`API key
account <name> cannot be used by a <harness> session`), refused before a
resumed session's record is touched. A forced launch prints ``warning: API key
<name> at the terminal is unbudgeted: this session's spend is not charged to
the ledger, and no budget or exhausted check applies; correct the ledger with
`ccc budget set` ``; the message after `warning: ` also goes in the spawn
record's notes. When the
session ends, each turn its Stop hook recorded is added to the key's ledger
as an unmeasured turn — `turns` and `unmeasured_turns` rise, `usd` does not —
stamped with the time the session ended, and the level is published; a
ledger that cannot be written is a warning on stderr and in the end record,
and the exit code stands. No budget or exhausted check applies, and the
session never raises the exhausted flag: a refusal for spend shows in the
session itself. `--force-unbudgeted` needs `--profile`, and with a profile
that is not a key it is exit 2 (`--force-unbudgeted applies only to an API
key account; <name> is not one`). Selection for a launch never considers
keys, and reaches the interactive reserve after the Fable reserve. With
`[claude] profiles` empty there is no selection, so a key is used only
through `--profile`.

`ccc which <type>` prints one line per key under the candidate table, in name
order — the key's weight when it is not 1 (`api-key team weight 2: …`, with
` (by_model rule <n>)` when a rule set it), month, spent, budget, reserve,
`pace $<line now> (line ends <time>)`, exhausted flag, whether `models`
matches, `ahead: yes|no (<reason>)` for whether the `api-key-paced` stage
took it (`ahead: -` when `ahead_models` is empty), and `would be used:
yes|no (<reason>)`, where a key passed over because a heavier or earlier one
was taken reads `key <name> was taken first` — and `--json` carries the same,
`weight` included, under `api_keys`, with `pace_usd`, `pace_end`,
`month_end`, `broker_unreadable`, `ahead_models_match`, `ahead` and
`ahead_reason`. For example:

```
api-key team: month 2026-12 spent $168.08 of $555.00 reserve $0.00 pace $164.71 (line ends 2026-12-31T00:00:00Z) exhausted -; models match: yes; ahead: no (over its pace line: $168.08 of $164.71); would be used: no (a profile can take the work)
```
 It reads the budget each time, which with the bus enabled
publishes this host's spend level (see "Bus").

**Who can read the key.** A key turn's Claude session holds the key in
`ANTHROPIC_API_KEY`, so every process that session starts — shell commands,
tools, hooks, MCP servers, nested runs — can read it. Anything among them
that calls the Platform with it directly (a bare `claude`, a script, an SDK)
spends the key without the ledger seeing it; that is the estimate's blind
spot, and the exhausted flag and `ccc budget set` are the corrections. A
nested `ccc` run is not such a path. With a key configured, `ccc` gives
`ANTHROPIC_API_KEY` to a child only on a key turn, which it charges, or a
forced `ccc launch` (see above), whose spend it does not charge: a nested
Claude run on a profile or the ambient login has the variable removed, a
nested run on a key overwrites it and is charged, and every Codex and Goose
spawn — headless or `launch`, fresh or resumed — has an inherited
`ANTHROPIC_API_KEY` removed, with `note: ANTHROPIC_API_KEY removed from the
child's environment; an API key account is configured and a <harness> turn
is not charged to it` on stderr and in the spawn record. A `[goose.env]` entry
that sets the variable is kept. A nested `ccc` under a different site config
with no `[claude.api_keys]` does not apply the rule. So a key belongs only
under agents and in directories trusted with it.

## Budget

Each key has one ledger per host, at `<state home>/ccc/budget/<name>.json`
(state home is `$XDG_STATE_HOME`, else `~/.local/state`), written under a
lock beside it:

```json
{ "v": 1, "month": "2026-11", "usd": 137.42, "turns": 212, "unmeasured_turns": 3,
  "adjust_usd": 0.0, "exhausted": null, "cleared_at": null,
  "updated_at": "2026-11-10T14:03:11Z",
  "charges": [ { "at": "2026-11-10T14:03:11Z", "usd": 0.42 } ],
  "corrections": [ { "entered_at": "2026-11-09T21:41:07Z", "at": "2026-11-09T21:30:00Z",
                     "spent_usd": 120.0, "remaining_usd": 300.0, "adjust_usd": -1.3 } ] }
```

`month` is the current calendar month in the key's `reset_tz`; a ledger from
another month reads as empty, flag and clear included — that is the monthly
refill, and nothing is scheduled. `usd` sums, over this host's key turns
this month, the cost Claude Code states on each result for the calls that
process made since its previous result (`model_usage_since_last_result`);
`adjust_usd` is the manual correction below; this host's figure is
`usd + adjust_usd`. `charges` holds each measured turn's cost with the time
it was charged, and `corrections` each `ccc budget set`; both empty at the
refill. A ledger written by an older `ccc` reads as having none. A resumed turn (`ccc resume`, a usage-limit hand-off) is
charged only what that process spent, not the session's earlier cost that
Claude Code's running `total_cost_usd` carries over.

Every key turn is charged once, when it ends, whatever account picked it. A
turn that reports no cost — the child never started, was killed (`ccc kill`,
a signal), or printed no result stating `model_usage_since_last_result` — is
charged nothing
and counted in `unmeasured_turns`, so that count is a ceiling on how blind the
estimate is. A turn whose prompt was cut short is charged what it reported.
A ledger that cannot be read or written is a note on stderr and in the end
record's warnings, and the turn's result stands; selection passes over a key
whose ledger cannot be read until `ccc budget set` rewrites it.

A key turn that fails with a message matching one of the key's
`exhausted_patterns` (case-insensitive `*` globs) raises the **exhausted
flag** — the time, the invocation id and the message — and is then treated
as a usage limit: the key is set aside and the session continues on a profile
that can take it, or ends in exit 4 with its session id. The flag keeps the
key out of selection for the rest of the month, on every host that reads the
bus, until it is cleared.

```
ccc budget [--json]               # every key: month, spent (all hosts and this host), budget,
                                  # reserve, turns, unmeasured, in budget, exhausted flag,
                                  # pace line, latest correction; then every profile's exhausted flags
ccc budget set NAME --spent USD   # reconcile: make the all-hosts total equal USD
ccc budget set NAME --remaining USD [--at TIME]   # the console showed USD left at TIME
ccc budget clear NAME             # clear a key's or a profile's exhausted flags, for every reader
```

Each key's entry ends with its pace line and, when this host logged one this
month, its latest correction:

```
  pace: $164.71 now; line reaches $555.00 at 2026-12-31T00:00:00Z (month ends 2027-01-01T00:00:00Z); $3.37 over
  corrected: at 2026-12-09T21:30:00Z the Platform showed $386.92 remaining ($168.08 spent); entered 2026-12-09T21:41:07Z on this host
```

The pace line ends `$<x> under` while the spend is below it and `$<x> over`
at or above it. `--json` adds `pace_usd`, `pace_end`, `month_end`,
`broker_unreadable` and `corrections`, this host's corrections this month in
the order they were entered.

`set` writes `adjust_usd` on this host so that the total over every host
equals the figure the Platform console shows; the correction may be negative.
Exactly one of `--spent` and `--remaining` is given. `--remaining USD` is the
figure the console shows left of the monthly budget, and the spent figure is
`budget_usd` less it, so it means what the console says only when
`budget_usd` is the Platform's monthly figure; a value above `budget_usd` is
refused, and a negative one (overage) is accepted. `--at TIME`, an RFC 3339
date-time with an offset, says when the console showed the figure; it
defaults to now, and a time in the future or before the start of the key's
current month is refused. The reading is the baseline as of `--at`: the total
is set to it plus this host's charges after `--at`, and the line reads
`<name>: <month> spent set to $<now> as of now ($<reading> at <time> plus
$<after> charged here since) (correction $<adjust>)`. A later `set` replaces
an earlier one's effect whole, so the newest reading is always the baseline.

Two things keep such a correction from being exact. Other hosts' spend
between `--at` and the command is not known here and is not counted: for
each host whose record of the key shows turns this month and changed after
`--at`, `set` prints `note:
<publisher>/<host> has charged <name> since <time> (its record changed at
<time>); its spend after <time> is not known here and is not counted`. That
gap grows with the delay in logging the reading, so log a reading soon after
taking it, and if it was logged late, take a fresh reading and log it
promptly. And a key turn on any host that was running at `--at` is billed by
the Platform as it goes, so its part before `--at` is in the reading, and it
is counted again whole when it ends; the correction overstates spend by up
to the cost of the turns in flight at `--at`, with no note, until the next
correction. When exactness matters, read the console while no key turn is
running. In the month after upgrading from a `ccc` that kept no `charges`,
turns charged before the first timed one are counted as before `--at`, with
a note saying so.

With the bus enabled and the broker unreadable it refuses with exit 1 rather
than reconcile against a partial total. `clear` is for a false match or a
top-up: it sets this host's `cleared_at`, which outranks every older flag on
every host; when another host's flag is ahead of this host's clock it clears
one second past that flag and says so. All three publish this host's level
when the bus is enabled, and `clear` reports whether the publish reached the
broker. With the broker unreadable, the report ends `spend: this host only`.
`ccc budget` lists, by publisher and host, every record it ignored for being
from another month: publishers of one key must agree on its `reset_tz`. With
no key configured it says so, lists the profiles, and exits 0.

A profile's exhausted flags (see "Usage limits") live in one file per profile
and host, `<state home>/ccc/limits/<profile>.json`, written under a lock
beside it:

```json
{ "v": 1,
  "buckets": { "fable": { "at": "2026-11-11T13:46:07Z", "session": "416f28da",
                          "message": "You've reached your Fable limit. …",
                          "until": "2026-11-13T04:00:00Z",
                          "kind": "seven_day_overage_included" } },
  "cleared_at": null, "updated_at": "2026-11-11T13:46:07Z" }
```

Every write drops the flags that have expired or been cleared. A file that
cannot be read counts as no flags, with a warning on stderr, and the next
flag or clear replaces it: a flag is advice, and a damaged file must not take
a profile out of use. A file that cannot be written costs one warning on the
turn (`could not record <profile> as exhausted: …`) and the turn's outcome
stands. `ccc budget` lists each configured profile after the keys —
`team01: fable exhausted since <at> until <until>: <message>`, or
`team01: exhausted: no` — and `--json` adds `profiles`, a map from each
profile to its flags in force by bucket. `clear` on a profile sets the file's
`cleared_at`, lifting every bucket's flag on every host at once (there is no
per-bucket clear), with the same one-second rule as a key; a bucket still
exhausted refuses its next turn, which is handed off and flags it again.

**What the estimate does not see**: a `ccc` killed mid-turn (its turn is not
even counted as unmeasured), a `ccc launch --force-unbudgeted` session (its
hook-recorded turns are counted as unmeasured, its spend is not charged, and
turns after the last Stop hook or in a session `ccc` did not outlive are not
counted at all), anything that spends the key without going
through `ccc` (see "Who can read the key"), another tool that spends the key
and publishes nothing, and the gap between Claude Code's estimate and the
bill. `reserve_usd`, the exhausted flag and `ccc budget set` are the three
corrections; for drift, `ccc budget set <key> --remaining <console figure>
--at <when you read it>` re-bases the estimate on the console's reading. A pattern that never matches leaves the key's turns failing with
exit 1 until the estimate reaches the budget; the message is in the end
record, and the fix is one more glob in `exhausted_patterns`.

## Bus

With `[bus] enabled`, every `ccc run`, `resume` and `launch` publishes what it
is doing into the **agent tree** on the usage broker. The budget read sums
every host's spend on a key whether or not the bus is enabled. Every `ccc`
process that needs the broker opens one connection, used for the usage
readings and every host's account records. It caches every topic it reads
and never reads one from the server twice. The bus switch decides only
whether `ccc` publishes. The tree is defined by
[claude-usage-mqtt](https://github.com/rnortman/claude-usage-mqtt) — its
README's "The agent tree" section is the schema — under the same
`topic_prefix` as the usage data, and the bus takes its broker settings from
the same `[mqtt] config`.

```toml
[bus]
enabled = true              # default false: nothing published
publisher = "ccc"           # default "ccc"; [A-Za-z0-9._-]; the <publisher> topic segment
host = "atlas"              # default: the hostname, other characters replaced by '_'
prompt_chars = 0            # default 0; N > 0 publishes the prompt's first N characters as `title`
flush_timeout_ms = 2000     # > 0; the most a clean exit waits for queued publishes
```

Per invocation `ccc` publishes, under `<prefix>/agents/<publisher>/<host>/`:

- `session/<invocation id>`, retained while the invocation runs and
  republished about every 30 seconds, with an MQTT 5 expiry of 90 seconds so
  a `ccc` that dies stops showing within that: the invocation id, its parent
  and trace (as `parent` and `root`), harness, model, agent, account and its
  kind (`subscription` or `api-key`; absent in ambient mode and for Codex and
  Goose), cwd, pid, the harness session id once known, the turns' summed
  `cost_usd` when they reported one (for Claude, what each process's results
  stated in `model_usage_since_last_result`, never the session's running
  total), and under `meta` the command, effort,
  `auth`, the agents config path, and on the end its exit code and launch
  turn count. It is republished with the new account after a usage-limit
  hand-off.
- `ended`, not retained, when the invocation ends: the final record, with
  `ok` (exit 0), `ended_at` and `duration_ms`; the retained record is then
  withdrawn.
- `account/<key>` for each API key, retained without expiry: this host's
  month-to-date figure, turns, unmeasured turns, budget, exhausted flag and
  clear — after every charge, every flag, every `ccc budget` and the start of
  every `run`, `resume` and `launch`.
- `account/<profile>` for each subscription profile, retained without expiry:
  a `subscription` record with period `-` and `usd` 0 carrying this host's
  exhausted flags by bucket (`exhausted_buckets`) and its clear — after every
  flag, every clear, every `ccc budget` and the start of every `run`, `resume`
  and `launch`. A host on
  `ccc` 0.5.1 or earlier neither publishes nor honours profile flags. With
  the bus enabled, a profile name must be topic-safe (letters, digits, `.`,
  `_`, `-`), or the config is refused.

The prompt is not published unless `prompt_chars` is set: prompts carry
whatever the caller put in them, and a broker is a wider audience than a 0700
state directory. Every host needs a distinct `host`: two hosts publishing the
same name overwrite each other's spend and the total under-counts.

The broker user needs read on `<prefix>/#` and write on
`<prefix>/agents/<publisher>/#`. The write covers each process's non-retained
`<prefix>/agents/<publisher>/<host>/sync` marker, which it publishes to itself
to find the end of the broker's retained data. With mosquitto:

```
user ccc
topic read claude/usage/#
topic write claude/usage/agents/ccc/#
```

The broker must be MQTT 5 and honour message expiry, or the records of a
crashed `ccc` stay retained for ever. A broker that refuses the publisher's
subtree says so in its acknowledgement, and each publishing `ccc` process
reports it once: `note: the broker refused a publish (<reason>); check the
ACL for <prefix>/agents/<publisher>/#` — on stderr and in the end record's
warnings for `run`, `resume` and `launch`, on stderr for `ccc which`, and as
a line of `ccc budget`'s report.

Nothing here can block a spawn. The connection is opened at process start,
in the background. The first read waits until the broker has delivered its
retained data — the usage daemon's status message or, with the bus on,
`ccc`'s own sync marker — normally a few milliseconds on a local broker, and
never longer than `[mqtt] timeout_ms` from the open. Later reads are answered
from the cache at once; a limit continuation's key budgets and profile flags
are resolved at its own clock. A connection not up by then costs one note with
the bus on, and the rest of the process runs without broker data, with
budgets read from this host's ledgers and limits files alone. A clean exit
waits at most `flush_timeout_ms` for queued publishes.
Nothing in `ccc` reads the session records yet; they are there for dashboards
and other tools.

## Process management

`ccc status` reports process state in text or, with `--json`, as structured
records. A spawned agent sees only the subtree below its own invocation (not
itself), including running and finished subagents and their session ids.
Ancestry is matched against every recorded harness first; the nearest recorded
ancestor wins. Inherited `CCC_TRACE_ID` and `CCC_PARENT_INVOCATION_ID` are only
fallbacks, so removing or spoofing them does not widen a live managed agent's
scope, and agents cannot use `--trace`.

A human shell without an anchor sees unfinished invocations across the catalog,
including their ancestors. `--trace` selects one complete trace, and a
trace-only inherited environment also selects that trace. A harness that `ccc`
did not spawn is necessarily treated as a human shell because no record can
match it. Stripping lineage for a detached or new `run` breaks the audit tree,
although foreground `status` and `kill` authority is recovered through
ancestry.

The trust boundary is exact: the anchor comes from `/proc`, matched to `child`
records in the caller's own `~/.local/state/ccc`. Commands do not escape an
agent subtree, but this is not a sandbox against an agent that rewrites
user-owned state and already has `kill(2)`; audit trust is the trust in that
directory.

`idle` is a best-effort transcript-mtime signal, so a long tool call can appear
idle. Ended invocations are `done`, `failed`, or `killed`; unfinished
combinations are `running`, `stopping`, `orphaned`, `lost`, or `unknown`.
Matching zombies and dead tasks count as dead and are never presented as able
to do work.

`ccc kill` resolves invocation prefixes or full session ids and signals leaves
first. For an agent, `--all` means all targets in its local subtree; a human
shell must also provide `--trace` when using `--all`. Normal supervisor
signalling forwards to the harness and then its descendants as needed; an
orphan is signalled directly. `--now` skips the normal grace, `--grace SECS`
overrides it, `--no-wait` returns without waiting for confirmation, and
`--json` selects structured output. Targets are identity-checked before any
signal. Exit status 0 means all targets are dead or were signalled, 1 means a
target survived, and 2 means usage or scope was refused.

Session sidecars are persisted early and protected by
`sessions/<id>.lock`, and an orphan must pass the admission check before it can
be controlled. `--no-session-persistence` and `--ephemeral` are passthrough
options that intentionally make a harness session unrecoverable.

Shutdown uses the configured `[process].kill_grace_s` (10 seconds by default),
plus a fixed one-second capture drain. A held-open-stream warning means that a
process left behind by the harness still owns an output pipe. Signalling is
Linux-first; on non-Linux systems liveness can remain unknown.

## Roleless launch

`ccc launch` with neither an agent type nor `--resume` opens a plain
interactive Claude Code session: no agent definition, no `--agent`, but ccc's
usage-driven account choice for the model, its preset session id and its
session recording. It is Claude only, so `--harness` is refused.

The model is `--model`, else `[launch] model`, else `opus`; the effort is
`--effort`, else `[launch] effort`, else Claude's own default. Environment
overrides, `[agents.*]` and `[agents."*"]` do not apply: they configure agent
types, and this launch has none. The model is looked up once in
`[launch.aliases]`, then in the built-ins (`opus` → `opus[1m]`,
`fable` → `fable[1m]`, which Claude resolves to its current model); any other name, such as a full model string
or Claude's own `sonnet`, is passed through verbatim. The account is scored
against the expanded model, so `--model fable` picks a profile with Fable
budget. A bad `[launch]` value fails only a roleless launch, naming the key,
and a `--effort` on the command line bypasses a bad `[launch] effort`. The
prompt-cache TTL is `--cache-ttl` or Claude Code's default, as for every
launch, with a `5m` set aside on a subscription while `[claude]
force_1h_cache_on_subscription` is on; there is no `[launch]` key for it.

The session is recorded like any other launch, with no agent, and
`ccc resume` and `ccc launch --resume` reopen it with its model, effort and
working directory.

## Interactive resume and forking

Every `ccc launch` records its session like `ccc run` does: a fresh Claude
launch under its preset id before the harness starts, a Codex launch under the
thread id of its last completed turn when it exits. A Codex launch that quits
before any turn completes records nothing and says so on stderr. Switching
sessions inside the TUI (`/resume`, `/clear`, `/new`) is recorded too: a
session that already has a record keeps it, and a brand-new one is recorded
under this launch's agent and settings.

`ccc launch --resume <session-id>` reopens a recorded session — from `run`,
`resume` or `launch` — at the terminal; a trace prefix from `ccc log` reopens
that trace's root session, and an invocation or session id prefix the session
it names. The harness, agent, model, effort,
sandbox and working directory come from the record, so `--cwd` and
`--harness` are refused; the Claude account is selected as it is for
`ccc resume`, `--profile` included, and the record is rewritten to the account
the session ran under. A session whose `ccc` is still running is refused with the same
message as `ccc resume`; fork it instead. The prompt-cache TTL is the one
recorded setting it does not take from the record: it is `--cache-ttl` or
Claude Code's default, with a `5m` set aside on a subscription while
`[claude] force_1h_cache_on_subscription` is on, and the record keeps its
value for a later `ccc resume`.

`--fork` (on `resume` and `launch --resume`) starts a new session from the
recorded transcript. The original's sidecar and lock are never touched, so a
live subagent can be forked while it works: `ccc` says so on stderr and the
fork sees the transcript as written so far. The fork's id is learned from the
harness — the JSON result, the Stop hook or the Codex notify — and saved with
`forked_from` naming the parent; it is printed in the trailer and the end
record. A fork quit before its first completed turn leaves nothing behind and
reports no session.

Verified with codex-cli 0.155.1: both `codex resume --include-non-interactive`
and `codex fork` accept a thread created by `codex exec` and show its
transcript.

The session's recorded harness remains pinned even if a later definition
policy disallows it. The matching body-only overlay is re-read on every resume,
so edited or newly added prompt content takes effect for that recorded harness.

## Goose

[Goose](https://github.com/aaif-goose/goose) runs agents on self-hosted,
OpenAI-compatible models (llama-server, vLLM, ollama), with far less trust
than Claude gets. Goose has no sandbox of its own, so ccc gives it none of
Goose's tools: every tool the model has is ccc's, and each is confined to what
the operator grants, except Goose's own `load_skill`, which Goose always adds.
With Goose's home pointed at an empty directory, `load_skill` reaches only the
skills compiled into Goose (in 1.57.0, `goose-doc-guide` and `web-search`).
Those are text, and they grant no capability.

```sh
ccc run goose-explorer "What does this repository do?" --cwd ~/src/some-repo
ccc run goose-coder "Fix the failing test" --cwd ~/wt/fix --allow-exec ~/src/proj
```

A run is `goose run` headless, with `--no-profile` and one extension per tool
role: `box` for `read`, `write` and `shell`, whose tools run in a sandbox (see
[Goose box](#goose-box)), and `ccc` for `ccc`, whose tools run subagents on the
host. Tool names are `box__read_file`, `box__list_dir`, `box__glob`,
`box__grep`, `box__write_file`, `box__edit_file`, `box__shell`,
`ccc__ccc_run`, `ccc__ccc_resume` and `ccc__ccc_wait`; Goose offers no other.

- **Session ids.** ccc mints a UUID, passes it to Goose as the session name
  and records it before the spawn, because Goose's JSON output carries no
  session id. The trailer and `--json` show it, and `ccc resume` takes it.
- **Results.** The last assistant message is the result. A turn Goose reports
  as failed is exit 1 with Goose's stderr. A turn stopped by `--max-turns` is
  exit 1, `goose stopped at --max-turns`, rather than Goose's question to a
  human. Goose failing before it has a session (no provider, unreachable
  endpoint, unknown model) prints no JSON: exit 3, with both output tails.
- **Resume** uses the session's recorded confinement policy; `--allow-*` on
  `ccc resume` is refused. `[goose.env]` applies anew on every spawn; the model
  is the recorded one. A `ccc` binary moved since the session was created
  fails the resume at extension start (exit 3); one upgraded in place works.
- **Fork** is refused (exit 2): Goose has no headless fork, and its
  interactive fork copies the parent's name, which is ccc's session id.
- **Working directory.** Goose itself always runs in `<root>/work`, an empty
  directory ccc owns, so nothing a model writes is where Goose loads plugins,
  settings, skills or hints from. The run's real directory is named in a
  preamble ahead of the agent's body, is where its tools act, and is what the
  session records. Goose therefore does not read a project's `.goosehints`,
  `AGENTS.md` or skills; an agent whose body says to reads them with its
  tools.
- **`ccc which <goose agent>`** prints, under the resolution line, the policy a
  run in the current directory with no `--allow-*` would get:
  `goose_tools=… goose_agents=… read_roots=… write_roots=… exec_roots=…`;
  `--json` carries it as `goose_policy`.
- **Goose's own approval** is off (`GOOSE_MODE=auto`): the confinement is
  ccc's. Goose's adversary inspector can be added as a second layer by putting
  `adversary.md` in `<root>/config/`; it judges calls with the same model and
  lets a call through when that model errors.

### Goose confinement

Each run computes a policy from the definition's `goose_tools`, its working
directory and the `--allow-*` flags, records it in the session, and enforces
it. The roots:

- **Read roots:** the working directory, each `--allow-read DIR`, and every
  write root.
- **Write roots** (needs `write`): the working directory, plus each
  `--allow-write DIR`.
- **Exec roots** (needs `ccc`): the directories `ccc_run` may start subagents
  in — the working directory when the agent does not also have `write`, plus
  each `--allow-exec DIR`. An agent with `ccc` and no exec root is refused
  (exit 2, naming `--allow-exec`).

Each `--allow-*` must name an existing directory and is resolved to its real
path at spawn. They are refused (exit 2) on a Claude or Codex resolution, on
`ccc resume` and `ccc launch --resume`, and when `goose_tools` lacks the
group: `--allow-write` without `write`, `--allow-exec` without `ccc`.

**Protected directories.** A write root may not be, contain, or lie inside
any of these (exit 2, naming the conflict): ccc's site-config and
agents-config directories; `agents_dir`; ccc's state directory
(`~/.local/state/ccc`); the Goose root; `$HOME` or an ancestor of it; a
dot-named entry of `$HOME` or anything inside one (`~/.claude`, `~/.config`,
`~/.ssh`, …); `[claude] token_dir` and `profiles_dir`; an inherited `CLAUDE_CONFIG_DIR`
or `CODEX_HOME`; every directory on `PATH`; the directory of the `ccc`
binary; the directories of `CCC_CLAUDE_BIN`, `CCC_CODEX_BIN`, `CCC_GOOSE_BIN`
and a `[goose] bwrap` given as a path. The file tools overwrite in place and
an exec bit survives that, so a write root over a `PATH` or harness-binary
directory would let the model replace a program that runs the next time a
child starts. A run with write roots also refuses a relative or empty `PATH`
entry, which could resolve against a write root. There is no knob.

**Write/exec separation.** A write root may not overlap the *execution
surface* of any exec root (exit 2, naming both). The surface is the exec
root's project top — the nearest ancestor, itself included, holding a `.git`
— and, when that `.git` is a file (a worktree or submodule), the git directory
it names and that directory's common directory. Every harness and every git
command in a child's tree reads its project configuration from inside that
surface: `.claude/settings.json`, `.git/config`, a `Makefile`. Separation means
the model can write none of it, so running a read-only Claude reviewer through
`ccc_run` never runs a command the model planted. The cost: an agent that
writes code and runs reviewers needs its write root and its exec roots in
different trees, such as a separate worktree, and a Goose writer cannot edit
the tree its reviewers run in within one Goose subtree. An exec root inside a
git repository rooted at `$HOME` has `$HOME` as its project top, so every write
root under `$HOME` is refused.

**Down the chain: containment.** A subagent that `ccc_run` starts is a
`ccc run` with `--goose-nested`: a Goose child takes its write and exec roots
only from the `allow_write` and `allow_exec` arguments, each checked against
its parent's roots, and its working directory is only a read root (a writer
child with no `allow_write` is refused, naming `allow_write`). The `ccc` tools
also refuse, without starting anything, a working directory, an `allow_exec`
entry, or a `ccc_resume` session whose execution surface does not lie inside
the run's own exec surfaces. What that guarantees, by induction down the
chain: every directory a subagent is started in, at any depth, has its
execution surface inside the top-level run's exec surfaces, and every write
root in the subtree lies under the top-level write roots, which separation
keeps out of those surfaces. No Goose agent in the subtree can plant project
configuration that any harness or git invocation in the subtree then loads.
It does not limit what a child's own tools allow: a Claude or Codex child runs
under its own definition's permissions, so allowlisting a Claude agent with
`Bash` in `goose_agents` grants what that agent can do, and a `ccc run` such an
agent makes is a new top-level run under those permissions.

Containment refuses some harmless layouts: a worktree or nested repository
under an exec root whose git directory lies elsewhere is refused even when
nothing can write there; grant such a tree with `--allow-exec` on the
top-level run, where its whole surface is checked against the write roots.

**`ccc_run`, `ccc_resume` and `ccc_wait`.** `ccc_run` runs an agent in
`goose_agents`, in a directory under an exec root (default: the first), with
optional `allow_read`/`allow_write`/`allow_exec` lists that must lie under the
run's own read, write and exec roots. Every path argument must already be
canonical — absolute, with no `..` and no symlink on it — and is refused
otherwise, so a link the model made is never followed. `ccc_resume` takes a
full session id, no trace prefix, and admits only a session of an allowlisted
agent whose working directory passes the `ccc_run` check, whose recorded Goose
policy (if any) is no wider than the run's own, and that was never opened at a
terminal (see [Goose at the terminal](#goose-at-the-terminal)). Goose fails a
tool call after a fixed 300 s, so each call waits at most `[goose]
tool_wait_s` and then replies `{"status":"running","run":"<n>"}`; `ccc_wait`
on that run waits again. Subagents appear under the Goose agent in `ccc log`
and `ccc status`.

**When the Goose turn ends** with subagents still running, the `ccc` tools
send each a SIGTERM and wait up to `[process] kill_grace_s`, and their sessions
stay resumable. When the Goose run itself is killed (`ccc kill`, or a signal to
its `ccc`), the usual descendant sweep SIGKILLs every survivor once Goose has
exited, as for any harness's nested `ccc run`, so those subagents may not
finish their records.

**What ccc cannot police.** Everything under a write root is model-authored.
A file there that a human or an unconfined step later runs — a `Makefile`
target, a git hook, an `.envrc` — runs with that person's or step's rights.
Review it before executing it.

### Goose box

The `read`, `write` and `shell` tools run in a
[bubblewrap](https://github.com/containers/bubblewrap) sandbox, one per Goose
run, rebuilt from the recorded policy on every resume. The kernel enforces the
roots: the model sees only what is mounted, whatever path, symlink or `..` it
uses, and a write outside a write root and the box's own `/tmp` fails with
"Read-only file system" or "No such file or directory".

- **Mounts:** `/usr` and `/etc` read-only, and `/bin`, `/sbin`, `/lib`,
  `/lib64` as the host has them; fresh `/proc`, `/dev` and an empty `/tmp`;
  each `[goose] box_ro` entry read-only; the `ccc` binary read-only; read roots
  read-only and write roots read-write, at their own paths. The box's root
  is read-only. Exec roots are not mounted. `$HOME`, `/run/user` and the host's `/tmp` are absent. Roots and
  `box_ro` entries are opened one path component at a time without following
  links and mounted by descriptor, so a root replaced by a symlink since it was
  recorded fails the run (exit 2 before Goose starts, exit 3 if the swap lands
  after) and is never mounted.
- **Namespaces:** every one bwrap offers is new. The network is a private
  loopback, so the model cannot reach the network, the model endpoint or
  other processes, and cannot create namespaces. The box dies with Goose.
- **System calls:** a seccomp filter limits sockets to ones that stay in the
  box. `socket` works only for IP, on the private loopback, and netlink;
  every other family, Unix-domain and vsock included, fails with
  `EAFNOSUPPORT`. `socketpair` works only for connected stream and seqpacket
  pairs, which reach only each other; a datagram pair fails with
  `EAFNOSUPPORT`. So nothing in the box can connect to, send to or listen on
  a socket under any mounted path, or reach a host vsock service. The filter
  also refuses io_uring (`ENOSYS`) and every 32-bit syscall (`EPERM`). Pipes
  still work. Software that needs a Unix-domain listener fails in the box: a
  test that starts a daemon on a path socket, Python `multiprocessing`
  managers, and starting a Python `multiprocessing` process under
  `forkserver`, the default from Python 3.14 (`fork` and `spawn` work). On a
  Linux architecture other than little-endian x86_64 or aarch64, a Goose run
  that needs a box is refused (exit 2).
- **Environment:** cleared, then `PATH` from `[goose] box_path`,
  `HOME=/tmp/home`, `TMPDIR=/tmp`, `LANG=C.UTF-8`, `TERM=dumb`. API keys in
  Goose's environment never reach the model.
- **`/etc` is readable**, because the loader, TLS roots and git need it.
- **Everything mounted is readable**, `box_ro` entries included:
  `~/.cargo` brings `~/.cargo/credentials.toml` with it.
- **`shell`** runs `/bin/sh -c` in the working directory with no stdin,
  returning output and exit status when `sh` exits. A call is killed, with its
  process group, after `timeout_s` (default and maximum `[goose]
  tool_wait_s`). Background jobs keep running until the box ends, so long work
  goes `cmd > log 2>&1 &` and is polled through `log`; a background job's
  unredirected output is lost.
- **No resource limits.** A fork bomb or runaway build loads the host until the
  call times out, the turn ends or `ccc kill`.
- **One residual:** a FIFO under any mounted path (a read root, a write
  root, a `box_ro` entry or a system directory) is a host path, whether it
  was there before the run or the model made it in a write root. A host
  process that has it open, or opens it later, exchanges bytes with the box;
  a read-only mount does not stop this. ccc does not look for FIFOs, and
  nothing ccc runs opens one. Keep a named pipe that a host program reads
  commands from out of every root you grant and every `[goose] box_ro` entry.
- **A write root that is a git worktree** has its git directory unmounted, so
  `git` fails inside the box. Granting the git directory with `--allow-write`
  is subject to the separation rule above.

On a system other than Linux, a Goose run that needs a box is refused (exit 2).

### Goose at the terminal

`ccc launch <goose agent>` opens `goose session` with the same tools, box,
`--allow-*` flags and checks as `ccc run`; `ccc launch --resume` reopens a
Goose session the same way, and `--fork` is refused. It prints one note at
start: tools added in the session with `/extension` or `/builtin` stay with it
on resume.

ccc writes a Goose plugin, `<root>/.agents/plugins/ccc/hooks/hooks.json`, whose
hooks record each completed turn when ccc launched Goose (`CCC_GOOSE_HOOK` and
`CCC_GOOSE_SESSION`, which ccc manages like `CCC_TRACE_ID`) and do nothing
otherwise. The end record carries the launch's session id, the last answer in
that session and the number of turns. A session started inside the TUI with
`/new` is not recorded: at exit ccc prints `note: the launch ended in a Goose
session started with /new (…)` naming the session to reopen. That note without
a `/new` means the plugin did not run; check that it is present and enabled.

A session opened at a terminal is marked so in its record, fresh or resumed,
and the mark is never cleared: a human may have added tools a confined agent
must not inherit, so `ccc_resume` refuses it. `ccc resume` and
`ccc launch --resume` by a human are unaffected.

## Audit log

`ccc log` reads the append-only records under
`~/.local/state/ccc/audit/<trace-id>.jsonl` and the chronological index in
`traces.jsonl`. Records describe `start`, `spawn`, `turn`, and `end` events;
prompts, results, callback payload details, and native diagnostics are retained
in the trace file. The trace file is authoritative. A start is written before
the index, so a process dying in that window is shown as unindexed; an indexed
trace whose file is missing is reported as a dangling entry. Missing,
unreadable, or malformed indexes do not hide trace files.

With no selector, `ccc log` lists roots. A unique trace-id prefix or `--latest`
selects a trace and renders its invocation tree. `--flat` renders strict
timestamp order, including interleaved sibling events, and `--verbose` prints
full ids and retained multiline details. `--json` is available only with a
selector and emits one object containing `trace`, optional `index`, and joined
`invocations`, plus `joins` when the trace has joined roots (below); the `t`
tags and all known record fields are preserved, but JSON byte-for-byte identity
with the JSONL input is not promised. `--flat` and `--json` require a
selector; `--json` cannot be combined with `--verbose`.

A trace is one conversation's workflow, across resumes. A top-level command
that starts a conversation mints a trace. `ccc resume` or `ccc launch --resume`
run from a plain shell continues in the trace its session came from — the one
the session's record names as its last holder — as a new root of that trace
with its own invocation id and its own index line marked `joined`. Its
subagents land in that trace too, so `ccc log <trace>` shows the work done
before and after every resume. A fork from a shell, a session record that
names no trace, or a trace whose file is gone starts a new trace instead. A
resume run inside another workflow stays in the caller's trace.

The plain listing prints one row per joined line beside the trace's own row,
at the resume's time and with the resume's own cwd, config and environment;
its ROOT reads `<cmd> <agent> (joined <inv>)`, `<inv>` being the joined root's
invocation id. `--latest` counts a trace's joined resumes, so a workflow
resumed from a shell is the latest from the moment the resume starts. The tree
header is followed by one `joined <inv> <cmd> <agent> started …` line per
joined root. Traces split into pieces by shell resumes before this version are
not reassembled: each piece renders on its own, and the next shell resume of
such a session joins the newest piece.

### Resuming what `ccc log` lists

The ids `ccc log` prints are resume arguments. The TRACE column of the plain
listing is a unique trace-id prefix, and both resume commands continue that
trace's root session:

```
ccc log 12345678
ccc launch --resume 12345678
ccc resume 12345678 "Continue the work"
```

`--fork` works with either form, and a `note:` on stderr names the full trace
id and the session it resolved to. The root is the invocation the index names for
the trace, or, for an unindexed trace, its single invocation without a parent;
its session is the one `ccc log` shows for it. A trace whose root is missing,
ambiguous or never recorded a session is refused rather than continued through
a child or another root. An ambiguous prefix is refused with the full candidate
ids; copy a full id from `ccc log --verbose`. The root is the trace's origin
root, the one its first index line names, even when roots joined later hold
other sessions; a `(joined <inv>)` row is continued by its `<inv>`.

To continue a particular subagent, pass the invocation id its tree line leads
with, or the start of its `session=`/`thread=` value without the `…`:

```
$ ccc log 12345678
├─ 12345678 launch orchestrator …
│  └─ 816ab4cc run designer … session=c66663f2-4e71-…
$ ccc resume 816ab4cc "Revise section 3"
note: invocation 816ab4cc-… in trace 12345678-… resolves to session c66663f2-4e71-…
$ ccc resume c66663f2 "Revise section 3"
note: session prefix c66663f2 resolves to session c66663f2-4e71-…
```

An invocation prefix continues the session that invocation last held; a
session prefix matches the names of the session records, including sessions
no audit record mentions. Both are looked up together, and matches naming the
same session count once. Matches naming several sessions are refused:
`ambiguous selector <arg>; matching invocations: <trace>/<inv>, …; matching
sessions: <id>, …; use a full id from `ccc log --verbose``. An invocation that
never recorded a session is refused with the trace to inspect when nothing
else matches. This lookup reads every trace file containing the argument, so
it is slower than a trace prefix.

Arguments are tried in this order, first hit wins: an existing session record
of that exact name, which is always that session; a trace-id prefix, where an
ambiguous one is refused rather than looked up further; then invocation and
session id prefixes. A trace prefix that happens to also start an unrelated
invocation or session id resolves to the trace. An older trace resumes the same native session even if it has
continued since: the continuation, or fork, starts from that session's current
transcript, not a snapshot at the listed trace. Every form joins the session's
trace from a shell like an exact id. The session's record must still
exist and pass the usual checks — an unknown session, one in use, or one whose
recorded owner is still running is refused as for an exact id.

The index records both config paths (site and agents, each marked
`(missing)` when the file did not exist; the listing's `CONFIG` and `AGENTS`
columns, the trace header's `config …` and `agents …`) and the recognized
`CCC_*` variables by value: `CCC_CONFIG`, `CCC_AGENTS_CONFIG`,
`CCC_CLAUDE_BIN`, `CCC_CODEX_BIN`, `CCC_GOOSE_BIN` and the overrides.
Name-only unknown variables are rendered as `<unrecognized>`. `CCC_TRACE_ID`,
`CCC_PARENT_INVOCATION_ID`, `CCC_GOOSE_HOOK` and `CCC_GOOSE_SESSION` are
managed by `ccc`; users and agents should not set them. Stripping the inherited environment breaks lineage. Claude session
ids may be pre-minted and are shown when available. `ccc` remains resident for
interactive launch, returns the harness exit status, injects Codex `notify`,
Claude `Stop` or Goose plugin callbacks, and records the session so `ccc resume`/`ccc launch
--resume` can find it. A row that continues a recorded session is suffixed
`(resumes <inv>)` — `(forks <inv>)` for a fork — naming the invocation that
last held the session before it, `(resumes <inv> in trace <trace>)` when that
holder ran in another trace, and `(resumes a session from outside this
trace)` when neither the record nor the trace names one. A user Codex notify is replaced; a later
passthrough Claude `--settings` replaces the injected hook and the
definition's `allowed_mcp_servers`. The hidden
`ccc hook` command is internal. No transcript file is parsed.

Audit writers hold the per-file lock through the end seek, tail check, complete
write, and flush, so concurrent appends do not interleave; a short write can
still lose that record, and the next append inserts a newline before its own
record when needed. Readers diagnose and skip damaged or non-UTF-8 lines
locally, so one damaged record does not hide its neighbors. An unterminated
damaged tail is treated as truncated (and may be the one record lost), while
turn counts include only readable turn records.

## Development

```sh
make setup-hooks   # point git at .githooks; prints what to install if a hook's tool is missing
make check         # fmt, clippy, test, brenn-scrub init --check — what pre-commit runs
```

`make check` and the hooks need
[`brenn-scrub`](https://crates.io/crates/brenn-scrub) and the `gitleaks`
release it pins on `PATH` (`cargo install --locked brenn-scrub`).
`make rust-check` runs the Rust checks alone, as CI does.
`make publish-check` dry-runs `cargo publish` against crates.io; run it on a
committed tree.
