# rings-algebra

`rings-algebra` defines the algebraic structure traits and law witnesses shared across Rings crates, including DHT identifiers (`rings-core`), elliptic-curve groups and post-quantum module lattices (`rings-crypto`), CRDT storage merge (`rings-core::dht::entry`), and typed onion pipeline composition (`rings-node::onion`).

## Trait Surface

The crate models carriers and algebraic operations rather than object hierarchies:

- `Semigroup`, `Monoid`, and `CommutativeMonoid`: associative aggregation and monoidal composition.
- `Zero`, `One`, and `AbelianGroup`: additive and multiplicative identities and abelian group structure (used by 160-bit Chord identifiers `Z / 2^160 Z` and elliptic-curve point groups).
- `CommutativeRing`, `Field`, and `Module`: commutative ring, field inverse, and right scalar module action structures.
- `JoinSemilattice` and `PartialJoinSemilattice`: total and fibred CRDT merge structures for replicated DHT entries (`Entry`, `PlacedEntry`).
- `Category`: typed morphism composition with identity and associativity laws (implemented by `OnionPipelineTerm` in `rings-node`).
- `NormedRing`, `CyclotomicRing`, `FreeModule`, and `NttDomain`: ring- and module-LWE algebraic carriers underlying `ML-KEM-768` and `ML-DSA-44` lattice cryptography.

## Law Witnesses

Rust trait bounds check operation shapes (`Add`, `Neg`, `Mul`) but cannot prove algebraic laws. The `rings_algebra::laws` module exports `assert_*_laws` witnesses unconditionally so downstream crates can test associativity, commutativity, distributivity, identity, inverse, strong eventual consistency, and NTT isomorphism laws against their own carrier types.

## Build and Test

```sh
cargo test -p rings-algebra
```
