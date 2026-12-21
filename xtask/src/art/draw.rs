//! Pillow 10.2's aliased shapes: rectangles, polygons, wide lines and the ellipse family.

use super::image::{Gray, Rgba};

/// An image the shapes write into, ink replacing what was there.
pub trait Canvas {
    type Ink: Copy + PartialEq;

    fn size(&self) -> (i32, i32);

    /// Writes one pixel the caller has already clipped.
    fn set(&mut self, x: i32, y: i32, ink: Self::Ink);

    fn point(&mut self, x: i32, y: i32, ink: Self::Ink) {
        let (w, h) = self.size();
        if x >= 0 && x < w && y >= 0 && y < h {
            self.set(x, y, ink);
        }
    }

    fn hline(&mut self, mut x0: i32, y: i32, mut x1: i32, ink: Self::Ink) {
        let (w, h) = self.size();
        if y < 0 || y >= h {
            return;
        }
        if x0 < 0 {
            x0 = 0;
        } else if x0 >= w {
            return;
        }
        if x1 < 0 {
            return;
        } else if x1 >= w {
            x1 = w - 1;
        }
        for x in x0..=x1 {
            self.set(x, y, ink);
        }
    }
}

impl Canvas for Rgba {
    type Ink = [u8; 4];

    fn size(&self) -> (i32, i32) {
        (self.width as i32, self.height as i32)
    }

    fn set(&mut self, x: i32, y: i32, ink: [u8; 4]) {
        self.pixels[y as usize * self.width + x as usize] = ink;
    }
}

impl Canvas for Gray {
    type Ink = u8;

    fn size(&self) -> (i32, i32) {
        (self.width as i32, self.height as i32)
    }

    fn set(&mut self, x: i32, y: i32, ink: u8) {
        self.pixels[y as usize * self.width + x as usize] = ink;
    }
}

/// Draw.c's `ROUND_UP` on a `float`.
fn round_up_f32(f: f32) -> i32 {
    if f >= 0.0 {
        (f + 0.5).floor() as i32
    } else {
        -((f.abs() + 0.5).floor()) as i32
    }
}

/// Draw.c's `ROUND_DOWN` on a `float`.
fn round_down_f32(f: f32) -> i32 {
    if f >= 0.0 {
        (f - 0.5).ceil() as i32
    } else {
        -((f.abs() - 0.5).ceil()) as i32
    }
}

fn round_up_f64(f: f64) -> i32 {
    if f >= 0.0 {
        (f + 0.5).floor() as i32
    } else {
        -((f.abs() + 0.5).floor()) as i32
    }
}

fn round_down_f64(f: f64) -> i32 {
    if f >= 0.0 {
        (f - 0.5).ceil() as i32
    } else {
        -((f.abs() - 0.5).ceil()) as i32
    }
}

fn line<C: Canvas>(canvas: &mut C, mut x0: i32, mut y0: i32, x1: i32, y1: i32, ink: C::Ink) {
    let (mut dx, xs) = if x1 - x0 < 0 {
        (x0 - x1, -1)
    } else {
        (x1 - x0, 1)
    };
    let (mut dy, ys) = if y1 - y0 < 0 {
        (y0 - y1, -1)
    } else {
        (y1 - y0, 1)
    };
    if dx == 0 {
        for _ in 0..dy {
            canvas.point(x0, y0, ink);
            y0 += ys;
        }
    } else if dy == 0 {
        for _ in 0..dx {
            canvas.point(x0, y0, ink);
            x0 += xs;
        }
    } else if dx > dy {
        let n = dx;
        dy += dy;
        let mut e = dy - dx;
        dx += dx;
        for _ in 0..n {
            canvas.point(x0, y0, ink);
            if e >= 0 {
                y0 += ys;
                e -= dx;
            }
            e += dy;
            x0 += xs;
        }
    } else {
        let n = dy;
        dx += dx;
        let mut e = dx - dy;
        dy += dy;
        for _ in 0..n {
            canvas.point(x0, y0, ink);
            if e >= 0 {
                x0 += xs;
                e -= dy;
            }
            e += dx;
            y0 += ys;
        }
    }
}

