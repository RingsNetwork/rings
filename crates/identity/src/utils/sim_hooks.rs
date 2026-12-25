//! Deterministic simulation override hooks registered by downstream `dummy` test harnesses.
//!
//! Storing thread-local callback hooks here lets `rings-identity` read simulated timestamps and
//! deterministic UUIDs without depending upward on `rings-core::simulation` or
//! `rings-core::dummy_simulation`.

use std::cell::Cell;
use std::marker::PhantomData;
use std::rc::Rc;

/// Thread-local callback returning an optional simulated Unix epoch timestamp in milliseconds.
type EpochOverrideFn = fn() -> Option<u128>;
/// Thread-local callback returning an optional deterministic UUID for simulation runs.
#[cfg(feature = "uuid")]
type UuidOverrideFn = fn() -> Option<uuid::Uuid>;

thread_local! {
    static EPOCH_HOOK: Cell<Option<EpochOverrideFn>> = const { Cell::new(None) };
    #[cfg(feature = "uuid")]
    static UUID_HOOK: Cell<Option<UuidOverrideFn>> = const { Cell::new(None) };
}

/// RAII guard installing thread-local clock and UUID simulation hooks and restoring the previous
/// hooks on drop.
pub struct SimHookGuard {
    /// Previously installed epoch hook restored when this guard drops.
    previous_epoch: Option<EpochOverrideFn>,
    /// Previously installed UUID hook restored when this guard drops.
    #[cfg(feature = "uuid")]
    previous_uuid: Option<UuidOverrideFn>,
    /// `!Send + !Sync` marker tying guard drop to the installing thread.
    _current_thread: PhantomData<Rc<()>>,
}

impl SimHookGuard {
    /// Install `epoch` override hook on the current thread, preserving any existing UUID hook.
    pub fn install(epoch: EpochOverrideFn) -> Self {
        let previous_epoch = EPOCH_HOOK.with(|cell| cell.replace(Some(epoch)));
        #[cfg(feature = "uuid")]
        let previous_uuid = UUID_HOOK.with(Cell::get);
        Self {
            previous_epoch,
            #[cfg(feature = "uuid")]
            previous_uuid,
            _current_thread: PhantomData,
        }
    }

    /// Install both `epoch` and `uuid` override hooks on the current thread.
    #[cfg(feature = "uuid")]
    pub fn install_with_uuid(epoch: EpochOverrideFn, uuid: UuidOverrideFn) -> Self {
        let previous_epoch = EPOCH_HOOK.with(|cell| cell.replace(Some(epoch)));
        let previous_uuid = UUID_HOOK.with(|cell| cell.replace(Some(uuid)));
        Self {
            previous_epoch,
            previous_uuid,
            _current_thread: PhantomData,
        }
    }
}

impl Drop for SimHookGuard {
    fn drop(&mut self) {
        EPOCH_HOOK.with(|cell| cell.set(self.previous_epoch));
        #[cfg(feature = "uuid")]
        UUID_HOOK.with(|cell| cell.set(self.previous_uuid));
    }
}

/// Read the active thread's simulated epoch timestamp in milliseconds, if any.
pub fn epoch_ms_override() -> Option<u128> {
    EPOCH_HOOK.with(|cell| cell.get().and_then(|hook| hook()))
}

/// Read the active thread's simulated UUID override, if any.
#[cfg(feature = "uuid")]
pub fn next_uuid_override() -> Option<uuid::Uuid> {
    UUID_HOOK.with(|cell| cell.get().and_then(|hook| hook()))
}
