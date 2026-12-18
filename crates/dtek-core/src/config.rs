use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Component, Path};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::{InitDataValidationConfig, TelegramWebAppLaunchToken};
use crate::error::CoreError;
use crate::regions::OE_OUTAGE_REGIONS;

/// Environment variable specifying an optional external JSON configuration overlay.
pub const DTEK_CONFIG_FILE_ENV: &str = "DTEK_CONFIG_FILE";

/// Default schedule image renderer engine (`Chromium`, matching ADR-003).
pub const DEFAULT_SCHEDULE_IMAGE_RENDERER: &str = "Chromium";

/// Deployment environment classification matching `.NET` `IHostEnvironment`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEnvironment {
    Development,
    Staging,
    Production,
    Custom(String),
}

impl AppEnvironment {
    pub fn from_name(name: &str) -> Self {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("Production") {
            Self::Production
        } else if trimmed.eq_ignore_ascii_case("Development") {
            Self::Development
        } else if trimmed.eq_ignore_ascii_case("Staging") {
            Self::Staging
        } else {
            Self::Custom(trimmed.to_string())
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Development => "Development",
            Self::Staging => "Staging",
            Self::Production => "Production",
            Self::Custom(name) => name.as_str(),
        }
    }

    pub fn is_production(&self) -> bool {
        matches!(self, Self::Production)
    }

    pub fn is_development(&self) -> bool {
        matches!(self, Self::Development)
    }
}

/// Case-insensitive hierarchical configuration node implementing `.NET` `IConfiguration`
/// layering (`appsettings.json` -> `appsettings.{env}.json` -> env -> `DTEK_CONFIG_FILE` -> env).
#[derive(Clone, Default)]
pub struct ConfigNode {
    /// Original key casing -> child node (keyed by ASCII-lowercase for case-insensitive lookup).
    children: IndexMap<String, (String, ConfigNode)>,
    /// Leaf value when this node holds a scalar (`Some(None)` represents explicit JSON `null`).
    value: Option<Option<String>>,
    /// Tracks whether this node was explicitly assigned an empty JSON array (`[]`).
    explicit_empty_array: bool,
}

impl fmt::Debug for ConfigNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("ConfigNode");
        if !self.children.is_empty() {
            let keys: Vec<&str> = self
                .children
                .values()
                .map(|(orig_key, _)| orig_key.as_str())
                .collect();
            s.field("keys", &keys);
        }
        if let Some(val) = &self.value {
            let display = if val.is_some() { "[REDACTED]" } else { "null" };
            s.field("value", &display);
        }
        s.finish()
    }
}

impl ConfigNode {
    pub fn new() -> Self {
        Self::default()
    }

    /// Merges a JSON string (supporting `//`, `/* */` comments and trailing commas like `.NET`)
    /// into this configuration tree.
    pub fn merge_json_str(&mut self, raw: &str, source_label: &str) -> Result<(), CoreError> {
        let cleaned = strip_json_comments_and_trailing_commas(raw);
        let parsed: Value = serde_json::from_str(&cleaned).map_err(|e| CoreError::ConfigFile {
            path: source_label.to_string(),
            message: e.to_string(),
        })?;
        self.merge_json_value(&parsed);
        Ok(())
    }

    /// Reads and merges a JSON file. When `optional` is `true`, missing files are ignored.
    pub fn merge_json_file(&mut self, path: &Path, optional: bool) -> Result<(), CoreError> {
        if optional && !path.exists() {
            return Ok(());
        }
        let raw = std::fs::read_to_string(path).map_err(|e| CoreError::ConfigFile {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
        // Strip UTF-8 BOM if present.
        let content = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        self.merge_json_str(content, &path.display().to_string())
    }

    /// Applies `.NET` `DeploymentConfiguration.AddDeploymentConfiguration` semantics:
    /// - empty/whitespace path -> no-op
    /// - relative or non-fully-qualified path -> fail-closed `CoreError::RelativeConfigFile`
    /// - missing or invalid JSON -> fail-closed `CoreError::ConfigFile`
    /// - re-applies `env` AFTER loading `DTEK_CONFIG_FILE` so env vars always take precedence.
    pub fn apply_deployment_configuration<I, K, V>(
        &mut self,
        config_file: Option<&str>,
        env: I,
    ) -> Result<(), CoreError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let Some(path_str) = config_file.filter(|s| !s.trim().is_empty()) else {
            return Ok(());
        };
        if !is_path_fully_qualified(path_str) {
            return Err(CoreError::RelativeConfigFile);
        }
        self.merge_json_file(Path::new(path_str), false)?;
        self.merge_env(env);
        Ok(())
    }

    /// Merges environment variables using `.NET` `__` nesting separator and case-insensitive keys.
    /// Single `_` and `-` are preserved literally.
    pub fn merge_env<I, K, V>(&mut self, env: I)
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        for (k, v) in env {
            let key = k.as_ref();
            if key.is_empty() {
                continue;
            }
            let segments: Vec<&str> = key.split("__").collect();
            self.set_path(&segments, Some(v.as_ref().to_string()));
        }
    }

    fn merge_json_value(&mut self, value: &Value) {
        match value {
            Value::Null => {
                self.children.clear();
                self.explicit_empty_array = false;
                self.value = Some(None);
            }
            Value::Bool(b) => {
                self.explicit_empty_array = false;
                self.value = Some(Some(if *b { "true" } else { "false" }.to_string()));
            }
            Value::Number(n) => {
                self.explicit_empty_array = false;
                self.value = Some(Some(n.to_string()));
            }
            Value::String(s) => {
                self.explicit_empty_array = false;
                self.value = Some(Some(s.clone()));
            }
            Value::Array(items) => {
                self.children.clear();
                self.value = None;
                self.explicit_empty_array = items.is_empty();
                for (idx, item) in items.iter().enumerate() {
                    let key = idx.to_string();
                    let entry = self
                        .children
                        .entry(key.clone())
                        .or_insert_with(|| (key, ConfigNode::new()));
                    entry.1.merge_json_value(item);
                }
            }
            Value::Object(map) => {
                self.explicit_empty_array = false;
                if matches!(self.value, Some(None)) {
                    self.value = None;
                }
                for (k, v) in map {
                    let lower = k.to_ascii_lowercase();
                    if let Some((_, existing)) = self.children.get_mut(&lower) {
                        existing.merge_json_value(v);
                    } else {
                        let mut child = ConfigNode::new();
                        child.merge_json_value(v);
                        self.children.insert(lower, (k.clone(), child));
                    }
                }
            }
        }
    }

    fn set_path(&mut self, segments: &[&str], value: Option<String>) {
        let Some((&first, rest)) = segments.split_first() else {
            self.explicit_empty_array = false;
            self.value = Some(value);
            return;
        };
        self.explicit_empty_array = false;
        if matches!(self.value, Some(None)) {
            self.value = None;
        }
        let lower = first.to_ascii_lowercase();
        let (_, child) = self
            .children
            .entry(lower)
            .or_insert_with(|| (first.to_string(), ConfigNode::new()));
        child.set_path(rest, value);
    }

    /// Returns a child section by case-insensitive key.
    pub fn section(&self, key: &str) -> Option<&ConfigNode> {
        self.children
            .get(&key.to_ascii_lowercase())
            .map(|(_, node)| node)
    }

    /// Returns the raw scalar string if present and non-null.
    pub fn scalar(&self, key: &str) -> Option<&str> {
        match self.section(key)?.value.as_ref()? {
            Some(s) => Some(s.as_str()),
            None => None,
        }
    }

    /// Returns `true` when `key` is present with explicit JSON `null`.
    pub fn is_explicit_null(&self, key: &str) -> bool {
        matches!(self.section(key).and_then(|n| n.value.as_ref()), Some(None))
    }

    pub fn bind_string(&self, key: &str, target: &mut String) {
        if let Some(val) = self.scalar(key) {
            *target = val.to_string();
        }
    }

    pub fn bind_opt_string(&self, key: &str, target: &mut Option<String>) {
        if let Some(node) = self.section(key) {
            match node.value.as_ref() {
                Some(Some(s)) => *target = Some(s.clone()),
                Some(None) => *target = None,
                None => {}
            }
        }
    }

