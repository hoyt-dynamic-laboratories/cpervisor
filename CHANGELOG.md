# cpervisor — Changelog

## 2026-11-26
**0.3.14 — Never Fail Silently**
cpervisor is a lightweight, persistent agent harness built to make local AI inference accessible, even on modest hardware. It preserves the actual execution history of each turn, allowing work to continue rather than be reconstructed from the model's recollection. Designed to stay out of the machine's way, it prioritizes low overhead, accessibility, and a straightforward interface between the user and the model. This release packages the t5 release candidate as the first formal 0.3.14 release.


## 2026-11-22
- **0.3.13t5** — Made successful turns display `READY FOR INQUIRY` in ANSI 070 and reformatted `/help`, `/status`, and `/history` into readable ANSI 070 entries.
- **0.3.13t4** — Replaced the F4/bare-mode Predator display with `COLLATING` and refined Predator presentation in the main cockpit.
- **0.3.13t3** — Refined the locked splash and cockpit mockup, removed run-screen hints, integrated Predator into the wordmark, and standardized telemetry label/value colors.

## 2026-11-20
- **0.3.13t2** — Restored terminal-native reflow in bare mode and revised cockpit spacing, splash, prompt transition, and footer styling without modifying inference logic.
- **0.3.13t1** — Combined the new bare-terminal engine with the optional three-row cockpit and F4 mode toggle while preserving the underlying runner, HRS, and tools.
- **0.3.13t** — Prototyped native terminal streaming, scrolling, editing, paste, cancellation, and restoration as an alternative to application-owned transcript rendering.

## 2026-11-19
- **0.3.13s5** — Cleaned up F4 presentation by hiding end-of-turn `TURN STATS` outside accessibility mode, adding an input-focus cue, and restoring the normal splash divider color.
- **0.3.13s4** — Reduced UI and HRS overhead by caching prompt-editor layout, eliminating temporary sanitizer strings, and batching each HRS append into one write.
- **0.3.13s3** — Hardened CPU/redraw behavior by arming timers only when visible and needed, coalescing worker events, issuing partial editor frames, caching terminal dimensions, and incrementally reflowing streamed transcript text.
- **0.3.13s2** — Added the alternate F4 accessibility mode with F6 main/input focus, screen-reader-oriented startup/help behavior, suppressed cockpit animation in that mode, and end-of-turn `TURN STATS`.

## 2026-11-18
- **0.3.13r2** — Locked the 80-column cockpit to Rev.10 geometry and expanded Predator to the fixed 17-cell `|/-\|\-/|/-\|\-/|` pattern.
- **0.3.13r1** — Collapsed cockpit telemetry from three rows to two, removed the displayed `Gen` field, and realigned model, Predator, context, clocks, average speed, and live Tok/s.
- **0.3.13r** — Removed the redundant always-true `editor_follow_cursor` state and made resize directly keep the editor cursor visible.
- **0.3.13q2** — Returned mouse ownership to GNOME Terminal/Wayland, removed application mouse capture/selection handling, enabled terminal-native scroll/copy/paste behavior, and cached unchanged terminal rows to avoid redraw churn.
- **0.3.13q1** — Corrected UI colors so the `PROMPT` header uses ANSI 202 and `NOTICE` header/body use ANSI 214 without changing behavior.
- **0.3.13q** — Added metadata-only forensic accounting for every managed web attempt, including URLs, provider/backend, status, timing, byte counts, redirects, limits, and failure stage without logging response bodies.

## 2026-11-17
- **0.3.13p4** — Made the `Run` elapsed value use support ANSI 100 consistently instead of accent ANSI 202.
- **0.3.13p3** — Tightened cockpit spacing and color semantics by seating `Gen` against its value, fixing `Run` label/value colors, spacing Predator from the run clock, and keeping live editor text ANSI 070 while submitted prompts remain ANSI 202.
- **0.3.13p2** — Expanded Predator to nine cells, revised cockpit labels and state colors, and moved submitted prompts and displayed tool names to ANSI 202.
- **0.3.13p** — Centralized revision, tool definitions, and web limits into shared modules so runtime and generated tool inventory use one canonical source while adding the common untrusted-web-content rule.
- **0.3.13n** — Applied the `m` audit recovery hardening: isolated Python search parsing, locked and validated HRS startup, cached transcript layout, retained bounded HTTP diagnostics, centralized terminal sanitization, disabled curl globbing, and made cancellation observable before its log write.
- **0.3.13m** — Served as the first full-build audit baseline, exposing concrete security, cancellation, history-growth, terminal-output, web, and transcript-performance defects that drove the `n` recovery work.

