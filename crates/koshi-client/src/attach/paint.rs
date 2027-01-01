//! The frame reader: turning the painted update a session sends, as
//! [`ReceivedPaintedFrame`](koshi_runtime::runtime::painted_update::ReceivedPaintedFrame)
//! gives it, into the
//! [`RenderSnapshot`](koshi_renderer::snapshot::RenderSnapshot) this process
//! paints.
//!
//! [`build_render_snapshot`](crate::attach::paint::build_render_snapshot) is the inverse of
//! [`build_wire_frame`](koshi_runtime::runtime::frame::build_wire_frame) and
//! the painted update together, with the four names the answering session
//! chose filtered on the way in. The session, tab, slot, tab-bar, peer and
//! client parts already hold shared types, so they copy straight back. Each pane's
//! rows, cursor and scroll position come from the update's pane view, whose
//! rows the update already decoded.
//!
//! Image placements arrive in the painted frame without RGBA. `ImageCache`
//! keeps complete records by their connection-local content identity and
//! rebuilds the newest snapshot after all required image chunks finish.
//!
//! A painted update's placement preview
//! ([`PanePlacementPreview`](koshi_ipc::placement::PanePlacementPreview))
//! becomes the renderer's [`PlacementPreview`] once: `ImageCache` keeps the
//! built preview while updates hold the same preview, and every snapshot built
//! from them shares it. The panes the preview draws carry their content in the
//! update's own panes.
//!
//! The session name, every tab's name, every tab-bar entry's name and every
//! pane title pass through
//! [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text). This
//! process paints those four into its own terminal and puts two of them inside
//! an `OSC 0` window-title sequence. A pane's cells are not
//! filtered: they are the pane's screen, and every byte in them is already a
//! grid cell.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use koshi_core::ids::PaneId;
use koshi_core::text::sanitize_reported_text;
use koshi_ipc::frame::{
    FrameFloatingPane, FrameGraphicsProtocol, FrameHyperlink, FrameImageAction,
    FrameImageDimension, FrameImageDisplay, FrameImagePlacement, FrameImageRecordHeader,
    FrameImageTransfer, FrameLayoutArea, FramePane, FrameSixelBackground, FrameSlot, FrameTab,
    FrameTabMetadata, MAX_FRAME_IMAGE_CHUNK_BYTE_COUNT, MAX_FRAME_IMAGE_TRANSFER_BYTE_COUNT,
    MAX_FRAME_IMAGE_TRANSFER_COUNT,
};
use koshi_ipc::image_chunk::ImageChunkFrame;
use koshi_ipc::placement::{PanePlacementPreview, PanePlacementSource, PanePlacementTabSnapshot};
use koshi_layout::solver::PaneSizing;
use koshi_renderer::snapshot::{
    ClientSnapshot, FloatingPane, FloatingPaneSlot, ImagePlacementSnapshot, LayoutAreaSnapshot,
    PaneHyperlink, PaneSlot, PaneSnapshot, PeerSnapshot, PlacementPreview, PlacementSnapshot,
    PlacementSource, PlacementTabSnapshot, RenderSnapshot, ScrollbackMetadata, SelectionSpans,
    SessionSnapshot, TabMetadata, TabSnapshot,
};
use koshi_runtime::runtime::painted_update::{ReceivedPaintedFrame, ReceivedPaneView};
use koshi_terminal::graphics::{
    DecodedImage, GraphicsProtocol, ImageAction, ImageDimension, ImageDisplay, ImageRecord,
    SixelBackground,
};
use koshi_terminal::state::MAX_HYPERLINK_URI_BYTE_COUNT;
use koshi_terminal::style::HyperlinkId;

#[cfg(test)]
pub(crate) mod tests;

/// Turn one painted update read off the event stream into the snapshot the
/// renderer draws, with every image placement marked unavailable and its
/// placement preview built anew (`build_placement_preview`).
///
/// The session name, every tab's name, every tab-bar entry's name, every pane
/// title and every minimized floating pane's title are filtered by
/// [`sanitize_reported_text`]. A frame naming its session `"dev\u{7}"` reads
/// back naming it `"dev"`.
#[must_use]
pub fn build_render_snapshot(received_painted_frame: &ReceivedPaintedFrame) -> RenderSnapshot {
    let placement_preview = received_painted_frame
        .placement_preview
        .as_deref()
        .map(|placement_preview| Arc::new(build_placement_preview(placement_preview)));
    build_render_snapshot_with_images(
        received_painted_frame,
        &HashMap::new(),
        placement_preview,
        &mut HyperlinkPaneNumbers::new(),
    )
}

