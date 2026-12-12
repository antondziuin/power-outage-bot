//! Private rolling JSONL conversation and funnel telemetry journal.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/AssistantConversationJournal.cs`.
//! Stores conversation messages (`Role`=`user`/`assistant` paired by `ExchangeId`) and
//! privacy-preserving funnel events (`actions_shown`, `action_clicked`, `setup_saved`,
//! `reply_delivered`, `first_delivery` joined by `FunnelId`) in a dedicated rolling JSONL
//! file separate from the host's general, HTTP audit, and console logs.
//!
//! File I/O runs exclusively on a dedicated background writer thread (spawned lazily on
//! first write) so Tokio async worker threads are never blocked.

use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

use chrono::{DateTime, Local, Utc};
use parking_lot::Mutex;
use serde::Serialize;
use uuid::Uuid;

/// Funnel telemetry stage logged to the private assistant journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantFunnelStage {
    ActionsShown,
    ActionClicked,
    SetupSaved,
    ReplyDelivered,
    FirstDelivery,
}

impl AssistantFunnelStage {
    pub fn as_event_name(self) -> &'static str {
        match self {
            Self::ActionsShown => "actions_shown",
            Self::ActionClicked => "action_clicked",
            Self::SetupSaved => "setup_saved",
            Self::ReplyDelivered => "reply_delivered",
            Self::FirstDelivery => "first_delivery",
        }
    }
}

/// Concrete action kind attached to assistant funnel events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantActionKind {
    Address,
    Group,
    AddressChoice,
    Help,
}

impl AssistantActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Address => "Address",
            Self::Group => "Group",
            Self::AddressChoice => "AddressChoice",
            Self::Help => "Help",
        }
    }
}

/// Rolling interval matching Serilog `RollingInterval`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JournalRollingInterval {
    Infinite,
    Year,
    Month,
    #[default]
    Day,
    Hour,
    Minute,
}

impl JournalRollingInterval {
    pub fn parse_or_default(value: Option<&str>) -> Self {
        let Some(v) = value.map(str::trim) else {
            return Self::Day;
        };
        if v.eq_ignore_ascii_case("infinite") {
            Self::Infinite
        } else if v.eq_ignore_ascii_case("year") {
            Self::Year
        } else if v.eq_ignore_ascii_case("month") {
            Self::Month
        } else if v.eq_ignore_ascii_case("day") {
            Self::Day
        } else if v.eq_ignore_ascii_case("hour") {
            Self::Hour
        } else if v.eq_ignore_ascii_case("minute") {
            Self::Minute
        } else {
            Self::Day
        }
    }

    fn suffix(self, local_now: DateTime<Local>) -> Option<String> {
        match self {
            Self::Infinite => None,
            Self::Year => Some(local_now.format("%Y").to_string()),
            Self::Month => Some(local_now.format("%Y%m").to_string()),
            Self::Day => Some(local_now.format("%Y%m%d").to_string()),
            Self::Hour => Some(local_now.format("%Y%m%d%H").to_string()),
            Self::Minute => Some(local_now.format("%Y%m%d%H%M").to_string()),
        }
    }
}

/// Configuration for `AssistantConversationJournal`.
#[derive(Debug, Clone)]
pub struct AssistantConversationJournalConfig {
    pub enabled: bool,
    pub path: Option<PathBuf>,
    pub data_directory: Option<PathBuf>,
    pub rolling_interval: JournalRollingInterval,
    pub retained_file_count_limit: usize,
}

impl Default for AssistantConversationJournalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: None,
            data_directory: None,
            rolling_interval: JournalRollingInterval::Day,
            retained_file_count_limit: 14,
        }
    }
}

impl AssistantConversationJournalConfig {
    fn resolved_path(&self) -> PathBuf {
        if let Some(ref p) = self.path {
            if !p.as_os_str().is_empty() {
                return p.clone();
            }
        }
        let base = self
            .data_directory
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("logs")
            .join("telegram-channel-outage-bot-assistant-.jsonl")
    }
}

enum WriterCommand {
    Line(String),
    Flush(mpsc::SyncSender<()>),
    Shutdown,
}