pub fn rectangle<C: Canvas>(canvas: &mut C, [x0, y0, x1, y1]: [i32; 4], ink: C::Ink) {
    let (mut y0, mut y1) = if y0 > y1 { (y1, y0) } else { (y0, y1) };
    let (_, h) = canvas.size();
    if y0 < 0 {
        y0 = 0;
    } else if y0 >= h {
        return;
    }
    if y1 < 0 {
        return;
    } else if y1 > h {
        y1 = h;
    }
    for y in y0..=y1 {
        canvas.hline(x0, y, x1, ink);
    }
}

pub fn rectangle_outline<C: Canvas>(
    canvas: &mut C,
    [x0, y0, x1, y1]: [i32; 4],
    ink: C::Ink,
    width: i32,
) {
    let (y0, y1) = if y0 > y1 { (y1, y0) } else { (y0, y1) };
    let width = width.max(1);
    for i in 0..width {
        canvas.hline(x0, y0 + i, x1, ink);
        canvas.hline(x0, y1 - i, x1, ink);
        line(canvas, x1 - i, y0 + width, x1 - i, y1 - width + 1, ink);
        line(canvas, x0 + i, y0 + width, x0 + i, y1 - width + 1, ink);
    }
}

#[derive(Clone, Copy)]
struct Edge {
    x0: i32,
    y0: i32,
    xmin: i32,
    ymin: i32,
    xmax: i32,
    ymax: i32,
    dx: f32,
}

impl Edge {
    fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Edge {
            x0,
            y0,
            xmin: x0.min(x1),
            xmax: x0.max(x1),
            ymin: y0.min(y1),
            ymax: y0.max(y1),
            dx: if y0 == y1 {
                0.0
            } else {
                (x1 - x0) as f32 / (y1 - y0) as f32
            },
        }
    }

    fn x_at(&self, y: i32) -> f32 {
        (y - self.y0) as f32 * self.dx + self.x0 as f32
    }
}

/// `polygon_generic` for opaque ink.
fn fill_edges<C: Canvas>(canvas: &mut C, edges: &[Edge], ink: C::Ink) {
    if edges.is_empty() {
        return;
    }
    let (_, h) = canvas.size();
    let mut ymin = h - 1;
    let mut ymax = 0;
    let mut table = Vec::new();
    for edge in edges {
        ymin = ymin.min(edge.ymin);
        ymax = ymax.max(edge.ymax);
        if edge.ymin == edge.ymax {
            canvas.hline(edge.xmin, edge.ymin, edge.xmax, ink);
            continue;
        }
        table.push(*edge);
    }
    ymin = ymin.max(0);
    ymax = ymax.min(h);

    let mut xx = vec![0f32; table.len() * 2];
    for y in ymin..=ymax {
        let mut j = 0;
        for (i, current) in table.iter().enumerate() {
            if y < current.ymin || y > current.ymax {
                continue;
            }
            xx[j] = current.x_at(y);
            j += 1;
            if y == current.ymax && y < ymax {
                xx[j] = xx[j - 1];
                j += 1;
            } else if current.dx != 0.0 && xx[j - 1].round() == xx[j - 1] {
                for (k, other) in table.iter().enumerate().take(i) {
                    if (current.dx > 0.0 && other.dx <= 0.0)
                        || (current.dx < 0.0 && other.dx >= 0.0)
                    {
                        continue;
                    }
                    let joined = (y == current.ymin && y == other.ymin)
                        || (y == current.ymax && y == other.ymax);
                    if joined && xx[j - 1] == other.x_at(y) {
                        let offset = if y == ymax { -1 } else { 1 };
                        let adjacent = current.x_at(y + offset);
                        let adjacent_other = other.x_at(y + offset);
                        xx[k] = if y == current.ymax {
                            if current.dx > 0.0 {
                                adjacent.max(adjacent_other) + 1.0
                            } else {
                                adjacent.min(adjacent_other) - 1.0
                            }
                        } else if current.dx > 0.0 {
                            adjacent.min(adjacent_other)
                        } else {
                            adjacent.max(adjacent_other) + 1.0
                        };
                        break;
                    }
                }
            }
        }
        xx[..j].sort_by(f32::total_cmp);
        for pair in xx[..j].as_chunks::<2>().0 {
            canvas.hline(round_up_f32(pair[0]), y, round_down_f32(pair[1]), ink);
        }
    }
}

