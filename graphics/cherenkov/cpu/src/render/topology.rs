//! Incremental winding compilation, independent of pixel rows and placement.
//!
//! An indexed treap carries winding sums and visibility. Adjacent pairs own
//! one indexed crossing event each; endpoint and crossing batches update only
//! changed prefixes. The output references original lines, never rounded x
//! intersections, and coalesces intervals until their visibility changes.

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
        clippy::suboptimal_flops,
        reason = "f64 filter falls back to exact i128 on boundary; avoid fma@PLT on targets without FMA"
    )]
    fn compare(self, other: Self, y: i64) -> Ordering {
        let y1 = (y + 1) as f64;
        let xa = (y1 - self.y_f64) * self.slope + self.x_f64;
        let xb = (y1 - other.y_f64) * other.slope + other.x_f64;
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
        // floor(numerator / denominator) in [y, y_limit) iff numerator in
        // [y * denominator, y_limit * denominator) for denominator > 0.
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
        clippy::suboptimal_flops,
        reason = "f64 filter falls back to exact i128 on boundary; avoid fma@PLT on targets without FMA"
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
            let left_lim = (yl - self.y_f64) * self.slope + self.x_f64;
            let right_lim = (yl - other.y_f64) * other.slope + other.x_f64;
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

/// A normalized boundary waiting for its top endpoint. Treap state exists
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
    left: usize,
    right: usize,
    parent: usize,
    previous: usize,
    next: usize,
    priority: u64,
    count: usize,
    sum: i32,
    min: i32,
    max: i32,
    visible: usize,
    incoming: i32,
    dirty: bool,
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

    fn less(&self, a: usize, b: usize) -> bool {
        (self.keys[self.heap[a]], self.heap[a]) < (self.keys[self.heap[b]], self.heap[b])
    }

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

    fn first(&self) -> Option<(i64, usize)> {
        self.heap.first().map(|&i| (self.keys[i], i))
    }
}

