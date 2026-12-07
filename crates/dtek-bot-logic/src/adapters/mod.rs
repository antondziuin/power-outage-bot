//! Concrete adapters connecting `dtek-bot-logic` port traits to workspace crates
//! (`dtek-storage`, `dtek-render`, `dtek-net`, `dtek-ai`).

use tokio_util::sync::CancellationToken;

pub mod ai;
pub mod net;
pub mod render;
pub mod storage;

pub use ai::{DataApiStreetWarmer, PowerMcpAssistantAdapter};
pub use net::{CompositeScheduleCollectorAdapter, DataApiClientAdapter, TelegramClientAdapter};
pub use render::ChromiumDayRendererAdapter;
pub use storage::{
    SqliteBotStateStoreAdapter, SqliteDataApiStateStoreAdapter, SqliteOperationalStoresAdapter,
};

/// RAII guard that cancels its [`CancellationToken`] when dropped (e.g., when an in-flight
/// adapter future is dropped by `tokio::select!` or `BotEngine` shutdown).
#[derive(Debug)]
pub(crate) struct CancelOnDrop(CancellationToken);

impl CancelOnDrop {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self(CancellationToken::new())
    }

    #[must_use]
    pub(crate) fn token(&self) -> CancellationToken {
        self.0.clone()
    }
}

impl Default for CancelOnDrop {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::CancelOnDrop;

    #[test]
    fn cancel_on_drop_cancels_cloned_token_when_dropped() {
        let guard = CancelOnDrop::new();
        let token = guard.token();
        assert!(!token.is_cancelled());
        drop(guard);
        assert!(token.is_cancelled());
    }
}