/// `ImagingDrawPolygon` with `fill`.
pub fn polygon<C: Canvas>(canvas: &mut C, points: &[(i32, i32)], ink: C::Ink) {
    let mut edges: Vec<Edge> = Vec::with_capacity(points.len());
    let count = points.len();
    if count == 0 {
        return;
    }
    for i in 0..count - 1 {
        let (x0, y0) = points[i];
        let (x1, y1) = points[i + 1];
        if y0 == y1 && i != 0 && y0 == points[i - 1].1 {
            let previous_x = points[i - 1].0;
            if let Some(last) = edges.last_mut() {
                if x1 > x0 && x0 > previous_x {
                    last.xmax = x1;
                    continue;
                } else if x1 < x0 && x0 < previous_x {
                    last.xmin = x1;
                    continue;
                }
            }
        }
        edges.push(Edge::new(x0, y0, x1, y1));
    }
    let (xl, yl) = points[count - 1];
    if (xl, yl) != points[0] {
        edges.push(Edge::new(xl, yl, points[0].0, points[0].1));
    }
    fill_edges(canvas, &edges, ink);
}

/// `ImagingDrawWideLine`, for a width above one.
pub fn wide_line<C: Canvas>(canvas: &mut C, [x0, y0, x1, y1]: [i32; 4], ink: C::Ink, width: i32) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    if dx == 0 && dy == 0 {
        canvas.point(x0, y0, ink);
        return;
    }
    let big = f64::from(dx).hypot(f64::from(dy));
    let small = f64::from(width - 1) / 2.0;
    let ratio_max = f64::from(round_up_f64(small)) / big;
    let ratio_min = f64::from(round_down_f64(small)) / big;
    let dxmin = round_down_f64(ratio_min * f64::from(dy));
    let dxmax = round_down_f64(ratio_max * f64::from(dy));
    let dymin = round_down_f64(ratio_min * f64::from(dx));
    let dymax = round_down_f64(ratio_max * f64::from(dx));
    let v = [
        (x0 - dxmin, y0 + dymax),
        (x1 - dxmin, y1 + dymax),
        (x1 + dxmax, y1 - dymin),
        (x0 + dxmax, y0 - dymin),
    ];
    let edges: Vec<Edge> = (0..4)
        .map(|i| {
            let (a, b) = (v[i], v[(i + 1) % 4]);
            Edge::new(a.0, a.1, b.0, b.1)
        })
        .collect();
    fill_edges(canvas, &edges, ink);
}

/// One quarter of an ellipse on a grid of step two, as Draw.c's `quarter_state` walks it.
struct Quarter {
    cx: i32,
    cy: i32,
    ex: i32,
    ey: i32,
    a2: i64,
    b2: i64,
    a2b2: i64,
    finished: bool,
}

impl Quarter {
    fn new(a: i32, b: i32) -> Self {
        let (a2, b2) = (i64::from(a) * i64::from(a), i64::from(b) * i64::from(b));
        Quarter {
            cx: a,
            cy: b % 2,
            ex: a % 2,
            ey: b,
            a2,
            b2,
            a2b2: a2 * b2,
            finished: a < 0 || b < 0,
        }
    }

    fn delta(&self, x: i64, y: i64) -> i64 {
        (self.a2 * y * y + self.b2 * x * x - self.a2b2).abs()
    }