    pub fn bind_bool(&self, key: &str, target: &mut bool) -> Result<(), CoreError> {
        let Some(raw) = self.scalar(key) else {
            return Ok(());
        };
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("true") {
            *target = true;
            Ok(())
        } else if trimmed.eq_ignore_ascii_case("false") {
            *target = false;
            Ok(())
        } else {
            Err(CoreError::ConfigValidation(format!(
                "invalid boolean for '{key}': '{raw}'"
            )))
        }
    }

    pub fn bind_i32(&self, key: &str, target: &mut i32) -> Result<(), CoreError> {
        let Some(raw) = self.scalar(key) else {
            return Ok(());
        };
        *target = raw.trim().parse::<i32>().map_err(|_| {
            CoreError::ConfigValidation(format!("invalid integer for '{key}': '{raw}'"))
        })?;
        Ok(())
    }

    pub fn bind_opt_i32(&self, key: &str, target: &mut Option<i32>) -> Result<(), CoreError> {
        let Some(node) = self.section(key) else {
            return Ok(());
        };
        match node.value.as_ref() {
            Some(None) => {
                *target = None;
                Ok(())
            }
            Some(Some(raw)) if raw.trim().is_empty() => {
                *target = None;
                Ok(())
            }
            Some(Some(raw)) => {
                let parsed = raw.trim().parse::<i32>().map_err(|_| {
                    CoreError::ConfigValidation(format!("invalid integer for '{key}': '{raw}'"))
                })?;
                *target = Some(parsed);
                Ok(())
            }
            None => Ok(()),
        }
    }

    pub fn bind_f64(&self, key: &str, target: &mut f64) -> Result<(), CoreError> {
        let Some(raw) = self.scalar(key) else {
            return Ok(());
        };
        let parsed = raw.trim().parse::<f64>().map_err(|_| {
            CoreError::ConfigValidation(format!("invalid number for '{key}': '{raw}'"))
        })?;
        if !parsed.is_finite() {
            return Err(CoreError::ConfigValidation(format!(
                "non-finite number for '{key}'"
            )));
        }
        *target = parsed;
        Ok(())
    }

    /// Reads an array (from JSON array or `__0`, `__1` env keys) ordered numerically by index.
    pub fn bind_string_list(&self, key: &str, target: &mut Vec<String>) {
        let Some(node) = self.section(key) else {
            return;
        };
        if node.children.is_empty() {
            if node.explicit_empty_array {
                target.clear();
            }
            return;
        }
        let mut indexed: Vec<(usize, String)> = Vec::new();
        for (k, (_, child)) in &node.children {
            if let (Ok(idx), Some(Some(val))) = (k.parse::<usize>(), child.value.as_ref()) {
                indexed.push((idx, val.clone()));
            }
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        *target = indexed.into_iter().map(|(_, v)| v).collect();
    }

    pub fn bind_opt_string_list(&self, key: &str, target: &mut Option<Vec<String>>) {
        let Some(node) = self.section(key) else {
            return;
        };
        if matches!(node.value.as_ref(), Some(None)) {
            *target = None;
            return;
        }
        if node.children.is_empty() {
            if node.explicit_empty_array {
                *target = Some(Vec::new());
            }
            return;
        }
        let mut items = Vec::new();
        self.bind_string_list(key, &mut items);
        *target = Some(items);
    }

    pub fn bind_i64_list(&self, key: &str, target: &mut Vec<i64>) -> Result<(), CoreError> {
        let Some(node) = self.section(key) else {
            return Ok(());
        };
        if node.children.is_empty() {
            if node.explicit_empty_array {
                target.clear();
            }
            return Ok(());
        }
        let mut indexed: Vec<(usize, i64)> = Vec::new();
        for (k, (_, child)) in &node.children {
            if let (Ok(idx), Some(Some(raw))) = (k.parse::<usize>(), child.value.as_ref()) {
                let parsed = raw.trim().parse::<i64>().map_err(|_| {
                    CoreError::ConfigValidation(format!(
                        "invalid 64-bit integer for '{key}:{k}': '{raw}'"
                    ))
                })?;
                indexed.push((idx, parsed));
            }
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        *target = indexed.into_iter().map(|(_, v)| v).collect();
        Ok(())
    }

    /// Merges dictionary entries into `target` case-insensitively (updating existing case-matched keys
    /// or inserting new keys preserving original casing, matching `.NET` `Dictionary<string, string>` binding).
    pub fn merge_string_map(&self, key: &str, target: &mut BTreeMap<String, String>) {
        let Some(node) = self.section(key) else {
            return;
        };
        for (_, (orig_key, child)) in &node.children {
            if let Some(Some(val)) = child.value.as_ref() {
                let existing_key = target
                    .keys()
                    .find(|k| k.eq_ignore_ascii_case(orig_key))
                    .cloned();
                if let Some(existing) = existing_key {
                    target.insert(existing, val.clone());
                } else {
                    target.insert(orig_key.clone(), val.clone());
                }
            }
        }
    }
}

/// Checks `.NET` `Path.IsPathFullyQualified(path)` semantics cross-platform.
pub fn is_path_fully_qualified(path: &str) -> bool {
    let p = Path::new(path);
    if !p.is_absolute() {
        return false;
    }
    #[cfg(windows)]
    {
        let mut comps = p.components();
        matches!(
            (comps.next(), comps.next()),
            (Some(Component::Prefix(_)), Some(Component::RootDir))
        )
    }
    #[cfg(not(windows))]
    {
        matches!(p.components().next(), Some(Component::RootDir))
    }
}

/// Strips `//` line comments, `/* */` block comments, and trailing commas before `}` or `]`
/// outside JSON string literals, matching `.NET` `JsonConfigurationProvider`.
pub fn strip_json_comments_and_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            no_comments.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            no_comments.push(b);
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    no_comments.push(b'\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }

        no_comments.push(b);
        i += 1;
    }

    // Second pass: remove trailing commas immediately preceding `}` or `]` outside strings.
    let mut out = Vec::with_capacity(no_comments.len());
    let mut j = 0usize;
    in_string = false;
    escaped = false;
    while j < no_comments.len() {
        let b = no_comments[j];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            j += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b);
            j += 1;
            continue;
        }
        if b == b',' {
            let mut lookahead = j + 1;
            while lookahead < no_comments.len()
                && matches!(no_comments[lookahead], b' ' | b'\t' | b'\r' | b'\n')
            {
                lookahead += 1;
            }
            if lookahead < no_comments.len() && matches!(no_comments[lookahead], b'}' | b']') {
                j += 1;
                continue;
            }
        }
        out.push(b);
        j += 1;
    }

    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

// ============================================================================
// Typed Options structs matching C# Options 1:1
// ============================================================================

/// Options for `TelegramChannelOutageBot` section (`TelegramChannelOutageBotOptions.cs`).
/// Note: `WidgetsBetaEnabled` is intentionally omitted from active behavior per ADR-004.
#[derive(Clone, Serialize, Deserialize)]
pub struct TelegramChannelOutageBotOptions {
    pub enabled: bool,
    pub bot_token: String,
    pub telegram_get_updates_timeout_seconds: i32,
    pub update_concurrency: i32,
    pub concurrent_update_kinds: Option<Vec<String>>,
    pub update_ownership_audit_percent: i32,
    pub sync_interval_minutes: i32,
    pub fast_regional_publication_enabled: bool,
    pub fast_regional_publication_site_probe_enabled: bool,
    pub regional_schedule_watch_seconds: i32,
    pub regional_publication_slice_limit: i32,
    pub regional_publication_slice_seconds: i32,
    pub regional_publication_burst_seconds: i32,
    pub fetch_timeout_seconds: i32,
    pub dtek_address_cache_minutes: i32,
    pub dtek_schedule_cache_seconds: i32,
    pub dtek_minimum_request_interval_ms: i32,
    pub dtek_browser_assist_enabled: bool,
    pub dtek_protection_cooldown_minutes: i32,
    pub dtek_max_protection_cooldown_minutes: i32,
    pub source_sync_alert_delay_minutes: i32,
    pub status_dashboard_enabled: bool,
    pub publish_community_status: bool,
    pub session_timeout_minutes: i32,
    pub setup_web_app_enabled: bool,
    pub setup_web_app_url: String,
    pub setup_web_app_authentication_enabled: bool,
    pub setup_web_app_button_text: String,
    pub admin_user_ids: Vec<i64>,
    pub time_zone_id: String,

