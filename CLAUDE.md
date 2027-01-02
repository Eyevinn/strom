## Project Overview
- **Frontend** (`strom-frontend`): egui-based GUI that compiles to both native and WASM
- **Backend** (`strom-backend`): Axum server that can run the native GUI and serve the embedded WASM version

## Lessons Belong in the Repo
- When a bug, a review or a design discussion teaches something future work on Strom needs (a design that failed, a fix of the wrong kind, a step that let a bug through), write it down in this repo, in the same PR as the fix. Block rules go in `docs/BLOCK_GUIDELINES.md`, everything else here. The PR template's "Lesson" section asks for it.
- Do not keep project lessons in an agent's local memory. Local memory is read by one agent on one machine; other contributors, other sessions and the CI agents never see it. It is only for what is personal or local: someone's working preferences, their machines, hosts and ports. Before saving a lesson there, ask whether anyone else working on Strom would need it. If so, propose a rule here instead and tell the user.
- A rule states the decision, why (link the PR or issue that taught it), and how it is checked. Prefer a check nobody can forget, a guard test or a repo setting, over prose. Keep prose for judgement calls.
- This file is read in every session, and each rule dilutes the others. Add a rule only when the lesson will come back; a one-off belongs in the PR body.
- When a rule turns out wrong or too broad, change it here. Do not carve out the exception in local memory, and do not leave code that contradicts a rule: fix the code or fix the rule.

## Language
- All code, comments, commit messages, PR titles, PR descriptions, and documentation must be in English

