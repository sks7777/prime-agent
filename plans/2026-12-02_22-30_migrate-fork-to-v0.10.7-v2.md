# Migration Plan v2: Fork (v0.10.5+57) to Upstream v0.10.7

Built on the analysis of the failed migration in `local/v0.10.7` and session
`01a23733-fe17-765f-a8f1-b378ab7577f2.jsonl`. This plan supersedes
`UPGRADE_PLAN_v0.10.7.md` with lessons learned.

## What went wrong in the first attempt

The first migration produced branch `local/v0.10.7` (60 commits on v0.10.7)
but it **does not compile** (`decision_engine.rs:1065`: misplaced
`resume_pending_user_message: None` outside a struct literal).

### Root causes

1. **"Take both" merge strategy corrupted files.** When cherry-picking fork
   commits that touched files upstream also rewrote (e.g. `rlm_children/host.rs`,
   `supervisor/worker_lifecycle.rs`, `supervisor/sessions.rs`), the agent
   concatenated both sides instead of taking upstream as base and re-applying
   only fork additions. This created duplicate definitions, orphaned imports,
   and broken code. Fixing this required commit `95af0c9fc2` which restored 8
   files to upstream versions, losing some fork additions in the process.

2. **`rlm/__init__.py` "take both" broke the kernel.** The merge duplicated a
   function signature, creating `SyntaxError: unmatched ')'` at line 1052.
   The installed package (`kernel-venv/.../rlm/__init__.py`) was broken, which
   prevented the Python REPL from starting. The agent spent ~15 turns trying to
   fix the installed file via `bash` while the kernel was down.

3. **`WorkerOwnership` renamed to `RosterFamilySeedOwner` not caught.** Upstream
   renamed this enum and changed `launch_worker`'s signature. Fork code still
   referenced `WorkerOwnership`, causing compilation errors fixed only in a
   separate commit (`daa5518671`).

4. **"bad tmp mix commit" (`1029093f05`) mass-inserted struct fields
   incorrectly.** Upstream added new files with `PromptRequest` struct literals
   (`decision_engine.rs`, `a2a/server.rs`, `refine_children.rs`, etc.) that the
   fork never saw. These needed `resume_pending_user_message: None` added. The
   agent did a mass find-and-replace, but in `decision_engine.rs:1065` the field
   was placed outside a struct literal (after a method call, not inside `{}`),
   causing a syntax error.

5. **`sessions_fork.rs` still referenced `self.models`** after upstream removed
   the `models` field from `SessionUi`. This was missed during conflict
   resolution and only caught when the user reported the compilation error.

6. **PRIME-59 bare skill expansion gate narrowed.** The fork's `run_prompt`
   checks `request.message.starts_with('/')` to catch bare `/<skill-name>`
   invocations. The migrated version uses `starts_with("/skill:")` (upstream's
   narrower gate), silently dropping bare skill expansion at the admission point.

7. **Build checks used `cargo check` instead of the full binary build.** The
   plan said to run `cargo check` but the actual daemon binary
   (`pa-cli --bin prime-agent`) was never built during migration stages. Issues
   in link-time dependencies or binary-only code paths were not caught until the
   user ran `./scripts/run-rust-daemon.sh`.

8. **Cherry-pick strategy amplified complexity.** Each of the 57 commits had to
   be resolved independently against upstream's refactored code. The agent
   couldn't track the cumulative state of adaptations across cherry-picks,
   leading to inconsistent conflict resolutions.

9. **Upstream clippy/fmt ошибки "чинились" без необходимости.** Агент нашёл
   clippy warnings в upstream-файлах (clipboard.rs, client.rs, stream_drop.rs, и др.)
   и пытался их исправить. Это добавило шум в diff и сломало код: `Duration::from_mins(1)`
   — этого метода **не существует** в `std::time::Duration`. Три файла были сломаны
   этой "правкой". Upstream-ошибки clippy/fmt не входят в задачу миграции.

