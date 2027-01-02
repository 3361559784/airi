# computer-use-native

Windows-only native sidecar for AIRI Computer Use. One small Rust binary that speaks newline-delimited JSON over `stdin` / `stdout` and provides:

- UI Automation tree snapshots (`capture_uia`);
- low-latency screen capture through DXGI Desktop Duplication, with dirty rectangles, region digests, and a GDI BitBlt fallback (`screenshot`);
- atomic input injection (`click`, `type_text`, `press_keys`, `scroll`) that re-checks the foreground window right before `SendInput` (TOCTOU guard);
- foreground, window, and display queries (`get_foreground`, `observe_windows`, `get_display_info`, `focus_app`).

## Platform Target

- **Windows 10 / 11, x64 only.** The crate calls Win32, Direct3D 11, DXGI, DWM, UI Automation, and `SendInput` directly. The `windows` dependency is declared under `[target.'cfg(windows)'.dependencies]`, so `cargo check` also completes on other platforms; running there prints a clear error and exits non-zero instead of touching the desktop.
- It runs in the interactive desktop session of the signed-in user and does not request elevation. It is a sidecar, not a service: it exits when its `stdin` closes.
- The process is per-monitor DPI aware (`DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`). COM is initialized as multi-threaded for UI Automation; when that fails (other than the already-initialized changed-mode case), the process prints one structured JSON line to `stderr` and exits with a failure code. The process releases its own COM initialization on exit (RAII); a changed-mode start leaves the existing apartment untouched.

## Build

This is a standalone Cargo package; it is not part of a workspace.

```powershell
cd services/computer-use-native
cargo build --release
```

The output is `target/release/computer-use-native.exe` (thin LTO, symbols stripped). Dependencies are pinned in `Cargo.lock`: `windows` 0.58 (Win32 features listed in `Cargo.toml`), `serde`, `serde_json`, `sha2`, and `png`.

### CLI arguments

| Argument | Meaning |
| --- | --- |
| `--allowed-output-dir <dir>` (repeatable occurrences honored, last wins; also `--allowed-output-dir=<dir>`) | Restricts `screenshot` `outPath` writes to this directory. Without it, `outPath` still may not contain `..` and must end in `.png`; with it, the resolved target must additionally canonicalize inside the given directory. |

- The default `x86_64-pc-windows-msvc` toolchain needs the MSVC C++ build tools (`link.exe`).
- Without them, the GNU toolchain works as well: `cargo +stable-x86_64-pc-windows-gnu build --release`.

Checks:

