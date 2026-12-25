# rings-identity

DID ring arithmetic, post-quantum hybrid delegation (`Delegation`, `DelegateeKey`, `Account`),
domain-separated message signing (`DomainTag`, `SigningDomain`, `MessageSigner`,
`MessageVerification`), and injectable clock/entropy capabilities for the Rings Network.

Sits directly on `rings-algebra` and `rings-crypto`, below `rings-core`, so standalone services
such as `rings-turn` can verify accounts, delegations, and signatures without pulling in Chord
DHT, Swarm, or WebRTC transport layers.
