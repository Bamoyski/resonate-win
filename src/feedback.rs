//! "Send feedback": builds a prefilled GitHub issue and opens the user's
//! default browser. Nothing is transmitted by the app itself - the browser
//! shows the issue form, and the user reviews and presses Submit there.

use serde_json::Value;

/// New-issue page of the project repository.
pub const NEW_ISSUE_URL: &str = "https://github.com/Bamoyski/resonate-win/issues/new";

/// Percent-encodes everything except RFC 3986 unreserved characters
/// (`A-Z a-z 0-9 - _ . ~`), which is what GitHub's issue prefill expects.
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Builds the prefilled GitHub "new issue" URL.
pub fn issue_url(title: &str, body: &str) -> String {
    format!(
        "{NEW_ISSUE_URL}?title={}&body={}",
        percent_encode(title),
        percent_encode(body)
    )
}

/// Issue title, e.g. `Feedback: Px7 S2e · Resonate v0.5.6`.
pub fn issue_title(status: &Value) -> String {
    let model = status["modelName"].as_str().unwrap_or("").trim();
    let version = crate::update::current_version();
    if model.is_empty() {
        format!("Feedback: Resonate v{version}")
    } else {
        format!("Feedback: {model} · Resonate v{version}")
    }
}

/// Human-readable diagnostics block included in the issue. Deliberately omits
/// the local device alias and paired-device addresses; those stay private.
pub fn format_diagnostics(status: &Value, last_message: &str) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "- App: Resonate v{} ({}, {})",
        crate::update::current_version(),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    if let Some(os) = os_version() {
        lines.push(format!("- OS: {os}"));
    }

    let model = status["modelName"].as_str().unwrap_or("").trim();
    let vendor = status["vendor"].as_str().unwrap_or("").trim();
    let class = status["bwClass"].as_str().unwrap_or("").trim();
    let firmware = status["bwFirmware"].as_str().unwrap_or("").trim();
    let mut headphone = if model.is_empty() {
        "none detected".to_string()
    } else {
        model.to_string()
    };
    let mut extra = Vec::new();
    if !vendor.is_empty() {
        extra.push(format!("vendor {vendor}"));
    }
    if !class.is_empty() {
        extra.push(format!("class {class}"));
    }
    if !firmware.is_empty() {
        extra.push(format!("firmware {firmware}"));
    }
    if !extra.is_empty() {
        headphone.push_str(&format!(" ({})", extra.join(", ")));
    }
    lines.push(format!("- Headphone: {headphone}"));
    lines.push(format!(
        "- Connected: {}",
        if status["connected"].as_bool().unwrap_or(false) { "yes" } else { "no" }
    ));

    let path = status["audioPath"].as_str().unwrap_or("").trim();
    if !path.is_empty() {
        lines.push(format!("- Audio path: {path}"));
    }
    let detail = status["audioDetail"].as_str().unwrap_or("").trim();
    if !detail.is_empty() {
        lines.push(format!("- Audio detail: {detail}"));
    }
    if let Some(b) = status["batteryPercent"].as_i64() {
        let charging = if status["isCharging"].as_bool().unwrap_or(false) { " (charging)" } else { "" };
        lines.push(format!("- Battery: {b}%{charging}"));
    }
    let mode = status["noiseMode"].as_str().unwrap_or("").trim();
    if !mode.is_empty() {
        lines.push(format!("- Listening mode: {mode}"));
    }
    let conn = status["connectionState"].as_str().unwrap_or("").trim();
    if !conn.is_empty() {
        lines.push(format!("- Connection state: {conn}"));
    }
    if !last_message.is_empty() {
        lines.push(format!("- Last message: {last_message}"));
    }
    lines.join("\n")
}

/// Full issue body: the user's own description followed by diagnostics.
pub fn issue_body(user_text: &str, diagnostics: &str) -> String {
    let mut body = String::new();
    let trimmed = user_text.trim();
    if trimmed.is_empty() {
        body.push_str("_No description provided._\n");
    } else {
        body.push_str(trimmed);
        body.push('\n');
    }
    if !diagnostics.is_empty() {
        body.push_str("\n### Diagnostics (auto-filled by Resonate)\n");
        body.push_str(diagnostics);
        body.push('\n');
    }
    body
}

/// Opens a URL in the user's default browser.
pub fn open_url(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let file: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW returns a value > 32 on success.
        if result as isize > 32 {
            Ok(())
        } else {
            Err(format!("Windows could not open a browser (ShellExecute code {})", result as isize))
        }
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        Err("opening a browser is only supported on Windows".to_string())
    }
}

