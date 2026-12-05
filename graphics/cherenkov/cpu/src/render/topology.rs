//! Incremental winding compilation, independent of pixel rows and placement.
//!
//! A cache-resident sorted active edge list carries winding sums and visibility.
//! Adaptive `f64`-filtered exact `i128` predicates resolve almost all ordering
//! and crossing checks in a few floating-point instructions while falling back
//! to exact `i128` arithmetic whenever values lie within the error bound.
//! Adjacent pairs own one indexed crossing event each; crossings update only
//! the swapped pair in O(1), and endpoint batches refresh only the touched
//! prefix until incoming winding matches. The output references original lines,
//! never rounded x intersections, and coalesces intervals until their
//! visibility changes.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

use cherenkov::FillRule;

use super::tiles::IntegerEdge;

const NONE: usize = usize::MAX;

#[derive(Clone, Copy, Debug)]
pub struct Visible {
    pub source: usize,
    pub top: i64,
    pub bottom: i64,
    pub sign: i32,
}

#[derive(Clone, Copy)]
struct Line {
    x: i64,
    y: i64,
    dx: i64,
    dy: i64,
    x_f64: f64,
    y_f64: f64,
    slope: f64,
}

/// Binary GCD (Stein's algorithm) on non-negative integers, avoiding integer
/// division instructions.
#[inline]
const fn binary_gcd(mut u: u64, mut v: u64) -> u64 {
    if u == 0 {
        return v;
    }
    if v == 0 {
        return u;
    }
    let shift = (u | v).trailing_zeros();
    u >>= u.trailing_zeros();
    loop {
        v >>= v.trailing_zeros();
        if u > v {
            std::mem::swap(&mut u, &mut v);
        }
        v -= u;
        if v == 0 {
            return u << shift;
        }
    }
}

impl Line {
    #[inline]
    #[expect(
        clippy::cast_precision_loss,
        reason = "f64 values serve only as a conservative filter ahead of exact i128 predicates"
    )]
    fn of(e: IntegerEdge) -> (Self, i32) {
        let (x, y, dx, dy, sign) = if e.y0 < e.y1 {
            (e.x0, e.y0, e.x1 - e.x0, e.y1 - e.y0, 1)
        } else {
            (e.x1, e.y1, e.x0 - e.x1, e.y0 - e.y1, -1)
        };
        let x_f64 = x as f64;
        let y_f64 = y as f64;
        let slope = dx as f64 / dy as f64;
        (
            Self {
                x,
                y,
                dx,
                dy,
                x_f64,
                y_f64,
                slope,
            },
            sign,
        )
    }

    #[inline]
    fn key(self) -> (i64, i64, i128) {
        if self.dx == 0 {
            return (0, 1, i128::from(self.x));
        }
        let g = binary_gcd(self.dx.unsigned_abs(), self.dy.unsigned_abs()).cast_signed();
        let (dx, dy) = (self.dx / g, self.dy / g);
        (
            dx,
            dy,
            i128::from(self.x) * i128::from(dy) - i128::from(self.y) * i128::from(dx),
        )
    }

    /// Exact `i128` order immediately before `y + 1`.
    #[cold]
    #[inline(never)]
    fn compare_exact(self, other: Self, y: i64) -> Ordering {
        let (ad, bd) = (i128::from(self.dy), i128::from(other.dy));
        let (ax, bx) = (i128::from(self.dx), i128::from(other.dx));
        let distance = i128::from(self.x - other.x) * ad * bd
            + i128::from(y + 1 - self.y) * ax * bd
            - i128::from(y + 1 - other.y) * bx * ad;
        distance.cmp(&0).then_with(|| (bx * ad).cmp(&(ax * bd)))
    }

    /// Order immediately before y+1, including every crossing floored to y.
    #[inline]
    #[expect(
        clippy::cast_precision_loss,
        reason = "f64 filter falls back to exact i128 whenever within conservative tolerance"
    )]
    fn compare(self, other: Self, y: i64) -> Ordering {
        let y1 = (y + 1) as f64;
        let xa = (y1 - self.y_f64).mul_add(self.slope, self.x_f64);
        let xb = (y1 - other.y_f64).mul_add(other.slope, other.x_f64);
        let diff = xa - xb;
        let tol = (xa.abs() + xb.abs() + self.x_f64.abs() + other.x_f64.abs() + 1.0) * 1e-11;
        if diff < -tol {
            return Ordering::Less;
        }
        if diff > tol {
            return Ordering::Greater;
        }
        self.compare_exact(other, y)
    }

    /// Exact `i128` crossing ordinate in `[y, y_limit)`.
    #[inline]
    fn crossing_in_range_exact(self, other: Self, y: i64, y_limit: i64) -> Option<i64> {
        let (ad, bd) = (i128::from(self.dy), i128::from(other.dy));
        let (ax, bx) = (i128::from(self.dx), i128::from(other.dx));
        let denominator = ax * bd - bx * ad;
        if denominator <= 0 {
            return None;
        }
        let numerator = i128::from(other.x - self.x) * ad * bd + i128::from(self.y) * ax * bd
            - i128::from(other.y) * bx * ad;
        if numerator < i128::from(y) * denominator || numerator >= i128::from(y_limit) * denominator
        {
            return None;
        }
        Some(i64::try_from(numerator.div_euclid(denominator)).expect("crossing ordinate fits i64"))
    }

    /// Exact floored crossing ordinate of `self` (left) and `other` (right) if
    /// it falls in `[y, y_limit)`. Uses a conservative `f64` filter to reject
    /// diverging or non-meeting pairs without `i128` arithmetic.
    #[inline]
    #[expect(
        clippy::cast_precision_loss,
        reason = "f64 filter falls back to exact i128 whenever within conservative tolerance"
    )]
    fn crossing_in_range(self, other: Self, y: i64, y_limit: i64) -> Option<i64> {
        if y >= y_limit {
            return None;
        }
        let dslope = self.slope - other.slope;
        let slope_tol = (self.slope.abs() + other.slope.abs() + 1.0) * 1e-11;
        if dslope < -slope_tol {
            return None;
        }
        if dslope > slope_tol {
            let yl = y_limit as f64;
            let left_lim = (yl - self.y_f64).mul_add(self.slope, self.x_f64);
            let right_lim = (yl - other.y_f64).mul_add(other.slope, other.x_f64);
            let lim_tol =
                (left_lim.abs() + right_lim.abs() + self.x_f64.abs() + other.x_f64.abs() + 1.0)
                    * 1e-11;
            if left_lim + lim_tol < right_lim {
                return None;
            }
        }
        self.crossing_in_range_exact(other, y, y_limit)
    }
}

