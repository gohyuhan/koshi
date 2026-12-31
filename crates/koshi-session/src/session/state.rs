//! Session state model: the aggregate root a server process owns for each
//! running session.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::SystemTime;

use koshi_core::session_start::SessionStartRecord;
use koshi_core::{
    attention::{Attention, HeldPane},
    constant::{
        FLOATING_TITLEBAR_STRIP_ROW_COUNT, MAX_FLOATING_PANES_PER_SESSION,
        MAX_TAB_FOCUS_MRU_ENTRY_COUNT,
    },
    event::{Event, LastPanePlacement},
    geometry::{
        compute_percent_cell_count, FloatingPaneDimension, FloatingPanePosition, FloatingPaneSize,
        PixelCellSize, Rect, RequiredSize, Size,
    },
    ids::{ClientId, FloatingPaneId, LayoutAreaId, PaneId, SessionId, TabId},
    notification::{NotificationQueue, NotificationQueueOwner},
    process::PtySize,
};
use koshi_layout::{
    mode::LayoutMode,
    solver::{
        compute_border_inclusive_minimum, compute_minimum_size,
        resize_offset_conversion::{
            convert_cell_resize_offsets_to_apply_after_preferred,
            convert_resize_cell_offsets_at_rect, convert_resize_cell_offsets_to_parts_per_million,
        },
        solve_layout_with_mode, solve_layout_with_sizing, LayoutSolve, PaneSizing,
        PANE_BORDER_SIZE,
    },
    tree::LayoutNode,
};
use koshi_pane::{pane::state::PaneRecord, registry::PaneRegistry};
use serde::{Deserialize, Serialize};

use crate::{
    client::{
        compute_default_pane_area_size, compute_floating_pane_size_cap, place_floating_pane,
        Client, ClientRegistry, SmallestViewerSize,
    },
    error::{FloatingSetError, InvalidTransition, SessionConsistencyError},
    session::cascade::{hand_off_suppressed_floating_focus, hand_off_suppressed_focus},
    session::focus::{build_floating_pane_minimized_changed_events, build_pane_focused_event},
    session::lifecycle::{SessionLifecycle, SessionLifecycleEvent},
    session::tab_ops::list_landing_pane_ids,
};

/// The [`Session::last_pane_area`] of a session that no client left and whose
/// first pane set none: the pane area of an `80x24` terminal.
pub const DEFAULT_LAST_PANE_AREA: Size = compute_default_pane_area_size(Size {
    column_count: 80,
    row_count: 24,
});

/// One layout tree, the size it is solved at, and the tiled solve of the tree
/// at that size. A floating pane holds one ([`FloatingPane`]). A tab holds its
/// tree directly ([`Tab`]) and each viewing client solves that tree at its own
/// pane area.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LayoutArea {
    layout: LayoutNode,
    /// The size `layout_solve` is solved at.
    solved_size: Size,
    /// The tiled solve of `layout` over a `solved_size` rect at `(0, 0)` with
    /// the session's pane sizing ([`Session::get_pane_sizing`]). The resume
    /// file does not carry it: a layout area read from one holds the solve of
    /// no pane until [`Session::update_pane_sizing`] solves it again.
    #[serde(skip)]
    layout_solve: LayoutSolve,
}

impl LayoutArea {
    /// A layout area holding `layout_tree`, solved at `solved_size` with
    /// `pane_sizing`.
    fn from_layout_tree(
        layout_tree: LayoutNode,
        solved_size: Size,
        pane_sizing: PaneSizing,
    ) -> Self {
        let mut layout_area = Self {
            layout: layout_tree,
            solved_size,
            layout_solve: LayoutSolve::default(),
        };
        let _ = layout_area.update_layout_solve(pane_sizing);
        layout_area
    }

    /// The tiled solve of this area's tree over a `solved_size` rect at
    /// `(0, 0)` with `pane_sizing` ([`solve_layout_with_sizing`]). Changes
    /// nothing.
    fn compute_layout_solve(&self, pane_sizing: PaneSizing) -> LayoutSolve {
        solve_layout_with_sizing(
            &self.layout,
            Rect::from_size_at_origin(self.solved_size),
            pane_sizing,
        )
    }

    /// Solve this area's tree with `pane_sizing`
    /// ([`LayoutArea::compute_layout_solve`]), and hold that solve. Returns the
    /// solve the area held before.
    fn update_layout_solve(&mut self, pane_sizing: PaneSizing) -> LayoutSolve {
        let layout_solve = self.compute_layout_solve(pane_sizing);
        std::mem::replace(&mut self.layout_solve, layout_solve)
    }

    /// The solve a client draws this area with when it is not the area's own
    /// solve, at `solved_size` with `pane_sizing`: the zoom's solve
    /// ([`LayoutArea::build_zoomed_solve`]) in `Fullscreen`, else the solve of
    /// the tree with each stack showing the member
    /// [`LayoutNode::build_shown_layout_tree`] gives for `focus_history`.
    /// `None` when the client draws the area's own solve: `Tiled` with every
    /// stack showing its active member, or `Fullscreen` on a pane the tree
    /// does not hold.
    fn build_client_solve(
        &self,
        layout_mode: LayoutMode,
        focus_history: &[PaneId],
        pane_sizing: PaneSizing,
    ) -> Option<LayoutSolve> {
        match layout_mode {
            LayoutMode::Fullscreen { focused_pane_id } => {
                self.build_zoomed_solve(focused_pane_id, pane_sizing)
            }
            LayoutMode::Tiled => {
                let shown_layout_tree = self.layout.build_shown_layout_tree(focus_history)?;
                Some(solve_layout_with_sizing(
                    &shown_layout_tree,
                    Rect::from_size_at_origin(self.solved_size),
                    pane_sizing,
                ))
            }
        }
    }

    /// The solve of this area zoomed on `zoomed_pane_id` at `solved_size`
    /// with `pane_sizing`: that pane takes the whole area and every other
    /// pane zero area, and the pane is suppressed when the area is below its
    /// border-inclusive floor ([`solve_layout_with_mode`]). `None` when the
    /// tree does not hold `zoomed_pane_id`.
    fn build_zoomed_solve(
        &self,
        zoomed_pane_id: PaneId,
        pane_sizing: PaneSizing,
    ) -> Option<LayoutSolve> {
        if !self.layout.has_pane(zoomed_pane_id) {
            return None;
        }
        Some(solve_layout_with_mode(
            &self.layout,
            LayoutMode::Fullscreen {
                focused_pane_id: zoomed_pane_id,
            },
            Rect::from_size_at_origin(self.solved_size),
            pane_sizing,
        ))
    }
}

/// One tab: its name, bar position, layout tree, and the panes it focused,
/// most-recent first.
///
/// A tab holds no layout mode and no solved size. Zoom is a client property:
/// it lives on [`crate::client::Client`] as `zoomed_pane_id_by_tab_id`, and
/// two clients on this tab can hold different zoom. Each client's view comes
/// from the tab's tree, that client's pane area, zoom and focus history
/// ([`Session::compute_client_solve`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tab {
    tab_id: TabId,
    tab_name: String,
    tab_index: usize,
    /// The tab's layout tree.
    layout_tree: LayoutNode,
    /// Panes this tab has focused, most-recent first, with at most one entry
    /// per pane — re-focusing moves a pane to the front instead of adding a
    /// duplicate. Capped at [`MAX_TAB_FOCUS_MRU_ENTRY_COUNT`]. The first pane
    /// is this tab's most-recently-focused pane.
    focus_mru: Vec<PaneId>,
    /// The last committed pane placement that named this tab as its source or
    /// its destination, or `None` for a tab that no placement has named.
    /// Serialization skips it, and a restored tab holds `None`.
    #[serde(skip)]
    last_pane_placement: Option<LastPanePlacement>,
}

impl Tab {
    /// A tab holding `layout_tree`, with no focus recorded yet.
    #[must_use]
    pub fn from_layout_tree(
        tab_id: TabId,
        tab_name: String,
        tab_index: usize,
        layout_tree: LayoutNode,
    ) -> Self {
        Self {
            tab_id,
            tab_name,
            tab_index,
            layout_tree,
            focus_mru: Vec::new(),
            last_pane_placement: None,
        }
    }

    /// This tab's stable id, matching its key in [`Session::tabs`].
    #[must_use]
    pub fn get_tab_id(&self) -> TabId {
        self.tab_id
    }

    /// The name shown for this tab in the tab bar.
    #[must_use]
    pub fn get_tab_name(&self) -> &str {
        &self.tab_name
    }

    /// This tab's display position in the bar; kept a dense `0..n` across the
    /// session's tabs by the tab operations.
    #[must_use]
    pub fn get_tab_index(&self) -> usize {
        self.tab_index
    }

    /// This tab's layout tree.
    #[must_use]
    pub fn get_layout_tree(&self) -> &LayoutNode {
        &self.layout_tree
    }

    /// The last committed pane placement that named this tab, or `None` when
    /// no placement has named it.
    #[must_use]
    pub fn get_last_pane_placement(&self) -> Option<&LastPanePlacement> {
        self.last_pane_placement.as_ref()
    }

    /// Record `last_pane_placement` as the last committed pane placement that
    /// named this tab.
    pub fn set_last_pane_placement(&mut self, last_pane_placement: LastPanePlacement) {
        self.last_pane_placement = Some(last_pane_placement);
    }

    /// Set this tab's display position. Returns whether the position
    /// changed.
    fn update_tab_index(&mut self, tab_index: usize) -> bool {
        std::mem::replace(&mut self.tab_index, tab_index) != tab_index
    }

    /// The tiled solve of this tree over a `tab_size` rect at `(0, 0)` with
    /// `pane_sizing` ([`solve_layout_with_sizing`]). Changes nothing.
    fn compute_layout_solve(&self, tab_size: Size, pane_sizing: PaneSizing) -> LayoutSolve {
        solve_layout_with_sizing(
            &self.layout_tree,
            Rect::from_size_at_origin(tab_size),
            pane_sizing,
        )
    }

    /// The solve a client draws this tab with at `tab_size`: the zoom's solve
    /// in `Fullscreen` while the tree holds the zoomed pane, else the solve of
    /// the tree with each stack showing the member
    /// [`LayoutNode::build_shown_layout_tree`] gives for `focus_history`, else
    /// the tiled solve. `Fullscreen` on a pane the tree does not hold gives
    /// the tiled solve.
    fn build_client_solve(
        &self,
        layout_mode: LayoutMode,
        focus_history: &[PaneId],
        tab_size: Size,
        pane_sizing: PaneSizing,
    ) -> LayoutSolve {
        match layout_mode {
            LayoutMode::Fullscreen { focused_pane_id } => {
                if self.layout_tree.has_pane(focused_pane_id) {
                    solve_layout_with_mode(
                        &self.layout_tree,
                        LayoutMode::Fullscreen { focused_pane_id },
                        Rect::from_size_at_origin(tab_size),
                        pane_sizing,
                    )
                } else {
                    self.compute_layout_solve(tab_size, pane_sizing)
                }
            }
            LayoutMode::Tiled => match self.layout_tree.build_shown_layout_tree(focus_history) {
                Some(shown_layout_tree) => solve_layout_with_sizing(
                    &shown_layout_tree,
                    Rect::from_size_at_origin(tab_size),
                    pane_sizing,
                ),
                None => self.compute_layout_solve(tab_size, pane_sizing),
            },
        }
    }

    /// Records `pane_id` as the most-recently focused: moves it to the front,
    /// keeping one entry per pane, then cuts the history back to
    /// [`MAX_TAB_FOCUS_MRU_ENTRY_COUNT`] entries, dropping the oldest.
    ///
    /// A history restored longer than the cap — a session file this process did
    /// not write — is cut to the cap by this one call, not by one entry.
    pub fn record_focus_mru(&mut self, pane_id: PaneId) {
        self.focus_mru
            .retain(|&focused_pane_id| focused_pane_id != pane_id);
        self.focus_mru.insert(0, pane_id);
        self.focus_mru
            .truncate(usize::from(MAX_TAB_FOCUS_MRU_ENTRY_COUNT));
    }

