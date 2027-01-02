#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod input;
mod protocol;
#[cfg(windows)]
mod uia;
#[cfg(windows)]
mod win32;

#[cfg(windows)]
use std::path::PathBuf;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use protocol::{parse_expected_foreground, Bounds, Request, Response};
    use serde_json::{json, Value};
    use std::io::{self, BufRead, Write};
    use std::process::ExitCode;
    use std::time::Instant;
    use windows::core::Result as WinResult;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };

    /// Calls `CoUninitialize` exactly when this process was the one that initialized COM.
    struct ComGuard(bool);

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    /// One JSON Lines request line, capped so a hostile writer cannot force unbounded allocation.
    const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

    fn read_line_limited(reader: &mut impl BufRead, max: usize) -> io::Result<Option<Vec<u8>>> {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match reader.read(&mut byte) {
                Ok(0) => {
                    return if buf.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some(buf))
                    }
                }
                Ok(_) => {
                    if byte[0] == b'\n' {
                        return Ok(Some(buf));
                    }
                    if buf.len() + 1 > max {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "request line exceeds the size limit",
                        ));
                    }
                    buf.push(byte[0]);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Drops buffered bytes up to and including the next newline without consuming the next line.
    fn drain_to_line_end(reader: &mut impl BufRead) -> io::Result<()> {
        loop {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                return Ok(());
            }
            match available.iter().position(|&b| b == b'\n') {
                Some(pos) => {
                    reader.consume(pos + 1);
                    return Ok(());
                }
                None => {
                    let len = available.len();
                    reader.consume(len);
                }
            }
        }
    }

    fn parse_allowed_output_dir(args: impl Iterator<Item = String>) -> Option<PathBuf> {
        let mut iter = args.skip(1);
        let mut allowed = None;
        while let Some(arg) = iter.next() {
            if arg == "--allowed-output-dir" {
                allowed = iter.next();
            } else if let Some(rest) = arg.strip_prefix("--allowed-output-dir=") {
                allowed = Some(rest.to_owned());
            }
        }
        allowed.map(PathBuf::from)
    }

    fn handle_request(
        req: Request,
        automation: &IUIAutomation,
        capturer: &mut capture::ScreenCapturer,
    ) -> Response {
        let id = req.id;
        let p = &req.params;
        match req.method.as_str() {
            "ping" => Response::ok(
                id,
                json!({
                    "backend": "windows-native",
                    "version": env!("CARGO_PKG_VERSION"),
                    "pid": std::process::id(),
                    "features": ["dxgi-dirty-rects", "pinned-scroll", "atomic-toctou"],
                }),
            ),
            "get_foreground" => {
                let t0 = Instant::now();
                let fg = win32::get_foreground_raw();
                Response::ok(
                    id,
                    json!({
                        "hwnd": fg.hwnd,
                        "pid": fg.pid,
                        "appName": fg.app_name,
                        "windowTitle": fg.window_title,
                        "bounds": fg.bounds,
                        "elapsedMs": t0.elapsed().as_secs_f64() * 1000.0,
                    }),
                )
            }
            "get_display_info" => {
                let info = win32::get_display_info();
                Response::ok(id, serde_json::to_value(info).unwrap_or(Value::Null))
            }
            "observe_windows" => {
                let t0 = Instant::now();
                let limit = p.get("limit").and_then(|v| v.as_u64()).unwrap_or(24) as usize;
                let app = p.get("app").and_then(|v| v.as_str());
                let fg = win32::get_foreground_raw();
                let windows = win32::enumerate_windows(limit, app);
                Response::ok(
                    id,
                    json!({
                        "frontmostAppName": fg.app_name,
                        "frontmostWindowTitle": fg.window_title,
                        "frontmostPid": fg.pid,
                        "frontmostHwnd": fg.hwnd,
                        "windows": windows,
                        "elapsedMs": t0.elapsed().as_secs_f64() * 1000.0,
                    }),
                )
            }
            "capture_uia" => {
                let pid = p.get("pid").and_then(|v| v.as_u64()).map(|n| n as u32);
                let max_depth = p.get("maxDepth").and_then(|v| v.as_u64()).unwrap_or(6) as usize;
                let max_nodes = p.get("maxNodes").and_then(|v| v.as_u64()).unwrap_or(120) as usize;
                match uia::capture_uia_tree(automation, pid, max_depth, max_nodes) {
                    Ok(snap) => Response::ok(id, serde_json::to_value(snap).unwrap_or(Value::Null)),
                    Err(err) => Response::err(id, "uia_capture_failed", err),
                }
            }
            "screenshot" => {
                let out_path = p.get("outPath").and_then(|v| v.as_str());
                let delta_only = p
                    .get("deltaOnly")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let last_digest = p.get("lastDigest").and_then(|v| v.as_str());
                let roi_bounds: Option<Bounds> = p
                    .get("roiBounds")
                    .filter(|v| !v.is_null())
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                match capturer.capture_screen_png(
                    out_path,
                    delta_only,
                    last_digest,
                    roi_bounds.as_ref(),
                ) {
                    Ok(res) => Response::ok(id, serde_json::to_value(res).unwrap_or(Value::Null)),
                    Err(err) => Response::err(id, "screenshot_failed", err),
                }
            }
            "focus_app" => {
                let app = match p.get("app").and_then(|v| v.as_str()) {
                    Some(a) if !a.trim().is_empty() => a,
                    _ => return Response::err(id, "invalid_params", "focus_app requires app"),
                };
                let title = p.get("windowTitle").and_then(|v| v.as_str());
                match win32::focus_window(app, title) {
                    win32::FocusResult::Focused(obs) => {
                        Response::ok(id, json!({ "performed": true, "observedForeground": obs }))
                    }
                    win32::FocusResult::NotFound => {
                        Response::err(id, "window_not_found", format!("No window matched {app}"))
                    }
                    win32::FocusResult::FocusBlocked {
                        target_hwnd,
                        target_app,
                        observed,
                    } => Response::err_with_result(
                        id,
                        "focus_failed",
                        format!(
                            "Foreground focus did not move to {target_app} (target hwnd={target_hwnd}, observed hwnd={}, app={})",
                            observed.hwnd, observed.app_name
                        ),
                        json!({ "performed": false, "observedForeground": observed }),
                    ),
                }
            }
            "click" => {
                let x = match p.get("x").and_then(|v| v.as_f64()) {
                    Some(v) if v.is_finite() => v,
                    _ => return Response::err(id, "invalid_params", "click requires numeric x"),
                };
                let y = match p.get("y").and_then(|v| v.as_f64()) {
                    Some(v) if v.is_finite() => v,
                    _ => return Response::err(id, "invalid_params", "click requires numeric y"),
                };
                let button = p.get("button").and_then(|v| v.as_str()).unwrap_or("left");
                let count = p.get("clickCount").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
                let expected = match parse_expected_foreground(p) {
                    Ok(exp) => exp,
                    Err(msg) => return Response::err(id, "invalid_params", msg),
                };
                match input::click_atomic(x, y, button, count, expected.as_ref()) {
                    Ok((obs, elapsed_ms)) => Response::ok(
                        id,
                        json!({ "performed": true, "observedForeground": obs, "elapsedMs": elapsed_ms }),
                    ),
                    Err(e) => Response::err_with_result(
                        id,
                        e.code,
                        e.message,
                        json!({ "performed": false, "observedForeground": e.observed }),
                    ),
                }
            }
            "type_text" => {
                let text = match p.get("text").and_then(|v| v.as_str()) {
                    Some(t) if !t.is_empty() => t,
                    _ => {
                        return Response::err(
                            id,
                            "invalid_params",
                            "type_text requires non-empty text",
                        )
                    }
                };
                let press_enter = p
                    .get("pressEnter")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let expected = match parse_expected_foreground(p) {
                    Ok(exp) => exp,
                    Err(msg) => return Response::err(id, "invalid_params", msg),
                };
                match input::type_text_atomic(text, press_enter, expected.as_ref()) {
                    Ok((obs, elapsed_ms)) => Response::ok(
                        id,
                        json!({ "performed": true, "observedForeground": obs, "elapsedMs": elapsed_ms }),
                    ),
                    Err(e) => Response::err_with_result(
                        id,
                        e.code,
                        e.message,
                        json!({ "performed": false, "observedForeground": e.observed }),
                    ),
                }
            }
            "press_keys" => {
                let keys: Vec<String> = match p.get("keys").and_then(|v| v.as_array()) {
                    Some(arr) => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect(),
                    None => {
                        return Response::err(
                            id,
                            "invalid_params",
                            "press_keys requires keys array",
                        )
                    }
                };
                if keys.is_empty() {
                    return Response::err(
                        id,
                        "invalid_params",
                        "press_keys requires a non-empty keys array",
                    );
                }
                let expected = match parse_expected_foreground(p) {
                    Ok(exp) => exp,
                    Err(msg) => return Response::err(id, "invalid_params", msg),
                };
                match input::press_keys_atomic(&keys, expected.as_ref()) {
                    Ok((obs, elapsed_ms)) => Response::ok(
                        id,
                        json!({ "performed": true, "observedForeground": obs, "elapsedMs": elapsed_ms }),
                    ),
                    Err(e) => Response::err_with_result(
                        id,
                        e.code,
                        e.message,
                        json!({ "performed": false, "observedForeground": e.observed }),
                    ),
                }
            }
            "scroll" => {
                let dx = p.get("deltaX").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let dy = p.get("deltaY").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let expected = match parse_expected_foreground(p) {
                    Ok(exp) => exp,
                    Err(msg) => return Response::err(id, "invalid_params", msg),
                };
                match input::scroll_atomic(dx, dy, expected.as_ref()) {
                    Ok((obs, cursor_pinned, elapsed_ms)) => Response::ok(
                        id,
                        json!({
                            "performed": true,
                            "cursorPinned": cursor_pinned,
                            "observedForeground": obs,
                            "elapsedMs": elapsed_ms,
                        }),
                    ),
                    Err(e) => Response::err_with_result(
                        id,
                        e.code,
                        e.message,
                        json!({ "performed": false, "observedForeground": e.observed }),
                    ),
                }
            }
            other => Response::err(id, "unknown_method", format!("Unknown method: {other}")),
        }
    }

    fn run() -> std::process::ExitCode {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        // Lives until the end of `run`, so Drop releases COM exactly when this process took it.
        let _com_guard = {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_err() {
                // Another thread already initialized COM on a different apartment model. The
                // objects below still work, but this call must not release what it did not take.
                if hr == RPC_E_CHANGED_MODE {
                    eprintln!(
                        "[computer-use-native] COM already initialized on another apartment model; continuing without CoUninitialize ownership"
                    );
                    ComGuard(false)
                } else {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "fatal": "CoInitializeEx failed",
                            "hr": format!("{hr:?}"),
                        })
                    );
                    return ExitCode::FAILURE;
                }
            } else {
                ComGuard(true)
            }
        };
        let automation: WinResult<IUIAutomation> =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) };
        let automation = match automation {
            Ok(automation) => automation,
            Err(err) => {
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "fatal": "Failed to initialize Windows CUIAutomation",
                        "error": format!("{err}"),
                    })
                );
                return ExitCode::FAILURE;
            }
        };

        let allowed_dir = parse_allowed_output_dir(std::env::args());
        let mut capturer = capture::ScreenCapturer::new();
        capturer.set_allowed_output_dir(allowed_dir);
        let stdin = io::stdin();
        let mut stdout = io::stdout().lock();
        let mut stdin_lock = stdin.lock();
        loop {
            let line = match read_line_limited(&mut stdin_lock, MAX_LINE_BYTES) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(err) => {
                    let resp = if err.kind() == io::ErrorKind::InvalidData {
                        let _ = drain_to_line_end(&mut stdin_lock);
                        Response::err(
                            Value::Null,
                            "parse_error",
                            format!("Invalid request line: {err}"),
                        )
                    } else {
                        Response::err(
                            Value::Null,
                            "parse_error",
                            format!("Failed to read request line: {err}"),
                        )
                    };
                    if let Ok(json_line) = serde_json::to_string(&resp) {
                        let _ = writeln!(stdout, "{json_line}");
                        let _ = stdout.flush();
                    }
                    if err.kind() == io::ErrorKind::InvalidData {
                        continue;
                    }
                    break;
                }
            };
            let text = String::from_utf8_lossy(&line);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let resp = match serde_json::from_str::<Request>(trimmed) {
                Ok(req) => handle_request(req, &automation, &mut capturer),
                Err(err) => Response::err(
                    Value::Null,
                    "parse_error",
                    format!("Invalid JSON request: {err}"),
                ),
            };
            if let Ok(json_line) = serde_json::to_string(&resp) {
                let _ = writeln!(stdout, "{json_line}");
                let _ = stdout.flush();
            }
        }
        ExitCode::SUCCESS
    }

    run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "computer-use-native is a Windows-only service. Build and run it on Windows with an MSVC or GNU toolchain."
    );
    std::process::exit(1);
}