/// A normalized boundary waiting for its top endpoint. Active state exists
/// only while the boundary intersects the current sweep ordinate.
#[derive(Clone, Copy)]
struct Pending {
    source: usize,
    top: i64,
    bottom: i64,
    weight: i32,
    active: usize,
}

struct Node {
    line: Line,
    source: usize,
    bottom: i64,
    weight: i32,
    pos: usize,
    incoming: i32,
    after: i32,
    sign: i32,
    opened: i64,
}

/// At most one queued event per active left neighbor. Updating adjacency
/// replaces its slot instead of retaining invalidated heap entries.
#[derive(Default)]
struct Events {
    heap: Vec<usize>,
    slots: Vec<usize>,
    keys: Vec<i64>,
}

impl Events {
    fn reset(&mut self) {
        self.heap.clear();
        self.slots.clear();
        self.keys.clear();
    }

    #[inline]
    fn less(&self, a: usize, b: usize) -> bool {
        let ia = self.heap[a];
        let ib = self.heap[b];
        (self.keys[ia], ia) < (self.keys[ib], ib)
    }

    #[inline]
    fn swap(&mut self, a: usize, b: usize) {
        self.heap.swap(a, b);
        self.slots[self.heap[a]] = a;
        self.slots[self.heap[b]] = b;
    }

    fn repair(&mut self, mut at: usize) {
        while at != 0 && self.less(at, (at - 1) / 2) {
            self.swap(at, (at - 1) / 2);
            at = (at - 1) / 2;
        }
        loop {
            let left = at * 2 + 1;
            if left >= self.heap.len() {
                break;
            }
            let right = left + 1;
            let child = if right < self.heap.len() && self.less(right, left) {
                right
            } else {
                left
            };
            if !self.less(child, at) {
                break;
            }
            self.swap(child, at);
            at = child;
        }
    }