    pub data_directory: String,
    pub state_database_file_name: String,
    pub resolved_address_schedule_database_file_name: String,
    pub resolved_schedule_compact_payloads_enabled: bool,
    pub resolved_schedule_compress_payloads_enabled: bool,
    pub resolved_schedule_retention_enabled: bool,
    pub resolved_schedule_retention_batch_size: i32,
    pub resolved_schedule_retention_interval_seconds: i32,
    pub replay_notification_chat_id: String,
    pub replay_notification_message_thread_id: Option<i32>,
    pub state_file_name: String,
    pub browser_cache_directory: String,

    pub template_directory: String,
    pub template_file_name: String,
    pub schedule_image_template_id: String,
    pub custom_image_template_html: Option<String>,
    pub schedule_image_renderer: String,
    pub render_timeout_seconds: i32,
    pub schedule_delivery_concurrency: i32,
    pub schedule_delivery_queue_capacity: i32,
    pub schedule_render_concurrency: i32,
    pub schedule_render_queue_capacity: i32,
    pub schedule_image_cache_entries: i32,
    pub schedule_image_cache_megabytes: i32,
    pub schedule_image_cache_minutes: i32,
    pub viewport_width: i32,
    pub viewport_height: i32,
    pub device_scale_factor: f64,
    pub temporary_schedule: bool,
    pub highlight_current_time: bool,
    pub skip_publish_when_no_outages: bool,

    pub open_ai_enabled: bool,
    pub open_ai_api_key: String,
    pub open_ai_model: String,
    pub open_ai_chat_completions_url: String,
    pub open_ai_timeout_seconds: i32,
    pub open_ai_temperature: f64,
    pub open_ai_max_tokens: i32,
    pub open_ai_assistant_enabled: bool,
    pub assistant_full_text_log_enabled: bool,
    pub assistant_full_text_log_retained_file_count_limit: i32,
    pub open_ai_assistant_auto_reply_on_free_text: bool,
    pub open_ai_assistant_max_input_chars: i32,
    pub open_ai_assistant_context_max_subscriptions: i32,
    pub open_ai_assistant_temperature: f64,
    pub open_ai_assistant_max_tokens: i32,
    pub power_mcp_url: String,
    pub power_mcp_token: String,
    pub power_mcp_timeout_seconds: i32,
    pub power_mcp_statistics_timeout_seconds: i32,
    pub open_ai_assistant_max_tool_rounds: i32,
    pub open_ai_assistant_max_tool_calls: i32,
    pub open_ai_assistant_history_turns: i32,
    pub open_ai_assistant_history_minutes: i32,
    pub open_ai_assistant_structured_context_hours: i32,
    pub open_ai_intent_routing_enabled: bool,
    pub open_ai_intent_routing_max_input_chars: i32,
    pub open_ai_intent_routing_temperature: f64,
    pub open_ai_intent_routing_max_tokens: i32,
    pub open_ai_address_wizard_enabled: bool,
    pub open_ai_address_wizard_max_input_chars: i32,
    pub open_ai_address_wizard_temperature: f64,
    pub open_ai_address_wizard_max_tokens: i32,

    pub region_sources: BTreeMap<String, String>,
    pub region_affiliations: BTreeMap<String, String>,
    pub regions_without_city: Vec<String>,
}

impl Default for TelegramChannelOutageBotOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            bot_token: String::new(),
            telegram_get_updates_timeout_seconds: 20,
            update_concurrency: 5,
            concurrent_update_kinds: None,
            update_ownership_audit_percent: 0,
            sync_interval_minutes: 5,
            fast_regional_publication_enabled: true,
            fast_regional_publication_site_probe_enabled: false,
            regional_schedule_watch_seconds: 0,
            regional_publication_slice_limit: 12,
            regional_publication_slice_seconds: 10,
            regional_publication_burst_seconds: 20,
            fetch_timeout_seconds: 120,
            dtek_address_cache_minutes: 10,
            dtek_schedule_cache_seconds: 60,
            dtek_minimum_request_interval_ms: 750,
            dtek_browser_assist_enabled: true,
            dtek_protection_cooldown_minutes: 5,
            dtek_max_protection_cooldown_minutes: 30,
            source_sync_alert_delay_minutes: 60,
            status_dashboard_enabled: false,
            publish_community_status: false,
            session_timeout_minutes: 120,
            setup_web_app_enabled: false,
            setup_web_app_url: String::new(),
            setup_web_app_authentication_enabled: false,
            setup_web_app_button_text: "Вказати адресу".to_string(),
            admin_user_ids: Vec::new(),
            time_zone_id: "Europe/Kyiv".to_string(),
            data_directory: "data".to_string(),
            state_database_file_name: "telegram-channel-outage-bot-state.db".to_string(),
            resolved_address_schedule_database_file_name:
                "telegram-channel-outage-bot-resolved-schedules.db".to_string(),
            resolved_schedule_compact_payloads_enabled: false,
            resolved_schedule_compress_payloads_enabled: false,
            resolved_schedule_retention_enabled: true,
            resolved_schedule_retention_batch_size: 500,
            resolved_schedule_retention_interval_seconds: 60,
            replay_notification_chat_id: String::new(),
            replay_notification_message_thread_id: None,
            state_file_name: "telegram-channel-outage-bot-state.json".to_string(),
            browser_cache_directory: "outage-day/browser".to_string(),
            template_directory: "templates/html".to_string(),
            template_file_name: "day-template.html".to_string(),
            schedule_image_template_id: "standard".to_string(),
            custom_image_template_html: None,
            schedule_image_renderer: DEFAULT_SCHEDULE_IMAGE_RENDERER.to_string(),
            render_timeout_seconds: 45,
            schedule_delivery_concurrency: 4,
            schedule_delivery_queue_capacity: 128,
            schedule_render_concurrency: 2,
            schedule_render_queue_capacity: 64,
            schedule_image_cache_entries: 512,
            schedule_image_cache_megabytes: 48,
            schedule_image_cache_minutes: 30,
            viewport_width: 860,
            viewport_height: 1400,
            device_scale_factor: 1.5,
            temporary_schedule: true,
            highlight_current_time: false,
            skip_publish_when_no_outages: false,
            open_ai_enabled: false,
            open_ai_api_key: String::new(),
            open_ai_model: "gpt-5.2".to_string(),
            open_ai_chat_completions_url: "https://api.openai.com/v1/chat/completions".to_string(),
            open_ai_timeout_seconds: 300,
            open_ai_temperature: 0.2,
            open_ai_max_tokens: 180,
            open_ai_assistant_enabled: true,
            assistant_full_text_log_enabled: false,
            assistant_full_text_log_retained_file_count_limit: 3,
            open_ai_assistant_auto_reply_on_free_text: true,
            open_ai_assistant_max_input_chars: 1000,
            open_ai_assistant_context_max_subscriptions: 6,
            open_ai_assistant_temperature: 0.25,
            open_ai_assistant_max_tokens: 900,
            power_mcp_url: "https://power-api-mcp.example.invalid/mcp".to_string(),
            power_mcp_token: String::new(),
            power_mcp_timeout_seconds: 20,
            power_mcp_statistics_timeout_seconds: 30,
            open_ai_assistant_max_tool_rounds: 6,
            open_ai_assistant_max_tool_calls: 12,
            open_ai_assistant_history_turns: 4,
            open_ai_assistant_history_minutes: 20,
            open_ai_assistant_structured_context_hours: 24,
            open_ai_intent_routing_enabled: true,
            open_ai_intent_routing_max_input_chars: 320,
            open_ai_intent_routing_temperature: 0.05,
            open_ai_intent_routing_max_tokens: 120,
            open_ai_address_wizard_enabled: true,
            open_ai_address_wizard_max_input_chars: 280,
            open_ai_address_wizard_temperature: 0.05,
            open_ai_address_wizard_max_tokens: 180,
            region_sources: BTreeMap::new(),
            region_affiliations: BTreeMap::new(),
            regions_without_city: vec!["k".to_string(), "kyiv".to_string()],
        }
    }
}

impl TelegramChannelOutageBotOptions {
    pub const SECTION_NAME: &'static str = "TelegramChannelOutageBot";

