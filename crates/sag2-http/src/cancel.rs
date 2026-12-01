//! The cancel channel a caller hands a transport.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use tokio::sync::watch;

/// A latch that stops the retries of every transport holding a clone of it:
/// the owner's channel ([`crate::HttpTransport::with_cancel`]), which every
/// request of the transport listens to, or a round's
/// ([`crate::HttpTransport::canceller`]), which only the requests of that
/// round listen to.
#[derive(Clone)]
pub struct Cancel {
    signalled: Arc<watch::Sender<bool>>,
}

impl Cancel {
    /// A channel nobody has signalled.
    pub fn new() -> Self {
        Self {
            signalled: Arc::new(watch::channel(false).0),
        }
    }

    /// Latches the channel: from now on every transport holding it gives up
    /// the request it is on, and sends nothing for the next one.
    pub fn cancel(&self) {
        self.signalled.send_replace(true);
    }

    /// Whether the channel is latched.
    pub(crate) fn latched(&self) -> bool {
        *self.signalled.borrow()
    }

    /// Resolves once the channel is latched.
    pub(crate) fn cancelled(&self) -> impl Future<Output = ()> + Send + use<> {
        let mut signalled = self.signalled.subscribe();
        async move {
            // The wait can only end early if every `Cancel` were dropped, and
            // the transport being polled owns one.
            let _ = signalled.wait_for(|latched| *latched).await;
        }
    }
}

impl Default for Cancel {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Cancel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Cancel")
            .field("signalled", &*self.signalled.borrow())
            .finish()
    }
}
