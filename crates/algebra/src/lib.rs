#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]
#![cfg_attr(
    test,
    allow(
        clippy::allow_attributes,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::missing_docs_in_private_items,
        clippy::panic,
        clippy::unwrap_used
    )
)]

//! Algebraic structure traits and law witnesses shared by DHT identifiers,
//! elliptic-curve groups, and module-lattice cryptography.
//!
//! This crate names the algebraic structure carried by a domain type. It is
//! deliberately about carriers and operations, not about object hierarchies:
//! the implementing type is the carrier set, and each trait states which
//! operations and laws are part of that type's public model.
//!
//! ## Model Boundary
//!
//! Rust trait bounds can require operation shapes such as
//! [`std::ops::Add`], [`std::ops::Neg`], or [`std::ops::Mul`].
//! They cannot prove associativity, commutativity, distributivity, identity, or
//! inverse laws. Implementing one of these traits is therefore a proof
//! obligation: the implementation asserts the law, and law tests witness the
//! assertion on representative samples.
//!
//! The public surface is intentionally small:
//!
//! - [`Semigroup`], [`Monoid`], and [`CommutativeMonoid`] model associative
//!   aggregation and monoidal composition.
//! - [`Zero`] and [`One`] name additive and multiplicative identities together
//!   with the operations whose identities they are.
//! - [`AbelianGroup`] is the additive structure used by Chord identifiers and
//!   elliptic-curve points.
//! - [`CommutativeRing`] combines an additive abelian group with commutative
//!   multiplication and a multiplicative identity.
//! - [`Field`] is a commutative ring whose non-zero elements have inverses.
//! - [`Module`] is a right scalar action of a commutative ring on an abelian
//!   group.
//! - [`JoinSemilattice`] and [`PartialJoinSemilattice`] model total and
//!   fibred CRDT merge structures used by replicated DHT state.
//! - [`Category`] models typed morphism composition (such as onion Kleisli
//!   pipelines) with identity and associativity laws.
//! - [`NormedRing`], [`CyclotomicRing`], [`FreeModule`], and [`NttDomain`]
//!   model the ring- and module-LWE algebraic structures underlying post-quantum
//!   lattice cryptography.
//!
//! ## Law Witnesses
//!
//! The `assert_*_laws` helpers in [`laws`] are test witnesses, not proofs in
//! the type system. They are exported unconditionally so downstream crates can
//! verify their own carrier implementations through the same vocabulary.

/// Category morphism composition trait and law witnesses.
mod category;
/// Field trait and law witnesses.
mod field;
/// Abelian group traits and law witnesses.
mod group;
/// Join-semilattice trait and law witnesses.
mod lattice;
/// Module action trait and law witnesses.
mod module;
/// Normed cyclotomic rings, free modules, and NTT isomorphism traits.
mod module_lattice;
/// Commutative ring traits and law witnesses.
mod ring;
/// Semigroup and monoid traits and law witnesses.
mod semigroup;

pub use category::Category;
pub use field::Field;
pub use group::AbelianGroup;
pub use group::Zero;
pub use lattice::JoinSemilattice;
pub use lattice::PartialJoinSemilattice;
pub use module::Module;
pub use module_lattice::CyclotomicRing;
pub use module_lattice::FreeModule;
pub use module_lattice::NormedRing;
pub use module_lattice::NttDomain;
pub use ring::CommutativeRing;
pub use ring::One;
pub use semigroup::CommutativeMonoid;
pub use semigroup::Monoid;
pub use semigroup::Semigroup;

/// Unconditionally exported algebraic law witnesses for downstream test suites.
pub mod laws {
    pub use crate::category::assert_category_laws;
    pub use crate::field::assert_field_laws;
    pub use crate::group::assert_abelian_group_laws;
    pub use crate::lattice::assert_join_semilattice_laws;
    pub use crate::lattice::assert_partial_join_semilattice_laws;
    pub use crate::lattice::assert_strong_eventual_consistency;
    pub use crate::module::assert_module_action_laws;
    pub use crate::module_lattice::assert_free_module_laws;
    pub use crate::module_lattice::assert_normed_ring_laws;
    pub use crate::module_lattice::assert_ntt_isomorphism_laws;
    pub use crate::ring::assert_commutative_ring_laws;
    pub use crate::semigroup::assert_commutative_monoid_laws;
    pub use crate::semigroup::assert_monoid_laws;
    pub use crate::semigroup::assert_semigroup_laws;
}

#[cfg(test)]
pub use laws::*;