    /// The panes this tab has focused, most-recent first.
    pub fn list_focus_mru(&self) -> &[PaneId] {
        &self.focus_mru
    }

    /// Remove `pane_id` from this tab's focus history.
    pub fn remove_focus_mru(&mut self, pane_id: PaneId) {
        self.focus_mru
            .retain(|&focused_pane_id| focused_pane_id != pane_id);
    }
}

/// One floating pane: a container that holds one layout tree of panes, the
/// size it asks for, and the size it holds.
///
/// The session owns the tree and both sizes. Each attached client holds its
/// own view of the floating pane: where it draws it, whether it minimized it,
/// and the pane it focuses inside it ([`crate::client::FloatingPaneView`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloatingPane {
    /// The floating pane's id inside its session.
    floating_pane_id: FloatingPaneId,
    /// The tree, solved over [`compute_floating_layout_size`] of
    /// `solved_size`.
    layout_area: LayoutArea,
    /// The size the floating pane asks for, per axis.
    desired_size: FloatingPaneSize,
    /// The floating pane's outer size in cells from its last size solve: the
    /// titlebar strip row above the box its tree is solved in.
    solved_size: Size,
}

impl FloatingPane {
    /// A new floating pane holding `pane_id` alone, under a new
    /// [`FloatingPaneId`]: the tree `Pane(pane_id)`, asking for `desired_size`,
    /// holding `solved_size`, and solved with `pane_sizing` over
    /// [`compute_floating_layout_size`] of `solved_size`.
    #[must_use]
    pub(crate) fn from_pane(
        pane_id: PaneId,
        desired_size: FloatingPaneSize,
        solved_size: Size,
        pane_sizing: PaneSizing,
    ) -> Self {
        Self {
            floating_pane_id: FloatingPaneId::new(),
            layout_area: LayoutArea::from_layout_tree(
                LayoutNode::Pane(pane_id),
                compute_floating_layout_size(solved_size),
                pane_sizing,
            ),
            desired_size,
            solved_size,
        }
    }

    /// This floating pane's id inside its session.
    #[must_use]
    pub fn get_floating_pane_id(&self) -> FloatingPaneId {
        self.floating_pane_id
    }

    /// The size this floating pane asks for, per axis.
    #[must_use]
    pub fn get_desired_size(&self) -> FloatingPaneSize {
        self.desired_size
    }

    /// This floating pane's outer size from its last size solve, chrome
    /// included.
    #[must_use]
    pub fn get_solved_size(&self) -> Size {
        self.solved_size
    }

    /// This floating pane's layout tree.
    #[must_use]
    pub fn get_layout_tree(&self) -> &LayoutNode {
        &self.layout_area.layout
    }

    /// The size this floating pane's tree is solved at:
    /// [`compute_floating_layout_size`] of its solved size.
    #[must_use]
    pub fn get_solved_layout_size(&self) -> Size {
        self.layout_area.solved_size
    }

    /// The tiled solve of this floating pane's tree at
    /// [`FloatingPane::get_solved_layout_size`], each stack showing its active
    /// member.
    #[must_use]
    pub fn get_layout_solve(&self) -> &LayoutSolve {
        &self.layout_area.layout_solve
    }

    /// The smallest outer size this floating pane's tree fits in with
    /// `pane_sizing`: [`compute_floating_pane_minimum_size`] of the tree's
    /// minimum ([`compute_minimum_size`]). One pane with a `20x6` pane
    /// minimum → `22x9`.
    #[must_use]
    pub fn compute_minimum_size(&self, pane_sizing: PaneSizing) -> Size {
        compute_floating_pane_minimum_size(compute_minimum_size(
            &self.layout_area.layout,
            pane_sizing,
        ))
    }

    /// Every pane of this floating pane, in layout order.
    #[must_use]
    pub fn list_pane_ids(&self) -> Vec<PaneId> {
        self.layout_area.layout.list_leaf_pane_ids()
    }

    /// Whether this floating pane's tree holds `pane_id`.
    #[must_use]
    pub fn has_pane(&self, pane_id: PaneId) -> bool {
        self.layout_area.layout.has_pane(pane_id)
    }
}

/// Whether a pane of `layout_tree` waits for a person
/// ([`PaneRecord::attention`] is `Some`) in `panes`. A pane `panes` does not
/// hold waits for nobody.
fn has_waiting_pane(panes: &PaneRegistry, layout_tree: &LayoutNode) -> bool {
    layout_tree.has_pane_matching(&|pane_id| {
        panes
            .get_pane_record_by_id(pane_id)
            .is_some_and(|pane_record| pane_record.attention.is_some())
    })
}

/// The size a floating pane's tree is solved over: `solved_size` less the
/// [`FLOATING_TITLEBAR_STRIP_ROW_COUNT`] rows of its titlebar strip. `40x12`
/// → `40x11`; `4x0` → `4x0`.
#[must_use]
pub fn compute_floating_layout_size(solved_size: Size) -> Size {
    Size {
        column_count: solved_size.column_count,
        row_count: solved_size
            .row_count
            .saturating_sub(FLOATING_TITLEBAR_STRIP_ROW_COUNT),
    }
}

/// The floating panes of one session, in the order they were created: a new
/// floating pane is appended, and a removal keeps the order of the rest.
///
/// The set holds each pane in one floating pane at most, and at most
/// [`MAX_FLOATING_PANES_PER_SESSION`] floating panes, which
/// [`Session::add_floating_pane`] adds.
/// `FloatingSet::update_floating_pane_sizes` writes each floating pane's
/// solved size. [`Session::remove_floating_pane`] removes a floating pane and
/// every client's view of it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloatingSet {
    floating_panes: Vec<FloatingPane>,
}

impl FloatingSet {
    /// Every floating pane, in the order they were created.
    #[must_use]
    pub fn list_floating_panes(&self) -> &[FloatingPane] {
        &self.floating_panes
    }

    /// Rewrite each floating pane's resize offsets from a cell count to parts
    /// per million of the cells the split distributes, at the size the pane's
    /// tree is solved at.
    fn convert_resize_cell_offsets_to_parts_per_million(&mut self, pane_sizing: PaneSizing) {
        for floating_pane in &mut self.floating_panes {
            let layout_rect = Rect::from_size_at_origin(floating_pane.get_solved_layout_size());
            convert_resize_cell_offsets_at_rect(
                &mut floating_pane.layout_area.layout,
                layout_rect,
                pane_sizing,
            );
        }
    }

    /// Every pane of every floating pane: the floating panes in the order they
    /// were created, and each one's panes in layout order.
    #[must_use]
    pub fn list_pane_ids(&self) -> Vec<PaneId> {
        self.floating_panes
            .iter()
            .flat_map(FloatingPane::list_pane_ids)
            .collect()
    }

    /// The floating pane whose tree holds `pane_id`, with its index in the
    /// order the floating panes were created: its cascade index
    /// ([`place_floating_pane`]). `None` when no floating pane holds
    /// `pane_id`. With floating panes `[a, b]`, a pane of `b` → `Some((1, b))`.
    #[must_use]
    pub fn find_floating_pane_by_pane_id(&self, pane_id: PaneId) -> Option<(usize, &FloatingPane)> {
        self.floating_panes
            .iter()
            .enumerate()
            .find(|(_, floating_pane)| floating_pane.has_pane(pane_id))
    }

    /// The floating pane `floating_pane_id`, with its cascade index, as
    /// [`FloatingSet::find_floating_pane_by_pane_id`] gives it. `None` when
    /// the set holds no `floating_pane_id`.
    #[must_use]
    pub fn find_floating_pane_by_id(
        &self,
        floating_pane_id: FloatingPaneId,
    ) -> Option<(usize, &FloatingPane)> {
        self.floating_panes
            .iter()
            .enumerate()
            .find(|(_, floating_pane)| floating_pane.floating_pane_id == floating_pane_id)
    }

    /// Whether a floating pane holds `pane_id`.
    #[must_use]
    pub fn has_pane(&self, pane_id: PaneId) -> bool {
        self.find_floating_pane_by_pane_id(pane_id).is_some()
    }

    /// Whether the set holds [`MAX_FLOATING_PANES_PER_SESSION`] floating panes
    /// or more, so [`Session::add_floating_pane`] refuses a new one.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.floating_panes.len() >= MAX_FLOATING_PANES_PER_SESSION
    }

    /// Append `floating_pane` as the newest floating pane, and return it.
    ///
    /// # Errors
    ///
    /// [`FloatingSetError::DuplicatePane`] naming the first pane of
    /// `floating_pane`, in layout order, that the set already holds, else
    /// [`FloatingSetError::TooManyPanes`] when [`FloatingSet::is_full`]. The
    /// set does not change on an error.
    pub(crate) fn add_floating_pane(
        &mut self,
        floating_pane: FloatingPane,
    ) -> Result<&FloatingPane, FloatingSetError> {
        if let Some(pane_id) = floating_pane
            .list_pane_ids()
            .into_iter()
            .find(|&pane_id| self.has_pane(pane_id))
        {
            return Err(FloatingSetError::DuplicatePane { pane_id });
        }
        if self.is_full() {
            return Err(FloatingSetError::TooManyPanes);
        }
        let floating_pane_index = self.floating_panes.len();
        self.floating_panes.push(floating_pane);
        Ok(&self.floating_panes[floating_pane_index])
    }

    /// Solve the outer size of each floating pane for which
    /// `find_floating_viewport` gives a floating viewport against that viewport
    /// with [`solve_floating_pane_size`] and the floating pane's own minimum
    /// ([`FloatingPane::compute_minimum_size`]), then solve the tree of each
    /// floating pane whose outer size changed with `pane_sizing` over
    /// [`compute_floating_layout_size`] of it. A floating pane for which it
    /// gives `None` keeps its outer size.
    ///
    /// Returns each floating pane whose solved size changed, with the solve
    /// its tree held before, in the order the floating panes were created.
    fn update_floating_pane_sizes(
        &mut self,
        find_floating_viewport: impl Fn(FloatingPaneId) -> Option<Size>,
        pane_sizing: PaneSizing,
    ) -> Vec<(FloatingPaneId, LayoutSolve)> {
        let mut previous_layout_solves = Vec::new();
        for floating_pane in &mut self.floating_panes {
            let Some(floating_viewport) = find_floating_viewport(floating_pane.floating_pane_id)
            else {
                continue;
            };
            let solved_size = solve_floating_pane_size(
                floating_pane.desired_size,
                floating_viewport,
                floating_pane.compute_minimum_size(pane_sizing),
            );
            if floating_pane.solved_size == solved_size {
                continue;
            }
            floating_pane.solved_size = solved_size;
            floating_pane.layout_area.solved_size = compute_floating_layout_size(solved_size);
            let previous_layout_solve = floating_pane.layout_area.update_layout_solve(pane_sizing);
            previous_layout_solves.push((floating_pane.floating_pane_id, previous_layout_solve));
        }
        previous_layout_solves
    }

    /// Set the desired size of the floating pane `floating_pane_id`. Its
    /// solved size changes at the next
    /// [`Session::update_floating_pane_sizes`]. Returns `false`, changing
    /// nothing, when the set holds no `floating_pane_id`.
    pub fn update_floating_pane_desired_size(
        &mut self,
        floating_pane_id: FloatingPaneId,
        desired_size: FloatingPaneSize,
    ) -> bool {
        let Some(floating_pane) = self
            .floating_panes
            .iter_mut()
            .find(|floating_pane| floating_pane.floating_pane_id == floating_pane_id)
        else {
            return false;
        };
        floating_pane.desired_size = desired_size;
        true
    }
}

