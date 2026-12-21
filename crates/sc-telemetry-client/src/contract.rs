// SPDX-FileCopyrightText: Cloud Imperium Games
//
// SPDX-License-Identifier: LicenseRef-StarCitizen-Developer-Terms

//! The tracked contract: its details arrive once per revision, so they are kept between frames.

use std::sync::Arc;

use sc_telemetry_proto::v1::{ContractDetails, TelemetryStreamResponse};

/// The contract the player tracks, as the last frames described it.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackedContract {
    /// The newest revision seen; never 0.
    pub revision: u32,
    /// The newest details received, `None` until the first arrive.
    pub details: Option<Arc<ContractDetails>>,
    /// The revision `details` belongs to.
    pub details_revision: u32,
}

impl TrackedContract {
    /// The game announced a revision whose details have not arrived yet.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.details_revision != self.revision
    }
}

/// Folds each frame's contract into the one kept: details by revision, cleared when untracked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContractLatch {
    current: Option<TrackedContract>,
}

impl ContractLatch {
    /// The contract kept now, or `None` when the player tracks no contract.
    #[must_use]
    pub fn current(&self) -> Option<&TrackedContract> {
        self.current.as_ref()
    }

    /// Folds the tracked contract of one frame into the kept contract.
    /// A frame without a tracked contract, or with revision 0, clears it.
    /// Returns whether what is kept changed.
    pub fn absorb(&mut self, frame: &TelemetryStreamResponse) -> bool {
        let tracked = frame
            .actor
            .as_ref()
            .and_then(|actor| actor.state.as_ref())
            .and_then(|state| state.tracked_contract.as_ref())
            .filter(|contract| contract.revision != 0);
        let Some(contract) = tracked else {
            return self.clear();
        };
        let revision = contract.revision;
        // A late frame from an older revision must not rewind a newer announcement.
        if self
            .current
            .as_ref()
            .is_some_and(|kept| revision < kept.revision)
        {
            return false;
        }
        match (&mut self.current, &contract.details) {
            (Some(kept), Some(details)) if kept.details_revision == revision => {
                if kept.details.as_deref() == Some(details) && kept.revision == revision {
                    return false;
                }
                kept.revision = revision;
                kept.details = Some(Arc::new(details.clone())); // clone: the frame is published as-is
                true
            }
            (kept, Some(details)) => {
                *kept = Some(TrackedContract {
                    revision,
                    details: Some(Arc::new(details.clone())), // clone: the frame is published as-is
                    details_revision: revision,
                });
                true
            }
            (Some(kept), None) => {
                let changed = kept.revision != revision;
                kept.revision = revision;
                changed
            }
            (kept @ None, None) => {
                *kept = Some(TrackedContract {
                    revision,
                    details: None,
                    details_revision: 0,
                });
                true
            }
        }
    }

    /// Forgets the contract; returns whether one was kept.
    pub fn clear(&mut self) -> bool {
        self.current.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sc_telemetry_proto::v1::{ActorContract, ActorFrame, ActorState};

    fn frame(contract: Option<(u32, Option<&str>)>) -> TelemetryStreamResponse {
        TelemetryStreamResponse {
            actor: Some(ActorFrame {
                state: Some(ActorState {
                    tracked_contract: contract.map(|(revision, title)| ActorContract {
                        revision,
                        details: title.map(|title| ContractDetails {
                            title: title.to_owned(),
                            ..ContractDetails::default()
                        }),
                    }),
                    ..ActorState::default()
                }),
                ..ActorFrame::default()
            }),
            ..TelemetryStreamResponse::default()
        }
    }

    fn title(latch: &ContractLatch) -> Option<&str> {
        latch
            .current()?
            .details
            .as_deref()
            .map(|details| details.title.as_str())
    }

    #[test]
    fn details_are_kept_while_only_the_revision_comes() {
        let mut latch = ContractLatch::default();
        assert!(latch.absorb(&frame(Some((3, Some("Cargo Haul"))))));
        assert!(!latch.absorb(&frame(Some((3, None)))));
        assert_eq!(title(&latch), Some("Cargo Haul"));
        assert!(!latch.current().expect("tracked").pending());
    }

    #[test]
    fn a_new_revision_keeps_the_old_details_as_pending_until_its_own_arrive() {
        let mut latch = ContractLatch::default();
        latch.absorb(&frame(Some((3, Some("Cargo Haul")))));
        assert!(latch.absorb(&frame(Some((4, None)))));
        let kept = latch.current().expect("tracked");
        assert!(kept.pending());
        assert_eq!(title(&latch), Some("Cargo Haul"));
        assert!(!latch.absorb(&frame(Some((4, None)))));
        assert!(latch.absorb(&frame(Some((4, Some("Cargo Haul II"))))));
        assert!(!latch.current().expect("tracked").pending());
        assert_eq!(title(&latch), Some("Cargo Haul II"));
    }

    #[test]
    fn a_revision_without_any_details_yet_is_pending_with_nothing_to_show() {
        let mut latch = ContractLatch::default();
        latch.absorb(&frame(Some((7, None))));
        let kept = latch.current().expect("tracked");
        assert!(kept.pending());
        assert_eq!(kept.details, None);
    }

    #[test]
    fn an_untracked_contract_or_a_frame_without_a_player_clears_it() {
        let mut latch = ContractLatch::default();
        latch.absorb(&frame(Some((3, Some("Cargo Haul")))));
        assert!(latch.absorb(&frame(None)));
        assert_eq!(latch.current(), None);
        latch.absorb(&frame(Some((3, Some("Cargo Haul")))));
        assert!(latch.absorb(&TelemetryStreamResponse::default()));
        assert_eq!(latch.current(), None);
        assert!(!latch.absorb(&TelemetryStreamResponse::default()));
    }

    #[test]
    fn details_sent_again_for_the_same_revision_change_nothing() {
        let mut latch = ContractLatch::default();
        latch.absorb(&frame(Some((3, Some("Cargo Haul")))));
        assert!(!latch.absorb(&frame(Some((3, Some("Cargo Haul"))))));
    }

    #[test]
    fn a_late_older_revision_does_not_rewind_the_latch() {
        let mut latch = ContractLatch::default();
        latch.absorb(&frame(Some((3, Some("Cargo Haul")))));
        assert!(latch.absorb(&frame(Some((4, None)))));
        assert!(
            !latch.absorb(&frame(Some((3, Some("Cargo Haul"))))),
            "details for the previous revision arrived late"
        );
        let kept = latch.current().expect("tracked");
        assert_eq!(kept.revision, 4);
        assert!(kept.pending());
        assert_eq!(title(&latch), Some("Cargo Haul"));

        assert!(!latch.absorb(&frame(Some((3, None)))));
        assert_eq!(latch.current().expect("tracked").revision, 4);
    }
}