    pub fn bind_from_section(section: &ConfigNode) -> Result<Self, CoreError> {
        let mut opts = Self::default();
        section.bind_bool("Enabled", &mut opts.enabled)?;
        section.bind_string("BotToken", &mut opts.bot_token);
        section.bind_i32(
            "TelegramGetUpdatesTimeoutSeconds",
            &mut opts.telegram_get_updates_timeout_seconds,
        )?;
        section.bind_i32("UpdateConcurrency", &mut opts.update_concurrency)?;
        section.bind_opt_string_list("ConcurrentUpdateKinds", &mut opts.concurrent_update_kinds);
        section.bind_i32(
            "UpdateOwnershipAuditPercent",
            &mut opts.update_ownership_audit_percent,
        )?;
        section.bind_i32("SyncIntervalMinutes", &mut opts.sync_interval_minutes)?;
        section.bind_bool(
            "FastRegionalPublicationEnabled",
            &mut opts.fast_regional_publication_enabled,
        )?;
        section.bind_bool(
            "FastRegionalPublicationSiteProbeEnabled",
            &mut opts.fast_regional_publication_site_probe_enabled,
        )?;
        section.bind_i32(
            "RegionalScheduleWatchSeconds",
            &mut opts.regional_schedule_watch_seconds,
        )?;
        section.bind_i32(
            "RegionalPublicationSliceLimit",
            &mut opts.regional_publication_slice_limit,
        )?;
        section.bind_i32(
            "RegionalPublicationSliceSeconds",
            &mut opts.regional_publication_slice_seconds,
        )?;
        section.bind_i32(
            "RegionalPublicationBurstSeconds",
            &mut opts.regional_publication_burst_seconds,
        )?;
        section.bind_i32("FetchTimeoutSeconds", &mut opts.fetch_timeout_seconds)?;
        section.bind_i32(
            "DtekAddressCacheMinutes",
            &mut opts.dtek_address_cache_minutes,
        )?;
        section.bind_i32(
            "DtekScheduleCacheSeconds",
            &mut opts.dtek_schedule_cache_seconds,
        )?;
        section.bind_i32(
            "DtekMinimumRequestIntervalMs",
            &mut opts.dtek_minimum_request_interval_ms,
        )?;
        section.bind_bool(
            "DtekBrowserAssistEnabled",
            &mut opts.dtek_browser_assist_enabled,
        )?;
        section.bind_i32(
            "DtekProtectionCooldownMinutes",
            &mut opts.dtek_protection_cooldown_minutes,
        )?;
        section.bind_i32(
            "DtekMaxProtectionCooldownMinutes",
            &mut opts.dtek_max_protection_cooldown_minutes,
        )?;
        section.bind_i32(
            "SourceSyncAlertDelayMinutes",
            &mut opts.source_sync_alert_delay_minutes,
        )?;
        section.bind_bool("StatusDashboardEnabled", &mut opts.status_dashboard_enabled)?;
        section.bind_bool("PublishCommunityStatus", &mut opts.publish_community_status)?;
        section.bind_i32("SessionTimeoutMinutes", &mut opts.session_timeout_minutes)?;
        section.bind_bool("SetupWebAppEnabled", &mut opts.setup_web_app_enabled)?;
        section.bind_string("SetupWebAppUrl", &mut opts.setup_web_app_url);
        section.bind_bool(
            "SetupWebAppAuthenticationEnabled",
            &mut opts.setup_web_app_authentication_enabled,
        )?;
        section.bind_string("SetupWebAppButtonText", &mut opts.setup_web_app_button_text);
        section.bind_i64_list("AdminUserIds", &mut opts.admin_user_ids)?;
        section.bind_string("TimeZoneId", &mut opts.time_zone_id);

        section.bind_string("DataDirectory", &mut opts.data_directory);
        section.bind_string("StateDatabaseFileName", &mut opts.state_database_file_name);
        section.bind_string(
            "ResolvedAddressScheduleDatabaseFileName",
            &mut opts.resolved_address_schedule_database_file_name,
        );
        section.bind_bool(
            "ResolvedScheduleCompactPayloadsEnabled",
            &mut opts.resolved_schedule_compact_payloads_enabled,
        )?;
        section.bind_bool(
            "ResolvedScheduleCompressPayloadsEnabled",
            &mut opts.resolved_schedule_compress_payloads_enabled,
        )?;
        section.bind_bool(
            "ResolvedScheduleRetentionEnabled",
            &mut opts.resolved_schedule_retention_enabled,
        )?;
        section.bind_i32(
            "ResolvedScheduleRetentionBatchSize",
            &mut opts.resolved_schedule_retention_batch_size,
        )?;
        section.bind_i32(
            "ResolvedScheduleRetentionIntervalSeconds",
            &mut opts.resolved_schedule_retention_interval_seconds,
        )?;
        section.bind_string(
            "ReplayNotificationChatId",
            &mut opts.replay_notification_chat_id,
        );
        section.bind_opt_i32(
            "ReplayNotificationMessageThreadId",
            &mut opts.replay_notification_message_thread_id,
        )?;
        section.bind_string("StateFileName", &mut opts.state_file_name);
        section.bind_string("BrowserCacheDirectory", &mut opts.browser_cache_directory);

        section.bind_string("TemplateDirectory", &mut opts.template_directory);
        section.bind_string("TemplateFileName", &mut opts.template_file_name);
        section.bind_string(
            "ScheduleImageTemplateId",
            &mut opts.schedule_image_template_id,
        );
        section.bind_opt_string(
            "CustomImageTemplateHtml",
            &mut opts.custom_image_template_html,
        );
        section.bind_string("ScheduleImageRenderer", &mut opts.schedule_image_renderer);
        section.bind_i32("RenderTimeoutSeconds", &mut opts.render_timeout_seconds)?;
        section.bind_i32(
            "ScheduleDeliveryConcurrency",
            &mut opts.schedule_delivery_concurrency,
        )?;
        section.bind_i32(
            "ScheduleDeliveryQueueCapacity",
            &mut opts.schedule_delivery_queue_capacity,
        )?;
        section.bind_i32(
            "ScheduleRenderConcurrency",
            &mut opts.schedule_render_concurrency,
        )?;
        section.bind_i32(
            "ScheduleRenderQueueCapacity",
            &mut opts.schedule_render_queue_capacity,
        )?;
        section.bind_i32(
            "ScheduleImageCacheEntries",
            &mut opts.schedule_image_cache_entries,
        )?;
        section.bind_i32(
            "ScheduleImageCacheMegabytes",
            &mut opts.schedule_image_cache_megabytes,
        )?;
        section.bind_i32(
            "ScheduleImageCacheMinutes",
            &mut opts.schedule_image_cache_minutes,
        )?;
        section.bind_i32("ViewportWidth", &mut opts.viewport_width)?;
        section.bind_i32("ViewportHeight", &mut opts.viewport_height)?;
        section.bind_f64("DeviceScaleFactor", &mut opts.device_scale_factor)?;
        section.bind_bool("TemporarySchedule", &mut opts.temporary_schedule)?;
        section.bind_bool("HighlightCurrentTime", &mut opts.highlight_current_time)?;
        section.bind_bool(
            "SkipPublishWhenNoOutages",
            &mut opts.skip_publish_when_no_outages,
        )?;

        section.bind_bool("OpenAiEnabled", &mut opts.open_ai_enabled)?;
        section.bind_string("OpenAiApiKey", &mut opts.open_ai_api_key);
        section.bind_string("OpenAiModel", &mut opts.open_ai_model);
        section.bind_string(
            "OpenAiChatCompletionsUrl",
            &mut opts.open_ai_chat_completions_url,
        );
        section.bind_i32("OpenAiTimeoutSeconds", &mut opts.open_ai_timeout_seconds)?;
        section.bind_f64("OpenAiTemperature", &mut opts.open_ai_temperature)?;
        section.bind_i32("OpenAiMaxTokens", &mut opts.open_ai_max_tokens)?;
        section.bind_bool(
            "OpenAiAssistantEnabled",
            &mut opts.open_ai_assistant_enabled,
        )?;
        section.bind_bool(
            "AssistantFullTextLogEnabled",
            &mut opts.assistant_full_text_log_enabled,
        )?;
        section.bind_i32(
            "AssistantFullTextLogRetainedFileCountLimit",
            &mut opts.assistant_full_text_log_retained_file_count_limit,
        )?;
        section.bind_bool(
            "OpenAiAssistantAutoReplyOnFreeText",
            &mut opts.open_ai_assistant_auto_reply_on_free_text,
        )?;
        section.bind_i32(
            "OpenAiAssistantMaxInputChars",
            &mut opts.open_ai_assistant_max_input_chars,
        )?;
        section.bind_i32(
            "OpenAiAssistantContextMaxSubscriptions",
            &mut opts.open_ai_assistant_context_max_subscriptions,
        )?;
        section.bind_f64(
            "OpenAiAssistantTemperature",
            &mut opts.open_ai_assistant_temperature,
        )?;
        section.bind_i32(
            "OpenAiAssistantMaxTokens",
            &mut opts.open_ai_assistant_max_tokens,
        )?;
        section.bind_string("PowerMcpUrl", &mut opts.power_mcp_url);
        section.bind_string("PowerMcpToken", &mut opts.power_mcp_token);
        section.bind_i32(
            "PowerMcpTimeoutSeconds",
            &mut opts.power_mcp_timeout_seconds,
        )?;
        section.bind_i32(
            "PowerMcpStatisticsTimeoutSeconds",
            &mut opts.power_mcp_statistics_timeout_seconds,
        )?;
        section.bind_i32(
            "OpenAiAssistantMaxToolRounds",
            &mut opts.open_ai_assistant_max_tool_rounds,
        )?;
        section.bind_i32(
            "OpenAiAssistantMaxToolCalls",
            &mut opts.open_ai_assistant_max_tool_calls,
        )?;
        section.bind_i32(
            "OpenAiAssistantHistoryTurns",
            &mut opts.open_ai_assistant_history_turns,
        )?;
        section.bind_i32(
            "OpenAiAssistantHistoryMinutes",
            &mut opts.open_ai_assistant_history_minutes,
        )?;
        section.bind_i32(
            "OpenAiAssistantStructuredContextHours",
            &mut opts.open_ai_assistant_structured_context_hours,
        )?;
        section.bind_bool(
            "OpenAiIntentRoutingEnabled",
            &mut opts.open_ai_intent_routing_enabled,
        )?;
        section.bind_i32(
            "OpenAiIntentRoutingMaxInputChars",
            &mut opts.open_ai_intent_routing_max_input_chars,
        )?;
        section.bind_f64(
            "OpenAiIntentRoutingTemperature",
            &mut opts.open_ai_intent_routing_temperature,
        )?;
        section.bind_i32(
            "OpenAiIntentRoutingMaxTokens",
            &mut opts.open_ai_intent_routing_max_tokens,
        )?;
        section.bind_bool(
            "OpenAiAddressWizardEnabled",
            &mut opts.open_ai_address_wizard_enabled,
        )?;
        section.bind_i32(
            "OpenAiAddressWizardMaxInputChars",
            &mut opts.open_ai_address_wizard_max_input_chars,
        )?;
        section.bind_f64(
            "OpenAiAddressWizardTemperature",
            &mut opts.open_ai_address_wizard_temperature,
        )?;
        section.bind_i32(
            "OpenAiAddressWizardMaxTokens",
            &mut opts.open_ai_address_wizard_max_tokens,
        )?;

        section.merge_string_map("RegionSources", &mut opts.region_sources);
        section.merge_string_map("RegionAffiliations", &mut opts.region_affiliations);
        section.bind_string_list("RegionsWithoutCity", &mut opts.regions_without_city);

        Ok(opts)
    }
}

