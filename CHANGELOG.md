# Changelog

## Unreleased

## 0.16.0 — 2026-12-18

- **Fixed: `ccc log` now shows a resumed workflow whole.** Each workflow is
  recorded in the audit log as a *trace*, the unit `ccc log <trace>` shows.
  Until now, resuming a session from a shell (`ccc resume` or
  `ccc launch --resume`) started a fresh trace, so the subagents launched
  before the resume vanished from the view. A shell resume now continues in
  the trace its session came from, as an extra top-level entry of that trace,
  and `ccc log <trace>` shows the work from before and after every resume in
  one tree. In the trace listing each such resume gets its own row, marked
  `(joined <inv>)` (`<inv>` being the resume's invocation id), and
  `--latest` picks a workflow from the moment it is resumed. A fork from a
  shell still starts a new trace. Workflows already split by resumes before
  this version are not stitched back together; the next shell resume joins
  the newest piece.
- **New: resume by the ids `ccc log` prints.** `ccc resume` and
  `ccc launch --resume` now also accept a unique prefix of an invocation id
  (the short id each `ccc log` tree line starts with) or of a session id (the
  `session=`/`thread=` value), so a subagent can be resumed without digging
  its session id out of `ccc log --json`. A full session id and a trace
  prefix work as before and are tried first; a prefix matching several
  sessions is refused with the candidates listed. The argument is shown as
  `<ID>` in `--help`.
- In `ccc log` trees, a resumed row now names the invocation that last held
  the session: `(resumes <inv>)`, `(resumes <inv> in trace <trace>)` when
  that was in another trace, or `(resumes a session from outside this
  trace)`, which replaces `(session created outside this trace)`. Forks read
  `forks` in place of `resumes`. `ccc log --json` gains a `joins` list for
  traces with joined resumes.

## 0.15.0 — 2026-12-11

- **Changed by default: Claude runs on a subscription now always use the
  1-hour prompt cache.** Claude Code can cache a conversation for 5 minutes
  or for 1 hour. On a Claude subscription (a `[claude] profiles` login or
  your ambient `claude` login) both cost the same plan usage, so the longer
  cache is free and saves rebuilding it after a pause. A new setting,
  `[claude] force_1h_cache_on_subscription`, on by default, makes ccc ignore
  a `cache_ttl: 5m` on subscription runs, wherever it came from (agent
  definition, override or `--cache-ttl`, on `run`, `resume` and `launch`),
  and leave the main conversation on Claude Code's subscription default
  (1 hour, falling back to 5 minutes once you are past your plan limit).
  ccc prints a note on stderr when it does this. It also sets Claude Code's
  subagents, compaction and session titles, which otherwise default to 5
  minutes, to 1 hour (`CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL=1h`). Runs on
  an API key (`[claude.api_keys]`), where the 1-hour cache costs 1.6x as
  much, keep the TTL the agent definition or overrides choose.
  To keep the old behaviour, set `force_1h_cache_on_subscription = false`.
  Turn it off too if your ambient login or an `auth = "config-dir"` profile
  is in fact a Console (API-billed) account: ccc cannot tell that apart from
  a subscription.
- The audit log's `spawn` record now records the cache TTL the Claude child
  was actually given (`cache_ttl`, `null` where a `5m` was set aside) and a
  new `subagent_cache_ttl`; `ccc which` shows both for the account it
  picks. A Claude child no longer inherits
  `CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL` from its parent's environment
  when ccc sets none.

## 0.14.0 — 2026-12-11

- **New: an agent definition can deny Claude tools (`disallowed_tools`).**
  List the tools a Claude agent must not have, whether or not it also
  sets `tools`: built-in tools such as `Agent` (Claude Code's in-session
  subagents, which run outside `ccc`) and `RemoteTrigger` (which creates
  cloud scheduled tasks in the claude.ai account), and MCP tools by
  pattern: `mcp__*` for all of them, `mcp__<server>` or `mcp__<server>__*`
  for one server's, `mcp__<server>__<tool>` for one tool. `ccc` passes the
  list to Claude Code as `--disallowed-tools` on every `run`, `resume`,
  fork and `launch`. Names are not checked, so a misspelt entry denies
  nothing; an entry containing a comma is refused.
- **New: an agent definition can choose which MCP servers Claude loads
  (`allowed_mcp_servers`).** Name the configured servers to load; `[]`
  loads none, and leaving the key out keeps today's behaviour (every
  server). claude.ai connectors cannot be named, so setting the key drops
  them. `ccc` passes the list in the settings it hands Claude Code, which
  one-shot runs now also receive when the key is set. A `--settings` of
  your own in `[claude] extra_args`, or after `--` on `ccc launch`,
  replaces `ccc`'s and with it this list.