struct WriterHandle {
    tx: Sender<WriterCommand>,
    join: Option<JoinHandle<()>>,
}

/// Privacy-preserving funnel telemetry event (no address, message text, callback token, or provider payload).
#[derive(Debug, Clone, Copy)]
pub struct AssistantFunnelEvent<'a> {
    pub stage: AssistantFunnelStage,
    pub user_id: i64,
    pub chat_id: i64,
    pub funnel_id: Option<Uuid>,
    pub exchange_id: Option<Uuid>,
    pub action_kind: Option<AssistantActionKind>,
    pub subscription_id: Option<&'a str>,
    pub message_id: Option<i32>,
    pub success: Option<bool>,
}

impl<'a> AssistantFunnelEvent<'a> {
    pub fn new(stage: AssistantFunnelStage, user_id: i64, chat_id: i64) -> Self {
        Self {
            stage,
            user_id,
            chat_id,
            funnel_id: None,
            exchange_id: None,
            action_kind: None,
            subscription_id: None,
            message_id: None,
            success: None,
        }
    }

    pub fn with_funnel_id(mut self, funnel_id: Option<Uuid>) -> Self {
        self.funnel_id = funnel_id;
        self
    }

    pub fn with_exchange_id(mut self, exchange_id: Option<Uuid>) -> Self {
        self.exchange_id = exchange_id;
        self
    }

    pub fn with_action_kind(mut self, action_kind: Option<AssistantActionKind>) -> Self {
        self.action_kind = action_kind;
        self
    }

    pub fn with_subscription_id(mut self, subscription_id: Option<&'a str>) -> Self {
        self.subscription_id = subscription_id;
        self
    }

    pub fn with_message_id(mut self, message_id: Option<i32>) -> Self {
        self.message_id = message_id;
        self
    }

    pub fn with_success(mut self, success: Option<bool>) -> Self {
        self.success = success;
        self
    }
}

/// Private rolling JSONL journal storing assistant conversation exchanges and funnel events.
pub struct AssistantConversationJournal {
    enabled: bool,
    base_path: PathBuf,
    rolling_interval: JournalRollingInterval,
    retained_limit: usize,
    writer: Mutex<Option<WriterHandle>>,
    /// Latest `ExchangeId` per user, used to join funnel events to the conversation exchange
    /// they belong to (bot-logic emits funnel events without knowing the exchange id).
    last_exchange: Mutex<std::collections::HashMap<i64, Uuid>>,
}

impl AssistantConversationJournal {
    pub fn new(config: AssistantConversationJournalConfig) -> Self {
        let base_path = config.resolved_path();
        let retained_limit = config.retained_file_count_limit.max(1);
        Self {
            enabled: config.enabled,
            base_path,
            rolling_interval: config.rolling_interval,
            retained_limit,
            writer: Mutex::new(None),
            last_exchange: Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Logs a `user` or `assistant` conversation message paired by `exchange_id`.
    pub fn log_message(
        &self,
        exchange_id: Uuid,
        user_id: i64,
        chat_id: i64,
        is_admin: bool,
        role: &str,
        text: &str,
    ) {
        if !self.enabled {
            return;
        }
        {
            let mut last = self.last_exchange.lock();
            if last.len() > 10_000 && !last.contains_key(&user_id) {
                last.clear();
            }
            last.insert(user_id, exchange_id);
        }
        #[derive(Serialize)]
        struct MessageProps<'a> {
            #[serde(rename = "ExchangeId")]
            exchange_id: Uuid,
            #[serde(rename = "UserId")]
            user_id: i64,
            #[serde(rename = "ChatId")]
            chat_id: i64,
            #[serde(rename = "IsAdmin")]
            is_admin: bool,
            #[serde(rename = "Role")]
            role: &'a str,
            #[serde(rename = "Text")]
            text: &'a str,
        }
        #[derive(Serialize)]
        struct Envelope<'a> {
            #[serde(rename = "Timestamp")]
            timestamp: String,
            #[serde(rename = "Level")]
            level: &'static str,
            #[serde(rename = "MessageTemplate")]
            message_template: &'static str,
            #[serde(rename = "Properties")]
            properties: MessageProps<'a>,
        }
        let record = Envelope {
            timestamp: format_timestamp_o(Utc::now()),
            level: "Information",
            message_template: "Assistant conversation message. ExchangeId={ExchangeId}, UserId={UserId}, ChatId={ChatId}, IsAdmin={IsAdmin}, Role={Role}, Text={Text}",
            properties: MessageProps {
                exchange_id,
                user_id,
                chat_id,
                is_admin,
                role,
                text,
            },
        };
        if let Ok(line) = serde_json::to_string(&record) {
            self.enqueue_line(line);
        }
    }