impl fmt::Debug for TelegramChannelOutageBotOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramChannelOutageBotOptions")
            .field("enabled", &self.enabled)
            .field("bot_token", &"[REDACTED]")
            .field("open_ai_enabled", &self.open_ai_enabled)
            .field("open_ai_api_key", &"[REDACTED]")
            .field("open_ai_model", &self.open_ai_model)
            .field("power_mcp_url", &self.power_mcp_url)
            .field("power_mcp_token", &"[REDACTED]")
            .field("time_zone_id", &self.time_zone_id)
            .field("data_directory", &self.data_directory)
            .field("schedule_image_renderer", &self.schedule_image_renderer)
            .field("region_sources_count", &self.region_sources.len())
            .finish_non_exhaustive()
    }
}

/// Options for `DtekDataApi` section (`DtekDataApiOptions.cs`).
#[derive(Clone, Serialize, Deserialize)]
pub struct DtekDataApiOptions {
    pub enabled: bool,
    pub change_feed_enabled: bool,
    pub automatic_bootstrap: bool,
    pub base_url: String,
    pub service_token: String,
    pub migration_mapping_path: String,
    pub report_telegram_status_enabled: bool,
    pub user_cache_seconds: i32,
    pub schedule_cache_seconds: i32,
    pub reference_schedule_notice_cooldown_hours: i32,
}

impl Default for DtekDataApiOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            change_feed_enabled: false,
            automatic_bootstrap: true,
            base_url: "https://power-api.example.invalid".to_string(),
            service_token: String::new(),
            migration_mapping_path: String::new(),
            report_telegram_status_enabled: false,
            user_cache_seconds: 15,
            schedule_cache_seconds: 15,
            reference_schedule_notice_cooldown_hours: 24,
        }
    }
}

impl DtekDataApiOptions {
    pub const SECTION_NAME: &'static str = "DtekDataApi";

    pub fn bind_from_section(section: &ConfigNode) -> Result<Self, CoreError> {
        let mut opts = Self::default();
        section.bind_bool("Enabled", &mut opts.enabled)?;
        section.bind_bool("ChangeFeedEnabled", &mut opts.change_feed_enabled)?;
        section.bind_bool("AutomaticBootstrap", &mut opts.automatic_bootstrap)?;
        section.bind_string("BaseUrl", &mut opts.base_url);
        section.bind_string("ServiceToken", &mut opts.service_token);
        section.bind_string("MigrationMappingPath", &mut opts.migration_mapping_path);
        section.bind_bool(
            "ReportTelegramStatusEnabled",
            &mut opts.report_telegram_status_enabled,
        )?;
        section.bind_i32("UserCacheSeconds", &mut opts.user_cache_seconds)?;
        section.bind_i32("ScheduleCacheSeconds", &mut opts.schedule_cache_seconds)?;
        section.bind_i32(
            "ReferenceScheduleNoticeCooldownHours",
            &mut opts.reference_schedule_notice_cooldown_hours,
        )?;
        Ok(opts)
    }
}

impl fmt::Debug for DtekDataApiOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DtekDataApiOptions")
            .field("enabled", &self.enabled)
            .field("change_feed_enabled", &self.change_feed_enabled)
            .field("automatic_bootstrap", &self.automatic_bootstrap)
            .field("base_url", &self.base_url)
            .field("service_token", &"[REDACTED]")
            .field("migration_mapping_path", &self.migration_mapping_path)
            .field(
                "report_telegram_status_enabled",
                &self.report_telegram_status_enabled,
            )
            .field("user_cache_seconds", &self.user_cache_seconds)
            .field("schedule_cache_seconds", &self.schedule_cache_seconds)
            .field(
                "reference_schedule_notice_cooldown_hours",
                &self.reference_schedule_notice_cooldown_hours,
            )
            .finish()
    }
}

/// Options for `TelegramAddressWebApp` section (`TelegramAddressWebAppOptions.cs`).
#[derive(Clone, Serialize, Deserialize)]
pub struct TelegramAddressWebAppOptions {
    pub fetch_timeout_seconds: i32,
    pub data_directory: String,
    pub browser_cache_directory: String,
    pub resolved_address_schedule_database_file_name: String,
    pub state_database_file_name: String,
    pub template_directory: String,
    pub template_file_name: String,
    pub render_timeout_seconds: i32,
    pub schedule_image_renderer: String,
    pub viewport_width: i32,
    pub viewport_height: i32,
    pub device_scale_factor: f64,
    pub temporary_schedule: bool,
    pub highlight_current_time: bool,
    pub time_zone_id: String,
    pub region_sources: BTreeMap<String, String>,
    pub region_affiliations: BTreeMap<String, String>,
    pub regions_without_city: Vec<String>,
    pub api_path_prefix: String,
    pub data_api_enabled: bool,
    pub restrict_history_database_paths: bool,
    pub data_api_base_url: String,
    pub data_api_service_token: String,
    pub data_api_timeout_seconds: i32,
    pub data_api_source_ids: BTreeMap<String, String>,
}