10. **`import math` перед `from __future__ import annotations` сломал ядро.** При
    ручном добавлении fork-поля `import math` в `rlm/__init__.py`, import был
    вставлен после docstring, **перед** `from __future__ import annotations`. Python
    требует `__future__`-импорты первыми после docstring. `ast.parse` пропустил эту
    ошибку (проверяет грамматику, не семантику); ошибка всплыла только при `import rlm`
    в рантайме. Плюс исходник был исправлен, но **установленный пакет в kernel-venv
    не обновлён** — ядро импортирует из kernel-venv, не из исходника.

## Strategy: merge-based with manual conflict resolution

Instead of cherry-picking 57 commits individually, use a single `git merge`
of `local/v0.10.5-clean` into a clean branch from `v0.10.7`. This resolves all
conflicts in one pass with full visibility of the final state.

```
git fetch upstream --tags
git checkout v0.10.7 --detach
git checkout -b local/v0.10.7-merge
git merge local/v0.10.5-clean
# resolve all conflicts in one pass
```

**Rationale**: the cherry-pick approach forced the agent to resolve conflicts
against a moving target (each cherry-pick changed the code before the next one).
A single merge resolves everything against the final upstream state, making it
easier to reason about what the final code should look like.

## Conflict resolution rules (CRITICAL - read before resolving)

### Rule 1: Upstream is the base, fork additions are overlaid

For files both sides changed (the 21 source files), **always start from
upstream v0.10.7's version** and re-apply only the fork's additive changes
(new fields, new functions, new constants). Never concatenate both versions.

**Files where "take both" corrupted the first attempt** (verify carefully):

| File | What went wrong | Correct resolution |
|------|----------------|-------------------|
| `crates/pa-daemon/src/rlm_children/host.rs` | Duplicate imports, duplicate struct fields | Take upstream, add only `bb_mirror`-related fields to `ChildRecord`, `RlmSpawnHandle`, `RlmSubagentEntry` |
| `crates/pa-daemon/src/rlm_children/lifecycle.rs` | Fork deletions lost, upstream additions mixed with fork | Take upstream, verify fork's `child_answer_raw` is present (upstream's `last_assistant_text` calls it) |
| `crates/pa-daemon/src/rlm_children/registry.rs` | Fork additions lost on restore | Take upstream, re-add fork's mirror-related registry fields |
| `crates/pa-daemon/src/supervisor.rs` | `WorkerOwnership` re-export conflict | Take upstream's `RosterFamilySeedOwner`, remove fork's `WorkerOwnership` |
| `crates/pa-daemon/src/supervisor/sessions.rs` | Worker ownership fields mixed | Take upstream, re-add fork's worker-ownership tracking if needed |
| `crates/pa-daemon/src/supervisor/worker_lifecycle.rs` | Massive corruption (312 lines deleted in restore) | Take upstream entirely, re-apply fork additions only if they add new functionality |
| `crates/pa-daemon/src/acp/daemon.rs` | "Take both" created 5000+ line file | Take upstream as base, re-apply fork additions (see dedicated section below) |
| `crates/pa-daemon/src/engine.rs` | Mixed struct fields | Take upstream, add `session_mode()` trait method only |

### Rule 2: Never mass-insert struct fields with find-and-replace

The fork adds `resume_pending_user_message: Option<bool>` to `PromptRequest`
(in `crates/pa-daemon/src/engine/wire.rs`) and `session_mode: None` to
`InteractiveOptions` (in `crates/pa-tui/src/interactive.rs`).

Upstream v0.10.7 added **new files** that construct these structs:
`decision_engine.rs`, `a2a/server.rs`, `refine_children.rs`,
`print_daemon.rs`, `agent_engine/tests/transport.rs`, etc.

**Each file must be edited individually**, verifying the field is placed
inside a struct literal `{ ... }`, not after a function call or method chain.

