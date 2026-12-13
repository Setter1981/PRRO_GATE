//! A stop request any thread can make (the Ctrl+C / SIGTERM handler) and the main thread
//! waits for.

use std::sync::{Arc, Condvar, Mutex, PoisonError};

/// Level-triggered: a request made before anybody waits is still seen. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct Stop {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl Stop {
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask for the stop. Safe to call more than once, from any thread.
    pub fn request(&self) {
        *self.inner.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.inner.1.notify_all();
    }

    /// Block until a stop is requested.
    pub fn wait(&self) {
        let mut requested = self.inner.0.lock().unwrap_or_else(PoisonError::into_inner);
        while !*requested {
            requested = self
                .inner
                .1
                .wait(requested)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}
