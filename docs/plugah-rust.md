# Running Plugah on the Mac Mini

The Rust implementation runs a project-specific hierarchy with bounded model concurrency, revision history, and recoverable task state. `plugahctl` can own a local run or submit to a long-running coordinator. The default provider is a deterministic inventory fixture. [Design and sizing assumptions](plugah-redesign.md)

## Build and run

From the repository root, install stable Rust and the Xcode Command Line Tools if they are missing. Build the locked workspace, then run the inventory organization with 32 specialists and manager review. The fixture shares four model slots across the active roles.

```zsh
rustup toolchain install stable
cargo +stable build --locked --release -p plugahctl
export PLUGAH_STATE_DIR="$PWD/.runs/plugah-fixture"
./target/release/plugahctl demo --agents 32 --review > /tmp/plugah-result.json
run_id=$(jq -r .id /tmp/plugah-result.json)
./target/release/plugahctl artifact "$run_id" summary
./target/release/plugahctl events "$run_id"
```

The final summary accounts for all 32 stock counts. `status` reports the current plan, task states and artifact IDs, settled and reserved microdollars, team rollups, and key results. Add `--tools` to use the built-in read-only inventory capabilities for assignment and synthesis. Reviews still use the configured model.

## Plan a project

```zsh
./target/release/plugahctl discover examples/inventory-brief.json
./target/release/plugahctl plan examples/inventory-brief.json --agents 4 > /tmp/plugah-plan.json
./target/release/plugahctl estimate /tmp/plugah-plan.json
./target/release/plugahctl run /tmp/plugah-plan.json
```

Add discovery answers to the brief's `answers` object and review the proposed plan before running it. The fixture always proposes the inventory organization. A Bifrost planning route can propose an organization for the supplied brief. Discovery and planning run as separate auditable projects. For paid planning, supply `--planning-budget-micros` on each command. The brief's `budget` applies to the eventual project run. `estimate` reports an upper bound using route context limits and all allowed attempts, including manager reviews. Actual reservations use the assembled inputs.

The command below prints a fully specified plan you can edit. A plan contains one root role, capability grants, a task graph, JSON Schemas, and objectives. Task input contracts validate `data` and the accepted `dependencies` object, keyed by task ID. Give cross-team dependencies explicit IDs and validate their outputs in the consuming task's input schema. Model roles receive JSON task inputs and can return JSON artifacts. Tool execution is selected by the plan and checked against the role's capability grants.

```zsh
./target/release/plugahctl fixture --agents 4 --review > /tmp/plugah-plan.json
```

Each model task names a `route`, an optional `fallback`, and `max_output_tokens`. A `review` entry assigns evaluation to the direct manager and uses the same route fields. Rejection returns feedback to the specialist within the task's attempt and budget limits. Add an objective to any role to track accepted work across its reporting subtree. `count` counts tasks, and `sum` and `mean` aggregate numerical values located at a JSON pointer within accepted artifacts.

## Use Bifrost

Copy the example config into the run directory. Set `provider.chat_url` to the complete gateway endpoint, `model` to the configured `provider/model` or alias, and `slots` to the tested concurrency of the backing model server. Group aliases served by the same model server under the same `backend`. The example expects a Bifrost virtual key in `BIFROST_API_KEY`. Omit the `key_env` field only for a configured, unauthenticated loopback gateway. [Example Bifrost config](../examples/bifrost.json)

The example enables `json_schema_mode` for the local llama.cpp route. Enable this mode when the gateway and model support JSON Schema response formats. For a route that supports general JSON mode, set `json_mode` to `true` and `json_schema_mode` to `false`. Plugah validates returned artifacts against their task contracts in either mode.

```zsh
export PLUGAH_STATE_DIR="$PWD/.runs/plugah-bifrost-runs"
mkdir -p "$PLUGAH_STATE_DIR"
cp examples/bifrost.json "$PLUGAH_STATE_DIR/config.json"
export PLUGAH_CONFIG="$PLUGAH_STATE_DIR/config.json"
read -r -s 'BIFROST_API_KEY?Bifrost virtual key: '
printf '\n'
export BIFROST_API_KEY
./target/release/plugahctl demo --agents 2 --review
```

