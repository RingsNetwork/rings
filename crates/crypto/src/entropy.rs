//! Cryptographic entropy source with an optional thread-local override seam for
//! deterministic simulation replay.

#[cfg(feature = "entropy-override")]
use std::cell::Cell;
#[cfg(feature = "entropy-override")]
use std::marker::PhantomData;
#[cfg(feature = "entropy-override")]
use std::rc::Rc;

use rand::rngs::OsRng;
use rand::CryptoRng;
use rand::RngCore;

/// Signature of a thread-local entropy override callback.
///
/// Returning `true` indicates `dest` was filled by the override; returning `false`
/// falls back to the operating system CSPRNG.
#[cfg(feature = "entropy-override")]
pub type EntropyOverrideFn = fn(&mut [u8]) -> bool;

#[cfg(feature = "entropy-override")]
thread_local! {
    /// Active thread-local entropy override hook, if any.
    static ENTROPY_OVERRIDE: Cell<Option<EntropyOverrideFn>> = const { Cell::new(None) };
}

/// RAII guard installing a thread-local [`SystemEntropy`] override hook.
///
/// When dropped, the previously installed hook (if any) is restored. The guard is
/// `!Send` and `!Sync` so it always restores on the thread that installed it.
#[cfg(feature = "entropy-override")]
#[derive(Debug)]
pub struct EntropyOverrideGuard {
    /// Previously active hook to restore on drop.
    previous: Option<EntropyOverrideFn>,
    /// Prevent sending or sharing across threads.
    _current_thread: PhantomData<Rc<()>>,
}

#[cfg(feature = "entropy-override")]
impl EntropyOverrideGuard {
    /// Install `hook` as the active thread-local entropy override until the returned
    /// guard is dropped.
    pub fn install(hook: EntropyOverrideFn) -> Self {
        let previous = ENTROPY_OVERRIDE.with(|slot| slot.replace(Some(hook)));
        Self {
            previous,
            _current_thread: PhantomData,
        }
    }
}

#[cfg(feature = "entropy-override")]
impl Drop for EntropyOverrideGuard {
    fn drop(&mut self) {
        ENTROPY_OVERRIDE.with(|slot| {
            slot.set(self.previous);
        });
    }
}

/// Try to fill `dest` from the active thread-local override hook, if one is installed.
#[cfg(feature = "entropy-override")]
fn try_fill_override(dest: &mut [u8]) -> bool {
    ENTROPY_OVERRIDE.with(|slot| match slot.get() {
        Some(hook) => hook(dest),
        None => false,
    })
}

/// Default entropy source backed by the operating system CSPRNG (or the active
/// thread-local override when `feature = "entropy-override"` is enabled).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemEntropy;

impl RngCore for SystemEntropy {
    fn next_u32(&mut self) -> u32 {
        let mut bytes = [0_u8; 4];
        self.fill_bytes(&mut bytes);
        u32::from_le_bytes(bytes)
    }

    fn next_u64(&mut self) -> u64 {
        let mut bytes = [0_u8; 8];
        self.fill_bytes(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        #[cfg(feature = "entropy-override")]
        if try_fill_override(dest) {
            return;
        }
        OsRng.fill_bytes(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
        #[cfg(feature = "entropy-override")]
        if try_fill_override(dest) {
            return Ok(());
        }
        OsRng.try_fill_bytes(dest)
    }
}

impl CryptoRng for SystemEntropy {}