**Known trap**: `decision_engine.rs` has a `PromptRequest` literal inside a
closure. The field must go inside the `{}` block, not after the enclosing
statement. The first attempt placed it after `engine.set_session_summary(...)`
which is a method call, not a struct literal.

### Rule 3: Python files - take upstream, re-apply fork additions manually

`prime-agent-runtime/src/rlm/__init__.py`:
- Take **upstream v0.10.7 version** as base
- Re-apply fork additions: `mirror_claim_nonce`, `auto_mirror_thread`,
  `waiting_mirror_admission` fields on `RLMSpawnHandle` / `RlmSubagentEntry`
  classes, `bb_mirror` kwarg on `spawn()`
- **`from __future__` imports должны быть первыми** после docstring.
  Если добавляется `import math` или другой import, он идёт **после**
  `from __future__ import annotations`, не перед ним. Иначе `import rlm`
  падает с `SyntaxError: from __future__ imports must occur at the beginning
  of the file`.
- **Verify after editing** — используйте `import`, не `ast.parse`:
  ```bash
  python3 -c 'import rlm'  # проверяет семантику, не только грамматику
  ```
  `ast.parse` пропускает ошибки порядка `__future__`-импортов — он
  проверяет грамматику, а не семантику. Только `import rlm` ловит эту
  ошибку.
- **Reinstall** the runtime package after fixing so the kernel can load it:
  ```bash
  pip install -e prime-agent-runtime/ --no-deps --force-reinstall
  # Или копированием:
  cp prime-agent-runtime/src/rlm/__init__.py ~/.prime/agent/kernel-venv/lib/python3.11/site-packages/rlm/__init__.py
  ```

`prime-agent-runtime/src/rlm/bash.py`:
- Take **upstream entirely**. Fork's `_note_degrade` changes are superseded
  by upstream's async feedback directive system.

### Rule 4: Test files - remove `models: None`, keep `session_mode: None`

All ~29 test files follow the same pattern:
- Upstream removed `models: None` from `InteractiveOptions` struct literals
- Fork added `session_mode: None` to the same literals
- Resolution: remove `models: None`, keep `session_mode: None`
- Some also have `#![cfg(unix)]` changed to `#![cfg(target_os = "linux")]` from the fork

### Rule 5: Deleted files - accept upstream deletion

| File | Replaced by |
|------|-------------|
| `crates/pa-core/src/session_engine/rlm_usage.rs` | `UsageStore` |
| `crates/pa-daemon/src/rlm_child_usage.rs` | `UsageStore` |
| `crates/pa-daemon/src/rlm_children/usage.rs` | `UsageStore` |
| `crates/pa-daemon/src/rlm_children/usage_emit_tests.rs` | `watch_tests/collect_release.rs` |
| `crates/pa-daemon/src/session_store/child_usage.rs` | `UsageStore` |
| `crates/pa-daemon/src/session_store/child_usage_tests.rs` | `UsageStore` |
| `crates/pa-tui/src/model_picker/scope.rs` | Removed (scoped models gone) |

Use `git rm` to accept deletions during merge resolution.


### Rule 6: НЕ править upstream clippy/fmt ошибки (КРИТИЧНО)

Upstream v0.10.7 может содержать clippy warnings и fmt отклонения. **НЕ исправляйте их.**
Эти файлы — не часть fork-миграции. Правка upstream-кода ради clippy:

- Добавляет шум в diff, скрывая реальные fork-изменения
- Может сломать код (первая попытка ввела `Duration::from_mins(1)` — этого метода
  **не существует** в Rust, он был галлюцинирован)
- Не входит в задачу миграции

**Файлы, которые НЕЛЬЗЯ трогать ради clippy/fmt** (не fork-файлы):

