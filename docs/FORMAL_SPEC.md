# Formal Specification and Verification Contract

The checks in [`src/formal_tests.rs`](../src/formal_tests.rs) explore bounded models of execution and coordination, exercise SQLite scenarios, and test compaction, streaming and decoding. The [runtime contract](DECISIONS.md) describes the implementation.

## 1. Execution Tree & Convergence ($\mathcal{M}_{\text{tree}}$)

- **State**: `phase ∈ {Work, Check, ReportReady, Reporting, Complete}`, `round ≥ 1`, `active_root`, `tasks` (with `status ∈ {Queued, Running, Waiting, Approval, Done, Failed, Cancelled, Unknown}`), `operations` (with `state ∈ {Approval, Ready, Started, Done, Unknown, Cancelled}`), `check_attempts ∈ 0..=10`, and `continuation_node`.
- **Safety Invariants**:
  1. **One-way forward tree (`Inv_AcyclicTree`)**: A `handoff` closes its sender (`status = Done`) and creates `1..=64` children atomically within `(root, round)`. Across continuation rounds (`continue`), promoted continuation nodes satisfy `parent.root = root ∧ parent.round <= round ∧ parent.rowid < rowid`; descendants never target ancestors or siblings within a round, and each member takes at most one stage per `(root, round)`.
  2. **Convergence (`Inv_ConvergenceRule`)**: On normal settlement a sole leaf supplies the result directly. Multiple terminal leaves supply input to a tool-free reporter whose result is stored in an internal summarizer. Oversized reporter input can produce a fallback without a reporting turn. Whole-root cancellation can settle directly without a continuation. An unknown outcome blocks continuation.
  3. **Authorized verification (`Inv_CheckAuthorization`, `Inv_AttemptCap`)**: When `check_command` is present, settlement into `Done` requires the latest `verify` operation on `(active_root, round)` matching the exact user-submitted command to be `Done` with `ok = true`. Each failed check dispatches a fresh forward repair stage (`status = Queued`) while `check_attempts < 10`, and stops cleanly into `Failed` at `check_attempts = 10`.
  4. **Unknown outcome absorption & cancellation fencing (`Inv_UnknownAbsorbing`, `Inv_NoReplay`)**: Any `Started` operation lost to crash (`recover()`) or active cancellation becomes `Unknown`, never replays, forces aggregate `outcome = Unknown` and `continuation_node = None`, and late worker/tool callbacks fail `discard_late_completion` without mutating settled or cancelled state.
- **Reachability**: Backward search finds a path to `Complete` from every reachable state in the bounded tree model. Actual workers can take arbitrarily many turns or wait for external input.

## 2. Collaborative Whiteboard & Deadlock Freedom ($\mathcal{M}_{\text{wb}}$)

- **State**: Per-root `wb_seq ≥ 0`, `entries: Key ⇀ (kind, content, version, seq, status ∈ {Active, Resolved})`, and per-task wait columns `(wb_wait_key, wb_wait_seq)`.
- **Safety Invariants**:
  1. **Monotonic sequence & version CAS (`Inv_WbLinearizable`)**: Every committed `set`, `append`, `resolve`, or `delete` increments `wb_seq` strictly and updates affected entry `seq = wb_seq`. `set` and `delete` with `expected_version = Some(v)` succeed iff `v == current_version`, returning a structured `conflict: true` receipt otherwise without mutating `wb_seq` or `entries`. `append` and `resolve` apply lock-free atomic read-modify-write inside the single-writer SQLite transaction.
  2. **Waiter cleanup (`Inv_WaiterStatusConsistency`)**: Every terminal or running stage (`status ∈ {Running, Done, Failed, Cancelled, Unknown}`) satisfies `wb_wait_key = NULL ∧ wb_wait_seq = NULL`.
  3. **Deadlock freedom (`Inv_WbDeadlockFreedom`)**: At every quiescent step end in `phase = Work`, if any task in the active round is parked on `wb_wait` (`status = Waiting ∧ wb_wait_seq IS NOT NULL`), then at least one other potential writer remains unparked in `(root, round)`:
     $$\text{waiters}(r, R) \neq \varnothing \implies \text{other\_active}(r, R) > 0.$$
     If an operation leaves `other_active(r, R) == 0` (through self-parking, completion, failure, or subtree cancellation), `wake_wb_waiters` immediately unblocks all remaining waiters with `woke = "no_other_writers"`. If a write satisfies a waiter filter (`wb_seq > wait_seq` and matching prefix/key or wildcard), `wake_wb_waiters` wakes it with `woke = "updated"`.
  4. **Trust boundary (`Inv_UnverifiedBoard`)**: The digest injected into `Store::claim` is transient and bounded to 4096 bytes. The summarizer receives board entries as unverified notes alongside separately identified tool and verification receipts.

