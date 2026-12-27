//! Changes to the library.

use super::{Board, BoardId, Library, Pad, PadId, RemovedPad};

/// What has this hotkey: a pad's name, "Stop all" or "Mute mic".
pub fn hotkey_owner(library: &Library, hotkey: &str) -> Option<String> {
    let is = |other: &Option<String>| other.as_deref() == Some(hotkey);
    if let Some(pad) = library.pads().find(|pad| is(&pad.hotkey)) {
        Some(pad.name.clone())
    } else if is(&library.settings.stop_hotkey) {
        Some("Stop all".into())
    } else if is(&library.settings.mute_hotkey) {
        Some("Mute mic".into())
    } else {
        None
    }
}

impl Library {
    pub fn pad(&self, id: PadId) -> Option<&Pad> {
        self.pads().find(|pad| pad.id == id)
    }

    pub fn pad_mut(&mut self, id: PadId) -> Option<&mut Pad> {
        let mut pads = self.boards.iter_mut().flat_map(|board| &mut board.pads);
        pads.find(|pad| pad.id == id)
    }

    /// Puts the pad at the end of the board, or of the first board if that one is gone.
    pub fn add_pad(&mut self, board: BoardId, pad: Pad) {
        let board = self.board_index(board).unwrap_or(0);
        self.boards[board].pads.push(pad);
    }

    /// Moves the pad so that it is at `index` on `board`. Does nothing if either is gone.
    pub fn move_pad(&mut self, pad: PadId, board: BoardId, index: usize) {
        let Some(target) = self.board_index(board) else {
            return;
        };
        if let Some(removed) = self.remove_pad(pad) {
            let pads = &mut self.boards[target].pads;
            pads.insert(index.min(pads.len()), removed.pad);
        }
    }

    pub fn remove_pad(&mut self, id: PadId) -> Option<RemovedPad> {
        self.boards.iter_mut().find_map(|board| {
            let index = board.pads.iter().position(|pad| pad.id == id)?;
            Some(RemovedPad {
                pad: board.pads.remove(index),
                board: board.id,
                index,
            })
        })
    }

    /// Puts a removed pad back where it was. It loses its hotkey if that was taken meanwhile.
    pub fn restore_pad(&mut self, removed: RemovedPad) {
        let RemovedPad {
            mut pad,
            board,
            index,
        } = removed;
        if pad
            .hotkey
            .as_deref()
            .is_some_and(|key| hotkey_owner(self, key).is_some())
        {
            pad.hotkey = None;
        }
        let board = self.board_index(board).unwrap_or(0);
        let pads = &mut self.boards[board].pads;
        pads.insert(index.min(pads.len()), pad);
    }

    pub fn add_board(&mut self, name: &str) -> BoardId {
        let id = BoardId::new();
        self.boards.push(Board {
            id,
            name: name.to_string(),
            pads: Vec::new(),
        });
        id
    }

    pub fn rename_board(&mut self, id: BoardId, name: &str) {
        if let Some(index) = self.board_index(id) {
            self.boards[index].name = name.to_string();
        }
    }

    pub fn move_board(&mut self, id: BoardId, index: usize) {
        if let Some(from) = self.board_index(id) {
            let board = self.boards.remove(from);
            self.boards.insert(index.min(self.boards.len()), board);
        }
    }

    /// Removes the board and its pads. The last board stays.
    pub fn remove_board(&mut self, id: BoardId) -> Option<Board> {
        if self.boards.len() <= 1 {
            return None;
        }
        let index = self.board_index(id)?;
        Some(self.boards.remove(index))
    }

    /// The pads whose name contains `text`, ignoring case, in board order.
    pub fn search(&self, text: &str) -> Vec<PadId> {
        let text = text.to_lowercase();
        self.pads()
            .filter(|pad| pad.name.to_lowercase().contains(&text))
            .map(|pad| pad.id)
            .collect()
    }

    fn pads(&self) -> impl Iterator<Item = &Pad> {
        self.boards.iter().flat_map(|board| &board.pads)
    }