| Файл | Что пытались "починить" | Почему нельзя |
|------|------------------------|---------------|
| `crates/pa-telemetry/src/client.rs` | `Duration` formatting | Upstream файл, не fork |
| `crates/pa-tui/src/clipboard.rs` | `Duration::from_millis` → `from_secs` | Upstream файл |
| `crates/pa-tui/src/input.rs` | `Duration` formatting | Upstream файл |
| `crates/pa-tui/src/interactive/reconnect.rs` | `Duration::from_mins(1)` — **СЛОМАНО** | Метод не существует |
| `crates/pa-core/src/mcp/oauth_http.rs` | `Duration::from_mins(1)` — **СЛОМАНО** | Метод не существует |
| `crates/pa-tui/tests/bash_bang_headless.rs` | `Duration::from_mins(1)` — **СЛОМАНО** | Метод не существует |
| `crates/pa-ai/src/registry.rs` | `&'static str` formatting | Upstream файл |
| `crates/pa-ai/src/providers/.../stream_drop.rs` | `doc_markdown` backticks | Upstream файл |
| `crates/pa-daemon/src/acp/wire_events.rs` | `matches!` formatting | Upstream файл |

**Правило**: clippy/fmt проверки запускаются только для контроля того, что fork-изменения
не добавили новых warnings. Если warning来自 upstream-кода (файл не изменён fork'ом) —
игнорируйте его. Если warning来自 fork-изменений — исправляйте.

**Исключение**: если fork-коммит уже содержал clippy fix для конкретного файла
(например commit `2984780` "clippy: fix pre-existing warnings in 3 crates"), то этот
fix переносится как часть коммита. Но новые clippy-правки в upstream-файлы не вносятся.

### Rule 7: НЕ использовать `Duration::from_mins()` — этого метода нет в std

Первая попытка миграции ввела `Duration::from_mins(1)` в трёх файлах. Этот метод
**не существует** в `std::time::Duration`. Доступные методы: `from_secs`, `from_millis`,
`from_micros`, `from_nanos`. Если clippy предлагает заменить `from_secs(60)` — не делайте
этого (см. Rule 6).

## acp/daemon.rs - dedicated resolution

This is the heaviest file. Upstream v0.10.7: 2962 lines. Fork: 4701 lines.

**Approach**: take upstream v0.10.7 as base. Re-apply fork additions:

1. **Imports**: merge - add `DaemonErrorInfo` (fork), keep upstream's
   `inbox`/`image`/`a2a` imports
2. **Constants**: add `PROMPT_RECOVERY_MAX_WAIT_MS`, `PROMPT_RECOVERY_PROBE_MS`
3. **`DaemonAcpState`**: add `session_registry` field from fork
4. **`HostedSession`**: upstream already added `steering` - do NOT duplicate.
   Verify fork didn't add other fields upstream lacks.
5. **`handle_incoming`**: add `"session/fork"` arm (upstream has `"session/load"`)
6. **`admit_session`**: add session_registry registration onto upstream version
7. **New functions**: add `handle_session_fork`, `resolve_session`,
   `prompt_recovery_probe`
8. **`handle_session_prompt`**: wrap upstream version with prompt recovery logic
9. **Tests**: combine both test additions

**Key trap**: upstream added `ReadFrame` enum wrapping `LinkFrame`. Fork code
that matches on `LinkFrame::Event(...)` must match on
`ReadFrame::Frame(LinkFrame::Event(...))`. The first attempt had
`LinkFrame::Response` which doesn't exist (it's `ReadFrame::Response`).

## Structural changes upstream made that affect fork code