/// Turn one painted update into a render snapshot using image records already
/// received, with `placement_preview` as its placement preview. Pane `n` of
/// the JSON part takes pane view `n`, and `hyperlink_pane_numbers` gives the
/// pane at that position its hyperlink pane number.
fn build_render_snapshot_with_images(
    received_painted_frame: &ReceivedPaintedFrame,
    image_record_by_content_id: &HashMap<u64, Arc<ImageRecord>>,
    placement_preview: Option<Arc<PlacementPreview>>,
    hyperlink_pane_numbers: &mut HyperlinkPaneNumbers,
) -> RenderSnapshot {
    let painted_frame = &received_painted_frame.painted_frame;
    let hyperlink_pane_numbers =
        hyperlink_pane_numbers.update_hyperlink_pane_numbers(&painted_frame.pane_snapshots);
    RenderSnapshot {
        session_snapshot: SessionSnapshot {
            session_id: painted_frame.session_snapshot.session_id,
            session_name: sanitize_reported_text(&painted_frame.session_snapshot.session_name),
            active_tab_snapshot: build_tab_snapshot(
                &painted_frame.session_snapshot.active_tab_snapshot,
            ),
            tabs_metadata: painted_frame
                .session_snapshot
                .tab_snapshots
                .iter()
                .map(build_tab_metadata)
                .collect(),
            floating_pane_slots: painted_frame
                .session_snapshot
                .floating_pane_slots
                .iter()
                .map(|frame_floating_pane_slot| FloatingPaneSlot {
                    floating_pane_id: frame_floating_pane_slot.floating_pane_id,
                    pane_id: frame_floating_pane_slot.pane_id,
                    outer_rect: frame_floating_pane_slot.outer_rect,
                    is_pinned: frame_floating_pane_slot.is_pinned,
                    layout_area: build_layout_area_snapshot(&frame_floating_pane_slot.layout_area),
                })
                .collect(),
            floating_panes: painted_frame
                .session_snapshot
                .floating_panes
                .iter()
                .map(|frame_floating_pane| match frame_floating_pane {
                    FrameFloatingPane::Shown {
                        floating_pane_id,
                        pane_id,
                    } => FloatingPane::Shown {
                        floating_pane_id: *floating_pane_id,
                        pane_id: *pane_id,
                    },
                    FrameFloatingPane::Minimized {
                        floating_pane_id,
                        pane_id,
                        pane_name,
                        pane_folder,
                        pane_count,
                        is_waiting,
                    } => FloatingPane::Minimized {
                        floating_pane_id: *floating_pane_id,
                        pane_id: *pane_id,
                        pane_name: pane_name.as_deref().map(sanitize_reported_text),
                        pane_folder: pane_folder.as_deref().map(sanitize_reported_text),
                        pane_count: *pane_count,
                        is_waiting: *is_waiting,
                    },
                })
                .collect(),
            waiting_pane_count: painted_frame.session_snapshot.waiting_pane_count,
            peers: painted_frame
                .session_snapshot
                .peers
                .iter()
                .map(|frame_peer| PeerSnapshot {
                    client_id: frame_peer.client_id,
                    color_index: frame_peer.color_index,
                    label: frame_peer.label.clone(),
                    origin: frame_peer.origin,
                    typed_pane_id: frame_peer.typed_pane_id,
                    recent_input_pane_ids: frame_peer.recent_input_pane_ids.clone(),
                })
                .collect(),
        },
        pane_snapshots: painted_frame
            .pane_snapshots
            .iter()
            .zip(&received_painted_frame.pane_views)
            .zip(hyperlink_pane_numbers)
            .map(|((frame_pane, pane_view), hyperlink_pane_number)| {
                build_pane_snapshot(
                    frame_pane,
                    pane_view,
                    hyperlink_pane_number,
                    image_record_by_content_id,
                )
            })
            .collect(),
        client_snapshot: ClientSnapshot {
            client_id: painted_frame.client_snapshot.client_id,
            color_index: painted_frame.client_snapshot.color_index,
            label: painted_frame.client_snapshot.label.clone(),
            viewport_size: painted_frame.client_snapshot.viewport_size,
            active_tab_id: painted_frame.client_snapshot.active_tab_id,
            focused_pane_id: painted_frame.client_snapshot.focused_pane_id,
            active_tab_focused_pane_id: painted_frame.client_snapshot.active_tab_focused_pane_id,
            lock_mode: painted_frame.client_snapshot.lock_mode,
            last_settled_lock_command_id: painted_frame
                .client_snapshot
                .last_settled_lock_command_id,
            last_applied_floating_pane_move_command_id: painted_frame
                .client_snapshot
                .last_applied_floating_pane_move_command_id,
            last_applied_placement_command_id: painted_frame
                .client_snapshot
                .last_applied_placement_command_id,
            is_mouse_selection_enabled: painted_frame.client_snapshot.is_mouse_selection_enabled,
            typed_pane_id: painted_frame.client_snapshot.typed_pane_id,
            input_pane_moved_by_others_count: painted_frame
                .client_snapshot
                .input_pane_moved_by_others_count,
            dropped_input_request_count: painted_frame.client_snapshot.dropped_input_request_count,
            last_taken_request_id: painted_frame.client_snapshot.last_taken_request_id,
            input_refusal_count: painted_frame.client_snapshot.input_refusal_count,
        },
        placement_preview,
    }
}

/// One solved tab, as the renderer reads it. The name is filtered by
/// [`sanitize_reported_text`].
fn build_tab_snapshot(frame_tab: &FrameTab) -> TabSnapshot {
    TabSnapshot {
        tab_id: frame_tab.tab_id,
        tab_name: sanitize_reported_text(&frame_tab.tab_name),
        layout_area: build_layout_area_snapshot(&frame_tab.layout_area),
        last_pane_placement: frame_tab.last_pane_placement.clone(),
    }
}

/// One solved tree of a tab or of a floating pane, as the renderer reads it.
fn build_layout_area_snapshot(frame_layout_area: &FrameLayoutArea) -> LayoutAreaSnapshot {
    LayoutAreaSnapshot {
        solved_size: frame_layout_area.solved_size,
        pane_slots: frame_layout_area
            .pane_slots
            .iter()
            .map(build_pane_slot)
            .collect(),
        stack_headers: frame_layout_area.stack_headers.clone(),
        layout_mode: frame_layout_area.layout_mode,
        is_every_pane_suppressed: frame_layout_area.is_every_pane_suppressed,
        gap_cell_count: frame_layout_area.gap_cell_count,
    }
}

/// One placement preview as the renderer reads it: the same source pane,
/// destination tab, trees, focus histories, sizing and tab sizes, with each
/// tab built by [`build_tab_snapshot`].
fn build_placement_preview(placement_preview: &PanePlacementPreview) -> PlacementPreview {
    let placement_snapshot = match placement_preview {
        PanePlacementPreview::Available(placement_snapshot) => placement_snapshot,
        PanePlacementPreview::Unavailable {
            source_pane_id,
            destination_tab_id,
        } => {
            return PlacementPreview::Unavailable {
                source_pane_id: *source_pane_id,
                destination_tab_id: *destination_tab_id,
            };
        }
    };
    PlacementPreview::Available(Box::new(PlacementSnapshot {
        source_pane_id: placement_snapshot.source_pane_id,
        source: match &placement_snapshot.source {
            PanePlacementSource::Tiled(source_tab_snapshot) => {
                PlacementSource::Tiled(Box::new(build_placement_tab_snapshot(source_tab_snapshot)))
            }
            PanePlacementSource::Floating => PlacementSource::Floating,
        },
        destination_tab_id: placement_snapshot.destination_tab_id,
        destination_tab_snapshot: placement_snapshot
            .destination_tab_snapshot
            .as_ref()
            .map(build_placement_tab_snapshot),
        pane_sizing: PaneSizing::from(placement_snapshot.pane_sizing),
        insertion_tab_sizes: placement_snapshot.insertion_tab_sizes,
        swap_tab_sizes: placement_snapshot.swap_tab_sizes.clone(),
    }))
}

