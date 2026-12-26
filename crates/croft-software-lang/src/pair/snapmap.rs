//! The map from a turn's snapshot to the buffer as it is now.
//!
//! The model counts every EDIT and NOTE coordinate against the buffer it was
//! shown (the snapshot, S). The editor applies the fences as they stream, so
//! each one lands in a buffer (C) that earlier fences and the user's own typing
//! have already changed. This keeps a list of what changed, in S coordinates,
//! and turns a snapshot offset into a current one, so the model never has to
//! work out the shifts itself.
//!
//! An [`Op`] covers the S interval `[s0, s1)` and says how long its text is
//! now (`new_len`): a model edit, or the user's (several of the user's merge
//! into one when they touch). Ops never overlap, so the shift at a point is a
//! plain sum, and the list stays sorted in buffer order.

/// Why a fence was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reject {
    /// It overlaps text an earlier fence of this turn already replaced.
    Overlap,
    /// It overlaps text the user has changed since the snapshot (or text the
    /// model wrote and the user then edited).
    Stale,
}

impl Reject {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Reject::Overlap => "overlap",
            Reject::Stale => "stale_range",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Op {
    id: u64,
    s0: usize,
    s1: usize,
    /// Bytes the interval's text holds now.
    new_len: usize,
    user: bool,
    /// A user edit that touched text the model wrote: nothing may build on it.
    stale: bool,
}

impl Op {
    fn delta(&self) -> isize {
        self.new_len as isize - (self.s1 - self.s0) as isize
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SnapMap {
    text: String,
    ops: Vec<Op>,
    next_id: u64,
}

fn overlaps(op: &Op, a: usize, b: usize) -> bool {
    if a == b {
        op.s0 < a && a < op.s1
    } else if op.s0 == op.s1 {
        a < op.s0 && op.s0 < b
    } else {
        op.s0 < b && a < op.s1
    }
}

impl SnapMap {
    pub(crate) fn new(text: &str) -> Self {
        Self {
            text: text.to_string(),
            ops: Vec::new(),
            next_id: 1,
        }
    }

    /// The snapshot text the model counted against.
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// True while nothing has changed since the snapshot.
    pub(crate) fn is_untouched(&self) -> bool {
        self.ops.is_empty()
    }

    fn shift(&self, p: usize, inclusive: bool) -> isize {
        self.ops
            .iter()
            .filter(|o| if inclusive { o.s1 <= p } else { o.s1 < p })
            .map(Op::delta)
            .sum()
    }

    fn apply(p: usize, shift: isize) -> usize {
        (p as isize + shift).max(0) as usize
    }

    /// Where snapshot offset `p` is now. A point inside text an earlier fence
    /// replaced has no place of its own: it goes to the start of that text.
    pub(crate) fn map_point(&self, p: usize) -> usize {
        let p = self
            .ops
            .iter()
            .find(|o| o.s0 < p && p < o.s1)
            .map_or(p, |o| o.s0);
        Self::apply(p, self.shift(p, true))
    }

    /// Whether a fence over `[a, b)` may apply.
    pub(crate) fn check(&self, a: usize, b: usize) -> Result<(), Reject> {
        for op in &self.ops {
            if !overlaps(op, a, b) {
                continue;
            }
            // A plain user edit wholly inside the range is replaced along
            // with it, as it always was; anything else is refused.
            if op.user && !op.stale && a < b && a <= op.s0 && op.s1 <= b {
                continue;
            }
            return Err(if op.user {
                Reject::Stale
            } else {
                Reject::Overlap
            });
        }
        Ok(())
    }

    /// Record a model edit over `[a, b)` (its text, still empty, grows with
    /// [`Self::grow`]) and return its id with the current range it replaces.
    /// Refused when [`Self::check`] refuses.
    pub(crate) fn add_model(
        &mut self,
        a: usize,
        b: usize,
    ) -> Result<(u64, (usize, usize)), Reject> {
        self.check(a, b)?;
        let absorbed = |o: &Op| o.user && !o.stale && a < b && overlaps(o, a, b);
        // Measured before the user edits this range swallows are dropped:
        // their changes are part of the text this fence replaces (the
        // ones ending exactly at `b` included).
        let start = Self::apply(a, self.shift(a, true));
        let range = if a >= b {
            (start, start)
        } else {
            let end: isize = self
                .ops
                .iter()
                .filter(|o| o.s1 < b || (o.s1 == b && absorbed(o)))
                .map(Op::delta)
                .sum();
            (start, Self::apply(b, end).max(start))
        };
        self.ops.retain(|o| !absorbed(o));
        let id = self.next_id;
        self.next_id += 1;
        let at = self
            .ops
            .iter()
            .position(|o| o.s0 > a || (o.s0 == a && o.s1 > o.s0))
            .unwrap_or(self.ops.len());
        self.ops.insert(
            at,
            Op {
                id,
                s0: a,
                s1: b,
                new_len: 0,
                user: false,
                stale: false,
            },
        );
        Ok((id, range))
    }

    /// The edit `id` wrote `n` more bytes.
    pub(crate) fn grow(&mut self, id: u64, n: usize) {
        if let Some(o) = self.ops.iter_mut().find(|o| o.id == id) {
            o.new_len += n;
        }
    }

    /// The edit `id` was undone: its interval is as the snapshot had it.
    pub(crate) fn remove(&mut self, id: u64) {
        self.ops.retain(|o| o.id != id);
    }

    /// The user (or any other participant) replaced `deleted` bytes at
    /// current offset `at` with `inserted` bytes. `active` is the id of the
    /// edit still streaming, which keeps its id if this lands on it.
    pub(crate) fn user_edit(
        &mut self,
        at: usize,
        deleted: usize,
        inserted: usize,
        active: Option<u64>,
    ) {
        let (u, v) = (at, at + deleted);
        // Where each op sits now: its current extent, in list order.
        let mut extents = Vec::with_capacity(self.ops.len());
        let mut shift = 0isize;
        for o in &self.ops {
            let c0 = Self::apply(o.s0, shift);
            extents.push((c0, c0 + o.new_len));
            shift += o.delta();
        }
        let touched: Vec<usize> = (0..self.ops.len())
            .filter(|&i| extents[i].0 < v && u < extents[i].1)
            .collect();
        if touched.is_empty() {
            let at_idx = (0..self.ops.len())
                .find(|&i| extents[i].0 > u || (extents[i].0 == u && extents[i].1 > extents[i].0))
                .unwrap_or(self.ops.len());
            if deleted == 0 && inserted == 0 {
                return;
            }
            let before: isize = self.ops[..at_idx].iter().map(Op::delta).sum();
            let s0 = Self::apply(u, -before);
            let id = self.next_id;
            self.next_id += 1;
            self.ops.insert(
                at_idx,
                Op {
                    id,
                    s0,
                    s1: s0 + deleted,
                    new_len: inserted,
                    user: true,
                    stale: false,
                },
            );
            return;
        }
        let (first, last) = (touched[0], *touched.last().unwrap());
        let cl = u.min(extents[first].0);
        let ch = v.max(extents[last].1);
        let before: isize = self.ops[..first].iter().map(Op::delta).sum();
        let upto: isize = self.ops[..=last].iter().map(Op::delta).sum();
        let (lo, hi) = (Self::apply(cl, -before), Self::apply(ch, -upto));
        let stale = touched
            .iter()
            .any(|&i| !self.ops[i].user || self.ops[i].stale);
        let id = active
            .filter(|a| touched.iter().any(|&i| self.ops[i].id == *a))
            .unwrap_or(self.ops[first].id);
        let merged = Op {
            id,
            s0: lo,
            s1: hi.max(lo),
            new_len: (ch - cl) - deleted + inserted,
            user: true,
            stale,
        };
        self.ops.splice(first..=last, [merged]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The map's answer for every kind of fence, against an explicit model
    /// of the buffer: one cell per character, tagged with the snapshot
    /// interval it stands for.
    struct Reference {
        /// (s_lo, s_hi, ch)
        cells: Vec<(usize, usize, char)>,
    }

    impl Reference {
        fn new(s: &str) -> Self {
            Self {
                cells: s.chars().enumerate().map(|(i, c)| (i, i + 1, c)).collect(),
            }
        }
        fn index(&self, p: usize, inclusive: bool) -> usize {
            self.cells
                .iter()
                .take_while(|(lo, hi, _)| {
                    // An insertion at `p` made earlier stays outside a range
                    // that ends at `p`; text the range covers does not.
                    *hi < p || (*hi == p && (inclusive || lo < hi))
                })
                .count()
        }
        fn replace(&mut self, a: usize, b: usize, text: &str) {
            let start = self.index(a, true);
            let end = if a == b { start } else { self.index(b, false) };
            let new: Vec<_> = text.chars().map(|c| (a, b, c)).collect();
            self.cells.splice(start..end, new);
        }
        fn text(&self) -> String {
            self.cells.iter().map(|c| c.2).collect()
        }
    }

    fn apply_to(
        map: &mut SnapMap,
        cur: &mut String,
        a: usize,
        b: usize,
        text: &str,
    ) -> Result<(), Reject> {
        let (id, (s, e)) = map.add_model(a, b)?;
        cur.replace_range(s..e, text);
        map.grow(id, text.len());
        Ok(())
    }

    #[test]
    fn later_fences_are_counted_against_the_snapshot() {
        let s = "aaa\nbbb\nccc\nddd";
        let mut map = SnapMap::new(s);
        let mut cur = s.to_string();
        // Replace "bbb" (4..7) by a longer text, then "ddd" (12..15): the
        // second keeps its snapshot coordinates.
        apply_to(&mut map, &mut cur, 4, 7, "B1\nB2\nB3").unwrap();
        apply_to(&mut map, &mut cur, 12, 15, "D").unwrap();
        assert_eq!(cur, "aaa\nB1\nB2\nB3\nccc\nD");
    }

    #[test]
    fn overlap_is_refused_and_does_not_disturb_the_rest() {
        let s = "0123456789";
        let mut map = SnapMap::new(s);
        let mut cur = s.to_string();
        apply_to(&mut map, &mut cur, 2, 5, "XX").unwrap();
        assert_eq!(
            apply_to(&mut map, &mut cur, 4, 7, "Y"),
            Err(Reject::Overlap)
        );
        assert_eq!(
            apply_to(&mut map, &mut cur, 3, 3, "Y"),
            Err(Reject::Overlap)
        );
        // An insertion on the edge of the edited range is fine.
        apply_to(&mut map, &mut cur, 5, 5, "|").unwrap();
        apply_to(&mut map, &mut cur, 8, 9, "Z").unwrap();
        assert_eq!(cur, "01XX|567Z9");
    }

    #[test]
    fn inserts_at_one_point_keep_their_order_and_survive_a_replacement() {
        let s = "abcdef";
        let mut map = SnapMap::new(s);
        let mut cur = s.to_string();
        apply_to(&mut map, &mut cur, 3, 3, "1").unwrap();
        apply_to(&mut map, &mut cur, 3, 3, "2").unwrap();
        assert_eq!(cur, "abc12def");
        // A replacement that starts or ends where text was inserted leaves
        // that text outside.
        apply_to(&mut map, &mut cur, 1, 3, "X").unwrap();
        apply_to(&mut map, &mut cur, 3, 5, "Y").unwrap();
        assert_eq!(cur, "aX12Yf");
    }

    #[test]
    fn a_user_edit_before_shifts_and_one_inside_makes_the_range_stale() {
        let s = "aaaa bbbb cccc";
        let mut map = SnapMap::new(s);
        let mut cur = s.to_string();
        // The user types two bytes at the very start.
        cur.insert_str(0, "!!");
        map.user_edit(0, 0, 2, None);
        apply_to(&mut map, &mut cur, 5, 9, "B").unwrap();
        assert_eq!(cur, "!!aaaa B cccc");
        // The user rewrites "cc" inside "cccc" (now at 9..13, so 11..13...
        // here 9..11 of "cccc"): a fence cutting through it is stale, one
        // beside it is not, one that wholly contains it replaces it.
        cur.replace_range(9..11, "CC");
        map.user_edit(9, 2, 2, None);
        assert_eq!(cur, "!!aaaa B CCcc");
        assert_eq!(map.check(11, 14), Err(Reject::Stale));
        assert!(map.check(0, 4).is_ok());
        assert!(map.check(10, 14).is_ok());
    }

    #[test]
    fn a_user_edit_inside_text_the_model_wrote_supersedes_it() {
        let s = "head\nbody\ntail";
        let mut map = SnapMap::new(s);
        let mut cur = s.to_string();
        apply_to(&mut map, &mut cur, 5, 9, "one two").unwrap();
        assert_eq!(cur, "head\none two\ntail");
        // The user fixes "two" to "2": inside the model's text.
        cur.replace_range(9..12, "2");
        map.user_edit(9, 3, 1, None);
        assert_eq!(cur, "head\none 2\ntail");
        assert_eq!(map.check(5, 9), Err(Reject::Stale));
        // Later fences still shift correctly past the merged interval.
        apply_to(&mut map, &mut cur, 10, 14, "T").unwrap();
        assert_eq!(cur, "head\none 2\nT");
    }

    #[test]
    fn a_point_inside_replaced_text_goes_to_its_start() {
        let mut map = SnapMap::new("0123456789");
        let mut cur = "0123456789".to_string();
        apply_to(&mut map, &mut cur, 2, 8, "ab").unwrap();
        assert_eq!(map.map_point(5), 2);
        assert_eq!(map.map_point(8), 4);
        assert_eq!(map.map_point(1), 1);
    }

    /// A small deterministic generator, so the test needs no crate.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % n.max(1)
        }
    }

    /// Random fences against the snapshot, every one that applies lands where
    /// the explicit model of the buffer puts it, and every refused one
    /// overlaps something already applied.
    #[test]
    fn random_fences_match_the_explicit_model() {
        let mut rng = Lcg(7);
        for round in 0..300 {
            let s: String = (0..20 + rng.next(20))
                .map(|i| (b'a' + (i % 26) as u8) as char)
                .collect();
            let mut map = SnapMap::new(&s);
            let mut cur = s.clone();
            let mut reference = Reference::new(&s);
            let mut taken: Vec<(usize, usize)> = Vec::new();
            for _ in 0..8 {
                let a = rng.next(s.len() + 1);
                let b = if rng.next(3) == 0 {
                    a
                } else {
                    (a + rng.next(6)).min(s.len())
                };
                let text: String = (0..rng.next(5)).map(|_| '#').collect();
                let clash = taken.iter().any(|&(c, d)| {
                    if a == b {
                        c < a && a < d
                    } else if c == d {
                        a < c && c < b
                    } else {
                        c < b && a < d
                    }
                });
                match apply_to(&mut map, &mut cur, a, b, &text) {
                    Ok(()) => {
                        assert!(!clash, "round {round}: {a}..{b} should have been refused");
                        reference.replace(a, b, &text);
                        taken.push((a, b));
                    }
                    Err(_) => assert!(clash, "round {round}: {a}..{b} refused without an overlap"),
                }
                assert_eq!(
                    cur,
                    reference.text(),
                    "round {round} after {a}..{b} {text:?}"
                );
            }
        }
    }

    /// Fences and the user's typing in any order: every snapshot character
    /// that survives is found where the map says, and the list never loses
    /// track of the buffer's length.
    #[test]
    fn surviving_snapshot_text_is_found_where_the_map_says() {
        let mut rng = Lcg(99);
        for round in 0..400 {
            let n = 15 + rng.next(25);
            let s: String = (0..n).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
            let mut map = SnapMap::new(&s);
            // One entry per current char: Some(snapshot index) or None.
            let mut cells: Vec<Option<usize>> = (0..n).map(Some).collect();
            for step in 0..10 {
                if rng.next(2) == 0 {
                    let (a, b) = {
                        let a = rng.next(n + 1);
                        (
                            a,
                            if rng.next(3) == 0 {
                                a
                            } else {
                                (a + rng.next(5)).min(n)
                            },
                        )
                    };
                    let len = rng.next(4);
                    if let Ok((id, (cs, ce))) = map.add_model(a, b) {
                        cells.splice(cs..ce, std::iter::repeat_n(None, len));
                        map.grow(id, len);
                    }
                } else {
                    let at = rng.next(cells.len() + 1);
                    let del = rng.next(4).min(cells.len() - at);
                    let ins = rng.next(4);
                    cells.splice(at..at + del, std::iter::repeat_n(None, ins));
                    map.user_edit(at, del, ins, None);
                }
                for (pos, cell) in cells.iter().enumerate() {
                    if let Some(i) = cell {
                        assert_eq!(
                            map.map_point(*i),
                            pos,
                            "round {round} step {step}: char {i}"
                        );
                    }
                }
            }
        }
    }
}