/// Best-effort Windows edition/build from the registry. Never fails the caller.
#[cfg(windows)]
fn os_version() -> Option<String> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_SZ, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    let path: Vec<u16> = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut h: HKEY = std::ptr::null_mut();
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            path.as_ptr(),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut h,
        ) != ERROR_SUCCESS
        {
            return None;
        }
        let read = |name: &str| -> Option<String> {
            let w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let mut ty = 0u32;
            let mut len = 0u32;
            if RegQueryValueExW(
                h,
                w.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                std::ptr::null_mut(),
                &mut len,
            ) != ERROR_SUCCESS
                || ty != REG_SZ
            {
                return None;
            }
            let mut buf = vec![0u16; (len as usize / 2) + 1];
            let mut len2 = (buf.len() * 2) as u32;
            if RegQueryValueExW(
                h,
                w.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                buf.as_mut_ptr() as *mut u8,
                &mut len2,
            ) != ERROR_SUCCESS
            {
                return None;
            }
            buf.truncate(len2 as usize / 2);
            while buf.last() == Some(&0) {
                buf.pop();
            }
            let s = String::from_utf16_lossy(&buf);
            (!s.is_empty()).then_some(s)
        };
        let build = read("CurrentBuild");
        let display = read("DisplayVersion").or_else(|| read("ReleaseId"));
        RegCloseKey(h);
        let build = build?;
        let major: u32 = build.parse().unwrap_or(0);
        let edition = if major >= 22000 { "Windows 11" } else { "Windows 10" };
        Some(match display {
            Some(d) => format!("{edition} {d} (build {build})"),
            None => format!("{edition} (build {build})"),
        })
    }
}

#[cfg(not(windows))]
fn os_version() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn percent_encoding_is_url_safe() {
        assert_eq!(percent_encode("Az09-_.~"), "Az09-_.~");
        assert_eq!(percent_encode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(percent_encode("line1\nline2"), "line1%0Aline2");
        assert_eq!(percent_encode("é"), "%C3%A9");
        // Every encoded byte must be pure ASCII URL-safe text.
        let encoded = percent_encode("Feedback: Px7 S2e · Resonate v0.5.6 #1?");
        assert!(encoded.is_ascii());
        assert!(!encoded.contains(' '));
        assert!(!encoded.contains('?'));
        assert!(!encoded.contains('#'));
    }

    #[test]
    fn issue_url_and_body_are_prefilled() {
        let status = json!({
            "connected": true,
            "vendor": "Bowers & Wilkins",
            "modelName": "Px7 S2e",
            "bwClass": "original_px8",
            "bwFirmware": "2.1.5",
            "audioPath": "usb_audio",
            "audioDetail": "USB-C audio via 'Bowers & Wilkins Px7 S2'",
            "batteryPercent": 68,
            "isCharging": false,
            "noiseMode": "transparency",
            "connectionState": "connected",
            "deviceName": "Secret local alias"
        });
        let diag = format_diagnostics(&status, "ANC set to 'Transparency'");
        assert!(diag.contains("Resonate v"));
        assert!(diag.contains("Px7 S2e"));
        assert!(diag.contains("firmware 2.1.5"));
        assert!(diag.contains("class original_px8"));
        assert!(diag.contains("usb_audio"));
        assert!(diag.contains("68%"));
        assert!(diag.contains("Last message: ANC set to 'Transparency'"));
        // Local device alias must not leak into the prefilled diagnostics.
        assert!(!diag.contains("Secret local alias"));

        let title = issue_title(&status);
        assert!(title.contains("Px7 S2e"));
        let body = issue_body("ANC and EQ worked on my Px7 S2e.", &diag);
        assert!(body.starts_with("ANC and EQ worked on my Px7 S2e.\n"));
        assert!(body.contains("### Diagnostics (auto-filled by Resonate)"));
        let url = issue_url(&title, &body);
        assert!(url.starts_with(NEW_ISSUE_URL));
        assert!(url.contains("?title="));
        assert!(url.contains("&body="));
        assert!(!url.contains(' '));
        assert!(!url.contains('\n'));
        assert!(url.contains("Px7%20S2e"));
    }

    #[test]
    fn empty_feedback_still_has_placeholder_and_diagnostics() {
        let body = issue_body("   ", "- App: Resonate v0.5.6");
        assert!(body.starts_with("_No description provided._"));
        assert!(body.contains("- App: Resonate v0.5.6"));
        let none = issue_body("", "");
        assert_eq!(none, "_No description provided._\n");
    }
}
