//! Networking, HTTP clients, rate limiting, delivery queues, scheduling, and cooperative
//! update interleaving for the DTEK Telegram outage bot & WebApp.
//!
//! Architecture & security invariants:
//! - Telegram Bot API (`telegram::TelegramApiClient`) connects **directly** (never routed
//!   through `ProviderProxy`), enforces dual-lane `TelegramSendGate` (28 req/s total, 8 req/s
//!   reserved for `SendLane::Interactive`), per-chat FIFO `TelegramPhotoDeliveryQueue`,
//!   2048-entry `PhotoFileIdCache`, and generation-fenced `TelegramRecipientBlockRegistry`.
//!   `WidgetsBeta` is intentionally omitted per ADR-004.
//! - Central DTEK Data API (`data_api::DtekDataApiClient`, `data_api::DataApiAddressClient`)
//!   routes through `ProviderProxy`, requires HTTPS + valid `dtek_service_*` bearer token,
//!   disables redirects, caps streaming responses at 8 MiB, and validates JSON depth.
//! - Mykolaiv REST API (`mykolaiv::MykolaivClient`) ports all `off.energy.mk.ua` endpoints
//!   with DTEK `DisconSchedule` normalization via `ProviderProxy`.
//! - Direct DTEK browser scraping is abstracted behind `collector::{ScheduleCollector,
//!   AddressCollector}` with `DirectDtekScraperPlaceholder` returning
//!   `CollectorError::DirectScrapingNotImplemented` (ADR-002).

pub mod clock;
pub mod collector;
pub mod coordinator;
pub mod data_api;
pub mod error;
pub mod http_util;
pub mod interleaver;
pub mod logging;
pub mod mykolaiv;
pub mod scheduler;
pub mod telegram;

pub use clock::{Clock, SystemClock};
pub use collector::{
    AddressCollector, AddressGroupRequest, CompositeAddressCollector, CompositeScheduleCollector,
    DirectDtekScraperPlaceholder, HouseCandidatesQuery, RegionSnapshotRequest, ScheduleCollector,
    StreetCandidatesQuery,
};
pub use coordinator::{CoordinatorError, DtekRequestCoordinator, RequestLease};
pub use data_api::{
    AddressGroupQuery, AddressGroupResolutionResult, AddressLineResolution, CatalogPage,
    DataApiAddressClient, DataApiChangeCursor, DataApiChangeHint, DataApiChangePage,
    DtekDataApiClient, DtekDataApiHouseOutageAdapter, DtekDataApiScheduleAdapter,
    GroupCandidatesResult, HouseCandidatesResult, LookupAdapterOptions,
    RegionSnapshotAdapterOptions, StreetCatalogResult, ValueCandidatesResult,
};
pub use error::{
    CollectorError, DataApiAddressError, DataApiAddressUnavailableError, DataApiClientError,
    DtekDataApiError, DtekSourceRequestError, DtekSourceUnavailableError, InvalidArgumentError,
    SendGateError,
};
pub use interleaver::{UpdateInterleaveStatistics, UpdateInterleaver};
pub use logging::{AuditResponseMeta, RequestResponseAuditLogger};
pub use mykolaiv::{
    is_mykolaiv_source, MykolaivAddressQuery, MykolaivClient, MykolaivLookupAudit,
    MykolaivSnapshotRequest, MykolaivWorkerLookup, MYKOLAIV_HOST,
};
pub use scheduler::{AddressSyncScheduler, ScheduledAddressSyncBatch};
pub use telegram::{
    html_to_plain_text, is_rate_limited, publication_superseded_result, read_result_retry_after,
    BlockedRecipientObserver, CopyMessageRequest, EditInlineKeyboardRequest, EditPhotoRequest,
    InlineKeyboardButton, PhotoDeliveryCanceled, PhotoFileIdCache, QuietChatPredicate,
    RecipientFailureCheck, ReplyKeyboardMessage, SendDocumentRequest, SendLane, SendPhotoRequest,
    SendTextOptions, TelegramApiClient, TelegramApiClientConfig, TelegramApiResult,
    TelegramCanceled, TelegramChatInfo, TelegramChatMemberCountInfo, TelegramChatMemberInfo,
    TelegramForumTopicInfo, TelegramHttpResponse, TelegramLaneClient, TelegramMeInfo,
    TelegramPhotoDeliveryQueue,
    TelegramPollingBackoff, TelegramPollingResult, TelegramRecipientBlockRegistry,
    TelegramSendGate, TelegramSendGateConfig, TelegramUpdateDto, TelegramWebAppLaunchUrl,
    WebAppButtonMessage, DEFAULT_TELEGRAM_API_BASE_URL, PHOTO_FILE_ID_CACHE_CAPACITY,
};