| Upstream change | Fork code affected | How to adapt |
|----------------|-------------------|--------------|
| `WorkerOwnership` renamed to `RosterFamilySeedOwner` | `messaging.rs`, `routing.rs`, `spawn_record_tests.rs` | Rename in all call sites |
| `launch_worker(create, WorkerOwnership)` changed to `launch_worker(create, owner_client_id, family_seed_owner)` | All `launch_worker` call sites | Update argument order |
| `RlmSpawnKind` enum + `kind` field on `RlmSpawnRequest` | Fork's `bb_mirror: Option<bool>` and `temperature: Option<f64>` | Add fields alongside upstream's `kind` field |
| `RlmFactoryTag` already exists upstream | Fork also defines `RlmFactoryTag` | Remove fork's duplicate, use upstream's (add fork extra fields if any) |
| `ReadFrame` enum wrapping `LinkFrame` | Fork's `handle_incoming` frame matching | Update match arms to wrap in `ReadFrame::Frame(...)` |
| `PromptOutcome::Queued` variant | Fork's match on `PromptOutcome` | Add `Queued` arm |
| `rlm_depth` changed from `Option<u32>` to `u32` | Fork's `SessionEngineConfig` construction | Remove `.unwrap_or(0)`, use direct `u32` |
| `factory_child` changed from `bool` to `Option<FactoryChild>` | Fork's `SessionEngineConfig` construction | Change `false` to `None`, `true` to `Some(...)` |
| `generic_mcp_servers` and `allow_recursion` removed from `SessionEngineConfig` | Fork's config construction | Remove these fields |
| `append_system_prompt` removed from `BuildSystemPromptOptions` | Fork's options construction | Remove this field, use upstream's `resources` field |
| `steering` field added to `HostedSession` by upstream | Fork also adds `steering` | Use upstream's version, don't duplicate |
| `resume_pending_user_message` NOT in upstream | New upstream files with `PromptRequest` literals | Add `resume_pending_user_message: None` to each new `PromptRequest` literal |

## Fork features that must be preserved

| Feature | Status | Files |
|---------|--------|-------|
| `session/fork` + `session_registry` (PRIME-53) | Keep | `acp/daemon.rs`, `acp/session_registry.rs` |
| BB-mirror threads (PRIME-62/24/11) | Keep | `rlm_bb_mirror.rs`, `rlm_children/host.rs`, `rlm_host.rs` |
| `session_mode` + prompt layers (PRIMER-4/63) | Keep | `session_mode.rs`, `engine.rs`, `system_prompt.rs`, `interactive.rs` |
| Daemon recovery/quiescence (PRIME-55/56/57/59/61) | Keep | `acp/daemon.rs` (constants + prompt recovery) |
| `temperature` kwarg for `rlm.spawn` | Adapt to `RlmSpawnKind` | `rlm_host.rs` |
| `bb_mirror` field on `RlmSpawnRequest` | Add alongside `kind` | `rlm_host.rs` |
| `resume_pending_user_message` on `PromptRequest` | Keep | `engine/wire.rs` + all new struct literals |
| `session_mode()` on `SessionEngine` trait | Keep | `engine.rs`, `session_engine_impl.rs` |
| Prompt layer improvements (PRIME-39, PRIMER-9) | Keep | `prompts/layers/*.md` |
| Streaming fixes (park_update, coalescer, thinking_delta) | Keep | `stream.rs`, `park_update.rs` |
| macOS compat (lld, crossterm) | Keep | `.cargo/config.toml`, `vendor/crossterm/` |
| TUI features (bell, keybindings, autocomplete) | Keep | `pa-tui/src/` |
| `--acp` flag, `end_turn()` fix, hint shape | Keep | `list_models.rs`, `rlm/__init__.py` |

## Fork features NOT re-applied (superseded by upstream)

| Feature | Reason |
|---------|--------|
| Sync `export_system_prompt` on `AgentSessionEngine` | Upstream added async version - superset, no regression |
| `rlm_usage` / `child_usage` / `usage_emit_tests` | Replaced by `UsageStore` |
| `models: None` in `InteractiveOptions` | Upstream removed the field |
| Fork's `bash.py` degrade changes | Superseded by upstream's async feedback directive |

## Fork features that MUST BE RE-APPLIED (lost in first attempt)

