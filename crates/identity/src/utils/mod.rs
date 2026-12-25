//! Injectable clock, cryptographic entropy, and deterministic simulation hooks.

pub mod rng;
#[cfg(feature = "dummy")]
pub mod sim_hooks;
pub mod time;

pub use rng::CryptoRngCore;
pub use rng::SharedRng;
pub use rng::SharedRngGuard;
pub use rng::SystemEntropy;
pub use time::get_epoch_ms;
pub use time::is_simulated_epoch_ms;
pub use time::Clock;
pub use time::ClockFloor;
pub use time::ManualClock;
pub use time::SharedClock;
pub use time::SystemClock;
pub use time::SYSTEM_CLOCK;