## Security
- Always anonymize sensitive data (IP addresses, hostnames, credentials, internal server names) before including in commits, PRs, or documentation
- Use `example.com`, `192.0.2.x`, or placeholder values instead of real infrastructure data
- Never log, or show unasked in the GUI, a URI that can carry a secret as it is. SRT URIs go through `strom_types::srt_relay::redact_srt_uri` (logs) or `mask_srt_uri` / `strip_srt_uri_secrets` (GUI); every other URL, property value or flow through `backend/src/redact/` (`url`, `rtmp_url` for RTMP, `origin` where the path may be a key, `value`, `flow`, and `text` for free text such as a GStreamer error or a launch string), which hands SRT URIs to `redact_srt_uri` so that they have one set of rules. The SRT blocks once logged the relay passphrase at info level (SRT relay review on `feat/srt-relay`).
- What counts as carrying a secret in a URL: userinfo, the fragment, every query parameter, every path segment, and in an SRT URI also an authority that is not `host[:port]`. The rules show only what they can tell is not a key: listed path words and small numbers, listed RTMP application names, listed query keys with plain values. Everything else is masked, and masking too much beats leaking a key (maintainers on #1728; rules that hid only named parameters kept WHIP keys in paths and tokens in SRT queries, #1761). To show more, add to the list in `backend/src/redact/` or `redact_srt_uri` with a line in the tests; never turn a list of what is shown into a list of what is hidden. Guarded by the vectors in `backend/src/redact/tests.rs`.
- A new feature that brings its own credential or listener must be closed and safe with every setting at its default: an opt-in switch, a loopback bind, auth required for that feature. A setting an operator sets on purpose, such as a flag in an extra-flags variable, is theirs: do not add code that refuses it. At most, note the risk in the docs. This does not cover Strom's main API; whether its login is on by default is a separate question. Blocking an operator's flag protects nothing on a default install and only adds code and surprise (CEF debug port review, #879, #1235, #1246). Checked in review.

## Code Style
- Do not add emojis to log macros (`info!`, `debug!`, `trace!`, `warn!`, `error!`)
- If you find emojis in existing log rows, remove them. Emojis in UI icons are OK.

## GStreamer Pad Probes
- BUFFER probes fire on **every single buffer** in the pipeline — they are the hottest path in GStreamer. Never add a BUFFER probe without careful consideration.
- Inside a BUFFER probe callback: no Mutex locks, no heap allocations, no string formatting, no system calls. Use atomics and pre-computed values instead.
- Prefer `Instant::now()` over `SystemTime::now()` (Instant uses the vDSO fast path on Linux).
- For rate-limiting inside a BUFFER probe, use `AtomicU64` with `Instant`-based epoch offsets rather than `Mutex<Instant>`.
- EVENT_DOWNSTREAM probes (for caps detection, one-time setup) are fine — they fire infrequently.
- When reviewing or adding a probe, always ask: "Does this fire per-buffer or per-event?" and treat per-buffer probes as performance-critical code.

## GStreamer Pad Offsets
- `gst_pad_set_offset` on a pad that already carries data makes the pad send all its sticky events again before the next buffer: stream-start, caps and tags as well as the new segment. A video decoder downstream takes the repeated stream-start as a new stream, drains, and decodes gray until the next keyframe (#1325). Code that changes an offset mid-stream drops those repeats, as `ts_arrival_clock::ResentStickyFilter` does; `mpegtssrt_arrival_retiming_test` checks it for the SRT input.

## Actions That Follow a Ramp
- An action that must come after a volume ramp, such as setting `mute`, waits for the element's stream position to reach the end of the ramp and then move once more, not for a wall-clock timer. The position can equal the end while the buffer with the last of the ramp is still inside the element, and `mute=true` set then cut the fade off (#2015). The ramp is in stream time, and a busy machine processes buffers late: `volume` reads `mute` once per buffer, so an early toggle silenced the whole last buffer of a fade and stepped Main (#2015). Guarded by `mute_waits_for_a_late_fade_out` in `volume_ramp_test` and `a_mute_waits_for_the_position_to_move_past_the_fade` in `volume_ramp`.
- A ramp laid out from the element's position can be outrun: buffers pass `volume` while the keyframes are written, and a ramp shorter than a buffer is then gone, a step. A ramp that must not step (a gate opening, an unmute, an element's first ramp, a mute's fade-out) starts with a lead, and whatever follows it waits for its real end, not for its length from the write (#2086). A mute's lead is one mixer buffer, 10 ms, and more than that before a mute is a maintainers' decision (#2015). Guarded by `a_first_ramp_that_buffers_outrun_makes_no_step`, `a_first_mute_that_buffers_outrun_makes_no_step`, `a_later_mute_that_a_buffer_outruns_makes_no_step` and `a_gate_waits_for_the_end_of_a_first_ramp` in `volume_ramp`.

## GStreamer Object References in Closures
- **NEVER capture a strong reference (`clone()`) to a `gst::Pipeline`, `gst::Element`, or `gst::Bin` inside a signal handler closure** (e.g. `connect_pad_added`, `connect_element_added`, `connect("deep-element-added", ...)`). Elements own their signal handlers — capturing the pipeline or sibling elements creates a circular reference that prevents GStreamer from ever finalizing the pipeline. All OS resources (UDP sockets, threads, file descriptors) will leak on every pipeline restart.
- Use `WeakRef` (`ObjectExt::downgrade()`) instead, and `upgrade()` inside the closure. If upgrade returns `None`, the pipeline is already torn down — just return early.
- This also applies to `HashMap<String, gst::Element>` maps — never clone and capture the map; build a `HashMap<String, WeakRef<gst::Element>>` instead.
- A signal handler must not panic: a panic in a GObject callback unwinds across C and aborts the process, and every flow with it. Read signal arguments with `values.get(i).and_then(|v| v.get::<T>().ok())` and `emit_by_name`/`property` results with a checked `try_`/`get` form, never `unwrap()` or a typed `emit_by_name::<T>`/`property::<T>` whose type you have not checked: a wrong `T` panics (#1540, #1283).
- Find an element a deep-element-added handler sees by its factory (`element.factory().map(|f| f.name())`), not by an instance-name prefix. A bin may name its element anything (whipsink's webrtcbin is `whip-webrtcbin`), and a prefix test that matches nothing fails silently (#1357).
- The regression test `pipeline_lifecycle_test.rs` catches these leaks — it must always pass.
- `stop_flow()` in `state.rs` logs `ERROR` at runtime if a pipeline survives after drop — treat these as P0 bugs.

## GStreamer Versions
- **Target: GStreamer 1.28.** The Docker images ship it, and CI runs the full test suite on it on every platform (Linux, macOS, Windows).
- **Floor: GStreamer 1.22** (Debian 12 bookworm). CI builds Strom and runs a smoke test on it. The gstreamer-rs crates are built with the `v1_22` feature, which keeps newer API out at compile time.
- Code that needs API or behaviour newer than the floor checks the runtime GStreamer version and degrades or fails with a message that names the version it needs. Do not raise the `v1_*` feature for one block.
- Moving the target or the floor needs a stated reason in its own issue: a fix or feature we need, a supported distro going end of life. "A newer version exists" is not a reason. A change of either touches CI, the Docker images, `install.sh`, the Windows installer scripts, the `v1_*` Cargo features, the startup version warning, and the docs that name the versions. Move them together.
- A test that fails only on an old GStreamer because of an upstream bug fixed in the target is not a reason to raise the floor. Keep it out of the floor smoke set, and name the upstream fix.

## Upstream Findings
- When you find a bug or odd behaviour in GStreamer, a plugin, or another dependency (libsoup, nvcodec, ...), add an entry to `docs/UPSTREAM_NOTES.md` in the same PR that finds or works around it. It is data collection for whoever reports or fixes it upstream, not a commitment to do so.
- Fill in the fields the file lists: versions and platform, symptom, a simple repro, a hint at the cause, tests, upstream status, and links to the Strom issue or PR. Mark what is measured and what is a guess.
- Do not keep a Strom issue open only to remember an upstream problem. Move it to the file and close the issue.

## GStreamer Queues
- Leave `queue`, `queue2`, and `multiqueue` elements with default property values unless there is a documented latency requirement that justifies overriding them.
- Exceptions, each said and linked where the queue is created: a leaky queue (`leaky=downstream`) behind an `input-selector` source pad, to keep the selector's push lock out of a deadlock cycle (`docs/UPSTREAM_NOTES.md`, Switching); a leaky queue in front of a selector sink pad, so an input that is not selected, and so not read, cannot hold back the tee that feeds the other branches (on video it is short, three buffers, because it is only there to be dropped from; on audio it keeps the queue's default size, since a drop on the active path would be heard); a leaky queue with a time bound taken from the pipeline latency in front of a clock-synced sink (`udpsink sync=true` in AES67 Output, the SRT callers), since the sink holds the pushing thread for the latency and the queue must hold that much without dropping (`docs/BLOCK_GUIDELINES.md`, "Sinks That Block"; #926); a leaky queue at its default size on each audio mixer send to a return or aux bus, so a bus whose consumer stops taking sound drops only its own and does not silence Main (#1992); and `flush-on-eos` on an input queue, as the `compositor` block does. None is a latency tool: do not use one to hide a slow consumer.

## Block Guidelines
@docs/BLOCK_GUIDELINES.md

The block contract (what a block emits and accepts, memory formats, output block inputs) lives in that file, shared with human contributors. Follow it for every block change.

## Code Organization
- When working in or near a file that exceeds 1500 lines, proactively suggest splitting it into focused sub-modules (following the pattern used for `pipeline.rs` and `app.rs`)
- Each sub-module should have a single clear responsibility (e.g. construction, lifecycle, linking, properties)
- Check for large files with: `find backend/src frontend/src -name "*.rs" | xargs wc -l | sort -rn | head -20`

## Documentation
- **The code is the source of truth.** Do not write or maintain docs that describe how the code works, its design, or its implementation — that documentation always drifts.
- Repo docs (`docs/`) are for navigation only: what Strom is, what it can do, how to set it up, how to contribute, and how things fit together at a high level. Keep them there.
- Do not create code-describing / design / implementation docs at top level. Anything that explains internals belongs in `docs/archive/` with a disclaimer (or should not exist).
- Operator/usage guides (how to *use* a feature) may stay top-level, but carry the disclaimer: "Code is the source of truth — this may have drifted; read the code for the current implementation." Do not cite file paths in disclaimers (paths drift too) — just say "read the code".
- Doc filenames in `docs/` use `UPPER_SNAKE_CASE` (e.g. `DOCKER_GPU_SETUP.md`). Leave `README.md` and `.github/ISSUE_TEMPLATE/*` lowercase (GitHub convention).
- There is no committed roadmap. Ideas go in `docs/FEATURE_SUGGESTIONS.md` (an unordered "not a roadmap" list) or as GitHub Issues/Discussions.
- Strom is authored by Claude Code (AI), not hand-written by humans. We welcome issues, feature requests and ideas, and prefer a good issue (what is broken, a proposed direction, a test case) over a PR.

## Shared Types (`strom-types`)
- Before defining a new struct, enum, constant, or default value — always check if it already exists in `strom-types`. All new API-visible or shared types must be placed in `strom-types`, never directly in the backend. If you find a duplicate, move it to `strom-types`.
- `strom-types` must not depend on the backend, GStreamer crates, or other internal crates — only pure utility crates such as `serde` and `uuid`.

## Block IDs Are Only Unique Within a Flow
- A block instance id is unique inside its flow, not across the instance. Flows created through the API keep the block ids the client sends, so two running flows can both have a block called `mixer`. Only the flow id is unique.
- Never add a new key on the block id alone for anything global or shared across flows (registries, maps, caches, channel names). Key on the pair `(flow_id, block_id)`, as `MediaPlayerKey` and the vision mixer overlay registries do. State that lives inside one flow (a `PipelineManager`'s own maps) may use the block id.
- If you find existing code keyed on the block id alone, check whether that state is global (shared across flows). If it is, propose a fix or an issue for it, with the failure: what a second flow with the same block id breaks.

## API Contract
- Every new endpoint must have a `#[utoipa::path(...)]` annotation AND be registered in `openapi.rs`. Both are required — an annotation without registration does not appear in the schema.
- After changes to API types or endpoints, run the snapshot test (`cargo test --test it openapi_test`). If it fails, update `openapi.json` in the repo root intentionally — do not silently let the schema drift.
- `GET /health` is liveness only: it answers 200 `"OK"` while the process serves requests, whatever the GPU, storage, PTP or any dependency is doing. A non-200 makes whatever probes it restart the process and drop every flow, including flows that need nothing that failed (#1335, decided by the maintainers). Capability and dependency state goes in `SystemInfo` (`GET /api/version`), as `gpu_session` does, or in a separate readiness endpoint. Checked by `backend/tests/it/gpu_session_health_test.rs`.

## WebSocket Contract
- Any type referenced by a new `StromEvent` variant must have a `ToSchema` annotation (`#[cfg_attr(feature = "openapi", derive(ToSchema))]`). If the variant introduces new inner types, those need `ToSchema` too.
- Never modify an existing `StromEvent` variant (rename, change fields, remove) without treating it as an intentional breaking change. Breaking means breaking a released consumer. A variant that belongs to something new and unreleased has none: change it directly, say in the PR that the change is intentional, and do not add a parallel variant to keep an unused one stable (#1216).

## Tests
- A regression test must exercise the code it guards — it has to call the changed module, not rebuild equivalent behaviour inline. A test that reconstructs a pipeline topology by hand documents a bug; it does not stop the bug returning.
- A regression test must fail if the fix is reverted. If it hardcodes the fixed path (e.g. a `use_queues: true` flag with no failing counterpart), it is a demonstration, not a guard — say so in the PR body and explain why a real guard is not feasible.
- A new integration test file goes in `backend/tests/it/` as a module (`pub mod <name>;` in `tests/it/main.rs`), so `strom` is linked once and the tests run in parallel. Give a file its own `[[test]]` target in `backend/Cargo.toml` only when it changes process-global state (a stand-in element under a real name, a removed or re-ranked factory, a log handler that counts every critical) or aborts or exits the process (a watchdog, #1422) when the bug it guards comes back (a panic in a GObject callback, #1283), and say why next to the target. `test_layout_test` refuses `process::exit` and `process::abort` in `tests/it/`. Every test must call `gst::init()` itself, not count on another test in the process having done it, and registers statically linked plugins through `common::init_static_plugins()`, never with a plugin's own `plugin_register_static()`: two threads registering one plugin at once fail.
- A test never puts a file path in a `gst::parse::launch` string. It names the element and sets `location` as a property, because a Windows path does not survive the launch-string parser (#1434, #1480). Checked in review.
- A test that starts a listener on a port it picks takes the port from `common::listener_port()`, never from binding port 0 and dropping the socket. Port 0 hands out ephemeral ports, which every test running beside it draws from too, and the listener then fails to start (#1681), or another test's requests arrive at it (#1711). A TCP listener takes `common::tcp_listener_port()`; a port with nothing listening is a fixed one, such as `127.0.0.1:9`. `no_test_keeps_only_the_number_of_a_port_zero_socket` in `test_layout_test.rs` fails for a file in `tests/it/` that does it; tests with their own target are checked in review.
- A test that requires a GStreamer element must be able to run in CI. Tests that skip on a missing element pass green and guard nothing, so check the package lists of the CI images (`.github/ci-images/`) and the build jobs in `.github/workflows/ci.yml` before relying on one, and add the missing package in the same PR.
- Exception to the rule above: an element CI cannot have (NDI SDK, a DeckLink card, ASIO) does not hold a fix back. Test the block's own logic with a stand-in, such as its input adaptation into a `fakesink` in place of the hardware sink, and say in the PR body that CI does not run the real element (#969).
- A test of code that reads or rewrites video timestamps feeds it video with B-frames. x264enc with `tune=zerolatency` or `speed-preset=ultrafast` makes none (an explicit `bframes` set after the `ultrafast` preset still gives B-frames), and PTS that never step back hid a bug in the MPEG-TS arrival retiming: B-frames went out at the wrong time and video drifted behind audio (#1265).
- A test that waits for media before asserting waits for everything the assertion reads: every output, and as many buffers as it needs. A wait in the replay `audio_tracks` test looked at the track pads but not `audio_out`, and the sum check after it found 4 shared buffers where it needs 5 (#1696). Checked in review.
- A frame-rate or timing floor inside a functional test is relaxed per platform (`cfg!(target_os = ...)`, with the measured value and the issue in a comment) rather than skipping the whole test, and every `skip_known_ci_failure` call names in its comment the CI platforms where the test still runs. A skip on a slow runner hides the checks the test exists for (#1490). Checked in review.
- A test in `backend/tests/it/` that creates an SRT element (building an SRT block is enough; no socket needs to open) carries `#[serial_test::serial(srt)]`, one key for all of them. Run side by side in the one process, libsrt sockets failed on macOS (`srtsrc` start: "Invalid socket ID", #1336; `srt_cleanup()` running while another element starts, `docs/UPSTREAM_NOTES.md`, #1756). `every_srt_test_is_serialised` in `test_layout_test.rs` fails for a test in a file that names `srt://`, `srtsrc`, `srtsink`, `builtin.mpegtssrt` or `builtin.efpsrt` without the key; a test that creates no SRT element is listed there with its reason.
- A test in `backend/tests/it/` that creates a GL or EGL context, including through `strom::gpu::detect_gpu_capabilities()`, carries `#[serial_test::serial(gl)]`, on the CPU backend too. A test with several keys has one attribute line per key, `gl` first. Run side by side in the one process, Mesa's EGL races: GL context creation failed or crashed on the Linux runner (#1095, #1602, #1643, #1646). `every_gl_probing_test_is_serialised` in `test_layout_test.rs` fails for a test in a file that can reach the probe without the key; a test that does not probe is listed there with its reason, and a new shared helper that probes is added to its `probes_gl`. A GL context created some other way is checked in review.
- A skip or diagnostic line a test prints must reach the CI log of a passing test: libtest captures `println!`/`eprintln!`, so write it with `writeln!(std::io::stderr(), ...)` (`skip_notice` in `backend/tests/common/mod.rs`). With `eprintln!` the log shows only `... ok` and a skip looks like a pass (#1528).
- An awaited call in an integration test has a deadline and names itself on timeout: a test that stalls holds its serial lock and ends only when the whole binary is killed, with no sign of the call (#1339). The stinger rig has `bounded`/`within` in `tests/common/stinger.rs`. A blocking call with no timeout (`set_state`, a block build) cannot be awaited with one: run the scenario under `run_bounded` in `tests/common/bounded.rs`, which names the stage it is stuck in (#1653).
- A test that bounds audio frame timing pins the audio rate with a capsfilter (`audio/x-raw,rate=48000`). `audiotestsrc` with no caps fixates to 44.1 kHz, where an AAC frame is about 2090 ticks at 90 kHz and not 1920, and a bound written for 48 kHz fails on some runs (#1579).
- A new test of timing-sensitive WHIP/WHEP/ICE or stall-recovery behaviour repeats its cycle on fresh pipelines inside the test (30 times, short bounds, about 2 minutes), and the PR body shows every run of both `Check (Linux)` test jobs (`Check (Linux)` and `Check (Linux, lib and own-process tests)`) on the head green. The first #906 fix merged on one green run of a test that then failed 4 of 6 runs and was reverted (#1515, #1521). A test that cannot repeat says so in the PR body.
- State in the PR body which tests you actually ran, and which were skipped or not run. "CI is green" is not the same as "the new test executed".
- Write the PR body from `.github/PULL_REQUEST_TEMPLATE.md`. `gh pr create --body` and `--body-file` skip the template, so read it first.

## Dead Code
- Never use blanket `#![allow(dead_code)]`. Each case must be handled individually. Never use `#[allow(dead_code)]` in `strom-types`.
- For target-specific code (e.g. only used in WASM or only in native), use `#[cfg(target_arch = "wasm32")]` or `#[cfg(not(target_arch = "wasm32"))]` — not `#[allow(dead_code)]`.
- `#[allow(dead_code)]` is acceptable only for serde deserialization fields or event data fields that mirror the backend but are not yet displayed in the UI.

## Build
- Always build with `cargo check`, `cargo build`, or `cargo run` — never use the `-p` flag
- Build from the workspace root
- For focused frontend/GUI work, use `trunk serve` in the `frontend/` directory for a fast iteration loop — avoids full WASM compilation and server restart on every change. Work against `trunk serve` for visual fixes, then verify against the full backend when done.

## Static Files
- Static files (HTML/JS/CSS in `backend/static/`) are embedded at compile time via rust-embed
- Editing static files requires `cargo build` + server restart to take effect
- Bump the version number in the HTML after changes so the browser-loaded version can be verified
- A page that loads `whep.js` or `whip.js` loads `/static/webrtc.js` before it: they call its globals, and the Replay page showed no video without it (#2035). Guarded by `backend/static/tests/page_scripts.test.js`.

## Process Management
- Before starting the server or any test process, check if it is already running (`ps`, `curl`, log grep)

## Troubleshooting

### GUI Issues
1. Add logging to `strom-frontend`
2. Recompile and restart the backend. In native GUI mode (default), the backend log shows the full application log

### Pipeline Errors and Segfaults
- Use `GST_DEBUG` and `GST_DEBUG_FILE` for GStreamer logs
- Use config logging in `.strom.toml`, set level to `debug` or `trace`, then monitor the log file
- See `/docs` for segfault troubleshooting
- Do not suggest blacklisting elements when troubleshooting segfaults