- Both keys apply to Claude only (Codex and Goose ignore them), are
  recorded with the session so a `resume` or fork keeps the lists it
  started with, and appear in the audit `spawn` record and in `ccc which
  --json`. See the README's agent-definition section.

## 0.13.0 — 2026-12-11

- **Breaking (config): three broker timing keys are removed.**
  `[claude.selection] mqtt_quiesce_ms`, `[claude.selection]
  mqtt_timeout_ms` and `[bus] connect_timeout_ms` no longer exist, and a
  config that still sets any of them is refused at load with `unknown
  field`. Delete them. Their replacement is one key, `[mqtt] timeout_ms`
  (default 3000): the longest a `ccc` process waits for its broker
  connection and the broker's stored data on its first read.
- **Faster account selection: no more 1.5 s wait per broker read.** `ccc`
  reads usage readings and every host's account records (API-key spend
  and exhausted flags) from the MQTT broker. It used to connect afresh for
  each read and wait for 1.5 s of silence before trusting what it had, up
  to three times in one `ccc run`. Each `ccc` process now opens one broker
  connection at start, keeps the latest message on every topic it reads,
  and answers every later read from that copy. The first read waits only
  until the broker has delivered its stored data, normally a few
  milliseconds on a local broker; if that takes longer than `[mqtt]
  timeout_ms`, `ccc` prints one note and goes on with what arrived.
- **Changed: with the bus off, `ccc` still reads other hosts' records.**
  The *bus* is `ccc`'s publishing of its own state to the broker (`[bus]
  enabled`). Turning it off now only stops publishing: selection and
  `ccc budget` still count the other hosts' API-key spend and exhausted
  flags. If the broker cannot be read, such a host falls back to its own
  files and `ccc budget` reports `spend: this host only`, as before.
- **Changed: when this host republishes its budget levels.** With the bus
  on, this host's per-key spend level and per-profile exhausted flags are
  now republished once at the start of every `run`, `resume` and `launch`,
  and by every `ccc budget`, rather than at every account read. `ccc
  which` no longer publishes them.
- **New broker topic (additive):** with the bus on, each `ccc` process
  publishes one non-retained marker on
  `<prefix>/agents/<publisher>/<host>/sync`, which tells it when the
  broker has sent everything stored. Broker ACLs that already allow
  `write <prefix>/agents/<publisher>/#` cover it.
- **Dependency:** `claude-usage-mqtt-client` and `claude-usage-mqtt-core`
  move from 0.4.0 to 0.6.0.

## 0.12.0 — 2026-12-11

- **Fixed: API keys work again for `ccc run` and `ccc resume`.** Since
  0.8.0, one-shot Claude children have run with
  `CLAUDE_CODE_ENTRYPOINT=ccc`, and Claude Code does not use an API key
  while that variable is set. A turn on an API key account now has the
  variable removed; turns on a subscription profile keep the `ccc` label.
- **Changed: a usage reading of 100% no longer takes an account out by
  itself.** The usage endpoint rounds, so it can report 100% while a
  little quota is left. Readings above 99.9% now count as 99.9%, and an
  account's quota is treated as spent only once Claude Code has actually
  refused a turn on it with a usage limit, which `ccc` records as an
  *exhausted flag* (see "Exhausted flags" in the README). What to expect:
  - An account whose limit was reached outside `ccc`'s view (another
    client, a `ccc launch`, a host without the bus) gets tried once; that
    turn is refused and continued on another account, and the account is
    then flagged.
  - A refusal that carries no reset time now also flags the account when
    its weekly usage reads 99.9% or more, until that window's published
    reset, so the account is not tried again and again. Below 99.9% such a
    refusal still only warns, as before. A new warning explains when no
    usable usage reading was available to check.
  - With `weekly_reset_earlier_h` set (below), `ccc launch` can land on a
    drained account read at 100% in its last hours and meet Claude Code's
    limit message there. Relaunch with `--profile <other>`.
- **Changed: accounts near their weekly reset now get spent down to the
  last fraction of a percent.** Selection favours an account by its
  remaining quota divided by the hours until its weekly reset, and that
  divisor had a floor of one hour (`[claude.selection] min_time_left_h`).
  The floor now defaults to 0.1 h, so in its last hour an account's pull
  grows up to tenfold and a small remainder such as 0.1% can win a turn
  instead of resetting unused. This also reaches `ccc launch`: a launch
  can land on an account in its last hour, is not moved elsewhere when it
  hits the limit, and `ccc launch --resume <id>` may pick the same account
  again until a one-shot turn's refusal flags it or it resets; add
  `--profile <other>` to move it. Set `min_time_left_h = 1.0` to restore
  the old behaviour.