/// One tab of a placement preview, as the renderer reads it.
fn build_placement_tab_snapshot(
    placement_tab_snapshot: &PanePlacementTabSnapshot,
) -> PlacementTabSnapshot {
    PlacementTabSnapshot {
        layout_tree: placement_tab_snapshot.layout_tree.clone(),
        focus_history: placement_tab_snapshot.focus_history.clone(),
        tab_snapshot: build_tab_snapshot(&placement_tab_snapshot.tab_snapshot),
    }
}

/// The hyperlink pane numbers of one attached client connection, held beside
/// the image cache that reads the same frames.
///
/// A pane keeps its number while it stays in consecutive frames. A pane that
/// leaves the frame leaves the map, and a pane that comes back takes a new
/// number. The counter only counts up, and a cleared cache takes no number
/// back.
pub(crate) struct HyperlinkPaneNumbers {
    /// The number each pane of the newest frame holds, by pane id.
    number_by_pane_id: HashMap<PaneId, NonZeroU32>,
    /// The number the next pane takes.
    next_hyperlink_pane_number: NonZeroU32,
}

impl HyperlinkPaneNumbers {
    /// Empty numbering: no pane holds a number, and the next pane takes 1.
    pub(crate) fn new() -> Self {
        Self {
            number_by_pane_id: HashMap::new(),
            next_hyperlink_pane_number: NonZeroU32::MIN,
        }
    }

    /// Let every pane go: each pane of the next frame takes a new number, and
    /// the counter keeps counting.
    pub(crate) fn clear_pane_numbers(&mut self) {
        self.number_by_pane_id.clear();
    }

    /// Change the numbering to `pane_snapshots`' frame, and return the
    /// hyperlink pane number of every pane of that frame, in frame order. A
    /// pane of the newest frame keeps its number, a pane of no earlier frame
    /// takes the next one, and a pane of an earlier frame that is not in this
    /// one leaves the map.
    pub(crate) fn update_hyperlink_pane_numbers(
        &mut self,
        pane_snapshots: &[FramePane],
    ) -> Vec<NonZeroU32> {
        let mut latest_pane_ids: HashSet<PaneId> = HashSet::new();
        let mut hyperlink_pane_numbers = Vec::with_capacity(pane_snapshots.len());
        for frame_pane in pane_snapshots {
            let pane_id = frame_pane.pane_id;
            latest_pane_ids.insert(pane_id);
            let hyperlink_pane_number = match self.number_by_pane_id.get(&pane_id) {
                Some(hyperlink_pane_number) => *hyperlink_pane_number,
                None => {
                    let hyperlink_pane_number = self.next_hyperlink_pane_number;
                    self.number_by_pane_id
                        .insert(pane_id, hyperlink_pane_number);
                    self.next_hyperlink_pane_number = self
                        .next_hyperlink_pane_number
                        .checked_add(1)
                        .expect("an attach names fewer than four billion panes");
                    hyperlink_pane_number
                }
            };
            hyperlink_pane_numbers.push(hyperlink_pane_number);
        }
        self.number_by_pane_id
            .retain(|pane_id, _| latest_pane_ids.contains(pane_id));
        hyperlink_pane_numbers
    }
}

/// Image records retained by one attached client connection, with the newest
/// painted update and its placement preview as the renderer reads it.
///
/// Each complete record stays until an `ImageContentReleased` names it or the
/// cache is cleared. A painted update keeps no record and drops none.
pub(crate) struct ImageCache {
    /// Complete records, keyed by image content identity.
    image_record_by_content_id: HashMap<u64, Arc<ImageRecord>>,
    /// Total RGBA bytes retained in `image_record_by_content_id`.
    retained_image_byte_count: u64,
    /// The newest painted update, retained while records arrive.
    painted_frame: Option<Box<ReceivedPaintedFrame>>,
    /// The placement preview of the newest painted update, or `None` when it
    /// holds none.
    placement_preview: Option<HeldPlacementPreview>,
    /// Record identities the newest painted frame still needs.
    missing_painted_image_content_ids: HashSet<u64>,
    /// Image transfers accepted since the newest painted update.
    image_transfer_count: usize,
    /// The record whose chunks are currently arriving.
    pending_image_transfer: Option<PendingImageTransfer>,
    /// The hyperlink pane numbers of this connection.
    hyperlink_pane_numbering: HyperlinkPaneNumbers,
}

/// The placement preview of one painted update, as it arrived and as the
/// renderer reads it ([`build_placement_preview`]).
struct HeldPlacementPreview {
    /// The preview the painted update holds.
    received_placement_preview: Arc<PanePlacementPreview>,
    /// `received_placement_preview` as the renderer reads it.
    placement_preview: Arc<PlacementPreview>,
}

/// One image transfer and the bytes received for it.
struct PendingImageTransfer {
    image_transfer: FrameImageTransfer,
    rgba_bytes: Vec<u8>,
    received_byte_count: u64,
}

/// A malformed or incomplete image transfer stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImageAssemblyError {
    /// Two placements in one pane use one terminal-local identity.
    DuplicatePlacement,
    /// More image transfers followed one painted frame than the batch limit allows.
    TransferCountExceedsFrame,
    /// A chunk names a transfer that is not open.
    UnknownTransfer {
        /// The image content identity named by the chunk.
        image_content_id: u64,
    },
    /// A release names a record the cache does not hold.
    UnknownRelease {
        /// The image content identity named by the release.
        image_content_id: u64,
    },
    /// A release names a record the newest painted frame or the held
    /// placement preview shows.
    ReleasedImageInUse {
        /// The image content identity named by the release.
        image_content_id: u64,
    },
    /// Another image transfer is still open.
    TransferAlreadyOpen,
    /// A complete image record was sent again.
    TransferAlreadyComplete {
        /// The image content identity already retained by the cache.
        image_content_id: u64,
    },
    /// A transfer byte length cannot be allocated by this process.
    ByteLengthDoesNotFit,
    /// A chunk does not continue at the expected raw-byte offset.
    WrongOffset {
        /// The transfer identity.
        image_transfer_id: u64,
        /// The offset the receiver expects.
        expected_byte_offset: u64,
        /// The offset the chunk names.
        actual_byte_offset: u64,
    },
    /// A chunk exceeds the declared image byte length.
    ChunkExceedsImage,
    /// The chunk's final marker does not match its ending offset.
    FinalMarkerMismatch,
    /// A chunk is larger than the event limit.
    ChunkTooLarge,
    /// The retained and incoming image bytes exceed the connection limit.
    TransferBytesExceedFrame,
    /// A transfer's declared length does not match its pixel dimensions.
    InvalidTransferLength,
    /// A placement or its complete record cannot become valid render state.
    InvalidPlacement,
    /// The painted update's placement preview fails
    /// [`PanePlacementSnapshot::validate`](koshi_ipc::placement::PanePlacementSnapshot::validate).
    InvalidPlacementPreview,
}

