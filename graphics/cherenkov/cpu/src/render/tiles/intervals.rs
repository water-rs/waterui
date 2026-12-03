//! Geometry-local visible intervals and their immutable range index.

use super::{IntegerEdge, ONE, Word};

const BLOCK: usize = 32;

/// A supporting line normalized once, with its visible y interval.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Boundary {
    top_sign: i64,
    pub bottom: i64,
    pub x: f64,
    pub slope: f64,
}

impl Boundary {
    #[expect(
        clippy::cast_precision_loss,
        clippy::suboptimal_flops,
        reason = "placement integers fit f64; normalization needs no software FMA on targets without it"
    )]
    pub fn new(e: IntegerEdge) -> Self {
        let (x, y, dx, dy, negative) = if e.y0 < e.y1 {
            (e.x0, e.y0, e.x1 - e.x0, e.y1 - e.y0, false)
        } else {
            (e.x1, e.y1, e.x0 - e.x1, e.y0 - e.y1, true)
        };
        let slope = dx as f64 / dy as f64;
        Self {
            top_sign: e.top * 2 + i64::from(negative),
            bottom: e.bottom,
            x: (e.top - y) as f64 * slope + x as f64,
            slope,
        }
    }

    pub const fn top(self) -> i64 {
        self.top_sign >> 1
    }

    pub const fn sign(self) -> i32 {
        1 - 2 * (self.top_sign & 1) as i32
    }

    pub const fn words(self) -> [Word; 4] {
        [
            self.top_sign.cast_unsigned(),
            self.bottom.cast_unsigned(),
            self.x.to_bits(),
            self.slope.to_bits(),
        ]
    }
}

pub const fn leaves(count: usize) -> usize {
    count.div_ceil(BLOCK).next_power_of_two()
}

/// The interval tree and boundary payload share the owner's u64 allocation.
pub fn tree(words: &mut [Word], boundaries: &[Boundary]) {
    let leaves = words.len() / 2;
    words.fill(i64::MIN.cast_unsigned());
    for (i, block) in boundaries.chunks(BLOCK).enumerate() {
        words[leaves + i] = block
            .iter()
            .map(|b| b.bottom)
            .max()
            .unwrap()
            .cast_unsigned();
    }
    for i in (1..leaves).rev() {
        words[i] = words[i * 2]
            .cast_signed()
            .max(words[i * 2 + 1].cast_signed())
            .cast_unsigned();
    }
}

pub fn visit(
    boundaries: &[Boundary],
    tree: &[Word],
    top: i64,
    bottom: i64,
    mut emit: impl FnMut(Boundary),
) {
    // Most shapes (e.g. map roads and small polygons) fit in a single block:
    // scanning directly avoids binary search, tree loads and recursion.
    if boundaries.len() <= BLOCK {
        for &b in boundaries {
            if b.top() >= bottom {
                break;
            }
            if b.bottom > top {
                emit(b);
            }
        }
        return;
    }
    let end = boundaries.partition_point(|b| b.top() < bottom);
    if end == 0 {
        return;
    }
    let leaves = tree.len() / 2;
    let end_block = (end - 1) / BLOCK;
    if tree[1].cast_signed() <= top {
        return;
    }
    // Iterative pre-order descent preserving exact left-to-right boundary order.
    // A 32-deep stack covers up to 2^31 blocks (64 billion boundaries).
    let mut stack = [(0usize, 0usize, 0usize); 32];
    stack[0] = (1, 0, leaves);
    let mut sp = 1usize;
    while sp > 0 {
        sp -= 1;
        let (node, first, blocks) = stack[sp];
        if blocks == 1 {
            let lo = first * BLOCK;
            let hi = (lo + BLOCK).min(end);
            for &b in &boundaries[lo..hi] {
                if b.bottom > top {
                    emit(b);
                }
            }
        } else {
            let half = blocks >> 1;
            let right_first = first + half;
            if right_first <= end_block && tree[node * 2 + 1].cast_signed() > top {
                stack[sp] = (node * 2 + 1, right_first, half);
                sp += 1;
            }
            if tree[node * 2].cast_signed() > top {
                stack[sp] = (node * 2, first, half);
                sp += 1;
            }
        }
    }
}

/// Maximum vertical intervals a translated 16-row band can intersect.
pub fn vertical_capacity(boundaries: &[Boundary], ends: &mut Vec<i64>) -> (usize, usize) {
    ends.clear();
    ends.extend(
        boundaries
            .iter()
            .filter(|b| b.slope == 0.0)
            .map(|b| b.bottom),
    );
    ends.sort_unstable();
    let (mut started, mut ended, mut peak) = (0, 0, 0);
    for b in boundaries.iter().filter(|b| b.slope == 0.0) {
        while ended < ends.len() && ends[ended] <= b.top() - 16 * ONE + 1 {
            ended += 1;
        }
        started += 1;
        peak = peak.max(started - ended);
    }
    (peak, ends.len())
}
