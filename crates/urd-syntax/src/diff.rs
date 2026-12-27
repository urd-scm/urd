//! The longest common subsequence of two lists of hashes, and the hash itself.

use std::collections::BTreeMap;

/// The most differences the exact diff looks for between two lists, after their common
/// start and end are set aside. Past it, the diff matches only the hashes found once in
/// each list. Its memory grows with the square of this bound.
const MAX_EDITS: usize = 512;

/// A longest common subsequence of `a` and `b`, as pairs of indices in order (Myers' diff),
/// or, when they differ in more than [`MAX_EDITS`] places, the longest run in order of the
/// hashes found once in each. Adds the steps it takes to `work`.
pub(crate) fn lcs(a: &[u64], b: &[u64], work: &mut u64) -> Vec<(usize, usize)> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    *work += (prefix + suffix) as u64;
    let mut pairs: Vec<(usize, usize)> = (0..prefix).map(|index| (index, index)).collect();
    let (a_mid, b_mid) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    let middle = myers(a_mid, b_mid, work).unwrap_or_else(|| unique_in_order(a_mid, b_mid, work));
    pairs.extend(middle.into_iter().map(|(x, y)| (x + prefix, y + prefix)));
    pairs.extend((0..suffix).map(|index| (a.len() - suffix + index, b.len() - suffix + index)));
    pairs
}

/// Myers' diff: `None` past [`MAX_EDITS`] differences.
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    clippy::many_single_char_names,
    reason = "indices into lists far shorter than isize::MAX, named as in Myers' paper"
)]
fn myers(a: &[u64], b: &[u64], work: &mut u64) -> Option<Vec<(usize, usize)>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    if n == 0 || m == 0 {
        return Some(Vec::new());
    }
    let max_d = (a.len() + b.len()).min(MAX_EDITS) as isize;
    let offset = max_d + 1;
    let mut v = vec![0isize; 2 * max_d as usize + 3];
    // The furthest point of each diagonal before each round, for the way back.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    for d in 0..=max_d {
        trace.push(v[(offset - d) as usize..=(offset + d) as usize].to_vec());
        let mut k = -d;
        while k <= d {
            let index = (k + offset) as usize;
            let mut x = if k == -d || (k != d && v[index - 1] < v[index + 1]) {
                v[index + 1]
            } else {
                v[index - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            *work += 1;
            v[index] = x;
            if x >= n && y >= m {
                return Some(back(&trace, d, n, m));
            }
            k += 2;
        }
    }
    None
}