impl fmt::Display for ImageAssemblyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicatePlacement => {
                formatter.write_str("image placement identity is repeated in one pane")
            }
            Self::TransferCountExceedsFrame => {
                formatter.write_str("painted frame exceeds the image-transfer batch limit")
            }
            Self::UnknownTransfer { image_content_id } => {
                write!(
                    formatter,
                    "image chunk names transfer {image_content_id}, which is not open"
                )
            }
            Self::UnknownRelease { image_content_id } => {
                write!(
                    formatter,
                    "image release names record {image_content_id}, which is not held"
                )
            }
            Self::ReleasedImageInUse { image_content_id } => {
                write!(
                    formatter,
                    "image release names record {image_content_id}, which is still shown"
                )
            }
            Self::TransferAlreadyOpen => {
                formatter.write_str("another image transfer is still open")
            }
            Self::TransferAlreadyComplete { image_content_id } => {
                write!(
                    formatter,
                    "image transfer identity {image_content_id} is already complete"
                )
            }
            Self::ByteLengthDoesNotFit => {
                formatter.write_str("image transfer byte length cannot fit this process")
            }
            Self::WrongOffset {
                image_transfer_id,
                expected_byte_offset,
                actual_byte_offset,
            } => write!(
                formatter,
                "image transfer {image_transfer_id} expects offset {expected_byte_offset}, got {actual_byte_offset}"
            ),
            Self::ChunkExceedsImage => formatter.write_str("image chunk exceeds its image"),
            Self::FinalMarkerMismatch => {
                formatter.write_str("image chunk final marker does not match its length")
            }
            Self::ChunkTooLarge => formatter.write_str("image chunk exceeds its event limit"),
            Self::TransferBytesExceedFrame => {
                formatter.write_str("image records exceed the connection byte limit")
            }
            Self::InvalidTransferLength => {
                formatter.write_str("image transfer length does not match its dimensions")
            }
            Self::InvalidPlacement => {
                formatter.write_str("image transfer cannot become a render placement")
            }
            Self::InvalidPlacementPreview => {
                formatter.write_str("placement preview does not describe valid layouts")
            }
        }
    }
}

impl std::error::Error for ImageAssemblyError {}

impl ImageCache {
    /// Build an empty image cache for one connection.
    pub(crate) fn new() -> Self {
        Self {
            image_record_by_content_id: HashMap::new(),
            retained_image_byte_count: 0,
            painted_frame: None,
            placement_preview: None,
            missing_painted_image_content_ids: HashSet::new(),
            image_transfer_count: 0,
            pending_image_transfer: None,
            hyperlink_pane_numbering: HyperlinkPaneNumbers::new(),
        }
    }

    /// Discard every connection-local image record and incomplete transfer,
    /// the newest painted update with its placement preview, and every pane's
    /// hyperlink pane number: each pane of the next frame takes a new number.
    pub(crate) fn clear_image_cache(&mut self) {
        self.image_record_by_content_id.clear();
        self.retained_image_byte_count = 0;
        self.painted_frame = None;
        self.placement_preview = None;
        self.missing_painted_image_content_ids.clear();
        self.image_transfer_count = 0;
        self.pending_image_transfer = None;
        self.hyperlink_pane_numbering.clear_pane_numbers();
    }

    /// Drop the record of each identity in `image_content_ids`.
    ///
    /// # Errors
    /// [`ImageAssemblyError::UnknownRelease`] for an identity the cache does
    /// not hold, and [`ImageAssemblyError::ReleasedImageInUse`] for one that
    /// an available placement of the newest painted frame names. The
    /// identities before it are dropped.
    pub(crate) fn release_image_contents(
        &mut self,
        image_content_ids: &[u64],
    ) -> Result<(), ImageAssemblyError> {
        let shown_image_content_ids: HashSet<u64> = self
            .list_held_image_placements()
            .filter(|image_placement| image_placement.is_available)
            .map(|image_placement| image_placement.image_content_id)
            .collect();
        for image_content_id in image_content_ids {
            if shown_image_content_ids.contains(image_content_id) {
                return Err(ImageAssemblyError::ReleasedImageInUse {
                    image_content_id: *image_content_id,
                });
            }
            let released_image_record = self
                .image_record_by_content_id
                .remove(image_content_id)
                .ok_or(ImageAssemblyError::UnknownRelease {
                    image_content_id: *image_content_id,
                })?;
            self.retained_image_byte_count = self
                .retained_image_byte_count
                .saturating_sub(compute_image_byte_count(&released_image_record));
        }
        Ok(())
    }