- **New: `[claude.selection] weekly_reset_earlier_h`, one weekly-reset
  offset for every account.** Until now the "treat the weekly reset as
  this many hours earlier" knob could only be set per profile. Set
  globally, it applies to every profile that sets none of its own (a
  profile opts out with `weekly_reset_earlier_h = 0`). Together with the
  new floor, the single line

  ```toml
  [claude.selection]
  weekly_reset_earlier_h = 2
  ```

  makes each account the clear pick in its last two hours while it has
  quota, so it is drained before it resets. Things to know:
  - It applies to every selection: one-shot turns, `ccc launch`, and the
    continuation of a turn cut off by a usage limit.
  - The cost: turns running on the account when it runs out are refused
    and continued once elsewhere; a continuation refused again ends in
    exit 4 and can be resumed.
  - With the Fable reserve on (`reserve_general_for_fable = true`, the
    default), a nearly spent account usually has no general quota left
    over for non-Fable turns, so only Fable turns drain it.
  - `ccc which` marks a reset moved by this setting with
    `([claude.selection] weekly_reset_earlier_h)`.

## 0.11.0 — 2026-12-09

- **New: an API key can take chosen models ahead of subscription quota, at
  a monthly pace.** Until now an API key was only a last resort, used when no
  subscription account could take a turn. A key can now name models it
  should take first, while it is under a pace line that spreads its monthly
  budget evenly across the month:

  ```toml
  [claude.api_keys.team]
  ahead_models = ["*fable*"]   # default []: the key is a last resort only
  pace_end_earlier_h = 24.0    # default 0; the line reaches the budget this long before month end
  ```

  The pace line starts at 0 at the start of the month (in the key's
  `reset_tz`) and rises to `budget_usd - reserve_usd` at
  `pace_end_earlier_h` hours before the month ends, so the key runs out just
  before the refill rather than leaving money unused. While the key's spend
  across every host is below the line, every turn on an `ahead_models` model
  goes to the key, even with quota left on every profile. Over the line those
  turns go to the profiles until the line catches up. The last resort is
  unchanged: when no profile can take a turn, an in-budget key is spent on
  any model its `models` match, above its line or not. Spend above the line
  then keeps the key from going ahead of quota until the line catches up.
  None of this happens until a key names models in `ahead_models`; with the
  default empty list selection is unchanged.

  `ccc which` shows the line and whether the key goes ahead, e.g.
  `api-key team: month 2026-12 spent $168.08 of $555.00 reserve $0.00 pace
  $164.71 (line ends 2026-12-31T00:00:00Z) exhausted -; models match: yes;
  ahead: no (over its pace line: $168.08 of $164.71); would be used: no (a
  profile can take the work)`; `--json` adds `pace_usd`, `pace_end`,
  `month_end`, `broker_unreadable`, `ahead_models_match`, `ahead` and
  `ahead_reason`, and its `stage` can now be `api-key-paced`. `ccc budget`
  shows a `pace:` line under each key.

  Details: this is a new selection stage, `api-key-paced`. It always runs
  first and may not be named in `stage_order` (such a config is refused at
  load). When the MQTT usage broker is configured but cannot be read, other
  hosts' spend on the key is unknown, so the stage passes every key over. It
  reads no subscription usage data, so it decides the same when the usage
  daemon is down: an under-line key then takes `ahead_models` turns even
  though a profile is available. The line follows the calendar month in
  `reset_tz` (default UTC); if you are unsure which zone the Platform's month
  uses, a `pace_end_earlier_h` of 14 or more ends the line before month end
  in any zone.

- **New: `ccc budget set` takes the console's remaining figure and the time
  you read it.** `ccc budget set team --remaining 386.92 --at
  2026-12-09T21:30:00Z` records that the Platform console showed $386.92
  left of the key's monthly budget at that time; spend this host charged
  after it is added on top. `--at` needs a time zone offset (`Z` or e.g. `-05:00`)
  and defaults to now. `--spent` still works, with or without `--at`. The
  ledger now keeps a timed list of charges and the corrections made (older
  ledgers still read; spend from before the upgrade has no times), and
  `ccc budget` shows the latest correction as a `corrected:` line. Other
  hosts' spend between the reading and the command is not counted, and
  `set` names each host that may have some: log a reading soon after taking
  it.

