use rings_transport::core::pool::ChannelLane;

use crate::message::MessageCategory;
use crate::message::MessageKind;

/// Total number of inbound lanes (one per [`MessageCategory`]).
pub(super) const INBOUND_LANE_COUNT: usize = MessageCategory::COUNT;

/// Logical inbound scheduling lane for classified frames (isomorphic to [`MessageCategory`]).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum InboundLane {
    /// DHT topology and routing control messages.
    DhtControl,
    /// DHT entry and relay storage messages.
    Storage,
    /// End-to-end encrypted or direct protocol messages.
    E2e,
    /// Application-layer custom payloads.
    Application,
}

impl InboundLane {
    /// All inbound lanes ordered by their dense array index.
    pub(super) const ALL: [Self; INBOUND_LANE_COUNT] = [
        Self::DhtControl,
        Self::Storage,
        Self::E2e,
        Self::Application,
    ];

    /// Map a [`MessageCategory`] to its corresponding [`InboundLane`].
    pub(super) const fn from_class(class: MessageCategory) -> Self {
        match class {
            MessageCategory::DhtControl => Self::DhtControl,
            MessageCategory::Storage => Self::Storage,
            MessageCategory::E2e => Self::E2e,
            MessageCategory::Application => Self::Application,
        }
    }

    /// Map a [`MessageKind`] to its [`InboundLane`].
    pub(crate) const fn from_kind(kind: MessageKind) -> Self {
        Self::from_class(kind.class())
    }

    /// Return the zero-based dense index of this lane in [`Self::ALL`].
    pub(super) const fn index(self) -> usize {
        match self {
            Self::DhtControl => 0,
            Self::Storage => 1,
            Self::E2e => 2,
            Self::Application => 3,
        }
    }

    /// Return the [`MessageCategory`] carried by this lane.
    pub(in crate::swarm::callback) const fn class(self) -> MessageCategory {
        match self {
            Self::DhtControl => MessageCategory::DhtControl,
            Self::Storage => MessageCategory::Storage,
            Self::E2e => MessageCategory::E2e,
            Self::Application => MessageCategory::Application,
        }
    }

    /// The lane of the class whose channel lane is `carrier` (one lane per class), or
    /// [`Self::Application`] when no transport carrier is supplied: the lane a chunked message's
    /// first fragment is charged on, so the completed message is dispatched on the lane its
    /// reservation sits in (#932, #1368).
    pub(super) fn of_carrier(carrier: Option<ChannelLane>) -> Self {
        Self::ALL
            .into_iter()
            .find(|lane| Some(lane.class().channel_lane()) == carrier)
            .unwrap_or(Self::Application)
    }

    /// Whether a frame of this lane may have arrived on `carrier`, the transport lane whose
    /// credit it took (one lane per class): a lane admits only its class's channel lane, so the
    /// priority lane's credit carries DHT control alone; no carrier (a frame handed in without a
    /// transport) is unconstrained.
    pub(in crate::swarm::callback) fn admits_carrier(self, carrier: Option<ChannelLane>) -> bool {
        carrier.is_none_or(|carrier| self.class().channel_lane() == carrier)
    }
}

/// Compile-time check that every lane in `lanes` sits at its own [`InboundLane::index`].
const fn lanes_follow_indices(lanes: &[InboundLane], index: usize) -> bool {
    match lanes.split_first() {
        None => true,
        Some((lane, remaining)) => {
            lane.index() == index && lanes_follow_indices(remaining, index + 1)
        }
    }
}

const _: () = assert!(lanes_follow_indices(&InboundLane::ALL, 0));

#[cfg(test)]
mod tests {
    use rings_transport::core::pool::ChannelLane;

    use super::InboundLane;

    /// Every lane admits only its own class's channel lane when a carrier is present.
    #[test]
    fn test_a_lane_admits_only_its_class_channel() {
        let channels = [0, 1, 2, 3].map(ChannelLane::new);
        for lane in InboundLane::ALL {
            for carrier in channels {
                let expected = lane.class().channel_lane() == carrier;
                assert_eq!(lane.admits_carrier(Some(carrier)), expected, "{lane:?}");
            }
            assert!(lane.admits_carrier(None));
        }
        assert!(!InboundLane::DhtControl.admits_carrier(Some(ChannelLane::new(3))));
        assert!(!InboundLane::Application.admits_carrier(Some(ChannelLane::PRIORITY)));
    }
}
