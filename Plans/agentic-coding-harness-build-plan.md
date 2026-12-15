# Agentic Coding Harness — Build Plan

> **Status:** Living draft — requirements and architecture discussion  
> **Last updated:** 2026-12-15  
> **Current phase:** Phase 0 decisions drafted — see `Plans/phase-0-decisions.md` (awaiting user approval). No implementation has started.  
> **Purpose:** Evolve this plan as decisions are made. Items labelled **Proposed** are recommendations, not confirmed requirements.

## 1. Project goal

Build a terminal-first Rust agentic coding harness for Debian 12 and Debian 13. It should run in the directory from which the user launches it, support multiple independently configured agents and remote Ollama endpoints, and keep harness configuration and agent assets under `~/.harness`.

The runtime must enforce role boundaries and permission choices. `AGENTS.md` and profile prompts are important instructions, but are not a security boundary by themselves.

## 2. Confirmed requirements and decisions

### Platform, distribution, and workspace

- Implementation language: **Rust**.
- Target platforms: **Debian 12 and Debian 13**.
- V1 is terminal-based; basic CLI versus interactive TUI is still open.
- Deliver a binary. Agent settings, profiles, skills, MCP configuration/assets, and session data live under `~/.harness`.
- Each new harness session uses the directory from which the harness was launched as its project/workspace root.
- Sessions are saved and numbered. `/session <number>` reopens a saved session.

### Model endpoints

- V1 will use remote Ollama endpoints.
- Support the relevant Ollama native `/api/...` endpoints and OpenAI-compatible `/v1/...` endpoints. These are different API surfaces; select the protocol/endpoint style per agent rather than assuming all endpoints behave identically.
- Each agent has independent `BASE_URL`, `MODEL`, `TEMP`, context limit, and tool allowlist.
- Placeholder/API keys may be supplied through an `.env` file that is excluded from Git. Do not log API keys or include their values in session metadata.
- Endpoint behavior for the current target (`https://ruths-mac-studio-1.tailbc8eba.ts.net`, Ollama 0.40.10) is **verified** — see `Plans/phase-0-decisions.md` section A and raw evidence in `probes/results/`. Summary: both `/api` and `/v1` live, no auth enforced, tools + streaming + thinking verified on both, and only the native surface honors `options.num_ctx` (per-agent context limit). Re-verify against any new endpoint using `probes/`.

### Agent roles

- **Planner**
  - Plans a build or workflow and writes the plan beneath `Plans/` to a filename agreed with the user.
  - Never builds, edits project code, or spawns sub-agents.
  - Has its own strict `PLANNER.md` profile.
- **Manager**
  - Does not author or edit project code.
  - Delegates implementation to a Coder with a detailed task.
  - Checks whether the work is complete and reissues a focused task if verification finds a fixable problem.
  - Should use a capable reasoning model; provider-specific reasoning settings remain open.
- **Coder**
  - Performs the implementation work for its assigned task.
  - Does not spawn sub-agents and follows strict task and project instructions.
  - Has its own strict `CODER.md` profile.
- Shared project instructions live in `AGENTS.md`; the Manager also has a strict `MANAGER.md` profile.

### Permission modes

- **Auto approval:** the agent does not ask before edits or tool use.
- **Ask first:** before a file edit or tool use, ask the user; the user can answer **Y** (allow), **N** (deny), or **A** (always).
- **Non-destructive:** proceed without asking for actions classified as non-destructive; ask first if an action may be destructive.
- Runtime role limits and hard safety boundaries still apply in every mode. “Auto approval” means no per-action confirmation within the configured capabilities; it does not grant a role tools it does not have.
- **Confirmed session scope:** `A (always)` applies only within the current session. For a file-edit approval, it is path-specific: approving an edit to `src/main.rs` allows later edits to that same path for that session without asking, but grants no permission for another file or a different action/tool. More generally, any setting changed during a running session is a session-local override; it must not silently modify global defaults or affect other sessions. Overrides may be saved with that numbered session for resumption, but must never become defaults for new sessions.
- The exact destructive-action classification still needs a decision.

### Modes

