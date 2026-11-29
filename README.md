> **Partial retirement, 2026-07-04.** `amassada-server` (the standalone HTTP/WS
> service, its `canvases/`-serving multi-tenant project registry, its
> `Dockerfile`, and its CI build) is retired. Amassada's job as a
> user/agent-facing *service* — decomposing a hard question into
> independently-resolved voices and recomposing them — is now the
> `occitan/amassada` Fondament skill, available to every agent, backed by
> `corrier-core::agent_subjects`'s mechanical layer. See
> `Occitan/docs/superpowers/specs/2026-07-05-amassada-as-agent-skill-design.md`.
> This repo's `amassada-agent` pod (a component agent, same shape as the other
> 8) is unaffected and continues to run from Caissa's `component-agents` chart.
>
> **`amassada-core` itself is not retired.** It continues as a library crate:
> Caissa's `caissa-core::graph_context` and Charradissa's `charradissa-core`
> (transport, farcaster, project-context modules) both depend on it directly
> for `SessionGraph`, the session/round/moderator/budget/synthesis engine, and
> the `Transport` trait — none of that was touched here. A further reduction
> of `amassada-core`'s surface is expected pending a separate redesign of the
> Farcaster subsystem, but that has not happened yet; treat everything below
> this notice except the removed HTTP/WS/CLI-server layer as current.

---

# Amassada — Multi-Agent Session Engine

**Amassada** (Occitan: *gathering*) is the session orchestration engine of the Occitan stack.

A **session** is a structured conversation between dynamically composed agents assembled to address a challenge. Sessions are governed by a **Moderator** — a real AI agent, not a rule engine — and structured into **rounds** and **turns**, following rules declared in a **canvas** (YAML file). Sessions run identically in two execution contexts; only the transport layer differs.

---

## Table of Contents

