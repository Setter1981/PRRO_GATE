//! A TCP byte relay with switchable link faults, for rehearsals.
//!
//! The gateway talks gRPC over TLS to the tax service. At a rehearsal the relay sits between
//! them: a `hosts` line sends the tax service's name to `127.0.0.1`, the relay accepts the
//! gateway's connections there and opens one connection to the real server (resolved once,
//! at start) for each. It never terminates or looks into TLS: it moves opaque bytes. A
//! command on the control port switches the MODE, which applies at once to every open and
//! every new connection:
//!
//! | mode            | client → server | server → client | new connections                 |
//! |-----------------|-----------------|-----------------|---------------------------------|
//! | `pass`          | relayed         | relayed         | connected upstream              |
//! | `cut`           | —               | —               | accepted and closed at once; every open one closed |
//! | `cut-after <n>` | relayed (on the ones let through) | the same | the next n connected upstream, every later one accepted and closed at once; every open one closed at the switch |
//! | `mute-answers`  | relayed         | read, dropped   | connected upstream              |
//! | `mute-requests` | read, dropped   | relayed         | connected upstream              |
//! | `hold`          | read, dropped   | read, dropped   | accepted, NOT connected upstream |
//! | `delay <ms>`    | relayed ≥ ms after it was read | the same | connected upstream    |
//!
//! # Threads and where the mode is applied
//!
//! * `accept`, `control` — the two listeners (loopback only). A stop wakes them with a
//!   connection of its own.
//! * `conn-<n>` — one per accepted client: connects upstream, starts the four below, waits for
//!   them, closes, logs.
//! * `c2s-read-<n>`, `s2c-read-<n>` — read their socket and append every chunk, stamped with
//!   its release time (the time it was read, plus the delay if the mode is `delay`), to the
//!   direction's FIFO queue. They never look at the mode otherwise, so a mode change never
//!   has to reach a blocked read (on Windows nothing wakes a read blocked in another thread).
//!   They wait for bytes with a `peek` bounded by a 50 ms read timeout (a timed-out peek takes
//!   nothing off the socket) and end within that time once their connection is closed.
//!
//! # Closing a connection
//!
//! Each socket has ONE handle, shared by `Arc` (no `try_clone`). A close marks the connection,
//! shuts both sockets down (an immediate FIN where the platform honours it), wakes the
//! writers and the coordinator; the readers see the mark within 50 ms; then the coordinator
//! drops the last handles and the sockets are CLOSED — which every platform shows the peer,
//! whatever `shutdown()` did. A test turns `shutdown()` off and checks the peers still see
//! every close.
//! * `c2s-write-<n>`, `s2c-write-<n>` — take the queue's FRONT chunk once it is due and only
//!   then decide its fate under the current mode ([`relay`]'s `decide`): pass it on, or drop
//!   it. They wait on a condition variable, so a mode change or a close reaches them at once.
//!   One FIFO per direction is why `delay` keeps the order and why `pass` → `delay` → `pass`
//!   loses and duplicates nothing: a chunk read under `pass` waits behind earlier delayed ones.
//!
//! # The rule that keeps TLS honest
//!
//! Once a single byte of a connection has been dropped, its TLS stream is broken for good.
//! The decision to drop, the counters and the connection's "dropped" mark are taken under the
//! same lock as a mode change; a mode change away from `mute-answers`, `mute-requests` or
//! `hold` closes, under that lock, every connection that has dropped at least one byte (and
//! every connection accepted during `hold`, which has no upstream). From that moment no byte
//! of such a connection is passed on; connections that dropped nothing continue.
//!
//! Modules: [`relay`] (listeners, connections, modes applied), [`mode`], [`control`] (the
//! one-line control protocol and `ctl`), [`config`] (address checks), [`log`], [`clock`],
//! [`stop`].

pub mod clock;
pub mod config;
pub mod control;
pub mod log;
pub mod mode;
pub mod relay;
pub mod stop;