    #[inline]
    fn set(&mut self, node: usize, key: Option<i64>) {
        let at = self.slots[node];
        if let Some(key) = key {
            self.keys[node] = key;
            if at == NONE {
                self.slots[node] = self.heap.len();
                self.heap.push(node);
                self.repair(self.heap.len() - 1);
            } else {
                self.repair(at);
            }
        } else if at != NONE {
            self.slots[node] = NONE;
            let last = self.heap.pop().expect("a queued event has a heap slot");
            if at < self.heap.len() {
                self.heap[at] = last;
                self.slots[last] = at;
                self.repair(at);
            }
        }
    }

    #[inline]
    fn first(&self) -> Option<(i64, usize)> {
        self.heap.first().map(|&i| (self.keys[i], i))
    }
}

#[derive(Default)]
pub struct Sweep {
    nodes: Vec<Node>,
    free: usize,
    active: Vec<usize>,
    pending: Vec<Pending>,
    /// Compact `(slope_bits, buf_idx)` entries for slope-bucketed coincidence detection.
    lines: Vec<(u64, u32)>,
    /// Precomputed `(Line, sign, source)` indexed by `buf_idx`.
    line_buf: Vec<(Line, i32, usize)>,
    /// Fallback exact canonical keys used only for parallel/coincident buckets.
    exact_lines: Vec<((i64, i64, i128), usize)>,
    coincident: Vec<(i64, i32, usize)>,
    live: BinaryHeap<Reverse<(i64, usize)>>,
    /// Packed `(y, (is_top << 31) | pending_idx)` — bottoms (`bit 31 = 0`) sort before tops (`bit 31 = 1`).
    endpoints: Vec<(i64, u32)>,
    events: Events,
    pub output: Vec<Visible>,
}

impl Sweep {
    pub fn boundaries(&mut self, edges: &[IntegerEdge], rule: FillRule) -> Vec<IntegerEdge> {
        self.compile(edges, rule);
        self.output
            .iter()
            .map(|v| {
                let mut edge = edges[v.source];
                if (edge.y0 < edge.y1) != (v.sign > 0) {
                    std::mem::swap(&mut edge.x0, &mut edge.x1);
                    std::mem::swap(&mut edge.y0, &mut edge.y1);
                }
                edge.top = v.top;
                edge.bottom = v.bottom;
                edge
            })
            .collect()
    }

    pub fn heap_bytes(&self) -> usize {
        self.nodes.capacity() * size_of::<Node>()
            + self.active.capacity() * size_of::<usize>()
            + self.pending.capacity() * size_of::<Pending>()
            + self.lines.capacity() * size_of::<(u64, u32)>()
            + self.line_buf.capacity() * size_of::<(Line, i32, usize)>()
            + self.exact_lines.capacity() * size_of::<((i64, i64, i128), usize)>()
            + self.coincident.capacity() * size_of::<(i64, i32, usize)>()
            + self.live.capacity() * size_of::<Reverse<(i64, usize)>>()
            + self.endpoints.capacity() * size_of::<(i64, u32)>()
            + (self.events.heap.capacity() + self.events.slots.capacity()) * size_of::<usize>()
            + self.events.keys.capacity() * size_of::<i64>()
            + self.output.capacity() * size_of::<Visible>()
    }

    #[inline]
    fn add(&mut self, source: usize, top: i64, bottom: i64, weight: i32) {
        self.pending.push(Pending {
            source,
            top,
            bottom,
            weight,
            active: NONE,
        });
    }

    #[inline]
    fn activate(&mut self, pending: usize, edges: &[IntegerEdge]) -> usize {
        let boundary = self.pending[pending];
        let node = Node {
            line: Line::of(edges[boundary.source]).0,
            source: boundary.source,
            bottom: boundary.bottom,
            weight: boundary.weight,
            pos: NONE,
            incoming: i32::MIN,
            after: i32::MIN,
            sign: 0,
            opened: boundary.top,
        };
        let slot = if self.free == NONE {
            let slot = self.nodes.len();
            self.nodes.push(node);
            self.events.slots.push(NONE);
            self.events.keys.push(0);
            slot
        } else {
            let slot = self.free;
            self.free = self.nodes[slot].pos;
            self.nodes[slot] = node;
            slot
        };
        self.pending[pending].active = slot;
        self.insert(slot, boundary.top)
    }

