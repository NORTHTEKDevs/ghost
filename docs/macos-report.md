# Ghost on a real Mac: first build report

You wrote in `docs/macos-build.md`: "run `cargo build --workspace` on the Mac
and report what happens." This is that report. Everything below was run, not
inferred. Anything that was not run is marked **UNVERIFIED**, with what would
prove it. Negative results are kept in.

Done by Mark Kasdorf with Claude Code. Rebased onto upstream
`main` at `18936d6` (it had moved two docs commits past `1b4753b`). Pushed only
to a personal fork, `marklkasdorf-del/ghost`, branch `macos-support`; nothing
was opened or sent against `NORTHTEKDevs`. Revision 2 (10 Dec): adds the CI
proof (section 3.2), the root cause of the first-action latency (section 4.1)
and a self-review (section 10).

## 1. Environment

| | |
| --- | --- |
| Mac | Apple M1 Max, macOS 26.6.2 (25G83), Apple Silicon |
| Xcode / Swift | Xcode 26.2 (17C52), Swift 6.2.3 |
| Rust | rustc / cargo 1.100.1 stable (installed with `rustup`, `--profile minimal -c clippy`) |
| Chrome | Google Chrome 145.0.7632.117 in `/Applications` |
| Repo | `NORTHTEKDevs/ghost` at `1b4753b` ("fix(act): background click ladder ...", #49), shallow clone, version 0.24.8 |
| Second Mac | macOS 27.0.1, arm64, reached over ssh; used only for one live re-run (section 6). No settings were changed on it. |

Permissions on the build machine, read with `AXIsProcessTrusted()` and
`CGPreflightScreenCaptureAccess()` (see section 5): Accessibility granted,
Screen Recording granted, to the app that launched the shell.

## 2. Commands and results, in order

### 2.1 Before any change

| Command | Result |
| --- | --- |
| `cargo build --workspace` | **FAILED.** `could not compile ghost-session (lib) due to 16 previous errors`. 21.5 s wall, failed partway. |
| `cargo test --workspace` | **Could not run**: `ghost-session (lib test)` fails to compile for the same reason. |
| `cargo clippy --workspace -- -D warnings` | **FAILED**, same compile errors. |

The 16 errors, all in `crates/ghost-session/src/session.rs` (E0425 unless noted):

```
:1525  capture::capture_window_encoded         :2193/2198/2202 uia::tree::ensure_foreground
:1536  ocr::find_text_in_window                :2205, :2637    uia::tree::restore_if_hidden
:1855  uia::tree::list_hidden_windows          :2674, :2967    uia::patterns::is_interactive_control
:1883  uia::tree::set_window_state_hwnd        :2949           uia::patterns::UIA_E_ELEMENTNOTAVAILABLE
:2183  system::window_pid                      :2975, :2995    uia::patterns::role_name
:928   no method `collect_in_hwnd` on UiaTree (E0599)
```

Cause: `ghost-macos` mirrored the module tree and the functions it knew
`ghost-session` called, but not these. Your doc listed "`ghost-session` itself
compiling for macOS" as the thing that could not be verified from Windows. It
did not compile.

### 2.2 Fixes, one failure at a time

Each fix was the smallest change that made the next failure appear or go away.
Commit 1 (`macOS: make the workspace build, test and lint clean on a real Mac`).

| # | Failure found | Change | Why |
| --- | --- | --- | --- |
| 1 | The 16 errors above | `ghost-macos`: added the 11 missing items. `capture_window_encoded`, `find_text_in_window`, `collect_in_hwnd`, `set_window_state_hwnd`, `ensure_foreground` return `CoreError::Unsupported`. `list_hidden_windows` returns an empty list and `restore_if_hidden` returns `false` (same as ghost-linux; macOS has no hidden desktop to report). `window_pid` returns `0`, the existing "none" sentinel. `role_name`, `is_interactive_control`, `UIA_E_ELEMENTNOTAVAILABLE` copied from ghost-linux. `WindowState` derives `Clone, Copy, PartialEq, Eq` (session.rs:1883 uses it twice). | CONTRIBUTING: engines mirror each other's module tree; unsupported is an explicit error. |
| 2 | `cargo test`: 3 `shell::session_tests` fail with `failed to start persistent shell: No such file or directory` | `shell.rs`: the bash driver, `default_shell()`, the warm-spare path and the "supported shells" message were gated on `target_os = "linux"`, so macOS tried to spawn `powershell`. Changed those 6 gates to `unix`. | `ghost_shell` is supposed to work on macOS (your doc says so). It did not. |
| 3 | Same 3 tests now fail with `refused to run the shell, the emergency stop could not reach it: could not read the shell's start time` | `shell.rs`: the Unix stop-kill group tracker (`mod platform`, `#[cfg(unix)]`) reads `/proc/<pid>/stat`, which does not exist on macOS, so it failed closed and refused every shell. Added a macOS reader using `proc_pidinfo(PROC_PIDTBSDINFO)` and `proc_listallpids` (new macOS-only dependency `libc` on `ghost-session`). Same contract: (pgid, start time), reused-pid detection by start time. Linux code path untouched (`#[cfg(target_os = "linux")]`). | Failing closed was correct. The missing piece was a macOS process-table reader. |
| 4 | 2 tests still fail | Test helpers `sleep_then_q()` / `sleep_one_second()` returned PowerShell syntax unless `target_os = "linux"`. Changed to `cfg!(unix)`. | Test helper bug, same cause as #2. |
| 5 | `clippy -D warnings`: `LABEL_REACH` and `following_editable` dead code in `value_target.rs`; unused import `ghost_macos::*` in `ghost-http/src/main.rs`; unused test helpers in `shell.rs` under `--all-targets` | `#[cfg_attr(target_os = "macos", allow(dead_code))]` at first (removed again in section 3 once macOS had a real tree walk); dropped the macOS re-export in `ghost-http` (its only use is `system::dpi`, which does not exist on macOS); gated two Linux-only test helpers. | Warnings are errors in CI. |
| 6 | `ghost_browser_launch` -> `no Chrome or Edge installation found` with Chrome installed | `ghost-browser/src/launch.rs`: on macOS also look in `/Applications/<Browser>.app/Contents/MacOS/` and `~/Applications` for Chrome, Chromium, Edge, Brave. `locate()` takes the browser name now. | Browsers on macOS are app bundles, not on `PATH`. |

After commit 1:

| Command | Result |
| --- | --- |
| `cargo build --workspace` | **passes** |
| `cargo test --workspace` | **704 passed, 0 failed** |
| `cargo clippy --workspace -- -D warnings` | **clean** (also clean with `--all-targets`) |

### 2.3 Running the binaries (after commit 1, before the engine slice)

| Check | Result |
| --- | --- |
| `ghost --help` | works; help text still says "UI Automation on Windows, AT-SPI on Linux" (not changed). |
| `ghost doctor` | `platform FAIL: Ghost's engine supports Windows and Linux; macOS is not implemented`, exit 1. Hard-coded in `doctor.rs`, not a measurement. |
| `ghost list-windows`, `describe`, `click`, `type`, `screenshot` | each returned the explicit error: `'list_windows' is not implemented on macOS yet (needs AXUIElementCopyAttributeValue ...); see docs/macos-build.md`. No fake success anywhere. This matches your prediction. |
| `ghost_shell` through `ghost-mcp` over stdio | **works** after fixes 2-4. One-shot: `hello from Darwin arm64` / `26.6.2`, 17 ms. Persistent session open / send / kill: `/tmp`, `bash`, exit code 0, 5 ms per send. |
| CDP browser through `ghost-mcp` | **works** after fix 6. `ghost_browser_launch` headless 0.4 s; opened `http://127.0.0.1:8765/`; `ghost_tab_type` + `ghost_tab_click` + `ghost_tab_eval document.title` returned `INV-2041 Approved`; `ghost_tab_screenshot` returned a PNG. Note: `data:` URLs are refused by design ("tabs navigate only to http://, https:// or about:blank"), so a local `http.server` was used. |

Side effect worth knowing: `ghost_browser_launch` reports `dies_with_server: false`,
and the headless Chrome processes outlived the MCP server. I killed them by hand
(they carry `ghost-browser-profiles` in their command line). Whether the orphan
sweep reaps them on the next server start was not checked: **UNVERIFIED**.

## 3. What the doc predicted vs what happened

| `docs/macos-build.md` said | What happened |
| --- | --- |
| Needs Xcode CLT for `ring` / `blake3` native build scripts; "should be a non-issue" (UNVERIFIED) | **Confirmed.** `ring` and `blake3` built first try with Xcode installed. |
| Minimum rustc 1.75+ (UNVERIFIED) | Not tested at the minimum; built and passed on 1.100.1. Still UNVERIFIED for 1.75. |
| Lists the crates that succeed (`ghost-platform`, empty `ghost-core`, ...) | **Confirmed**, all compiled. |
| "`ghost-session` itself compiling for macOS" could not be verified from Windows | **It did not compile.** 16 errors (2.1). The `ghost-macos` API-surface test had proven the engine's own surface, not the surface `ghost-session` actually calls. |
| "Expect: browser automation (CDP) ... to work" | **Wrong as shipped.** Chrome was not found: no macOS install paths. Worked after fix 6. (Setting `GHOST_BROWSER_PATH` would probably have worked: not tested, UNVERIFIED.) |
| "Expect: ... `ghost_shell` to work" | **Wrong as shipped.** Tried `powershell`, then failed closed on a missing `/proc`. Worked after fixes 2-4. |
| "Expect screen automation NOT to work ... explicit 'unsupported on macOS' error" | **Confirmed**, for every command tried (2.3). |
| `ghost doctor` | Not mentioned in the doc; it reports a hard `FAIL` on macOS. Replaced with real checks in section 3.1. |
| "Real, multi-week Objective-C FFI work" | A first vertical slice took one session, in plain C FFI with no Objective-C at all (the Accessibility API is a C API). The long tail is still real: section 8. |

## 3.1 The first native slice (commit 2)

Implemented in `crates/ghost-macos`, same module tree, same signatures, same
`ElementDescriptor` shape. Windows and Linux are untouched (the new
dependencies are `[target.'cfg(target_os = "macos")']`).

| Piece | What it does | File |
| --- | --- | --- |
| AX wrapper | `AXUIElement`: windows, children, role/title/description/value/frame, enabled, focus. Raw FFI to ApplicationServices plus `core-foundation`. Every failure keeps its raw `AXError` code. `kAXErrorAPIDisabled` produces a message naming the permission to grant. | `src/uia/ax.rs` |
| Discovery | `find_by_name/role` (exact name beats substring, interactive control beats a label with the same name), `*_in_hwnd`, `find_all_in_hwnd`, `collect_in_hwnd`, `describe_screen(_fast)`, `collect_text`, `element_from_point`. Roles map into the shared UIA control-type id space. Window handles are interned `AXWindow` elements (like ghost-linux's AT-SPI handles). Walks are capped at 6000 nodes per window. | `src/uia/tree.rs`, `element.rs` |
| Act | `invoke` = `AXPress`. `set_value` = `AXValue` write, refused if the attribute is not settable. No CGEvent fallback: an element without `AXPress` returns `Unsupported`. | `src/uia/patterns.rs` |
| Verify | Nothing new was needed. `ghost-session`'s own act-then-verify (re-read the control, diff the screen) runs on top. `set_value` returning `Ok` means the OS accepted the write, not that the control shows it; the comment in the code says so. | (existing) |
| Windows | list / focus (`AXRaise`, `AXFrontmost`) / minimize / restore / zoom / close, `foreground_window`, `window_rect`, `window_pid`, `cursor_pos` (CGEvent location, needs no permission). | `tree.rs`, `system/window.rs` |
| Capture | `capture_screen`, `capture_screen_region`, `capture_region_raw`: `CGDisplayCreateImage` of the main display, BGRA to RGBA, crop in points (scaled), downscale, PNG/JPEG. Deprecated API, used because it is synchronous and needs no Objective-C runtime. | `src/capture/display.rs`, `screen.rs` |
| `ghost doctor` | macOS arm: Accessibility trusted? Screen Recording granted? Replaces the hard FAIL. | `ghost-cli/src/doctor.rs` |
| Capability claim | `ghost-platform`'s macOS entry flips from `functional: false` / empty to partial, listing only the six features the live suite exercises. The test `macos_is_still_a_scaffold` became `macos_claims_only_what_the_live_suite_verifies`, which also asserts the features NOT claimed. | `ghost-platform/src/lib.rs` |
| Still `Unsupported` | CGEvent mouse and keyboard, clipboard, `capture_window_*`, marked captures, OCR, AX event subscription. | unchanged |

## 3.2 Cross-platform proof (your CI, on my fork)

Your workflows, unmodified, run on `marklkasdorf-del/ghost`. `ci.yml` only
triggers on push to `main` or on a pull request, so the runs below are
pull requests **inside my fork** (nothing against your repo). Baseline = an
empty commit on upstream `18936d6`, no macOS changes at all.

| Workflow / job | Our branch, final code (run) | Upstream baseline (run) |
| --- | --- | --- |
| `CI` Test + Release build (windows-latest) | pass: https://github.com/marklkasdorf-del/ghost/actions/runs/48620031597 | pass: https://github.com/marklkasdorf-del/ghost/actions/runs/48617638371 |
| `Linux` build+unit, live suite, Fedora, installer, release | pass: https://github.com/marklkasdorf-del/ghost/actions/runs/48620031365 (and the push run https://github.com/marklkasdorf-del/ghost/actions/runs/48620016739) | pass on re-run: https://github.com/marklkasdorf-del/ghost/actions/runs/48617638143 |

Two flakes, both recorded, neither in our code:

* **First Windows run of this branch failed**, run
  https://github.com/marklkasdorf-del/ghost/actions/runs/48616385824:
  `emergency_stop_shell` ... "could not put the shell in the stop job: Access
  is denied (0x80070005)". Re-running only the failed job on the same commit
  passed. My diff changes nothing that Windows compiles in that path
  (`cfg(unix)` arms only). Honest limit: I did not find the cause, only showed
  it is not deterministic. If it recurs on `main` it is worth a look at job
  nesting on the runner image.
* **First Linux baseline run failed in `Installer script`**: `apt` on the runner
  could not locate `at-spi2-core` / `dbus-x11` (runner package mirror). Re-run
  passed.

Windows and Linux CI also compile the whole workspace with my changes, which
`cargo check --target` from the Mac could not do (section 7, old note): that
note is closed. Note for your `cargo` version: current cargo prints
`unused dependency` warnings for several crates, including `ghost-macos`'s
`thiserror`/`tokio` and `ghost-cache`, `ghost-core`; they are pre-existing and
only warnings, so I left them.

The macOS tests that need a desktop and the Accessibility grant are not in CI:
GitHub macOS runners cannot be granted TCC. The workflows were not modified.

## 4. Measured results (live, real desktop)

Target: `crates/ghost-macos/testapp/InvoiceApp.swift`, a 50-line AppKit app
that mirrors your README demo: an `Invoice` field, an `Approve` button, an
`Approval status` label. Approve with an id sets the status to `Approved
<id>`; Approve with the field empty sets `Error: invoice required`. Compiled by
the test with `swiftc`. (I did not use TextEdit: driving it would have meant
opening and editing a document on the owner's machine; a throwaway app has no
such side effect.)

Run: `cargo test -p ghost-macos --test live_ax -- --ignored --nocapture --test-threads=1`

Engine level (the test acts, then re-reads from a **fresh** element lookup, not
from the handle it acted on):

| Measurement | Result |
| --- | --- |
| Discovery of the window | 5 interactive elements: `edit Invoice`, `button Approve`, and the Close / Zoom / Minimize buttons, with rects and `enabled` |
| Type (`AXValue` set) then re-read | **20/20 verified** (also 10/10 and 5/5 in other runs); median 8.7 ms, p95 22 ms |
| Press (`AXPress`) then poll the status field | **20/20 verified**; median 114.5 ms, p95 118 ms. This number is mostly four element lookups (about 100 ms), not the press. |
| Foreground window and real pointer, before vs after the 20 iterations | unchanged / unchanged. **Weak evidence by itself**: the app was already frontmost. See the next row. |
| Background dispatch: two copies of the app launched, so copy B is frontmost; act on copy A (behind it) | type verified, press verified; foreground pid before = after; pointer unchanged. This is the real focus test. |
| Negative control 1: press Approve with the field empty, ask "did it say Approved?" | **`verified = false`**; the status really read `Error: invoice required`. The verifier does not rubber-stamp. |
| Negative control 2: `set_value` on the read-only status label | `Err(Unsupported ... AXValue is settable ...)`, status unchanged. Never `Ok`. |
| Screenshot, main display | 1.8 MB PNG, 1.2 s, PNG magic verified. Needs Screen Recording; the test asserts the permission first, because without it macOS returns wallpaper, not an error. |

Through your own tool layer (`ghost-mcp` over stdio, the same JSON a client
would see), against the same app:

| Call | Result |
| --- | --- |
| `ghost_act type name=Invoice text="INV-2041 Approved"` | `ok: true, source: "uia", verified: true`, `verification: {changed: true, foreground_ok: true}` |
| `ghost_act click name=Approve` | `verified: true` |
| `ghost_assert value-contains name="Approval status" text="Approved INV-2041"` | `passed: true`, `value: "Approved INV-2041 Approved"` |
| `ghost_assert ... text="Approved INV-9999"` | `ok: false`, `assert failed ... actual="Approved INV-2041 Approved"` |
| Latency, steady state | type 0.46-0.48 s, click 0.57 s |
| Latency, first two actions in a fresh server | **Was 5-6 s each; fixed, root cause in 4.1.** Now 0.45 s (type) and 0.55 s (click) from a fresh server. |

### 4.1 The 5-6 s latency: root cause, measured

My first guess (AX messaging timeout, app activation, `AXEnhancedUserInterface`,
a lazy AX tree on first query) was wrong on every count. Method: `sample` of the
running `ghost-mcp` during the slow call, then a per-window timer around the
walk (since removed).

* The time is in `UiaTree::find_by_name`, which walks **every window of every
  GUI app** (`windows_all`). The profile showed 4 s of `mach_msg2_trap` under
  `ax::walk`: AX IPC to other apps.
* Per window (from the timer, fresh server): about 80 window walks, all under 130 ms,
  except one Finder window ("Applications", 1377 nodes) at **3.35 s** and
  **3.10 s** in the two slow calls. About 2.4 ms per node, about 5 AX calls per
  node.
* It is not "the first two actions of a fresh server". It is the first lookup
  of each *distinct* element: `type name=Invoice` and `click name=Approve`.
  From the third call on, the session's locator cache answered, so no walk. The
  same server with the same calls a second time is fast for all five.
* The bug: `ghost-session` calls `find_by_name_fast`, whose contract in
  `ghost-core` and `ghost-linux` is "foreground window first, then the whole
  desktop". The macOS `_fast` functions I wrote delegated straight to the full
  walk. The target app was frontmost and its window was in the list, but the
  search collects up to 64 matches across all windows to rank them, so it
  never stopped early.
* Fix (`uia/tree.rs`): `find_by_name_fast` / `find_by_role_fast` search the
  focused window first and fall back to the full walk, as the other engines do.

| Call (fresh `ghost-mcp`, InvoiceApp frontmost, one large Finder window open) | Before | After |
| --- | --- | --- |
| `ghost_see` | 1.5 s | 1.4-1.5 s (unchanged, one full-window describe) |
| `ghost_act type` (first) | 5.31 s, 4.66 s | 0.45 s, 0.46 s |
| `ghost_act click` (first) | 5.25 s, 4.50 s | 0.57 s, 0.53 s |
| second type / click | 0.45 s / 0.54 s | 0.43-0.47 s / 0.52-0.53 s |

Proof it stays fixed: `fast_lookup_does_not_walk_other_apps` freezes a
background copy of the app with SIGSTOP. The foreground-first lookup returns in
**11 ms**; with the fix removed the same test fails at **5752 ms** (it waits on
the frozen app). Remaining weakness, not fixed: the *fallback* full walk is
still slow on a busy desktop, and a hung app costs about 5.7 s per fallback
(the 1.5 s AX timeout does apply to child elements: a `name()` read on a
frozen app's element took 7.5 s, five attribute calls at 1.5 s each, then
returned empty rather than hanging).

## 5. Permissions: exactly what is needed, for what

macOS attaches TCC grants to the **responsible app** (the terminal or MCP host
that launched the process), not to the `ghost` binary.

| Permission | Needed for | If missing |
| --- | --- | --- |
| Accessibility (System Settings → Privacy & Security → Accessibility) | everything under `uia`: discovery, `AXPress`, `AXValue`, window ops, `foreground_window` | Ghost asks once with `AXIsProcessTrustedWithOptions` (`kAXTrustedCheckOptionPrompt`). If still untrusted, the error names Accessibility, that settings path, and the host app to enable. Tests, CI, SSH and headless sessions do not ask. `GhostSession::new()`, `ghost_shell` and the CDP tools still work, because setup makes no AX call. |
| Screen & System Audio Recording | `capture_screen*`, screen-delta verification, `ghost_screenshot` | Ghost checks `CGPreflightScreenCaptureAccess` and, when it is false, calls `CGRequestScreenCaptureAccess` once per process (same suppression). If the grant is still missing, capture returns `CaptureFailed` instead of wallpaper. `ghost doctor` asks for both grants up front. |
| Nothing | `cursor_pos`, `CGWindowList` pid discovery, `ghost_shell`, CDP | |

Ghost does not try to get around either. Whether the grants survive a rebuilt
unsigned `ghost` binary does not matter (they belong to the terminal);
**UNVERIFIED**: whether they behave the same when `ghost-mcp` is launched by an
MCP host app instead of a terminal.

On this machine both were already granted to the launching app, so the live
results above are real, not simulated.

## 6. Second Mac (macOS 27.0.1, over ssh)

I copied the test binary and the prebuilt test app to `/tmp` over `scp`, ran
the live tests, and deleted both. No settings were touched.

| Test | Result |
| --- | --- |
| `discovers_acts_and_verifies_on_an_appkit_app` (N=5) | pass: type 5/5 (median 15 ms), press 5/5 (median 117 ms), both negative controls correct, pointer unchanged |
| `acts_on_a_background_window_without_moving_the_foreground` | pass: type and press verified, foreground pid unchanged, pointer unchanged |
| `captures_the_screen` | **fail, as designed**: Screen Recording is not granted to the ssh session, so the test refuses to treat a wallpaper-only image as a screenshot. |

So the AX half works on macOS 27.0.1 as well. The test binary was built on
26.6.2; building on the Air itself is **UNVERIFIED**.

## 7. What is still UNVERIFIED (not hidden)

- **Any Apple app (act, verify).** I tried and could not close this; see
  section 9. Not run: TextEdit, Calculator, Safari, Finder, SwiftUI, Catalyst,
  Electron. Electron and Chromium need accessibility switched on per process:
  the engine now sets `AXEnhancedUserInterface` (and tries
  `AXManualAccessibility`) after a missed search in a Chromium or Electron
  window. Chrome 145 is proven (18 of 18 fields found); Electron is
  **UNVERIFIED**.
- **`AXValue` set is not the same as the app having received an edit.** The
  label shows the text and the AX re-read matches, but an app that validates on
  key events may not have seen a keystroke. The screen-delta check in
  `ghost-session` is the second witness; the live app has no such validation.
- Retina / multi-display coordinates: capture crop scales by main-display
  pixel/point ratio; only one display was tried.
- The *fallback* full-desktop walk on a busy desktop: measured once (80 windows,
  one 1377-node Finder window = 3.3 s; a frozen app = 5.7 s). The foreground
  path avoids it, the fallback is unchanged. Not optimized.
- The interned window-handle table is never pruned: one retained reference per
  distinct window ever seen. Documented in the code. A 900-iteration loop of
  lookups, reads and writes against one app held RSS flat (12.6 to 12.7 MB), so
  there is no per-call leak; the table growth over days is **UNVERIFIED**.
- Windows and Linux: `ghost-macos` and `ghost-platform` were checked with
  `cargo check --target x86_64-pc-windows-msvc` and `x86_64-unknown-linux-gnu`
  (both finish). `ghost-browser`, `ghost-session` and `ghost-cli` could not be
  cross-checked from a Mac (`ring` needs a target C compiler, the limitation
  you describe). That is now closed: your CI builds, tests and lints the whole
  workspace with these changes on Windows and Linux (section 3.2).
- CI: GitHub's macOS runners cannot be granted TCC, so the live tests are
  `#[ignore]`d and need a self-hosted Mac or a pre-granted runner.
- A hazard that is not macOS-specific, found by accident: name lookup falls
  back to every window of every app and matches by substring. Looking for a
  button "7" while a different app was frontmost, `ghost_act click` pressed an
  unrelated button whose name merely contained "7" (a button on a web page
  in another browser). It was harmless, but it is exactly the
  "acts on the wrong thing" failure; the Windows engine has the same fallback.
  Scoping an action to a window (`app`/`hwnd`) avoids it. Not changed here;
  fixed for macOS in the follow-up, see section 12.
- Whether `ghost doctor`'s two new checks give the right answer when the
  launching app is something other than a terminal.

## 8. What is left of the "multi-week" map, honestly sized

These are my estimates for focused work, not measurements.

| Item | Rough size | Notes |
| --- | --- | --- |
| CGEvent keyboard + mouse (`input::*`), macOS key-name table (current `name_to_vk` is Windows codes), `CGEventPostToPid` for background | 3-5 days | The `AXValue`/`AXPress` path covers the common act-then-verify case already; this covers apps that ignore it, and `ghost_key`. |
| Per-window capture (ScreenCaptureKit via `objc2`, or `CGWindowListCreateImage`), AX-window to CGWindowID mapping, marked captures | 4-6 days | Needs an async completion-handler bridge. |
| OCR (`Vision.framework`, `VNRecognizeTextRequest`) | 2-3 days | Depends on window capture. |
| AX events (`AXObserver` on a run loop thread) feeding `EventBus` | 3-4 days | Removes the polling. (Not the first-action latency: that was the lookup, fixed.) |
| Clipboard (`NSPasteboard`) | 1 day | |
| Fewer AX round trips (`AXUIElementCopyMultipleAttributeValues`), subtree caching | 2-3 days | Each node costs about 5 IPC calls today. |
| App compatibility: Electron/Chromium AX enablement, SwiftUI, secure fields, menus, sheets | 1-3 weeks, open-ended | This is the real tail. One test app proves the mechanism, not the zoo. |
| Packaging: code signing / notarization so the TCC identity is stable; install doc | 2-4 days | |
| A self-hosted macOS CI runner with grants | 2-3 days | |
| Real-app matrix (Calculator, TextEdit, Finder, Safari, a SwiftUI app) as an `#[ignore]`d live suite | 2-4 days | Closes the Apple-app UNVERIFIED; the first failures will set the real size of the compatibility tail. |

Rough total to reach the Linux "verified" bar: 4-6 weeks. The slice in this
branch is the part that proves the core promise (act, then verify with a fresh
read) works on macOS at all.

## 9. Real Apple app: attempted, NOT closed

Goal: act and verify on Calculator or a new, unsaved TextEdit document, touching
no user data. Result: **not achieved**, and one mistake of mine worth recording.

* The tool session I ran this in cannot start apps through Launch Services
  (`open -a Calculator` fails with `kLSUnknownErr`, error -10810). I did not
  work around it.
* I launched `Calculator.app/Contents/MacOS/Calculator` directly instead. It
  **crashed on start** (a crash-report dialog with Help / Ignore / Report
  appeared; I killed the dialog process). So a bare exec of an Apple app is not
  a valid way to run this test.
* Mistake: my script went on to `ghost_act click` the buttons "7", "+", "5"
  while Calculator was dead and the crash dialog was frontmost. Because name
  lookup falls back to every window (section 7), the clicks landed on other
  apps. For "7" the match was a button on a web page open in another browser
  (its label happened to contain "7"); "+" and "5" matched a text element and a
  page document, which do not normally accept a press, yet the tool reported
  `ok` for all three. Nothing was bought or changed as far as I can tell, but I
  cannot prove nothing was; a location pop-up may be open in that browser. I
  stopped there.
* The Apple apps that were open earlier (Finder, System Settings, Maps) had no
  windows when I came back to run read-only discovery, so there was nothing to
  measure. Read-only discovery of their windows returned 0 interactive elements
  in the one pass I got, which I cannot interpret without the windows present.
  It is not evidence either way.

To close this in about a minute on a Mac with the grants, from a normal
terminal: `open -a Calculator`, then run `ghost_see`, `ghost_act click
name=7` / `+` / `5` / `=`, and read the display. I did not ship a test for it,
because a test I could not run is a claim, not a proof.

## 10. Self-review checklist (full diff vs upstream `main`)

Each item was checked, not assumed.

| Check | Result |
| --- | --- |
| `cargo build --workspace --all-targets`, `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings` on macOS 26.6.2 | clean; 0 test failures |
| `live_ax` (4 live tests, including the frozen-app one) | 4/4 pass |
| Windows + Linux: your own CI, same tree | green (section 3.2) |
| `unsafe` blocks | every one has a `// SAFETY:` comment; the two un-commented inline CFNumber reads in `gui_pids` became one checked helper (`dict_i64`, type id verified first) |
| CF ownership | Create/Copy results wrapped with `wrap_under_create_rule`; borrowed array/dictionary members with `wrap_under_get_rule`; no manual `CFRetain`/`CFRelease`. 900-iteration loop: RSS flat |
| Panics on bad input | no `unwrap` on OS or user data except the `WINDOWS` mutex (poisoned only if another thread already panicked); stale handles return `WindowGone` / the raw AX error |
| Hung app | AX messaging timeout 1.5 s, verified to apply to child elements (7.5 s for five reads on a frozen app, then an empty answer) |
| Every unimplemented function | explicit `CoreError::Unsupported { op, needs }`; the capability claim in `ghost-platform` lists only what `live_ax` exercises, and a test asserts what is *not* claimed |
| Dead code | removed an unused `UiaElement::window_handle` found in this pass |
| `cfg` correctness | macOS-only crates are target-gated in `Cargo.toml`; `shell.rs` uses `cfg(unix)` for the bash driver, `cfg(target_os)` for the `/proc` vs `proc_pidinfo` table; Windows/Linux arms unchanged |
| Diff outside `ghost-macos` | `ghost-session` (shell, value_target), `ghost-browser` (launch), `ghost-cli` (doctor arm), `ghost-http` (one unused re-export), `ghost-platform` (macOS entry), README, CHANGELOG, docs |
| Formatting | `rustfmt` is not enforced in this repo and was not run over it; the style follows the surrounding files. |

## 11. Files

- `docs/macos-report.md` (this file)
- New: `crates/ghost-macos/src/uia/ax.rs`, `src/capture/display.rs`,
  `tests/live_ax.rs`, `testapp/InvoiceApp.swift`
- Rewritten: `uia/tree.rs`, `uia/element.rs`, `uia/patterns.rs`,
  `system/window.rs`, `capture/screen.rs`
- Fixes: `ghost-session/src/shell.rs`, `value_target.rs`, `Cargo.toml`;
  `ghost-browser/src/launch.rs`; `ghost-http/src/main.rs`;
  `ghost-cli/src/doctor.rs`; `ghost-platform/src/lib.rs`, `macos.rs`;
  `CHANGELOG.md`; `docs/macos-build.md` (a status paragraph on top, original text kept), `docs/README.md`, `docs/cross-platform.md`
- Raw logs of the first failing runs: kept locally, not in the repo.

To reproduce the headline result:

```
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p ghost-macos --test live_ax -- --ignored --nocapture --test-threads=1
```

## 12. Follow-up (macos-support-v2): review fixes and more of the engine

This branch carries the work above unchanged (Mark Kasdorf's commits, author
kept) and adds the following, one commit each, every one with tests.

| Change | What it does | How it is tested |
| --- | --- | --- |
| Scoped name/role lookup | With no window named, `find_by_name_fast` / `find_by_role_fast` / `describe_screen_fast` search the focused window only and return not found; there is no every-app fallback any more. `UiaTier` searches its own window when it has one. This closes the "pressed another app's button" hazard in section 7 on macOS. | Unit test on the selection logic with fake windows (never returns a background window's match); a source guard that the fast lookups never walk every app; `UiaTier` test; `#[ignore]` live test `an_unscoped_lookup_never_presses_a_background_apps_button` |
| Capture fails closed | Without Screen Recording, capture returns `CaptureFailed` naming the permission instead of returning the wallpaper. The pixel format is checked: 8-bit 32 bpp with alpha first or last in either byte order is converted; float, packed and 16-bit formats are rejected with a clear error. | Five unit tests on the pixel-format and conversion logic |
| Emergency stop | A stopped shell's process group is ended with `killpg(pgid, SIGKILL)` on Linux and macOS (no `/bin/kill` process); group 0 and 1 are refused. Windows is unchanged. | Unix tests that start `sleep` through the shell path and prove both `op=kill` and a stop end it (ran on the macOS CI runner) |
| No physical stop hotkey | `ghost-platform` status and `ghost doctor` say plainly that macOS has no Ctrl+Alt+G hotkey and that `ghost_stop` is the stop. | Platform and doctor tests |
| macOS CI job | `macos-latest`: build, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`. Live tests stay `#[ignore]`. | The job itself |
| CGEvent input | Typing (Unicode strokes; newline and tab as Return and Tab keys), key presses with modifiers, held modifiers released on stop, click, double click, drag and scroll, posted at the HID tap. Fails with an Accessibility error before posting anything when the process is not trusted. | Key-name table, modifier flags, stroke and step plans, and the built `CGEvent`s (type, key code, flags, click state, scroll axes) are unit-tested |
| Clipboard | `/usr/bin/pbcopy` and `/usr/bin/pbpaste` by absolute path, UTF-8 locale, bounded 5 s wait. | Round trip on CI (saves and restores the clipboard); path/env test everywhere |

### UNVERIFIED in this follow-up

None of these has been run against a real, granted desktop. `ghost-platform`
therefore does not claim key input or edit shortcuts for macOS.

- **CGEvent delivery**: that typed text, key presses, clicks, double clicks,
  drags and scrolls actually arrive in a real app. The unit tests prove the
  events are built correctly, not that the window server delivers them.
- **Scroll direction**, especially the horizontal sign, and the scroll step size.
- **Modifier stamping**: that apps see Cmd/Shift/Option on events that carry the
  flags, and that `release_held_modifiers` leaves no key logically held.
- **`clear_focused_field`** (Cmd+A, Delete) in real text fields, secure fields
  and web views.
- **pbcopy/pbpaste** on a user's Mac (non-ASCII text, very large text); CI only
  proves a round trip on GitHub's runner.
- **The live negative lookup test** (`an_unscoped_lookup_never_presses_a_background_apps_button`,
  which brings Finder to the front) has not been run.
- **Capture pixel formats** on HDR / wide-gamut displays: such a display may
  return a format the new check rejects, which would now be a clear error
  rather than wrong colours.
- Section 7's note on the full-desktop fallback walk no longer applies: the
  fallback was removed, so the lookup on a busy desktop is the focused window
  only.
