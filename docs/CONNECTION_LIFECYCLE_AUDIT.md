# Connection lifecycle audit

Scope: every path by which a connection between the hub and a client
(WS phone stream, HTTP v1 API, MCP tunnel, admin pipe) is opened, tracked,
reused, torn down, and reaped.

Method: read the lifecycle code end to end, then pin each finding with a test
or a live command. Findings are ordered by how much user-visible damage they
cause. "Fixed" means the fix is in this tree and the named test passes.

## Summary

| # | Finding | Severity | State |
| --- | --- | --- | --- |
| F1 | A newer socket closing first can mark a runtime detached/idle under a live older client | High | Fixed, regression test added |
| F2 | Reaped runtimes are never removed from the routing map | Medium | Fixed, regression test added |
| F3 | `create_runtime` reports success before the agent is ready | Medium | Fixed, regression test added |
| F4 | Phone frames are accepted with no per-connection rate limit | Medium | Fixed, regression test added |
| F5 | Replay buffer spills to disk with no bound on total size | Low | Fixed, unit + integration tests added |
| F6 | `session/new` silently reuses one session id per agent | Low | Documented design decision (no code change) |
| F7 | Supervisor redaction test flaked under parallel load (shared scratch dir, see F8) | Low | Fixed, read made defensive |
| F8 | Supervisor tests could share one scratch dir and delete it out from under a sibling test | Low (test harness) | Fixed, dirs unique per call |

## F1. A newer socket closing first could mark a live runtime detached (fixed)

`Session::attached` was a single bool and `Cmd::Detach` only cleared it when
the generation matched the newest attach:

```rust
Cmd::Detach(gen) => {
    if self.attached_gen == gen {
        self.attached = false;
```

Two clients on one runtime is a supported shape (`permission_while_detached`
relies on a second reader), and a phone reconnect bumps the generation. When
the *newest* socket closed first, its detach matched the current generation
and cleared `attached` — even though the older socket was still live.

That is not a cosmetic state bug. `desired()` maps `!attached` to
`Detached`, and the reaper collects `Idle`:

```rust
snap.info.state == crate::protocol_shim::RuntimeState::Idle
```

So the runtime is marked detached while a client is still attached to it.
Once the runtime goes idle the reaper tears it down under that live
client: the agent process is killed and the phone gets a close frame for a
runtime it never asked to end. (The mirror-image order — the older socket
closing first — is harmless under the old bool: its detach is discarded
while the newer socket keeps `attached` set, which is the correct state.)

Fix: track live sockets per generation in a `HashSet<u64>` and derive
attachment from that set, so a detach only detaches the socket that ended.
`finish()` clears the set so an exited runtime cannot be revived.

Regression test: `closing_newest_socket_keeps_runtime_ready_while_older_socket_is_live`
opens two sockets, closes the newest one first, waits past a full idle-TTL
window (400 ms against the 250 ms test TTL, several reaper ticks) and asserts
the runtime stays `Ready` while the older socket remains attached — so the
reaper genuinely had a chance to collect it — then closes the older socket and
asserts it reaches `Idle` and then `Exited`.

Verified: `cargo test -p agentlink-gateway` — 63 unit, 15 gateway
integration (the renamed regression test included), and 33 remote_gateway
tests all pass; 1 pre-existing ignored `live_host` test; 0 doc-tests. The
renamed regression test also passed in a standalone focused run.

## F2. Reaped runtimes stay in the routing map (fixed)

`reap_once` sends `Cmd::Reap`, the session exits, but nothing removes the entry
from `GatewayInner.runtimes`. `GET /v1/runtimes` kept listing exited
runtimes for the life of the hub, and `entry()` still resolved them, so a
client could attach to a dead runtime. This also meant the hub's runtime count
grew without bound across a long session — a leak driven by churn rather than
by a bug.

Fix: an exit watcher task subscribes to the gateway event bus; on every
`RuntimeState::Exited` frame it removes the id from `runtimes`. The replay
spill file `<replay_dir>/<id>.replay.jsonl` is deleted by `ReplayBuffer`'s
`Drop` impl once the last holder of the buffer — the session task and every
draining socket — releases it, so the file is never orphaned by a racing
delete and is never unlinked while a socket still reads spilled history. Live
sockets keep their own entry clones, so they still drain the exit frame; new
attaches get a 404 before the WebSocket upgrade. Exited runtimes are
deliberately *not* listable: replay across an exit is not supported (runtimes
do not survive hub restarts either), so keeping them routable only leaked
memory and file space.