impl Default for TelegramAddressWebAppOptions {
    fn default() -> Self {
        let mut source_ids = BTreeMap::new();
        for (k, v) in [
            ("kyiv", "dtek-kyiv"),
            ("k", "dtek-kyiv"),
            ("kyiv_obl", "dtek-kyiv-oblast"),
            ("dnipro", "dtek-dnipro"),
            ("odesa", "dtek-odesa"),
            ("donetsk", "dtek-donetsk"),
            ("mykolaiv_obl", "mykolaiv"),
        ] {
            source_ids.insert(k.to_string(), v.to_string());
        }
        for region in OE_OUTAGE_REGIONS {
            source_ids.insert(region.region_id.to_string(), region.source_id.to_string());
        }

        Self {
            fetch_timeout_seconds: 120,
            data_directory: "data".to_string(),
            browser_cache_directory: "outage-day/browser".to_string(),
            resolved_address_schedule_database_file_name:
                "telegram-channel-outage-bot-resolved-schedules.db".to_string(),
            state_database_file_name: "telegram-channel-outage-bot-state.db".to_string(),
            template_directory: "templates/html".to_string(),
            template_file_name: "day-template.html".to_string(),
            render_timeout_seconds: 45,
            schedule_image_renderer: DEFAULT_SCHEDULE_IMAGE_RENDERER.to_string(),
            viewport_width: 860,
            viewport_height: 1400,
            device_scale_factor: 1.5,
            temporary_schedule: true,
            highlight_current_time: false,
            time_zone_id: "Europe/Kyiv".to_string(),
            region_sources: BTreeMap::new(),
            region_affiliations: BTreeMap::new(),
            regions_without_city: vec!["k".to_string(), "kyiv".to_string()],
            api_path_prefix: "api".to_string(),
            data_api_enabled: false,
            restrict_history_database_paths: false,
            data_api_base_url: "https://power-api.example.invalid".to_string(),
            data_api_service_token: String::new(),
            data_api_timeout_seconds: 15,
            data_api_source_ids: source_ids,
        }
    }
}

impl TelegramAddressWebAppOptions {
    pub const SECTION_NAME: &'static str = "TelegramAddressWebApp";

    pub fn bind_from_section(section: &ConfigNode) -> Result<Self, CoreError> {
        let mut opts = Self::default();
        section.bind_i32("FetchTimeoutSeconds", &mut opts.fetch_timeout_seconds)?;
        section.bind_string("DataDirectory", &mut opts.data_directory);
        section.bind_string("BrowserCacheDirectory", &mut opts.browser_cache_directory);
        section.bind_string(
            "ResolvedAddressScheduleDatabaseFileName",
            &mut opts.resolved_address_schedule_database_file_name,
        );
        section.bind_string("StateDatabaseFileName", &mut opts.state_database_file_name);
        section.bind_string("TemplateDirectory", &mut opts.template_directory);
        section.bind_string("TemplateFileName", &mut opts.template_file_name);
        section.bind_i32("RenderTimeoutSeconds", &mut opts.render_timeout_seconds)?;
        section.bind_string("ScheduleImageRenderer", &mut opts.schedule_image_renderer);
        section.bind_i32("ViewportWidth", &mut opts.viewport_width)?;
        section.bind_i32("ViewportHeight", &mut opts.viewport_height)?;
        section.bind_f64("DeviceScaleFactor", &mut opts.device_scale_factor)?;
        section.bind_bool("TemporarySchedule", &mut opts.temporary_schedule)?;
        section.bind_bool("HighlightCurrentTime", &mut opts.highlight_current_time)?;
        section.bind_string("TimeZoneId", &mut opts.time_zone_id);
        section.merge_string_map("RegionSources", &mut opts.region_sources);
        section.merge_string_map("RegionAffiliations", &mut opts.region_affiliations);
        section.bind_string_list("RegionsWithoutCity", &mut opts.regions_without_city);
        section.bind_string("ApiPathPrefix", &mut opts.api_path_prefix);
        section.bind_bool("DataApiEnabled", &mut opts.data_api_enabled)?;
        section.bind_bool(
            "RestrictHistoryDatabasePaths",
            &mut opts.restrict_history_database_paths,
        )?;
        section.bind_string("DataApiBaseUrl", &mut opts.data_api_base_url);
        section.bind_string("DataApiServiceToken", &mut opts.data_api_service_token);
        section.bind_i32("DataApiTimeoutSeconds", &mut opts.data_api_timeout_seconds)?;
        section.merge_string_map("DataApiSourceIds", &mut opts.data_api_source_ids);
        Ok(opts)
    }
}

impl fmt::Debug for TelegramAddressWebAppOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramAddressWebAppOptions")
            .field("data_directory", &self.data_directory)
            .field("api_path_prefix", &self.api_path_prefix)
            .field("data_api_enabled", &self.data_api_enabled)
            .field(
                "restrict_history_database_paths",
                &self.restrict_history_database_paths,
            )
            .field("data_api_base_url", &self.data_api_base_url)
            .field("data_api_service_token", &"[REDACTED]")
            .field("time_zone_id", &self.time_zone_id)
            .field("schedule_image_renderer", &self.schedule_image_renderer)
            .finish_non_exhaustive()
    }
}

/// Options for `TelegramWebAppAuth` section (`TelegramWebAppAuthOptions.cs`).
#[derive(Clone, Serialize, Deserialize)]
pub struct TelegramWebAppAuthOptions {
    pub enabled: bool,
    pub allow_unauthenticated: bool,
    pub bot_token: String,
    pub init_data_secret: String,
    pub launch_signing_key: String,
    pub max_age_seconds: i32,
    pub future_skew_seconds: i32,
}

impl Default for TelegramWebAppAuthOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_unauthenticated: false,
            bot_token: String::new(),
            init_data_secret: String::new(),
            launch_signing_key: String::new(),
            max_age_seconds: 6 * 60 * 60,
            future_skew_seconds: 30,
        }
    }
}

impl TelegramWebAppAuthOptions {
    pub const SECTION_NAME: &'static str = "TelegramWebAppAuth";

    pub fn bind_from_section(section: &ConfigNode) -> Result<Self, CoreError> {
        let mut opts = Self::default();
        section.bind_bool("Enabled", &mut opts.enabled)?;
        section.bind_bool("AllowUnauthenticated", &mut opts.allow_unauthenticated)?;
        section.bind_string("BotToken", &mut opts.bot_token);
        section.bind_string("InitDataSecret", &mut opts.init_data_secret);
        section.bind_string("LaunchSigningKey", &mut opts.launch_signing_key);
        section.bind_i32("MaxAgeSeconds", &mut opts.max_age_seconds)?;
        section.bind_i32("FutureSkewSeconds", &mut opts.future_skew_seconds)?;
        Ok(opts)
    }

    /// Resolves the 32-byte `initData` HMAC secret from `bot_token` or base64url `init_data_secret`.
    pub fn resolve_init_data_secret(&self) -> Option<[u8; 32]> {
        if !self.bot_token.trim().is_empty() {
            TelegramWebAppLaunchToken::derive_init_data_secret(&self.bot_token).ok()
        } else {
            decode_32_byte_key(&self.init_data_secret)
        }
    }

    /// Resolves the 32-byte launch signing key from `bot_token` or base64url `launch_signing_key`.
    pub fn resolve_launch_signing_key(&self) -> Option<[u8; 32]> {
        if !self.bot_token.trim().is_empty() {
            TelegramWebAppLaunchToken::derive_signing_key(&self.bot_token).ok()
        } else {
            decode_32_byte_key(&self.launch_signing_key)
        }
    }

    /// Builds an `InitDataValidationConfig` if the secret is configured and valid.
    pub fn to_init_data_config(&self) -> Option<InitDataValidationConfig> {
        Some(InitDataValidationConfig {
            init_data_secret: self.resolve_init_data_secret()?,
            max_age_seconds: i64::from(self.max_age_seconds),
            future_skew_seconds: i64::from(self.future_skew_seconds),
        })
    }