    fn next(&mut self) -> Option<(i32, i32)> {
        if self.finished {
            return None;
        }
        let point = (self.cx, self.cy);
        if self.cx == self.ex && self.cy == self.ey {
            self.finished = true;
        } else {
            let mut nx = self.cx;
            let mut ny = self.cy + 2;
            let mut ndelta = self.delta(i64::from(nx), i64::from(ny));
            if nx > 1 {
                let newdelta = self.delta(i64::from(self.cx - 2), i64::from(self.cy + 2));
                if ndelta > newdelta {
                    nx = self.cx - 2;
                    ny = self.cy + 2;
                    ndelta = newdelta;
                }
                let newdelta = self.delta(i64::from(self.cx - 2), i64::from(self.cy));
                if ndelta > newdelta {
                    nx = self.cx - 2;
                    ny = self.cy;
                }
            }
            self.cx = nx;
            self.cy = ny;
        }
        Some(point)
    }
}

/// Draw.c's `ellipse_state`: the horizontal segments of a ring of width `w`, on the step-two grid.
struct Ellipse {
    outer: Quarter,
    inner: Quarter,
    py: i32,
    pl: i32,
    pr: i32,
    buffer: Vec<(i32, i32, i32)>,
    finished: bool,
    leftmost: i32,
}

impl Ellipse {
    fn new(a: i32, b: i32, w: i32) -> Self {
        let mut outer = Quarter::new(a, b);
        let leftmost = a % 2;
        let first = if w < 1 { None } else { outer.next() };
        let mut ellipse = Ellipse {
            outer,
            inner: Quarter::new(-1, -1),
            py: 0,
            pl: leftmost,
            pr: 0,
            buffer: Vec::with_capacity(4),
            finished: first.is_none(),
            leftmost,
        };
        if let Some((pr, py)) = first {
            ellipse.pr = pr;
            ellipse.py = py;
            ellipse.inner = Quarter::new(a - 2 * (w - 1), b - 2 * (w - 1));
        }
        ellipse
    }

    fn next(&mut self) -> Option<(i32, i32, i32)> {
        if self.buffer.is_empty() {
            if self.finished {
                return None;
            }
            let y = self.py;
            let mut l = self.pl;
            let r = self.pr;
            let mut outer = None;
            while let Some((cx, cy)) = self.outer.next() {
                if cy > y {
                    outer = Some((cx, cy));
                    break;
                }
            }
            match outer {
                None => self.finished = true,
                Some((cx, cy)) => {
                    self.pr = cx;
                    self.py = cy;
                }
            }
            let mut inner = None;
            while let Some((cx, cy)) = self.inner.next() {
                if cy > y {
                    inner = Some(cx);
                    break;
                }
                l = cx;
            }
            self.pl = inner.unwrap_or(self.leftmost);

            if (l > 0 || l < r) && y > 0 {
                self.buffer.push((if l == 0 { 2 } else { l }, y, r));
            }
            if y > 0 {
                self.buffer.push((-r, y, -l));
            }
            if l > 0 || l < r {
                self.buffer.push((if l == 0 { 2 } else { l }, -y, r));
            }
            self.buffer.push((-r, -y, -l));
        }
        self.buffer.pop()
    }
}

#[derive(Clone, Debug)]
enum Clip {
    Plane { a: f64, b: f64, c: f64 },
    And(Box<Clip>, Box<Clip>),
    Or(Box<Clip>, Box<Clip>),
}

impl Clip {
    fn plane(a: f64, b: f64, c: f64) -> Box<Clip> {
        Box::new(Clip::Plane { a, b, c })
    }

    fn transpose(&mut self) {
        match self {
            Clip::Plane { a, b, .. } => std::mem::swap(a, b),
            Clip::And(l, r) | Clip::Or(l, r) => {
                l.transpose();
                r.transpose();
            }
        }
    }