    /// Merges coincident intervals from `self.exact_lines` (which holds `(key, buf_idx)`).
    fn flush_exact_bucket(&mut self, edges: &[IntegerEdge]) {
        self.exact_lines.sort_unstable();
        let mut first = 0;
        while first < self.exact_lines.len() {
            let mut last = first + 1;
            while last < self.exact_lines.len()
                && self.exact_lines[last].0 == self.exact_lines[first].0
            {
                last += 1;
            }
            if last == first + 1 {
                let buf_idx = self.exact_lines[first].1;
                let (_, sign, source) = self.line_buf[buf_idx];
                let edge = edges[source];
                self.add(source, edge.top, edge.bottom, sign);
            } else {
                self.coincident.clear();
                self.live.clear();
                for &(_, buf_idx) in &self.exact_lines[first..last] {
                    let (_, sign, source) = self.line_buf[buf_idx];
                    let edge = edges[source];
                    self.coincident.push((edge.top, sign, buf_idx));
                    self.coincident.push((edge.bottom, -sign, buf_idx));
                }
                self.coincident.sort_unstable();
                let (mut at, mut weight) = (0, 0);
                while at < self.coincident.len() {
                    let y = self.coincident[at].0;
                    while at < self.coincident.len() && self.coincident[at].0 == y {
                        let (_, change, buf_idx) = self.coincident[at];
                        weight += change;
                        let (_, _, source) = self.line_buf[buf_idx];
                        let edge = edges[source];
                        if y == edge.top {
                            self.live.push(Reverse((edge.bottom, buf_idx)));
                        }
                        at += 1;
                    }
                    while self.live.peek().is_some_and(|e| e.0.0 <= y) {
                        self.live.pop();
                    }
                    if weight != 0 && at < self.coincident.len() {
                        let buf_idx = self
                            .live
                            .peek()
                            .expect("nonzero winding has an active line")
                            .0
                            .1;
                        let (_, _, source) = self.line_buf[buf_idx];
                        self.add(source, y, self.coincident[at].0, weight);
                    }
                }
            }
            first = last;
        }
    }