    /// Logs a funnel telemetry event containing ONLY identifiers and outcomes
    /// (never address text, message text, callback tokens, or provider payloads).
    pub fn log_event(&self, event: AssistantFunnelEvent<'_>) {
        if !self.enabled {
            return;
        }
        let exchange_id = event
            .exchange_id
            .or_else(|| self.last_exchange.lock().get(&event.user_id).copied());
        #[derive(Serialize)]
        struct EventProps<'a> {
            #[serde(rename = "EventName")]
            event_name: &'static str,
            #[serde(rename = "FunnelId")]
            funnel_id: Option<Uuid>,
            #[serde(rename = "ExchangeId")]
            exchange_id: Option<Uuid>,
            #[serde(rename = "UserId")]
            user_id: i64,
            #[serde(rename = "ChatId")]
            chat_id: i64,
            #[serde(rename = "ActionKind")]
            action_kind: Option<&'static str>,
            #[serde(rename = "SubscriptionId")]
            subscription_id: Option<&'a str>,
            #[serde(rename = "MessageId")]
            message_id: Option<i32>,
            #[serde(rename = "Success")]
            success: Option<bool>,
        }
        #[derive(Serialize)]
        struct Envelope<'a> {
            #[serde(rename = "Timestamp")]
            timestamp: String,
            #[serde(rename = "Level")]
            level: &'static str,
            #[serde(rename = "MessageTemplate")]
            message_template: &'static str,
            #[serde(rename = "Properties")]
            properties: EventProps<'a>,
        }
        let record = Envelope {
            timestamp: format_timestamp_o(Utc::now()),
            level: "Information",
            message_template: "Assistant funnel event. EventName={EventName}, FunnelId={FunnelId}, ExchangeId={ExchangeId}, UserId={UserId}, ChatId={ChatId}, ActionKind={ActionKind}, SubscriptionId={SubscriptionId}, MessageId={MessageId}, Success={Success}",
            properties: EventProps {
                event_name: event.stage.as_event_name(),
                funnel_id: event.funnel_id,
                exchange_id,
                user_id: event.user_id,
                chat_id: event.chat_id,
                action_kind: event.action_kind.map(AssistantActionKind::as_str),
                subscription_id: event.subscription_id,
                message_id: event.message_id,
                success: event.success,
            },
        };
        if let Ok(line) = serde_json::to_string(&record) {
            self.enqueue_line(line);
        }
    }

    /// Flushes all previously enqueued journal lines synchronously on the writer thread.
    pub fn flush(&self) {
        let tx = {
            let guard = self.writer.lock();
            guard.as_ref().map(|h| h.tx.clone())
        };
        if let Some(tx) = tx {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if tx.send(WriterCommand::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv();
            }
        }
    }

    /// Asynchronously flushes all previously enqueued journal lines without blocking Tokio workers.
    pub async fn flush_async(&self) {
        let tx = {
            let guard = self.writer.lock();
            guard.as_ref().map(|h| h.tx.clone())
        };
        if let Some(tx) = tx {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if tx.send(WriterCommand::Flush(ack_tx)).is_ok() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = ack_rx.recv();
                })
                .await;
            }
        }
    }

    fn enqueue_line(&self, line: String) {
        let mut guard = self.writer.lock();
        if guard.is_none() {
            let (tx, rx) = mpsc::channel::<WriterCommand>();
            let base_path = self.base_path.clone();
            let rolling = self.rolling_interval;
            let retained = self.retained_limit;
            let spawned = thread::Builder::new()
                .name("dtek-ai-journal".to_owned())
                .spawn(move || writer_loop(rx, &base_path, rolling, retained));
            if let Ok(join) = spawned {
                *guard = Some(WriterHandle {
                    tx,
                    join: Some(join),
                });
            } else {
                return;
            }
        }
        if let Some(ref handle) = *guard {
            let _ = handle.tx.send(WriterCommand::Line(line));
        }
    }
}

