//! Pure planning for playlist edits: which API calls produce which result.
//!
//! Two properties of the Web API shape this module:
//! * Deleting works by URI only and always removes *every* occurrence of a song.
//! * "Replace all items" would reset every "added on" date and lose local files,
//!   so sorting is done with range moves instead.

use crate::model::{Kind, Track};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Move {
    pub start: usize,
    pub len: usize,
    pub before: usize,
}

impl Move {
    pub fn apply<T: Clone>(&self, v: &mut Vec<T>) {
        let block: Vec<T> = v.drain(self.start..self.start + self.len).collect();
        let at = if self.before > self.start { self.before - self.len } else { self.before };
        v.splice(at..at, block);
    }
}

/// Moves that turn the current order `0..n` into `target` (a permutation of `0..n`).
/// Everything on a longest increasing subsequence stays put, which keeps the list short.
pub fn reorder(target: &[usize]) -> Vec<Move> {
    let keep = longest_increasing(target);
    let mut cur: Vec<usize> = (0..target.len()).collect();
    let mut moves = Vec::new();
    let mut i = 0;
    while i < target.len() {
        if keep.contains(&target[i]) {
            i += 1;
            continue;
        }
        let start = cur.iter().position(|&x| x == target[i]).expect("permutation");
        let mut len = 1;
        while i + len < target.len()
            && !keep.contains(&target[i + len])
            && cur.get(start + len) == Some(&target[i + len])
        {
            len += 1;
        }
        let before = match i {
            0 => 0,
            _ => cur.iter().position(|&x| x == target[i - 1]).expect("permutation") + 1,
        };
        if before != start {
            let m = Move { start, len, before };
            m.apply(&mut cur);
            moves.push(m);
        }
        i += len;
    }
    debug_assert_eq!(cur, target);
    moves
}

fn longest_increasing(v: &[usize]) -> HashSet<usize> {
    let mut tails: Vec<usize> = Vec::new(); // indices into v
    let mut prev = vec![usize::MAX; v.len()];
    for i in 0..v.len() {
        let p = tails.partition_point(|&t| v[t] < v[i]);
        if p > 0 {
            prev[i] = tails[p - 1];
        }
        if p == tails.len() { tails.push(i) } else { tails[p] = i }
    }
    let mut out = HashSet::new();
    let mut at = tails.last().copied().unwrap_or(usize::MAX);
    while at != usize::MAX {
        out.insert(v[at]);
        at = prev[at];
    }
    out
}

/// Target order after dragging the rows `sel` in front of row `before`.
pub fn drag_target(n: usize, sel: &[usize], before: usize) -> Vec<usize> {
    let picked: HashSet<usize> = sel.iter().copied().collect();
    let mut out: Vec<usize> = (0..before.min(n)).filter(|i| !picked.contains(i)).collect();
    out.extend(sel.iter().copied());
    out.extend((before.min(n)..n).filter(|i| !picked.contains(i)));
    out
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Removal {
    pub delete: Vec<String>,
    /// Occurrences that must survive: (position, consecutive URIs), to be added in this order.
    pub readd: Vec<(usize, Vec<String>)>,
    /// Rows that cannot be removed without losing another one.
    pub blocked: usize,
}

pub fn removal(tracks: &[impl AsRef<Track>], idx: &[usize]) -> Removal {
    let mut drop: HashSet<usize> = idx.iter().copied().filter(|&i| i < tracks.len()).collect();
    let mut places: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, t) in tracks.iter().enumerate() {
        places.entry(t.as_ref().uri.as_str()).or_default().push(i);
    }
    let mut blocked = 0;
    drop.retain(|&i| {
        let t = tracks[i].as_ref();
        let survivors = places[t.uri.as_str()].iter().any(|p| !idx.contains(p));
        // Local files cannot be added back, entries without a URI cannot be addressed at all.
        let ok = !t.uri.is_empty() && !(t.kind == Kind::Local && survivors);
        blocked += usize::from(!ok);
        ok
    });
    let mut out = Removal { blocked, ..Default::default() };
    let mut gone: HashSet<&str> = HashSet::new();
    let mut order: Vec<_> = drop.iter().copied().collect();
    order.sort_unstable();
    for i in order {
        let uri = tracks[i].as_ref().uri.as_str();
        if gone.insert(uri) {
            out.delete.push(uri.to_owned());
        }
    }
    let mut pos = 0;
    let mut last = None;
    for (i, t) in tracks.iter().enumerate() {
        if drop.contains(&i) {
            continue;
        }
        let uri = t.as_ref().uri.as_str();
        if gone.contains(uri) {
            match out.readd.last_mut() {
                Some((_, run)) if last == Some(pos - 1) && run.len() < 100 => run.push(uri.to_owned()),
                _ => out.readd.push((pos, vec![uri.to_owned()])),
            }
            last = Some(pos);
        }
        pos += 1;
    }
    out
}