/// The floating minimum of a floating pane whose tree needs
/// `layout_minimum_size` ([`compute_minimum_size`]): that size plus the
/// [`FLOATING_TITLEBAR_STRIP_ROW_COUNT`] row of the titlebar strip, each axis
/// capped at `u16::MAX`. One pane at the `2x1` default minimum needs `4x3`,
/// and its floating minimum is `4x4`; with a `20x6` pane minimum, `22x8` gives
/// `22x9`; `65536x8` gives `65535x9`.
#[must_use]
pub fn compute_floating_pane_minimum_size(layout_minimum_size: RequiredSize) -> Size {
    Size {
        column_count: u16::try_from(layout_minimum_size.column_count).unwrap_or(u16::MAX),
        row_count: u16::try_from(
            layout_minimum_size
                .row_count
                .saturating_add(u32::from(FLOATING_TITLEBAR_STRIP_ROW_COUNT)),
        )
        .unwrap_or(u16::MAX),
    }
}

/// The content size of the one pane a floating pane holds alone at outer size
/// `solved_size`: the outer size less the titlebar strip row and the pane's
/// border ([`PANE_BORDER_SIZE`]), never below `0`. `40x12` → `38x9`; `4x4` →
/// `2x1`.
#[must_use]
pub fn compute_one_pane_floating_content_size(solved_size: Size) -> Size {
    Size {
        column_count: solved_size
            .column_count
            .saturating_sub(PANE_BORDER_SIZE.column_count),
        row_count: solved_size
            .row_count
            .saturating_sub(FLOATING_TITLEBAR_STRIP_ROW_COUNT)
            .saturating_sub(PANE_BORDER_SIZE.row_count),
    }
}

/// Solve one floating pane's outer size: `desired_size` against
/// `shared_floating_viewport`, with `floating_pane_minimum_size`
/// ([`compute_floating_pane_minimum_size`]) as the smallest outer size its
/// tree fits in.
///
/// Each axis of `desired_size` resolves to cells against the same axis of
/// `shared_floating_viewport`, a percent rounding down, then is raised to
/// `floating_pane_minimum_size` and cut to the floating cap of that axis
/// ([`compute_floating_pane_size_cap`], 90% rounded down). On an axis whose
/// cap is shorter than the floating minimum, the pane takes the cap.
/// `Percent(60)` by `Percent(60)` on `80x22` → `48x13`; `Percent(100)` by
/// `Percent(100)` on `80x22` → `72x19`; `Percent(60)` by `Percent(60)` with a
/// `22x9` floating minimum on `40x9` → `24x8`.
#[must_use]
pub fn solve_floating_pane_size(
    desired_size: FloatingPaneSize,
    shared_floating_viewport: Size,
    floating_pane_minimum_size: Size,
) -> Size {
    let floating_pane_size_cap = compute_floating_pane_size_cap(shared_floating_viewport);
    Size {
        column_count: solve_floating_pane_axis(
            desired_size.width,
            shared_floating_viewport.column_count,
            floating_pane_minimum_size.column_count,
            floating_pane_size_cap.column_count,
        ),
        row_count: solve_floating_pane_axis(
            desired_size.height,
            shared_floating_viewport.row_count,
            floating_pane_minimum_size.row_count,
            floating_pane_size_cap.row_count,
        ),
    }
}

/// The cells `floating_pane_dimension` takes on an axis `axis_cell_count`
/// cells long, given a floating minimum of `minimum_cell_count` and a cap of
/// `cap_cell_count` on that axis: the cell count, or the percent of the axis
/// rounded down, raised to `minimum_cell_count`, then cut to
/// `cap_cell_count`. `Percent(60)` of `22` with a minimum of `5` and a cap of
/// `19` → `13`; `Percent(60)` of `9` with a minimum of `10` and a cap of `8` →
/// `8`.
fn solve_floating_pane_axis(
    floating_pane_dimension: FloatingPaneDimension,
    axis_cell_count: u16,
    minimum_cell_count: u16,
    cap_cell_count: u16,
) -> u16 {
    let requested_cell_count = match floating_pane_dimension {
        FloatingPaneDimension::Cells(cell_count) => cell_count.get(),
        FloatingPaneDimension::Percent(axis_percent) => {
            compute_percent_cell_count(axis_cell_count, axis_percent.get_percent())
        }
    };
    requested_cell_count
        .max(minimum_cell_count)
        .min(cap_cell_count)
}

/// What changed in one session since the last
/// [`Session::take_view_changes`]: the state that frames and placement
/// previews read. [`SessionViewChanges::default`] when nothing changed.
///
/// A split of the only pane of tab `7`, seen by client `1`, gives
/// `layout_changed_tab_ids: {7}` and `changed_client_ids: {1}`: the tree
/// changed, and the client's focus moved to the new pane.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionViewChanges {
    /// The tabs whose layout tree, solved size, or solve changed, in id
    /// order. A tab closed after its change stays listed.
    pub layout_changed_tab_ids: BTreeSet<TabId>,
    /// The clients whose own view changed, that attached, or that detached,
    /// in id order (`ClientRegistry::take_changed_client_ids`). A client that
    /// lands on another pane in a tab it does not view is one of them
    /// ([`Session::update_tab_layout`]).
    pub changed_client_ids: BTreeSet<ClientId>,
    /// The clients whose entry in every other client's peer list changed, in
    /// id order: the entry appeared or went away
    /// ([`Session::mark_client_presence_changed`]), or the pane the client's
    /// keys reach as peers see it ([`Client::get_typed_pane_id_for_peers`])
    /// changed. A frame of every other client of the session shows the
    /// change; the client's own frame does not.
    pub presence_changed_client_ids: BTreeSet<ClientId>,
    /// A tab was added, removed, or moved in the tab bar.
    pub is_tab_bar_changed: bool,
    /// A floating pane was added or removed, or a floating pane's tree or
    /// solved size changed.
    pub is_floating_set_changed: bool,
    /// The pane sizing changed ([`Session::update_pane_sizing`]).
    pub is_pane_sizing_changed: bool,
    /// A pane started or stopped waiting for a person
    /// ([`Session::set_pane_attention`]), the record of a waiting pane was
    /// removed ([`Session::remove_pane_record`]), or a tab started or stopped
    /// holding a waiting pane ([`Session::update_tab_layout`]). A frame of
    /// every client of the session shows the change.
    pub is_attention_changed: bool,
}

impl SessionViewChanges {
    /// Whether nothing changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Add `next_view_changes` to these changes: each set gains the other's
    /// members, and each flag is set when either is set. Example: tab `1`
    /// changed, then the tab bar changed, merge into tab `1` changed with the
    /// tab bar changed.
    pub fn merge_view_changes(&mut self, next_view_changes: SessionViewChanges) {
        let SessionViewChanges {
            layout_changed_tab_ids,
            changed_client_ids,
            presence_changed_client_ids,
            is_tab_bar_changed,
            is_floating_set_changed,
            is_pane_sizing_changed,
            is_attention_changed,
        } = next_view_changes;
        self.layout_changed_tab_ids.extend(layout_changed_tab_ids);
        self.changed_client_ids.extend(changed_client_ids);
        self.presence_changed_client_ids
            .extend(presence_changed_client_ids);
        self.is_tab_bar_changed |= is_tab_bar_changed;
        self.is_floating_set_changed |= is_floating_set_changed;
        self.is_pane_sizing_changed |= is_pane_sizing_changed;
        self.is_attention_changed |= is_attention_changed;
    }
}

/// One running session: the aggregate root owning the tabs, the floating
/// panes, the pane registry, and the attached-client registry.
///
/// Anything one client may see differently from another — focus, viewport,
/// input mode — lives on that client's entry in [`ClientRegistry`], never as a
/// session-global field. Two attached clients can look at different tabs and
/// panes at the same time. `should_start_locked` and `starting_tab_id` are the
/// mode and the tab the session hands the first client to attach, not a mode
/// or a focus the session holds.
#[derive(Debug, Serialize, Deserialize)]
pub struct Session {
    /// Unique id, stable for the session's whole life.
    pub session_id: SessionId,
    /// Human-facing name; attach and list address sessions by it.
    pub session_name: String,
    /// When the session was created. Supplied by the caller at the creation
    /// boundary, never read from the clock here.
    pub created_at: SystemTime,
    /// The session's tabs, keyed by id. Display order is not the map order: it
    /// lives on each tab as its display index, and reordering tabs moves no map
    /// entry. [`Session::add_tab`], [`Session::remove_tab`] and
    /// [`Session::update_tab_index`] change the tab bar and record the change
    /// ([`SessionViewChanges::is_tab_bar_changed`]).
    pub tabs: BTreeMap<TabId, Tab>,
    /// The session's floating panes, in the order they were created.
    /// Each attached client holds its own view of each one.
    pub floating_set: FloatingSet,
    /// Runtime metadata for every pane in every tab and every floating pane.
    /// Layout trees and the floating set name each pane by its id.
    pub panes: PaneRegistry,
    /// The clients currently attached.
    pub clients: ClientRegistry,
    /// True while the next client to attach must start in
    /// [`LockMode::Locked`](koshi_core::lock::LockMode::Locked). A profile
    /// carrying the `lock` marker sets it; [`Session::take_start_lock`] reads
    /// it and clears it: exactly one attach is locked. A session seeded
    /// without that marker holds `false` and locks nobody.
    pub should_start_locked: bool,
    /// The tab the first client to attach opens on, while the session holds
    /// that tab. A profile sets it to the tab it marks `focus`, or to its first
    /// tab. [`Session::take_starting_tab_id`] reads it and clears it: the client
    /// that takes it also focuses the newest pane of each tab's focus history
    /// ([`Tab::list_focus_mru`]). A session seeded without a profile holds
    /// `None`.
    pub starting_tab_id: Option<TabId>,
    /// The pane area of the last client that left while it had one, else the
    /// one the session started at. While no client is attached, a new pane is
    /// sized against it. `80x22` until the session's first pane sets it.
    pub last_pane_area: Size,
    /// The start of this session from another machine, or `None` for a
    /// session started on this machine. The resume file carries it.
    pub session_start: Option<SessionStartRecord>,
    /// The session's notification queue, owned by
    /// [`NotificationQueueOwner::Session`] naming `session_id`. Every client
    /// attached to the session shows its entries. The resume file carries it,
    /// so a process image swap keeps its epoch, revision and entries.
    pub notification_queue: NotificationQueue,

    /// The pane sizing every tab is solved with ([`Session::get_pane_sizing`]).
    /// The resume file does not carry it.
    #[serde(skip)]
    pane_sizing: PaneSizing,

    lifecycle: SessionLifecycle,

    /// The changes to tabs, the tab bar, the floating set, the pane sizing and
    /// the panes that wait for a person since the last
    /// [`Session::take_view_changes`]. The
    /// clients' changes live on [`Session::clients`]. The resume file does not
    /// carry it.
    #[serde(skip)]
    view_changes: SessionViewChanges,
}

impl Session {
    /// A session with no tabs and no panes, holding the supplied client
    /// registry. Starts in `Starting` with `should_start_locked` `false`, no
    /// `starting_tab_id`, `last_pane_area` [`DEFAULT_LAST_PANE_AREA`], and an
    /// empty notification queue in a new epoch. `created_at` is supplied by the caller at the
    /// creation boundary, never read from the clock here.
    #[must_use]
    pub fn from_identity_and_client_registry(
        session_id: SessionId,
        session_name: String,
        created_at: SystemTime,
        client_registry: ClientRegistry,
    ) -> Self {
        Self {
            session_id,
            session_name,
            created_at,
            tabs: BTreeMap::new(),
            floating_set: FloatingSet::default(),
            panes: PaneRegistry::new(),
            clients: client_registry,
            should_start_locked: false,
            starting_tab_id: None,
            last_pane_area: DEFAULT_LAST_PANE_AREA,
            session_start: None,
            notification_queue: NotificationQueue::from_owner(NotificationQueueOwner::Session(
                session_id,
            )),
            pane_sizing: PaneSizing::default(),
            lifecycle: SessionLifecycle::Starting,
            view_changes: SessionViewChanges::default(),
        }
    }

    /// Add `tab` under its own id, replacing a tab of that id, and record a
    /// tab bar change. Returns the replaced tab, else `None`.
    pub fn add_tab(&mut self, tab: Tab) -> Option<Tab> {
        self.view_changes.is_tab_bar_changed = true;
        self.tabs.insert(tab.tab_id, tab)
    }

