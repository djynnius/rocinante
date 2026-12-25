//! Three-way merge by lines. From the text both sides started with and
//! each side's version, both sides' changes are combined. Lines that both
//! sides changed, each in its own way, are a clash for the caller to settle.

use std::time::{Duration, Instant};

use similar::{Algorithm, DiffOp, capture_diff_slices_deadline};

/// A stretch of the merged text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Piece {
    /// Lines both sides agree on, or that only one side changed.
    Settled(String),
    Clash(Clash),
}

/// Lines both sides changed, each in its own way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Clash {
    /// Where the clash starts in `ours`, counted from 1.
    pub line: usize,
    pub base: String,
    pub ours: String,
    pub theirs: String,
}

/// What a clash keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keep {
    Ours,
    Theirs,
    OursThenTheirs,
    TheirsThenOurs,
}

/// How long the line diffs may take before they settle for a coarser
/// answer (still a correct one).
const DIFF_DEADLINE: Duration = Duration::from_secs(2);

/// Merge `ours` and `theirs`, both changed from `base`.
pub(crate) fn merge(base: &str, ours: &str, theirs: &str) -> Vec<Piece> {
    let b: Vec<&str> = base.split_inclusive('\n').collect();
    let o: Vec<&str> = ours.split_inclusive('\n').collect();
    let t: Vec<&str> = theirs.split_inclusive('\n').collect();
    let in_ours = matches(&b, &o);
    let in_theirs = matches(&b, &t);
    let mut pieces = Vec::new();
    let (mut i, mut oi, mut ti) = (0, 0, 0);
    loop {
        // Lines unchanged on both sides.
        let start = i;
        while i < b.len() && in_ours[i] == Some(oi) && in_theirs[i] == Some(ti) {
            i += 1;
            oi += 1;
            ti += 1;
        }
        settle_into(&mut pieces, b[start..i].concat());
        if i == b.len() && oi == o.len() && ti == t.len() {
            return pieces;
        }
        // The next base line both sides still have marks where the
        // changed stretch ends.
        let next = (i..b.len()).find(|&j| {
            in_ours[j].is_some_and(|x| x >= oi) && in_theirs[j].is_some_and(|x| x >= ti)
        });
        let (j, oj, tj) = match next {
            Some(j) => (j, in_ours[j].unwrap_or(oi), in_theirs[j].unwrap_or(ti)),
            None => (b.len(), o.len(), t.len()),
        };
        let (bc, oc, tc) = (&b[i..j], &o[oi..oj], &t[ti..tj]);
        if oc == bc {
            settle_into(&mut pieces, tc.concat());
        } else if tc == bc || oc == tc {
            settle_into(&mut pieces, oc.concat());
        } else {
            pieces.push(Piece::Clash(Clash {
                line: oi + 1,
                base: bc.concat(),
                ours: oc.concat(),
                theirs: tc.concat(),
            }));
        }
        (i, oi, ti) = (j, oj, tj);
    }
}

/// For each line of `base`, its line in `other` when unchanged there.
fn matches(base: &[&str], other: &[&str]) -> Vec<Option<usize>> {
    let mut found = vec![None; base.len()];
    let deadline = Instant::now() + DIFF_DEADLINE;
    for op in capture_diff_slices_deadline(Algorithm::Myers, base, other, Some(deadline)) {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for k in 0..len {
                found[old_index + k] = Some(new_index + k);
            }
        }
    }
    found
}

fn settle_into(pieces: &mut Vec<Piece>, text: String) {
    if text.is_empty() {
        return;
    }
    match pieces.last_mut() {
        Some(Piece::Settled(last)) => last.push_str(&text),
        _ => pieces.push(Piece::Settled(text)),
    }
}

/// The clashes among `pieces`, in order.
pub(crate) fn clashes(pieces: &[Piece]) -> Vec<&Clash> {
    pieces
        .iter()
        .filter_map(|p| match p {
            Piece::Clash(c) => Some(c),
            Piece::Settled(_) => None,
        })
        .collect()
}

/// The merged text, each clash settled by its `keep` (in order; a clash
/// without one keeps ours).
pub(crate) fn text(pieces: &[Piece], keep: &[Keep]) -> String {
    let mut out = String::new();
    let mut n = 0;
    for piece in pieces {
        match piece {
            Piece::Settled(s) => out.push_str(s),
            Piece::Clash(c) => {
                match keep.get(n).copied().unwrap_or(Keep::Ours) {
                    Keep::Ours => out.push_str(&c.ours),
                    Keep::Theirs => out.push_str(&c.theirs),
                    Keep::OursThenTheirs => push_both(&mut out, &c.ours, &c.theirs),
                    Keep::TheirsThenOurs => push_both(&mut out, &c.theirs, &c.ours),
                }
                n += 1;
            }
        }
    }
    out
}

