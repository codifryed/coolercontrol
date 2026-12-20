# Rust Style for coolercontrold

This is the authoritative style guide for the `coolercontrold` Rust daemon.

Design goals in priority order: **safety, performance, developer experience.**

Applies to all code under `coolercontrold/`. Does NOT apply to `coolercontrol-ui/` (Vue/TypeScript)
or `coolercontrol/` (Qt C++).

## Project Conventions

- Always write tests for the daemon when changing anything. Always verify and refactor.
- Prefer `.not()` (from `std::ops::Not`) over the `!` operator for boolean negation. It reads
  left-to-right and is the standard style in this codebase.
- Use plain `pub` visibility. Do not use `pub(crate)` or other restricted visibility modifiers.
- Comments are decision records: default to none, write one only for a non-obvious why. See
  [Comments and Commits](#comments-and-commits).

### Downgrade Compatibility

- Persisted state (config.toml, modes.json) written by a new daemon must stay loadable by the
  previous stable releases. Older daemons hard-require some fields, so a new build that stops
  writing one breaks a downgrade.
- Do not delete such a field outright. Keep writing it as a no-op for 2 minor releases.
- Mark each shim site the compiler cannot flag on removal with
  `// DOWNGRADE-COMPAT(added X.Y.0, remove X.Y+2.0): why.` and add a row to `DEPRECATIONS.md` at the
  repo root.
- An older flag, environment variable or config key that a newer form supersedes is marked
  `// DEPRECATED(added X.Y.0, remove A.B.0): why.` and gets a row in the Deprecated inputs table of
  `DEPRECATIONS.md`. Warn the user where the daemon can, naming the Remove version.
- Removal happens via the release checklist in `RELEASING.md`.

### Gated Tests

Distro and OBS package builds run the suite in sandboxes we do not control. A test that fails there
forces a release with no daemon change. So every test whose outcome can depend on its build
environment is gated: left out of the default suite, and run only in our CI, where we control the
machines.

- Gate it with `#[cfg(feature = "gated-tests")]` (each crate's `gated-tests` feature, off by
  default), on the test or its module. Keep `#[test]` / `#[serial]` as usual.
- `cargo test`, `make test`, and distro/OBS builds skip them. CI runs them via
  `--features gated-tests`, wired into the `ci-test` target, and so does `make pr-check`.
- The liqctld Python tests run against the host's liquidctl, so only `ci-test` and `pr-check` run
  them.
- Ask "does it touch the host?", not "does it fail anywhere I tried?". Gate a test that uses real
  sockets (loopback included), root or user identity, rlimits, the CPU count or page size, real
  `/proc`, `/sys` or `/dev`, external programs, wall-clock upper bounds or real-time windows, the
  real date or timezone, host environment variables, allocator or libc behavior, allocation counts,
  or random inputs that differ per run (property tests).
- Gate, do not self-skip. A skip still runs in the build, and its check can break too.
- A test that needs root or real hardware and cannot run in CI at all stays `#[ignore]`d instead.
- A lower-bound check on the monotonic clock (`Instant`, `elapsed >= delay`) does not depend on the
  host and stays in the default suite. The wall clock (`Local::now`, `SystemTime`) can step, so a
  window or bound against it is gated.

### Log Output in Tests

Do not write a test that captures log output to assert that a line was logged, was not logged, or
was logged at a given level.

- The logger is process-wide and tests run on parallel threads, so a capturing logger also records
  what unrelated tests log in the meantime. Such a test flakes, and `#[serial]` does not help: it
  only serializes against other serial tests.
- Test the state or decision that drives the line instead, such as the flag that marks an outage as
  reported. The log call itself stays untested.
- A log line on its own is not worth a test.

## Safety

### Control Flow

- Use **only simple, explicit control flow**. Avoid recursion unless the call stack depth is
  provably bounded by a compile-time constant.
- **Put a limit on everything.** Every loop, queue, and bounded collection must have a fixed upper
  bound. Unbounded growth is a latency spike and a memory hazard. Enforce limits with `assert!` or
  return an error at the boundary.
- Handle all errors. Never use `.unwrap()` or `.expect()` in production paths, only in tests or
  where the invariant is documented with a comment explaining why it cannot fail. Prefer `?`
  propagation and typed errors.
- **Do not react directly to external events.** The daemon runs on its own tick/batch cycle via
  Tokio. Avoid spawning unbounded tasks in response to external input; route through bounded queues
  or channels.
- Compound conditions are hard to reason about. Split `if a && b && c` into nested `if` branches so
  each case is individually visible and assertable.
- State invariants positively. `if index < length { /* ok */ }` is clearer than
  `if index >= length { /* not ok */ }`.

### Assertions

- **Assert pre/postconditions and invariants.** A function must not operate blindly on data it has
  not validated. The assertion density should average at least two per non-trivial function.
- Use `debug_assert!` for invariants that are too expensive to check in release (hot paths). Use
  `assert!` for invariants that must hold always.
- **Pair assertions:** validate data before writing it (e.g. to config, to hardware), and assert the
  expected state after reading it back.
- Split compound assertions: prefer `assert!(a); assert!(b);` over `assert!(a && b)`. The former
  gives a more precise failure location.
- Assert relationships of compile-time constants to document and enforce invariants: between
  constants, or between a constant and an outside limit it must respect (a kernel, libc, or wire
  format limit, or a literal that cannot reference it):
  ```rust
  const _: () = assert!(MAX_FANS <= u8::MAX as usize);
  ```
  - Never assert that a constant equals its own value. That pin changes in the same edit as the
    value and catches nothing; put the reason the value matters in a comment on the constant.
  - Assert `> 0` only when zero would fail silently: a hang, a division by zero, or a buffer that
    holds nothing.
  - Use `const _` over a `#[test]` for anything the compiler can check.
- Assert the **positive space** (what is expected) AND the **negative space** (what must never
  happen). Tests must cover both valid and invalid inputs, and the transitions between them.

### Memory and Allocation

- Rust's ownership model prevents use-after-free. Lean on it. Avoid `unsafe` except in thin FFI
  wrappers (`liquidctl`, `nvml`, `libdrm`), and document every `unsafe` block with why it is sound.
- Avoid unbounded dynamic allocation in hot paths. A hot path is code that runs every tick (sensor
  polling, engine processors, status updates) and any loop whose length scales with data, such as
  one pass per history entry, device, or channel, even on a cold path like creating a sensor. Prefer
  pre-allocated `Vec`s with `.clear()` + `.extend()` over creating new collections per iteration.
- Avoid holding `Arc<Mutex<T>>` locks across `.await` points. Release locks before yielding to the
  executor.

### Prefer Static and Upfront Allocation

- **Allocate at startup, not at runtime.** Collections whose maximum size is known (device counts,
  channel counts, profile limits) should be allocated once at init and reused. Avoid growing
  collections during the main event loop.
- **Prefer stack over heap when size is compile-time known.** Use `[T; N]` arrays instead of
  `Vec<T>` when the length is a constant. Stack allocation is free; heap allocation has overhead and
  can fragment memory.
- **Always provide capacity hints.** Use `Vec::with_capacity(n)`, `HashMap::with_capacity(n)`, and
  `String::with_capacity(n)` whenever the expected size is known at construction. Unexpected
  reallocation is a hidden cost.
  ```rust
  // Good: no reallocation on push
  let mut duties = Vec::with_capacity(channel_count);
  // Bad: grows and reallocates unpredictably
  let mut duties = Vec::new();
  ```
- **Reuse buffers across iterations.** In polling loops, declare the buffer once before the loop and
  call `.clear()` + `.extend()` (or `.truncate(0)`) rather than allocating a new collection each
  tick.
  ```rust
  // Good: buffer lives outside the loop
  let mut readings: Vec<SensorReading> = Vec::with_capacity(MAX_SENSORS);
  loop {
      readings.clear();
      readings.extend(poll_sensors());
      process(&readings);
  }
  ```
- **Fold iterators, do not collect to fold.** When a sequence is read once (a sum, an average, an
  EMA, a max), pass an iterator to the consumer instead of collecting it into a `Vec`. A helper
  whose caller only folds its result returns `impl Iterator`, not `Vec`. Collect only when the data
  is read more than once, must outlive the borrow, or must be sorted.
  ```rust
  // Good: reads in place
  let samples = (start..stop).filter_map(|k| metric.read_at(device, k, name));
  compute_average(samples)
  // Bad: one Vec per call, dropped right after the fold
  let samples: Vec<f64> = (start..stop).filter_map(|k| metric.read_at(device, k, name)).collect();
  compute_average(&samples)
  ```
- **Use `OnceLock` / `LazyLock` for shared static state.** For read-mostly data initialized once
  (regex patterns, constant lookup tables, device capability maps), prefer `std::sync::OnceLock` or
  `std::sync::LazyLock` over allocating on every access.
- **Prefer `Box<[T]>` over `Vec<T>` for fixed-after-init collections.** After building a collection
  that will never grow or shrink, convert it with `.into_boxed_slice()` to communicate immutability
  of size and drop the excess capacity.
- **Prefer arrays or fixed-size structs in engine hot paths.** The engine processors run on every
  tick. Use fixed-size arrays for fan duty tables and sensor snapshots so the compiler can reason
  about size and eliminate bounds checks.
- **Distinguish init-time and runtime allocation in code review.** A `Vec::new()` in `fn new()` or
  startup code is fine. The same call inside `async fn poll()`, a `loop {}` body, or a loop over
  history entries is a red flag. Comment or pre-allocate.
- **Pin allocation counts in tests.** New or changed per-tick code gets a test that asserts its warm
  allocation count (usually 0) with `crate::alloc_count::count_allocations` or
  `count_allocations_async`. A loop over data gets a test that its count does not grow with the
  data, such as the same call over two history lengths. These tests are gated (see Gated Tests).

### Clones

- **Clone to own, not to read.** Borrow (`&T`, `&str`, `&[T]`) when the callee only reads. Cloning a
  `String`, `Vec`, map, or a struct holding one allocates, so in a hot path the rules above apply.
- **Look up with borrowed keys.** Query maps with `&str` or a borrowed key type
  (`indexmap::Equivalent`, as `ChannelRef` does), and check with `get` before `entry` or `insert`
  when the key is usually present, so the key is cloned only when inserted.
- **Overwrite in place.** `dst.clone_from(&src)` reuses `dst`'s buffer where `dst = src.clone()`
  allocates a new one. Better still, skip the write when the value has not changed.
- **`Rc::clone` bumps a count and does not allocate.** Use it where ownership is needed, but borrow
  `&T` when the callee does not keep the value.
- A clone that stays in a hot path gets a comment saying why it needs ownership.

### Variable Scope

- Declare variables at the **smallest possible scope**. Minimize the number of names in scope at any
  point to reduce misuse.
- **Do not introduce variables before they are needed.** Calculate and validate values close to
  where they are used (reduces place-of-check-to-place-of-use bugs).

### Function Length

- **Hard limit: 70 lines per function.** Art is born of constraints. Split functions so control flow
  lives in the parent and pure computation in helpers.
  - Push `if`/`match` **up** into parent functions.
  - Push `for`/iterator chains **down** into helper functions.
  - Keep leaf functions pure where possible; let the parent own state.

### Compiler Warnings

- The daemon compiles with `#![deny(warnings)]` (or equivalent `RUSTFLAGS=-D warnings`). All
  warnings are errors. Never suppress a warning without a documented reason.

## Performance

- Think about performance **at design time**. Back-of-the-envelope math before implementation
  catches order-of-magnitude mistakes that profiling cannot fix cheaply.
- Optimize in resource order: **network, disk, memory, CPU.** The hardware polling loop and SSE
  fan-out are the hottest paths; measure before micro-optimizing Tokio task overhead.
- **Count nested work.** A loop that rescans a window for every item reads `items * window` entries:
  7,200 history entries over a 600-slot window is over 4 million. Slide the window or carry state
  forward instead.
- **Batch work.** Amortize sensor reads, config writes, and SSE broadcasts. One syscall for 20
  channels beats 20 syscalls for one channel each.
- Be explicit. Do not rely on the compiler or Tokio runtime to do the right thing invisibly. If you
  need a specific thread pool, spawn it explicitly. If you need backpressure, implement it
  explicitly with bounded channels.
- Distinguish **control plane** (profile changes, config updates) from **data plane** (sensor
  polling, fan commands). The control plane can afford more overhead; the data plane must be
  predictable.
- In hot loops (e.g. `engine/` processors), extract the loop body into a standalone function with
  primitive arguments, not `&self`. This helps the compiler cache fields in registers and makes
  redundant computations visible.

## Developer Experience

### Naming

- `snake_case` for functions, variables, modules, files. `CamelCase` for types and traits. Follow
  Rust conventions.
- **Include units and qualifiers in names, sorted by descending significance:**
  - `temp_celsius_max` not `max_temp`
  - `duty_percent` not `duty`
  - `interval_ms` not `interval`
- Do not abbreviate unless the abbreviation is a well-known domain term (e.g. `rpm`, `pwm`, `nvml`).
  Prefer `temperature` over `temp` in struct fields.
- Use proper acronym capitalization: `NvmlDevice`, `HwmonSensor`, `SseEvent`, not `NVMLDevice`.
- When choosing related names, match character counts so they align in source:
  - `source` / `target` over `src` / `dst`
  - `current_duty` / `target_duty` align nicely
- When a function has a callback or helper, prefix it: `poll_sensors` / `poll_sensors_inner`.
- **Infuse names with meaning.** `channel_uid: UID` tells the reader what kind of value it is.
  `val: u32` does not.
- Order struct fields: data fields first, then type aliases, then `impl` methods.

### Function Ordering

- **`pub fn new` first.** When a struct has a constructor, it leads the `impl` block.
- **Then core logic and hot paths.** Functions central to the type's purpose, and anything on the
  data plane or per-tick path, sit above seldom-used helpers.
- **Auxiliary functions at the bottom.** Cluster infrequent setters, debug helpers, and rarely-used
  API methods at the bottom of the `impl`.

### Comments and Commits

- **Comments are the decision record.** Default to writing none. A comment earns its place only by
  recording a non-obvious decision and its why: an invariant, an ordering dependency, a hardware or
  kernel quirk, a rejected alternative, an issue reference. This covers `///` and `//!` too.
- **Never say what.** Do not restate names, types, or the next few lines, narrate steps, or label
  sections. Exception: each bit-level or offset calculation gets one short line saying what it
  computes and why.
- **Never record history.** "Previously", "now", and phase names belong in the commit message.
- **Never excuse a shortcut.** No `TODO`, `FIXME`, "for now", or "not ideal". Fix the code or open
  an issue. A workaround for an external bug is a decision record only when it names the cause.
- **Keep them true.** A change that invalidates a comment updates or deletes it in the same commit.
- **`unsafe` always gets one.** Document exactly why the block is sound.
- **Tests are named, not narrated.** The test name states the goal. Add a comment only for what the
  name and body cannot show: the bug it guards, why these numbers, the math behind an expected
  value.
- **Shipped docs are not comments.** `///` on `JsonSchema` types and API handlers becomes the
  OpenAPI spec; write it for the API consumer.
- Comments are sentences: capital letter, full stop (or colon if introducing code). End-of-line
  comments may be phrases.
- Write **descriptive commit messages** explaining why the change was made, not just what changed.
  The commit message is permanent; the PR description is not.

### Error Handling

- Use typed, structured errors (via `thiserror` or similar). Match on variants explicitly; do not
  stringify errors to pass them between layers.
- Return `Result` from functions that can fail due to operating errors (I/O, hardware, auth). Use
  `panic!`/`assert!` only for programmer errors (invariant violations).
- Simplify return types where possible. `()` beats `bool`, `bool` beats `Option<u64>`, `Option<u64>`
  beats `Result<Option<u64>, E>`. Each extra dimension at the call site multiplies the branches
  callers must handle.

### Off-By-One Errors

- **`index`, `count`, and `size` are distinct types.** Treat them as such:
  - `index` is 0-based; `count` is 1-based (`index + 1 == count` at the boundary).
  - `size` = `count × unit`.
- Use newtypes or at minimum named fields to prevent mixing these. A `ChannelIndex(usize)` cannot be
  accidentally added to a `ChannelCount(usize)`.
- Be explicit about integer division rounding:
  ```rust
  // Ceiling division, state intent clearly:
  let chunks = (len + chunk_size - 1) / chunk_size;
  // Or use a named helper:
  fn div_ceil(a: usize, b: usize) -> usize { (a + b - 1) / b }
  ```

### Dependencies

- coolercontrold has necessary dependencies (Tokio, Axum, serde, etc.). Do not add new dependencies
  casually. Ask: does this dependency justify its supply chain risk, compile time, and maintenance
  burden? Prefer implementing small utilities in-house over pulling in a crate for a single
  function.
- When a dependency is added, pin or document the minimum acceptable version and why.

### Formatting

- Run `cargo fmt` (via `make ci-fmt`) before every commit. Formatting is not negotiable.
- **Hard line length limit: 100 columns.** Trunk enforces this; do not fight it with `#[allow]`.
- 4-space indentation. Never tabs.
- Always add braces to `if`/`else` bodies unless the entire statement fits on one line. Prevents
  "goto fail" class bugs.

## Rust-Specific Patterns for coolercontrold

- **Async boundary hygiene:** Keep `async fn` at the API/repository layer. Pure computation and
  hardware math should be synchronous. Do not make a function `async` just because its caller is.
- **Prefer `moro_local::Scope::spawn` over `tokio::task::spawn_local` when a scope reference is
  available _and_ the spawn site is not itself inside an already-spawned task on that scope.**
  `tokio::task::spawn_local` requires the spawned future to be `'static`, which forces `Rc::clone`
  on every captured value. `moro_local::Scope::spawn` only requires the future to outlive the scope,
  so spawned tasks can borrow `&Rc<T>` instead of cloning. The main loop carries a
  `&'s Scope<'s, 's, Result<()>>` through `engine.process_scheduled_speeds`,
  `commander.update_speeds`, `fire_lcd_update`, and similar paths. Use the scope for top-level spawn
  sites (a sync function called from the scope's body before any await point) like those listed
  above.
- **Fixed fan-outs awaited in place use `join_all`:** when every task is known up front and awaited
  right there (one preload per device each tick), use `futures_util::future::join_all` or `join`
  instead of a scope. It borrows just as a scope does, but allocates once per call, where a scope
  allocates about six times plus three per spawn. Keep scopes for work spawned from a running body.
- **Nested-spawn caveat (moro_local 0.4.0):** `Scope::poll_jobs` holds `RefCell::borrow_mut()` on
  its `futures` field for the entire duration of `FuturesUnordered::poll_next`. Any task being
  polled in that scope that calls `scope.spawn` on the **same** scope panics with
  `RefCell already borrowed`. Creating a fresh `async_scope!` inside the polled task does not fix
  this, because awaiting the new scope blocks the caller; and nesting two scopes (sibling or
  parent/child) doesn't fix it because the outer scope's `borrow_mut` is still held while the inner
  scope's tasks are polled. For spawn sites that live **inside** a future that is itself spawned on
  the main-loop scope (e.g. `calibration::dispatch`'s deferred sustain task), use
  `tokio::task::spawn_local` with the necessary `Rc::clone`. Document the clone where it lands.
- **Actor pattern (`src/api/actor/`):** Messages passed through channels must have bounded queues.
  Document the expected queue depth and what happens when it fills.
- **Repository pattern (`src/repositories/`):** Each repository wraps a hardware access layer.
  Validate all data coming back from hardware before returning it up the stack. Hardware lies.
- **Engine processors (`src/engine/`):** These run on every tick. No allocations, no locks held
  across yields, no unbounded iteration. Assert loop bounds.
- **Config (`src/config/`):** Validate config at load time with explicit assertions on all fields. A
  config error caught at startup is cheaper than a panic at 3 AM.
- **gRPC/REST handlers:** Validate all inputs at the API boundary before passing into the engine or
  repositories. Do not let invalid external data reach business logic.