## 0.10.0 — 2026-12-07

- **New: an interactive reserve, so you can still start `ccc launch` when
  quota runs low.** An interactive session (`ccc launch`) cannot run on an API
  key, so once every account's general weekly quota was used up, subagents
  carried on on a key but there was no account left to launch the root
  session on. You can now hold back part of one account's general quota for
  interactive use:

  ```toml
  [claude.selection]
  interactive_reserve_profiles = ["work", "personal"]   # default []: off
  interactive_reserve_pct = 15.0                        # default 15, > 0 and <= 100
  ```

  Of the listed accounts, the one whose weekly general quota resets furthest
  in the future holds the reserve; if it has less left than the reserve, the
  next one holds the rest. When another listed account resets, it takes over,
  so the old holder's reserved quota can be used before it resets. Automatic
  account selection leaves the reserve alone: a one-shot turn (`ccc run`,
  subagents) uses an in-budget API key first, and only when no key can take
  the turn does it spend the reserve; a launch spends it only when no other
  account has quota. To run on the reserve on purpose, launch with
  `ccc launch --profile <holder>`. Fable work never uses the reserved part.

  `ccc which` shows who holds the reserve and when that may change, e.g.
  `interactive reserve: work holds 15.0 % of general (real general reset
  …)`, or `interactive reserve: nothing held`; `--json` has the same as a
  top-level `interactive_reserve` array. With the list empty (the default),
  selection is unchanged.

  Details: the reserve is spent by a new selection stage,
  `interactive-reserve`, that always runs after every stage in `stage_order`
  and may not be named there (such a config is refused at load);
  `ccc which --json`'s `stage` can now be `interactive-reserve`. Turns that
  spend the reserve note `no profile has general quota beyond the interactive
  reserve; <profile> spends into it`, and an account the reserve alone ruled
  out reads `general quota is held for interactive sessions`. The reserve is
  soft: with no usage data, or when nothing else is usable, the last-resort
  fallback can still pick a holder; listing the reserve accounts late in
  `[claude] profiles` keeps the no-data fallback off them.

## 0.9.0 — 2026-12-06

- **An API key is now spent before the Fable reserve.** For non-Fable work,
  `ccc` holds back the general quota each profile's Fable bucket will need.
  When that zeroed every profile, `ccc` used to score them again without the
  reserve and spend it, so general quota went on Sonnet, Opus or Haiku and the
  Fable quota it was held for could no longer be used that week; a key was
  tried only when no profile scored above zero even then. Now a key whose
  `models` match the model, and that is in budget, takes the turn first, and
  the reserve is spent only when no key does. A site with such a key
  therefore spends it earlier than before. The order is the new
  `[claude.selection] stage_order`, default
  `["quota", "api-key", "fable-reserve"]`;
  `stage_order = ["quota", "fable-reserve", "api-key"]` restores the previous
  behaviour. It must name each stage once with `quota` first; anything else
  is refused at load. A profile the reserve alone zeroed now says `general
  quota is held for Fable` (in `ccc which`, its tier-2 note and the key
  note) where it said `weekly score is zero`; a turn that spends the reserve
  notes `no profile has general quota beyond the Fable reserve; <profile>
  spends into it`; and `ccc which --json` has a new top-level `stage`
  (`quota`, `api-key`, `fable-reserve` or `null`).

## 0.8.0 — 2026-12-06

- **`ccc run` and `ccc resume` sessions identify themselves as `ccc`.**
  Claude Code records which client started each session and reports it with
  its requests. It labels every `-p` session `sdk-cli`, whether the label is
  unset or inherited as `cli`, so ccc's one-shot sessions were
  indistinguishable from `claude -p` run by hand.
  Their Claude children now run with `CLAUDE_CODE_ENTRYPOINT=ccc`, overriding
  any inherited value. With that label Claude Code would make one extra
  background request per run to generate a session title, so they also get
  `CLAUDE_CODE_DISABLE_TERMINAL_TITLE=1`. `ccc launch` keeps Claude Code's
  own `cli` label and its terminal and session titles: it now removes
  `CLAUDE_CODE_ENTRYPOINT` from the child's environment, so a launch started
  from inside a `claude -p` session is no longer labelled `sdk-cli`.

- **The "5-hour window is at or below its floor" reason now shows one
  decimal place.** claude-usage-mqtt (the daemon that supplies `ccc` with
  usage readings) now passes on the usage endpoint's fractional percentages.
  Rounded to a whole number, a profile with 0.6 % left at the default 1 %
  floor was reported as `(1 % left, floor 1 %)`; it now reads
  `(0.6 % left, floor 1 %)`. Whole values print as e.g. `15.0 %`; the floor
  still prints as configured. `ccc which` already showed one decimal and is
  unchanged.