    /// `clip_tree_do_clip`: segment ends as `(x, +1 opens / -1 closes)`, sorted by x.
    fn clip(&self, x0: i32, y: i32, x1: i32) -> Vec<(i32, i8)> {
        match self {
            Clip::Plane { a, b, c } => {
                let (mut x0, mut x1) = (x0, x1);
                let eps = 1e-9;
                let yf = f64::from(y);
                if a.abs() < eps {
                    if b * yf + c < -eps {
                        x0 = 1;
                        x1 = 0;
                    }
                } else {
                    let ix = -(b * yf + c) / a;
                    if a * f64::from(x0) + b * yf + c < eps {
                        x0 = f64::from(x0).max(ix).round() as i32;
                    }
                    if a * f64::from(x1) + b * yf + c < eps {
                        x1 = f64::from(x1).min(ix).round() as i32;
                    }
                }
                if x0 <= x1 {
                    vec![(x0, 1), (x1, -1)]
                } else {
                    Vec::new()
                }
            }
            Clip::And(l, r) | Clip::Or(l, r) => {
                let and = matches!(self, Clip::And(..));
                let first = l.clip(x0, y, x1);
                let second = r.clip(x0, y, x1);
                let (mut i, mut j) = (0, 0);
                let (mut k1, mut k2) = (0i32, 0i32);
                let mut out: Vec<(i32, i8)> = Vec::new();
                while i < first.len() || j < second.len() {
                    let take_first = j >= second.len()
                        || (i < first.len()
                            && (first[i].0 < second[j].0
                                || (first[i].0 == second[j].0 && first[i].1 > second[j].1)));
                    let event = if take_first {
                        k1 += i32::from(first[i].1);
                        i += 1;
                        first[i - 1]
                    } else {
                        k2 += i32::from(second[j].1);
                        j += 1;
                        second[j - 1]
                    };
                    let tail = out.last().map(|e| e.1);
                    let keep = if and {
                        (event.1 == 1 && tail != Some(1) && k1 > 0 && k2 > 0)
                            || (event.1 == -1 && tail == Some(1) && (k1 == 0 || k2 == 0))
                    } else {
                        (event.1 == 1 && tail != Some(1)) || (event.1 == -1 && k1 == 0 && k2 == 0)
                    };
                    if keep {
                        out.push(event);
                    }
                }
                out
            }
        }
    }
}

/// Draw.c's `normalize_angles`: `0 <= start < 360` and `start <= end <= start + 360`.
fn normalize_angles(start: &mut f32, end: &mut f32) {
    if *end - *start >= 360.0 {
        *start = 0.0;
        *end = 360.0;
    } else {
        let al = if *start < 0.0 {
            360.0 - f64::from(-*start) % 360.0
        } else {
            f64::from(*start)
        };
        *start = (al % 360.0) as f32;
        let span = if *end < *start {
            360.0 - f64::from(*start - *end) % 360.0
        } else {
            f64::from(*end - *start)
        };
        *end = (f64::from(*start) + span % 360.0) as f32;
    }
}

fn radians(degrees: f32, per: f64) -> f64 {
    f64::from(degrees) * std::f64::consts::PI / per
}

/// `arc_init`: an arc whose caps are square to the curve.
fn arc_clip(a: i32, b: i32, mut al: f32, mut ar: f32) -> Option<Box<Clip>> {
    if a < b {
        let mut root = arc_clip(b, a, 90.0 - ar, 90.0 - al);
        if let Some(root) = root.as_mut() {
            root.transpose();
        }
        return root;
    }
    normalize_angles(&mut al, &mut ar);
    if ar == al + 360.0 {
        return None;
    }
    let (fa, fb) = (f64::from(a), f64::from(b));
    let lc = Clip::plane(
        -fa * radians(al, 180.0).sin(),
        fb * radians(al, 180.0).cos(),
        f64::from(a * a - b * b) * radians(al, 90.0).sin() / 2.0,
    );
    let rc = Clip::plane(
        fa * radians(ar, 180.0).sin(),
        -fb * radians(ar, 180.0).cos(),
        f64::from(b * b - a * a) * radians(ar, 90.0).sin() / 2.0,
    );
    let combine = |l, r| {
        if ar - al < 180.0 {
            Box::new(Clip::And(l, r))
        } else {
            Box::new(Clip::Or(l, r))
        }
    };
    let half_turns = |angle: f32| (angle / 180.0) as i32;
    Some(
        if f64::from(al) % 180.0 == 0.0 || f64::from(ar) % 180.0 == 0.0 {
            combine(lc, rc)
        } else if (half_turns(al) + half_turns(ar)) % 2 == 1 {
            let side = |angle: f32| {
                if half_turns(angle) % 2 == 0 {
                    1.0
                } else {
                    -1.0
                }
            };
            Box::new(Clip::Or(
                Box::new(Clip::And(Clip::plane(0.0, side(al), 0.0), lc)),
                Box::new(Clip::And(Clip::plane(0.0, side(ar), 0.0), rc)),
            ))
        } else {
            let side = if !(180.0..=540.0).contains(&ar) {
                1.0
            } else {
                -1.0
            };
            combine(combine(lc, rc), Clip::plane(0.0, side, 0.0))
        },
    )
}

