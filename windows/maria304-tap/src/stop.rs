//! A stop request any thread can make and any thread can wait for: Ctrl+C / SIGTERM in a
//! console, the service manager's "stop" for the service, `Tap::stop` in tests.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Level-triggered: a request made before anybody waits is still seen. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct Stop {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl Stop {
    pub fn new() -> Self {
        Self::default()
    }

    fn flag(&self) -> MutexGuard<'_, bool> {
        self.inner.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ask for the stop. Safe to call more than once, from any thread.
    pub fn request(&self) {
        *self.flag() = true;
        self.inner.1.notify_all();
    }

    pub fn is_requested(&self) -> bool {
        *self.flag()
    }

    /// Block until a stop is requested.
    pub fn wait(&self) {
        let mut flag = self.flag();
        while !*flag {
            flag = self
                .inner
                .1
                .wait(flag)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Block until a stop is requested or `timeout` passes; `true` when a stop was requested.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut flag = self.flag();
        while !*flag {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            flag = self
                .inner
                .1
                .wait_timeout(flag, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}