## 0.7.0 — 2026-12-05

- **Fixed: Claude Code's account dialog and agent view broke `ccc` sessions.**
  Claude Code now records which signed-in account wrote each transcript, and
  when a session is resumed under a different account it holds the first
  message until you choose an account. Its "copy" option continues the
  conversation under a new session id. `ccc` chooses the account on purpose
  and often resumes on a different one, so `ccc launch --resume` kept hitting
  this prompt when profiles sign in through their config directory (long-lived
  tokens and API keys don't record an owner). Separately, the agents view's
  background daemon could take over a `ccc launch` session. It restarted the
  session under a new id, kept it running after the launch ended, and
  `ccc --resume` of the original id then opened a stub of the conversation;
  `ccc` warned "the harness reported session id …, expected …". Every Claude
  child now runs with `CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG=1` and
  `CLAUDE_CODE_DISABLE_AGENT_VIEW=1`, overriding any inherited value. Agent
  view outside `ccc` is unaffected.

- **Choose Claude's prompt-cache lifetime per agent.** Claude Code keeps a
  prompt cache that expires after 5 minutes by default; a new `cache_ttl`
  setting (`5m` or `1h`) chooses it per agent. Set it in the agent
  definition's frontmatter, in `[agents.<type>]` or `[agents."*"]` config,
  with `CCC_CACHE_TTL_<AGENT>` / `CCC_CACHE_TTL_ALL`, or per run with
  `--cache-ttl` on `ccc run`. `ccc resume` reuses the session's value
  (`--cache-ttl` overrides it). `ccc launch` takes only `--cache-ttl` — an
  interactive session paced by a human is where the 1-hour cache pays off.
  Codex and Goose ignore the setting. `ccc which`, the audit log and the
  trace index now show the TTL in effect.
  **Changed:** a Claude child no longer inherits
  `CLAUDE_CODE_PROMPT_CACHE_TTL` from `ccc`'s environment. If you exported
  it, use `CCC_CACHE_TTL_ALL` for one-shot runs and `--cache-ttl` for
  `ccc launch`. Older `ccc` versions refuse a definition carrying
  `cache_ttl` as an unknown field.

- **`ccc launch` can run an interactive session on an API key account, when
  forced.** `ccc launch --profile <key>` used to be refused outright, because
  `ccc` cannot measure what an interactive session spends. It is still
  refused on its own, but now names the way out: add `--force-unbudgeted` and
  the Claude session starts on the key, with a warning that its spend is not
  charged to the key's budget and that no budget or exhausted check applies.
  When the session ends, each turn it recorded is added to the key's ledger
  as an unmeasured turn (the turn count rises, the dollar figure does not);
  correct the dollar figure with `ccc budget set`. Codex and Goose sessions
  cannot use a key, and `--force-unbudgeted` with a profile that is not a key
  is an error. Metering an interactive session's real cost remains open work.

## 0.6.2 — 2026-11-23

- **Fixed: a Claude subagent waiting on a background agent was cut off after
  ten minutes.** A one-shot Claude subagent that started a background agent
  and ended its turn to wait for it was stopped by Claude Code's print-mode
  background-wait ceiling ten minutes later, and `ccc` reported an ordinary
  finished turn whose work had been killed. Every one-shot Claude child now
  runs with `CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=0`, which disables the
  ceiling; an inherited value is overwritten. The child now also waits for a
  background shell or monitor with no deadline of its own, which the ceiling
  used to stop after ten minutes; `ccc kill` stops such a child.

## 0.6.1 — 2026-11-13

- **Fixed: a resumed or handed-off Claude turn was charged the whole
  session's cost to date.** Claude Code's `total_cost_usd` is a running total
  that a `claude -p --resume` process restores from its transcript, so every
  `ccc resume` and every usage-limit hand-off continuation re-charged
  everything the session had cost before it, on the key ledger and in the
  bus session record's `cost_usd`. A Claude turn is now charged the sum of
  the costs its results state for that process's own calls
  (`model_usage_since_last_result`); a process none of whose results states
  one is an unmeasured turn. `--json` gains `native.turn_cost_usd`, the
  figure charged; `native.total_cost_usd` is still Claude Code's raw running
  total. Ledgers already inflated are corrected with
  `ccc budget set NAME --spent <console figure>`.

## 0.6.0 — 2026-11-12

- **Usage limits are recognised from Claude Code's structured error.** A
  one-shot Claude turn now runs with `--output-format stream-json
  --verbose`, and a failed result carrying `api_error_status: 429` is a usage
  limit whatever its message says. The Fable-quota refusal (`You've reached
  your Fable limit…`), which ended as an ordinary failure (exit 1) with no
  hand-off, is now continued on another account. The message match remains
  as a fallback for older Claude Code builds and also accepts that wording.
  A failed turn's end record now shows the structured error fields.
- **A refused subscription account is flagged per quota and skipped by every
  host until the quota resets.** A limited profile turn records an exhausted
  flag on the quota that refused it — the 5-hour window, the weekly general
  quota or the weekly Fable quota — with the provider's reset time, in
  `<state home>/ccc/limits/<profile>.json`, and publishes it on the bus.
  Selection, on this host and every host reading the bus, treats a profile
  flagged for a quota the model draws on as unable to take the turn, so an API
  key takes it when one is in budget; with the broker down the flags still
  steer the fallback to configured order. `ccc which` shows the reason.
- With usage data unavailable (broker unreachable, daemon offline) and
  every candidate profile flagged exhausted for the model, an in-budget API
  key takes the turn. In 0.5.1 no key was considered whenever usage data
  was unavailable and there was a candidate profile; that still holds when
  some candidate is unflagged.
- **`ccc budget clear` takes a profile**, lifting all of its flags on every
  host, and `ccc budget` lists each profile's flags (`profiles` in `--json`).
- Every selection now makes the account read on the bus when a key or a
  profile is configured, where before only a selection that reached the keys
  did.
- With `[bus] enabled = true`, a `[claude] profiles` name that is not
  topic-safe (letters, digits, `.`, `_`, `-`) is refused at config load,
  since the profile's flags are published under its name. A config valid in
  0.5.1 with the bus on and such a name must rename the profile.
- Requires `claude-usage-mqtt` 0.4.0, whose bus records carry per-quota
  exhausted flags.

## 0.5.1 — 2026-11-11

- **An API key now takes a turn whenever no subscription profile can.**
  Before, a profile at its 5-hour floor or with doubtful usage data (stale,
  carried forward, no snapshot, a missing weekly window, bad login) held the
  key back, and ccc sent the turn to a profile with no quota left for the
  model, where it would hit a usage limit. Now any profile that cannot take
  the turn lets the key take it, including a setup where no profile has a
  credential. The one exception: when usage data is unavailable entirely
  (broker unreachable, daemon offline), ccc still picks a profile in
  configured order and leaves the key alone.
- **`make check` now passes inside an unprivileged container.** Tests that
  need a real bubblewrap sandbox (the "Goose box") now skip themselves, still
  reporting a pass, when the host cannot start one: for example a container
  that does not let bwrap create namespaces or mount `/proc`, or a host
  without `bwrap`. Everywhere else they run as before. The other Goose tests
  now use a stand-in `bwrap`, so they no longer need a host that can start
  a box. ccc's own behaviour is unchanged. The README now says that a
  Goose agent that needs a box is refused at startup on such hosts.
- Fixed two tests that failed inside containers or under load: the boot-clock
  test now checks that the clock advances at the right rate instead of
  comparing its starting point to the kernel's (container tools such as lxcfs
  report a container's own uptime), and a test with a stand-in `claude` that
  could exit before ccc finished sending it the prompt now reads the whole
  prompt first.

## 0.5.0 — 2026-11-11

- **Choose which Claude accounts get spent first.** When ccc picks a
  subscription account for a turn, you can now tilt the choice toward
  particular accounts, for all models or only some. Set the knobs in the
  account's `[claude.selection.profile.<name>]` table:
  - `weight` multiplies the account's score (default 1, allowed range
    0.000001 to 1000000).
  - A pretend weekly reset makes ccc treat the account's weekly quota as
    resetting sooner than it really does. Use `weekly_reset_earlier_h` to move
    it a fixed number of hours earlier every week, or `weekly_reset_at` to
    give a time in the current week. The pull toward the account gets
    stronger as the pretend reset gets closer. After that time passes, the
    account stays strongly preferred until its real reset, as long as it has
    quota left. `min_time_left_h` sets how strong that preference is.
  - To set different values per model, add `[[…profile.<name>.by_model]]`
    rules that match model names with globs. The first matching rule wins.

  The knobs only reorder accounts that are equally usable. An account whose
  5-hour window is nearly spent does not get ahead of one with room, and the
  knobs never decide whether an API key is used. `ccc which` shows what each
  knob changed for each account. See "Priority knobs" in the README.
