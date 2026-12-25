//! Shared time-skew, TTL, and delegation-lifetime constants.

/// Default time-to-live in milliseconds, shared by message signatures, chunks, and DHT entries.
pub const DEFAULT_TTL_MS: u64 = 600 * 1000;

/// Maximum accepted time-to-live in milliseconds for message signatures, chunks, and DHT entries.
pub const MAX_TTL_MS: u64 = DEFAULT_TTL_MS * 10;

/// Clock-skew tolerance for timestamped signatures and delegations, in milliseconds.
pub const TS_OFFSET_TOLERANCE_MS: u128 = 3000;

/// Default lifetime of a newly issued delegation in milliseconds (30 days).
pub const DEFAULT_DELEGATION_TTL_MS: u64 = 30 * 24 * 3600 * 1000;