/// The way back through Myers' rounds: the matched pairs, in order.
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    reason = "indices into lists far shorter than isize::MAX, named as in Myers' paper"
)]
fn back(trace: &[Vec<isize>], last: isize, n: isize, m: isize) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    let (mut x, mut y) = (n, m);
    let mut d = last;
    while d > 0 {
        // The furthest points before round d, on diagonals -d..=d of the snapshot.
        let before = &trace[d as usize];
        let at = |k: isize| before[(k + d) as usize];
        let k = x - y;
        let previous = if k == -d || (k != d && at(k - 1) < at(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let previous_x = at(previous);
        let previous_y = previous_x - previous;
        let (start_x, start_y) = if previous == k + 1 {
            (previous_x, previous_y + 1)
        } else {
            (previous_x + 1, previous_y)
        };
        while x > start_x && y > start_y {
            x -= 1;
            y -= 1;
            pairs.push((x as usize, y as usize));
        }
        x = previous_x;
        y = previous_y;
        d -= 1;
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        pairs.push((x as usize, y as usize));
    }
    pairs.reverse();
    pairs
}

/// The hashes found once in `a` and once in `b`, paired, and of these the longest run
/// whose order agrees in both lists.
fn unique_in_order(a: &[u64], b: &[u64], work: &mut u64) -> Vec<(usize, usize)> {
    // For each hash: (count in a, index in a, count in b, index in b).
    let mut seen: BTreeMap<u64, (u32, usize, u32, usize)> = BTreeMap::new();
    for (index, hash) in a.iter().enumerate() {
        let entry = seen.entry(*hash).or_insert((0, index, 0, 0));
        entry.0 += 1;
    }
    for (index, hash) in b.iter().enumerate() {
        if let Some(entry) = seen.get_mut(hash) {
            entry.2 += 1;
            entry.3 = index;
        }
    }
    *work += (a.len() + b.len()) as u64;
    let mut candidates: Vec<(usize, usize)> = seen
        .values()
        .filter(|(in_a, _, in_b, _)| *in_a == 1 && *in_b == 1)
        .map(|&(_, x, _, y)| (x, y))
        .collect();
    candidates.sort_unstable();
    longest_increasing(&candidates)
}

/// The longest subsequence of `pairs` (sorted by their first index) whose second indices
/// increase.
fn longest_increasing(pairs: &[(usize, usize)]) -> Vec<(usize, usize)> {
    // tails[l]: the index in `pairs` of the smallest end of an increasing run of length l + 1.
    let mut tails: Vec<usize> = Vec::new();
    let mut previous: Vec<Option<usize>> = vec![None; pairs.len()];
    for (index, &(_, y)) in pairs.iter().enumerate() {
        let length = tails.partition_point(|&tail| pairs[tail].1 < y);
        previous[index] = length.checked_sub(1).map(|before| tails[before]);
        if length == tails.len() {
            tails.push(index);
        } else {
            tails[length] = index;
        }
    }
    let mut run = Vec::with_capacity(tails.len());
    let mut at = tails.last().copied();
    while let Some(index) = at {
        run.push(pairs[index]);
        at = previous[index];
    }
    run.reverse();
    run
}

/// A 64-bit hash of bytes, seeded: fast, not for adversaries. Equal hashes are always
/// checked by comparing the bytes.
pub(crate) fn hash(seed: u64, bytes: &[u8]) -> u64 {
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut state = (seed ^ (bytes.len() as u64)).wrapping_mul(K);
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for chunk in chunks {
        state = (state ^ u64::from_le_bytes(*chunk))
            .wrapping_mul(K)
            .rotate_left(31);
    }
    let mut word = [0u8; 8];
    word[..remainder.len()].copy_from_slice(remainder);
    state = (state ^ u64::from_le_bytes(word)).wrapping_mul(K);
    state ^= state >> 29;
    state = state.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    state ^ (state >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive_lcs_len(a: &[u64], b: &[u64]) -> usize {
        let mut table = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                table[i][j] = if a[i] == b[j] {
                    table[i + 1][j + 1] + 1
                } else {
                    table[i + 1][j].max(table[i][j + 1])
                };
            }
        }
        table[0][0]
    }

    fn check(a: &[u64], b: &[u64]) {
        let mut work = 0;
        let pairs = lcs(a, b, &mut work);
        for window in pairs.windows(2) {
            assert!(window[0].0 < window[1].0 && window[0].1 < window[1].1);
        }
        for &(x, y) in &pairs {
            assert_eq!(a[x], b[y]);
        }
        assert_eq!(pairs.len(), naive_lcs_len(a, b), "{a:?} {b:?}");
    }

    #[test]
    fn small_lists() {
        check(&[], &[]);
        check(&[1], &[]);
        check(&[], &[1]);
        check(&[1, 2, 3], &[1, 2, 3]);
        check(&[1, 2, 3], &[3, 2, 1]);
        check(&[1, 2, 3, 4, 5], &[1, 9, 3, 4, 8, 5]);
        check(&[1, 1, 1, 2], &[2, 1, 1]);
        check(&[5, 1, 2, 3, 5], &[1, 5, 2, 5, 3]);
    }

    #[test]
    fn many_lists() {
        // A small deterministic generator: every pair of short lists over a few values.
        let mut seed = 7u64;
        let mut next = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            seed >> 33
        };
        for _ in 0..2000 {
            let a: Vec<u64> = (0..next() % 12).map(|_| next() % 4).collect();
            let b: Vec<u64> = (0..next() % 12).map(|_| next() % 4).collect();
            check(&a, &b);
        }
    }

    #[test]
    fn past_the_bound_unique_hashes_in_order() {
        let a: Vec<u64> = (0..2000).collect();
        let b: Vec<u64> = (0..2000)
            .map(|x| if x % 2 == 0 { x } else { x + 10_000 })
            .collect();
        let mut work = 0;
        let pairs = lcs(&a, &b, &mut work);
        assert_eq!(pairs.len(), 1000);
        assert!(pairs.iter().all(|&(x, y)| x == y && x % 2 == 0));
    }

    #[test]
    fn hashes_differ() {
        assert_ne!(hash(1, b"abc"), hash(2, b"abc"));
        assert_ne!(hash(1, b"abc"), hash(1, b"abd"));
        assert_ne!(hash(1, b""), hash(1, b"\0"));
        assert_ne!(hash(1, b"12345678"), hash(1, b"123456789"));
    }
}