    /// Adopt a painted update and return its render snapshot when every
    /// required image is complete. A placement preview the update holds is
    /// built for the renderer ([`build_placement_preview`]) unless the cache
    /// already built that same preview `Arc`.
    ///
    /// # Errors
    /// [`ImageAssemblyError::DuplicatePlacement`] for two image placements of
    /// one pane with one identity, [`ImageAssemblyError::InvalidPlacement`] for
    /// an image placement no record can fill,
    /// [`ImageAssemblyError::InvalidPlacementPreview`] for an available
    /// placement preview that fails
    /// [`PanePlacementSnapshot::validate`](koshi_ipc::placement::PanePlacementSnapshot::validate),
    /// and [`ImageAssemblyError::TransferCountExceedsFrame`] or
    /// [`ImageAssemblyError::ByteLengthDoesNotFit`] when the placements cannot
    /// be counted or held.
    pub(crate) fn adopt_painted_frame(
        &mut self,
        received_painted_frame: Box<ReceivedPaintedFrame>,
    ) -> Result<Option<RenderSnapshot>, ImageAssemblyError> {
        let placement_preview = match received_painted_frame.placement_preview.as_ref() {
            Some(received_placement_preview) => {
                Some(self.build_held_placement_preview(received_placement_preview)?)
            }
            None => None,
        };
        let painted_frame = &received_painted_frame.painted_frame;
        let placement_count = painted_frame
            .pane_snapshots
            .iter()
            .try_fold(0usize, |placement_count, pane_snapshot| {
                placement_count.checked_add(pane_snapshot.image_placement_snapshots.len())
            })
            .ok_or(ImageAssemblyError::TransferCountExceedsFrame)?;
        let mut missing_image_content_ids = HashSet::new();
        let mut seen_placement_keys = HashSet::new();
        missing_image_content_ids
            .try_reserve(placement_count)
            .map_err(|_| ImageAssemblyError::ByteLengthDoesNotFit)?;
        seen_placement_keys
            .try_reserve(placement_count)
            .map_err(|_| ImageAssemblyError::ByteLengthDoesNotFit)?;
        for pane_snapshot in &painted_frame.pane_snapshots {
            for image_placement in &pane_snapshot.image_placement_snapshots {
                if !seen_placement_keys
                    .insert((pane_snapshot.pane_id, image_placement.placement_id))
                {
                    return Err(ImageAssemblyError::DuplicatePlacement);
                }
                let is_placement_valid = build_image_placement_snapshot_from_record(
                    image_placement,
                    self.image_record_by_content_id
                        .get(&image_placement.image_content_id),
                )
                .is_some();
                if !is_placement_valid {
                    return Err(ImageAssemblyError::InvalidPlacement);
                }
                if self.is_image_record_missing(image_placement) {
                    missing_image_content_ids.insert(image_placement.image_content_id);
                }
            }
        }

        self.missing_painted_image_content_ids = missing_image_content_ids;
        self.pending_image_transfer = None;
        self.image_transfer_count = 0;
        self.painted_frame = Some(received_painted_frame);
        self.placement_preview = placement_preview;
        if self.missing_painted_image_content_ids.is_empty() {
            Ok(self.build_render_snapshot())
        } else {
            Ok(None)
        }
    }

    /// The renderer's preview of `received_placement_preview`: the one the
    /// cache holds when it holds the same `Arc`, else one built anew
    /// ([`build_placement_preview`]).
    ///
    /// # Errors
    /// [`ImageAssemblyError::InvalidPlacementPreview`] for an available
    /// preview that fails
    /// [`PanePlacementSnapshot::validate`](koshi_ipc::placement::PanePlacementSnapshot::validate).
    fn build_held_placement_preview(
        &self,
        received_placement_preview: &Arc<PanePlacementPreview>,
    ) -> Result<HeldPlacementPreview, ImageAssemblyError> {
        if let Some(held_placement_preview) =
            self.placement_preview
                .as_ref()
                .filter(|held_placement_preview| {
                    Arc::ptr_eq(
                        &held_placement_preview.received_placement_preview,
                        received_placement_preview,
                    )
                })
        {
            return Ok(HeldPlacementPreview {
                received_placement_preview: Arc::clone(received_placement_preview),
                placement_preview: Arc::clone(&held_placement_preview.placement_preview),
            });
        }
        if let PanePlacementPreview::Available(placement_snapshot) =
            received_placement_preview.as_ref()
        {
            placement_snapshot
                .validate()
                .map_err(|_| ImageAssemblyError::InvalidPlacementPreview)?;
        }
        Ok(HeldPlacementPreview {
            received_placement_preview: Arc::clone(received_placement_preview),
            placement_preview: Arc::new(build_placement_preview(received_placement_preview)),
        })
    }

    /// Return the bytes of decoded pixels the cache holds: every retained
    /// record, and the RGBA bytes the open transfer reserved.
    pub(crate) fn compute_held_image_byte_count(&self) -> u64 {
        let pending_image_byte_count = self
            .pending_image_transfer
            .as_ref()
            .map_or(0, |pending_image_transfer| {
                pending_image_transfer.image_transfer.image_byte_count
            });
        self.retained_image_byte_count
            .saturating_add(pending_image_byte_count)
    }

    /// Start receiving one record. The cache keeps every record the session
    /// sends, whether or not the newest painted frame names it.
    ///
    /// # Errors
    /// [`ImageAssemblyError::TransferAlreadyOpen`] while another transfer is
    /// open, [`ImageAssemblyError::TransferAlreadyComplete`] for a held
    /// identity, [`ImageAssemblyError::TransferCountExceedsFrame`] past
    /// [`MAX_FRAME_IMAGE_TRANSFER_COUNT`] transfers since the last painted
    /// update,
    /// [`ImageAssemblyError::InvalidTransferLength`] for a byte count other
    /// than four per pixel, [`ImageAssemblyError::TransferBytesExceedFrame`]
    /// when the held records and this one pass
    /// [`MAX_FRAME_IMAGE_TRANSFER_BYTE_COUNT`], and
    /// [`ImageAssemblyError::ByteLengthDoesNotFit`] when its bytes cannot be
    /// allocated.
    pub(crate) fn start_image_transfer(
        &mut self,
        image_transfer: FrameImageTransfer,
    ) -> Result<(), ImageAssemblyError> {
        if self.pending_image_transfer.is_some() {
            return Err(ImageAssemblyError::TransferAlreadyOpen);
        }
        if self
            .image_record_by_content_id
            .contains_key(&image_transfer.image_content_id)
        {
            return Err(ImageAssemblyError::TransferAlreadyComplete {
                image_content_id: image_transfer.image_content_id,
            });
        }
        if self.image_transfer_count >= MAX_FRAME_IMAGE_TRANSFER_COUNT {
            return Err(ImageAssemblyError::TransferCountExceedsFrame);
        }
        let expected_image_byte_count = u64::from(image_transfer.image_record.pixel_width)
            .checked_mul(u64::from(image_transfer.image_record.pixel_height))
            .and_then(|pixel_count| pixel_count.checked_mul(4));
        if expected_image_byte_count != Some(image_transfer.image_byte_count)
            || image_transfer.image_byte_count == 0
        {
            return Err(ImageAssemblyError::InvalidTransferLength);
        }
        let total_image_byte_count = self
            .retained_image_byte_count
            .checked_add(image_transfer.image_byte_count)
            .ok_or(ImageAssemblyError::TransferBytesExceedFrame)?;
        if total_image_byte_count > MAX_FRAME_IMAGE_TRANSFER_BYTE_COUNT {
            return Err(ImageAssemblyError::TransferBytesExceedFrame);
        }
        let image_byte_capacity = usize::try_from(image_transfer.image_byte_count)
            .map_err(|_| ImageAssemblyError::ByteLengthDoesNotFit)?;
        let mut rgba_bytes = Vec::new();
        rgba_bytes
            .try_reserve_exact(image_byte_capacity)
            .map_err(|_| ImageAssemblyError::ByteLengthDoesNotFit)?;
        self.pending_image_transfer = Some(PendingImageTransfer {
            image_transfer,
            rgba_bytes,
            received_byte_count: 0,
        });
        self.image_transfer_count += 1;
        Ok(())
    }