    /// Enforces `DTEK.TelegramAddressWebApp/Program.cs:77-93` fail-closed boot guards.
    pub fn validate_boot_guards(&self, env: &AppEnvironment) -> Result<(), CoreError> {
        if env.is_production() && !self.enabled && !self.allow_unauthenticated {
            return Err(CoreError::ConfigValidation(
                "TelegramWebAppAuth:Enabled is false in Production without AllowUnauthenticated=true."
                    .to_string(),
            ));
        }
        if self.enabled
            && !env.is_development()
            && (self.resolve_init_data_secret().is_none()
                || self.resolve_launch_signing_key().is_none())
        {
            return Err(CoreError::ConfigValidation(
                "TelegramWebAppAuth:Enabled requires valid BotToken or 32-byte base64url InitDataSecret and LaunchSigningKey outside Development."
                    .to_string(),
            ));
        }
        Ok(())
    }
}

fn decode_32_byte_key(raw: &str) -> Option<[u8; 32]> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let decoded = TelegramWebAppLaunchToken::try_decode(trimmed)?;
    decoded.try_into().ok()
}

/// Options for `TemplateAssistant` section (`TemplateAssistantOptions.cs`).
#[derive(Clone, Serialize, Deserialize)]
pub struct TemplateAssistantOptions {
    pub enabled: bool,
    pub api_key: String,
    pub model: String,
    pub daily_token_limit: i32,
    pub max_output_tokens: i32,
    pub timeout_seconds: i32,
    pub time_zone_id: String,
    pub quota_database_file_name: String,
}

impl fmt::Debug for TelegramWebAppAuthOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramWebAppAuthOptions")
            .field("enabled", &self.enabled)
            .field("allow_unauthenticated", &self.allow_unauthenticated)
            .field("bot_token", &"[REDACTED]")
            .field("init_data_secret", &"[REDACTED]")
            .field("launch_signing_key", &"[REDACTED]")
            .field("max_age_seconds", &self.max_age_seconds)
            .field("future_skew_seconds", &self.future_skew_seconds)
            .finish()
    }
}

impl fmt::Debug for TemplateAssistantOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemplateAssistantOptions")
            .field("enabled", &self.enabled)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .field("daily_token_limit", &self.daily_token_limit)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("time_zone_id", &self.time_zone_id)
            .field("quota_database_file_name", &self.quota_database_file_name)
            .finish()
    }
}

impl Default for TemplateAssistantOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            api_key: String::new(),
            model: "gpt-5.6-terra".to_string(),
            daily_token_limit: 100_000,
            max_output_tokens: 8192,
            timeout_seconds: 90,
            time_zone_id: "Europe/Kyiv".to_string(),
            quota_database_file_name: "template-assistant-quota.db".to_string(),
        }
    }
}

impl TemplateAssistantOptions {
    pub const SECTION_NAME: &'static str = "TemplateAssistant";

    pub fn bind_from_root(root: &ConfigNode) -> Result<Self, CoreError> {
        let mut opts = Self::default();
        if let Some(section) = root.section(Self::SECTION_NAME) {
            // Explicit JSON `null` for Enabled defaults to `true` (`WebApp/Program.cs:66-69`).
            if !section.is_explicit_null("Enabled") {
                section.bind_bool("Enabled", &mut opts.enabled)?;
            }
            section.bind_string("ApiKey", &mut opts.api_key);
            section.bind_string("Model", &mut opts.model);
            section.bind_i32("DailyTokenLimit", &mut opts.daily_token_limit)?;
            section.bind_i32("MaxOutputTokens", &mut opts.max_output_tokens)?;
            section.bind_i32("TimeoutSeconds", &mut opts.timeout_seconds)?;
            section.bind_string("TimeZoneId", &mut opts.time_zone_id);
            section.bind_string("QuotaDatabaseFileName", &mut opts.quota_database_file_name);
        }
        // Fallback to top-level `OPENAI_API_KEY` if blank (`WebApp/Program.cs:69`).
        if opts.api_key.trim().is_empty() {
            if let Some(fallback) = root.scalar("OPENAI_API_KEY") {
                if !fallback.trim().is_empty() {
                    opts.api_key = fallback.to_string();
                }
            }
        }
        Ok(opts)
    }
}

/// Options for `ScheduleSnapshotGenerator` section (`GeneratorOptions.cs`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneratorOptions {
    pub browser_cache_directory: String,
    pub fetch_timeout_seconds: i32,
    pub render_timeout_seconds: i32,
    pub schedule_image_renderer: String,
    pub viewport_width: i32,
    pub viewport_height: i32,
    pub device_scale_factor: f64,
    pub template_directory: String,
    pub template_file_name: String,
    pub output_directory: String,
    pub data_repo_directory: String,
    pub data_repo_commit_author_name: String,
    pub data_repo_commit_author_email: String,
    pub region_sources: BTreeMap<String, String>,
    pub region_affiliations: BTreeMap<String, String>,
}

impl Default for GeneratorOptions {
    fn default() -> Self {
        Self {
            browser_cache_directory: "browser-cache".to_string(),
            fetch_timeout_seconds: 120,
            render_timeout_seconds: 60,
            schedule_image_renderer: DEFAULT_SCHEDULE_IMAGE_RENDERER.to_string(),
            viewport_width: 860,
            viewport_height: 1400,
            device_scale_factor: 1.5,
            template_directory: "templates/html".to_string(),
            template_file_name: "day-template.html".to_string(),
            output_directory: "output".to_string(),
            data_repo_directory: "data-repo".to_string(),
            data_repo_commit_author_name: "Schedule Snapshot Bot".to_string(),
            data_repo_commit_author_email: "bot@dtek-snapshot.local".to_string(),
            region_sources: BTreeMap::new(),
            region_affiliations: BTreeMap::new(),
        }
    }
}

impl GeneratorOptions {
    pub const SECTION_NAME: &'static str = "ScheduleSnapshotGenerator";

    pub fn bind_from_section(section: &ConfigNode) -> Result<Self, CoreError> {
        let mut opts = Self::default();
        section.bind_string("BrowserCacheDirectory", &mut opts.browser_cache_directory);
        section.bind_i32("FetchTimeoutSeconds", &mut opts.fetch_timeout_seconds)?;
        section.bind_i32("RenderTimeoutSeconds", &mut opts.render_timeout_seconds)?;
        section.bind_string("ScheduleImageRenderer", &mut opts.schedule_image_renderer);
        section.bind_i32("ViewportWidth", &mut opts.viewport_width)?;
        section.bind_i32("ViewportHeight", &mut opts.viewport_height)?;
        section.bind_f64("DeviceScaleFactor", &mut opts.device_scale_factor)?;
        section.bind_string("TemplateDirectory", &mut opts.template_directory);
        section.bind_string("TemplateFileName", &mut opts.template_file_name);
        section.bind_string("OutputDirectory", &mut opts.output_directory);
        section.bind_string("DataRepoDirectory", &mut opts.data_repo_directory);
        section.bind_string(
            "DataRepoCommitAuthorName",
            &mut opts.data_repo_commit_author_name,
        );
        section.bind_string(
            "DataRepoCommitAuthorEmail",
            &mut opts.data_repo_commit_author_email,
        );
        section.merge_string_map("RegionSources", &mut opts.region_sources);
        section.merge_string_map("RegionAffiliations", &mut opts.region_affiliations);
        Ok(opts)
    }
}

/// Options for `Logging` section across worker and webapp.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoggingOptions {
    pub shared_problems_file_path: String,
    pub log_levels: BTreeMap<String, String>,
    pub file: FileLogOptions,
    pub request_response_file: ToggleFileLogOptions,
    pub assistant_conversation_file: ToggleFileLogOptions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileLogOptions {
    pub path: String,
    pub minimum_level: String,
    pub rolling_interval: String,
    pub retained_file_count_limit: i32,
}

impl Default for FileLogOptions {
    fn default() -> Self {
        Self {
            path: String::new(),
            minimum_level: "Information".to_string(),
            rolling_interval: "Day".to_string(),
            retained_file_count_limit: 14,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToggleFileLogOptions {
    pub enabled: bool,
    pub path: String,
    pub rolling_interval: String,
    pub retained_file_count_limit: i32,
}

impl Default for ToggleFileLogOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            path: String::new(),
            rolling_interval: "Day".to_string(),
            retained_file_count_limit: 14,
        }
    }
}

impl LoggingOptions {
    pub const SECTION_NAME: &'static str = "Logging";