/// `pie_init`.
fn pie_clip(a: i32, b: i32, al: f32, ar: f32) -> Option<Box<Clip>> {
    let (fa, fb) = (f64::from(a), f64::from(b));
    let xl = fa * radians(al, 180.0).cos();
    let xr = fa * radians(ar, 180.0).cos();
    let yl = fb * radians(al, 180.0).sin();
    let yr = fb * radians(ar, 180.0).sin();
    let lc = Clip::plane(-yl, xl, 0.0);
    let rc = Clip::plane(yr, -xr, 0.0);
    let mut root = if ar - al < 180.0 {
        Box::new(Clip::And(lc, rc))
    } else {
        Box::new(Clip::Or(lc, rc))
    };
    if ar - al < 90.0 {
        root = Box::new(Clip::And(
            root,
            Clip::plane((xl + xr) / 2.0, (yl + yr) / 2.0, 0.0),
        ));
    }
    Some(root)
}

/// `clipEllipseNew`: the segments of a ring of width `w` that survive `clip`.
fn clipped_ellipse<C: Canvas>(
    canvas: &mut C,
    [x0, y0, x1, y1]: [i32; 4],
    w: i32,
    clip: impl Fn(i32, i32) -> Option<Box<Clip>>,
    ink: C::Ink,
) {
    let a = x1 - x0;
    let b = y1 - y0;
    if a < 0 || b < 0 {
        return;
    }
    let root = clip(a, b);
    let mut ellipse = Ellipse::new(a, b, w);
    while let Some((sx0, sy, sx1)) = ellipse.next() {
        let events = match &root {
            None => vec![(sx0, 1), (sx1, -1)],
            Some(root) => root.clip(sx0, sy, sx1),
        };
        for pair in events.as_chunks::<2>().0 {
            canvas.hline(
                x0 + (pair[0].0 + a) / 2,
                y0 + (sy + b) / 2,
                x0 + (pair[1].0 + a) / 2,
                ink,
            );
        }
    }
}

/// `ellipseNew`.
pub fn ellipse<C: Canvas>(
    canvas: &mut C,
    [x0, y0, x1, y1]: [i32; 4],
    ink: C::Ink,
    fill: bool,
    width: i32,
) {
    let a = x1 - x0;
    let b = y1 - y0;
    if a < 0 || b < 0 {
        return;
    }
    let mut ellipse = Ellipse::new(a, b, if fill { a + b } else { width });
    while let Some((sx0, sy, sx1)) = ellipse.next() {
        canvas.hline(
            x0 + (sx0 + a) / 2,
            y0 + (sy + b) / 2,
            x0 + (sx1 + a) / 2,
            ink,
        );
    }
}

/// `ImagingDrawPieslice` with `fill`.
pub fn pieslice<C: Canvas>(
    canvas: &mut C,
    xy: [i32; 4],
    mut start: f32,
    mut end: f32,
    ink: C::Ink,
) {
    normalize_angles(&mut start, &mut end);
    if start + 360.0 == end {
        ellipse(canvas, xy, ink, true, 0);
        return;
    }
    if start == end {
        return;
    }
    let width = xy[2] + xy[3] - xy[0] - xy[1];
    clipped_ellipse(canvas, xy, width, |a, b| pie_clip(a, b, start, end), ink);
}