/// Row numbers of songs that already occurred further up: the same song, the same recording
/// (ISRC), or the same title and artists at nearly the same length (remaster, deluxe edition).
pub fn duplicates(tracks: &[impl AsRef<Track>]) -> Vec<usize> {
    let mut exact: HashSet<String> = HashSet::new();
    let mut loose: HashMap<(String, String), Vec<u32>> = HashMap::new();
    let mut out = Vec::new();
    for (i, t) in tracks.iter().enumerate() {
        let t = t.as_ref();
        if !matches!(t.kind, Kind::Track | Kind::Local | Kind::File) || t.uri.is_empty() {
            continue;
        }
        let mut dup = !exact.insert(t.uri.clone());
        if let Some(isrc) = &t.isrc {
            dup |= !exact.insert(format!("isrc:{isrc}"));
        }
        let artist = t.artists.first().map(|a| a.name.to_lowercase()).unwrap_or_default();
        let lengths = loose.entry((normal_title(&t.name), artist)).or_default();
        dup |= lengths.iter().any(|l| l.abs_diff(t.duration_ms) <= 3000);
        lengths.push(t.duration_ms);
        if dup {
            out.push(i);
        }
    }
    out
}

/// Strips additions that do not make it a different recording. "Live", "Remix" and the like stay.
fn normal_title(name: &str) -> String {
    const NOISE: [&str; 9] =
        ["remaster", "mono", "stereo", "album version", "deluxe", "bonus track", "feat.", "ft.", "with "];
    let noisy = |s: &str| NOISE.iter().any(|n| s.contains(n));
    let mut s = name.to_lowercase();
    if let Some(p) = s.rfind(" - ")
        && noisy(&s[p..])
    {
        s.truncate(p);
    }
    for (open, close) in [('(', ')'), ('[', ']')] {
        let mut from = 0;
        while let Some(a) = s[from..].find(open).map(|a| a + from) {
            let Some(b) = s[a..].find(close).map(|b| a + b) else { break };
            if noisy(&s[a..b]) {
                s.replace_range(a..=b, "");
            } else {
                from = b;
            }
        }
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn chunks(n: usize, size: usize) -> impl Iterator<Item = Range<usize>> {
    (0..n).step_by(size).map(move |a| a..(a + size).min(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};
    use std::sync::Arc;

    fn t(uri: &str) -> Arc<Track> {
        Arc::new(Track { uri: uri.into(), name: uri.into(), ..Default::default() })
    }

    #[test]
    fn random_sorts_reach_the_target() {
        let mut rng = StdRng::seed_from_u64(7);
        for n in 0..60 {
            let mut target: Vec<usize> = (0..n).collect();
            target.shuffle(&mut rng);
            let mut v: Vec<usize> = (0..n).collect();
            let moves = reorder(&target);
            moves.iter().for_each(|m| m.apply(&mut v));
            assert_eq!(v, target);
            assert!(moves.len() < n.max(1));
        }
    }

    #[test]
    fn a_dragged_block_is_one_move() {
        let target = drag_target(10, &[2, 3, 4], 8);
        assert_eq!(target, [0, 1, 5, 6, 7, 2, 3, 4, 8, 9]);
        assert_eq!(reorder(&target).len(), 1);
        assert!(reorder(&drag_target(10, &[2, 3], 3)).is_empty());
    }

    /// Simulates Spotify: delete removes all occurrences, add inserts at a position.
    fn run(before: &[Arc<Track>], r: &Removal) -> Vec<String> {
        let mut v: Vec<String> = before.iter().map(|t| t.uri.clone()).collect();
        v.retain(|u| !r.delete.contains(u));
        for (pos, uris) in &r.readd {
            v.splice(*pos..*pos, uris.iter().cloned());
        }
        v
    }

    #[test]
    fn random_removals_hit_exactly_the_selected_rows() {
        let mut rng = StdRng::seed_from_u64(11);
        for _ in 0..500 {
            let n = rng.random_range(0..25);
            let list: Vec<_> = (0..n).map(|_| t(&format!("u{}", rng.random_range(0..8)))).collect();
            let idx: Vec<usize> = (0..n).filter(|_| rng.random_bool(0.3)).collect();
            let want: Vec<String> = (0..n).filter(|i| !idx.contains(i)).map(|i| list[i].uri.clone()).collect();
            assert_eq!(run(&list, &removal(&list, &idx)), want);
        }
    }

    #[test]
    fn local_files_are_never_lost() {
        let l = Arc::new(Track { uri: "spotify:local:x".into(), kind: Kind::Local, ..Default::default() });
        let list = [l.clone(), t("a"), l];
        assert_eq!(removal(&list, &[2]).blocked, 1);
        assert!(removal(&list, &[2]).delete.is_empty());
        assert_eq!(removal(&list, &[0, 2]).delete, ["spotify:local:x"]);
    }

    #[test]
    fn finds_reissues_but_not_live_versions() {
        let mk = |uri: &str, name: &str, ms| {
            Arc::new(Track {
                uri: uri.into(),
                name: name.into(),
                duration_ms: ms,
                artists: vec![crate::model::Named { id: "1".into(), name: "Band".into() }],
                ..Default::default()
            })
        };
        let list = [
            mk("a", "Song", 200_000),
            mk("b", "Song - 2011 Remaster", 201_000),
            mk("c", "Song (Live)", 200_500),
            mk("d", "Song", 260_000),
            mk("a", "Song", 200_000),
            mk("e", "Song (feat. X) [Remastered]", 199_000),
        ];
        assert_eq!(duplicates(&list), [1, 4, 5]);
    }
}