- **`/goal`**: pursue the stated goal without routine human input; ask for help when genuinely stuck or when a decision/permission is required. The exact definition of “stuck” and whether goal runs have a hard deadline are open.
- **`/grind <duration>`**: keep systematically trying plausible approaches until success, a blocker requiring user input, or the duration expires.
  - Examples: `/grind 300s`, `/grind 5m`, `/grind 1h`.
  - Normalize the requested duration to seconds and use a monotonic deadline starting when the command is accepted.
  - Model/API waits, tool execution, and verification count toward the wall-clock duration.
  - At the deadline, stop scheduling work, cancel in-flight requests/processes where possible, preserve the workspace and attempt log, and report the partial result. Do not start another model call just to write a timeout summary.
  - Permission and safety rules remain hard limits; the timer does not override them.
  - Verified success or a blocker may end the run before the deadline.

### Skills, MCPs, and activity view

- Include a `Skills/` directory using the intended skills.sh-compatible format. Confirm the precise layout before implementation; a commonly used structure is `Skills/<skill-name>/SKILL.md`.
- MCP servers/configuration are part of the `~/.harness` assets. MCP tools must be controlled by the same per-role tool allowlists and permission gates as built-in tools.
- Provide a terminal view of agent activity: delegation briefs, concise rationale, tool/MCP calls, files/diffs, verification results, retries, and status. The UI should not depend on displaying a raw private-reasoning transcript.

## 3. Proposed V1 configuration and storage layout

Proposed layout (to refine after choosing the config format):

```text
~/.harness/
  config.toml                 # global defaults, agent profiles, tools, permissions
  .env                        # local endpoint keys/placeholders; never commit
  profiles/
    MANAGER.md
    CODER.md
    PLANNER.md
    AGENTS.md                 # harness-wide rules, if useful
  Skills/
    <skill-name>/SKILL.md
  mcp/
    ...                       # MCP definitions/assets, or references from config.toml
  sessions/
    1/
      session metadata and event history
    2/
      ...
  workspaces/
    ...                       # isolated task worktrees/snapshots
```

- Project `AGENTS.md` and `Plans/` remain in the user's project directory; they are distinct from the harness-wide profiles/assets in `~/.harness`.
- **Proposed secret handling:** use `~/.harness/.env` with owner-only permissions for runtime values; include `.env` in the harness source repository's `.gitignore` and provide only a redacted `.env.example`. Support env-variable references in `config.toml`; redact values from errors, UI, and logs.
- Binary installation location and upgrade path are still open.

## 4. Workspace protection proposal

The user asked the design to work out workspace protection. Proposed direction:

1. Treat the launch directory as the session's project root and record its canonical path in session metadata. Do not silently switch the project root to `~/.harness`.
2. Run coding tasks in a per-task isolated workspace beneath `~/.harness/workspaces/<session>/<task>/`. For Git projects, prefer a dedicated worktree or equivalent isolated checkout.
3. Preserve the starting state, including pre-existing tracked modifications and untracked files. Never silently stash, clean, reset, overwrite, or discard the user's original work.
4. Run Coder edits and verification in the isolated task workspace. Keep it after failure, timeout, or cancellation so `/session <number>` can resume or inspect it.
5. After verification, show the diff and promote changes back to the user's project according to the selected permission mode. Detect conflicts and ask before overwriting/deleting user data. The Manager never performs the promotion itself; the harness owns this operation.
6. For non-Git directories, either make a safe snapshot-based workspace or explicitly require an opt-in in-place mode. Decide the V1 fallback after testing the cost and correctness of copying projects.
7. Keep destructive Git operations (for example, reset/clean/force operations) denied by default, regardless of mode, unless an explicit policy is designed and approved.

**Open point:** whether successful changes are applied automatically under Auto approval, and how per-file Ask first approvals interact with isolated workspaces and final promotion.

## 5. Proposed Manager verification contract

The Manager must not edit code, but it needs enough evidence to decide whether the Coder's task is complete. Proposed separation:

- The task brief contains acceptance criteria and relevant project instructions.
- The harness provides a restricted verification capability: inspect changed files/diffs and run checks explicitly allowed/configured for the project, in the isolated workspace.
- The verification capability returns concrete evidence (exit codes, concise output, diff summary). It is not a general write tool for the Manager.
- The Manager checks that evidence against the acceptance criteria. If a fix is needed, it sends the Coder a narrow follow-up task. It reports blocked or unverified if the evidence is insufficient.
- User-defined checks are preferred over guessed commands. Decide whether V1 allows the Manager to request arbitrary test/build commands or only configured checks.

## 6. Proposed permission and tool policy

Permission prompts are separate from capability boundaries:

| Mode | Proposed behavior |
|---|---|
| Auto approval | Do not ask for each allowed edit/tool call. Still enforce role capabilities, workspace boundaries, command policy, deadlines, and secret redaction. |
| Ask first | Prompt before every file edit or tool call. `Y` allows this call; `N` denies it. For a file edit, `A` allows future edits to that exact file path for the current session only; it does not approve edits to other paths or unrelated tools. It never changes global defaults or carries to another session. Define analogous scope for non-file tool approvals. |
| Non-destructive | Automatically allow read-only/reversible actions inside the isolated workspace; ask before actions classified as destructive or externally side-effecting. Define the classifier and examples before implementation. |

Initial actions to classify explicitly: reads/searches, writes/overwrites, deletes, shell commands, test/build commands, network requests, package installs, MCP calls, Git operations, writes outside the project, and deployments. Every MCP tool is subject to the same checks; an MCP server cannot bypass the harness policy.

## 7. Sessions and commands

- Allocate persistent numbered session IDs, proposed to start at `1` and increase globally under `~/.harness/sessions/`.
- Store the project root, mode/task state, model/profile names, session-local setting overrides, event history, approvals, attempt ledger, and isolated workspace paths. Store secret references, never secret values.
- Runtime setting changes and standing approvals belong only to that session record; they do not modify global configuration or leak into another session. A newly created session starts from global defaults.
- `/session <number>` restores the recorded session and project root, including that session's local overrides. If the user invokes it from a different directory, show which workspace will be resumed rather than silently redirecting.
- On interruption or `/grind` timeout, retain the worktree and session state. Report whether the task is complete, partial, blocked, or awaiting user input.
- Other useful commands to consider: `/plan`, `/status`, `/cancel`, `/help`, and a session-list command. Exact command names are not yet confirmed.

## 8. Suggested V1 architecture

1. **Rust CLI/TUI front end** — commands, session selection, status/activity stream, approvals, cancellation, and diff display.
2. **Orchestrator** — controls role lifecycles and state transitions. Manager may delegate only to Coder; Planner cannot spawn; Coder cannot spawn.
3. **Per-agent model clients** — separate config and client per role; adapters for Ollama native `/api` and OpenAI-compatible `/v1` behavior.
4. **Policy-enforced tool executor** — checks role, mode, allowed tool, workspace path, approval, and timeout before every built-in or MCP action.
5. **Workspace manager** — creates/retains isolated worktrees or snapshots and safely promotes verified changes.
6. **Verification runner** — runs configured checks and returns evidence without giving the Manager edit access.
7. **Session store/event log** — supports numbered sessions, resume, auditability, and credential redaction.

A single active Coder and no parallel workers is a useful V1 simplification, but has not been confirmed.

## 9. Important decisions still open

### Must decide before implementation

1. **Ollama protocol details — RESOLVED (probed, see `Plans/phase-0-decisions.md` §A):** protocol per agent (`native` default, `openai` optional); no auth enforced (bogus bearer accepted); tool calls verified both surfaces; streaming verified (SSE + `[DONE]` on `/v1`, NDJSON no sentinel on `/api`); thinking models return `reasoning`/`thinking` fields; `options.num_ctx` honored only on native. Open: user approval of role→model defaults.
2. **Workspace implementation:** Git worktree plus preservation of dirty/untracked state; safe non-Git fallback; how and when changes are promoted to the original directory.
3. **Permission classifier and non-file `A` scope:** define concrete examples for destructive vs non-destructive actions and how `A` applies to shell/MCP/network and other non-file tools. File-edit `A` is confirmed as permission for that exact path for the current session only; global or cross-session standing approval is not allowed.
4. **Manager verification powers:** configured checks only or user-approved custom commands; how acceptance criteria are supplied when the task is vague.
5. **Session resume semantics:** whether a reopened session continues automatically or presents a summary and waits for user direction; session numbering and archive/retention policy.

### Needed to complete the V1 specification

6. **`/goal` stuck conditions and limits:** repeated failure/no-progress rules, missing information/credentials, permission blocks, and whether goal has a hard runtime ceiling.
7. **`/grind` parser:** single quantity+unit only (`300s`, `5m`, `1h`) or compound forms such as `1h30m`; maximum accepted duration; behavior on invalid/zero values.
8. **Terminal UX:** basic CLI versus TUI and how the activity/approval/diff panels should work.
9. **Configuration:** TOML/YAML/other, config overrides, role-specific endpoint fields, context/output limits, per-call timeouts, and rate/cost options.
10. **Skills/MCP policy:** exact skills.sh layout, whether skills may contain scripts, which profiles can load them, MCP launch/config format, and network permissions.
11. **Concurrency:** one Coder at a time or parallel Coder tasks; behavior when two sessions target the same project.
12. **Distribution:** binary release method, supported CPU architectures, minimum Rust/glibc compatibility, and upgrade process.