impl Drop for AssistantConversationJournal {
    fn drop(&mut self) {
        let handle = self.writer.lock().take();
        if let Some(mut handle) = handle {
            let _ = handle.tx.send(WriterCommand::Shutdown);
            if let Some(join) = handle.join.take() {
                let _ = join.join();
            }
        }
    }
}

fn format_timestamp_o(now: DateTime<Utc>) -> String {
    let ticks = (now.timestamp_subsec_nanos() % 1_000_000_000) / 100;
    format!("{}.{:07}+00:00", now.format("%Y-%m-%dT%H:%M:%S"), ticks)
}

fn compute_target_path(
    base_path: &Path,
    rolling: JournalRollingInterval,
    now: DateTime<Local>,
) -> PathBuf {
    let Some(suffix) = rolling.suffix(now) else {
        return base_path.to_path_buf();
    };
    let parent = base_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("assistant-");
    let ext = base_path.extension().and_then(|s| s.to_str());
    let file_name = match ext {
        Some(e) if !e.is_empty() => format!("{stem}{suffix}.{e}"),
        _ => format!("{stem}{suffix}"),
    };
    parent.join(file_name)
}

fn prune_old_files(base_path: &Path, rolling: JournalRollingInterval, retained_limit: usize) {
    if rolling == JournalRollingInterval::Infinite {
        return;
    }
    let Some(parent) = base_path.parent() else {
        return;
    };
    let stem = base_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let ext_dot = base_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let mut matching: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|path| {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            if !name.starts_with(stem) || !name.ends_with(&ext_dot) {
                return false;
            }
            let mid_end = name.len().saturating_sub(ext_dot.len());
            let Some(mid) = name.get(stem.len()..mid_end) else {
                return false;
            };
            !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit())
        })
        .collect();
    if matching.len() <= retained_limit {
        return;
    }
    matching.sort();
    let remove_count = matching.len().saturating_sub(retained_limit);
    for path in matching.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
}