/// `first` then `second`, on lines of their own.
fn push_both(out: &mut String, first: &str, second: &str) {
    out.push_str(first);
    if !first.is_empty() && !first.ends_with('\n') && !second.is_empty() {
        out.push('\n');
    }
    out.push_str(second);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merged(base: &str, ours: &str, theirs: &str) -> Result<String, Vec<Clash>> {
        let pieces = merge(base, ours, theirs);
        let clashes: Vec<Clash> = clashes(&pieces).into_iter().cloned().collect();
        if clashes.is_empty() {
            Ok(text(&pieces, &[]))
        } else {
            Err(clashes)
        }
    }

    #[test]
    fn changes_to_different_lines_both_land() {
        let base = "a\nb\nc\nd\ne\n";
        let ours = "A\nb\nc\nd\ne\n";
        let theirs = "a\nb\nc\nd\nE\n";
        assert_eq!(merged(base, ours, theirs).unwrap(), "A\nb\nc\nd\nE\n");
        // Insertions and deletions in different places.
        let ours = "a\nnew\nb\nc\nd\ne\n";
        let theirs = "a\nb\nc\ne\n";
        assert_eq!(merged(base, ours, theirs).unwrap(), "a\nnew\nb\nc\ne\n");
    }

    #[test]
    fn one_sided_or_identical_changes_are_no_clash() {
        let base = "a\nb\nc\n";
        assert_eq!(merged(base, base, "a\nB\nc\n").unwrap(), "a\nB\nc\n");
        assert_eq!(merged(base, "a\nB\nc\n", base).unwrap(), "a\nB\nc\n");
        assert_eq!(merged(base, "a\nB\nc\n", "a\nB\nc\n").unwrap(), "a\nB\nc\n");
        assert_eq!(merged(base, base, base).unwrap(), base);
        assert_eq!(merged("", "", "new\n").unwrap(), "new\n");
    }

    #[test]
    fn the_same_lines_changed_two_ways_clash_where_ours_has_them() {
        let base = "a\nb\nc\nd\n";
        let ours = "a\nb\nOURS\nd\n";
        let theirs = "a\nb\nTHEIRS\nd\n";
        let clashes = merged(base, ours, theirs).unwrap_err();
        assert_eq!(
            clashes,
            vec![Clash {
                line: 3,
                base: "c\n".into(),
                ours: "OURS\n".into(),
                theirs: "THEIRS\n".into(),
            }]
        );
        let pieces = merge(base, ours, theirs);
        assert_eq!(text(&pieces, &[Keep::Theirs]), "a\nb\nTHEIRS\nd\n");
        assert_eq!(
            text(&pieces, &[Keep::OursThenTheirs]),
            "a\nb\nOURS\nTHEIRS\nd\n"
        );
        assert_eq!(
            text(&pieces, &[Keep::TheirsThenOurs]),
            "a\nb\nTHEIRS\nOURS\nd\n"
        );
        assert_eq!(text(&pieces, &[]), ours, "unsettled keeps ours");
    }

    #[test]
    fn both_adding_at_the_same_place_clashes_and_both_can_stay() {
        // Two tests added before a module's closing brace.
        let base = "mod t {\n}\n";
        let ours = "mod t {\n  fn one() {}\n}\n";
        let theirs = "mod t {\n  fn two() {}\n}\n";
        let pieces = merge(base, ours, theirs);
        let found = clashes(&pieces);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].base, "");
        assert_eq!(
            text(&pieces, &[Keep::OursThenTheirs]),
            "mod t {\n  fn one() {}\n  fn two() {}\n}\n"
        );
        // Both appending to the end of a file.
        let pieces = merge("x\n", "x\ny", "x\nz\n");
        assert_eq!(text(&pieces, &[Keep::OursThenTheirs]), "x\ny\nz\n");
    }

    #[test]
    fn several_clashes_are_settled_in_order() {
        let base = "1\n2\n3\n4\n5\n";
        let ours = "1o\n2\n3\n4\n5o\n";
        let theirs = "1t\n2\n3\n4\n5t\n";
        let pieces = merge(base, ours, theirs);
        assert_eq!(clashes(&pieces).len(), 2);
        assert_eq!(
            text(&pieces, &[Keep::Theirs, Keep::Ours]),
            "1t\n2\n3\n4\n5o\n"
        );
    }

    #[test]
    fn line_endings_and_a_missing_last_newline_survive() {
        let base = "a\r\nb\r\nc";
        let ours = "A\r\nb\r\nc";
        let theirs = "a\r\nb\r\nC";
        assert_eq!(merged(base, ours, theirs).unwrap(), "A\r\nb\r\nC");
    }
}