## 10. Suggested implementation phases

### Phase 0 — finish product and safety contract

- Confirm the open workspace, verification, and permission designs.
- Write a role/tool capability matrix and destructive-action table.
- Define session lifecycle, endpoint protocol selection, and acceptance tests.

### Phase 1 — Rust foundation and persistent config

- Create the Rust application, command structure, configuration loading, environment expansion, redaction, structured logging, and tests.
- Establish the `~/.harness` directory layout and safe file permissions.
- Build and test on Debian 12 and 13.

### Phase 2 — Ollama clients

- Implement separate per-agent clients for the selected native `/api` and OpenAI-compatible `/v1` routes.
- Test streaming, authentication/header behavior, tool calls, context settings, failures, and cancellation against local mock servers and the intended remote Ollama deployments.

### Phase 3 — sessions and workspace isolation

- Implement numbered sessions and `/session <number>`.
- Record launch directory and resume context.
- Implement Git worktree/snapshot strategy without mutating the original worktree; test dirty files, untracked files, timeouts, and conflicts.

### Phase 4 — role policies and Planner

- Load shared/role instructions with defined precedence.
- Enforce Planner read-only project access and `Plans/`-only output.
- Test that Planner cannot build, code-edit, or spawn.

### Phase 5 — tool permissions and MCP

- Implement Auto approval, Ask first, and Non-destructive modes through the runtime policy gate.
- Add approval persistence behavior and apply the policy to MCP tools.
- Test denied, allowed, timeout, cancellation, and destructive-action cases.

### Phase 6 — Coder, Manager, and verification

- Implement scoped Coder tasks in isolated workspaces.
- Add Manager delegation, evidence-based verification, and focused repair requests.
- Test that Manager cannot edit and that Coder cannot spawn or escape the workspace.

### Phase 7 — terminal UX and modes

- Add activity/approval/diff view and `/goal`, `/grind`, `/session`, status, and cancellation flows.
- Test monotonic deadline behavior, including API waits and subprocess termination.

### Phase 8 — packaging and documentation

- Produce the agreed binary distribution and document setup, `.env`, endpoint profiles, roles, permissions, sessions, skills, MCPs, workspace recovery, and known limitations.

## 11. Draft V1 acceptance criteria

- The binary runs on Debian 12 and Debian 13 from the user's current project directory.
- Runtime assets/settings are stored under `~/.harness`; the launch directory is retained as that session's project root.
- Numbered sessions persist and `/session <number>` reopens the selected session with its workspace and event history.
- Each agent can target its own remote Ollama endpoint/model; native `/api` and OpenAI-compatible `/v1` behavior is explicit per profile.
- `.env` values are not committed, displayed, or logged.
- Planner writes only an approved plan under `Plans/` and cannot build, edit code, or spawn.
- Manager delegates to Coder and verifies evidence but cannot edit project files.
- Coder cannot spawn agents or write outside the allowed task workspace.
- Permission modes behave as defined, including for MCP actions; `A` approvals and runtime setting changes are scoped to one numbered session and never alter global defaults or leak to another session. For file edits, `A` authorizes only the exact approved path for the remainder of that session.
- Pre-existing project changes are preserved; the user can inspect changes before or during promotion according to the selected permission mode.
- `/grind 300s` and `/grind 5m` both use a five-minute monotonic wall-clock budget, including model/tool waits, and stop safely on expiry.
- `/goal` asks for help on its agreed blocker conditions and otherwise proceeds autonomously within policy.
- Agent activity is visible through concise status, tool events, diffs, and verification results.

## 12. Current next step

Phase 0 is drafted in `Plans/phase-0-decisions.md`: the Ollama endpoint contract is verified and proposals are written for workspace protection, Manager verification, the permission classifier, modes/sessions, and V1 engineering choices. **Awaiting the user's answers to the decision list (§H of that file).** On approval: merge the accepted decisions back into this plan and begin Phase 1 (Rust foundation and persistent config). Do not begin implementation until the user confirms the Phase 0 decisions.
