//! The onion runtime's registration delegates its namespace's admission (#888) and replay
//! (#1081).

use std::sync::Arc;

use rings_core::delegation::DelegateeKey;
use rings_core::ecc::SecretKey;
use rings_core::message::ProtocolId;

use crate::error::Result;
use crate::extension::ext::Extensions;
use crate::onion::runtime::OnionRuntime;
use crate::processor::ProcessorBuilder;
use crate::processor::ProcessorConfig;

/// The extensions and onion runtime config of a fresh processor that advertises nothing.
fn extensions() -> Result<(Extensions, crate::onion::runtime::OnionRuntimeConfig)> {
    let session = DelegateeKey::new_with_seckey(&SecretKey::random())?;
    let config = ProcessorConfig::new(1, String::new(), session, 1);
    let processor = Arc::new(
        ProcessorBuilder::from_config(&config)?
            .advertise_presence(false)
            .build()?,
    );
    let onion_config = processor.onion_runtime_config();
    Ok((Extensions::new(processor), onion_config))
}

/// Installing the onion runtime makes core skip the per-origin message count for onion cells,
/// which the L9 link charge admits instead, and admit them in their link's volatile replay
/// window, which the onion replay store and process epoch back (Obligation R); and for nothing
/// else.
#[tokio::test]
async fn test_the_onion_runtime_delegates_only_its_namespace() -> Result<()> {
    let (extensions, onion_config) = extensions()?;
    let cell = ProtocolId::ONION_CIRCUIT;
    let other = ProtocolId::ECHO;
    assert!(!extensions.delegates_admission(&cell));
    assert!(!extensions.delegates_replay(&cell));

    let _runtime = OnionRuntime::install(&extensions, onion_config)?;
    assert!(extensions.delegates_admission(&cell));
    assert!(extensions.delegates_replay(&cell));
    assert!(!extensions.delegates_admission(&other));
    assert!(!extensions.delegates_replay(&other));
    Ok(())
}
