# rings-dranking

Pure, zero-IO implementation of the consensus-free DRanking trust algebra specified in `papers/dranking.tex` and formally verified in Lean 4 at [RingsNetwork/rings-dranking](https://github.com/RingsNetwork/rings-dranking).

## Components

- `receipt`: Deterministic order-independent aggregation of validated `Relay` and `Store` receipts (`Probe` excluded by construction), with fail-closed `(beneficiary, epoch, nonce)` conflict rejection and row sub-stochastic normalization.
- `algebra`: Self-retaining damped trust update (`self_retaining_step`) and local blocklist revocation (`blocklisted_self_retaining_step`) preserving non-negativity, unit mass conservation, empty-epoch retention, and conditional Sybil / perturbation bounds.
- `quantize`: Single-step output quantization (`quantize_global` and `quantize_candidate_set`) enforcing `M > N` and `M * T(E) > |E|` so integer scheduling denominators stay strictly positive with bounded relative-share inflation.