| Feature | What happened | How to fix |
|---------|--------------|------------|
| PRIME-59 bare `/<skill-name>` expansion gate | Gate narrowed from `starts_with('/')` to `starts_with("/skill:")` in `run_prompt` | Change the gate back to `starts_with('/')` in `session_engine_impl.rs`. The `expand_skill_submission` function and `BARE_SKILL_INVOCATION_INSTRUCTION` constant are preserved, but the admission gate must allow bare slash commands through. Apply to both the main prompt and the batch rows loop. |

## Build verification (MUST run at every stage)

**The previous attempt only ran `cargo check` - this missed binary-link issues.**

After resolving all conflicts and at each verification gate, run:

```bash
# 1. Format check (только для fork-изменённых файлов)
cargo fmt --all --check
# Если fmt находит расхождения в upstream-файлах — игнорируйте (не наши файлы)
# Если fmt находит расхождения в fork-файлах — запустите cargo fmt --all

# 2. Clippy (только для контроля fork-изменений)
cargo clippy --workspace --all-targets -- -D warnings
# ВАЖНО: upstream v0.10.7 может иметь clippy warnings. НЕ исправляйте их (Rule 6).
# Если clippy падает на upstream-коде — это не блокер для миграции.
# Исправляйте только warnings в файлах, изменённых fork'ом.

# 3. Library check (fast feedback)
cargo check --workspace

# 4. FULL BINARY BUILD (this is what the daemon actually runs)
cargo build --profile fast-release -p pa-cli --bin prime-agent

# 5. Python runtime check (import, не ast.parse — ast.parse пропускает __future__ ordering)
python3 -c 'import rlm'

# 6. Tests (focused, then full)
cargo test -p pa-core -- --test-threads=4
cargo test -p pa-daemon -- --test-threads=4
cargo test --workspace
```

**If any step fails, fix it before proceeding.** Do not accumulate errors
across stages. **Но не чините upstream-ошибки clippy/fmt** (Rule 6).

## Execution stages

### Stage 0: Preparation

```bash
git fetch upstream --tags
git checkout v0.10.7 --detach
git checkout -b local/v0.10.7-merge
```

Verify clean build:
```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --profile fast-release -p pa-cli --bin prime-agent
cargo test --workspace
```

### Stage 1: Merge and resolve all conflicts

```bash
git merge local/v0.10.5-clean
```

This will produce ~52 conflicts. Resolve them following the rules above.

**Order of resolution** (resolve dependencies first):

1. **Deleted files** (7 files) - `git rm` them first
2. **Struct definitions** - resolve `engine/wire.rs` (adds
   `resume_pending_user_message`), `rlm_host.rs` (adds `bb_mirror`,
   `temperature`), `system_prompt.rs` (adds `inside_bb`, `session_mode`),
   `engine.rs` (adds `session_mode` field)
3. **`acp/daemon.rs`** - the heaviest file, resolve per dedicated section above
4. **`supervisor/` files** - rename `WorkerOwnership` to `RosterFamilySeedOwner`
5. **`rlm_children/` files** - take upstream, re-add mirror fields
6. **`interactive.rs` / `interactive_mode.rs`** - remove `models: None`, keep
   `session_mode: None`
7. **Test files** (~29 files) - remove `models: None`, keep `session_mode: None`
8. **Python files** - take upstream `__init__.py`, re-add fork fields;
   take upstream `bash.py` entirely

### Stage 2: Fix new upstream files that need fork fields

Upstream added new files that construct `PromptRequest` and
`InteractiveOptions`. These need `resume_pending_user_message: None` and
`session_mode: None` respectively.

**Check each file individually. The field must be inside a `{ ... }` struct
literal, never after a method call or statement.**

Files to check (use `rg -n 'PromptRequest {' crates/`):

- `crates/pa-daemon/src/decision_engine.rs` - **KNOWN TRAP**: has a
  `PromptRequest` inside a closure; field must go inside `{}`
