//! `--runtime-smoke` CLI mode: exercises bundled SQLite, `Europe/Kyiv` timezone,
//! and the `chrome-headless-shell` CDP PNG renderer (personal + all-groups) without
//! loading bot config or starting Telegram polling.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/RuntimeSmokeCommand.cs`
//! (Chromium engine only per ADR-003).

use std::io::Write;
use std::path::PathBuf;

use serde::Serialize;

use dtek_bot_logic::ports::DayRendererPort;
use dtek_core::config::TelegramChannelOutageBotOptions;

/// Environment variable pointing to a provisioned `chrome-headless-shell` executable.
pub const HEADLESS_SHELL_ENV: &str = "DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE";

/// PNG dimension summary returned in `--runtime-smoke` JSON output.
#[derive(Debug, Clone, Serialize)]
pub struct PngSummary {
    pub bytes: usize,
    pub width: u32,
    pub height: u32,
}

/// Verifies an 8-byte PNG signature and positive IHDR width/height.
pub fn validate_png_bytes(image: &[u8]) -> Result<PngSummary, &'static str> {
    const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    let Some(sig) = image.get(..8) else {
        return Err("InvalidDataException");
    };
    if sig != PNG_SIG {
        return Err("InvalidDataException");
    }
    let width_bytes: [u8; 4] = image
        .get(16..20)
        .and_then(|s| s.try_into().ok())
        .ok_or("InvalidDataException")?;
    let height_bytes: [u8; 4] = image
        .get(20..24)
        .and_then(|s| s.try_into().ok())
        .ok_or("InvalidDataException")?;
    let width = u32::from_be_bytes(width_bytes);
    let height = u32::from_be_bytes(height_bytes);
    if width == 0 || height == 0 {
        return Err("InvalidDataException");
    }
    Ok(PngSummary {
        bytes: image.len(),
        width,
        height,
    })
}

/// Builds the synthetic 1-day `GPV1.1` schedule JSON used by `--runtime-smoke`.
#[must_use]
pub fn build_smoke_schedule_json(day_epoch: i64) -> String {
    let mut time_zone = serde_json::Map::new();
    let mut group_hours = serde_json::Map::new();
    for hour in 0_u32..24 {
        let key = (hour + 1).to_string();
        let label = format!("{hour:02}:00");
        time_zone.insert(key.clone(), serde_json::json!([label, label]));
        group_hours.insert(key, serde_json::Value::String("yes".to_string()));
    }
    let mut day_groups = serde_json::Map::new();
    day_groups.insert("GPV1.1".to_string(), serde_json::Value::Object(group_hours));
    let mut fact_data = serde_json::Map::new();
    fact_data.insert(day_epoch.to_string(), serde_json::Value::Object(day_groups));

    serde_json::json!({
        "preset": { "time_zone": time_zone },
        "fact": {
            "today": day_epoch,
            "data": fact_data,
        }
    })
    .to_string()
}