/// `ImagingDrawArc`.
pub fn arc<C: Canvas>(
    canvas: &mut C,
    xy: [i32; 4],
    mut start: f32,
    mut end: f32,
    ink: C::Ink,
    width: i32,
) {
    normalize_angles(&mut start, &mut end);
    if start + 360.0 == end {
        ellipse(canvas, xy, ink, false, width);
        return;
    }
    if start == end {
        return;
    }
    clipped_ellipse(canvas, xy, width, |a, b| arc_clip(a, b, start, end), ink);
}

/// `ImageDraw.rounded_rectangle` with all four corners rounded.
pub fn rounded_rectangle<C: Canvas>(
    canvas: &mut C,
    [x0, y0, x1, y1]: [i32; 4],
    radius: i32,
    fill: Option<C::Ink>,
    outline: Option<C::Ink>,
    width: i32,
) {
    let xy = [x0, y0, x1, y1];
    let mut d = radius * 2;
    let full_x = d >= x1 - x0 - 1;
    if full_x {
        d = x1 - x0;
    }
    let full_y = d >= y1 - y0 - 1;
    if full_y {
        d = y1 - y0;
    }
    if full_x && full_y {
        if let Some(fill) = fill {
            ellipse(canvas, xy, fill, true, 0);
        }
        if let Some(ink) = outline.filter(|ink| Some(*ink) != fill && width != 0) {
            ellipse(canvas, xy, ink, false, width);
        }
        return;
    }
    if d == 0 {
        if let Some(fill) = fill {
            rectangle(canvas, xy, fill);
        }
        if let Some(ink) = outline.filter(|ink| Some(*ink) != fill && width != 0) {
            rectangle_outline(canvas, xy, ink, width);
        }
        return;
    }

    let r = d / 2;
    let parts: Vec<([i32; 4], f32, f32)> = if full_x {
        vec![
            ([x0, y0, x0 + d, y0 + d], 180.0, 360.0),
            ([x0, y1 - d, x0 + d, y1], 0.0, 180.0),
        ]
    } else if full_y {
        vec![
            ([x0, y0, x0 + d, y0 + d], 90.0, 270.0),
            ([x1 - d, y0, x1, y0 + d], 270.0, 90.0),
        ]
    } else {
        vec![
            ([x0, y0, x0 + d, y0 + d], 180.0, 270.0),
            ([x1 - d, y0, x1, y0 + d], 270.0, 360.0),
            ([x1 - d, y1 - d, x1, y1], 0.0, 90.0),
            ([x0, y1 - d, x0 + d, y1], 90.0, 180.0),
        ]
    };

    if let Some(fill) = fill {
        for (box_, start, end) in &parts {
            pieslice(canvas, *box_, *start, *end, fill);
        }
        if full_x {
            rectangle(canvas, [x0, y0 + r + 1, x1, y1 - r - 1], fill);
        } else {
            rectangle(canvas, [x0 + r + 1, y0, x1 - r - 1, y1], fill);
        }
        if !full_x && !full_y {
            rectangle(canvas, [x0, y0 + r + 1, x0 + r, y1 - r - 1], fill);
            rectangle(canvas, [x1 - r, y0 + r + 1, x1, y1 - r - 1], fill);
        }
    }
    if let Some(ink) = outline.filter(|ink| Some(*ink) != fill && width != 0) {
        for (box_, start, end) in &parts {
            arc(canvas, *box_, *start, *end, ink, width);
        }
        if !full_x {
            rectangle(canvas, [x0 + r + 1, y0, x1 - r - 1, y0 + width - 1], ink);
            rectangle(canvas, [x0 + r + 1, y1 - width + 1, x1 - r - 1, y1], ink);
        }
        if !full_y {
            rectangle(canvas, [x0, y0 + r + 1, x0 + width - 1, y1 - r - 1], ink);
            rectangle(canvas, [x1 - width + 1, y0 + r + 1, x1, y1 - r - 1], ink);
        }
    }
}
