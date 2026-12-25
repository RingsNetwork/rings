//! Injectable cryptographic entropy capability for protocol and session state machines.

use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use rand::rngs::StdRng;
use rand::CryptoRng;
use rand::RngCore;
use rand::SeedableRng;
pub use rings_crypto::entropy::SystemEntropy;

/// Version-4 nibble bits for generated UUIDs.
#[cfg(feature = "uuid")]
const UUID_VERSION_4: u8 = 0x40;
/// RFC 4122 variant bits for generated UUIDs.
#[cfg(feature = "uuid")]
const UUID_RFC4122_VARIANT: u8 = 0x80;

/// Object-safe cryptographically strong random byte stream usable across threads.
pub trait CryptoRngCore: RngCore + CryptoRng + Send {}

impl<T: RngCore + CryptoRng + Send> CryptoRngCore for T {}

/// Exclusive lock guard over a [`SharedRng`] stream.
pub struct SharedRngGuard<'a> {
    /// Held mutex guard granting exclusive access to the boxed RNG stream.
    guard: MutexGuard<'a, Box<dyn CryptoRngCore>>,
}

impl fmt::Debug for SharedRngGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedRngGuard").finish_non_exhaustive()
    }
}

impl RngCore for SharedRngGuard<'_> {
    fn next_u32(&mut self) -> u32 {
        self.guard.next_u32()
    }

    fn next_u64(&mut self) -> u64 {
        self.guard.next_u64()
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.guard.fill_bytes(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
        self.guard.try_fill_bytes(dest)
    }
}

impl CryptoRng for SharedRngGuard<'_> {}

/// Shared, cloneable cryptographic RNG capability.
#[derive(Clone)]
pub struct SharedRng {
    /// Shared mutex-guarded boxed cryptographic RNG.
    inner: Arc<Mutex<Box<dyn CryptoRngCore>>>,
    /// Whether this capability represents ambient system entropy rather than an explicitly
    /// injected or seeded RNG stream.
    #[cfg(all(feature = "uuid", feature = "dummy", not(target_family = "wasm")))]
    is_system: bool,
}

impl Default for SharedRng {
    fn default() -> Self {
        Self::system()
    }
}

impl fmt::Debug for SharedRng {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedRng").finish_non_exhaustive()
    }
}

impl SharedRng {
    /// Construct an entropy capability backed by [`SystemEntropy`].
    pub fn system() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Box::new(SystemEntropy))),
            #[cfg(all(feature = "uuid", feature = "dummy", not(target_family = "wasm")))]
            is_system: true,
        }
    }

    /// Construct a deterministic CSPRNG capability seeded from `seed`.
    pub fn seed_from_u64(seed: u64) -> Self {
        Self::from_rng(StdRng::seed_from_u64(seed))
    }

    /// Construct a deterministic CSPRNG capability seeded from 32 bytes.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self::from_rng(StdRng::from_seed(seed))
    }

    /// Wrap an arbitrary caller-supplied cryptographic RNG.
    pub fn from_rng<R: CryptoRngCore + 'static>(rng: R) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Box::new(rng))),
            #[cfg(all(feature = "uuid", feature = "dummy", not(target_family = "wasm")))]
            is_system: false,
        }
    }

    /// Acquire exclusive access to the underlying RNG stream.
    pub fn lock_rng(&self) -> SharedRngGuard<'_> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        SharedRngGuard { guard }
    }

    /// Run `f` with exclusive access to the underlying RNG stream.
    pub fn with_rng<T>(&self, f: impl FnOnce(&mut SharedRngGuard<'_>) -> T) -> T {
        let mut guard = self.lock_rng();
        f(&mut guard)
    }

    /// Draw an RFC 4122 version-4 UUID from this capability's byte stream.
    ///
    /// When the `dummy` simulation hook is active on native targets, only ambient
    /// [`SharedRng::system`] UUID draws consult the thread-local override; explicitly injected
    /// or seeded [`SharedRng`] streams always draw exclusively from their own RNG state.
    #[cfg(feature = "uuid")]
    pub fn next_uuid(&self) -> uuid::Uuid {
        #[cfg(all(feature = "dummy", not(target_family = "wasm")))]
        if self.is_system {
            if let Some(uuid) = super::sim_hooks::next_uuid_override() {
                return uuid;
            }
        }
        let mut bytes = [0_u8; 16];
        self.lock_rng().fill_bytes(&mut bytes);
        let [_, _, _, _, _, _, ref mut version, _, ref mut variant, ..] = bytes;
        *version = (*version & 0x0f) | UUID_VERSION_4;
        *variant = (*variant & 0x3f) | UUID_RFC4122_VARIANT;
        uuid::Uuid::from_bytes(bytes)
    }
}

impl RngCore for SharedRng {
    fn next_u32(&mut self) -> u32 {
        self.lock_rng().next_u32()
    }

    fn next_u64(&mut self) -> u64 {
        self.lock_rng().next_u64()
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.lock_rng().fill_bytes(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
        self.lock_rng().try_fill_bytes(dest)
    }
}

impl CryptoRng for SharedRng {}

#[cfg(all(test, feature = "uuid", feature = "dummy", not(target_family = "wasm")))]
mod tests {
    use super::SharedRng;
    use crate::utils::sim_hooks::SimHookGuard;

    /// Ambient UUID override callback returning a fixed sentinel UUID.
    fn fixed_ambient_uuid() -> Option<uuid::Uuid> {
        Some(uuid::Uuid::from_bytes([0xAB; 16]))
    }

    /// Epoch hook returning no override.
    fn no_epoch() -> Option<u128> {
        None
    }

    #[test]
    fn test_ambient_uuid_hook_does_not_perturb_explicitly_seeded_rng() {
        let baseline = SharedRng::seed_from_u64(42).next_uuid();
        let _guard = SimHookGuard::install_with_uuid(no_epoch, fixed_ambient_uuid);
        let seeded = SharedRng::seed_from_u64(42).next_uuid();
        assert_eq!(seeded, baseline);
        assert_eq!(
            SharedRng::system().next_uuid(),
            uuid::Uuid::from_bytes([0xAB; 16])
        );
    }
}
