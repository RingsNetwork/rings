//! Re-exports of the standalone `rings-sphinx` KEM-Sphinx packet, header, carry, and builder
//! modules, binding [`cell::Charged`] to `rings-node`'s [`OnionAdmissionCharge`].

pub(crate) use rings_sphinx::builder;
pub(crate) use rings_sphinx::carry;
pub(crate) use rings_sphinx::class;
pub(crate) use rings_sphinx::header;
pub(crate) use rings_sphinx::layer;
pub(crate) use rings_sphinx::seed;

/// Cell types bound to `rings-node`'s [`crate::onion::circuit::OnionAdmissionCharge`] and
/// [`crate::onion::circuit::OnionAdmissionProof`].
pub(crate) mod cell {
    pub(crate) use rings_sphinx::cell::OnionCell;
    pub(crate) use rings_sphinx::cell::OnionCreditSurb;
    pub(crate) use rings_sphinx::cell::OnionPeeledCell;
    pub(crate) use rings_sphinx::cell::OnionProduceError;
    pub(crate) use rings_sphinx::cell::OnionStep;
    pub(crate) use rings_sphinx::cell::OnionStepError;
    pub(crate) use rings_sphinx::cell::OnionSurb;
    #[cfg(test)]
    pub(crate) use rings_sphinx::cell::ONION_FULL_SURB_BYTES;
    pub(crate) use rings_sphinx::cell::ONION_SURB_BYTES;

    /// A value paired with `rings-node`'s admission charge token.
    pub(crate) type Charged<C> =
        rings_sphinx::cell::Charged<C, crate::onion::circuit::OnionAdmissionCharge>;

    /// A peeled cell bound to `rings-node`'s private [`OnionAdmissionProof`](crate::onion::circuit::OnionAdmissionProof).
    pub(crate) type OnionAdmittedCell =
        rings_sphinx::cell::OnionAdmittedCell<crate::onion::circuit::OnionAdmissionProof>;
}