    /// Take the newest painted update out of the cache, and keep every record.
    /// [`ImageCache::adopt_painted_frame`] of the update that this returns
    /// gives the same screen again. `None` when the cache holds no painted
    /// update.
    pub(crate) fn take_painted_frame(&mut self) -> Option<Box<ReceivedPaintedFrame>> {
        self.painted_frame.take()
    }

    /// Accept one chunk, and return the newest painted frame when this chunk
    /// completed the last record it lacked. The chunk's bytes are copied once,
    /// onto the end of the open transfer's RGBA bytes.
    pub(crate) fn accept_image_chunk(
        &mut self,
        image_chunk_frame: &ImageChunkFrame,
    ) -> Result<Option<RenderSnapshot>, ImageAssemblyError> {
        let image_assembly_result = self.append_image_chunk(image_chunk_frame);
        if image_assembly_result.is_err() {
            self.pending_image_transfer = None;
        }
        image_assembly_result
    }

    /// Validate and append one chunk to the open transfer.
    fn append_image_chunk(
        &mut self,
        image_chunk_frame: &ImageChunkFrame,
    ) -> Result<Option<RenderSnapshot>, ImageAssemblyError> {
        let chunk_bytes = image_chunk_frame.get_chunk_bytes();
        if chunk_bytes.is_empty() {
            return Err(ImageAssemblyError::FinalMarkerMismatch);
        }
        if chunk_bytes.len() > MAX_FRAME_IMAGE_CHUNK_BYTE_COUNT {
            return Err(ImageAssemblyError::ChunkTooLarge);
        }
        let image_transfer_id = image_chunk_frame.get_image_transfer_id();
        let byte_offset = image_chunk_frame.get_byte_offset();
        let pending_image_transfer = self
            .pending_image_transfer
            .as_mut()
            .filter(|pending_image_transfer| {
                pending_image_transfer.image_transfer.image_content_id == image_transfer_id
            })
            .ok_or(ImageAssemblyError::UnknownTransfer {
                image_content_id: image_transfer_id,
            })?;
        if byte_offset != pending_image_transfer.received_byte_count {
            return Err(ImageAssemblyError::WrongOffset {
                image_transfer_id,
                expected_byte_offset: pending_image_transfer.received_byte_count,
                actual_byte_offset: byte_offset,
            });
        }
        let chunk_byte_count =
            u64::try_from(chunk_bytes.len()).map_err(|_| ImageAssemblyError::ChunkExceedsImage)?;
        let image_byte_end = byte_offset
            .checked_add(chunk_byte_count)
            .ok_or(ImageAssemblyError::ChunkExceedsImage)?;
        if image_byte_end > pending_image_transfer.image_transfer.image_byte_count {
            return Err(ImageAssemblyError::ChunkExceedsImage);
        }
        if image_chunk_frame.is_last_chunk()
            != (image_byte_end == pending_image_transfer.image_transfer.image_byte_count)
        {
            return Err(ImageAssemblyError::FinalMarkerMismatch);
        }
        pending_image_transfer
            .rgba_bytes
            .extend_from_slice(chunk_bytes);
        pending_image_transfer.received_byte_count = image_byte_end;
        if image_byte_end != pending_image_transfer.image_transfer.image_byte_count {
            return Ok(None);
        }

        let completed_image_transfer = self
            .pending_image_transfer
            .take()
            .expect("the open transfer took the chunk above");
        let image_content_id = completed_image_transfer.image_transfer.image_content_id;
        let image_record = Arc::new(build_image_record(
            &completed_image_transfer.image_transfer.image_record,
            completed_image_transfer.rgba_bytes,
        ));
        self.validate_image_record(image_content_id, &image_record)?;
        self.retained_image_byte_count = self
            .retained_image_byte_count
            .checked_add(completed_image_transfer.image_transfer.image_byte_count)
            .ok_or(ImageAssemblyError::TransferBytesExceedFrame)?;
        self.image_record_by_content_id
            .insert(image_content_id, image_record);
        let has_completed_painted_record = self
            .missing_painted_image_content_ids
            .remove(&image_content_id);
        if !has_completed_painted_record || !self.missing_painted_image_content_ids.is_empty() {
            return Ok(None);
        }
        Ok(self.build_render_snapshot())
    }

    /// Check a complete record against every available placement of the
    /// newest painted frame that names it.
    fn validate_image_record(
        &self,
        image_content_id: u64,
        image_record: &Arc<ImageRecord>,
    ) -> Result<(), ImageAssemblyError> {
        let is_every_placement_valid = self
            .list_held_image_placements()
            .filter(|image_placement| {
                image_placement.is_available && image_placement.image_content_id == image_content_id
            })
            .all(|image_placement| {
                build_image_placement_snapshot_from_record(image_placement, Some(image_record))
                    .is_some()
            });
        if is_every_placement_valid {
            Ok(())
        } else {
            Err(ImageAssemblyError::InvalidPlacement)
        }
    }

    /// Every image placement of the newest painted frame.
    fn list_held_image_placements(&self) -> impl Iterator<Item = &FrameImagePlacement> {
        self.painted_frame
            .iter()
            .flat_map(|received_painted_frame| &received_painted_frame.painted_frame.pane_snapshots)
            .flat_map(|pane_snapshot| &pane_snapshot.image_placement_snapshots)
    }

    /// Whether `image_placement` is available and the cache holds no record of
    /// its image content.
    fn is_image_record_missing(&self, image_placement: &FrameImagePlacement) -> bool {
        image_placement.is_available
            && !self
                .image_record_by_content_id
                .contains_key(&image_placement.image_content_id)
    }

