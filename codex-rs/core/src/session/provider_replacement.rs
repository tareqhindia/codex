//! Tracks a resumed provider runtime until its originating operation is admitted.

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

use super::session::Session;

#[derive(Default)]
pub(crate) struct ProviderReplacement {
    authorized: OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
    admitted: AtomicBool,
    pub(crate) visible: AtomicBool,
    pub(crate) published: CancellationToken,
}

impl ProviderReplacement {
    pub(crate) fn authorize(
        &self,
        check: impl Fn() -> bool + Send + Sync + 'static,
    ) -> CodexResult<()> {
        self.authorized
            .set(Box::new(check))
            .map_err(|_| CodexErr::Fatal("provider runtime already has an admission check".into()))
    }

    /// Called by Core at the native commit boundary with the relevant slot or settings lock.
    pub(crate) fn admit(&self) -> bool {
        self.is_authorized()
            && self
                .admitted
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    pub(crate) fn is_authorized(&self) -> bool {
        self.authorized.get().is_some_and(|check| check())
    }

    pub(crate) fn is_admitted(&self) -> bool {
        self.admitted.load(Ordering::Acquire)
    }
}

impl Session {
    pub(crate) fn provider_runtime_hidden(&self) -> bool {
        self.staged_provider_runtime()
            .is_some_and(|replacement| !replacement.visible.load(Ordering::Acquire))
    }

    pub(crate) fn release_provider_replacement(&self, replacement: &ProviderReplacement) {
        replacement.published.cancel();
        self.input_queue.pending_work_wake.notify_one();
    }

    pub(crate) fn staged_provider_runtime(&self) -> Option<Arc<ProviderReplacement>> {
        self.services
            .thread_extension_data
            .get::<ProviderReplacement>()
            .filter(|replacement| !replacement.published.is_cancelled())
    }
}