Regression test:
`exited_runtime_leaves_the_routing_map_and_its_replay_file` forces the buffer
to spill, stops the runtime via `DELETE /v1/runtimes/:id`, then asserts the id
is gone from `GET /v1/runtimes`, a new attach is rejected with 404, and the
spill file disappears from disk.

Note: the test harness `wait_state` now treats "entry absent" as proof of exit,
which also strengthens every existing reaper test (they now verify removal,
not just state).

## F3. `create_runtime` returns before the agent is ready (fixed)

```rust
self.runtimes.lock().await.insert(id, started.entry.clone());
let _ = tokio::time::timeout(Duration::from_secs(2), started.ready).await;
Ok(started.entry.info())
```

A readiness gate already existed — `started.ready` resolves when the session
task publishes its first state frame — but its result was discarded with
`let _ =`. (An initialize failure during handshake is a separate, earlier path
that already errored; this finding is about the window between "spawned" and
"session loop running".) If that gate timed out, or the session task died
before publishing, the caller still got 201 with a runtime id that could never
emit frames, and the failure surfaced later as a close frame on the stream.

Fix: the wait now matches on its result. On timeout (or sender drop) the
gateway stops the runtime (`Cmd::Stop`, which also drives the F2 exit watcher)
and returns `GatewayError::Agent` → HTTP 502, so the client can distinguish a
failed create from a live one and retry. The gate is configurable via
`GatewayConfig::ready_timeout` (default 2 s). A documented test seam,
`session_start_delay` (zero in production), lets tests outlast the gate.

Regression test:
`create_runtime_fails_when_the_session_task_does_not_start` sets a 50 ms ready
timeout against a 500 ms session start delay, asserts `POST /v1/runtimes`
returns 502, and polls until the runtime list is empty — no leaked entry.

## F4. No per-connection rate limit on phone frames (fixed)

The remote v1 API has a per-device limiter (`RateLimiter`, 429 + `Retry-After`),
but the WS stream accepted `{"t":"acp"}` frames as fast as the socket delivered
them. Every frame is sequenced, buffered, optionally spilled to disk, and
audited, so a single misbehaving client could grow the replay file without
bound (now capped by F5) and slow the hub for every other device.

Fix: each `run_stream` owns one per-connection `RateLimiter` (the existing
remote-crate type, fixed key). Every inbound *text* frame counts — including
malformed ones, so a garbage flood cannot spin the parse loop either. Over the
limit the connection is closed with code 4429 and an audit entry
(`ws_rate_limited`) is recorded. Limits are configurable via
`GatewayConfig::ws_frame_limit` / `ws_frame_window` (default 500 frames per
second). Binary frames stay ignored by design; protocol pings from the server
do not count. The `/v1/events` stream got the same per-connection limiter (its
ping/pong echo had no bound at all); on overflow it closes 4429 and records
`events_rate_limited`.

Regression test:
`inbound_phone_frames_are_rate_limited_per_connection` boots with a limit of
3 frames/second, sends one frame over the limit (spaced so each is consumed —
on Windows an unread burst would RST the socket and swallow the close frame),
asserts the 4429 close code, and checks the audit log for `ws_rate_limited`.

## F5. Replay spill is unbounded on disk (fixed)

`ReplayBuffer` caps frames in memory (`max_frames`, `max_bytes`) and spills the
overflow to `<replay_dir>/<id>.replay.jsonl`. `ack` trims the in-memory deque
and advances `spill_start`, and `maybe_compact` rewrites the file once at least
64 records are consumed — but nothing bounded the *live* spill window, nothing
deleted the file when a runtime exited (see F2), and dropped records sat as a
dead prefix until 64 had accumulated.

Fix, three parts:

1. **Live-window cap.** `ReplayBuffer::open` takes `max_spill_bytes`
   (`GatewayConfig::max_replay_spill_bytes`, default 64 MiB per runtime).
   Before each spill write the buffer drops the oldest live records until the
   new frame fits; a single frame larger than the whole cap is dropped rather
   than kept in memory, so neither memory nor disk grows without bound.
   Acknowledged and dropped bytes are tracked separately (`spill_bytes`,
   `dead_bytes`) so the accounting stays honest.