    /// Remove the tab `tab_id` and record a tab bar change. Returns the
    /// removed tab, or `None`, changing nothing, when the session holds no
    /// `tab_id`.
    pub fn remove_tab(&mut self, tab_id: TabId) -> Option<Tab> {
        let removed_tab = self.tabs.remove(&tab_id)?;
        self.view_changes.is_tab_bar_changed = true;
        Some(removed_tab)
    }

    /// Set the display position of the tab `tab_id` to `tab_index`, and record
    /// a tab bar change when the position changed. Callers keep positions a
    /// dense `0..n` across the session's tabs. A tab id the session does not
    /// hold changes nothing.
    pub fn update_tab_index(&mut self, tab_id: TabId, tab_index: usize) {
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            self.view_changes.is_tab_bar_changed |= tab.update_tab_index(tab_index);
        }
    }

    /// Solve every floating pane's outer size against its floating viewport
    /// ([`Session::compute_floating_pane_viewport`], [`solve_floating_pane_size`])
    /// with its own minimum under [`Session::get_pane_sizing`]
    /// ([`FloatingPane::compute_minimum_size`]), and solve the tree of each
    /// floating pane whose outer size changed with that pane sizing. When a
    /// solved size changed, record a floating set change and empty every
    /// attached client's kept solve of that floating pane. Then, in every
    /// floating pane, whether or not its size changed, each client whose
    /// focused pane inside it the solve suppresses focuses a pane the solve
    /// shows, ranked against that pane's rect in the solve before a size
    /// change, else in the current solve. A client zoomed inside the floating
    /// pane keeps its focus.
    ///
    /// Returns the events of those focus moves. A client that leaves its zoom
    /// on `htop` in `[vim | htop]`, solved so narrow that `htop` is
    /// suppressed, focuses `vim` here.
    #[must_use]
    pub fn update_floating_pane_sizes(&mut self) -> Vec<Event> {
        let clients = &self.clients;
        let mut previous_layout_solve_by_floating_pane_id: HashMap<FloatingPaneId, LayoutSolve> =
            self.floating_set
                .update_floating_pane_sizes(
                    |floating_pane_id| find_floating_pane_viewport(clients, floating_pane_id),
                    self.pane_sizing,
                )
                .into_iter()
                .collect();
        if !previous_layout_solve_by_floating_pane_id.is_empty() {
            self.view_changes.is_floating_set_changed = true;
        }
        for &floating_pane_id in previous_layout_solve_by_floating_pane_id.keys() {
            self.clients
                .clear_own_floating_pane_solves(floating_pane_id);
        }
        let floating_pane_ids: Vec<FloatingPaneId> = self
            .floating_set
            .floating_panes
            .iter()
            .map(|floating_pane| floating_pane.floating_pane_id)
            .collect();
        let mut emitted_events = Vec::new();
        for floating_pane_id in floating_pane_ids {
            let previous_layout_solve =
                previous_layout_solve_by_floating_pane_id.remove(&floating_pane_id);
            emitted_events.extend(hand_off_suppressed_floating_focus(
                self,
                floating_pane_id,
                previous_layout_solve.as_ref(),
            ));
        }
        emitted_events
    }

    /// Replace the tree of the floating pane `floating_pane_id` with
    /// `layout_tree`, solve it again at the size it is solved at with
    /// [`Session::get_pane_sizing`], record a floating set change and empty
    /// every attached client's kept solve of that floating pane. Then each
    /// client whose focused pane inside the floating pane the new solve
    /// suppresses focuses a pane the solve shows. A client zoomed inside the
    /// floating pane keeps its focus.
    /// The floating pane's outer size stays as it is: the next
    /// [`Session::update_floating_pane_sizes`] solves it against the new
    /// tree's minimum.
    ///
    /// Returns the events of those focus moves. A floating pane id the
    /// session does not hold changes nothing and returns none.
    #[must_use]
    pub fn update_floating_pane_layout(
        &mut self,
        floating_pane_id: FloatingPaneId,
        layout_tree: LayoutNode,
    ) -> Vec<Event> {
        let pane_sizing = self.pane_sizing;
        let Some(floating_pane) = self
            .floating_set
            .floating_panes
            .iter_mut()
            .find(|floating_pane| floating_pane.floating_pane_id == floating_pane_id)
        else {
            return Vec::new();
        };
        floating_pane.layout_area.layout = layout_tree;
        let previous_layout_solve = floating_pane.layout_area.update_layout_solve(pane_sizing);
        self.view_changes.is_floating_set_changed = true;
        self.clients
            .clear_own_floating_pane_solves(floating_pane_id);
        hand_off_suppressed_floating_focus(self, floating_pane_id, Some(&previous_layout_solve))
    }

    /// Everything frames and placement previews read that changed since the
    /// last call: the session's own record and the clients' changes
    /// (`ClientRegistry::take_changed_client_ids`). Clears both.
    pub fn take_view_changes(&mut self) -> SessionViewChanges {
        let mut view_changes = std::mem::take(&mut self.view_changes);
        view_changes.changed_client_ids = self.clients.take_changed_client_ids();
        view_changes
    }

    /// Set what the pane `pane_id` waits for to `attention`, and return what
    /// it waited for before. A pane that starts or stops waiting records an
    /// attention change ([`SessionViewChanges::is_attention_changed`]); a new
    /// reason on a pane that keeps waiting records none. A pane the session
    /// does not hold changes nothing and returns `None`.
    ///
    /// Example: a bell on pane 3, which waited for nobody, records an attention
    /// change; a notification on pane 3 after it records none.
    pub fn set_pane_attention(
        &mut self,
        pane_id: PaneId,
        attention: Option<Attention>,
    ) -> Option<Attention> {
        let pane_record = self.panes.get_pane_record_mut_by_id(pane_id)?;
        let previous_attention = std::mem::replace(&mut pane_record.attention, attention);
        self.view_changes.is_attention_changed |=
            previous_attention.is_some() != pane_record.attention.is_some();
        previous_attention
    }

    /// Remove the record of the pane `pane_id` from the pane registry and
    /// return it. Removing the record of a pane that waits for a person records
    /// an attention change ([`SessionViewChanges::is_attention_changed`]).
    /// `None`, changing nothing, when the registry holds no `pane_id`.
    pub fn remove_pane_record(&mut self, pane_id: PaneId) -> Option<PaneRecord> {
        let pane_record = self.panes.remove_pane_record(pane_id)?;
        self.view_changes.is_attention_changed |= pane_record.attention.is_some();
        Some(pane_record)
    }

    /// Whether this attach must start in
    /// [`LockMode::Locked`](koshi_core::lock::LockMode::Locked), clearing the
    /// flag as it reads it.
    ///
    /// Reads [`should_start_locked`](Self::should_start_locked) and clears it in one step:
    /// it returns `true` at most once per session.
    pub fn take_start_lock(&mut self) -> bool {
        std::mem::take(&mut self.should_start_locked)
    }

    /// The tab the first client to attach opens on, clearing it as it reads
    /// it.
    ///
    /// Reads [`starting_tab_id`](Self::starting_tab_id) and clears it in one
    /// step: it returns `Some` at most once per session. The id it returns
    /// names a tab the session may no longer hold.
    pub fn take_starting_tab_id(&mut self) -> Option<TabId> {
        self.starting_tab_id.take()
    }

    /// The tab a client with no saved view opens on: the
    /// [`starting_tab_id`](Self::starting_tab_id) while the session holds that
    /// tab, else the tab with the lowest index. `None` for a session with no
    /// tab.
    #[must_use]
    pub fn find_starting_tab_id(&self) -> Option<TabId> {
        self.starting_tab_id
            .filter(|tab_id| self.tabs.contains_key(tab_id))
            .or_else(|| {
                self.tabs
                    .values()
                    .min_by_key(|tab| tab.tab_index)
                    .map(|tab| tab.tab_id)
            })
    }

    /// The session's current lifecycle state.
    pub fn get_lifecycle(&self) -> &SessionLifecycle {
        &self.lifecycle
    }

    /// Apply a `lifecycle_event`, advancing the session's state, or return
    /// [`InvalidTransition`] if the move is illegal from the current state.
    /// Crate-internal: callers drive the lifecycle through the typed wrappers
    /// ([`Session::attach_client`], [`Session::detach_client`],
    /// [`Session::request_session_stop`], [`Session::complete_session_stop`]) or the tab
    /// operations. Each caller
    /// decides whether a rejected event is an expected no-op to ignore (a
    /// re-attach to an already-`Running` session) or a fault to abort on (a tab
    /// created under a wound-down session).
    pub(crate) fn update_lifecycle(
        &mut self,
        lifecycle_event: SessionLifecycleEvent,
    ) -> Result<(), InvalidTransition> {
        self.lifecycle = self.lifecycle.transition(lifecycle_event)?;
        Ok(())
    }

    /// Attach `client` and mark the session live, returning the record it
    /// displaced when that id was already attached (a re-attach replaces in
    /// place), else `None`. `ClientAttached` moves a `Detaching` (no-client)
    /// session to `Running`; from `Starting`, `Running`, `Stopping` or
    /// `Stopped` it is rejected and the lifecycle stays as it was. The client
    /// is registered either way.
    ///
    /// Before it is registered, `client` takes a minimized view at the default
    /// placement of every floating pane it holds no view of
    /// ([`Client::add_floating_pane_view`]): an attach shows no floating pane.
    pub fn attach_client(&mut self, mut client: Client) -> Option<Client> {
        for floating_pane in self.floating_set.list_floating_panes() {
            client.add_floating_pane_view(floating_pane, FloatingPanePosition::Default);
        }
        let displaced_client = self.clients.attach_client(client);
        let _ = self.update_lifecycle(SessionLifecycleEvent::ClientAttached);
        displaced_client
    }

    /// Record whether the viewer of `client_id` keeps its keys in one of its
    /// local input modes ([`Client::set_viewer_local_input_mode_on`]). When the
    /// pane its keys reach as peers see it
    /// ([`Client::get_typed_pane_id_for_peers`]) changes, `client_id` joins
    /// [`SessionViewChanges::presence_changed_client_ids`]. Changes nothing for
    /// a client the session does not hold.
    ///
    /// Example: client `2` types in pane 5 and opens its floating pane tray.
    /// `set_client_viewer_local_input_mode(2, true)` makes its peer entry name
    /// no pane, and every other client's next frame shows that.
    pub fn set_client_viewer_local_input_mode(
        &mut self,
        client_id: ClientId,
        is_viewer_local_input_mode_on: bool,
    ) {
        let Some(client) = self.clients.get_client_mut_by_id(client_id) else {
            return;
        };
        let typed_pane_id_for_peers = client.get_typed_pane_id_for_peers();
        client.set_viewer_local_input_mode_on(is_viewer_local_input_mode_on);
        if client.get_typed_pane_id_for_peers() != typed_pane_id_for_peers {
            self.mark_client_presence_changed(client_id);
        }
    }

    /// Add `client_id` to [`SessionViewChanges::presence_changed_client_ids`]:
    /// the next frame of every other client of the session is due again. The
    /// client need not be attached: a client that just left marks its entry
    /// gone.
    ///
    /// Example: client `2` attaches next to client `1`. After
    /// `mark_client_presence_changed(2)`, the next frame of client `1` lists
    /// client `2`.
    pub fn mark_client_presence_changed(&mut self, client_id: ClientId) {
        self.view_changes
            .presence_changed_client_ids
            .insert(client_id);
    }

    /// Detach the client `client_id`, returning the removed record (`None` if it
    /// was not attached). When it was the *last* attached client the session
    /// drops to `Detaching` — its tabs and panes stay alive; detaching one of
    /// several clients leaves the session `Running`. The pane area of a removed
    /// client that has one becomes [`last_pane_area`](Self::last_pane_area).
    pub fn detach_client(&mut self, client_id: ClientId) -> Option<Client> {
        let detached_client = self.clients.detach_client(client_id);
        if let Some(pane_area) = detached_client.as_ref().and_then(Client::get_pane_area) {
            self.last_pane_area = pane_area;
        }
        if !self.clients.has_clients() {
            // Only a `Running` session moves to `Detaching`. `Starting`,
            // `Detaching`, `Stopping` and `Stopped` reject the event and keep
            // the state they had.
            let _ = self.update_lifecycle(SessionLifecycleEvent::LastClientDetached);
        }
        detached_client
    }

    /// The layout tree that holds `pane_id` as a leaf: a tab's
    /// ([`Session::find_tab_by_pane_id`]), else a floating pane's
    /// ([`FloatingSet::find_floating_pane_by_pane_id`]). `None` when the
    /// session holds no such pane.
    #[must_use]
    pub fn find_layout_area_id_by_pane_id(&self, pane_id: PaneId) -> Option<LayoutAreaId> {
        if let Some(tab) = self.find_tab_by_pane_id(pane_id) {
            return Some(LayoutAreaId::Tab(tab.tab_id));
        }
        let (_, floating_pane) = self.floating_set.find_floating_pane_by_pane_id(pane_id)?;
        Some(LayoutAreaId::FloatingPane(floating_pane.floating_pane_id))
    }

    /// Every pane this session holds, in pane id order, each with whether it
    /// waits for a person: its [`PaneRecord::attention`] is `Some`.
    #[must_use]
    pub fn list_held_panes(&self) -> Vec<HeldPane> {
        self.panes
            .list_pane_records()
            .map(|pane_record| HeldPane {
                pane_id: pane_record.get_pane_id(),
                is_waiting: pane_record.attention.is_some(),
            })
            .collect()
    }

    /// The tab whose layout holds `pane_id` as a leaf. `None` when no tab
    /// does: a floating pane, or a pane this session does not hold.
    #[must_use]
    pub fn find_tab_by_pane_id(&self, pane_id: PaneId) -> Option<&Tab> {
        self.tabs
            .values()
            .find(|tab| tab.layout_tree.has_pane(pane_id))
    }

    /// The pane region to size tab `tab_id` against: each viewing client's own
    /// pane area, reduced to the per-axis minimum (`column_count` and `row_count`
    /// independently), which is the largest grid that fits inside *every*
    /// viewer on *both* axes.
    ///
    /// Every attached client whose [`Client::get_active_tab_id`] is `tab_id`
    /// contributes its [`Client::get_pane_area`]; a viewer that reports
    /// [`PaneArea::Starving`](koshi_core::geometry::PaneArea::Starving)
    /// contributes nothing. A contributing viewer that can pan counts only
    /// while each contributing viewer can ([`SmallestViewerSize`]). Returns
    /// `None` when no viewer of `tab_id` contributes a size. The result does
    /// not depend on which client (if any) issued the command, nor on the order
    /// the viewers attached.
    #[must_use]
    pub fn get_tab_size(&self, tab_id: TabId) -> Option<Size> {
        self.clients
            .list_attached_clients()
            .filter(|client| client.get_active_tab_id() == tab_id)
            .filter_map(|client| Some((client.can_pan_panes(), client.get_pane_area()?)))
            .collect::<SmallestViewerSize>()
            .get_size()
    }

    /// The pane sizing every tab of this session is solved with.
    /// [`PaneSizing::default`] until [`Session::update_pane_sizing`] sets it.
    #[must_use]
    pub fn get_pane_sizing(&self) -> PaneSizing {
        self.pane_sizing
    }

    /// Rewrite the resize offsets of every tab's tree with
    /// [`convert_cell_resize_offsets_to_apply_after_preferred`], whether or not
    /// a client views the tab. A tab named in `saved_tab_size_by_tab_id` is
    /// rewritten at that size. Every other tab is rewritten from the terminal
    /// size each pane was last drawn at in `pty_size_by_pane_id`. The tabs are
    /// not solved again.
    ///
    /// A tab with a saved size, or whose carried sizes give back the rect it
    /// was drawn at, solves to the sizes it was drawn at. In every other tab,
    /// the `resize_offset_parts_per_million` of each child with a `preferred`
    /// target moves onto that child's trailing-most flexible sibling.
    pub fn convert_cell_resize_offsets_to_apply_after_preferred(
        &mut self,
        saved_tab_size_by_tab_id: &HashMap<TabId, Size>,
        pty_size_by_pane_id: &HashMap<PaneId, PtySize>,
        pane_sizing: PaneSizing,
    ) {
        for (tab_id, tab) in &mut self.tabs {
            convert_cell_resize_offsets_to_apply_after_preferred(
                &mut tab.layout_tree,
                saved_tab_size_by_tab_id.get(tab_id).copied(),
                pty_size_by_pane_id,
                pane_sizing,
            );
        }
    }

    /// Rewrite every tab's resize offsets with
    /// [`convert_resize_cell_offsets_to_parts_per_million`], from a cell count
    /// to parts per million of the cells the split distributes, whether or not
    /// a client views the tab. A tab named in `saved_tab_size_by_tab_id`
    /// converts at that size. Every other tab converts at the size measured
    /// from the terminal size each pane was last drawn at in
    /// `pty_size_by_pane_id`, or at its minimum size when nothing measures. The
    /// tabs are not solved again. Then rewrite every floating pane's tree at
    /// its solved layout size.
    pub fn convert_resize_cell_offsets_to_parts_per_million(
        &mut self,
        saved_tab_size_by_tab_id: &HashMap<TabId, Size>,
        pty_size_by_pane_id: &HashMap<PaneId, PtySize>,
        pane_sizing: PaneSizing,
    ) {
        for (tab_id, tab) in &mut self.tabs {
            convert_resize_cell_offsets_to_parts_per_million(
                &mut tab.layout_tree,
                saved_tab_size_by_tab_id.get(tab_id).copied(),
                pty_size_by_pane_id,
                pane_sizing,
            );
        }
        self.floating_set
            .convert_resize_cell_offsets_to_parts_per_million(pane_sizing);
    }

    /// Set the pane sizing to `pane_sizing`, empty every client's kept solve of
    /// every tab, and build each viewing client's solve again at that client's
    /// own pane area with `pane_sizing`. A tab whose solve changes for any
    /// viewer records a layout change
    /// ([`SessionViewChanges::layout_changed_tab_ids`]). Each client whose
    /// focused pane the new solve suppresses focuses the pane that inherits
    /// it. After the tabs, every floating pane's tree is solved again with
    /// `pane_sizing` at the size it is solved at, and each client whose
    /// focused pane inside it the new solve suppresses focuses a pane the
    /// solve shows. A client zoomed inside the floating pane keeps its focus.
    /// Then every client that cannot draw floating panes minimizes the
    /// floating panes it shows.
    ///
    /// Returns the events of those checks.
    #[must_use]
    pub fn update_pane_sizing(&mut self, pane_sizing: PaneSizing) -> Vec<Event> {
        self.view_changes.is_pane_sizing_changed |= self.pane_sizing != pane_sizing;
        let previous_solve_by_tab_id_and_client_id: HashMap<TabId, HashMap<ClientId, LayoutSolve>> =
            self.tabs
                .keys()
                .copied()
                .filter_map(|tab_id| {
                    let solves = self.capture_client_solves(tab_id);
                    (!solves.is_empty()).then_some((tab_id, solves))
                })
                .collect();
        self.pane_sizing = pane_sizing;
        let tab_ids: Vec<TabId> = self.tabs.keys().copied().collect();
        let mut emitted_events = Vec::new();
        for tab_id in tab_ids {
            self.clients.clear_own_active_tab_solves(tab_id);
            let previous_solve_by_client_id = previous_solve_by_tab_id_and_client_id
                .get(&tab_id)
                .cloned()
                .unwrap_or_default();
            for (client_id, previous_solve) in &previous_solve_by_client_id {
                let is_solve_changed = {
                    let Some(client) = self.clients.get_client_by_id(*client_id) else {
                        continue;
                    };
                    self.compute_client_solve(client, tab_id)
                        .is_some_and(|current_solve| current_solve.as_ref() != previous_solve)
                };
                if is_solve_changed {
                    self.view_changes.layout_changed_tab_ids.insert(tab_id);
                }
            }
            emitted_events.extend(hand_off_suppressed_focus(
                self,
                tab_id,
                &previous_solve_by_client_id,
            ));
        }
        let previous_floating_layout_solves: Vec<(FloatingPaneId, LayoutSolve)> = self
            .floating_set
            .floating_panes
            .iter_mut()
            .map(|floating_pane| {
                (
                    floating_pane.floating_pane_id,
                    floating_pane.layout_area.update_layout_solve(pane_sizing),
                )
            })
            .collect();
        for (floating_pane_id, previous_layout_solve) in previous_floating_layout_solves {
            self.clients
                .clear_own_floating_pane_solves(floating_pane_id);
            emitted_events.extend(hand_off_suppressed_floating_focus(
                self,
                floating_pane_id,
                Some(&previous_layout_solve),
            ));
        }
        emitted_events.extend(self.minimize_undrawable_floating_panes());
        emitted_events
    }

    /// Empty every client's kept solve of `tab_id` and run the focus and
    /// floating checks of [`Session::update_tab_layout`]: a client that
    /// switched to the tab with its focus on a suppressed pane moves.
    ///
    /// Returns the events of those checks. A tab id the session does not hold
    /// changes nothing and returns none.
    #[must_use]
    pub fn refresh_tab_layout(&mut self, tab_id: TabId) -> Vec<Event> {
        if !self.tabs.contains_key(&tab_id) {
            return Vec::new();
        }
        self.clients.clear_own_active_tab_solves(tab_id);
        let previous_solve_by_client_id = HashMap::new();
        let mut emitted_events =
            hand_off_suppressed_focus(self, tab_id, &previous_solve_by_client_id);
        emitted_events.extend(self.minimize_undrawable_floating_panes());
        emitted_events
    }

    /// Empty one client's kept solve of `tab_id` and run the focus and
    /// floating checks of [`Session::refresh_tab_layout`] against
    /// `previous_solve`, the solve that client held before its view changed.
    /// Every other client keeps its solve.
    ///
    /// Returns the events of those checks. A tab id the session does not hold
    /// changes nothing and returns none.
    #[must_use]
    pub fn refresh_tab_layout_for_client(
        &mut self,
        tab_id: TabId,
        client_id: ClientId,
        previous_solve: Option<LayoutSolve>,
    ) -> Vec<Event> {
        if !self.tabs.contains_key(&tab_id) {
            return Vec::new();
        }
        self.clients.clear_own_active_tab_solve(client_id);
        let previous_solve_by_client_id = previous_solve
            .map(|previous_solve| HashMap::from([(client_id, previous_solve)]))
            .unwrap_or_default();
        let mut emitted_events =
            hand_off_suppressed_focus(self, tab_id, &previous_solve_by_client_id);
        emitted_events.extend(self.minimize_undrawable_floating_panes());
        emitted_events
    }

    /// Replace `tab_id`'s layout tree with `layout_tree`. Then:
    /// 1. every attached client that views the tab tiled, and whose focused
    ///    pane in it the new solve suppresses, focuses the pane that
    ///    inherits the focus, ranked against that pane's rect in the client's
    ///    previous solve, as a closed pane's focus is handed on;
    /// 2. every attached client that cannot draw floating panes
    ///    ([`Session::can_client_draw_floating_panes`]) minimizes the
    ///    floating panes it shows.
    ///
    /// A tab that starts or stops holding a pane that waits for a person
    /// records an attention change ([`SessionViewChanges::is_attention_changed`]):
    /// a waiting pane that moves from tab 1 to tab 2 records one at each tab.
    ///
    /// The view of a client that views another tab changes only when the pane
    /// the client lands on in `tab_id` changes: a resize there leaves the
    /// view as it is, and closing the pane it lands on changes it.
    ///
    /// Returns the events of steps 1 and 2. A tab id the session does not hold
    /// changes nothing and returns none.
    #[must_use]
    pub fn update_tab_layout(&mut self, tab_id: TabId, layout_tree: LayoutNode) -> Vec<Event> {
        let previous_solve_by_client_id = self.capture_client_solves(tab_id);
        let Some(tab) = self.tabs.get_mut(&tab_id) else {
            return Vec::new();
        };
        let has_waiting_pane_before = has_waiting_pane(&self.panes, &tab.layout_tree);
        self.view_changes.is_attention_changed |=
            has_waiting_pane_before != has_waiting_pane(&self.panes, &layout_tree);
        let previous_layout_tree = std::mem::replace(&mut tab.layout_tree, layout_tree);
        if previous_layout_tree != tab.layout_tree {
            self.view_changes.layout_changed_tab_ids.insert(tab_id);
            for client in self.clients.list_attached_clients_mut() {
                if client.get_active_tab_id() == tab_id {
                    continue;
                }
                let focus_history = client.list_focus_history(tab_id);
                let previous_landing_pane_id =
                    list_landing_pane_ids(&previous_layout_tree, focus_history).next();
                let landing_pane_id = list_landing_pane_ids(&tab.layout_tree, focus_history).next();
                if landing_pane_id != previous_landing_pane_id {
                    client.mark_view_changed();
                }
            }
        }
        self.clients.clear_own_active_tab_solves(tab_id);
        let mut emitted_events =
            hand_off_suppressed_focus(self, tab_id, &previous_solve_by_client_id);
        emitted_events.extend(self.minimize_undrawable_floating_panes());
        emitted_events
    }

    /// The solve each attached client that views `tab_id` holds now, keyed by
    /// client id. Builds a solve that is not kept yet.
    fn capture_client_solves(&self, tab_id: TabId) -> HashMap<ClientId, LayoutSolve> {
        self.clients
            .list_attached_clients()
            .filter(|client| client.get_active_tab_id() == tab_id)
            .filter_map(|client| {
                let solve = self.compute_client_solve(client, tab_id)?.into_owned();
                Some((client.get_client_id(), solve))
            })
            .collect()
    }

    /// The solve `client` draws `tab_id` with, at the client's own pane area
    /// ([`Client::get_pane_area`]). A client that views the tab tiled sees each
    /// stack show the member holding its newest pane of that stack in its
    /// focus history ([`Client::list_focus_history`]); a stack with no pane in
    /// that history shows its active member
    /// ([`LayoutNode::build_shown_layout_tree`]). A client zoomed in the tab
    /// draws the zoom's solve, or the tiled solve when the tab does not hold
    /// the zoomed pane. A client that reports
    /// [`PaneArea::Starving`](koshi_core::geometry::PaneArea::Starving) draws a
    /// `0x0` solve with every pane suppressed. `None` when the session holds
    /// no `tab_id`.
    ///
    /// For the client's active tab, the first call after a change to the tab's
    /// tree, the client's pane area, active tab, focus history or zoom builds
    /// the client's own solve and keeps it on the client. Each call after it
    /// returns the kept solve and solves nothing. Another tab is solved on
    /// every call.
    ///
    /// The stack `[vim, htop]` with `htop` active: a tiled client whose focus
    /// history is `[vim]` sees `vim` open and `htop` on its header, and a
    /// tiled client whose history is `[htop, vim]` sees the tiled solve.
    #[must_use]
    pub fn compute_client_solve<'a>(
        &'a self,
        client: &'a Client,
        tab_id: TabId,
    ) -> Option<Cow<'a, LayoutSolve>> {
        let tab = self.tabs.get(&tab_id)?;
        if tab_id == client.get_active_tab_id() {
            let client_solve = client
                .get_own_active_tab_solve(|| Some(self.build_own_client_solve(client, tab)))?;
            Some(Cow::Borrowed(client_solve))
        } else {
            Some(Cow::Owned(self.build_own_client_solve(client, tab)))
        }
    }

    /// The solve `client` draws `tab` with at the client's own pane area
    /// ([`Tab::build_client_solve`]). A client that reports
    /// [`PaneArea::Starving`](koshi_core::geometry::PaneArea::Starving) gets a
    /// `0x0` solve.
    fn build_own_client_solve(&self, client: &Client, tab: &Tab) -> LayoutSolve {
        let tab_size = client.get_pane_area().unwrap_or(Size {
            column_count: 0,
            row_count: 0,
        });
        tab.build_client_solve(
            client.get_layout_mode(tab.tab_id),
            client.list_focus_history(tab.tab_id),
            tab_size,
            self.pane_sizing,
        )
    }

    /// The solve of the layout tree `layout_area_id` names in `layout_mode`,
    /// with each stack showing its active member. A tab is solved at
    /// `tab_size`; a floating pane at its own solved size. `Tiled` is the
    /// tree's tiled solve. `Fullscreen` on a leaf of the tree gives that pane
    /// the whole area and every other pane zero area at the tree's size, and
    /// suppresses the pane when that size is below its border-inclusive floor
    /// ([`solve_layout_with_mode`]). `Fullscreen` on a pane the tree does not
    /// hold is the tiled solve. `None` when the session holds no such tab or
    /// floating pane.
    #[must_use]
    pub fn compute_layout_mode_solve(
        &self,
        layout_area_id: LayoutAreaId,
        layout_mode: LayoutMode,
        tab_size: Size,
    ) -> Option<Cow<'_, LayoutSolve>> {
        match layout_area_id {
            LayoutAreaId::Tab(tab_id) => {
                let tab = self.tabs.get(&tab_id)?;
                let layout_solve = match layout_mode {
                    LayoutMode::Tiled => tab.compute_layout_solve(tab_size, self.pane_sizing),
                    LayoutMode::Fullscreen { .. } => {
                        tab.build_client_solve(layout_mode, &[], tab_size, self.pane_sizing)
                    }
                };
                Some(Cow::Owned(layout_solve))
            }
            LayoutAreaId::FloatingPane(floating_pane_id) => {
                let (_, floating_pane) = self
                    .floating_set
                    .find_floating_pane_by_id(floating_pane_id)?;
                let zoomed_solve = match layout_mode {
                    LayoutMode::Fullscreen { focused_pane_id } => floating_pane
                        .layout_area
                        .build_zoomed_solve(focused_pane_id, self.pane_sizing),
                    LayoutMode::Tiled => None,
                };
                Some(zoomed_solve.map_or(
                    Cow::Borrowed(&floating_pane.layout_area.layout_solve),
                    Cow::Owned,
                ))
            }
        }
    }

    /// The solve `client` draws the floating pane `floating_pane_id` with, at
    /// the size its tree is solved at ([`FloatingPane::get_solved_layout_size`]),
    /// by the rules [`Session::compute_client_solve`] applies to a tab: the
    /// zoom's solve while the client's view zooms a pane inside it, else each
    /// stack shows the member holding the client's newest pane of that stack
    /// in its focus history inside the floating pane, else the stack's active
    /// member. `None` when the session holds no `floating_pane_id` or the
    /// client holds no view of it.
    ///
    /// The client's own solve of the floating pane, from the floating pane's
    /// tree with the zoom and focus history of the client's view of it, is
    /// built on the first call after a change to that floating pane or to the
    /// client's view of it, and kept. A floating
    /// pane the client draws with its own solve gives the floating pane's
    /// solve with no copy.
    #[must_use]
    pub fn compute_client_floating_pane_solve<'a>(
        &'a self,
        client: &'a Client,
        floating_pane_id: FloatingPaneId,
    ) -> Option<&'a LayoutSolve> {
        let (_, floating_pane) = self
            .floating_set
            .find_floating_pane_by_id(floating_pane_id)?;
        let floating_pane_view = client.get_floating_pane_view(floating_pane_id)?;
        let own_floating_pane_solve = client.get_own_floating_pane_solve(floating_pane_id, || {
            floating_pane.layout_area.build_client_solve(
                floating_pane_view.get_layout_mode(),
                &floating_pane_view.focus_history,
                self.pane_sizing,
            )
        });
        Some(own_floating_pane_solve.unwrap_or(&floating_pane.layout_area.layout_solve))
    }

    /// Whether `client` can draw floating panes: it has a floating viewport
    /// ([`Client::get_floating_viewport`], a pane area of at least `5x5`), and
    /// its own view of its active tab ([`Session::compute_client_solve`])
    /// has a pane that is not suppressed. A client whose active tab the
    /// session does not hold can draw floating panes while it has a floating
    /// viewport.
    ///
    /// A `4x6` pane area → `false`. An `80x22` pane area on a tab that a
    /// client with a `4x2` pane area also views → `false`: the tab is solved
    /// at `4x2`, and every pane is suppressed.
    #[must_use]
    pub fn can_client_draw_floating_panes(&self, client: &Client) -> bool {
        if client.get_floating_viewport().is_none() {
            return false;
        }
        self.compute_client_solve(client, client.get_active_tab_id())
            .is_none_or(|client_solve| !client_solve.is_every_pane_suppressed)
    }

    /// Minimize every floating pane shown by each attached client that cannot
    /// draw floating panes ([`Session::can_client_draw_floating_panes`]), in
    /// client id order. Each such client minimizes all the floating panes it
    /// shows ([`Client::minimize_shown_floating_panes`]), and its input goes
    /// to its active tab's focused pane. No other client's view changes.
    ///
    /// Returns, per changed client, one [`Event::FloatingPaneMinimizedChanged`] with
    /// `is_minimized: true` per floating pane, oldest shown first, then the
    /// [`Event::PaneFocused`] of its input ([`build_pane_focused_event`]).
    fn minimize_undrawable_floating_panes(&mut self) -> Vec<Event> {
        let minimizing_client_ids: Vec<ClientId> = self
            .clients
            .list_attached_clients()
            .filter(|client| {
                !client.list_shown_floating_pane_ids().is_empty()
                    && !self.can_client_draw_floating_panes(client)
            })
            .map(Client::get_client_id)
            .collect();
        let mut emitted_events = Vec::new();
        for client_id in minimizing_client_ids {
            let Some(client) = self.clients.get_client_mut_by_id(client_id) else {
                continue;
            };
            let previous_focused_pane_id = client.get_active_focused_pane_id();
            let minimized_floating_pane_ids = client.minimize_shown_floating_panes();
            emitted_events.extend(build_floating_pane_minimized_changed_events(
                client_id,
                &self.floating_set,
                &minimized_floating_pane_ids,
                true,
            ));
            emitted_events.extend(build_pane_focused_event(client, previous_focused_pane_id));
        }
        emitted_events
    }

    /// The cell size of the earliest-attached client viewing `tab_id` that
    /// reported one, ties broken by the lower client id. `None` when no client
    /// viewing `tab_id` reported a cell size.
    #[must_use]
    pub fn get_tab_cell_size(&self, tab_id: TabId) -> Option<PixelCellSize> {
        find_earliest_reported_cell_size(
            self.clients
                .list_attached_clients()
                .filter(|client| client.get_active_tab_id() == tab_id),
        )
    }

    /// The pane region to size the session's floating panes against: every
    /// attached client's floating viewport, whichever tab that client views,
    /// reduced to the per-axis minimum. A client that can pan counts only
    /// while each of those clients can ([`SmallestViewerSize`]).
    ///
    /// Each attached client contributes its [`Client::get_floating_viewport`];
    /// a client that reports
    /// [`PaneArea::Starving`](koshi_core::geometry::PaneArea::Starving), or a
    /// pane area smaller than `5x5` on either axis, contributes nothing.
    /// Returns `None` when no attached client contributes a size. A `120x40`
    /// client viewing tab `db` and an `80x22` client viewing tab `web` →
    /// `80x22`; a third client with a `4x40` pane area keeps `80x22`.
    #[must_use]
    pub fn get_shared_floating_viewport(&self) -> Option<Size> {
        find_shared_floating_viewport(&self.clients)
    }

    /// The pane region to size the floating pane `floating_pane_id` against:
    /// the per-axis minimum of the floating viewports
    /// ([`Client::get_floating_viewport`]) of the attached clients that show it
    /// ([`Client::is_floating_pane_shown`]). While no client with a floating
    /// viewport shows it, every attached client counts
    /// ([`Session::get_shared_floating_viewport`]). Of those clients, one that
    /// can pan counts only while each of them can ([`SmallestViewerSize`]).
    /// `None` when no attached client has a floating viewport.
    ///
    /// A `120x40` client that shows the floating pane and an `80x22` client
    /// that holds it minimized → `120x40`. Once the `80x22` client shows it
    /// too → `80x22`. When neither shows it → `80x22`.
    #[must_use]
    pub fn compute_floating_pane_viewport(&self, floating_pane_id: FloatingPaneId) -> Option<Size> {
        find_floating_pane_viewport(&self.clients, floating_pane_id)
    }

    /// The outer size a new floating pane that holds one pane and asks for
    /// `desired_size` takes in this session: [`solve_floating_pane_size`]
    /// against the floating viewport of `showing_client_id`, the client that
    /// shows the new floating pane, else against
    /// [`Session::get_shared_floating_viewport`], else, while no client is
    /// attached, against [`last_pane_area`](Self::last_pane_area), else the
    /// floating minimum. The floating minimum
    /// is that of one pane under [`Session::get_pane_sizing`]
    /// ([`compute_floating_pane_minimum_size`]). `Percent(60)` by
    /// `Percent(60)` with an `80x22` viewport → `48x13`, also with no client
    /// attached and an `80x22` last pane area. With one attached client of
    /// `3x3` and a `2x1` pane minimum → `4x4`.
    #[must_use]
    pub fn compute_new_floating_pane_size(
        &self,
        desired_size: FloatingPaneSize,
        showing_client_id: Option<ClientId>,
    ) -> Size {
        let floating_pane_minimum_size = compute_floating_pane_minimum_size(
            compute_border_inclusive_minimum(self.pane_sizing.minimum_size),
        );
        let showing_client_floating_viewport = showing_client_id
            .and_then(|showing_client_id| self.clients.get_client_by_id(showing_client_id))
            .and_then(Client::get_floating_viewport);
        let floating_viewport = showing_client_floating_viewport
            .or_else(|| self.get_shared_floating_viewport())
            .or_else(|| (!self.clients.has_clients()).then_some(self.last_pane_area));
        match floating_viewport {
            Some(floating_viewport) => solve_floating_pane_size(
                desired_size,
                floating_viewport,
                floating_pane_minimum_size,
            ),
            None => floating_pane_minimum_size,
        }
    }

    /// The rectangle the session places the floating pane `floating_pane_id`
    /// in for `client`, counted in its pane-area cells: [`place_floating_pane`]
    /// of the client's position for the floating pane, its solved size and
    /// cascade index, on the client's floating viewport
    /// ([`Client::get_floating_viewport`]). The client's minimized state is
    /// not read. `None` when `floating_pane_id` is no floating pane of this
    /// session, the client holds no view of it, or the client has no floating
    /// viewport.
    ///
    /// A `40x12` floating pane pinned at `(20, 5)`, on a client whose floating
    /// viewport is `50x22` → `(10, 5)` `40x12`.
    #[must_use]
    pub fn find_client_floating_pane_rect(
        &self,
        client: &Client,
        floating_pane_id: FloatingPaneId,
    ) -> Option<Rect> {
        let floating_viewport = client.get_floating_viewport()?;
        let (cascade_index, floating_pane) = self
            .floating_set
            .find_floating_pane_by_id(floating_pane_id)?;
        Some(place_floating_pane(
            client.get_floating_pane_view(floating_pane_id)?.position,
            floating_pane.solved_size,
            cascade_index,
            floating_viewport,
        ))
    }

    /// The cell size the session's floating panes take: that of the
    /// earliest-attached client that reported one, whichever tab that client
    /// views, ties broken by the lower client id. `None` when no attached client
    /// reported a cell size.
    #[must_use]
    pub fn get_floating_cell_size(&self) -> Option<PixelCellSize> {
        find_earliest_reported_cell_size(self.clients.list_attached_clients())
    }

    /// Add `floating_pane` to the floating set as its newest floating pane, and
    /// a minimized view of it to every attached client
    /// ([`Client::add_floating_pane_view`]): at the position that
    /// `client_positions` pairs with the client, and at the default placement
    /// for a client it does not list.
    ///
    /// # Errors
    ///
    /// [`FloatingSetError::DuplicatePane`] when the set already holds a pane of
    /// `floating_pane`, else [`FloatingSetError::TooManyPanes`] when
    /// [`FloatingSet::is_full`]. The session does not change.
    pub fn add_floating_pane(
        &mut self,
        floating_pane: FloatingPane,
        client_positions: &[(ClientId, FloatingPanePosition)],
    ) -> Result<(), FloatingSetError> {
        let floating_pane = self.floating_set.add_floating_pane(floating_pane)?;
        self.view_changes.is_floating_set_changed = true;
        for client in self.clients.list_attached_clients_mut() {
            let position = client_positions
                .iter()
                .find(|&&(client_id, _)| client_id == client.get_client_id())
                .map_or(FloatingPanePosition::Default, |&(_, position)| position);
            client.add_floating_pane_view(floating_pane, position);
        }
        Ok(())
    }

    /// Remove the floating pane `floating_pane_id` from the floating set,
    /// keeping the order of the others, and from every attached client's
    /// floating view: its view, with the client's focus history and zoom
    /// inside it, and its shown floating pane entry. A client whose floating
    /// focus was on it focuses the newest floating pane it still shows, else no
    /// floating pane.
    /// Returns the removed floating pane, or `None`, changing nothing, when the
    /// set holds no `floating_pane_id`.
    pub fn remove_floating_pane(
        &mut self,
        floating_pane_id: FloatingPaneId,
    ) -> Option<FloatingPane> {
        let (floating_pane_index, _) = self
            .floating_set
            .find_floating_pane_by_id(floating_pane_id)?;
        let floating_pane = self.floating_set.floating_panes.remove(floating_pane_index);
        self.view_changes.is_floating_set_changed = true;
        for client in self.clients.list_attached_clients_mut() {
            client.remove_floating_pane_view(floating_pane_id);
        }
        Some(floating_pane)
    }

    /// Request shutdown: move a `Starting`, `Running` or `Detaching` session to
    /// `Stopping`. State is retained: stopping destroys no tabs, panes or
    /// clients.
    pub fn request_session_stop(&mut self) {
        // Idempotent: requesting a stop on an already-`Stopping`/`Stopped`
        // session is rejected and changes nothing.
        let _ = self.update_lifecycle(SessionLifecycleEvent::StopRequested);
    }

    /// Finish shutdown once teardown is done, moving `Stopping` to the terminal
    /// `Stopped`.
    pub fn complete_session_stop(&mut self) {
        // Only a `Stopping` session completes; any other state rejects it.
        let _ = self.update_lifecycle(SessionLifecycleEvent::StopCompleted);
    }

    /// Check every cross-store invariant and return *all* violations in one
    /// pass, or `Ok(())` when the session is internally consistent.
    ///
    /// The checks run in this order:
    ///
    /// 1. Each tab's map key, then each of its layout leaves against the pane
    ///    registry, tab by tab.
    /// 2. Each bar index that two tabs claim.
    /// 3. Each pane that two layouts hold.
    /// 4. The number of floating panes against
    ///    [`MAX_FLOATING_PANES_PER_SESSION`]; then each floating pane's tree
    ///    against an empty tree, its solved size against
    ///    [`compute_floating_layout_size`] and its stored solve against a fresh
    ///    solve, floating pane by floating pane; then each floating pane id
    ///    that two floating panes carry; then each pane of a floating pane
    ///    against the pane registry, the other floating panes and the layouts.
    /// 5. Each registry record against the layouts and the floating panes.
    /// 6. Each attached client's session id, active tab, focus, zoom,
    ///    floating views with the focus history and zoom inside each, shown
    ///    floating panes, floating focus, floating panes shown while it cannot
    ///    draw them, and a focus on a pane its tiled view suppresses.
    ///
    /// See [`SessionConsistencyError`] for the individual checks. Each check
    /// walks its subjects by id, by bar index, in the order the floating panes
    /// were created, or in shown order: one session reports the same list on
    /// every call.
    pub fn validate_session_consistency(&self) -> Result<(), Vec<SessionConsistencyError>> {
        let mut consistency_violations = vec![];
        // Pane id -> the tabs whose layout holds it as a leaf, in pane id
        // order. Built once here, then read to check the leaf/registry
        // relationship in both directions.
        let mut tab_ids_by_pane_id: BTreeMap<PaneId, Vec<TabId>> = BTreeMap::new();
        // Bar position -> how many tabs claim it.
        let mut tab_count_by_index: BTreeMap<usize, usize> = BTreeMap::new();

        for (tab_id, tab) in self.tabs.iter() {
            // Every tab is keyed under its own id.
            if *tab_id != tab.tab_id {
                consistency_violations.push(SessionConsistencyError::TabKeyMismatch {
                    stored_tab_id: *tab_id,
                    reported_tab_id: tab.tab_id,
                });
            }

            *tab_count_by_index.entry(tab.tab_index).or_insert(0) += 1;

            for pane_id in tab.layout_tree.list_leaf_pane_ids() {
                tab_ids_by_pane_id
                    .entry(pane_id)
                    .or_default()
                    .push(tab.tab_id);

                if self.panes.get_pane_record_by_id(pane_id).is_none() {
                    consistency_violations.push(SessionConsistencyError::PaneNotInRegistry {
                        tab_id: tab.tab_id,
                        pane_id,
                    });
                }
            }
        }

        // No two tabs may claim the same bar position.
        for (tab_index, tab_count) in &tab_count_by_index {
            if *tab_count > 1 {
                consistency_violations.push(SessionConsistencyError::DuplicateTabIndex {
                    tab_index: *tab_index,
                });
            }
        }

        // A pane is a layout leaf at most once across all tabs.
        for (pane_id, tab_ids) in &tab_ids_by_pane_id {
            if tab_ids.len() > 1 {
                consistency_violations.push(SessionConsistencyError::PaneInMultipleLayouts {
                    pane_id: *pane_id,
                    tab_ids: tab_ids.clone(),
                });
            }
        }

        // The floating set holds at most `MAX_FLOATING_PANES_PER_SESSION`
        // floating panes.
        let floating_pane_count = self.floating_set.list_floating_panes().len();
        if floating_pane_count > MAX_FLOATING_PANES_PER_SESSION {
            consistency_violations.push(SessionConsistencyError::TooManyFloatingPanes {
                floating_pane_count,
            });
        }

        // Floating pane id -> how many floating panes carry it.
        let mut floating_pane_count_by_id: BTreeMap<FloatingPaneId, usize> = BTreeMap::new();
        // Pane id -> the floating panes whose tree holds it as a leaf, one entry
        // per leaf.
        let mut floating_pane_ids_by_pane_id: BTreeMap<PaneId, Vec<FloatingPaneId>> =
            BTreeMap::new();
        for floating_pane in self.floating_set.list_floating_panes() {
            let floating_pane_id = floating_pane.floating_pane_id;
            *floating_pane_count_by_id
                .entry(floating_pane_id)
                .or_insert(0) += 1;
            let pane_ids = floating_pane.list_pane_ids();
            if pane_ids.is_empty() {
                consistency_violations
                    .push(SessionConsistencyError::EmptyFloatingPane { floating_pane_id });
            }
            for pane_id in pane_ids {
                floating_pane_ids_by_pane_id
                    .entry(pane_id)
                    .or_default()
                    .push(floating_pane_id);
            }
            let floating_layout_size = compute_floating_layout_size(floating_pane.solved_size);
            if floating_pane.layout_area.solved_size != floating_layout_size {
                consistency_violations.push(SessionConsistencyError::FloatingPaneSolveSizeStale {
                    floating_pane_id,
                    solved_layout_size: floating_pane.layout_area.solved_size,
                    floating_layout_size,
                });
            }
            if floating_pane
                .layout_area
                .compute_layout_solve(self.pane_sizing)
                != floating_pane.layout_area.layout_solve
            {
                consistency_violations
                    .push(SessionConsistencyError::FloatingPaneSolveStale { floating_pane_id });
            }
        }

        // No two floating panes carry the same id.
        for (&floating_pane_id, &id_count) in &floating_pane_count_by_id {
            if id_count > 1 {
                consistency_violations
                    .push(SessionConsistencyError::DuplicateFloatingPaneId { floating_pane_id });
            }
        }

        // A pane of a floating pane is a registry pane, a leaf of one floating
        // pane's tree once, and a leaf of no tab's layout.
        for (&pane_id, floating_pane_ids) in &floating_pane_ids_by_pane_id {
            if self.panes.get_pane_record_by_id(pane_id).is_none() {
                consistency_violations
                    .push(SessionConsistencyError::FloatingPaneNotInRegistry { pane_id });
            }
            if floating_pane_ids.len() > 1 {
                consistency_violations.push(SessionConsistencyError::PaneInMultipleFloatingPanes {
                    pane_id,
                    floating_pane_ids: floating_pane_ids.clone(),
                });
            }
            if let Some(tab_ids) = tab_ids_by_pane_id.get(&pane_id) {
                consistency_violations.push(SessionConsistencyError::FloatingPaneInLayout {
                    pane_id,
                    tab_ids: tab_ids.clone(),
                });
            }
        }

        // Every record is a leaf of a tab's layout or of a floating pane's tree.
        for pane_record in self.panes.list_pane_records() {
            let pane_id = pane_record.get_pane_id();
            if !tab_ids_by_pane_id.contains_key(&pane_id)
                && !floating_pane_ids_by_pane_id.contains_key(&pane_id)
            {
                consistency_violations
                    .push(SessionConsistencyError::OrphanedPaneRecord { pane_id });
            }
        }

        for client in self.clients.list_attached_clients() {
            // A client in this registry must belong to this session.
            if client.get_session_id() != self.session_id {
                consistency_violations.push(SessionConsistencyError::ClientSessionMismatch {
                    client_id: client.get_client_id(),
                    found_session_id: client.get_session_id(),
                });
            }

            // The tab a client is currently showing must exist. Checked only
            // while the session still holds tabs: a session emptied by its last
            // tab closing leaves every client's `active_tab_id` naming that closed
            // tab until the transport disconnects them.
            if !self.tabs.is_empty() && !self.tabs.contains_key(&client.get_active_tab_id()) {
                consistency_violations.push(SessionConsistencyError::ActiveTabMissing {
                    client_id: client.get_client_id(),
                    tab_id: client.get_active_tab_id(),
                });
            }

            // Each pane of a focus history must be a real pane that is a leaf
            // of the tab it was focused in.
            for (&tab_id, focus_history) in client
                .list_focus_histories()
                .iter()
                .collect::<BTreeMap<_, _>>()
            {
                let tab = self.tabs.get(&tab_id);
                for &history_pane_id in focus_history {
                    if self.panes.get_pane_record_by_id(history_pane_id).is_none() {
                        consistency_violations.push(
                            SessionConsistencyError::FocusPaneNotInRegistry {
                                client_id: client.get_client_id(),
                                tab_id,
                                pane_id: history_pane_id,
                            },
                        );
                    }
                    if tab.is_some_and(|tab| !tab.layout_tree.has_pane(history_pane_id)) {
                        consistency_violations.push(SessionConsistencyError::FocusTargetMissing {
                            client_id: client.get_client_id(),
                            tab_id,
                            pane_id: history_pane_id,
                        });
                    }
                }
                if tab.is_none() {
                    consistency_violations.push(SessionConsistencyError::FocusTabMissing {
                        client_id: client.get_client_id(),
                        tab_id,
                    });
                }
            }

            // The pane a client is zoomed on must have a registry record and be
            // a leaf of the tab it is zoomed in. Removing a pane drops every
            // zoom on it.
            for (&tab_id, &zoomed_pane_id) in client
                .list_zoomed_pane_ids()
                .iter()
                .collect::<BTreeMap<_, _>>()
            {
                let is_live_leaf = self.panes.get_pane_record_by_id(zoomed_pane_id).is_some()
                    && self
                        .tabs
                        .get(&tab_id)
                        .is_some_and(|tab| tab.layout_tree.has_pane(zoomed_pane_id));
                if !is_live_leaf {
                    consistency_violations.push(SessionConsistencyError::ZoomTargetMissing {
                        client_id: client.get_client_id(),
                        tab_id,
                        pane_id: zoomed_pane_id,
                    });
                }
            }

            // The client holds a floating view of each floating pane and of
            // nothing else. A view says minimized exactly when the shown
            // floating panes do not list its floating pane, and its focus
            // history and zoom name panes of that floating pane's tree.
            for viewed_floating_pane_id in client
                .list_floating_pane_views()
                .into_keys()
                .collect::<BTreeSet<_>>()
            {
                if !floating_pane_count_by_id.contains_key(&viewed_floating_pane_id) {
                    consistency_violations.push(
                        SessionConsistencyError::FloatingViewTargetMissing {
                            client_id: client.get_client_id(),
                            floating_pane_id: viewed_floating_pane_id,
                        },
                    );
                }
            }
            for floating_pane in self.floating_set.list_floating_panes() {
                let floating_pane_id = floating_pane.floating_pane_id;
                let Some(floating_pane_view) = client.get_floating_pane_view(floating_pane_id)
                else {
                    consistency_violations.push(SessionConsistencyError::FloatingViewMissing {
                        client_id: client.get_client_id(),
                        floating_pane_id,
                    });
                    continue;
                };
                let is_listed_shown = client
                    .list_shown_floating_pane_ids()
                    .contains(&floating_pane_id);
                if floating_pane_view.is_minimized == is_listed_shown {
                    consistency_violations.push(
                        SessionConsistencyError::FloatingPaneShownStateMismatch {
                            client_id: client.get_client_id(),
                            floating_pane_id,
                            is_minimized: floating_pane_view.is_minimized,
                        },
                    );
                }
                if floating_pane_view.focus_history.is_empty() {
                    consistency_violations.push(
                        SessionConsistencyError::FloatingFocusHistoryEmpty {
                            client_id: client.get_client_id(),
                            floating_pane_id,
                        },
                    );
                }
                for &history_pane_id in &floating_pane_view.focus_history {
                    if !floating_pane.has_pane(history_pane_id) {
                        consistency_violations.push(
                            SessionConsistencyError::FloatingFocusTargetMissing {
                                client_id: client.get_client_id(),
                                floating_pane_id,
                                pane_id: history_pane_id,
                            },
                        );
                    }
                }
                if let Some(zoomed_pane_id) = floating_pane_view.zoomed_pane_id {
                    if !floating_pane.has_pane(zoomed_pane_id) {
                        consistency_violations.push(
                            SessionConsistencyError::FloatingZoomTargetMissing {
                                client_id: client.get_client_id(),
                                floating_pane_id,
                                pane_id: zoomed_pane_id,
                            },
                        );
                    }
                }
            }

            // Each shown floating pane is a floating pane of the set, listed
            // once.
            let mut shown_floating_pane_ids: BTreeSet<FloatingPaneId> = BTreeSet::new();
            for &shown_floating_pane_id in client.list_shown_floating_pane_ids() {
                if !floating_pane_count_by_id.contains_key(&shown_floating_pane_id) {
                    consistency_violations.push(
                        SessionConsistencyError::ShownFloatingPaneMissing {
                            client_id: client.get_client_id(),
                            floating_pane_id: shown_floating_pane_id,
                        },
                    );
                }
                if !shown_floating_pane_ids.insert(shown_floating_pane_id) {
                    consistency_violations.push(
                        SessionConsistencyError::DuplicateShownFloatingPane {
                            client_id: client.get_client_id(),
                            floating_pane_id: shown_floating_pane_id,
                        },
                    );
                }
            }

            // The floating focus is the newest shown floating pane, and no
            // focus means none is shown.
            let newest_shown_floating_pane_id =
                client.list_shown_floating_pane_ids().last().copied();
            if client.get_focused_floating_pane_id() != newest_shown_floating_pane_id {
                consistency_violations.push(SessionConsistencyError::FloatingFocusNotNewestShown {
                    client_id: client.get_client_id(),
                    focused_floating_pane_id: client.get_focused_floating_pane_id(),
                    newest_shown_floating_pane_id,
                });
            }

            // A client that cannot draw floating panes shows none.
            if !self.can_client_draw_floating_panes(client) {
                for &shown_floating_pane_id in client.list_shown_floating_pane_ids() {
                    consistency_violations.push(
                        SessionConsistencyError::UndrawableFloatingPaneShown {
                            client_id: client.get_client_id(),
                            floating_pane_id: shown_floating_pane_id,
                        },
                    );
                }
            }

            // A client that views its active tab tiled focuses no pane that
            // the client's own solve suppresses, while any pane of the tab is
            // drawn.
            let active_tab_id = client.get_active_tab_id();
            if let (LayoutMode::Tiled, Some(focused_pane_id)) = (
                client.get_layout_mode(active_tab_id),
                client.get_focused_pane_id(active_tab_id),
            ) {
                if let Some(client_solve) = self.compute_client_solve(client, active_tab_id) {
                    if !client_solve.is_every_pane_suppressed
                        && client_solve.suppressed_pane_ids.contains(&focused_pane_id)
                    {
                        consistency_violations.push(
                            SessionConsistencyError::SuppressedPaneFocused {
                                client_id: client.get_client_id(),
                                tab_id: active_tab_id,
                                pane_id: focused_pane_id,
                            },
                        );
                    }
                }
            }
        }

        if consistency_violations.is_empty() {
            Ok(())
        } else {
            Err(consistency_violations)
        }
    }
}