    /// Canonical supporting lines merge coincident winding before the sweep.
    /// Uses `edge.top..edge.bottom` so clipped strip edges keep their exact
    /// supporting lines.
    ///
    /// When `|dx|, |dy| < 2^52`, IEEE-754 `f64` represents both integers
    /// exactly and `dx as f64 / dy as f64` is correctly rounded, so any two
    /// edges with equal exact rational slope share the exact same `f64` bit
    /// pattern. Sorting `(slope_bits, idx)` avoids `binary_gcd` and `i128`
    /// completely for all unique-slope and non-coincident parallel pairs.
    #[expect(clippy::cast_possible_truncation, reason = "strip edge counts fit u32")]
    fn normalize(&mut self, edges: &[IntegerEdge]) {
        self.pending.clear();
        self.lines.clear();
        self.line_buf.clear();
        self.exact_lines.clear();
        let mut overflow = false;
        for (i, &edge) in edges.iter().enumerate() {
            if edge.y0 != edge.y1 && edge.top < edge.bottom {
                let (line, sign) = Line::of(edge);
                let buf_idx = self.line_buf.len();
                self.line_buf.push((line, sign, i));
                if line.dx.unsigned_abs() >= (1u64 << 52) || line.dy.unsigned_abs() >= (1u64 << 52)
                {
                    overflow = true;
                } else {
                    let slope_bits = if line.dx == 0 { 0.0_f64 } else { line.slope }.to_bits();
                    self.lines.push((slope_bits, buf_idx as u32));
                }
            }
        }
        if overflow {
            self.exact_lines.clear();
            for (buf_idx, &(line, _, _)) in self.line_buf.iter().enumerate() {
                self.exact_lines.push((line.key(), buf_idx));
            }
            self.flush_exact_bucket(edges);
            return;
        }
        self.lines.sort_unstable();
        let mut first = 0;
        while first < self.lines.len() {
            let slope_bits = self.lines[first].0;
            let mut last = first + 1;
            while last < self.lines.len() && self.lines[last].0 == slope_bits {
                last += 1;
            }
            if last == first + 1 {
                let (_, sign, source) = self.line_buf[self.lines[first].1 as usize];
                let edge = edges[source];
                self.add(source, edge.top, edge.bottom, sign);
            } else if last == first + 2 {
                let (la, sa, src_a) = self.line_buf[self.lines[first].1 as usize];
                let (lb, sb, src_b) = self.line_buf[self.lines[first + 1].1 as usize];
                let same_line = i128::from(la.dx) * i128::from(lb.dy)
                    == i128::from(lb.dx) * i128::from(la.dy)
                    && i128::from(lb.x - la.x) * i128::from(la.dy)
                        == i128::from(lb.y - la.y) * i128::from(la.dx);
                if same_line {
                    self.exact_lines.clear();
                    self.exact_lines
                        .push((la.key(), self.lines[first].1 as usize));
                    self.exact_lines
                        .push((lb.key(), self.lines[first + 1].1 as usize));
                    self.flush_exact_bucket(edges);
                } else {
                    let ea = edges[src_a];
                    let eb = edges[src_b];
                    self.add(src_a, ea.top, ea.bottom, sa);
                    self.add(src_b, eb.top, eb.bottom, sb);
                }
            } else {
                self.exact_lines.clear();
                for &(_, buf_idx) in &self.lines[first..last] {
                    let line = self.line_buf[buf_idx as usize].0;
                    self.exact_lines.push((line.key(), buf_idx as usize));
                }
                self.flush_exact_bucket(edges);
            }
            first = last;
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "pending boundary count fits u31"
    )]
    pub fn compile(&mut self, edges: &[IntegerEdge], rule: FillRule) {
        const TOP_BIT: u32 = 1 << 31;
        const IDX_MASK: u32 = !TOP_BIT;
        self.output.clear();
        self.normalize(edges);
        if self.pending.is_empty() {
            return;
        }
        self.endpoints.clear();
        self.endpoints.reserve(self.pending.len() * 2);
        for (i, node) in self.pending.iter().enumerate() {
            let idx = i as u32;
            self.endpoints.push((node.top, idx | TOP_BIT));
            self.endpoints.push((node.bottom, idx));
        }
        self.endpoints.sort_unstable();
        self.nodes.clear();
        self.active.clear();
        self.free = NONE;
        self.events.reset();
        let mut endpoint = 0;
        while endpoint < self.endpoints.len() || self.events.first().is_some() {
            let end_y = self.endpoints.get(endpoint).map_or(i64::MAX, |e| e.0);
            let y = self.events.first().map_or(end_y, |e| end_y.min(e.0));
            let mut dirty_min = usize::MAX;
            let mut dirty_max = 0usize;
            while endpoint < self.endpoints.len()
                && self.endpoints[endpoint].0 == y
                && (self.endpoints[endpoint].1 & TOP_BIT) == 0
            {
                let slot = self.pending[(self.endpoints[endpoint].1 & IDX_MASK) as usize].active;
                let pos = self.remove(slot, y);
                dirty_min = dirty_min.min(pos);
                dirty_max = dirty_max.max(pos);
                self.nodes[slot].pos = self.free;
                self.free = slot;
                endpoint += 1;
            }
            while let Some((event_y, a)) = self.events.first() {
                if event_y != y {
                    break;
                }
                self.events.set(a, None);
                let pos = self.exchange(a, y);
                dirty_min = dirty_min.min(pos);
                dirty_max = dirty_max.max(pos + 1);
            }
            while endpoint < self.endpoints.len() && self.endpoints[endpoint].0 == y {
                let pos = self.activate((self.endpoints[endpoint].1 & IDX_MASK) as usize, edges);
                if dirty_min != usize::MAX && pos <= dirty_max {
                    dirty_max += 1;
                }
                dirty_min = dirty_min.min(pos);
                dirty_max = dirty_max.max(pos);
                endpoint += 1;
            }
            if dirty_min < self.active.len() {
                self.refresh(dirty_min, dirty_max, y, rule);
            }
        }
    }

    #[inline]
    fn schedule_pos(&mut self, pos: usize, y: i64) {
        let a = self.active[pos];
        let key = if let Some(&b) = self.active.get(pos + 1) {
            let y_limit = self.nodes[a].bottom.min(self.nodes[b].bottom);
            self.nodes[a]
                .line
                .crossing_in_range(self.nodes[b].line, y, y_limit)
        } else {
            None
        };
        self.events.set(a, key);
    }

    #[inline]
    fn insert(&mut self, slot: usize, y: i64) -> usize {
        let line = self.nodes[slot].line;
        let pos = self
            .active
            .partition_point(|&other| !line.compare(self.nodes[other].line, y).is_lt());
        self.active.insert(pos, slot);
        for (offset, &id) in self.active[pos..].iter().enumerate() {
            self.nodes[id].pos = pos + offset;
        }
        if pos > 0 {
            self.schedule_pos(pos - 1, y);
        }
        self.schedule_pos(pos, y);
        pos
    }