    /// Rebuild the newest painted update with each available cached record and
    /// the held placement preview, or `None` when the cache holds no painted
    /// update.
    fn build_render_snapshot(&mut self) -> Option<RenderSnapshot> {
        let received_painted_frame = self.painted_frame.as_deref()?;
        let placement_preview = self
            .placement_preview
            .as_ref()
            .map(|held_placement_preview| Arc::clone(&held_placement_preview.placement_preview));
        Some(build_render_snapshot_with_images(
            received_painted_frame,
            &self.image_record_by_content_id,
            placement_preview,
            &mut self.hyperlink_pane_numbering,
        ))
    }
}

/// The RGBA byte count of `image_record`'s pixels.
fn compute_image_byte_count(image_record: &ImageRecord) -> u64 {
    u64::try_from(image_record.image.rgba_bytes.len()).unwrap_or(u64::MAX)
}

/// One solved pane placement, as the renderer reads it.
fn build_pane_slot(frame_slot: &FrameSlot) -> PaneSlot {
    PaneSlot {
        pane_id: frame_slot.pane_id,
        outer_rect: frame_slot.outer_rect,
        content_rect: frame_slot.content_rect,
        is_visible: frame_slot.is_visible,
        is_suppressed: frame_slot.is_suppressed,
    }
}

/// One tab-bar entry, as the renderer reads it. The tab name, the pane name and
/// the pane folder are filtered by [`sanitize_reported_text`].
fn build_tab_metadata(frame_tab_metadata: &FrameTabMetadata) -> TabMetadata {
    TabMetadata {
        tab_id: frame_tab_metadata.tab_id,
        tab_name: sanitize_reported_text(&frame_tab_metadata.tab_name),
        tab_index: frame_tab_metadata.tab_index,
        is_active: frame_tab_metadata.is_active,
        has_waiting_pane: frame_tab_metadata.has_waiting_pane,
        pane_name: frame_tab_metadata
            .pane_name
            .as_deref()
            .map(sanitize_reported_text),
        pane_folder: frame_tab_metadata
            .pane_folder
            .as_deref()
            .map(sanitize_reported_text),
    }
}

/// The hyperlinks `frame_hyperlinks` carries that this client keeps, in the
/// order the frame lists them.
///
/// An entry is kept only when its id is 1 to 4096, its URI is 1 to 2083
/// bytes, and every URI byte is printable ASCII. A repeated id keeps the first
/// entry.
/// Example: an entry with the id 0, and one whose URI holds `ESC`, are both
/// dropped, and the cells that name them draw with no link.
fn build_pane_hyperlinks(frame_hyperlinks: &[FrameHyperlink]) -> Vec<PaneHyperlink> {
    let mut kept_hyperlink_ids: HashSet<HyperlinkId> = HashSet::new();
    let mut pane_hyperlinks = Vec::new();
    for frame_hyperlink in frame_hyperlinks {
        let Some(hyperlink_id) = HyperlinkId::from_number(frame_hyperlink.hyperlink_id) else {
            continue;
        };
        if !kept_hyperlink_ids.insert(hyperlink_id) {
            continue;
        }
        if frame_hyperlink.uri.is_empty()
            || frame_hyperlink.uri.len() > MAX_HYPERLINK_URI_BYTE_COUNT
        {
            continue;
        }
        if !frame_hyperlink
            .uri
            .bytes()
            .all(|uri_byte| (32..=126).contains(&uri_byte))
        {
            continue;
        }
        pane_hyperlinks.push(PaneHyperlink {
            hyperlink_id,
            link_number: frame_hyperlink.link_number,
            uri: Arc::from(frame_hyperlink.uri.as_str()),
        });
    }
    pane_hyperlinks
}

/// One pane's content, as the renderer reads it: the JSON part's
/// `frame_pane`, and the cursor, scroll position and rows of `pane_view`. A
/// pane that sent no window has no grid. The title is filtered by
/// [`sanitize_reported_text`]; the cells are not. `hyperlink_pane_number` is
/// the number this client gives the pane in its written link ids.
fn build_pane_snapshot(
    frame_pane: &FramePane,
    pane_view: &ReceivedPaneView,
    hyperlink_pane_number: NonZeroU32,
    image_record_by_content_id: &HashMap<u64, Arc<ImageRecord>>,
) -> PaneSnapshot {
    PaneSnapshot {
        pane_id: frame_pane.pane_id,
        hyperlink_pane_number: Some(hyperlink_pane_number),
        pane_name: frame_pane.pane_name.as_deref().map(sanitize_reported_text),
        pane_folder: frame_pane
            .pane_folder
            .as_deref()
            .map(sanitize_reported_text),
        cursor_snapshot: pane_view.cursor_snapshot,
        terminal_grid_view: pane_view.terminal_grid_view.clone(),
        image_placement_snapshots: frame_pane
            .image_placement_snapshots
            .iter()
            .filter_map(|frame_image_placement| {
                build_image_placement_snapshot(frame_image_placement, image_record_by_content_id)
            })
            .collect(),
        hyperlinks: build_pane_hyperlinks(&frame_pane.hyperlinks),
        is_reverse_video: frame_pane.is_reverse_video,
        mouse_tracking: frame_pane.mouse_tracking,
        is_alternate_scroll_enabled: frame_pane.is_alternate_scroll_enabled,
        is_on_alternate_screen: frame_pane.is_on_alt_screen,
        view_top_row_index: pane_view.view_top_row_index,
        selection_spans: frame_pane
            .selection_spans
            .as_ref()
            .map(|frame_selection_spans| SelectionSpans {
                row_spans: frame_selection_spans.row_spans.clone(),
            }),
        has_selection: frame_pane.has_selection,
        is_waiting: frame_pane.is_waiting,
        scrollback_metadata: ScrollbackMetadata {
            retained_line_count: pane_view.retained_line_count,
        },
        input_sequences: None,
    }
}

/// One wire image placement, with its cached record when the transfer completed.
fn build_image_placement_snapshot(
    frame_image_placement: &FrameImagePlacement,
    image_record_by_content_id: &HashMap<u64, Arc<ImageRecord>>,
) -> Option<ImagePlacementSnapshot> {
    build_image_placement_snapshot_from_record(
        frame_image_placement,
        image_record_by_content_id.get(&frame_image_placement.image_content_id),
    )
}

