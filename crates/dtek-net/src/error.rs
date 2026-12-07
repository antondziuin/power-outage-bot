use std::time::Duration;

use chrono::{DateTime, Utc};
use http::StatusCode;
use thiserror::Error;

/// Safe transport diagnostics for central DTEK Data API calls.
/// Never retains remote response bodies, credentials, URLs, or underlying transport errors.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("DTEK data API request failed ({classification}).")]
pub struct DtekDataApiError {
    pub classification: String,
    pub status_code: Option<StatusCode>,
    pub retry_after: Option<Duration>,
}

impl DtekDataApiError {
    pub fn new(classification: impl Into<String>) -> Self {
        Self {
            classification: classification.into(),
            status_code: None,
            retry_after: None,
        }
    }

    pub fn with_status(
        classification: impl Into<String>,
        status_code: Option<StatusCode>,
        retry_after: Option<Duration>,
    ) -> Self {
        Self {
            classification: classification.into(),
            status_code,
            retry_after,
        }
    }

    pub fn invalid_response() -> Self {
        Self::new("invalid_response")
    }

    pub fn timeout() -> Self {
        Self::new("timeout")
    }

    pub fn transport_error() -> Self {
        Self::new("transport_error")
    }

    pub fn canceled() -> Self {
        Self::new("canceled")
    }
}

/// Safe error returned by `DataApiAddressClient` (WebApp central catalog/address client).
/// Matches C# `DataApiAddressUnavailableException` with fixed Ukrainian user message and `RetryAfterSeconds = 30`.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("Центральний сервіс тимчасово не надає дані. Спробуйте пізніше.")]
pub struct DataApiAddressUnavailableError {
    pub code: String,
    pub retry_after_seconds: u64,
}

impl DataApiAddressUnavailableError {
    pub const DEFAULT_RETRY_AFTER_SECONDS: u64 = 30;

    pub fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            retry_after_seconds: Self::DEFAULT_RETRY_AFTER_SECONDS,
        }
    }
}

/// Unified error type returned by `DataApiAddressClient` operations.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum DataApiAddressError {
    #[error(transparent)]
    Unavailable(#[from] DataApiAddressUnavailableError),
    #[error("Operation canceled.")]
    Canceled,
}

impl DataApiAddressError {
    pub fn unavailable(code: impl Into<String>) -> Self {
        Self::Unavailable(DataApiAddressUnavailableError::new(code))
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Unavailable(err) => Some(err.code.as_str()),
            Self::Canceled => None,
        }
    }
}

impl From<DataApiAddressError> for CollectorError {
    fn from(value: DataApiAddressError) -> Self {
        match value {
            DataApiAddressError::Unavailable(err) => Self::DataApi(err),
            DataApiAddressError::Canceled => Self::Canceled,
        }
    }
}

/// Invalid client argument error (matches C# `ArgumentException` / `ArgumentOutOfRangeException`)
/// without ever echoing sensitive tokens or base URLs.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("{message}")]
pub struct InvalidArgumentError {
    pub message: &'static str,
}

impl InvalidArgumentError {
    pub const fn new(message: &'static str) -> Self {
        Self { message }
    }
}

/// Unified error type returned by `DtekDataApiClient` operations.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum DataApiClientError {
    #[error(transparent)]
    InvalidArgument(#[from] InvalidArgumentError),
    #[error(transparent)]
    Api(#[from] DtekDataApiError),
    #[error("Operation canceled.")]
    Canceled,
}

impl DataApiClientError {
    pub fn classification(&self) -> Option<&str> {
        match self {
            Self::Api(err) => Some(err.classification.as_str()),
            _ => None,
        }
    }
}

/// Returned when a source origin is temporarily paused by `DtekRequestCoordinator`.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("{}", self.format_message())]
pub struct DtekSourceUnavailableError {
    pub source_url: String,
    pub retry_at_utc: DateTime<Utc>,
    pub reason: Option<String>,
}

impl DtekSourceUnavailableError {
    pub fn new(
        source_url: impl Into<String>,
        retry_at_utc: DateTime<Utc>,
        reason: Option<String>,
    ) -> Self {
        Self {
            source_url: source_url.into(),
            retry_at_utc,
            reason,
        }
    }

    fn format_message(&self) -> String {
        let reason_part = match &self.reason {
            Some(r) if !r.trim().is_empty() => format!("{} ", r.trim()),
            _ => String::new(),
        };
        format!(
            "source-unavailable: {reason_part}Source requests are paused until {}.",
            self.retry_at_utc
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
        )
    }
}

/// Marks a failed polling attempt without scheduling a retry or pausing its source.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("source-unavailable: {}", .reason.trim())]
pub struct DtekSourceRequestError {
    pub source_url: String,
    pub reason: String,
    pub is_protection_page: bool,
}

impl DtekSourceRequestError {
    pub fn new(
        source_url: impl Into<String>,
        reason: impl Into<String>,
        is_protection_page: bool,
    ) -> Self {
        Self {
            source_url: source_url.into(),
            reason: reason.into(),
            is_protection_page,
        }
    }
}

/// Error returned by pluggable `ScheduleCollector` and `AddressCollector` implementations (ADR-002).
#[derive(Debug, Error)]
pub enum CollectorError {
    #[error(
        "Direct DTEK browser scraping is not implemented in this Rust build (ADR-002). \
         Use the DTEK Data API or plug in a custom ScheduleCollector / AddressCollector."
    )]
    DirectScrapingNotImplemented {
        region_id: String,
        operation: &'static str,
    },
    #[error(transparent)]
    SourceUnavailable(#[from] DtekSourceUnavailableError),
    #[error(transparent)]
    SourceRequest(#[from] DtekSourceRequestError),
    #[error(transparent)]
    DataApi(#[from] DataApiAddressUnavailableError),
    #[error("Mykolaiv API call failed: {0}")]
    Mykolaiv(String),
    #[error("Invalid collector input: {0}")]
    InvalidInput(String),
    #[error("Collector operation canceled.")]
    Canceled,
}

/// Error returned by `TelegramSendGate::send`.
#[derive(Debug, Error)]
pub enum SendGateError<E> {
    #[error("Telegram did not answer in time.")]
    Timeout,
    #[error("Operation canceled.")]
    Canceled,
    #[error(transparent)]
    Transport(E),
}