- `crates/pa-daemon/src/a2a/server.rs`
- `crates/pa-daemon/src/refine_children.rs`
- `crates/pa-cli/src/print_daemon.rs`
- `crates/pa-daemon/src/agent_engine/tests.rs` (3 locations)
- `crates/pa-daemon/src/agent_engine/tests/autonomous.rs` (2 locations)
- `crates/pa-daemon/src/agent_engine/tests/transport.rs`
- `crates/pa-daemon/src/agent_engine/tests/live_auth.rs`
- `crates/pa-daemon/src/agent_engine/tests/goal.rs`
- `crates/pa-daemon/src/agent_engine/tests/model_resolution.rs`
- `crates/pa-daemon/src/agent_engine/tests/session.rs`
- `crates/pa-daemon/src/agent_engine/tests/streaming.rs`
- `crates/pa-daemon/src/agent_engine/tests/abort.rs`
- `crates/pa-daemon/src/overflow_compaction.rs`
- `crates/pa-daemon/src/worker/queue.rs`
- `crates/pa-daemon/src/worker/inbox_queue_tests.rs`
- `crates/pa-daemon/src/worker/inbox_wake_policy_tests.rs`
- `crates/pa-daemon/src/worker/turn_stream_tests.rs`
- `crates/pa-daemon/src/worker/turn_stream_tests/park.rs`
- `crates/pa-daemon/src/worker/update_snapshot_tests.rs`
- `crates/pa-daemon/src/worker/tests/summary_tests.rs`
- `crates/pa-daemon/src/rlm_children/watch_tests.rs`
- `crates/pa-daemon/src/rlm_children/watch_tests/collect_release.rs`
- `crates/pa-daemon/src/supervisor/tests.rs`
- `crates/pa-tui/src/interactive/tests.rs`
- `crates/pa-tui/tests/bash_bang_headless.rs`
- `crates/pa-core/tests/factory_emit_kernel.rs`
- `crates/pa-core/tests/kernel_cell_timeout.rs`
- `crates/pa-core/tests/kernel_mcp_settle.rs`
- `crates/pa-core/tests/prompt_guards.rs`
- `crates/pa-core/src/session_engine/slash_session_tests.rs`
- `crates/pa-cli/src/prompt_command.rs`
- `crates/pa-daemon/src/acp/daemon.rs` (2 locations)
- `crates/pa-daemon/src/agent_engine/session_engine_impl.rs`

Use `rg -n 'InteractiveOptions {' crates/` for files that need `session_mode: None`.

### Stage 3: Re-apply PRIME-59 bare skill expansion gate

In `crates/pa-daemon/src/agent_engine/session_engine_impl.rs`, function
`run_prompt`, change:

```rust
// WRONG (upstream's narrow gate - loses bare skill expansion)
if request.message.starts_with("/skill:") {
    request.message = self.expand_skill_submission(&request.message);
}
```

to:

```rust
// CORRECT (fork's wide gate - catches bare /<skill-name> too)
if request.message.starts_with('/') {
    let expanded = self.expand_skill_submission(&request.message);
    if expanded != request.message {
        request.message = expanded;
    }
}
```

Do the same for the batch rows loop below it.

### Stage 4: Fix clippy warnings ТОЛЬКО в fork-изменённых файлах

**НЕ запускайте clippy на upstream-файлах.** Если upstream v0.10.7 содержит clippy
warnings — это не наша проблема (см. Rule 6).

Исправляйте только warnings, которые появились из-за fork-изменений:
- Dead code: `mirror_admission_waker`, `resolve_mirror_admission`,
  `Registration` variant — добавьте `#[allow(dead_code)]` с комментарием-объяснением
- `manual_assert_eq` lint может не существовать в версии clippy — проверьте перед
  использованием

**НЕ исправляйте** в upstream-файлах:
- `Duration::from_millis` → `from_secs` (clipboard.rs, client.rs, input.rs, reconnect.rs)
- `doc_markdown` (stream_drop.rs)
- `&'static str` formatting (registry.rs)
- `matches!` formatting (wire_events.rs)

### Stage 5: Reinstall Python runtime