2. **Dead-prefix compaction.** `maybe_compact` now also runs when the dead
   prefix exceeds the cap (not only at 64 records), from both `ack` and
   `spill_overflow`. The physical file therefore stays bounded at roughly
   twice the cap plus one frame, even for a phone that never acknowledges.
3. **File deletion on exit.** `ReplayBuffer` deletes its spill file in `Drop`,
   once the last buffer holder (session task and draining sockets) releases it;
   see F2.

Regression tests: `spill_file_stays_under_the_byte_cap_and_drops_oldest_first`
(sustained pushes without acks keep the file under ~2× cap, newest frames
survive, oldest are dropped) and `ack_keeps_the_spill_byte_accounting_honest`.
The F2 integration test additionally proves the file is deleted on exit.

## F6. One session id per agent (documented design decision)

`FakeAcpAgent` always answers `session/new` with `sess_fake`, and the gateway
relays whatever the agent returns. The gateway has no notion of a session
registry: it routes by runtime id only and passes `sessionId` through to and
from the agent untouched.

Decision (recorded here, no code change): **the gateway stays
session-registry-free.** A runtime is one agent process with one stdio pipe;
multi-session disambiguation over that pipe is the agent's responsibility
under ACP, and a hub-side registry would have to mirror state the agent alone
owns (which sessions exist, which are resumable) — a second source of truth
that can only drift. The phone already sees every `session/new` response and
every frame's `sessionId`, so nothing is hidden from it. `FakeAcpAgent`'s fixed
`sess_fake` reflects single-session testing; when a real multi-session agent
lands, the conformance test should assert distinct ids rather than the gateway
gaining a registry.

## F7. The supervisor redaction test flaked under parallel load (fixed)

`stderr_is_redacted_into_the_runtime_log` failed intermittently when the full
suite ran in parallel and passed in isolation. It was originally attributed to
a race with the stderr log writer, but that explanation is wrong: `start()`
awaits the logger task (`supervisor.rs:401`) before publishing
`RuntimeEvent::Exited` (`:474`), so a read after exit cannot land before the
write. The real cause was F8's shared scratch dir: a sibling test that drew
the same temp dir deleted it mid-run, taking this test's log file with it.

Fix: `wait_for_log` polls for the expected content instead of reading once —
kept as defensive hardening even though no writer race exists (note: it now
silently tolerates a genuine writer-ordering regression rather than failing).

Verified: `cargo test -p agentlink-supervisor` — 3 unit and 9 integration tests passed; 0 doc-tests.

## F8. Supervisor tests could share a scratch dir (fixed)

`scratch()` named each test's temp dir by process id plus
`SystemTime::now().as_nanos()`. On Windows `SystemTime` ticks coarsely — a
probe of 5,000 consecutive reads in one tight loop returned the same value
3,607 times — so two tests that started in the same tick got the *same*
directory. The first to finish runs `remove_dir_all`, deleting the other
test's cwd and log dir mid-run; its next spawn or read then fails. Symptom:
random different test failing each parallel run (`start().unwrap()` panicking
with a vanished cwd), green in isolation, green with `--test-threads=1`.

Test-harness bug, not product code. Fix: append a per-process atomic sequence
to the dir name so every call is unique regardless of clock resolution.

Verified: full parallel suite green across repeated runs after the fix; the
same command failed intermittently before it (two different tests in three
runs).

## What is sound

- Auth fails closed everywhere: unknown, revoked and missing tokens are 401,
  and the WS stream authenticates the first frame with a deadline.
- The idempotency store is genuinely RAII-guarded; `IdempotencyGuard::drop`
  releases a pending reservation, and the tests prove a key is not stuck after
  a timeout.
- Replay ordering is correct: `after()` reads spilled records then memory, and
  seqs are monotonic. `reattach_replays_missed_frames_in_order` covers it.
- Permission prompts survive detachment and are answerable from the tray.
- The remote listener stays bound while paused and answers 503, so a tunnel
  probe reads "paused" rather than "refused".

## Reproducing

```console
cargo test -p agentlink-gateway          # 65 unit + 18 integration tests (F1–F5 regressions)
cargo test --workspace                   # full suite, green
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

`live_host.rs` is `#[ignore]`d and needs the real GPU host services.