/// `frame_image_placement` as the renderer reads it. An available placement
/// with `cached_image_record` shows that record, with the protocol, action,
/// display and anchor of the placement's own record header when it carries
/// one. Any other placement is unavailable.
///
/// Returns `None` when the header's pixel size differs from the record's, when
/// [`ImagePlacementSnapshot::with_content_id`] or
/// [`ImagePlacementSnapshot::build_unavailable`] refuses the placement, or when
/// its cell geometry does not hold its full cell size
/// ([`ImagePlacementSnapshot::with_cell_geometry`]).
fn build_image_placement_snapshot_from_record(
    frame_image_placement: &FrameImagePlacement,
    cached_image_record: Option<&Arc<ImageRecord>>,
) -> Option<ImagePlacementSnapshot> {
    let image_placement_snapshot = if let Some(cached_image_record) =
        cached_image_record.filter(|_| frame_image_placement.is_available)
    {
        let image_record = if let Some(image_record_header) = &frame_image_placement.image_record {
            if image_record_header.pixel_width != cached_image_record.image.pixel_width
                || image_record_header.pixel_height != cached_image_record.image.pixel_height
            {
                return None;
            }
            let mut restored_image_record = cached_image_record.as_ref().clone();
            restored_image_record.protocol =
                convert_frame_graphics_protocol(image_record_header.protocol);
            restored_image_record.action =
                convert_frame_image_action(image_record_header.image_action);
            restored_image_record.display = build_image_display(&image_record_header.display);
            restored_image_record.anchor = image_record_header.anchor_cell;
            Arc::new(restored_image_record)
        } else {
            Arc::clone(cached_image_record)
        };
        ImagePlacementSnapshot::with_content_id(
            frame_image_placement.placement_id,
            frame_image_placement.image_content_id,
            image_record,
            frame_image_placement.anchor_cell,
            frame_image_placement.column_count,
            frame_image_placement.row_count,
        )?
    } else {
        ImagePlacementSnapshot::build_unavailable(
            frame_image_placement.placement_id,
            frame_image_placement.image_content_id,
            frame_image_placement.anchor_cell,
            frame_image_placement.column_count,
            frame_image_placement.row_count,
        )?
    };
    match frame_image_placement.cell_geometry {
        Some(cell_geometry) => image_placement_snapshot.with_cell_geometry(cell_geometry),
        None => Some(image_placement_snapshot),
    }
}

/// One complete image record rebuilt from transfer metadata and RGBA bytes.
fn build_image_record(
    image_record_header: &FrameImageRecordHeader,
    rgba_bytes: Vec<u8>,
) -> ImageRecord {
    ImageRecord {
        protocol: convert_frame_graphics_protocol(image_record_header.protocol),
        image: (DecodedImage {
            pixel_width: image_record_header.pixel_width,
            pixel_height: image_record_header.pixel_height,
            rgba_bytes,
        })
        .into(),
        animation: None,
        action: convert_frame_image_action(image_record_header.image_action),
        display: build_image_display(&image_record_header.display),
        anchor: image_record_header.anchor_cell,
    }
}

/// The source image protocol restored from the wire.
fn convert_frame_graphics_protocol(
    frame_graphics_protocol: FrameGraphicsProtocol,
) -> GraphicsProtocol {
    match frame_graphics_protocol {
        FrameGraphicsProtocol::Sixel => GraphicsProtocol::Sixel,
        FrameGraphicsProtocol::Kitty => GraphicsProtocol::Kitty,
        FrameGraphicsProtocol::Iterm2 => GraphicsProtocol::Iterm2,
    }
}

/// The wire image operation restored from the wire.
fn convert_frame_image_action(frame_image_action: FrameImageAction) -> ImageAction {
    match frame_image_action {
        FrameImageAction::Transmit => ImageAction::Transmit,
        FrameImageAction::Display => ImageAction::Display,
        FrameImageAction::TransmitAndDisplay => ImageAction::TransmitAndDisplay,
    }
}

/// One wire dimension restored as terminal image metadata.
fn convert_frame_image_dimension(frame_image_dimension: FrameImageDimension) -> ImageDimension {
    match frame_image_dimension {
        FrameImageDimension::Cells(dimension_amount) => ImageDimension::Cells(dimension_amount),
        FrameImageDimension::Pixels(dimension_amount) => ImageDimension::Pixels(dimension_amount),
        FrameImageDimension::Percent(dimension_amount) => ImageDimension::Percent(dimension_amount),
        FrameImageDimension::Auto => ImageDimension::Auto,
    }
}

/// One wire Sixel background rule restored as terminal image metadata.
fn convert_frame_sixel_background(frame_sixel_background: FrameSixelBackground) -> SixelBackground {
    match frame_sixel_background {
        FrameSixelBackground::Terminal => SixelBackground::Terminal,
        FrameSixelBackground::Preserve => SixelBackground::Preserve,
    }
}

/// Display metadata restored from the wire.
fn build_image_display(frame_image_display: &FrameImageDisplay) -> ImageDisplay {
    ImageDisplay {
        response_suppression_level: frame_image_display.response_suppression_level,
        requested_width: frame_image_display
            .requested_width
            .map(convert_frame_image_dimension),
        requested_height: frame_image_display
            .requested_height
            .map(convert_frame_image_dimension),
        is_aspect_ratio_preserved: frame_image_display.is_aspect_ratio_preserved,
        sixel_background: frame_image_display
            .sixel_background
            .map(convert_frame_sixel_background),
        image_id: frame_image_display.image_id,
        image_number: frame_image_display.image_number,
        placement_id: frame_image_display.placement_id,
        usage_hints: frame_image_display.usage_hints,
        is_unicode_placeholder: frame_image_display.is_unicode_placeholder,
        z_index: frame_image_display.z_index,
        relative_image_id: frame_image_display.relative_image_id,
        relative_placement_id: frame_image_display.relative_placement_id,
        relative_column_offset: frame_image_display.relative_column_offset,
        relative_row_offset: frame_image_display.relative_row_offset,
        requested_column_count: frame_image_display.requested_column_count,
        requested_row_count: frame_image_display.requested_row_count,
        source_pixel_offset_x: frame_image_display.source_pixel_offset_x,
        source_pixel_offset_y: frame_image_display.source_pixel_offset_y,
        cell_pixel_offset_x: frame_image_display.cell_pixel_offset_x,
        cell_pixel_offset_y: frame_image_display.cell_pixel_offset_y,
        should_move_cursor: frame_image_display.should_move_cursor,
    }
}