```powershell
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The unit tests cover the pure parts (protocol parsing, TOCTOU matching including substring look-alike rejection, key-name mapping, PNG output path validation, ROI dirty-rect filtering, ROI hashing, tile diffing, AX role mapping) and do not need a visible desktop.

## Protocol

UTF-8 JSON Lines over `stdin` and `stdout`: one request object per line, one response object per line, flushed after each response. Blank lines are ignored. `stdout` carries responses only; diagnostics go to `stderr`.

Request:

```json
{ "id": 1, "method": "click", "params": { "x": 400, "y": 300 } }
```

- `id` is any JSON value and is echoed back unchanged.
- `params` is optional and defaults to `null`; every method treats missing keys as defaults or returns `invalid_params`.

Response on success:

```json
{ "id": 1, "ok": true, "result": { "performed": true, "observedForeground": { "...": "..." }, "elapsedMs": 1.2 } }
```

Response on failure:

```json
{ "id": 1, "ok": false, "errorCode": "foreground_changed_toctou", "error": "Foreground changed before input injection (observed app=chrome.exe, title=New Tab)", "result": { "performed": false, "observedForeground": { "...": "..." } } }
```

- `errorCode` is a stable machine-readable code (see [Error Codes](#error-codes)); `error` is for humans.
- A line that is not a valid request yields `id: null`, `errorCode: "parse_error"`.
- A single line is capped at 4 MiB. An over-long line answers one `parse_error`, the rest of that line is discarded up to its newline, and the loop keeps reading; normal reads cannot grow memory without bound.
- Input methods (`click`, `type_text`, `press_keys`, `scroll`) include `result` on failure with `performed: false` and the `observedForeground` seen at the check.

`ForegroundInfo` / `Bounds` are shared by several methods:

```json
{ "hwnd": 131234, "pid": 4242, "appName": "notepad.exe", "windowTitle": "Untitled - Notepad", "bounds": { "x": 100, "y": 100, "width": 800, "height": 600 } }
```

## Methods

| Method | `params` | `result` |
| --- | --- | --- |
| `ping` | none | `{ backend: "windows-native", version, pid, features: ["dxgi-dirty-rects", "pinned-scroll", "atomic-toctou"] }` |
| `get_foreground` | none | `ForegroundInfo` plus `elapsedMs`. |
| `get_display_info` | none | `{ width, height, virtualX, virtualY, virtualWidth, virtualHeight, scaleFactor, monitors: [{ name, bounds, workArea, isPrimary }] }`. |
| `observe_windows` | `limit` (default 24, clamped 1..200), `app` (optional substring filter) | `{ frontmostAppName, frontmostWindowTitle, frontmostPid, frontmostHwnd, windows: [{ id: "hwnd:<n>", hwnd, pid, appName, title, bounds, isOnScreen, isMinimized }], elapsedMs }`. Cloaked, untitled, and non-minimized zero-size windows are skipped. |
| `capture_uia` | `pid` (optional), `maxDepth` (default 6, clamped 1..15), `maxNodes` (default 120, clamped 1..1000) | `{ pid, appName, windowTitle, root: UiaNode, nodeCount, truncated, maxDepth, elapsedMs }`. |
| `screenshot` | `outPath` (optional PNG path), `deltaOnly` (default `false`), `lastDigest` (optional hex SHA-256), `roiBounds` (optional `Bounds`) | `{ backend, unchanged, digest, path?, width, height, dirtyRects: Bounds[], dirtyAreaRatio, elapsedMs }`. |
| `focus_app` | `app` (required), `windowTitle` (optional substring) | `{ performed: true, observedForeground }`. Restores the window if minimized, calls `SetForegroundWindow`, waits 40 ms, and verifies that the live foreground HWND matches the target (failing with `focus_failed` and `performed: false` if Windows blocked focus). |
| `click` | `x`, `y` (virtual-screen pixels), `button` (`left` default, `right`, `middle`), `clickCount` (default 1, clamped 1..3), `expectedForeground` (optional) | `{ performed: true, observedForeground, elapsedMs }`. |
| `type_text` | `text` (UTF-16 code units, any Unicode), `pressEnter` (default `false`), `expectedForeground` (optional) | `{ performed: true, observedForeground, elapsedMs }`. |
| `press_keys` | `keys: string[]`, `expectedForeground` (optional) | `{ performed: true, observedForeground, elapsedMs }`. |
| `scroll` | `deltaX`, `deltaY` (wheel deltas, default 0), `expectedForeground` (optional) | `{ performed: true, cursorPinned, observedForeground, elapsedMs }`. |

`press_keys` accepts `enter`/`return`, `tab`, `escape`/`esc`, `space`, `backspace`, `delete`/`del`, `up`/`arrowup`, `down`/`arrowdown`, `left`/`arrowleft`, `right`/`arrowright`, `home`, `end`, `pageup`, `pagedown`, `ctrl`/`control`, `shift`, `alt`/`menu`, and single ASCII letters or digits. All keys are pressed in order and released in reverse order, so `["ctrl", "c"]` is a chord and `["ctrl", "s"]` then `["enter"]` is two separate calls.

## Capture

`screenshot` writes a PNG only when `outPath` is a non-empty string. Before any file system write, the path is validated: empty paths, paths containing `..` components, file names containing `:` (Windows alternate data streams), and paths without a `.png` extension (case-insensitive) are rejected with `screenshot_failed`. When the process was started with `--allowed-output-dir`, a relative `outPath` resolves against that directory, and the target must land inside it. Containment is checked against the nearest already-existing ancestor directory **before** anything is created, so a rejected request never leaves new directories on disk; missing parent directories are created only after containment passed. An existing target that is a symbolic link is refused, so `File::create` cannot follow a link outside the allowed directory. Without `outPath` the capture still happens and only digests, and `path` is omitted. Pixels are read as BGRA and encoded as 8-bit RGB PNG with fast compression; the BGRA buffer length is checked against `width * height * 4` before encoding.

**DXGI path (default).** The first call creates a Desktop Duplication for the first DXGI output (`EnumOutputs(0)`, normally the primary display) through a hardware Direct3D 11 device (`D3D11CreateDevice`, BGRA support).

- A warm duplicator waits 16 ms for a frame; the first acquire waits up to 150 ms with 3 attempts.
- Dirty rectangles come from `DXGI_OUTDUPL_FRAME_INFO` (move rects and dirty rects). They are clipped to `roiBounds` when given, and dropped when they fall completely outside it.
- `digest` is the SHA-256 of the BGRA bytes inside `roiBounds` (or of the whole frame when no ROI is given), so animation outside the ROI does not change it.
- With `deltaOnly: true`, a frame whose pixels match `lastDigest` returns `unchanged: true` with no PNG written. The caller passes the previous `digest` back as `lastDigest`.
- `dirtyAreaRatio` is the union area of the dirty rectangles divided by the ROI area (or the frame area).
- When `AcquireNextFrame` reports `DXGI_ERROR_ACCESS_LOST` (for example after a resolution or desktop switch), the duplicator is recreated once; a second failure or an unusable duplication switches the process to the GDI path for the rest of its life.

**GDI BitBlt fallback.** When Desktop Duplication is unavailable or returns no frame, the capturer takes a `BitBlt` copy of the screen and diffs it against the previous frame in 64-pixel tiles to produce approximate dirty rectangles. Digests and `deltaOnly` work the same way; `backend` in the result says `"gdi-bitblt"` instead of `"dxgi"`.

## UI Automation

`capture_uia` takes the root from the foreground window, or from the first visible window of `pid` when a pid is given, and walks the Control View tree with `IUIAutomationTreeWalker`.

- Each node is `{ role, title?, automationId?, bounds?, enabled, children }`. `role` is an ARIA-style name mapped from the UIA control type (`button`, `edit`, `text`, `listitem`, `tabitem`, `menuitem`, `window`, and so on; unknown types map to `unknown`).
- Empty names, empty automation ids, and zero-area rectangles are omitted.
- Walking stops at `maxDepth` or `maxNodes`; `truncated: true` reports that the budget was hit.
- Failures answer `errorCode: "uia_capture_failed"` (or `invalid_params` when no window matches the pid).

## Input and TOCTOU

Every input method takes an optional `expectedForeground`:

```json
{ "hwnd": 131234, "pid": 4242, "appName": "notepad", "windowTitle": "Untitled" }
```

- Constraints are optional; every given field must match the window that is foreground **immediately before** the events are sent. `appName` matches case-insensitively as either the full name or the name with a trailing `.exe` removed from both sides (exact equality only — substring look-alikes such as `barcode.exe` do not satisfy `code`); `windowTitle` matches case-insensitively as a substring; `hwnd` and `pid` must be equal. A supplied `expectedForeground` fails closed: non-objects, unknown fields, wrong types, or empty guards return `invalid_params` instead of silently bypassing foreground verification.
- On a mismatch the call sends nothing and returns `ok: false`, `errorCode: "foreground_changed_toctou"`, `result: { performed: false, observedForeground }`.
- When `click` carries an `expectedForeground` guard, the target `(x, y)` must also fall inside the verified foreground window's `bounds`; points outside those bounds are rejected with `click_outside_foreground` before `SendInput` runs.
- All events of one call (`click`: optional move plus down/up pairs; `type_text`: Unicode key down/up pairs and optional Enter; `press_keys`: key-downs then key-ups in reverse) go out in a single `SendInput` call. If Windows accepts fewer events than offered, the call fails with `send_input_failed`.
- `click` coordinates are virtual-screen pixels, normalized to the 0..65535 absolute range with `MOUSEEVENTF_VIRTUALDESK`, so negative-origin multi-monitor layouts work.
- `scroll` uses `MOUSEEVENTF_WHEEL` / `MOUSEEVENTF_HWHEEL`. `cursorPinned: true` means the foreground window had usable bounds: the cursor was either already inside it, or was first moved to the window center.
- An empty `type_text` string or an empty `press_keys` array answers `invalid_params` without sending anything; a call never silently reports `performed: true` for zero events.

## Error Codes

| Code | Meaning |
| --- | --- |
| `parse_error` | The line is not a valid request object. |
| `unknown_method` | The `method` is not one of the methods above. |
| `invalid_params` | A required parameter is missing or has the wrong type. |
| `unsupported_key` | `press_keys` got a key name it does not map. |
| `foreground_changed_toctou` | The foreground window did not match `expectedForeground`; nothing was sent. |
| `click_outside_foreground` | A guarded `click` targeted coordinates outside the verified foreground window bounds; nothing was sent. |
| `window_not_found` | `focus_app` matched no window. |
| `focus_failed` | `focus_app` found a window, but Windows did not move foreground focus to its HWND. |
| `send_input_failed` | `SendInput` accepted fewer events than the call built. |
| `uia_capture_failed` | UI Automation could not open or walk the target window. |
| `screenshot_failed` | Both the DXGI path and the GDI fallback failed to produce a frame. |

## Examples

```powershell
$proc = Start-Process -FilePath .\target\release\computer-use-native.exe -PassThru -RedirectStandardInput .\requests.jsonl -RedirectStandardOutput .\responses.jsonl
```

```text
{"id":1,"method":"ping","params":{}}
{"id":2,"method":"get_foreground"}
{"id":3,"method":"screenshot","params":{"outPath":"C:/temp/shot.png","deltaOnly":true,"roiBounds":{"x":0,"y":0,"width":1280,"height":800}}}
{"id":4,"method":"click","params":{"x":640,"y":400,"expectedForeground":{"appName":"notepad.exe"}}}
```

One response line comes back per request, in order:

```json
{ "id": 1, "ok": true, "result": { "backend": "windows-native", "version": "0.1.0", "pid": 1234, "features": ["dxgi-dirty-rects", "pinned-scroll", "atomic-toctou"] } }
```

## Limits

- **Capture covers the primary monitor only; input covers the whole virtual desktop.** The DXGI path duplicates the first output (`EnumOutputs(0)`, normally the primary display) and the GDI path reads `SM_CXSCREEN`/`SM_CYSCREEN` (primary screen). `click`, `scroll`, and `windowCenter` coordinates, by contrast, are virtual-screen physical pixels (`SM_XVIRTUALSCREEN`/`SM_YVIRTUALSCREEN` origin, `MOUSEEVENTF_VIRTUALDESK`), so clicking on a secondary monitor works even though `screenshot` never shows it. Callers that ground clicks on screenshots must keep both on the primary display or account for the offset themselves.
- `dirtyRects` on a frame with no new desktop update, and on the GDI path, are approximations (empty or tile-derived).
- The capture path does not draw the hardware cursor.
- The sidecar holds no policy of its own: callers decide which apps, windows, and coordinates are allowed. The guards here are the foreground check above and the `--allowed-output-dir` containment for screenshots.