The example uses zero prices for its local-only model route. For paid inference, set `input_price` and `output_price` in USD microdollars per million billable tokens, set the model's context and request output field, and set a run cap through `--hard-micros` or the plan. Use `--soft-micros` to warn and prioritize a permitted cheaper route. The runtime reserves against the request's input bytes plus configured overhead and its output limit. Configure those bounds for the actual model and disable upstream retries or fallbacks that can charge beyond those bounds. An ambiguous attempt settles at its reserve. An observed charge above the reserve is recorded and stops the run. Fixture and Bifrost states use separate directories so a missing live config cannot silently resume a paid workload on the fixture.

For additional local capacity, start a small model on each eligible compute host and configure its Bifrost route with a separate backend entry and measured slot limit. Start with one or two slots and test with short, identical requests before increasing concurrency. Start each larger demo with `--agents 8`, then 32 or 64 as context permits. Inspect `dispatched` events for queue delay and `attempt_settled` events for completion time and available usage. The operator can launch a loopback Bifrost gateway and a Metal-backed model server using the [local route walkthrough](plugah-redesign.md#optional-local-inference-route).

## Operate and recover runs

- `submit PLAN` persists a validated plan. A running service picks it up. With no service, run `resume RUN` to take ownership of that run.
- `events RUN --after SEQ --follow` replays stored events from a sequence cursor and waits for new events. `status RUN --revision N` retrieves the brief and plan as they existed at that revision.
- `cancel RUN` stops admission and lets existing attempts settle. Late outputs are excluded from the accepted artifact set.
- `reorg RUN REVISED_PLAN --expected-revision N` replaces unfinished work and records a task diff. Copy accepted task definitions unchanged. Earlier attempts drain under their original reservations and cannot commit results into the newer plan. Resume to run a revision if the service is offline.
- After a shutdown, `resume RUN` continues a nonterminal run. After a hard process exit, expired leases are charged at the reserved amount and retried when the task still has capacity and time. Completed artifacts keep their original revision.
- `collect` removes unreferenced files while no coordinator owns the state directory. Persist the whole state directory to retain the SQLite database, artifacts, and audit history.

## Operator API

Run `serve` with a bearer token in `PLUGAH_CONTROL_TOKEN`. The listener defaults to `127.0.0.1:8090`. Serve and CLI clients should share the same state and configuration.

```zsh
export PLUGAH_CONTROL_TOKEN=$(openssl rand -hex 24)
./target/release/plugahctl serve
```

| Method | Path | Input or result |
| --- | --- | --- |
| GET | `/health` | Service health |
| POST | `/runs` | Plan JSON, returns `run_id` |
| GET | `/runs/{run}` | State, budgets, tasks, and team progress |
| GET | `/runs/{run}/events` | Server-sent events with `Last-Event-ID` or `?after=SEQ` |
| GET | `/runs/{run}/plans/{revision}` | Archived plan JSON |
| GET | `/runs/{run}/artifacts/{task}` | Accepted task artifact |
| POST | `/runs/{run}/cancel` | Stops dispatch |
| POST | `/runs/{run}/reorg` | JSON with `expected_revision` and `plan` |

To start a run and watch the event stream from another terminal with the same operator token, use the following commands.

```zsh
api=http://127.0.0.1:8090
run_id=$(curl --fail-with-body -sS "$api/runs" \
  -H "Authorization: Bearer $PLUGAH_CONTROL_TOKEN" \
  -H 'Content-Type: application/json' --data-binary @/tmp/plugah-plan.json | jq -r .run_id)
curl --fail-with-body -NsS "$api/runs/$run_id/events" \
  -H "Authorization: Bearer $PLUGAH_CONTROL_TOKEN"
```

Run `cargo +stable test --workspace --locked` for the deterministic runs, durable lease and budget tests, and the loopback Bifrost contract fixture. Live requests require the configured gateway and model. Hardware sizing remains dependent on measured model latency, throughput, and memory pressure.