The SQLite and CLI tests also exercise two properties beyond the bounded whiteboard model.

- A mentioned write records one notice per addressed active leaf in the same root and round. A notice can wake an unrelated board wait. Tool reservations and pending approvals keep their normal completion paths. The queue retains delivered notices across retries until the recipient records its next assistant response.
- A publisher's explicit board access opens a review visit. Each judgment applies to a snapshot of the entry's key, publisher, version and sequence. Two consecutive visits with explicit `outdated` judgments on unchanged content delete the entry. A skipped judgment breaks the sequence, and replaying an accepted judgment returns its receipt. A content edit resets freshness and the count. The last explicit label can remain `outdated` with a count of zero after a missed review.

## 3. Auto-Compaction Termination ($\mathcal{M}_{\text{compact}}$)

- The length model selects a contiguous range of at least two messages for replacement. The store adjusts both boundaries to keep tool requests and their results together and preserves a pending request for its future result.
- Replacing $d \ge 2$ selected rows with one checkpoint reduces the stored length by $d-1$. With no concurrent appends, each accepted compaction therefore makes strict progress and repeated compaction terminates. `formal_compaction_termination_and_progress_all_lengths` checks the length model and exercises replacements in the real store.
- An asynchronous summary applies to the reservation and message range captured at preparation. Appends after that range survive the replacement. Cancellation, restart or a superseding reservation makes a stale completion ineligible to overwrite the history.

## 4. StreamBuffer Conservation & UTF-8 Safety ($\mathcal{M}_{\text{stream}}$)

- **State**: `(head, tail, omitted_bytes, omitted_lines)` with `HALF_OUTPUT = 65536` (`OUTPUT_LIMIT = 131072`).
- **Invariants (`Inv_StreamBoundedMemory`, `Inv_StreamConservation`, `Inv_StreamUtf8Safe`, `Inv_DrainBoundedBatch`)**:
  1. `head.len() ≤ HALF_OUTPUT ∧ tail.len() ≤ HALF_OUTPUT`, bounding retained payload bytes to `OUTPUT_LIMIT` per stream.
  2. Before finish: `head.len() + omitted_bytes + tail.len() == total_bytes_pushed`.
  3. On `finish`: trimming incomplete trailing lead/continuation bytes from `head` and leading continuation bytes from `tail` preserves exact byte conservation `head_end + omitted_bytes + tail_len == total_bytes_pushed` and emits valid UTF-8 with zero replacement characters (`\u{FFFD}`) for any valid UTF-8 stream under arbitrary chunking.
  4. `shell()` drains at most `64 KiB` (`DRAIN_BATCH_BYTES`) per stream per loop iteration (`DrainState::{Eof, WouldBlock, More}`), ensuring a saturated writer can never starve the sibling stream or `exited`/`timeout` checks.

## 5. Boundary Contracts & Machine Verification Mapping

| Formal Module | Property checked | Checker in `src/formal_tests.rs` |
|---|---|---|
| $\mathcal{M}_{\text{wb}}$ | Deadlock freedom, CAS linearizability, wake soundness, reachability | `formal_bfs_whiteboard_deadlock_freedom_and_cas_linearizability` |
| $\mathcal{M}_{\text{tree}}$ | Check auth, 10-attempt cap, 1/2-leaf convergence, `Unknown` absorption | `formal_bfs_tree_check_repair_convergence_and_unknown_absorption` |
| SQLite refinement | Store invariants at checkpoints in two execution scenarios | `formal_refinement_real_sqlite_store_preserves_all_invariants` |
| $\mathcal{M}_{\text{compact}}$ | Strict progress $L' \le L - 1$, finite termination | `formal_compaction_termination_and_progress_all_lengths` |
| $\mathcal{M}_{\text{stream}}$ | `128 KiB` bound, exact byte conservation, UTF-8 boundary safety | `formal_stream_buffer_conservation_and_utf8_safety` |
| Decoder Boundary | Role gating, clean vs prose fences, `i64` bounds, secret redaction | `formal_action_decoder_fence_and_redaction_soundness` |
