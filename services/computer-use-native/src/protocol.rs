use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
pub struct Request {
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Response {
    pub id: Value,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(rename = "errorCode", skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error_code: None,
            error: None,
        }
    }

    pub fn err(id: Value, error_code: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error_code: Some(error_code.into()),
            error: Some(error.into()),
        }
    }

    pub fn err_with_result(
        id: Value,
        error_code: impl Into<String>,
        error: impl Into<String>,
        result: Value,
    ) -> Self {
        Self {
            id,
            ok: false,
            result: Some(result),
            error_code: Some(error_code.into()),
            error: Some(error.into()),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForegroundInfo {
    pub hwnd: u64,
    pub pid: u32,
    pub app_name: String,
    pub window_title: String,
    pub bounds: Bounds,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExpectedForeground {
    pub hwnd: Option<u64>,
    pub pid: Option<u32>,
    pub app_name: Option<String>,
    pub window_title: Option<String>,
}

/// Parses an optional `expectedForeground` guard from request `params`.
///
/// Fails closed: a missing or `null` value means unguarded (`Ok(None)`), whereas any
/// supplied non-object, unknown field, wrong field type, or empty guard with no effective
/// constraints returns `Err` so the caller receives `invalid_params` instead of silently
/// bypassing foreground verification.
pub fn parse_expected_foreground(params: &Value) -> Result<Option<ExpectedForeground>, String> {
    let Some(value) = params.get("expectedForeground") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    if !value.is_object() {
        return Err("expectedForeground must be an object".into());
    }
    let parsed: ExpectedForeground = serde_json::from_value(value.clone())
        .map_err(|err| format!("invalid expectedForeground: {err}"))?;
    let has_app = parsed
        .app_name
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_title = parsed
        .window_title
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if parsed.hwnd.is_none() && parsed.pid.is_none() && !has_app && !has_title {
        return Err(
            "expectedForeground must specify at least one of hwnd, pid, appName, or windowTitle"
                .into(),
        );
    }
    Ok(Some(parsed))
}

/// Pure TOCTOU check executed immediately before `SendInput`.
/// Every specified constraint in `expected` must match the live foreground window.
pub fn foreground_matches(observed: &ForegroundInfo, expected: &ExpectedForeground) -> bool {
    if let Some(exp_hwnd) = expected.hwnd {
        if observed.hwnd != exp_hwnd {
            return false;
        }
    }
    if let Some(exp_pid) = expected.pid {
        if observed.pid != exp_pid {
            return false;
        }
    }
    if let Some(ref exp_app) = expected.app_name {
        let needle = exp_app.trim().to_ascii_lowercase();
        if !needle.is_empty() {
            let hay = observed.app_name.trim().to_ascii_lowercase();
            let hay_stem = hay.strip_suffix(".exe").unwrap_or(&hay);
            let needle_stem = needle.strip_suffix(".exe").unwrap_or(&needle);
            // Exact or .exe-stem equality only. A substring hit would let "barcode.exe" or
            // "decoder.exe" satisfy "code", so anything else is a TOCTOU mismatch.
            if hay != needle && hay_stem != needle_stem {
                return false;
            }
        }
    }
    if let Some(ref exp_title) = expected.window_title {
        let needle = exp_title.trim().to_lowercase();
        if !needle.is_empty() && !observed.window_title.to_lowercase().contains(&needle) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_request_line() {
        let req: Request = serde_json::from_str(r#"{"id":1,"method":"ping","params":{}}"#).unwrap();
        assert_eq!(req.id, serde_json::json!(1));
        assert_eq!(req.method, "ping");
    }

    #[test]
    fn foreground_matches_checks_toctou_constraints() {
        let obs = ForegroundInfo {
            hwnd: 42,
            pid: 1234,
            app_name: "notepad.exe".into(),
            window_title: "Untitled - Notepad".into(),
            bounds: Bounds {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
        };
        assert!(foreground_matches(&obs, &ExpectedForeground::default()));
        assert!(foreground_matches(
            &obs,
            &ExpectedForeground {
                app_name: Some("Notepad".into()),
                ..Default::default()
            }
        ));
        assert!(foreground_matches(
            &obs,
            &ExpectedForeground {
                pid: Some(1234),
                window_title: Some("untitled".into()),
                ..Default::default()
            }
        ));
        assert!(!foreground_matches(
            &obs,
            &ExpectedForeground {
                app_name: Some("nonexistent-app-xyz.exe".into()),
                ..Default::default()
            }
        ));
        assert!(!foreground_matches(
            &obs,
            &ExpectedForeground {
                pid: Some(9999),
                ..Default::default()
            }
        ));
        assert!(!foreground_matches(
            &obs,
            &ExpectedForeground {
                hwnd: Some(99),
                ..Default::default()
            }
        ));
        assert!(!foreground_matches(
            &obs,
            &ExpectedForeground {
                window_title: Some("Chrome".into()),
                ..Default::default()
            }
        ));
    }
}

#[cfg(test)]
mod foreground_match_tests {
    use super::*;

    fn observed(app_name: &str) -> ForegroundInfo {
        ForegroundInfo {
            hwnd: 1,
            pid: 2,
            app_name: app_name.into(),
            window_title: String::new(),
            bounds: Bounds::default(),
        }
    }

    #[test]
    fn exact_and_stem_matches_pass_but_substring_lookalikes_fail() {
        let expected = ExpectedForeground {
            app_name: Some("code".into()),
            ..Default::default()
        };
        assert!(foreground_matches(&observed("Code.exe"), &expected));
        assert!(foreground_matches(&observed("code"), &expected));
        assert!(!foreground_matches(&observed("barcode.exe"), &expected));
        assert!(!foreground_matches(&observed("decoder.exe"), &expected));
    }

    #[test]
    fn stem_prefix_lookalikes_fail_for_longer_names() {
        let expected = ExpectedForeground {
            app_name: Some("notes.exe".into()),
            ..Default::default()
        };
        assert!(foreground_matches(&observed("Notes.EXE"), &expected));
        assert!(!foreground_matches(&observed("Notepad.exe"), &expected));
    }

    #[test]
    fn parse_expected_foreground_fails_closed_on_malformed_guards() {
        assert_eq!(parse_expected_foreground(&serde_json::json!({})), Ok(None));
        assert_eq!(
            parse_expected_foreground(&serde_json::json!({ "expectedForeground": null })),
            Ok(None)
        );
        assert!(parse_expected_foreground(&serde_json::json!({
            "expectedForeground": { "appName": "notepad.exe", "pid": 42 }
        }))
        .unwrap()
        .is_some());

        // Malformed values must return Err instead of silently becoming None.
        assert!(parse_expected_foreground(&serde_json::json!({
            "expectedForeground": "notepad.exe"
        }))
        .is_err());
        assert!(parse_expected_foreground(&serde_json::json!({
            "expectedForeground": { "pid": "not-a-number" }
        }))
        .is_err());
        assert!(parse_expected_foreground(&serde_json::json!({
            "expectedForeground": { "app": "notepad.exe" }
        }))
        .is_err());
        assert!(parse_expected_foreground(&serde_json::json!({
            "expectedForeground": {}
        }))
        .is_err());
        assert!(parse_expected_foreground(&serde_json::json!({
            "expectedForeground": { "appName": "   " }
        }))
        .is_err());
    }
}
