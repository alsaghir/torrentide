//! Torrent selection that survives changes to the table's display order.

use std::collections::HashSet;

use torrentide_core::TorrentId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClickMode {
    Replace,
    Toggle,
    Extend,
}

impl ClickMode {
    pub(crate) const fn from_modifiers(control: bool, shift: bool) -> Self {
        match (control, shift) {
            (_, true) => Self::Extend,
            (true, false) => Self::Toggle,
            (false, false) => Self::Replace,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Selection {
    selected: HashSet<TorrentId>,
    anchor: Option<TorrentId>,
}

impl Selection {
    pub(crate) fn click(&mut self, rows: &[TorrentId], index: usize, mode: ClickMode) {
        let Some(&id) = rows.get(index) else {
            return;
        };
        match mode {
            ClickMode::Toggle => {
                if !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
                self.anchor = Some(id);
            }
            ClickMode::Extend => {
                if let Some(anchor) = rows.iter().position(|row| Some(*row) == self.anchor) {
                    self.selected.clear();
                    self.selected
                        .extend(rows[anchor.min(index)..=anchor.max(index)].iter().copied());
                } else {
                    self.replace(id);
                }
            }
            ClickMode::Replace => self.replace(id),
        }
    }

    fn replace(&mut self, id: TorrentId) {
        self.selected.clear();
        self.selected.insert(id);
        self.anchor = Some(id);
    }

    pub(crate) fn contains(&self, id: TorrentId) -> bool {
        self.selected.contains(&id)
    }

    pub(crate) fn retain(&mut self, rows: &[TorrentId]) {
        // Runs on every snapshot, so skip building the lookup set when there is nothing to drop.
        if self.selected.is_empty() && self.anchor.is_none() {
            return;
        }
        let present: HashSet<_> = rows.iter().copied().collect();
        self.selected.retain(|id| present.contains(id));
        if self.anchor.is_some_and(|id| !present.contains(&id)) {
            self.anchor = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: [TorrentId; 4] = [
        TorrentId::from_info_hash([1; 20]),
        TorrentId::from_info_hash([2; 20]),
        TorrentId::from_info_hash([3; 20]),
        TorrentId::from_info_hash([4; 20]),
    ];

    fn selected(selection: &Selection) -> Vec<TorrentId> {
        ROWS.into_iter()
            .filter(|&id| selection.contains(id))
            .collect()
    }

    #[test]
    fn plain_click_replaces_selection_and_sets_anchor() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 0, ClickMode::Toggle);
        selection.click(&ROWS, 3, ClickMode::Toggle);
        selection.click(&ROWS, 2, ClickMode::Replace);
        assert_eq!(selected(&selection), [ROWS[2]]);

        selection.click(&ROWS, 1, ClickMode::Extend);
        assert_eq!(selected(&selection), ROWS[1..=2]);
    }

    #[test]
    fn toggle_adds_and_removes_and_anchors_even_when_deselecting() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 0, ClickMode::Replace);
        selection.click(&ROWS, 2, ClickMode::Toggle);
        assert_eq!(selected(&selection), [ROWS[0], ROWS[2]]);

        selection.click(&ROWS, 2, ClickMode::Toggle);
        assert_eq!(selected(&selection), [ROWS[0]]);

        selection.click(&ROWS, 3, ClickMode::Extend);
        assert_eq!(selected(&selection), ROWS[2..]);
    }

    #[test]
    fn extend_selects_down_and_up_without_moving_anchor() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 1, ClickMode::Replace);
        selection.click(&ROWS, 3, ClickMode::Extend);
        assert_eq!(selected(&selection), ROWS[1..]);

        selection.click(&ROWS, 0, ClickMode::Extend);
        assert_eq!(selected(&selection), ROWS[..=1]);
    }

    #[test]
    fn extend_without_anchor_uses_clicked_row_as_anchor() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 2, ClickMode::Extend);
        assert_eq!(selected(&selection), [ROWS[2]]);

        selection.click(&ROWS, 1, ClickMode::Extend);
        assert_eq!(selected(&selection), ROWS[1..=2]);
    }

    #[test]
    fn extend_with_unshown_anchor_replaces_selection() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 0, ClickMode::Toggle);
        selection.click(&ROWS, 3, ClickMode::Toggle);
        selection.click(&ROWS[..3], 1, ClickMode::Extend);
        assert_eq!(selected(&selection), [ROWS[1]]);
    }

    #[test]
    fn retain_clears_a_missing_anchor_even_if_it_returns() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 0, ClickMode::Replace);
        selection.retain(&ROWS[1..]);
        selection.click(&ROWS, 2, ClickMode::Extend);
        assert_eq!(selected(&selection), [ROWS[2]]);
    }

    #[test]
    fn stale_index_leaves_selection_and_anchor_unchanged() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 1, ClickMode::Replace);
        selection.click(&ROWS, ROWS.len(), ClickMode::Replace);
        assert_eq!(selected(&selection), [ROWS[1]]);

        selection.click(&ROWS, 2, ClickMode::Extend);
        assert_eq!(selected(&selection), ROWS[1..=2]);
    }

    #[test]
    fn retain_drops_removed_ids_and_keeps_present_ids() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 0, ClickMode::Replace);
        selection.click(&ROWS, 3, ClickMode::Toggle);
        selection.retain(&ROWS[1..]);
        assert_eq!(selected(&selection), [ROWS[3]]);
    }

    #[test]
    fn modifiers_choose_click_mode_with_shift_taking_precedence() {
        assert_eq!(ClickMode::from_modifiers(false, false), ClickMode::Replace);
        assert_eq!(ClickMode::from_modifiers(true, false), ClickMode::Toggle);
        assert_eq!(ClickMode::from_modifiers(false, true), ClickMode::Extend);
        assert_eq!(ClickMode::from_modifiers(true, true), ClickMode::Extend);
    }
}