- **API keys can be ordered by `weight`.** When several API keys could take a
  turn, the highest `weight` is tried first, with per-model `by_model` rules
  as for profiles. Keys are still used only after every subscription account
  is out of quota. `ccc which` now says `key <name> was taken first` when
  another key was chosen ahead of one.
- New settings that make no sense are rejected when the config is loaded, with
  the setting named. That includes a weight out of range, both reset forms in
  one table, and a `by_model` rule with no `models` or no knob.
- `ccc which --json` now includes each candidate's `weight` and its weekly
  reset times after any pretend reset (`resets_g`, `resets_f`), and each API
  key's `weight`.

## 0.4.0 — 2026-11-10

- **New harness: Goose, for self-hosted models.** ccc can now run agents
  through [Goose](https://github.com/aaif-goose/goose) against an
  OpenAI-compatible server you host (llama-server, vLLM, ollama). Because such
  models get less trust than Claude, Goose agents are locked down hard: they
  get only the tools ccc provides, and only the ones their definition names.
  A definition opts in with `harness: goose` and a `goose_model`, picks its
  tools with `goose_tools` (`read`, `write`, `shell`, `ccc`), and, if it may
  start subagents, lists which agent types in `goose_agents`. Definitions that
  do not name Goose in `harness` never run on it. Site settings go under
  `[goose]` in the config, model-server settings under `[goose.env]`, and
  `CCC_GOOSE_BIN` / `CCC_GOOSE_MODEL_*` work as they do for the other
  harnesses. `agents/goose-explorer.md` is a read-only example.
- **You decide which directories a Goose agent can touch.** It may read its
  working directory plus anything passed with the new `--allow-read` flag on
  `ccc run` and `ccc launch`; write with `--allow-write` (and the working
  directory, if it has `write`); and start subagents in `--allow-exec`
  directories. ccc refuses grants that would let the model tamper with things
  that run later: a write directory may not cover ccc's own config or state,
  dot-directories in `$HOME`, anything on `PATH`, harness binaries, or a
  project a subagent will run in. Any directories a Goose agent grants to the
  subagents it starts must lie within its own grants (a Claude or Codex
  subagent still has whatever tools its own definition gives it). The README's *Goose confinement* section has the full
  rules and what they guarantee.
- **Requirement: bubblewrap.** Goose agents that read, write or run commands
  need [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`) 0.8 or
  later with unprivileged user namespaces. Their file and shell tools run in a
  bubblewrap sandbox with no network, a cleared environment, a read-only root
  and only the granted directories mounted; a system-call filter also blocks
  most socket types and io_uring. A run fails at the start if the sandbox
  cannot be created. See the README's *Goose box* section, including the few
  things the sandbox does not stop.
- **API key accounts.** A Claude Platform API key with a monthly dollar
  budget — a Team plan's included API credit, say — can now sit beside the
  subscription profiles as a last resort. Configure it under
  `[claude.api_keys.<name>]`: the key file, the budget, which models it may
  serve (no default, so nothing spends money on a model you did not name), a
  reserve to stop short of the budget, and the time zone of the monthly
  refill. `ccc` uses the key only when no subscription profile can take a
  turn because its quota is spent — never because usage data is missing or
  doubtful — and `--profile <name>` on `ccc run` / `ccc resume` uses it
  directly. `ccc launch` refuses a key, because `ccc` cannot see what an
  interactive session spends. `ccc which` shows each key and whether it would
  be used. **Before relying on a key, work through the README's "Before you
  rely on this" checklist:** which credential the Platform bills and how it
  refuses a turn when the credit is gone are assumed, not tested.
- **A spend budget per key, and the new `ccc budget` command.** Each key turn
  is charged the cost Claude Code reports into a monthly ledger on each host;
  turns that report no cost are counted as unmeasured. When the Platform
  refuses a turn for spend (recognised by the key's `exhausted_patterns`),
  the key is flagged exhausted and stays out of use until `ccc budget clear`,
  and the session carries on on a subscription profile if one can take it.
  `ccc budget` shows each key's month; `ccc budget set NAME --spent USD`
  corrects the estimate to the figure in the Platform console.
- **Sessions and key spend published to MQTT (the "bus").** With
  `[bus] enabled`, every `ccc run`, `resume` and `launch` publishes a live
  record of itself — harness, model, agent, account, working directory,
  cost, and its parent session — to the same MQTT broker that carries the
  usage data, in the shared "agent tree" that claude-usage-mqtt defines so
  other tools and dashboards can read it too. Each host also publishes its
  spend on each key, so budgets count every host's spend and an exhausted
  flag reaches every host at once. The prompt is published only if you set
  `prompt_chars`. Requires claude-usage-mqtt 0.3.0 or later, an MQTT 5 broker
  that honours message expiry, and a broker user with write access to
  `<prefix>/agents/<publisher>/#` (the README's "Bus" section has the ACL).
- **Behaviour change: under `auth = "token"`, a stray `ANTHROPIC_API_KEY`,
  `ANTHROPIC_AUTH_TOKEN` or `CLAUDE_CODE_USE_*` in the environment no longer
  stops `ccc`.** It used to refuse to run, naming the variable; it now
  silently removes them from the Claude child, as `config-dir` auth always
  has. This lets a `ccc` run nested under an API key turn start on a
  profile. The cost: such a variable left in your shell is no longer
  reported. It is still never passed to a subscription turn.
- **Behaviour change: with an API key account configured, Codex and Goose
  children no longer inherit `ANTHROPIC_API_KEY`.** `ccc` removes it, with a
  note on stderr and in the spawn record, so a nested run cannot spend the
  budgeted key unseen. A Goose provider that needs an Anthropic key must get
  it from `[goose.env]`, which is kept. Without `[claude.api_keys]` nothing
  changes.
- `ccc resume`, `ccc launch` and `ccc launch --resume` work with Goose
  sessions, reusing the directory grants recorded when the session began;
  `--fork` is refused. A Goose agent cannot resume a session a human has
  opened at the terminal.
- `ccc which` on a Goose agent shows the directory grants a run would get.
- Goose telemetry is always off, and Goose ignores your own Goose settings:
  it runs with an empty home directory and cannot download its model catalog.
- **`--model fable` and `--model opus` now follow the current release.** The
  built-in aliases expand to Claude's own aliases, `fable[1m]` and `opus[1m]`,
  instead of pinned version strings, so Claude Code picks the current model
  (Fable 5.2 today; `fable` was stuck on 5.1). The bundled example agents use
  the same aliases. A `[launch.aliases]` entry still wins if you want to pin a
  version.

## 0.3.0 — 2026-10-27

- **Upgrade note: subagents no longer bypass permissions by default.** The
  default `[claude] permission_mode` is now `auto` instead of
  `bypassPermissions`, so Claude subagents fail closed: an action Claude's
  classifier denies fails as a tool call, and where Claude Code reports auto
  mode unavailable no subagent can do its work, instead of every
  permission check being off. The mode is read on every spawn, resumes
  included, so a session started before the upgrade resumes in `auto`. A site
  that relied on the old default keeps it with `permission_mode =
  "bypassPermissions"` under `[claude]`.

## 0.2.1 — 2026-10-22

- `ccc` is installable from crates.io: `cargo install --locked ccc-harness`
  (the crate is `ccc-harness`; the binary is still `ccc`). The usage-data
  libraries it depends on, `claude-usage-mqtt-core` and
  `claude-usage-mqtt-client`, now come from crates.io at 0.2.1 instead of a git
  revision; they are the same code as 0.2.0.
- The README now opens with installation: requirements (Linux, a Rust
  toolchain, a C compiler for the TLS stack, a logged-in `claude`), the install
  lines, and a quick start from nothing to a first `ccc run` — including the
  two things to know before it: subagents run with
  `--permission-mode bypassPermissions` by default, and every Claude run marks
  its `--cwd` trusted for that account. The reference sections follow, with the
  audit log moved after the features that produce it.
- The published crate leaves out the repository's git hooks, Claude Code
  settings, CI workflow and agent instructions; the binary is unchanged.
- `make publish-check` dry-runs `cargo publish`.
- `make setup-hooks` points git at the repo's `.githooks` and reports any
  missing hook tools; the README's Development section documents it.
- Known gaps in `ccc` that were noted only in code comments are now listed in
  `TODO.md`.

## 0.2.0 — 2026-10-18

- **Upgrade before the usage daemon.** `ccc` now reads usage data from
  `claude-usage-mqtt` 0.2.0, the daemon that publishes each account's quota
  usage. Deploy this `ccc` first: an older `ccc` cannot read 0.2.0's reports
  and falls back to plain preference order when choosing an account. This
  version reads both the old and the new report format.
- When an account's usage figures are out of date, `ccc which` and the
  fallback message now say why, in the daemon's own words (with control
  characters escaped so they cannot disturb the terminal).

## 0.1.0 — 2026-10-13

Initial public release.