- [Design axiom](#design-axiom)
- [Architecture](#architecture)
- [Session state machine](#session-state-machine)
- [Canvas format](#canvas-format)
- [Built-in canvases](#built-in-canvases)
- [Channel types](#channel-types)
- [Block syntax](#block-syntax)
- [Moderator agent](#moderator-agent)
- [Budget system](#budget-system)
- [Context and turns](#context-and-turns)
- [Synthesis phase](#synthesis-phase)
- [Transport trait](#transport-trait)
- [Configuration](#configuration)
- [How Charradissa uses amassada-core](#how-charradissa-uses-amassada-core)
- [Testing](#testing)
- [Sibling repositories](#sibling-repositories)
- [Archive: retired amassada-server](#archive-retired-amassada-server-retired-2026-07-04)

---

## Design axiom

An agent is the callable interface to a dynamically assembled context. Context is produced by agents interacting. Therefore agents are made of context, and context is made by agents — the system is self-referential by design.

A session transcript is context. That context can be addressed as an agent in a future session. That agent's contributions enrich the context further. Every session rotates the state of the substrate from which future agents are grown. This is the self-resolving loop.

---

## Architecture

Amassada is a Cargo workspace with one crate, `amassada-core` (the `amassada-server` binary is retired — see the notice at the top).

```
Amassada/
├── Cargo.toml                         workspace root
├── crates/
│   └── amassada-core/                 library — pure session logic
│       └── src/
│           ├── lib.rs
│           ├── canvas.rs              YAML parsing + CanvasLibrary + selector
│           ├── canvas_library.rs      stdlib canvases embedded at compile time
│           ├── session.rs             SessionEngine + run() entry point
│           ├── round.rs               round lifecycle + RoundRunner
│           ├── blocks.rs              block parser (AgentBlock + ModeratorAction)
│           ├── budget.rs              BudgetLedger + pool accounting
│           ├── context.rs             ContextBuilder sliding window
│           ├── dispatch.rs            Anthropic API call + build_system_prompt()
│           ├── moderator.rs           ModeratorExecutor
│           ├── synthesis.rs           parallel artifact generation
│           ├── fondament.rs           persona resolution via fondament-core
│           ├── farga.rs               SessionGraph persistence to Farga KV (graphs/<session_id>)
│           ├── error.rs               AmassadaError
│           ├── types.rs               shared types (AgentId, SessionEvent, SessionState, …)
│           ├── graph/
│           │   ├── mod.rs             SessionGraph — multi-layer context graph (causal/epistemic/semantic/economic), GraphDelta
│           │   └── extractor.rs       LLM delta extraction + trajectory-conditioned scope selection
│           ├── governance/            risk scoring, session composition, constitution checks, governance rooms
│           ├── mission/               mission engine, envelopes, evaluator, meta, session runner
│           ├── channels/
│           │   ├── main_session.rs    broadcast transcript channel
│           │   ├── consult.rs         ConsultRequest / ConsultResponse types
│           │   └── whisper.rs         per-agent moderator queue
│           └── transport/
│               ├── mod.rs             Transport trait
│               └── local.rs           LocalTransport (CLI / tests)
└── canvases/stdlib/                   built-in canvas YAML files
```

### `amassada-core` (library)

Pure session logic. No direct I/O. All side effects go through the `Transport` trait. Contains:

- The session state machine (`session.rs`)
- Canvas parser and library selector (`canvas.rs`)
- Round and turn execution (`round.rs`)
- Block parser (`blocks.rs`)
- Budget ledger (`budget.rs`)
- Context window builder (`context.rs`)
- Anthropic API dispatch (`dispatch.rs`)
- Moderator action executor (`moderator.rs`)
- Synthesis phase (`synthesis.rs`)
- Fondament persona resolution (`fondament.rs`)
- Multi-layer session context graph and LLM delta extraction (`graph/`), persisted to Farga (`farga.rs`)
- Governance: risk scoring, session composition, constitution checks (`governance/`)
- Mission lifecycle: envelopes, evaluation, session runner (`mission/`)
- Channel primitives (`channels/`)
- Transport trait and `LocalTransport` (`transport/`)

The `charradissa` feature flag (`--features charradissa`) enables the `CharradissaTransport` implementation that lives in the Charradissa repository.

---

## Session state machine

States are defined in `types.rs`:

```rust
pub enum SessionState {
    Initializing,
    Running,
    AwaitingApproval,
    Synthesizing,
    Complete,
    Failed,
}
```

`Complete` and `Failed` are terminal states (`is_terminal() -> bool`).

### State transitions

```
Initializing
  └─ canvas loaded, participants assembled
       └─> Running

Running
  └─ rounds execute (1 .. canvas.rounds.max)
       ├─ moderator emits [REQUEST_APPROVAL] ─> AwaitingApproval
       │     ├─ human approves or rejects       ─> Running
       │     └─ human modifies guidance         ─> Running
       ├─ moderator emits [CLOSE] and current_round >= canvas.rounds.min
       │  (a CLOSE in an earlier round is ignored), or
       │  the main-session budget is exhausted (always closes)
       └─>  Synthesizing

Synthesizing
  └─ artifacts generated in parallel
       └─> Complete

Any state
  └─ unrecoverable error ─> Failed
```

### Rounds and turns

`SessionEngine::run()` drives a `while` loop from round `1` to `canvas.rounds.max`. Each iteration creates a `RoundRunner` that:

1. Broadcasts `RoundStarted`.
2. Iterates over all active participants (excluding human slots) in order.
3. For each participant:
   - Drains pending whispers from `WhisperQueue`.
   - Calls `ContextBuilder::build_for()` to assemble the user message.
   - Calls `dispatch::dispatch()` — a single Anthropic Messages API call.
   - Parses the response through `parse_blocks()`.
   - Charges the `main_session` budget pool.
   - Pushes the `TurnRecord` to `ContextBuilder`.
   - Broadcasts `TurnCompleted`.
   - If the participant is the Moderator, executes parsed `ModeratorAction` variants via `ModeratorExecutor`.
4. Broadcasts `RoundCompleted`.

The loop exits early if `result.should_close` is set (Moderator emitted `[CLOSE]`) or if the budget pool is exhausted. It pauses and polls for human input when `result.approval_requested` is set.

---

## Canvas format

A canvas is a YAML file that declares defaults for a session. All numeric and structural fields are hints the Moderator can override at runtime via moderator blocks. The only hard constraints are `total_tokens` (cannot spend what does not exist) and human authority (Moderator cannot reopen a confirmed `/call`).

### Top-level fields

| Field | Type | Description |
|---|---|---|
| `id` | string | Unique canvas identifier used in API calls |
| `version` | string | Semver string |
| `mode` | `auto` or `interactive` | `auto` runs without a human slot; `interactive` expects a human participant |
| `selector` | object | Metadata used by `CanvasLibrary::select()` for automatic matching |
| `initial_participants` | array | Ordered list of participant definitions |
| `budget` | object | Total token cap and pool allocations |
| `consultation` | object | Defaults for `[CONSULT]` sidebars |
| `rounds` | object | Round bounds and context window size |
| `human` | object | Whether a human slot is present and advisory window configuration |
| `output` | object | Output format and list of artifact sections |

### `selector`

```yaml
selector:
  description: "Plain-text description used for keyword matching"
  tags: [list, of, keywords]
  examples:
    - "example intake phrase 1"
    - "example intake phrase 2"
```

`CanvasLibrary::select()` scores each canvas by counting how many query words appear in the concatenated description, tags, and examples. The highest-scoring canvas is returned with a `f32` confidence score in `[0, 1]`.

### `initial_participants`

```yaml
initial_participants:
  - persona: moderator          # "moderator" grants the moderator block set
    domain: fondament/tech-moderator
  - persona: builder
    domain: fondament/developer
    model: claude-sonnet-4-6   # optional per-participant model override (L2)
  - persona: human
    authority: binding
```

- `persona`: the cognitive stance (`builder`, `breaker`, `adversarial`, `moderator`, `human`, …). Setting `persona: moderator` is the only mechanism that grants the moderator block set.
- `domain`: the context body drawn from Fondament (primitive) or Farga (project facet). Passed verbatim as `domain_context` in `build_system_prompt()`.
- `model`: optional L2 model override (e.g. `claude-sonnet-4-6` or `grok-3`). Defaults to claude. For complementary runs (Anthropic + Grok/xAI in same session, different stances/participants), set `model: grok-*` + `endpoint: "..."` on the participant. Direct `dispatch` path remains exclusively for `claude*` / `anthropic*` models (guard in dispatch.rs). The Moderator can issue a further L3 override mid-session via `[MODEL: model-id for: agent-id]`. See Caissa entrypoint for grok task mode and MODEL env.
- `authority: binding`: marks the human participant as authoritative; the engine never allows agent or Moderator actions to override confirmed human decisions.
- `modifiers`: optional list of behavioural modifiers. Currently the only recognised value is `aporia`, which injects the SessionGraph frontier context into the system prompt preamble so the participant receives graph-state awareness before the main domain context.
- `endpoint`: optional HTTP base URL for an external agent pod. When set, turns for this participant are dispatched via `POST {endpoint}/turn` (the `TurnHttpRequest` / `TurnHttpResponse` protocol) instead of calling Anthropic directly. Used for Guilhem and other Occitan agents that own their own MCP tool access.
- `thinking_budget`: optional token budget for extended thinking (Anthropic `thinking` parameter). When set to a positive integer, the dispatch layer enables `interleaved-thinking-2025-05-14` and adds the budget to the API request. `max_tokens` is clamped upward to at least `thinking_budget + 1024`.

A participant with `persona: human` is excluded from the turn-execution loop (`is_human() -> bool`). The Moderator is identified by `persona == "moderator"`.

### `budget`

```yaml
budget:
  total_tokens: 150000      # hard limit — engine enforced
  pools:
    main_session: 120000    # main transcript turns + [BTW] blocks
    consultations: 20000    # [CONSULT] private sidebars
    mod_whisper: 10000      # moderator -> agent private steering messages
```

Pool allocations must sum to at most `total_tokens`. The Moderator can rebalance pools mid-session via `[ADJUST_BUDGET: pool, delta]`.

### `consultation`

```yaml
consultation:
  max_turns: 2              # default max turns per [CONSULT] sidebar
  min_response_tokens: 50   # minimum acceptable response length
```

### `rounds`

```yaml
rounds:
  min: 2                    # a moderator [CLOSE] is ignored until this round (current_round >= min)
  max: 8                    # hard upper bound — engine stops here regardless
  convergence_modifier: 0.7 # hint to Moderator (advisory only)
  context_window: 25        # how many past TurnRecords appear in build_context()
```

### `human`

```yaml
human:
  slot: true                # whether a human participant is present
  advisory_window_turns: 2  # turns each agent gets during a /call advisory window
```

### `output`

```yaml
output:
  format: markdown
  sections:
    - id: decision
      title: "Architecture Decision"
      required: true
    - id: risks
      title: "Risks & Mitigations"
      required: false
```

Each section maps to one `OutputArtifact` produced by the synthesis phase. Canvases may use either `sections:` or `artifacts:` as the key — both are loaded from the same `OutputConfig.sections` field.

---

## Built-in canvases

All canvases live in `canvases/stdlib/`. They are loaded at startup by `CanvasLibrary::from_stdlib_dir()`.

### `debate.yaml` — mode: auto

Two or more agents argue opposing positions; the Moderator synthesises into a decision. No human slot.

- Participants: `moderator` (fondament/tech-moderator), `builder` (fondament/discussion-engineer+builder), `adversarial` (fondament/discussion-engineer+adversarial)
- Budget: 100,000 tokens (80,000 main / 15,000 consult / 5,000 whisper)
- Rounds: 2 – 5
- Output sections: Decision, Rationale, Risks & Mitigations

### `design-session.yaml` — mode: interactive

Collaborative design session with a human as final decision-maker. Default canvas when no better match is found in auto mode.

- Participants: `moderator`, `builder`, `human` (binding)
- Budget: 150,000 tokens (120,000 / 20,000 / 10,000)
- Rounds: 2 – 8, context window 25
- Output sections: Architecture Decision, Components & Interfaces, Risks & Mitigations, Action Items

### `architectural-design.yaml` — mode: interactive

ADR-producing architecture design session. Human holds final approval. Adversarial participant adds structured pushback.

- Participants: `moderator`, `builder`, `adversarial`, `human` (binding)
- Budget: 200,000 tokens (160,000 / 30,000 / 10,000)
- Rounds: 3 – 10, context window 30, up to 3 consultation turns
- Output sections: Context & Problem Statement, Decision, Consequences

### `planning.yaml` — mode: interactive

Sprint or project planning session producing a prioritised action-item list.

- Participants: `moderator`, `builder`, `human` (binding)
- Budget: 80,000 tokens (65,000 / 10,000 / 5,000)
- Rounds: 2 – 5
- Output sections: Sprint Goals, Task List, Risks

### `code-review.yaml` — mode: auto

Code review council: a reviewer and a security analyst assess a merge request. Human slot is present for binding authority but the session can run without interaction.

- Participants: `moderator` (fondament/review-moderator), `code-reviewer`, `security-analyst`, `human` (binding)
- Budget: 150,000 tokens (120,000 / 22,500 / 7,500)
- Rounds: 1 – 3
- Output artifacts: Review Report (verdict, findings by severity, required actions)

### `code-review-council.yaml` — mode: auto

Multiple reviewers (security engineer + senior engineer) assess a code diff. No human slot.

- Participants: `moderator`, `builder` (fondament/code-reviewer), `breaker` (fondament/security-analyst)
- Budget: 80,000 tokens (64,000 / 12,000 / 4,000)
- Rounds: 1 – 3, single consultation turn, context window 15
- Output sections: Review Summary, Issues Found, Recommendations

### `implement-session.yaml` — mode: auto

Implementation session: a developer and a QA engineer work through a task with design artifacts as input.

- Participants: `moderator` (fondament/tech-moderator), `developer`, `qa-engineer`, `human` (binding)
- Budget: 150,000 tokens (120,000 / 22,500 / 7,500)
- Rounds: 2 – 4
- Output artifacts: Implementation Notes, Test Plan

### `project-intake.yaml` — mode: interactive

Defines a new project from a business idea or brief. Produces artifacts consumed by downstream design sessions.

- Participants: `moderator` (fondament/project-moderator), `business-analyst`, `app-architect`, `human` (binding)
- Budget: 600,000 tokens (480,000 / 90,000 / 30,000)
- Rounds: 3 – 8, context window 20
- Output artifacts: Project Brief, Milestone Plan, Spike List, Initial Task Breakdown

### `governance-deliberation.yaml` — mode: auto

Governance deliberation on a proposed Fondament archetype or cross-project standard change; risk-scored session composition. Human slot present for binding authority but the session can run without interaction.

- Participants: `moderator` (stances/moderator), `adversarial` (stances/adversarial), `realist` (stances/realist), `builder` (stances/builder), `human` (binding)
- Budget: 15,000 tokens (11,000 / 3,000 / 1,000)
- Rounds: 3 – 6, context window 20, up to 2 consultation turns
- Output sections: Proposed Archetype Change, Risk Assessment, Agent Votes, Impact Analysis (optional), Recommendation

### `org-session.yaml` — mode: auto

Default canvas for Charradissa-routed Matrix conversations with the Guilhem org agent. Used when a room is registered under `[[agents.project]]` in `charradissa.toml` and no explicit canvas is specified. Single participant (Guilhem) with the aporia modifier enabled.

### Meditation (retired canvas)

The `meditation.yaml` canvas was removed: its moderator persona (`fondament/meditation-moderator`) was retired along with the `/trigger/meditate` endpoint. Self-correction is now the **"Self-correction (meditation)"** recipe of the `occitan/amassada` skill (`Fondament/definitions/skills/occitan/amassada.yaml`). The sealed-context primitive it introduced (`context_seal`, `ContextBuilder::build_for_sealed`) remains available to any canvas.

### `dream-session.yaml` — mode: auto (scheduled)

Nightly consolidation canvas. Canvases can be **interactive** (triggered by a user message routed through Charradissa) or **scheduled** (triggered by a CronJob POSTing directly to the agent endpoint). Dream is scheduled: the `guilhem-dream` CronJob fires at 03:00 UTC daily and POSTs to `POST /trigger/dream` on the Guilhem pod.

Three-phase protocol:
1. **Gather** — read Farga signals from the past 24h (`search_signals since=yesterday`) + fetch GitHub commits, open issues, and PRs across all 8 repos
2. **Synthesize** — identify cross-repo implications, architectural drift, pattern signals, and stack trajectory
3. **Act** — create 3–8 GitHub issues for actionable improvement opportunities (dedup check before each); write a `source: dream` signal to Farga

- Participants: `guilhem` (fondament/guilhem) with `aporia` modifier, `thinking_budget: 8000`
- Budget: 200,000 tokens, 1 round
- Model: `claude-sonnet-4-6` (synthesis-grade; configurable via `dream.model` in guilhem Helm values)
- Output: GitHub issues in appropriate repos + Farga dream signal

This canvas is the target architecture. Currently the CronJob drives the dream via the Claude CLI directly; migrating to a full Amassada-mediated session (with budget tracking and session graph) is the next step.

---

## Channel types

Sessions run across three async channel types. Each has a distinct visibility scope and budget pool.

### Main session channel (`channels/main_session.rs`)

A `tokio::sync::broadcast::channel` that carries `SessionEvent` values. All agents subscribe to this channel. The `[MAIN]` and `[BTW]` block contents are appended here as `TurnCompleted` events. `ContextBuilder::build_for()` reads the last `context_window` records from this channel's transcript to build each agent's user message.

Charges the `main_session` pool.

### Consult channel (`channels/consult.rs`)

A private two-agent sidebar triggered by a `[CONSULT to: X]` block. The types `ConsultRequest` and `ConsultResponse` define the exchange; the `Transport::consult()` method executes it. Multiple `[CONSULT]` blocks in a single response are dispatched concurrently via `tokio::join_all()`. The result is injected into the requester's context only; the transcript logs only a header. The Moderator sees only the header.

Charges the `consultations` pool. Pool exhaustion causes the request to be rejected; the agent proceeds without the result.

### Whisper queue (`channels/whisper.rs`)

A per-agent `VecDeque<WhisperMsg>` stored in a `HashMap<AgentId, VecDeque<WhisperMsg>>`. The Moderator enqueues whispers asynchronously while the current turn executes. At the start of `build_context()`, the agent drains its queue; whispers appear at the top of the assembled context under an `=== Moderator Notes ===` heading and are never visible in the transcript.

Typical whisper triggers: budget threshold (20%, 10%), off-topic drift, verbosity.

Charges the `mod_whisper` pool.

### Human input

The `Transport::recv_human()` method returns the next `HumanInput` (non-blocking). `HumanInputKind` variants:

| Kind | Description |
|---|---|
| `Btw` | Public `[BTW]` message — authoritative context, always appended to transcript |
| `Call` | `/call` — opens an advisory window; confirmation triggers synthesis |
| `Approve` | Approves a pending `[REQUEST_APPROVAL]` |
| `Reject` | Rejects a pending `[REQUEST_APPROVAL]` |
| `Modify` | Provides modified guidance after a `[REQUEST_APPROVAL]` |

---

## Block syntax

Agent responses are parsed line-by-line by `parse_blocks()` in `blocks.rs`. Blocks are delimited by header lines starting with a recognisable prefix.

### Agent blocks (all participants)

| Block | Syntax | Description |
|---|---|---|
| `[MAIN]` | `[MAIN]` followed by content | The agent's primary contribution this turn. Content below the header until the next block marker. Appended to the transcript. |
| `[BTW to: X]` | `[BTW to: agent-id]` or `[BTW to: room]` | Public side comment visible in the transcript, labeled as btw. Does not count as a turn. |
| `[CONSULT to: X]` | `[CONSULT to: agent-id]` | Private sidebar with the named agent. Multiple blocks dispatched concurrently. Result injected into requester context only. |
| `[LEAVE]` | `[LEAVE]` | Signals the agent's contribution to the session is complete. The Moderator decides whether to accept, replace, or reject. |

If a response contains no `[MAIN]` block, the full response text is used as the main content.

### Moderator-only blocks

These are parsed only when `is_moderator = true`. Non-moderator agents that emit these markers have them silently ignored.

| Block | Syntax | Effect |
|---|---|---|
| `[INVITE: id]` | `[INVITE: agent-id]` | Adds the agent to `active_personas` for the next round |
| `[RELEASE: id]` | `[RELEASE: agent-id]` | Removes the agent from the turn rotation immediately |
| `[FORK_CONSULTATION: A, B, topic]` | three comma-separated values | Opens a private sidebar between agents A and B |
| `[ADJUST_BUDGET: pool, delta]` | pool name + signed integer delta | Reallocates tokens between pools via `BudgetLedger::adjust()` |
| `[REQUEST_APPROVAL: reason]` | free text reason | Pauses the session; state transitions to `AwaitingApproval` |
| `[MODEL: model-id for: agent-id]` | model identifier + participant address | L3 model override for a specific participant |
| `[CLOSE]` | `[CLOSE]` | Triggers synthesis phase; sets `should_close = true` |

The `[SWITCH_CANVAS: id]` block is reserved for v2 and not executed in v1.

---

## Moderator agent

The Moderator is a real AI agent dispatched through the same `dispatch()` pipeline as every other participant. It is not a rule engine or a state machine. Canvas fields are delivered as advisory hints in its context envelope; the Moderator decides what to do with them.

Assigning `persona: moderator` to a participant definition grants that participant the moderator block set. The `domain` and composition are otherwise unremarkable.

### Moderator context envelope

Every Moderator turn is dispatched with a context built by `ContextBuilder::build_for()` with a `moderator_envelope` string (advisory, labeled `=== Session State (advisory) ===`) containing:

- Full transcript (last `context_window` records)
- Budget state for all three pools: `{ total, consumed, remaining, pct_remaining }`
- Artifact status per output section
- Current round vs. min/max hints
- Active participants and their `turns_taken`
- Canvas hints (`convergence_modifier`, `consultation_max_turns`, …)

### What the engine enforces

The engine enforces exactly two things unconditionally:

1. `total_tokens` hard limit — budget pool charges return `BudgetExhausted` if the pool is empty, forcing session close.
2. Human `/call` confirmation — no Moderator action can reopen a confirmed close.

Everything else — round count, convergence, participant roster, budget reallocation — is the Moderator's judgment.

### `ModeratorExecutor`

`moderator.rs` implements `ModeratorExecutor::execute()`. It receives the parsed `Vec<ModeratorAction>` from `parse_blocks()` and mutates `participants`, `budget`, and `whisper_queue` accordingly, returning an `ExecutionResult` with:

- `should_close: bool`
- `approval_requested: Option<String>`
- `new_participants: Vec<AgentId>`
- `released: Vec<AgentId>`
- `events: Vec<SessionEvent>` — broadcast to the main session channel

---

## Budget system

`BudgetLedger` in `budget.rs` maintains three named pools: `MainSession`, `Consultations`, and `ModWhisper`.

```rust
pub enum PoolName { MainSession, Consultations, ModWhisper }
```

Each pool tracks `total` (allocatable tokens) and `consumed` tokens. Key methods:

- `charge(pool, tokens) -> Result<()>`: deducts tokens from a pool; returns `BudgetExhausted` if the pool cannot cover the charge.
- `adjust(from_pool, delta, to_pool, to_delta) -> Result<()>`: reallocates tokens between pools; fails if the reduction would drop a pool below its already-consumed amount.
- `state(pool) -> PoolState`: returns `{ total, consumed, remaining, pct_remaining }`.
- `should_warn(pool) -> Option<f32>`: returns the `pct_remaining` value if it is at or below 20% (two thresholds: 20% and 10%).

Budget warnings are emitted as `SessionEvent::BudgetWarning { pool, pct_remaining }`.

A main session pool exhaustion during a turn forces `result.should_close = true` and breaks the round loop.

---

## Context and turns

`ContextBuilder` in `context.rs` maintains a sliding window of `TurnRecord` values in a `VecDeque`. When the window is full, the oldest record is evicted.

`build_for(agent, whispers, moderator_envelope) -> String` assembles the user message in this order:

1. Moderator notes section (`=== Moderator Notes ===`) — whisper messages drained from the agent's queue.
2. Session state section (`=== Session State (advisory) ===`) — moderator envelope if provided.
3. Transcript section (`=== Transcript ===`) — last `context_window` turns, each formatted as `[agent_id / persona] content`.

The assembled string is sent as the sole user message in a single-turn Anthropic Messages API request (no prefill, no multi-turn list).

### Dispatch

`dispatch::dispatch(TurnRequest) -> Result<TurnResponse>` calls `POST https://api.anthropic.com/v1/messages` via `reqwest`. The request uses:

- `model`: from `TurnRequest.model` (default: `claude-sonnet-4-6`)
- `max_tokens`: 4096 per turn (synthesis turns use 2048)
- `system`: the agent's system prompt
- `messages`: `[{ "role": "user", "content": <context string> }]`

The response is parsed for `content[0].text` and `usage.input_tokens` / `usage.output_tokens`. Both are returned in `TurnResponse` and the sum is charged to the appropriate pool.

`build_system_prompt(persona, domain_context, is_moderator) -> String` constructs the system prompt as:

```
You are a {persona} agent.

{domain_context}

## Block Syntax
[block syntax instructions — extended for moderator]
```

---

## Synthesis phase

After the round loop exits, the session transitions to `Synthesizing`. `synthesis::synthesize_artifacts()` dispatches one API call per `OutputSection` concurrently via `tokio::join_all()`. Each call uses a synthesis-specific system prompt:

```
You are a synthesis agent. Based on the session transcript, produce the '{section.title}'
section of the session output. Be concise and precise. The session goal was: {goal}
```

The full transcript (all recorded turns) is passed as the user message. Each call returns an `OutputArtifact { id, title, content, required }`. The artifacts are collected and returned in `SessionOutput`.

`SessionOutput` fields:

| Field | Type | Description |
|---|---|---|
| `session_id` | String | UUID assigned at session start |
| `canvas_id` | String | Canvas that governed the session |
| `goal` | String | Original intake text |
| `artifacts` | `Vec<OutputArtifact>` | All synthesised output sections |
| `total_tokens` | u32 | Aggregate token consumption (summed from budget ledger) |

---

## Transport trait

The `Transport` trait in `transport/mod.rs` is the sole I/O seam in `amassada-core`. All effects are routed through it.

```rust
#[async_trait]
pub trait Transport: Send + Sync {
    async fn broadcast(&self, event: &SessionEvent) -> Result<()>;
    async fn consult(&self, req: &ConsultRequest) -> Result<ConsultResponse>;
    async fn whisper(&self, agent: &AgentId, msg: &WhisperMsg) -> Result<()>;
    async fn recv_human(&self) -> Option<HumanInput>;
    async fn emit_output(&self, output: &SessionOutput) -> Result<()>;
}
```

### `LocalTransport` (`transport/local.rs`)

For CLI use and tests. Collects `SessionEvent` values in an in-memory `Vec` (accessible via `take_events()`). Human input arrives via an `mpsc::Receiver<HumanInput>` injected at construction.

- `broadcast()`: logs the event via `tracing::info!` and appends to the internal buffer.
- `consult()`: stub — returns `"[consultation not available in local mode]"`.
- `whisper()`: logs via `tracing::debug!`.
- `recv_human()`: non-blocking `try_recv()` — returns `None` if no input is pending.
- `emit_output()`: prints artifacts to stdout.

Constructor variants:

- `LocalTransport::new(rx)`: for CLI use with a real stdin channel.
- `LocalTransport::new_test()`: for unit tests; creates a dummy channel that never produces input.

### `CharradissaTransport` (feature: `charradissa`)

Implemented in the Charradissa repository. Enabled by building `amassada-core` with `--features charradissa`. Replaces stub methods with live Matrix room operations:

- `broadcast()`: posts `SessionEvent` as a Matrix room message.
- `consult()`: creates a temporary Matrix room for the sidebar.
- `whisper()`: sends a direct message to the target agent's Matrix account.
- `recv_human()`: reads from the Matrix room event stream.
- `emit_output()`: posts formatted artifacts to the room.

---

## Configuration

Runtime configuration is via environment variables read by `amassada-core`. (The `AMASSADA_PORT`, `AMASSADA_CANVAS_DIR` and `AMASSADA_PROJECTS_PATH` variables belonged to the retired server — see the archive section below.)

| Variable | Default | Description |
|---|---|---|
| `ANTHROPIC_API_KEY` | — | Required. Passed as the `x-api-key` header on every Anthropic API call. The server fails to dispatch any turn if this is unset. |
| `FONDAMENT_PATH` | `/fondament` | Root of the Fondament definitions checkout. Critical for persona resolution — `resolve_persona()` looks for `definitions/` under this path. All canvas participants with a `domain` field depend on this being set correctly. |
| `AMASSADA_FARGA_CONNECT_TIMEOUT_SECS` | `3` | Connect timeout for Farga graph load/save calls. Positive whole seconds; invalid or `0` falls back to the default with a warning. |
| `AMASSADA_FARGA_TIMEOUT_SECS` | `10` | Total request timeout for Farga graph load/save calls, so a hung Farga cannot stall the end or resume of a session. Same parsing rules. |
| `FARGA_AUTH_TOKEN` | — | Optional. Bearer token for Farga's authenticated write routes; when set (non-blank, trimmed), graph saves send `Authorization: Bearer <token>`. Unset or blank sends no header. Read in the embedding process (Charradissa/Caissa receive it from the chart). Never logged. |
| `FARGA_URL` | — | Optional. Base URL of the Farga persistence service (e.g. `http://farga.agents.svc.cluster.local:7500`). When set, session graphs are loaded on session resume and saved on session close. Omitting this variable disables graph persistence; sessions always start with a fresh graph. |
| `XAI_API_KEY` | — | Optional; required only when graph extraction (`graph/extractor.rs`, `EXTRACTION_MODEL`) uses a `grok*`/`xai*` model, in which case it is sent as the Bearer token to the xAI API. Unused with the default Claude extraction model — extraction then returns a dispatch error `XAI_API_KEY not set` if a Grok model is configured without it. |

## How Charradissa uses amassada-core

Charradissa is a live Matrix-based agent chatroom manager. It consumes `amassada-core` as a library dependency:

```toml
amassada-core = { path = "../Amassada/crates/amassada-core", features = ["charradissa"] }
```

Charradissa implements `CharradissaTransport`, which satisfies the `Transport` trait using Matrix room operations for each method. It passes a `Box<dyn Transport>` to `SessionEngine::new()` and calls `engine.run().await` exactly as the CLI would. The session state machine, canvas rules, block parser, budget ledger, and synthesis phase are identical in both execution contexts — only the transport layer differs.

---

## Testing

Tests live in `crates/amassada-core/tests/`. Run all tests with:

```
cargo test
```

| File | What it tests |
|---|---|
| `blocks_tests.rs` | `parse_blocks()`: `[MAIN]`, `[BTW]`, `[CONSULT]`, moderator blocks (`[CLOSE]`, `[INVITE]`), non-moderator block suppression |
| `budget_tests.rs` | `BudgetLedger`: charge and tracking, over-pool rejection, pool rebalance via `adjust()`, `pct_remaining` calculation |
| `canvas_tests.rs` | Canvas YAML parsing, `CanvasLibrary::select()` keyword matching against stdlib canvases |
| `channels_tests.rs` | `MainSessionChannel` broadcast, `WhisperQueue` enqueue/drain cycle |
| `context_tests.rs` | `ContextBuilder` sliding window — eviction of oldest turns beyond `context_window` |
| `transport_tests.rs` | `LocalTransport` object-safety compile check, `broadcast()` buffering via `take_events()` |
| `types_tests.rs` | `SessionState::is_terminal()`, `AgentId` round-trip |

No integration tests make live API calls. `LocalTransport::new_test()` provides a drop-in transport for session-level tests that do not require Anthropic API access.

---

## Sibling repositories

| Repo | Role |
|---|---|
| **Fondament** | Source of all agent and persona definitions. Amassada loads domain context bodies from Fondament primitives. |
| **Charradissa** | Consumes `amassada-core` as a library. Implements `CharradissaTransport` for live Matrix rooms. |
| **Gardian** | Credential resolution for agent API keys. |
| **Farga** | Future: session transcript persistence via the Transport observer pattern. |
| **Cor** | Plugin host. Future: external canvas loader for Cor plugins. |

---

## Design spec

Full rationale, channel diagrams, interaction primitive rules, and v2 roadmap:

`docs/superpowers/specs/2026-06-12-amassada-design.md`

---

## Archive: retired amassada-server (retired 2026-07-04)

> **Historical reference only.** Everything below describes the retired `amassada-server` binary (Axum HTTP/WS service, port 7700), its project registry and its container image. None of it exists in this repo any more; it is kept for teams migrating off the old service. Its replacement is the `occitan/amassada` Fondament skill (see the notice at the top). The server's `amassada-server` crate, `Dockerfile` and CI build were removed in commit `a02643d`.

### REST API and WebSocket interface

`amassada-server` exposes an Axum router on `0.0.0.0:{AMASSADA_PORT}` (default 7700).

#### `POST /sessions`

Start a new session.

Request body (JSON):

```json
{
  "canvas_id": "design-session",
  "goal": "design the auth service"
}
```

`canvas_id` is optional. If omitted, `CanvasLibrary::select()` matches the `goal` text automatically. The response is returned immediately with 202 Accepted; the session runs asynchronously.

Response:

```json
{
  "session_id": "<uuid>",
  "canvas_id": "design-session"
}
```

#### `GET /state`

Returns the current `SessionState` as a JSON string. Example: `"Running"`.

#### `POST /human_input`

Inject a human input event into the running session.

Request body (JSON):

```json
{
  "kind": "approve",
  "content": ""
}
```

Valid `kind` values: `btw`, `call`, `approve`, `reject`, `modify`. Returns 202 Accepted.

#### `POST /events`

Accepts an externally-produced `SessionEvent` (JSON body) and publishes it onto the server's broadcast channel, fanning it out to every connected `/ws` subscriber. This is how external processes (Caissa, cursor capture, etc.) inject events into the bus without going through the session engine. Returns 202 Accepted whether or not there are active subscribers.

#### `POST /sessions/{id}/message`

The primary production entry point. Called by Charradissa when a Matrix message arrives in a room that Amassada manages. Creates a session handle if one does not already exist for `{id}`, then dispatches a single agent turn and returns the response synchronously.

**Request body (JSON):**

```json
{
  "content": "What's the state of the Guilhem rollout?",
  "sender": "@pierre-luc:occitan.local",
  "room_id": "!abc123:occitan.local"
}
```

| Field | Required | Description |
|---|---|---|
| `content` | yes | The message text to deliver as the user turn |
| `sender` | yes | Matrix user ID of the sender; prepended to the context as `[sender]: content` |
| `room_id` | no | Matrix room ID. When provided, Amassada looks up the project registry to resolve the Fondament persona and MCP scopes for the room (multi-tenant path). When absent, falls back to the canvas participant's `domain` field (org session / single-tenant path). |

**Behaviour:**

1. Loads the canvas library from `AMASSADA_CANVAS_DIR`; defaults to the `org-session` canvas for new sessions.
2. Finds the first non-human canvas participant with an `endpoint` set.
3. Resolves the domain context from Fondament (DefinitionTree → markdown scan → generic descriptor fallback).
4. Assembles the system prompt via `build_system_prompt()` and POSTs a `TurnHttpRequest` to the participant's `endpoint`.
5. Returns the agent's response text synchronously.

**Response (JSON, 200 OK):**

```json
{
  "text": "The Guilhem rollout is at 80% — the SYNAPSE_ADMIN_TOKEN wiring is the remaining blocker.",
  "session_id": "<the session id from the path>"
}
```

Error responses use the same body shape with a non-2xx status code and a human-readable `text` field describing the failure.

#### `GET /ws`

WebSocket upgrade endpoint. On connect, the handler subscribes to the server's `broadcast::Sender<SessionEvent>` (capacity 256) and forwards each event as a JSON text frame. The connection closes when a terminal event (`SessionCompleted` or `SessionFailed`) is received, the client disconnects, or the broadcast channel itself closes. A lagged subscriber (slow consumer falling behind the channel buffer) logs a warning and continues — it does not panic or drop the connection.

#### Project registry (`projects.toml`)

The registry is what turns Amassada from a single Guilhem orchestrator into a
multi-tenant runtime: it maps each project's Matrix rooms onto a Fondament persona,
a Farga project, and an MCP scope list. It is loaded once at startup from
`AMASSADA_PROJECTS_PATH` (default `config/projects.toml`) and is read-only at runtime —
edit the file and restart to add a project. If the file is absent, Amassada logs a
warning and starts with an empty registry; an empty (or whitespace-only) file is also
valid and yields an empty registry. With no registered project, `POST /sessions/{id}/message`
falls back to the canvas participant's `domain` field (org / single-tenant path).

The file is a list of `[[projects]]` tables:

```toml
[[projects]]
id = "example-agent"                                  # stable project id (session key, get_by_id lookups)
fondament_persona = "fondament/projects/example-agent" # Fondament persona id, resolved against $FONDAMENT_PATH/definitions/
matrix_rooms = ["!exampleRoomId:occitane.guilhem"]    # rooms this project answers in; room_id reverse-maps here
farga_project = "example-agent"                        # Farga project this agent's SessionGraph reads/writes
mcp_scopes = ["farga:read", "farga:write:example-agent"] # optional; propagated into every dispatched turn
```

| Field | Required | Description |
|---|---|---|
| `id` | yes | Stable project identifier. Used for `get_by_id` lookups and as the session key. |
| `fondament_persona` | yes | Fondament persona id to resolve for this project's agent (e.g. `fondament/projects/example-agent`), resolved against `$FONDAMENT_PATH/definitions/`. |
| `matrix_rooms` | yes | Matrix room IDs this project answers in. An incoming message's `room_id` is reverse-looked-up to this project. |
| `farga_project` | yes | Farga project this agent reads/writes its `SessionGraph` to. |
| `mcp_scopes` | no | Declared MCP tool scopes, propagated verbatim into every dispatched turn so the receiving agent pod can restrict itself to the declared tool set. Convention: `farga:read`, `farga:write:<project>`. Absent means no scope restriction declared — use only for org-level agents like Guilhem. |

A documented starter file (format comments + a commented-out `example-agent` entry) ships at
[`config/projects.toml`](config/projects.toml).

### Container image

The Docker image builds from the repo root with `rust:1.90-slim` (the stdlib canvases are
baked in at `/canvases/stdlib`):

```sh
docker build -t ghcr.io/occitan/amassada:latest .
# local kind:
kind load docker-image ghcr.io/occitan/amassada:latest --name occitan
```

`amassada-server` honours `AMASSADA_PORT` (defaults to `7700` in the chart). See
`Caissa/docs/install.md` for the full-stack deploy.

> **Prompt caching**: `dispatch.rs` sends Anthropic prompt-cache headers on agent turns,
> reducing cost on repeated system-prompt content across multi-turn sessions.