/// Executes `--runtime-smoke` using the provided `DayRendererPort` and environment reader.
pub async fn run_with_renderer(
    args: &[String],
    renderer: &dyn DayRendererPort,
    headless_shell_env: Option<&str>,
    base_dir: PathBuf,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32 {
    if !matches!(args, [only] if only == "--runtime-smoke") {
        let _ = writeln!(
            stderr,
            "Usage: --runtime-smoke (DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE must identify a provisioned chrome-headless-shell)"
        );
        return 2;
    }

    if headless_shell_env.is_none_or(|v| v.trim().is_empty()) {
        let _ = writeln!(
            stderr,
            "Runtime smoke requires DTEK_CHROME_HEADLESS_SHELL_EXECUTABLE; it never downloads a browser."
        );
        return 2;
    }

    let sqlite_ok = tokio::task::spawn_blocking(|| -> Result<(), &'static str> {
        let conn = rusqlite::Connection::open_in_memory().map_err(|_| "SqliteException")?;
        conn.execute_batch(
            "CREATE TABLE probe(value INTEGER NOT NULL); INSERT INTO probe VALUES(42);",
        )
        .map_err(|_| "SqliteException")?;
        let val: i64 = conn
            .query_row("SELECT value FROM probe;", [], |row| row.get(0))
            .map_err(|_| "SqliteException")?;
        if val != 42 {
            return Err("InvalidOperationException");
        }
        Ok(())
    })
    .await;

    if !matches!(sqlite_ok, Ok(Ok(()))) {
        let _ = writeln!(stderr, "Runtime smoke failed: SqliteException");
        return 1;
    }

    if dtek_core::time::try_resolve_timezone("Europe/Kyiv").is_err() {
        let _ = writeln!(stderr, "Runtime smoke failed: TimeZoneNotFoundException");
        return 1;
    }

    const DAY_EPOCH: i64 = 1_794_175_200;
    let schedule_json = build_smoke_schedule_json(DAY_EPOCH);
    let temp_dir = std::env::temp_dir();
    let options = TelegramChannelOutageBotOptions {
        template_directory: base_dir
            .join("templates")
            .join("html")
            .to_string_lossy()
            .into_owned(),
        browser_cache_directory: temp_dir
            .join("dtek-runtime-smoke-unused-cache")
            .to_string_lossy()
            .into_owned(),
        schedule_render_concurrency: 1,
        device_scale_factor: 1.0,
        render_timeout_seconds: 45,
        time_zone_id: "Europe/Kyiv".to_string(),
        schedule_image_renderer: "Chromium".to_string(),
        ..TelegramChannelOutageBotOptions::default()
    };

    let render_result = tokio::time::timeout(std::time::Duration::from_secs(100), async {
        let personal_bytes = renderer
            .render_personal(
                &schedule_json,
                "GPV1.1",
                DAY_EPOCH,
                "Runtime smoke",
                None,
                None,
                &options,
                &temp_dir,
            )
            .await
            .map_err(|e| e.kind_name())?;
        let regional_bytes = renderer
            .render_all_groups(&schedule_json, DAY_EPOCH, None, None, &options, &temp_dir)
            .await
            .map_err(|e| e.kind_name())?;
        let personal = validate_png_bytes(&personal_bytes)?;
        let regional = validate_png_bytes(&regional_bytes)?;
        Ok::<(PngSummary, PngSummary), &'static str>((personal, regional))
    })
    .await;

    let (personal, regional) = match render_result {
        Ok(Ok(pair)) => pair,
        Ok(Err(kind)) => {
            let _ = writeln!(stderr, "Runtime smoke failed: {kind}");
            return 1;
        }
        Err(_) => {
            let _ = writeln!(stderr, "Runtime smoke failed: TimeoutException");
            return 1;
        }
    };

    if let Ok(json) = serde_json::to_string(&serde_json::json!({
        "ok": true,
        "architecture": std::env::consts::ARCH,
        "runtime": concat!("rust-", env!("CARGO_PKG_VERSION")),
        "sqlite": "ok",
        "renderers": {
            "chromium": {
                "personal": personal,
                "regional": regional,
            }
        }
    })) {
        let _ = writeln!(stdout, "{json}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use dtek_bot_logic::test_doubles::MockDayRendererPort;

    #[tokio::test]
    async fn runtime_smoke_validates_env_sqlite_tz_and_png() {
        let renderer = MockDayRendererPort::default();
        let mut out = Vec::new();
        let mut err = Vec::new();

        // Missing env var -> exit 2
        let code_missing = run_with_renderer(
            &["--runtime-smoke".into()],
            &renderer,
            None,
            PathBuf::from("."),
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code_missing, 2);

        // With env var -> exit 0 and JSON ok
        out.clear();
        err.clear();
        let code_ok = run_with_renderer(
            &["--runtime-smoke".into()],
            &renderer,
            Some("/opt/chrome-headless-shell"),
            PathBuf::from("."),
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code_ok, 0, "stderr: {}", String::from_utf8_lossy(&err));
        let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(json["ok"], true);
        assert_eq!(json["sqlite"], "ok");
        assert_eq!(json["renderers"]["chromium"]["personal"]["width"], 1);
        assert_eq!(json["renderers"]["chromium"]["regional"]["height"], 1);
    }
}