## 2026-11-16
- **0.3.13b–l** — Individual deltas lost, rapid minor changes occurred during this phase.
- **0.3.13a** — Applied the color-lab v0.36 palette across the UI and replaced the ticker candidates with a nine-cell bidirectional Predator running at 333 ms per step, active in ANSI 196 and frozen dormant in ANSI 88.

## 2026-11-15
- **0.3.13** — Introduced the redesigned cockpit with aligned wall/run telemetry, compact footer, and four temporary Predator ticker candidates.

## 2026-11-08
- **0.3.12** — Aligned release identity, regenerated tool inventory, and removed obsolete tests, scripts, logs, and packaging leftovers without changing production behavior.
- **0.3.11** — Skipped this release number after an accidental development artifact used it.
- **0.3.10** — Reinstated canonical mechanical HRS capture and injection, completed the Predator wipe behavior, and established the stable `l-dopa` baseline.

## pre - 2026-11-07
- **0.3.9** — Removed automatic context compaction and restored verbatim system, user, assistant, and tool history.
- **0.3.8** — Removed the model-generated HRS handoff mechanism and its extra inference requests.
- **0.3.7** — Added wall/run clocks and the Predator ticker while retiring `patch` from the exposed tool inventory.
- **0.3.6** — Consolidated the build and revision notes and scrubbed build-tree clutter from release packaging.
- **0.3.5.1** — Added provider-triggered context compaction with a validated working-state summary and protected recent history and tool chains.
- **0.3.5** — Restricted model-facing HRS to the newest handoff and kept exactly one authoritative System message.
- **0.3.4.9** — Made shell exit codes and signals authoritative so failed commands no longer report success.
- **0.3.4.8** — Hardened search-engine redirect ownership and parsing while failing closed on unrecognized results.
- **0.3.4.7** — Split web discovery from URL retrieval and added ordered Brave, Bing, and Google fallback.
- **0.3.4.6** — Bounded handoff generation, hardened HRS file permissions, and prevented archive-name collisions.
- **0.3.4.5** — Introduced per-session HRS archives and post-answer model-generated handoff summaries.
- **0.3.4.4** — Made context occupancy depend only on exact provider telemetry rather than stale or estimated values.
- **0.3.4.3** — Read llama.cpp model and context metadata and exposed provider-neutral context information.
- **0.3.4.2** — Replaced hard-coded model selectors with configurable profiles chosen using `--profile`.
- **0.3.4** — Added native process-backed file/shell tools, managed web operations, and bounded subprocess execution.
- **0.3.31** — Expanded live token-rate and lifecycle telemetry with optional separate raw provider logging.
- **0.3.3** — Formalized `cpervisor.toml`, `instructions.md`, System-message ownership, and generated tool inventories.
- **0.3.2** — Stabilized application-mode text selection across reflow, dragging, scrolling, and resize.
- **0.3.1** — Centralized interactive and headless execution in `runner.rs` with typed engine events and authoritative completion logging.
- **0.3.0** — Graduated from one tool call to an iterative model/tool loop exposing six local tools.
- **0.2.06** — Added model-reported tokens per second and replaced F1/F2 workflow toggles with `/normal` and `/campaign`.
- **0.2.05** — Restored native terminal selection and paste and introduced F4 to switch mouse interaction modes.
- **0.2.04** — Improved editor input, counters, scrolling, selections, newline behavior, and mouse paste without changing Gate 2.
- **0.2.03** — Added `--help`, `--version`, and cleaner packaging while retaining both interactive and one-shot invocation.
- **0.2.02** — Made the terminal UI the default and hardened editing, scrolling, state display, and cancellation.
- **0.2.01** — Integrated the first working terminal UI onto the accepted single-tool engine.
- **0.2.0** — Completed the first provider-neutral `read_file` tool call, result injection, and model continuation.
- **0.1.3** — Isolated llama.cpp HTTP, JSON, and SSE handling behind a provider-neutral interface.
- **0.1.2** — Unified raw response capture and cancellation so streamed bytes and terminal outcomes remained auditable.
- **0.1.1** — Added persistent provider logs, explicit completion/failure states, and SIGINT cancellation.

## 2026-10-08
- **0.1** — “Hey, can this thing talk to llama?”: a tiny Rust program sent one prompt to a local llama.cpp server and streamed the answer.