/// The per-axis minimum of the floating viewports
/// ([`Client::get_floating_viewport`]) of every client attached in
/// `client_registry`, whichever tab each one views, over the ones that count
/// ([`SmallestViewerSize`]). `None` when no attached
/// client has a floating viewport. A `120x40` client and an `80x22` client →
/// `80x22`; a third client with a `4x40` pane area keeps `80x22`.
fn find_shared_floating_viewport(client_registry: &ClientRegistry) -> Option<Size> {
    client_registry
        .list_attached_clients()
        .filter_map(|client| Some((client.can_pan_panes(), client.get_floating_viewport()?)))
        .collect::<SmallestViewerSize>()
        .get_size()
}

/// The floating viewport of the floating pane `floating_pane_id` among the
/// clients attached in `client_registry`: the per-axis minimum of the
/// floating viewports of the clients that show it
/// ([`Client::is_floating_pane_shown`]), else
/// [`find_shared_floating_viewport`] while no client with a floating
/// viewport shows it. Of the clients that show it, one that can pan counts
/// only while each of them can ([`SmallestViewerSize`]).
fn find_floating_pane_viewport(
    client_registry: &ClientRegistry,
    floating_pane_id: FloatingPaneId,
) -> Option<Size> {
    client_registry
        .list_attached_clients()
        .filter(|client| client.is_floating_pane_shown(floating_pane_id))
        .filter_map(|client| Some((client.can_pan_panes(), client.get_floating_viewport()?)))
        .collect::<SmallestViewerSize>()
        .get_size()
        .or_else(|| find_shared_floating_viewport(client_registry))
}

/// The cell size of the earliest-attached of `clients` that reported one and
/// paints native images, ties broken by the lower client id. With no such
/// client, the cell size of the earliest-attached client that reported one.
/// `None` when none of `clients` reported a cell size.
///
/// Example — client `1` paints no images and reports `9x18`, and client `2`,
/// attached later, paints images and reports `10x20`: `10x20`. Client `1`
/// alone: `9x18`.
fn find_earliest_reported_cell_size<'a>(
    clients: impl Iterator<Item = &'a Client>,
) -> Option<PixelCellSize> {
    clients
        .filter(|client| client.get_cell_size().is_some())
        .min_by_key(|client| {
            (
                !client.supports_native_images(),
                client.get_attached_at(),
                client.get_client_id(),
            )
        })
        .and_then(Client::get_cell_size)
}

#[cfg(test)]
pub(crate) mod tests;
