//! The navigator's anchored notes: listing them, dropping one or all, replying in one, and
//! landing one from the app side.

use super::*;

/// One anchored navigator note: a byte offset into `file`'s replica text
/// (kept fresh against concurrent edits exactly like the stream region)
/// plus the accumulated body.
pub struct Note {
    /// Stable identity for the note's comment box: Ignore removes exactly
    /// this note, a reply appends to exactly this note. Monotonic per seat.
    pub id: u64,
    pub file: String,
    pub offset: usize,
    pub body: String,
}

impl PairState {
    /// The anchored notes sitting in `file`, in landing order.
    pub(crate) fn notes_in<'a>(&'a self, file: &'a str) -> impl Iterator<Item = &'a Note> {
        self.notes.iter().filter(move |n| n.file == file)
    }

    /// Drop every note in every file (the user asked for a clean slate).
    pub(crate) fn clear_all_notes(&mut self) {
        self.notes.clear();
    }

    /// Drop exactly one note (the driver ignored its comment box).
    pub(crate) fn remove_note(&mut self, id: u64) {
        self.notes.retain(|n| n.id != id);
    }

    /// Append one line to a note's body (the driver replied in its box, so
    /// the box keeps the running conversation).
    /// False when no such note exists (it was ignored meanwhile).
    pub(crate) fn append_to_note(&mut self, id: u64, line: &str) -> bool {
        let Some(n) = self.notes.iter_mut().find(|n| n.id == id) else {
            return false;
        };
        n.body.push('\n');
        n.body.push_str(line);
        true
    }

    /// The id the next note will get: notes with an id at or above a value
    /// read earlier were created after it.
    pub(crate) fn note_watermark(&self) -> u64 {
        self.next_note_id
    }

    /// Fold every note created since `since` (other than `target`) into
    /// `target`: a model that answers a reply through its note tool would
    /// otherwise open a second box beside the thread it was asked in. Returns
    /// the folded bodies, in order.
    pub(crate) fn fold_notes_into(&mut self, target: u64, since: u64) -> Vec<String> {
        // Only boxes on the thread's own line fold in: a note the model
        // anchored elsewhere ("see line 252") is a comment of its own and
        // keeps its frame at that position.
        let row_of = |st: &Self, file: &str, offset: usize| {
            st.doc_lines(file).map(|l| position(&l, offset).0)
        };
        let target_at = self
            .notes
            .iter()
            .find(|n| n.id == target)
            .map(|n| (n.file.clone(), row_of(self, &n.file, n.offset)));
        let fold_ids: Vec<u64> = self
            .notes
            .iter()
            .filter(|n| n.id >= since && n.id != target)
            .filter(|n| match &target_at {
                Some((file, Some(row))) => {
                    n.file == *file && row_of(self, &n.file, n.offset).is_none_or(|r| r == *row)
                }
                _ => true,
            })
            .map(|n| n.id)
            .collect();
        let mut folded = Vec::new();
        self.notes.retain(|n| {
            if fold_ids.contains(&n.id) {
                folded.push(n.body.clone());
                false
            } else {
                true
            }
        });
        if let Some(n) = self.notes.iter_mut().find(|n| n.id == target) {
            for body in &folded {
                n.body.push('\n');
                n.body.push_str(body);
            }
        }
        folded
    }

    /// An existing note on `file` whose text is exactly `body`.
    pub(crate) fn note_with_body(&self, file: &str, body: &str) -> Option<u64> {
        self.notes_in(file)
            .find(|n| n.body.trim() == body.trim())
            .map(|n| n.id)
    }

    /// The next note id (monotonic within the seat).
    pub(super) fn take_note_id(&mut self) -> u64 {
        let id = self.next_note_id;
        self.next_note_id += 1;
        id
    }
}

/// Anchor a note into `file` at `row` from the app side (commentary landing
/// as a comment box). Mirrors the NoteEnd path: request the file, give the
/// bootstrap the same bounded wait, then anchor by byte offset. None = the
/// owner never served the file.
/// Test-only: the e2e suite anchors seed notes right after a spawn, before
/// the bootstrap settles; production (the App tick thread) must never block
/// and uses [`inject_note_now`].
#[cfg(test)]
pub(crate) fn inject_note(
    state: &Mutex<PairState>,
    file: &str,
    row: usize,
    body: &str,
) -> Option<u64> {
    state.lock().unwrap().session.request_file(file);
    if !wait_live(state, file) {
        return None;
    }
    inject_note_now(state, file, row, body)
}

/// Non-blocking [`inject_note`]: anchors only when `file` is already live.
/// The App's tick thread lands turn commentary through this — it must never
/// sit out a bootstrap wait.
pub(crate) fn inject_note_now(
    state: &Mutex<PairState>,
    file: &str,
    row: usize,
    body: &str,
) -> Option<u64> {
    // Bounded lock (see lock_briefly): the App's tick thread must never
    // wait indefinitely on the pilot mutex (held across blocking relay
    // writes). None sends the caller to its OUTPUT fallback.
    let mut st = lock_briefly(state)?;
    if !st.session.is_live(file) {
        return None;
    }
    let lines = st.doc_lines(file)?;
    let offset = note_offset(&lines, row);
    // The AI is visibly "looking" where it just commented.
    st.caret_now(file, position(&lines, offset).0, 0);
    let id = st.take_note_id();
    st.notes.push(Note {
        id,
        file: file.to_string(),
        offset,
        body: body.to_string(),
    });
    Some(id)
}