    #[inline]
    fn visibility(&mut self, i: usize, sign: i32, y: i64) {
        let node = &mut self.nodes[i];
        if sign == node.sign {
            return;
        }
        if node.sign != 0 && node.opened < y {
            self.output.push(Visible {
                source: node.source,
                top: node.opened,
                bottom: y,
                sign: node.sign,
            });
        }
        node.sign = sign;
        node.opened = y;
    }

    #[inline]
    fn remove(&mut self, slot: usize, y: i64) -> usize {
        self.visibility(slot, 0, y);
        self.events.set(slot, None);
        let pos = self.nodes[slot].pos;
        self.active.remove(pos);
        for (offset, &id) in self.active[pos..].iter().enumerate() {
            self.nodes[id].pos = pos + offset;
        }
        if pos > 0 {
            self.schedule_pos(pos - 1, y);
        }
        pos
    }

    #[inline]
    fn exchange(&mut self, a: usize, y: i64) -> usize {
        let pos = self.nodes[a].pos;
        let b = self.active[pos + 1];
        self.active.swap(pos, pos + 1);
        self.nodes[b].pos = pos;
        self.nodes[a].pos = pos + 1;
        // Mark the swapped slots' cached incoming winding stale so refresh
        // always updates both of them.
        self.nodes[b].incoming = i32::MIN;
        self.nodes[a].incoming = i32::MIN;
        if pos > 0 {
            self.schedule_pos(pos - 1, y);
        }
        self.schedule_pos(pos, y);
        self.schedule_pos(pos + 1, y);
        pos
    }

    #[inline]
    fn refresh(&mut self, dirty_min: usize, dirty_max: usize, y: i64, rule: FillRule) {
        let mut incoming = if dirty_min == 0 {
            0
        } else {
            self.nodes[self.active[dirty_min - 1]].after
        };
        let len = self.active.len();
        for p in dirty_min..len {
            let id = self.active[p];
            if p > dirty_max && self.nodes[id].incoming == incoming {
                break;
            }
            let weight = self.nodes[id].weight;
            let after = incoming + weight;
            self.nodes[id].incoming = incoming;
            self.nodes[id].after = after;
            let sign = match rule {
                FillRule::NonZero => i32::from(after != 0) - i32::from(incoming != 0),
                FillRule::EvenOdd => i32::from((after & 1) != 0) - i32::from((incoming & 1) != 0),
            };
            self.visibility(id, sign, y);
            incoming = after;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crossing_exact(a: Line, b: Line) -> Option<i64> {
        let (ad, bd) = (i128::from(a.dy), i128::from(b.dy));
        let (ax, bx) = (i128::from(a.dx), i128::from(b.dx));
        let denominator = ax * bd - bx * ad;
        if denominator <= 0 {
            return None;
        }
        let numerator =
            i128::from(b.x - a.x) * ad * bd + i128::from(a.y) * ax * bd - i128::from(b.y) * bx * ad;
        Some(i64::try_from(numerator.div_euclid(denominator)).unwrap())
    }

    #[test]
    fn line_fast_paths_match_exact_i128_arithmetic() {
        let edges = [
            IntegerEdge::new(0, 0, 100 << 8, 200 << 8),
            IntegerEdge::new(10 << 8, 0, 90 << 8, 200 << 8),
            IntegerEdge::new(10 << 8, 0, (10 << 8) + 1, 200 << 8),
            IntegerEdge::new(-500 << 8, -300 << 8, 700 << 8, 900 << 8),
            IntegerEdge::new(0, -300 << 8, 0, 900 << 8),
            IntegerEdge::new(1000 << 8, 50 << 8, -1000 << 8, 55 << 8),
            IntegerEdge::new(1000 << 8, 50 << 8, (-1000 << 8) + 1, 55 << 8),
        ];
        let lines: Vec<Line> = edges.iter().copied().map(|e| Line::of(e).0).collect();
        for &a in &lines {
            for &b in &lines {
                for y in [-300 << 8, 0, 50 << 8, 100 << 8, 199 << 8] {
                    for span in [1, 10 << 8, 200 << 8, 1200 << 8] {
                        let y_limit = y + span;
                        let expected = crossing_exact(a, b).filter(|&at| at >= y && at < y_limit);
                        assert_eq!(a.crossing_in_range(b, y, y_limit), expected);
                    }
                }
            }
        }
    }
}
