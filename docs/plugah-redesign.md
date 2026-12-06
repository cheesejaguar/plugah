# Redesign Plugah: A Modern Multi-Agent Orchestration System

Plugah's mission is to turn a project brief into an accountable organization that delivers verifiable work within a budget. The redesign puts organization planning, task scheduling, and budget enforcement in one Rust service on the Mac Mini. Agents share a small pool of inference capacity through Bifrost and exchange typed work messages through local mailboxes. The architecture targets dozens of active agent roles while letting the measured capacity of each model server determine how many requests run at once.

The Rust workspace is available through `plugahctl`. Its domain crate defines project contracts, its engine crate owns planning, scheduling, state, providers, and tools, and its CLI crate exposes operator commands and the HTTP API. [Build and operating instructions](plugah-rust.md)

## Goals and requirements

- **Clarify what success means.** Ask targeted discovery questions when the brief leaves a material decision open. Produce a versioned project brief with deliverables, success criteria, scope, limits, and team-level objectives derived from the same brief. [Original discovery and PRD workflow](../README.md#python-api)
- **Build the organization around the work.** Generate a project-specific reporting tree with an accountable lead, optional department and team leads, and specialists selected by capability. Assign an owner to every task and objective. Model business titles or chain-of-command titles as labels over the same delegation rules. [Original agent organization](../README.md#agent-organization)
- **Deliver through explicit contracts.** Give each task typed inputs and outputs, a definition of done, dependencies, and an artifact owner. Validate both graphs before dispatch and start each ready task as capacity opens. Deliver a result with traceable artifacts. [Original Organizational Agent Graph](../README.md#organizational-agent-graph-oag)
- **Govern cost throughout the run.** Forecast usage, reserve an upper-bound cost before every billable attempt, reconcile against observed usage, and expose budget warnings and policy decisions. The soft cap can trigger a permitted cheaper route or narrower scope. The hard cap refuses new reservations when funds are insufficient. [Original budget policies](../README.md#budget-policies)
- **Make results and tradeoffs visible.** Stream assignments, progress, budget changes, and outcomes. Aggregate declared key results and KPIs through the reporting tree using a reducer defined for each metric. Retain accepted artifacts, the plan revision, and the decision trail for each run. [Original metrics and event streaming](../README.md#metrics-system) · [Original audit implementation](../plugah/audit.py#L24)
- **Adapt and resume.** Let an operator or authorized lead propose a new brief or plan. Validate the revision and apply it to pending work, keeping accepted results with their original revision and canceling or draining affected attempts explicitly. Resume interrupted runs from persisted state. [Original ReOrg and persistence workflow](../README.md#reorg-update-prd-and-replan)

The repository has an August 2025 feature commit and 2026 test and dependency maintenance. Its documented workflow and contracts are the basis for the requirements above. The implementation starts as a fresh Rust workspace. [Original release goals](../CHANGELOG.md#010---2024-01-15)

## Architecture

```text
Operator / CLI ──► Rust coordinator ──────────────► SQLite + artifact files
                   brief, plan, policy, scheduler    state, leases, budget, events
                             │
                   typed messages / bounded queues
                             │
                            Lead
                     ┌───────┴─────────┐
                  Team lead         Team lead
                  Specialists       Specialists
                     └───────┬─────────┘
                         model calls
                             ▼
                     Admission control ──► Bifrost ──► Local model servers
                    by run and route                   Mac Mini / eligible peers
```

**Planning and authority.** A discovery or planning model proposes a structured plan. Rust validates unique identities, a single-root reporting tree, a separate acyclic task dependency graph, capability assignments, schemas, and limits. A supervisor can delegate within its authority. Specialists report to their supervisor and can consume approved artifacts from other teams via task dependencies. The coordinator applies changes and enforces limits. A run with simple work can operate with one lead and many specialists, while a complex run can add management levels. Use model calls for judgment at planning, review, and escalation. Progress and routine status roll up deterministically.

**Message flow.** The scheduler dispatches an `Assignment`, a specialist produces a validated `Report` or a classified failure, and its lead accepts it or requests a revision within the remaining budget and deadline. A production envelope carries run ID, plan revision, task ID, attempt ID, message ID, sender, recipient, kind, and deadline. Put artifact references and compact summaries in mailboxes. The scheduler authorizes addresses from runtime identities and keeps bounded, fair queues across runs and teams. Bifrost serves each agent's Chat Completions requests over a pooled HTTP client. A worker's completion becomes content for its lead only after a permitted message handoff. The same logical message flow works when inference moves to another machine.

**Durability.** The coordinator owns a local SQLite database in WAL mode and uses one writer with short transactions. Persist dispatch intent and its lease, and commit an accepted result, task transition, and event together. Write immutable artifact files before committing references and collect unreferenced files separately. Mailboxes wake the runtime, while the database holds recoverable work. On restart, recover expired leases, reject stale attempt or revision results, and deduplicate commits by task and attempt. External side effects require a tool-level idempotency key or manual resolution if their outcome is unknown. Subscribe to run events by sequence so clients can resume after a disconnect.

**Admission and spend.** Schedule only dependency-ready work. Cap queued work, total active turns per run, and in-flight inference per backend. Routes that share a model server share its capacity limit. Reserve for input and maximum billable output at a current, conservative price before dispatch. Track settled and reserved costs in integer units such as microdollars. Hold a reservation for an ambiguous timeout until usage reconciles or conservatively settle it at its reserved maximum. Configure bounded upstream attempts and account for any retries or fallback in the reservation. For local models, meter tokens, slots, and queue time independently of spend. Agent outputs can propose tools, but tool use requires a capability grant enforced by the runtime.

## Technology stack

| Layer | Choice | Rationale |
| --- | --- | --- |
| Core runtime | Stable Rust, edition 2024, Tokio | A native service with lightweight tasks, bounded channels, timers, and cancellation. Use separate bounded workers for CPU-heavy or blocking work. |
| Contracts and CLI | Serde, `serde_json`, JSON Schema validation, `clap` | Keep model inputs and outputs inspectable, validate before granting authority, and expose repeatable operator commands. |
| Model gateway | `reqwest` with Rustls and one shared async client, Bifrost | Pool HTTP connections, apply request deadlines, and centralize model routing and credentials. The standalone demo uses `ureq` on bounded blocking workers for a small synchronous adapter. |
| Local inference | `llama-server` from llama.cpp with Metal on Apple Silicon | Share one quantized GGUF model instance across parallel decoding slots with continuous batching. A compatible HTTP endpoint makes model placement independent of the orchestrator. |
| State | SQLite WAL via `rusqlite`, local artifact directory | Recover leases and run state with transactional updates and keep large artifacts out of the scheduler. |
| Operator API | `axum`, JSON and server-sent events | Run start, inspection, cancellation, and event replay can use a small HTTP surface when a CLI client is insufficient. |
| Observability and CI | `tracing`, optional OpenTelemetry export, Cargo, rustfmt, Clippy, `cargo-nextest` | Correlate model, queue, and task timing. Enforce formatting and linting and run fast deterministic tests on Apple Silicon and Linux. |

The first release fits in one Mac Mini service plus Bifrost and whichever inference servers sit behind it. Additional machines initially contribute model routes through Bifrost. Add a `tonic` gRPC worker service with mutual TLS, leases, and heartbeats when measured tool workloads benefit from remote execution.

## Local hardware and performance

| Resource | Initial placement |
| --- | --- |
| Mac Mini | Run the coordinator and database. On Apple Silicon with measured headroom, run one small quantized instruct model for routine tasks. |
| Inklings and Mini | Confirm device identities, OS, RAM, and connectivity. If either is a supported compute host, add a separate inference route or a restricted CPU worker, based on measured capacity. |
| Quan 4 35B A3B | Treat this as an unconfirmed model label and use the exact checkpoint and quantization once identified. For a 35B-total, 3B-active MoE, weights still contain the full parameter set. At four bits per parameter the raw weight floor is about 17.5 GB before quantization metadata, context memory, runtime buffers, and OS headroom. Use it as an optional lead or escalation route on a host that can keep it resident without swap. |
| DJI Spark | Keep the aircraft outside the compute pool. A future project may supply manually exported data for specialist analysis. |

Start with a 1–4B instruct model, short prompts, and one or two inference slots on the smallest host. Use smaller models for routine extraction and drafting and escalate contract failures or complex synthesis to a stronger route. Group work by model and keep models resident. Pass only the context each task needs. Tune batch size and slot count with warm, identical workloads at 1, 2, and 4 slots, then go higher only if total throughput improves within the latency and memory targets. Set the scheduler ceiling at or below the observed backend capacity.

An initial release target is 32 active specialists, a warm p95 ready-to-dispatch time under 100 ms on the stub provider when a permit is available, and zero lost accepted results after a coordinator restart. For real inference, record queue wait, p50/p95 time to first token where streaming is enabled, completion time, aggregate output tokens per second, schema pass rate, retries, and memory pressure. Choose the highest sustained throughput that meets the workload's latency and quality targets without increasing swap. These are acceptance targets and measurements to run on the actual hardware.

## Implementation plan

1. **Define the domain and fixture.** Create `crates/domain` with `Brief`, `Role`, `PlanRevision`, `TaskContract`, and typed messages. Start with an inventory review fixture and project/root and team views. Reject cycles, missing dependencies, duplicate IDs, invalid ownership, incompatible schemas, and changes to completed attempts in unit tests.
2. **Build the scheduler and durable store.** In `crates/runtime` and `crates/store`, implement the registry, event-driven ready queue, leases, bounded mailboxes, budget ledger, and artifact commits. Drive the runtime with a deterministic provider and tool fixture. Test simultaneous reservations, mailbox pressure, fairness, cancellation, duplicate or stale results, and process termination between lease, write, and commit. Assert that settled plus reserved cost cannot exceed the hard cap.
3. **Connect Bifrost and local inference.** In `crates/provider`, implement a pooled client, model profiles and supported parameters, per-route permits, request deadlines, usage accounting, and error classification. Check `429` and `Retry-After`, invalid payloads, malformed output, truncation, and unknown billing on timeout with an HTTP fixture. Run a small authenticated smoke test against the actual gateway. Use the same fixture with 1, 8, 32, and 64 agents to distinguish scheduler limits from inference limits.
4. **Enable dynamic planning, review, and ReOrg.** In `crates/planning`, implement discovery, validated plan proposals, manager review, revision diffs, and team objectives. In `crates/tools`, put explicit capability checks and idempotency at tool boundaries. Prove that replanning leaves accepted artifacts attributable to their original revision and that late results cannot overwrite newer work.
5. **Ship operator commands and calibrate placement.** Release `plugahctl` with `plan`, `run`, `status`, `events`, `cancel`, and `resume`. Add the `axum` API when another client needs it. Measure the Mac Mini baseline in release mode, onboard one peer at a time, then test capacity loss and recovery while the coordinator continues to accept and schedule eligible tasks.

## Rust samples

The demo registers the lead's mailbox before registering its specialists. The lead's buffer can hold one report per specialist and each specialist's buffer holds one assignment. [Registry and routing implementation](../examples/rust-demo/src/main.rs#L40)

```rust
let mut registry = Registry::default();
let mut lead = registry.register(LEAD, None, count)?;
let specialist = registry.register(1, Some(LEAD), 1)?;
```

The router checks direction against the reporting tree. A full or closed mailbox returns an error to the caller.

```rust
let allowed = match &message {
    Message::Assignment(_) => recipient.supervisor == Some(from),
    Message::Report { worker, .. } => sender.supervisor == Some(to) && *worker == from,
};
ensure!(allowed, "message denied from agent {from} to agent {to}");
recipient
    .inbox
    .try_send(message)
    .map_err(|error| anyhow::anyhow!("mailbox rejected message for agent {to}: {error}"))
```

## Mac Mini demo

The [standalone Cargo project](../examples/rust-demo/Cargo.toml) runs an inventory lead and 1–64 specialists. The lead assigns distinct stock counts. Each specialist calls Bifrost, sends one report back, and the lead submits the ordered reports to Bifrost for synthesis. A live run issues one chat request per specialist and one for the lead. The demo covers one in-memory run, with live progress on stderr and the final report on stdout.

1. **Build on the Mac Mini.** From the repository root, use stable Rust through rustup and the Xcode Command Line Tools. Run `xcode-select --install` if the tools are missing.

   ```zsh
   rustup toolchain install stable
   cd examples/rust-demo
   cargo +stable build --release --locked
   DEMO_AGENTS=32 ./target/release/plugah-rust-demo --fixture
   ```

   The fixture logs 32 delivered reports on stderr and prints an ordered review on stdout. This exercises orchestration and mailbox capacity using deterministic responses.

2. **Configure the Bifrost route.** Use the full Chat Completions URL from the gateway operator, including any proxy prefix. A stock local gateway uses `http://127.0.0.1:8080/v1/chat/completions`. Use HTTPS for a remote gateway. Select the exact configured `provider/model` or alias and a route that supports text Chat Completions with `max_tokens`. For a local-only test, use a key restricted to local inference and verify the route's fallback settings.

   ```zsh
   export BIFROST_CHAT_URL='https://gateway.example.com/v1/chat/completions'
   export BIFROST_MODEL='provider/exact-configured-model'
   read -r -s 'BIFROST_API_KEY?Bifrost virtual key: '
   printf '\n'
   export BIFROST_API_KEY
   ```

   Replace both example values before running the demo. The client uses `Authorization: Bearer` for the Bifrost virtual key. Leave the variable unset for a loopback gateway configured without authentication.

3. **Run a real handoff.** Start with two specialists and one inference slot. Expect two accepted specialist reports and a synthesized review. Confirm three calls in the Bifrost request logs and check the provider/model on each call.

   ```zsh
   DEMO_AGENTS=2 DEMO_IN_FLIGHT=1 ./target/release/plugah-rust-demo
   ```

   For `401` or `403`, check the key and model allowlist. For `404`, confirm the full endpoint and route. For `429`, lower the concurrency or check the gateway's rate limit. A truncated reply calls for a route suited to short text generation.

4. **Scale the same workload.** Start with 8 specialists at 2 slots. Once that is stable, try 32 at a concurrency the selected route can sustain. Record the number of reports, elapsed time, gateway latency, and host memory pressure. The 32-specialist run makes 33 requests. Each report is required for the final synthesis.

   ```zsh
   DEMO_AGENTS=8 DEMO_IN_FLIGHT=2 ./target/release/plugah-rust-demo
   DEMO_AGENTS=32 DEMO_IN_FLIGHT=2 ./target/release/plugah-rust-demo
   unset BIFROST_API_KEY
   ```

### Optional local inference route

To run the entire demo locally, start a loopback Bifrost gateway with Node.js and `npx`. Run this from the repository root in a dedicated terminal and open the setup UI at `http://127.0.0.1:8080`.

```zsh
mkdir -p .runs/plugah-bifrost
npx -y @maximhq/bifrost -host 127.0.0.1 -port 8080 -app-dir "$PWD/.runs/plugah-bifrost"
```

Serve a supported small instruct GGUF with llama.cpp in a second terminal. The loopback example below works with a gateway process running natively on the Mac Mini.

```zsh
brew install llama.cpp
llama-server --model /absolute/path/to/small-instruct.gguf \
  --alias inventory-small --host 127.0.0.1 --port 8081 \
  --parallel 2 --ctx-size 8192 --cont-batching
```

In Bifrost, configure an OpenAI-compatible custom provider called `mac-local`, permit chat completions, and set its backend base URL to `http://127.0.0.1:8081`. Allow the model ID `inventory-small` and set the private-network option if required by the gateway. Set `BIFROST_MODEL=mac-local/inventory-small` and `BIFROST_CHAT_URL=http://127.0.0.1:8080/v1/chat/completions`. If the gateway runs in a container, use a backend address reachable from that container. Confirm a one-slot live handoff before increasing the slot count. Keep the test prompt and output length small enough for the backend's configured per-request context.
