//! Torrent selection that survives changes to the table's display order.

use std::collections::HashSet;

use torrentide_core::TorrentId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClickMode {
    Replace,
    Toggle,
    Extend,
    ExtendPreserve,
}

impl ClickMode {
    pub(crate) const fn from_modifiers(control: bool, shift: bool) -> Self {
        match (control, shift) {
            (true, true) => Self::ExtendPreserve,
            (false, true) => Self::Extend,
            (true, false) => Self::Toggle,
            (false, false) => Self::Replace,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Selection {
    selected: HashSet<TorrentId>,
    anchor: Option<TorrentId>,
    current: Option<TorrentId>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Navigation {
    Up(usize),
    Down(usize),
    Home,
    End,
    All,
}

impl Selection {
    pub(crate) fn clear(&mut self) {
        // Keep the keyboard position so the next arrow moves from the current row.
        self.selected.clear();
        self.anchor = None;
    }

    pub(crate) fn click(&mut self, rows: &[TorrentId], index: usize, mode: ClickMode) {
        let Some(&id) = rows.get(index) else {
            return;
        };
        self.current = Some(id);
        match mode {
            ClickMode::Toggle => {
                if !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
                self.anchor = Some(id);
            }
            ClickMode::Extend | ClickMode::ExtendPreserve => {
                if let Some(anchor) = rows.iter().position(|row| Some(*row) == self.anchor) {
                    if mode == ClickMode::Extend {
                        self.selected.clear();
                    }
                    self.selected
                        .extend(rows[anchor.min(index)..=anchor.max(index)].iter().copied());
                } else if mode == ClickMode::Extend {
                    self.replace(id);
                } else {
                    self.selected.insert(id);
                    self.anchor = Some(id);
                }
            }
            ClickMode::Replace => self.replace(id),
        }
    }

    pub(crate) fn navigate(
        &mut self,
        rows: &[TorrentId],
        movement: Navigation,
        extend: bool,
    ) -> Option<usize> {
        let last = rows.len().checked_sub(1)?;
        let current = self
            .current
            .and_then(|id| rows.iter().position(|&row| row == id));
        let index = match movement {
            Navigation::Up(count) => current.map_or(last, |index| index.saturating_sub(count)),
            Navigation::Down(count) => {
                current.map_or(0, |index| index.saturating_add(count).min(last))
            }
            Navigation::Home => 0,
            Navigation::End => last,
            Navigation::All => {
                if current.is_none() {
                    self.click(rows, 0, ClickMode::Replace);
                }
                self.selected.extend(rows.iter().copied());
                return current.or(Some(0));
            }
        };
        self.click(
            rows,
            index,
            if extend {
                ClickMode::Extend
            } else {
                ClickMode::Replace
            },
        );
        Some(index)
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
        if self.selected.is_empty() && self.anchor.is_none() && self.current.is_none() {
            return;
        }
        let present: HashSet<_> = rows.iter().copied().collect();
        self.selected.retain(|id| present.contains(id));
        if self.anchor.is_some_and(|id| !present.contains(&id)) {
            self.anchor = None;
        }
        if self.current.is_some_and(|id| !present.contains(&id)) {
            self.current = None;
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
    fn clear_removes_selection_and_anchor() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 0, ClickMode::Replace);
        selection.click(&ROWS, 1, ClickMode::Extend);

        selection.clear();
        assert_eq!(selected(&selection), []);
        assert_eq!(
            selection.navigate(&ROWS, Navigation::Down(1), true),
            Some(2)
        );
        assert_eq!(selected(&selection), [ROWS[2]]);
        selection.navigate(&ROWS, Navigation::Down(1), true);
        assert_eq!(selected(&selection), ROWS[2..]);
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
        assert_eq!(
            ClickMode::from_modifiers(true, true),
            ClickMode::ExtendPreserve
        );
    }

    #[test]
    fn arrows_replace_selection_and_move_the_anchor() {
        let mut selection = Selection::default();
        assert_eq!(
            selection.navigate(&ROWS, Navigation::Down(1), false),
            Some(0)
        );
        assert_eq!(
            selection.navigate(&ROWS, Navigation::Down(1), false),
            Some(1)
        );
        assert_eq!(selection.navigate(&ROWS, Navigation::Up(1), false), Some(0));
        assert_eq!(selected(&selection), [ROWS[0]]);
        selection.click(&ROWS, 2, ClickMode::Extend);
        assert_eq!(selected(&selection), ROWS[..=2]);
    }

    #[test]
    fn shifted_arrows_extend_and_contract_from_the_anchor() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 1, ClickMode::Replace);
        selection.navigate(&ROWS, Navigation::Down(1), true);
        selection.navigate(&ROWS, Navigation::Down(1), true);
        assert_eq!(selected(&selection), ROWS[1..]);
        selection.navigate(&ROWS, Navigation::Up(1), true);
        assert_eq!(selected(&selection), ROWS[1..=2]);
    }

    #[test]
    fn home_and_end_select_the_first_and_last_rows() {
        let mut selection = Selection::default();
        selection.navigate(&ROWS, Navigation::End, false);
        assert_eq!(selected(&selection), [ROWS[3]]);
        selection.navigate(&ROWS, Navigation::Home, false);
        assert_eq!(selected(&selection), [ROWS[0]]);
    }

    #[test]
    fn select_all_includes_every_row() {
        let mut selection = Selection::default();
        selection.navigate(&ROWS, Navigation::All, false);
        assert_eq!(selected(&selection), ROWS);
    }

    #[test]
    fn navigating_an_empty_table_does_nothing() {
        let mut selection = Selection::default();
        for movement in [
            Navigation::Up(1),
            Navigation::Down(1),
            Navigation::Home,
            Navigation::End,
            Navigation::All,
        ] {
            assert_eq!(selection.navigate(&[], movement, true), None);
        }
        assert_eq!(selected(&selection), []);
    }

    #[test]
    fn ctrl_shift_click_preserves_existing_disjoint_selection() {
        let mut selection = Selection::default();
        selection.click(&ROWS, 0, ClickMode::Replace);
        selection.click(&ROWS, 2, ClickMode::Toggle);
        selection.click(&ROWS, 3, ClickMode::from_modifiers(true, true));
        assert_eq!(selected(&selection), [ROWS[0], ROWS[2], ROWS[3]]);
    }
}