#[derive(Default)]
pub struct Sweep {
    nodes: Vec<Node>,
    free: usize,
    pending: Vec<Pending>,
    lines: Vec<((i64, i64, i128), usize)>,
    coincident: Vec<(i64, i32, usize)>,
    live: BinaryHeap<Reverse<(i64, usize)>>,
    endpoints: Vec<(i64, bool, usize)>,
    events: Events,
    root: usize,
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
            + self.pending.capacity() * size_of::<Pending>()
            + self.lines.capacity() * size_of::<((i64, i64, i128), usize)>()
            + self.coincident.capacity() * size_of::<(i64, i32, usize)>()
            + self.live.capacity() * size_of::<Reverse<(i64, usize)>>()
            + self.endpoints.capacity() * size_of::<(i64, bool, usize)>()
            + (self.events.heap.capacity() + self.events.slots.capacity()) * size_of::<usize>()
            + self.events.keys.capacity() * size_of::<i64>()
            + self.output.capacity() * size_of::<Visible>()
    }

    fn add(&mut self, source: usize, top: i64, bottom: i64, weight: i32) {
        self.pending.push(Pending {
            source,
            top,
            bottom,
            weight,
            active: NONE,
        });
    }

    fn activate(&mut self, pending: usize, edges: &[IntegerEdge]) {
        let boundary = self.pending[pending];
        // Keep priorities tied to normalized boundary order, not recycled slots.
        let mut priority = pending as u64 + 1;
        priority = (priority ^ (priority >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        priority = (priority ^ (priority >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        priority ^= priority >> 31;
        let node = Node {
            line: Line::of(edges[boundary.source]).0,
            source: boundary.source,
            bottom: boundary.bottom,
            weight: boundary.weight,
            left: NONE,
            right: NONE,
            parent: NONE,
            previous: NONE,
            next: NONE,
            priority,
            count: 1,
            sum: boundary.weight,
            min: boundary.weight.min(0),
            max: boundary.weight.max(0),
            visible: 0,
            incoming: 0,
            dirty: true,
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
            self.free = self.nodes[slot].left;
            self.nodes[slot] = node;
            slot
        };
        self.pending[pending].active = slot;
        self.insert(slot, boundary.top);
    }

    /// Canonical supporting lines merge coincident winding before the sweep.
    /// Uses `edge.top..edge.bottom` so clipped strip edges keep their exact
    /// supporting lines.
    fn normalize(&mut self, edges: &[IntegerEdge]) {
        self.pending.clear();
        self.lines.clear();
        for (i, &edge) in edges.iter().enumerate() {
            if edge.y0 != edge.y1 && edge.top < edge.bottom {
                self.lines.push((Line::of(edge).0.key(), i));
            }
        }
        self.lines.sort_unstable();
        let mut first = 0;
        while first < self.lines.len() {
            let mut last = first + 1;
            while last < self.lines.len() && self.lines[last].0 == self.lines[first].0 {
                last += 1;
            }
            if last == first + 1 {
                let source = self.lines[first].1;
                let edge = edges[source];
                self.add(source, edge.top, edge.bottom, Line::of(edge).1);
            } else {
                self.coincident.clear();
                self.live.clear();
                for &(_, source) in &self.lines[first..last] {
                    let edge = edges[source];
                    let sign = Line::of(edge).1;
                    self.coincident.push((edge.top, sign, source));
                    self.coincident.push((edge.bottom, -sign, source));
                }
                self.coincident.sort_unstable();
                let (mut at, mut weight) = (0, 0);
                while at < self.coincident.len() {
                    let y = self.coincident[at].0;
                    while at < self.coincident.len() && self.coincident[at].0 == y {
                        let (_, change, source) = self.coincident[at];
                        weight += change;
                        let edge = edges[source];
                        if y == edge.top {
                            self.live.push(Reverse((edge.bottom, source)));
                        }
                        at += 1;
                    }
                    while self.live.peek().is_some_and(|e| e.0.0 <= y) {
                        self.live.pop();
                    }
                    if weight != 0 && at < self.coincident.len() {
                        let source = self
                            .live
                            .peek()
                            .expect("nonzero winding has an active line")
                            .0
                            .1;
                        self.add(source, y, self.coincident[at].0, weight);
                    }
                }
            }
            first = last;
        }
    }

    pub fn compile(&mut self, edges: &[IntegerEdge], rule: FillRule) {
        self.output.clear();
        self.normalize(edges);
        self.endpoints.clear();
        for (i, node) in self.pending.iter().enumerate() {
            self.endpoints.push((node.top, true, i));
            self.endpoints.push((node.bottom, false, i));
        }
        self.endpoints.sort_unstable();
        self.nodes.clear();
        self.free = NONE;
        self.events.reset();
        self.root = NONE;
        let mut endpoint = 0;
        while endpoint < self.endpoints.len() || self.events.first().is_some() {
            let end_y = self.endpoints.get(endpoint).map_or(i64::MAX, |e| e.0);
            let y = self.events.first().map_or(end_y, |e| end_y.min(e.0));
            while endpoint < self.endpoints.len()
                && self.endpoints[endpoint].0 == y
                && !self.endpoints[endpoint].1
            {
                let slot = self.pending[self.endpoints[endpoint].2].active;
                self.remove(slot, y);
                // Removal cancels the slot's event and unlinks every neighbor.
                self.nodes[slot].left = self.free;
                self.free = slot;
                endpoint += 1;
            }
            while let Some((event_y, a)) = self.events.first() {
                if event_y != y {
                    break;
                }
                let b = self.nodes[a].next;
                self.events.set(a, None);
                self.exchange(a, b, y);
            }
            while endpoint < self.endpoints.len() && self.endpoints[endpoint].0 == y {
                self.activate(self.endpoints[endpoint].2, edges);
                endpoint += 1;
            }
            self.refresh(self.root, 0, y, rule);
        }
    }

    fn count(&self, i: usize) -> usize {
        if i == NONE { 0 } else { self.nodes[i].count }
    }
    fn sum(&self, i: usize) -> i32 {
        if i == NONE { 0 } else { self.nodes[i].sum }
    }

    fn pull(&mut self, i: usize) {
        let (l, r, weight) = (
            self.nodes[i].left,
            self.nodes[i].right,
            self.nodes[i].weight,
        );
        let prefix = self.sum(l) + weight;
        let (mut min, mut max) = (prefix.min(0), prefix.max(0));
        let mut visible = usize::from(self.nodes[i].sign != 0);
        if l != NONE {
            min = min.min(self.nodes[l].min);
            max = max.max(self.nodes[l].max);
            visible += self.nodes[l].visible;
            self.nodes[l].parent = i;
        }
        if r != NONE {
            min = min.min(prefix + self.nodes[r].min);
            max = max.max(prefix + self.nodes[r].max);
            visible += self.nodes[r].visible;
            self.nodes[r].parent = i;
        }
        let count = 1 + self.count(l) + self.count(r);
        let sum = prefix + self.sum(r);
        let node = &mut self.nodes[i];
        node.count = count;
        node.sum = sum;
        node.min = min;
        node.max = max;
        node.visible = visible;
        node.dirty = true;
    }

    fn merge(&mut self, a: usize, b: usize) -> usize {
        if a == NONE {
            return b;
        }
        if b == NONE {
            return a;
        }
        if self.nodes[a].priority < self.nodes[b].priority {
            self.nodes[a].right = self.merge(self.nodes[a].right, b);
            self.pull(a);
            a
        } else {
            self.nodes[b].left = self.merge(a, self.nodes[b].left);
            self.pull(b);
            b
        }
    }

    fn split(&mut self, root: usize, count: usize) -> (usize, usize) {
        if root == NONE {
            return (NONE, NONE);
        }
        let left = self.count(self.nodes[root].left);
        let (a, b) = if count <= left {
            let (a, b) = self.split(self.nodes[root].left, count);
            self.nodes[root].left = b;
            self.pull(root);
            (a, root)
        } else {
            let (a, b) = self.split(self.nodes[root].right, count - left - 1);
            self.nodes[root].right = a;
            self.pull(root);
            (root, b)
        };
        if a != NONE {
            self.nodes[a].parent = NONE;
        }
        if b != NONE {
            self.nodes[b].parent = NONE;
        }
        (a, b)
    }

    fn rank(&self, mut i: usize) -> usize {
        let mut rank = self.count(self.nodes[i].left);
        while self.nodes[i].parent != NONE {
            let p = self.nodes[i].parent;
            if self.nodes[p].right == i {
                rank += self.count(self.nodes[p].left) + 1;
            }
            i = p;
        }
        rank
    }

    fn schedule(&mut self, a: usize, y: i64) {
        if a == NONE {
            return;
        }
        let b = self.nodes[a].next;
        let key = if b == NONE {
            None
        } else {
            let y_limit = self.nodes[a].bottom.min(self.nodes[b].bottom);
            self.nodes[a]
                .line
                .crossing_in_range(self.nodes[b].line, y, y_limit)
        };
        self.events.set(a, key);
    }

    fn insert(&mut self, i: usize, y: i64) {
        let (mut cursor, mut rank, mut previous, mut next) = (self.root, 0, NONE, NONE);
        while cursor != NONE {
            if self.nodes[i]
                .line
                .compare(self.nodes[cursor].line, y)
                .is_lt()
            {
                next = cursor;
                cursor = self.nodes[cursor].left;
            } else {
                previous = cursor;
                rank += 1 + self.count(self.nodes[cursor].left);
                cursor = self.nodes[cursor].right;
            }
        }
        self.nodes[i].previous = previous;
        self.nodes[i].next = next;
        if previous != NONE {
            self.nodes[previous].next = i;
        }
        if next != NONE {
            self.nodes[next].previous = i;
        }
        let (a, b) = self.split(self.root, rank);
        let a = self.merge(a, i);
        self.root = self.merge(a, b);
        self.nodes[self.root].parent = NONE;
        self.schedule(previous, y);
        self.schedule(i, y);
    }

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

    fn remove(&mut self, i: usize, y: i64) {
        self.visibility(i, 0, y);
        let (previous, next) = (self.nodes[i].previous, self.nodes[i].next);
        if previous != NONE {
            self.nodes[previous].next = next;
        }
        if next != NONE {
            self.nodes[next].previous = previous;
        }
        self.events.set(i, None);
        let rank = self.rank(i);
        let (a, b) = self.split(self.root, rank);
        let (_, b) = self.split(b, 1);
        self.root = self.merge(a, b);
        if self.root != NONE {
            self.nodes[self.root].parent = NONE;
        }
        self.schedule(previous, y);
    }

    fn exchange(&mut self, a: usize, b: usize, y: i64) {
        let (previous, next) = (self.nodes[a].previous, self.nodes[b].next);
        let rank = self.rank(a);
        let (left, rest) = self.split(self.root, rank);
        let (pair, right) = self.split(rest, 2);
        let (a, b) = self.split(pair, 1);
        let middle = self.merge(b, a);
        let left = self.merge(left, middle);
        self.root = self.merge(left, right);
        self.nodes[self.root].parent = NONE;
        self.nodes[b].previous = previous;
        self.nodes[b].next = a;
        self.nodes[a].previous = b;
        self.nodes[a].next = next;
        if previous != NONE {
            self.nodes[previous].next = b;
        }
        if next != NONE {
            self.nodes[next].previous = a;
        }
        self.schedule(previous, y);
        self.schedule(b, y);
        self.schedule(a, y);
    }

    fn refresh(&mut self, i: usize, incoming: i32, y: i64, rule: FillRule) {
        if i == NONE {
            return;
        }
        let node = &self.nodes[i];
        if !node.dirty && node.incoming == incoming {
            return;
        }
        if node.visible == 0
            && rule == FillRule::NonZero
            && (incoming + node.min > 0 || incoming + node.max < 0)
        {
            self.nodes[i].incoming = incoming;
            self.nodes[i].dirty = false;
            return;
        }
        let (left, right) = (node.left, node.right);
        let before = incoming + self.sum(left);
        let after = before + self.nodes[i].weight;
        self.refresh(left, incoming, y, rule);
        let inside = |w| match rule {
            FillRule::NonZero => w != 0,
            FillRule::EvenOdd => w & 1 != 0,
        };
        self.visibility(i, i32::from(inside(after)) - i32::from(inside(before)), y);
        self.refresh(right, after, y, rule);
        let visible = usize::from(self.nodes[i].sign != 0)
            + if left == NONE {
                0
            } else {
                self.nodes[left].visible
            }
            + if right == NONE {
                0
            } else {
                self.nodes[right].visible
            };
        self.nodes[i].visible = visible;
        self.nodes[i].incoming = incoming;
        self.nodes[i].dirty = false;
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

    #[test]
    fn sweep_respects_clipped_top_and_bottom_intervals() {
        // Two clipped vertical sides of a rectangle whose supporting lines
        // span [0, 100], plus a coincident overlapping segment on the left
        // side clipped to a sub-interval inside [20, 40].
        let mut left = IntegerEdge::new(10 << 16, 0, 10 << 16, 100 << 16);
        left.top = 20 << 16;
        left.bottom = 40 << 16;

        let mut left_coincident = IntegerEdge::new(10 << 16, 100 << 16, 10 << 16, 0);
        left_coincident.top = 25 << 16;
        left_coincident.bottom = 35 << 16;

        let mut right = IntegerEdge::new(30 << 16, 100 << 16, 30 << 16, 0);
        right.top = 20 << 16;
        right.bottom = 40 << 16;

        let mut sweep = Sweep::default();
        sweep.compile(&[left, left_coincident, right], FillRule::NonZero);
        assert!(
            !sweep.output.is_empty(),
            "expected visible intervals inside clipped strip"
        );
        for v in &sweep.output {
            assert!(
                v.top >= 20 << 16 && v.bottom <= 40 << 16 && v.top < v.bottom,
                "visible interval {v:?} escaped clipped range [20, 40]"
            );
        }
        // In [25, 35], `left` (+1) and `left_coincident` (-1) cancel out,
        // leaving visible left edges only on [20, 25] and [35, 40].
        let mut left_intervals: Vec<(i64, i64)> = sweep
            .output
            .iter()
            .filter(|v| v.source == 0 || v.source == 1)
            .map(|v| (v.top, v.bottom))
            .collect();
        left_intervals.sort_unstable();
        assert_eq!(
            left_intervals,
            vec![(20 << 16, 25 << 16), (35 << 16, 40 << 16)]
        );
    }
}