    pub fn bind_from_section(section: &ConfigNode) -> Result<Self, CoreError> {
        let mut opts = Self::default();
        if let Some(shared) = section.section("SharedProblemsFile") {
            shared.bind_string("Path", &mut opts.shared_problems_file_path);
        }
        section.merge_string_map("LogLevel", &mut opts.log_levels);
        if let Some(file) = section.section("File") {
            file.bind_string("Path", &mut opts.file.path);
            file.bind_string("MinimumLevel", &mut opts.file.minimum_level);
            file.bind_string("RollingInterval", &mut opts.file.rolling_interval);
            file.bind_i32(
                "RetainedFileCountLimit",
                &mut opts.file.retained_file_count_limit,
            )?;
        }
        if let Some(rr) = section.section("RequestResponseFile") {
            rr.bind_bool("Enabled", &mut opts.request_response_file.enabled)?;
            rr.bind_string("Path", &mut opts.request_response_file.path);
            rr.bind_string(
                "RollingInterval",
                &mut opts.request_response_file.rolling_interval,
            );
            rr.bind_i32(
                "RetainedFileCountLimit",
                &mut opts.request_response_file.retained_file_count_limit,
            )?;
        }
        if let Some(ac) = section.section("AssistantConversationFile") {
            ac.bind_bool("Enabled", &mut opts.assistant_conversation_file.enabled)?;
            ac.bind_string("Path", &mut opts.assistant_conversation_file.path);
            ac.bind_string(
                "RollingInterval",
                &mut opts.assistant_conversation_file.rolling_interval,
            );
            ac.bind_i32(
                "RetainedFileCountLimit",
                &mut opts.assistant_conversation_file.retained_file_count_limit,
            )?;
        }
        Ok(opts)
    }
}

// ============================================================================
// App-level loaders implementing exact `.NET` configuration precedence
// ============================================================================

/// Loaded worker daemon configuration bundle.
#[derive(Debug, Clone)]
pub struct LoadedWorkerConfig {
    pub environment: AppEnvironment,
    pub bot: TelegramChannelOutageBotOptions,
    pub data_api: DtekDataApiOptions,
    pub logging: LoggingOptions,
    pub raw: ConfigNode,
}

/// Loaded WebApp configuration bundle.
#[derive(Debug, Clone)]
pub struct LoadedWebAppConfig {
    pub environment: AppEnvironment,
    pub webapp: TelegramAddressWebAppOptions,
    pub auth: TelegramWebAppAuthOptions,
    pub template_assistant: TemplateAssistantOptions,
    pub logging: LoggingOptions,
    pub raw: ConfigNode,
}

/// Loaded SnapshotGenerator configuration bundle.
#[derive(Debug, Clone)]
pub struct LoadedSnapshotConfig {
    pub generator: GeneratorOptions,
    pub raw: ConfigNode,
}

fn env_lookup_case_insensitive<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    if let Some(v) = env.get(key) {
        return Some(v.as_str());
    }
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

/// Loads `dtek-worker` configuration with exact `.NET` precedence:
/// `appsettings.json` -> `appsettings.{DOTNET_ENVIRONMENT}.json` -> env -> `DTEK_CONFIG_FILE` -> env.
pub fn load_worker_config(
    base_dir: &Path,
    env: &HashMap<String, String>,
) -> Result<LoadedWorkerConfig, CoreError> {
    let env_name = env_lookup_case_insensitive(env, "DOTNET_ENVIRONMENT")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Production");
    let environment = AppEnvironment::from_name(env_name);

    let mut root = ConfigNode::new();
    root.merge_json_file(&base_dir.join("appsettings.json"), true)?;
    root.merge_json_file(
        &base_dir.join(format!("appsettings.{}.json", environment.as_str())),
        true,
    )?;
    root.merge_env(env.iter());
    root.apply_deployment_configuration(
        env_lookup_case_insensitive(env, DTEK_CONFIG_FILE_ENV),
        env.iter(),
    )?;

    let bot = match root.section(TelegramChannelOutageBotOptions::SECTION_NAME) {
        Some(sec) => TelegramChannelOutageBotOptions::bind_from_section(sec)?,
        None => TelegramChannelOutageBotOptions::default(),
    };
    let data_api = match root.section(DtekDataApiOptions::SECTION_NAME) {
        Some(sec) => DtekDataApiOptions::bind_from_section(sec)?,
        None => DtekDataApiOptions::default(),
    };
    let logging = match root.section(LoggingOptions::SECTION_NAME) {
        Some(sec) => LoggingOptions::bind_from_section(sec)?,
        None => LoggingOptions::default(),
    };

    Ok(LoadedWorkerConfig {
        environment,
        bot,
        data_api,
        logging,
        raw: root,
    })
}

/// Loads `dtek-webapp` configuration with exact `.NET` precedence, production auth boot guards,
/// forced `restrict_history_database_paths` when auth is enabled, and `TemplateAssistant` fallbacks.
pub fn load_webapp_config(
    base_dir: &Path,
    env: &HashMap<String, String>,
) -> Result<LoadedWebAppConfig, CoreError> {
    let env_name = env_lookup_case_insensitive(env, "ASPNETCORE_ENVIRONMENT")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            env_lookup_case_insensitive(env, "DOTNET_ENVIRONMENT")
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or("Production");
    let environment = AppEnvironment::from_name(env_name);

    let mut root = ConfigNode::new();
    root.merge_json_file(&base_dir.join("appsettings.json"), true)?;
    root.merge_json_file(
        &base_dir.join(format!("appsettings.{}.json", environment.as_str())),
        true,
    )?;
    root.merge_env(env.iter());
    root.apply_deployment_configuration(
        env_lookup_case_insensitive(env, DTEK_CONFIG_FILE_ENV),
        env.iter(),
    )?;

    let mut webapp = match root.section(TelegramAddressWebAppOptions::SECTION_NAME) {
        Some(sec) => TelegramAddressWebAppOptions::bind_from_section(sec)?,
        None => TelegramAddressWebAppOptions::default(),
    };
    let auth = match root.section(TelegramWebAppAuthOptions::SECTION_NAME) {
        Some(sec) => TelegramWebAppAuthOptions::bind_from_section(sec)?,
        None => TelegramWebAppAuthOptions::default(),
    };
    auth.validate_boot_guards(&environment)?;
    if auth.enabled {
        webapp.restrict_history_database_paths = true;
    }

    let template_assistant = TemplateAssistantOptions::bind_from_root(&root)?;
    let logging = match root.section(LoggingOptions::SECTION_NAME) {
        Some(sec) => LoggingOptions::bind_from_section(sec)?,
        None => LoggingOptions::default(),
    };

    Ok(LoadedWebAppConfig {
        environment,
        webapp,
        auth,
        template_assistant,
        logging,
        raw: root,
    })
}

/// Loads `dtek-snapshot` configuration with exact `.NET` precedence:
/// `appsettings.json` -> env -> `DTEK_CONFIG_FILE` -> env.
pub fn load_snapshot_config(
    base_dir: &Path,
    env: &HashMap<String, String>,
) -> Result<LoadedSnapshotConfig, CoreError> {
    let mut root = ConfigNode::new();
    root.merge_json_file(&base_dir.join("appsettings.json"), true)?;
    root.merge_env(env.iter());
    root.apply_deployment_configuration(
        env_lookup_case_insensitive(env, DTEK_CONFIG_FILE_ENV),
        env.iter(),
    )?;

    let generator = match root.section(GeneratorOptions::SECTION_NAME) {
        Some(sec) => GeneratorOptions::bind_from_section(sec)?,
        None => GeneratorOptions::default(),
    };

    Ok(LoadedSnapshotConfig {
        generator,
        raw: root,
    })
}

/// Returns the list of secret strings that MUST be redacted from logs and `SharedProblemsFileSink`
/// (`BotWorker/Program.cs:172-178`).
pub fn worker_redaction_secrets(
    bot: &TelegramChannelOutageBotOptions,
    data_api: &DtekDataApiOptions,
) -> Vec<String> {
    [
        bot.bot_token.as_str(),
        bot.open_ai_api_key.as_str(),
        bot.power_mcp_token.as_str(),
        data_api.service_token.as_str(),
    ]
    .into_iter()
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(ToOwned::to_owned)
    .collect()
}