After fixing `rlm/__init__.py`:
```bash
# Reinstall the runtime package so the kernel can import it
pip install -e prime-agent-runtime/ --no-deps --force-reinstall
# Or copy directly:
cp prime-agent-runtime/src/rlm/__init__.py ~/.prime/agent/kernel-venv/lib/python3.11/site-packages/rlm/__init__.py

# Verify — используйте import, не ast.parse (ast.parse пропускает __future__ ordering)
python3 -c 'import rlm'
# Проверьте установленную копию тоже:
python3 -c 'import sys; sys.path.insert(0, "~/.prime/agent/kernel-venv/lib/python3.11/site-packages"); import rlm'
```

### Stage 6: Full build verification

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --profile fast-release -p pa-cli --bin prime-agent
cargo test --workspace
```

### Stage 7: Test the daemon binary

```bash
TUI=0 ./scripts/run-rust-daemon.sh
# Verify it starts and accepts connections
# Then kill it
```

### Stage 8: Commit and branch replacement

```bash
# Single commit for the merge resolution
git add -A
git commit -m "merge: fork v0.10.5+57 into upstream v0.10.7

Resolve 52 file conflicts: 21 source, 29 test, 2 Python runtime.
Upstream v0.10.7 as base, fork additions overlaid.
Preserve: session/fork, BB-mirror, session_mode, daemon recovery,
streaming fixes, macOS compat, TUI features, prompt layers.
Accept upstream deletions: rlm_usage, child_usage, scoped models.
Re-apply: PRIME-59 bare skill expansion gate."

# Replace the old branch
git branch -D local/v0.10.7
git branch -m local/v0.10.7-merge local/v0.10.7
```

## Verification checklist

- [ ] `cargo fmt --all --check` passes
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` passes (только fork-изменения; upstream warnings игнорируются — Rule 6)
- [ ] `cargo build --profile fast-release -p pa-cli --bin prime-agent` passes
- [ ] `cargo test --workspace` passes
- [ ] `python3 -c 'import rlm'` passes (не `ast.parse` — ast.parse пропускает __future__ ordering)
- [ ] Установленный пакет в kernel-venv обновлён (`import rlm` работает из kernel-venv)
- [ ] `./scripts/run-rust-daemon.sh` starts without errors
- [ ] `session/fork` arm present in `handle_incoming`
- [ ] `session_mode()` method present on `SessionEngine` trait
- [ ] `bb_mirror` field present on `RlmSpawnRequest`
- [ ] `resume_pending_user_message` field present on `PromptRequest`
- [ ] PRIME-59 bare skill gate uses `starts_with('/')` not `starts_with("/skill:")`
- [ ] No references to `WorkerOwnership` (should be `RosterFamilySeedOwner`)
- [ ] No references to `self.models` in `sessions_fork.rs`
- [ ] No duplicate `RlmFactoryTag` definitions
- [ ] `ReadFrame::Frame(LinkFrame::Event(...))` pattern used (not bare `LinkFrame::Event`)
- [ ] `PromptOutcome::Queued` arm present in matches

## Key differences from the first plan

1. **Merge instead of cherry-pick** - resolves all conflicts in one pass
2. **Full binary build at every gate** - not just `cargo check`
3. **Explicit per-file resolution rules** - no "take both" strategy
4. **Python runtime reinstall step** - prevents kernel startup failures
5. **PRIME-59 re-application** - explicitly called out as a regression to fix
6. **Struct field insertion checklist** - every new upstream file listed
7. **Structural change table** - upstream renames/refactors documented
8. **Single commit** - not 60 commits with fix-up commits mixed in
9. **НЕ править upstream clippy/fmt** - upstream warnings игнорируются (Rule 6)
10. **НЕ использовать `Duration::from_mins()`** - метод не существует (Rule 7)
11. **`import rlm` вместо `ast.parse`** — проверка семантики, не только грамматики
12. **Переустановка Python пакета в kernel-venv** — исходник и установленный пакет разные файлы