fn writer_loop(
    rx: mpsc::Receiver<WriterCommand>,
    base_path: &Path,
    rolling: JournalRollingInterval,
    retained_limit: usize,
) {
    let mut active_path: Option<PathBuf> = None;
    let mut active_writer: Option<BufWriter<fs::File>> = None;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            WriterCommand::Line(line) => {
                let target = compute_target_path(base_path, rolling, Local::now());
                let need_reopen = active_path.as_ref() != Some(&target) || active_writer.is_none();
                if need_reopen {
                    if let Some(ref mut w) = active_writer {
                        let _ = w.flush();
                    }
                    active_writer = None;
                    if let Some(parent) = target.parent() {
                        if !parent.as_os_str().is_empty() {
                            #[cfg(unix)]
                            let existed = parent.exists();
                            let _ = fs::create_dir_all(parent);
                            #[cfg(unix)]
                            if !existed {
                                use std::os::unix::fs::PermissionsExt;
                                let _ =
                                    fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
                            }
                        }
                    }
                    let mut open_opts = OpenOptions::new();
                    open_opts.create(true).append(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        open_opts.mode(0o600);
                    }
                    if let Ok(file) = open_opts.open(&target) {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
                        }
                        active_writer = Some(BufWriter::new(file));
                        active_path = Some(target);
                        prune_old_files(base_path, rolling, retained_limit);
                    }
                }
                if let Some(ref mut w) = active_writer {
                    let _ = w.write_all(line.as_bytes());
                    let _ = w.write_all(b"\n");
                    let _ = w.flush();
                }
            }
            WriterCommand::Flush(ack) => {
                if let Some(ref mut w) = active_writer {
                    let _ = w.flush();
                }
                let _ = ack.send(());
            }
            WriterCommand::Shutdown => {
                if let Some(ref mut w) = active_writer {
                    let _ = w.flush();
                }
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use serde_json::Value;

    use super::*;

    #[test]
    fn log_message_preserves_full_text_and_identity_in_one_jsonl_line_per_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom").join("conversation.jsonl");
        let exchange_id = Uuid::new_v4();
        let user_id = 1_234_567_890_123i64;
        let chat_id = -9_876_543_210_123i64;
        let prompt = "  Коли буде світло?\r\nДругий рядок: \"тест\" \\ 🙂\t  ";
        let answer = format!("Відповідь\n{}", "я".repeat(60_000));

        {
            let journal = AssistantConversationJournal::new(AssistantConversationJournalConfig {
                enabled: true,
                path: Some(path.clone()),
                data_directory: None,
                rolling_interval: JournalRollingInterval::Infinite,
                retained_file_count_limit: 14,
            });
            journal.log_message(exchange_id, user_id, chat_id, true, "user", prompt);
            journal.log_message(exchange_id, user_id, chat_id, true, "assistant", &answer);
        }

        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(2, lines.len());

        for (line, role, expected_text) in [
            (lines[0], "user", prompt),
            (lines[1], "assistant", answer.as_str()),
        ] {
            let doc: Value = serde_json::from_str(line).unwrap();
            assert!(DateTime::parse_from_rfc3339(doc["Timestamp"].as_str().unwrap()).is_ok());
            let props = &doc["Properties"];
            assert_eq!(
                exchange_id.to_string(),
                props["ExchangeId"].as_str().unwrap()
            );
            assert_eq!(user_id, props["UserId"].as_i64().unwrap());
            assert_eq!(chat_id, props["ChatId"].as_i64().unwrap());
            assert!(props["IsAdmin"].as_bool().unwrap());
            assert_eq!(role, props["Role"].as_str().unwrap());
            assert_eq!(expected_text, props["Text"].as_str().unwrap());
        }
    }

    #[test]
    fn disabled_journal_does_not_create_directory_or_files() {
        let dir = tempfile::tempdir().unwrap();
        let disabled_dir = dir.path().join("disabled");
        let path = disabled_dir.join("conversation.jsonl");
        {
            let journal = AssistantConversationJournal::new(AssistantConversationJournalConfig {
                enabled: false,
                path: Some(path),
                data_directory: None,
                rolling_interval: JournalRollingInterval::Day,
                retained_file_count_limit: 14,
            });
            journal.log_message(Uuid::new_v4(), 1, 2, false, "user", "Private prompt");
        }
        assert!(!disabled_dir.exists());
    }

    #[test]
    fn default_config_enables_daily_journal_under_data_directory() {
        let dir = tempfile::tempdir().unwrap();
        {
            let journal = AssistantConversationJournal::new(AssistantConversationJournalConfig {
                enabled: true,
                path: None,
                data_directory: Some(dir.path().to_path_buf()),
                rolling_interval: JournalRollingInterval::Day,
                retained_file_count_limit: 14,
            });
            journal.log_message(Uuid::new_v4(), 1, 2, false, "user", "Запитання");
        }
        let logs_dir = dir.path().join("logs");
        let files: Vec<PathBuf> = fs::read_dir(&logs_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        assert_eq!(1, files.len());
        let name = files[0].file_stem().unwrap().to_str().unwrap();
        let suffix = name
            .strip_prefix("telegram-channel-outage-bot-assistant-")
            .unwrap();
        assert_eq!(8, suffix.len());
        assert!(suffix.bytes().all(|b| b.is_ascii_digit()));
    }

    #[test]
    fn funnel_events_omit_text_and_emit_exact_stage_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("funnel.jsonl");
        let funnel_id = Uuid::new_v4();
        let exchange_id = Uuid::new_v4();

        {
            let journal = AssistantConversationJournal::new(AssistantConversationJournalConfig {
                enabled: true,
                path: Some(path.clone()),
                data_directory: None,
                rolling_interval: JournalRollingInterval::Infinite,
                retained_file_count_limit: 14,
            });
            for stage in [
                AssistantFunnelStage::ReplyDelivered,
                AssistantFunnelStage::ActionsShown,
                AssistantFunnelStage::ActionClicked,
                AssistantFunnelStage::SetupSaved,
                AssistantFunnelStage::FirstDelivery,
            ] {
                journal.log_event(
                    AssistantFunnelEvent::new(stage, 123, 123)
                        .with_funnel_id(Some(funnel_id))
                        .with_exchange_id(Some(exchange_id))
                        .with_action_kind(Some(AssistantActionKind::Address))
                        .with_subscription_id(Some("sub-1"))
                        .with_message_id(Some(42))
                        .with_success(Some(true)),
                );
            }
        }

        let lines: Vec<String> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let names: Vec<String> = lines
            .iter()
            .map(|l| {
                let doc: Value = serde_json::from_str(l).unwrap();
                let props = doc["Properties"].as_object().unwrap();
                assert!(!props.contains_key("Text"));
                assert!(!props.contains_key("Role"));
                assert_eq!(funnel_id.to_string(), props["FunnelId"].as_str().unwrap());
                assert_eq!("Address", props["ActionKind"].as_str().unwrap());
                assert!(props["Success"].as_bool().unwrap());
                props["EventName"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(
            vec![
                "reply_delivered",
                "actions_shown",
                "action_clicked",
                "setup_saved",
                "first_delivery"
            ],
            names
        );
    }

    #[test]
    fn funnel_event_without_exchange_id_inherits_latest_exchange_of_same_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("funnel-join.jsonl");
        let exchange_id = Uuid::new_v4();
        {
            let journal = AssistantConversationJournal::new(AssistantConversationJournalConfig {
                enabled: true,
                path: Some(path.clone()),
                data_directory: None,
                rolling_interval: JournalRollingInterval::Infinite,
                retained_file_count_limit: 14,
            });
            journal.log_message(exchange_id, 7, 7, false, "assistant", "ok");
            journal.log_event(AssistantFunnelEvent::new(
                AssistantFunnelStage::ReplyDelivered,
                7,
                7,
            ));
            journal.log_event(AssistantFunnelEvent::new(
                AssistantFunnelStage::ReplyDelivered,
                8,
                8,
            ));
        }
        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = content
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            exchange_id.to_string(),
            lines[1]["Properties"]["ExchangeId"].as_str().unwrap()
        );
        assert!(lines[2]["Properties"]["ExchangeId"].is_null());
    }

    #[test]
    fn concurrent_messages_remain_complete_and_keep_exchange_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrent.jsonl");
        let exchanges: Vec<(i64, Uuid)> = (0..100).map(|i| (i, Uuid::new_v4())).collect();
        {
            let journal = Arc::new(AssistantConversationJournal::new(
                AssistantConversationJournalConfig {
                    enabled: true,
                    path: Some(path.clone()),
                    data_directory: None,
                    rolling_interval: JournalRollingInterval::Infinite,
                    retained_file_count_limit: 14,
                },
            ));
            let mut handles = Vec::new();
            for (uid, eid) in &exchanges {
                let j = Arc::clone(&journal);
                let uid = *uid;
                let eid = *eid;
                handles.push(thread::spawn(move || {
                    j.log_message(
                        eid,
                        uid,
                        uid + 1000,
                        false,
                        "user",
                        &format!("Питання {uid}\nНаступний рядок"),
                    );
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
        }
        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(100, lines.len());
        let mut seen = HashSet::new();
        for line in lines {
            let doc: Value = serde_json::from_str(line).unwrap();
            let props = &doc["Properties"];
            let uid = props["UserId"].as_i64().unwrap();
            assert!(seen.insert(uid));
            let expected_eid = exchanges[uid as usize].1;
            assert_eq!(
                expected_eid.to_string(),
                props["ExchangeId"].as_str().unwrap()
            );
            assert_eq!(uid + 1000, props["ChatId"].as_i64().unwrap());
            assert_eq!(
                format!("Питання {uid}\nНаступний рядок"),
                props["Text"].as_str().unwrap()
            );
        }
    }
}