    fn board_index(&self, id: BoardId) -> Option<usize> {
        self.boards.iter().position(|board| board.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::hotkey_owner;
    use crate::library::testing::{library, names};
    use crate::library::*;

    #[test]
    fn a_restored_pad_goes_back_but_gives_up_a_hotkey_taken_meanwhile() {
        let mut l = library(&["Air horn", "Rimshot", "Boing"]);
        l.pad_mut(PadId(2)).unwrap().hotkey = Some("F9".into());
        let gone = l.remove_pad(PadId(2)).unwrap();
        l.pad_mut(PadId(1)).unwrap().hotkey = Some("F9".into());
        l.restore_pad(gone);
        assert_eq!(names(&l), ["Air horn", "Rimshot", "Boing"]);
        assert_eq!(l.pad(PadId(2)).unwrap().hotkey, None);
    }

    #[test]
    fn a_restored_pad_keeps_a_free_hotkey_but_not_the_mute_or_stop_key() {
        let mut l = library(&["Air horn"]);
        for (key, kept) in [("F9", Some("F9")), ("F7", None), ("F8", None)] {
            l.pad_mut(PadId(1)).unwrap().hotkey = Some(key.into());
            let gone = l.remove_pad(PadId(1)).unwrap();
            l.restore_pad(gone);
            assert_eq!(l.pad(PadId(1)).unwrap().hotkey.as_deref(), kept);
        }
    }

    #[test]
    fn a_hotkey_has_one_owner_or_none() {
        let mut l = library(&["Air horn"]);
        l.pad_mut(PadId(1)).unwrap().hotkey = Some("F9".into());
        for (key, owner) in [
            ("F9", Some("Air horn")),
            ("F8", Some("Stop all")),
            ("F7", Some("Mute mic")),
            ("F10", None),
        ] {
            assert_eq!(hotkey_owner(&l, key).as_deref(), owner, "{key}");
        }
    }

    #[test]
    fn search_covers_every_board_and_ignores_case() {
        let mut l = library(&["Air horn", "Rimshot"]);
        let second = l.add_board("Party");
        l.add_pad(
            second,
            Pad {
                id: PadId(3),
                name: "Party horn".into(),
                ..Pad::default()
            },
        );
        assert_eq!(l.search("HORN"), [PadId(1), PadId(3)]);
    }

    #[test]
    fn the_last_board_cannot_be_deleted() {
        let mut l = library(&["Air horn"]);
        assert_eq!(l.remove_board(BoardId(1)), None);
        assert_eq!(l.boards.len(), 1);

        let second = l.add_board("Party");
        assert_eq!(l.remove_board(BoardId(1)).unwrap().pads.len(), 1);
        assert_eq!(l.boards[0].id, second);
        assert_eq!(l.remove_board(second), None);
    }

    #[test]
    fn a_pad_whose_board_is_gone_returns_to_the_first_board() {
        let mut l = library(&["Air horn"]);
        let second = l.add_board("Party");
        l.move_pad(PadId(1), second, 0);
        let gone = l.remove_pad(PadId(1)).unwrap();
        l.remove_board(second).unwrap();
        l.restore_pad(gone);
        assert_eq!(names(&l), ["Air horn"]);
    }

    #[test]
    fn pads_and_boards_can_be_moved_and_renamed() {
        let mut l = library(&["Air horn", "Rimshot", "Boing"]);
        l.move_pad(PadId(3), BoardId(1), 0);
        assert_eq!(names(&l), ["Boing", "Air horn", "Rimshot"]);
        l.move_pad(PadId(3), BoardId(1), 99);
        assert_eq!(names(&l), ["Air horn", "Rimshot", "Boing"]);
        l.move_pad(PadId(1), BoardId(12345), 0); // no such board: the pad stays
        assert_eq!(names(&l), ["Air horn", "Rimshot", "Boing"]);

        let second = l.add_board("Party");
        assert_ne!(second, BoardId(0));
        l.rename_board(second, "Games");
        l.move_board(second, 0);
        assert_eq!(l.boards[0].name, "Games");
        l.move_board(second, 99);
        assert_eq!(l.boards[1].name, "Games");
    }
}
