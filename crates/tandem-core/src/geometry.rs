//! Screen geometry in physical pixels.
//!
//! Tandem performs all geometry in the virtual-desktop coordinate space. On
//! Windows this is the bounding box returned by `GetSystemMetrics` when the
//! process is per-monitor DPI aware v2. Never mix logical (DIP) and physical
//! pixels here.

use serde::{Deserialize, Serialize};

/// A point in virtual-desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Point {
    /// Horizontal coordinate. May be negative on multi-monitor setups.
    pub x: i32,
    /// Vertical coordinate. May be negative on multi-monitor setups.
    pub y: i32,
}

impl Point {
    /// Construct a point.
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

/// A rectangle in virtual-desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Rect {
    /// Left edge (inclusive).
    pub x: i32,
    /// Top edge (inclusive).
    pub y: i32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Rect {
    /// Construct a rectangle.
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Left edge (inclusive).
    pub const fn left(&self) -> i32 {
        self.x
    }

    /// Top edge (inclusive).
    pub const fn top(&self) -> i32 {
        self.y
    }

    /// Right edge (exclusive).
    pub const fn right(&self) -> i32 {
        let value = self.x as i64 + self.width as i64;
        if value > i32::MAX as i64 {
            i32::MAX
        } else if value < i32::MIN as i64 {
            i32::MIN
        } else {
            value as i32
        }
    }

    /// Bottom edge (exclusive).
    pub const fn bottom(&self) -> i32 {
        let value = self.y as i64 + self.height as i64;
        if value > i32::MAX as i64 {
            i32::MAX
        } else if value < i32::MIN as i64 {
            i32::MIN
        } else {
            value as i32
        }
    }

    /// Rightmost addressable pixel.
    pub const fn right_inclusive(&self) -> i32 {
        let right = self.right();
        if right > self.x {
            right - 1
        } else {
            self.x
        }
    }

    /// Bottommost addressable pixel.
    pub const fn bottom_inclusive(&self) -> i32 {
        let bottom = self.bottom();
        if bottom > self.y {
            bottom - 1
        } else {
            self.y
        }
    }

    /// Whether the rectangle has a positive area.
    pub const fn is_non_empty(&self) -> bool {
        self.width > 0 && self.height > 0
    }

    /// Whether a point lies inside the rectangle (right/bottom exclusive).
    pub fn contains(&self, p: Point) -> bool {
        self.is_non_empty()
            && p.x >= self.left()
            && p.x < self.right()
            && p.y >= self.top()
            && p.y < self.bottom()
    }

    /// Center point, rounded down.
    pub fn center(&self) -> Point {
        Point::new(
            self.x.saturating_add(self.width as i32 / 2),
            self.y.saturating_add(self.height as i32 / 2),
        )
    }

    /// Inset the rectangle by `px` on each side, clamping to an empty rect.
    pub fn inset(&self, px: u32) -> Rect {
        let dx = px.min(self.width / 2);
        let dy = px.min(self.height / 2);
        Rect::new(
            self.x.saturating_add(dx as i32),
            self.y.saturating_add(dy as i32),
            self.width.saturating_sub(dx * 2),
            self.height.saturating_sub(dy * 2),
        )
    }

    /// Bounding box of two rectangles. Empty rectangles are ignored.
    pub fn union(&self, other: &Rect) -> Rect {
        match (self.is_non_empty(), other.is_non_empty()) {
            (false, false) => Rect::default(),
            (true, false) => *self,
            (false, true) => *other,
            (true, true) => {
                let left = self.left().min(other.left());
                let top = self.top().min(other.top());
                let right = self.right().max(other.right());
                let bottom = self.bottom().max(other.bottom());
                let width = (right as i64 - left as i64).clamp(0, u32::MAX as i64) as u32;
                let height = (bottom as i64 - top as i64).clamp(0, u32::MAX as i64) as u32;
                Rect::new(left, top, width, height)
            }
        }
    }

    /// Intersection of two rectangles.
    ///
    /// Returns an empty rectangle when either input is empty or they do not
    /// overlap. Used to keep a peer-provided edge inside the layout the peer
    /// reported before it reaches any arithmetic.
    pub fn intersect(&self, other: &Rect) -> Rect {
        if !self.is_non_empty() || !other.is_non_empty() {
            return Rect::default();
        }
        let left = self.left().max(other.left());
        let top = self.top().max(other.top());
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= left || bottom <= top {
            return Rect::default();
        }
        Rect::new(
            left,
            top,
            (right as i64 - left as i64).clamp(0, u32::MAX as i64) as u32,
            (bottom as i64 - top as i64).clamp(0, u32::MAX as i64) as u32,
        )
    }

    /// Clamp a point into this rectangle, tolerating degenerate rectangles.
    pub fn clamp_point(&self, point: Point) -> Point {
        let (min_x, max_x) = if self.right_inclusive() >= self.left() {
            (self.left(), self.right_inclusive())
        } else {
            (self.left(), self.left())
        };
        let (min_y, max_y) = if self.bottom_inclusive() >= self.top() {
            (self.top(), self.bottom_inclusive())
        } else {
            (self.top(), self.top())
        };
        Point::new(point.x.clamp(min_x, max_x), point.y.clamp(min_y, max_y))
    }
}

/// A side of a screen or virtual desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    /// Left side.
    Left,
    /// Right side.
    Right,
    /// Top side.
    Top,
    /// Bottom side.
    Bottom,
}

impl Edge {
    /// The edge on the opposite side.
    pub const fn opposite(self) -> Edge {
        match self {
            Edge::Left => Edge::Right,
            Edge::Right => Edge::Left,
            Edge::Top => Edge::Bottom,
            Edge::Bottom => Edge::Top,
        }
    }
}

/// One monitor as reported by the platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    /// Platform-specific stable id (HMONITOR value on Windows).
    pub id: u32,
    /// Left edge in virtual-desktop pixels.
    pub x: i32,
    /// Top edge in virtual-desktop pixels.
    pub y: i32,
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
    /// Whether this is the primary display.
    pub primary: bool,
    /// Effective DPI (96 = 100%).
    pub dpi: u32,
}

impl DisplayInfo {
    /// Rectangle occupied by this display.
    pub fn rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.width, self.height)
    }

    /// Reject absurd values before they reach geometry or `clamp`.
    ///
    /// Limits are deliberately generous (16K wide, ±1M offset) but small
    /// enough to keep every arithmetic operation in range.
    pub fn is_sane(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.width <= 16_384
            && self.height <= 16_384
            && self.x.unsigned_abs() <= 1 << 20
            && self.y.unsigned_abs() <= 1 << 20
            && (48..=480).contains(&self.dpi)
    }
}

/// Validate a peer-provided monitor list before using it.
///
/// A malicious or buggy peer must never be able to trigger an overflow or a
/// `clamp(min > max)` panic in the capture code.
pub fn validated_bounds(displays: &[DisplayInfo]) -> Option<Rect> {
    if displays.is_empty() || displays.len() > 16 || displays.iter().any(|d| !d.is_sane()) {
        return None;
    }
    virtual_bounds(displays)
}

/// Bounding box of all displays.
pub fn virtual_bounds(displays: &[DisplayInfo]) -> Option<Rect> {
    let mut iter = displays.iter().filter(|d| d.width > 0 && d.height > 0);
    let first = iter.next()?.rect();
    Some(iter.fold(first, |acc, d| acc.union(&d.rect())))
}

/// Whether `pos` is touching `edge` of `bounds` within `margin` pixels.
///
/// The margin is clamped to half of the relevant dimension so a margin never
/// makes the whole screen count as an edge.
pub fn edge_hit(pos: Point, bounds: Rect, edge: Edge, margin: u32) -> bool {
    if !bounds.is_non_empty() || !bounds.contains(pos) {
        return false;
    }
    match edge {
        Edge::Left => {
            let m = margin.min(bounds.width / 2);
            pos.x <= bounds.left().saturating_add(m as i32)
        }
        Edge::Right => {
            let m = margin.min(bounds.width / 2);
            pos.x >= bounds.right_inclusive().saturating_sub(m as i32)
        }
        Edge::Top => {
            let m = margin.min(bounds.height / 2);
            pos.y <= bounds.top().saturating_add(m as i32)
        }
        Edge::Bottom => {
            let m = margin.min(bounds.height / 2);
            pos.y >= bounds.bottom_inclusive().saturating_sub(m as i32)
        }
    }
}

/// Map a coordinate from one range onto another, clamping to the target.
///
/// Used to preserve the relative position when crossing screens of different
/// sizes. Returns the target minimum when either range is degenerate.
pub fn map_coord(value: i32, from_min: i32, from_max: i32, to_min: i32, to_max: i32) -> i32 {
    if from_max <= from_min || to_max <= to_min {
        return to_min;
    }
    let value = value.clamp(from_min, from_max) as i64;
    // Span arithmetic in i64: two opposing extremes of the virtual desktop
    // differ by more than i32::MAX and used to overflow.
    let from_span = from_max as i64 - from_min as i64;
    let to_span = to_max as i64 - to_min as i64;
    let offset = ((value - from_min as i64) * to_span / from_span)
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    to_min.saturating_add(offset)
}

/// Effective DPI of the display at `edge` (the outermost one).
///
/// This answers "which display is on the far side" and describes the display
/// whose outer border the cursor enters on the receiving machine. When the edge
/// rectangle is not the outermost boundary (top/bottom handoff uses the primary
/// monitor) use [`dpi_for_rect`] instead.
///
/// Note that [`map_coord_scaled`] maps proportions: the DPI of both ends
/// cancels out, so this value only matters for describing the entry display and
/// for integer truncation. It is not an absolute-DIP correction.
pub fn edge_dpi(displays: &[DisplayInfo], edge: Edge) -> u32 {
    let picked = match edge {
        Edge::Left => displays.iter().min_by_key(|display| display.x),
        Edge::Right => displays
            .iter()
            .max_by_key(|display| display.x + display.width as i32),
        Edge::Top => displays.iter().min_by_key(|display| display.y),
        Edge::Bottom => displays
            .iter()
            .max_by_key(|display| display.y + display.height as i32),
    };
    picked.map(|display| display.dpi.max(96)).unwrap_or(96)
}

/// Effective DPI of the display that owns most of `rect`.
///
/// The edge sent to the peer is not always the outermost boundary of the
/// virtual desktop: for a top/bottom handoff it is the primary monitor, and a
/// second monitor may sit further out. [`edge_dpi`] would then describe a
/// different rectangle, so scaling must be anchored to the display that
/// actually owns the edge.
///
/// This does not change the proportional mapping (see [`map_coord_scaled`]): it
/// keeps the reported scale tied to the correct monitor, which matters for
/// diagnostics and for any future absolute-DIP arithmetic.
///
/// Falls back to the display containing `rect`'s centre, then to 96.
pub fn dpi_for_rect(displays: &[DisplayInfo], rect: Rect) -> u32 {
    owning_display(displays, rect)
        .map(|display| display.dpi.max(96))
        .unwrap_or(96)
}

/// Hit-test bounds for a visible edge.
///
/// The visible edge excludes the taskbar, but the cursor is clamped by the OS
/// to the physical screen border: a quick flip to the bottom of the screen
/// lands on the taskbar and can skip a two-pixel band above it entirely.
/// Callers test the visible rect **and** these bounds; the visible rect keeps
/// the drag strip and the return/rearm behaviour, these bounds make the
/// physical border reachable.
///
/// Returns `visible` unchanged when it is empty or no display overlaps it.
pub fn edge_hit_bounds(visible: Rect, displays: &[DisplayInfo], edge: Edge) -> Rect {
    if !visible.is_non_empty() {
        return visible;
    }
    let Some(display) = owning_display(displays, visible).map(DisplayInfo::rect) else {
        return visible;
    };
    // Extend only along the edge's own axis; the cross axis already covers the
    // whole visible span.
    let (left, top, right, bottom) = match edge {
        Edge::Left => (
            display.left().min(visible.left()),
            visible.top(),
            visible.right(),
            visible.bottom(),
        ),
        Edge::Right => (
            visible.left(),
            visible.top(),
            display.right().max(visible.right()),
            visible.bottom(),
        ),
        Edge::Top => (
            visible.left(),
            display.top().min(visible.top()),
            visible.right(),
            visible.bottom(),
        ),
        Edge::Bottom => (
            visible.left(),
            visible.top(),
            visible.right(),
            display.bottom().max(visible.bottom()),
        ),
    };
    if right <= left || bottom <= top {
        return visible;
    }
    Rect::new(
        left,
        top,
        (right as i64 - left as i64).clamp(0, u32::MAX as i64) as u32,
        (bottom as i64 - top as i64).clamp(0, u32::MAX as i64) as u32,
    )
}

/// Validate a peer-provided `Layout.edge` and clamp it to that peer's desktop.
///
/// A strict "the border must equal the desktop border" test cannot be used: a
/// v4 visible edge deliberately stops at the taskbar, and a top/bottom edge is
/// one monitor's border, not the desktop's. The checks below reject rectangles
/// that cannot be a visible border of `side`:
///
/// 1. after clipping to `bounds` it must be non-empty;
/// 2. it must cover at least one whole monitor on the cross axis, because that
///    is the span the entry coordinate is mapped through;
/// 3. it must hug that monitor's border on the claimed side. A quarter of the
///    monitor is far more than any taskbar and far less than a rectangle in the
///    middle of the screen.
///
/// Returns `None` when the value is unusable; the caller then falls back to the
/// whole virtual desktop, so a buggy peer cannot move the cursor through an
/// arbitrary sliver.
pub fn validated_edge(
    bounds: Rect,
    displays: &[DisplayInfo],
    edge: Rect,
    side: Edge,
) -> Option<Rect> {
    let clamped = bounds.intersect(&edge);
    if !clamped.is_non_empty() {
        return None;
    }
    let mut nearest: Option<(i64, i64)> = None;
    for display in displays {
        let rect = display.rect();
        let covers = match side {
            Edge::Left | Edge::Right => {
                clamped.top() <= rect.top() && clamped.bottom() >= rect.bottom()
            }
            Edge::Top | Edge::Bottom => {
                clamped.left() <= rect.left() && clamped.right() >= rect.right()
            }
        };
        if !covers {
            continue;
        }
        let (gap, span) = match side {
            Edge::Left => (
                clamped.left() as i64 - rect.left() as i64,
                rect.width as i64,
            ),
            Edge::Right => (
                rect.right() as i64 - clamped.right() as i64,
                rect.width as i64,
            ),
            Edge::Top => (clamped.top() as i64 - rect.top() as i64, rect.height as i64),
            Edge::Bottom => (
                rect.bottom() as i64 - clamped.bottom() as i64,
                rect.height as i64,
            ),
        };
        if nearest.map(|(best, _)| gap < best).unwrap_or(true) {
            nearest = Some((gap, span));
        }
    }
    let (gap, span) = nearest?;
    if span <= 0 || gap > span / 4 {
        return None;
    }
    Some(clamped)
}

/// Display with the largest overlap with `rect`, then the one containing its
/// centre.
fn owning_display(displays: &[DisplayInfo], rect: Rect) -> Option<&DisplayInfo> {
    let mut best: Option<(u64, &DisplayInfo)> = None;
    for display in displays {
        let area = overlap_area(rect, display.rect());
        if area == 0 {
            continue;
        }
        if best.map(|(best_area, _)| area > best_area).unwrap_or(true) {
            best = Some((area, display));
        }
    }
    if let Some((_, display)) = best {
        return Some(display);
    }
    let center = rect.center();
    displays
        .iter()
        .find(|display| display.rect().contains(center))
}

/// Overlapping area of two rectangles in square pixels; `0` when disjoint.
fn overlap_area(a: Rect, b: Rect) -> u64 {
    if !a.is_non_empty() || !b.is_non_empty() {
        return 0;
    }
    let width = (a.right().min(b.right()) as i64 - a.left().max(b.left()) as i64).max(0);
    let height = (a.bottom().min(b.bottom()) as i64 - a.top().max(b.top()) as i64).max(0);
    width as u64 * height as u64
}

/// Map a coordinate between ranges with different DPI scales.
///
/// The result is **proportional**: both spans are converted through their own
/// DPI before the fraction is taken, so the two DPI factors cancel and the
/// output equals [`map_coord`] up to integer truncation. That is intentional
/// and is pinned by `scaled_mapping_preserves_the_plain_proportional_mapping`:
/// a handoff keeps the perceived fraction of the edge, and a single DPI value
/// per side cannot describe a composite edge spanning monitors with different
/// scaling (that would need per-display segmentation).
pub fn map_coord_scaled(
    value: i32,
    from_min: i32,
    from_max: i32,
    from_dpi: u32,
    to_min: i32,
    to_max: i32,
    to_dpi: u32,
) -> i32 {
    if from_max <= from_min || to_max <= to_min {
        return to_min;
    }
    let value = value.clamp(from_min, from_max);
    let from_dpi = from_dpi.max(96) as i64;
    let to_dpi = to_dpi.max(96) as i64;
    // i64/i128 throughout: a peer can report a very wide virtual desktop and
    // `from_max - from_min` must never overflow.
    let from_span = (from_max as i64 - from_min as i64) * 96 / from_dpi;
    let value_dip = (value as i64 - from_min as i64) * 96 / from_dpi;
    let to_span = (to_max as i64 - to_min as i64) * 96 / to_dpi;
    if from_span <= 0 || to_span <= 0 {
        return to_min;
    }
    let mapped_dip = value_dip as i128 * to_span as i128 / from_span as i128;
    let offset =
        (mapped_dip * to_dpi as i128 / 96).clamp(i32::MIN as i128, i32::MAX as i128) as i32;
    to_min.saturating_add(offset)
}

/// Compute the point at which a cursor enters the remote screen.
///
/// `local` and `remote` are the respective virtual desktops. `edge` is the edge
/// the cursor left on the local machine; `coord` is the coordinate along that
/// edge (y for horizontal edges, x for vertical ones).
pub fn map_edge_entry(local: Rect, remote: Rect, edge: Edge, coord: i32) -> Point {
    map_edge_entry_scaled(local, remote, edge, coord, 96, 96)
}

/// DPI-aware version of [`map_edge_entry`].
pub fn map_edge_entry_scaled(
    local: Rect,
    remote: Rect,
    edge: Edge,
    coord: i32,
    local_dpi: u32,
    remote_dpi: u32,
) -> Point {
    match edge {
        Edge::Right => Point::new(
            remote.left(),
            map_coord_scaled(
                coord,
                local.top(),
                local.bottom_inclusive(),
                local_dpi,
                remote.top(),
                remote.bottom_inclusive(),
                remote_dpi,
            ),
        ),
        Edge::Left => Point::new(
            remote.right_inclusive(),
            map_coord_scaled(
                coord,
                local.top(),
                local.bottom_inclusive(),
                local_dpi,
                remote.top(),
                remote.bottom_inclusive(),
                remote_dpi,
            ),
        ),
        Edge::Bottom => Point::new(
            map_coord_scaled(
                coord,
                local.left(),
                local.right_inclusive(),
                local_dpi,
                remote.left(),
                remote.right_inclusive(),
                remote_dpi,
            ),
            remote.top(),
        ),
        Edge::Top => Point::new(
            map_coord_scaled(
                coord,
                local.left(),
                local.right_inclusive(),
                local_dpi,
                remote.left(),
                remote.right_inclusive(),
                remote_dpi,
            ),
            remote.bottom_inclusive(),
        ),
    }
}

/// Point just inside `edge`, used when warping the cursor after a handoff.
pub fn edge_inside(bounds: Rect, edge: Edge, coord: i32, inset: u32) -> Point {
    let inset = inset.min(bounds.width.saturating_sub(1) / 2);
    let inset_y = inset.min(bounds.height.saturating_sub(1) / 2);
    let x = match edge {
        Edge::Left => bounds.left().saturating_add(inset as i32),
        Edge::Right => bounds.right_inclusive().saturating_sub(inset as i32),
        Edge::Top | Edge::Bottom => coord.clamp(bounds.left(), bounds.right_inclusive()),
    };
    let y = match edge {
        Edge::Top => bounds.top().saturating_add(inset_y as i32),
        Edge::Bottom => bounds.bottom_inclusive().saturating_sub(inset_y as i32),
        Edge::Left | Edge::Right => coord.clamp(bounds.top(), bounds.bottom_inclusive()),
    };
    Point::new(x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_of_displays() {
        let displays = vec![
            DisplayInfo {
                id: 1,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: true,
                dpi: 96,
            },
            DisplayInfo {
                id: 2,
                x: 1920,
                y: -200,
                width: 2560,
                height: 1440,
                primary: false,
                dpi: 144,
            },
        ];
        let bounds = virtual_bounds(&displays).unwrap();
        assert_eq!(bounds, Rect::new(0, -200, 4480, 1440));
    }

    #[test]
    fn edge_hit_respects_margin() {
        let bounds = Rect::new(0, 0, 1920, 1080);
        assert!(edge_hit(Point::new(0, 500), bounds, Edge::Left, 1));
        assert!(!edge_hit(Point::new(1, 500), bounds, Edge::Left, 0));
        assert!(edge_hit(Point::new(1919, 500), bounds, Edge::Right, 0));
        assert!(!edge_hit(Point::new(100, 500), bounds, Edge::Right, 0));
        // Outside the virtual desktop is never an edge hit.
        assert!(!edge_hit(Point::new(-1, 500), bounds, Edge::Left, 1));
    }

    #[test]
    fn mapping_preserves_relative_position() {
        let local = Rect::new(0, 0, 1920, 1080);
        let remote = Rect::new(0, 0, 2560, 1440);
        let p = map_edge_entry(local, remote, Edge::Right, 540);
        assert_eq!(p, Point::new(0, 720));
    }

    #[test]
    fn mapping_clamps_out_of_range() {
        let local = Rect::new(0, 0, 100, 100);
        let remote = Rect::new(0, 0, 200, 200);
        assert_eq!(map_edge_entry(local, remote, Edge::Left, -50).x, 199);
        assert_eq!(map_edge_entry(local, remote, Edge::Bottom, 999).y, 0);
    }

    #[test]
    fn dpi_scaling_preserves_relative_position() {
        // 50% of a 96-DPI 1440px screen maps to 50% of a 192-DPI 1600px screen.
        let mapped = map_coord_scaled(720, 0, 1439, 96, 0, 1599, 192);
        assert!((mapped - 800).abs() <= 2, "mapped={mapped}");
        // The same visual position at the top stays at the top.
        assert_eq!(map_coord_scaled(0, 0, 1439, 96, 0, 1599, 192), 0);
    }

    #[test]
    fn edge_dpi_picks_the_outer_display() {
        let displays = vec![
            DisplayInfo {
                id: 1,
                x: -2560,
                y: 0,
                width: 2560,
                height: 1440,
                primary: false,
                dpi: 96,
            },
            DisplayInfo {
                id: 2,
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                primary: true,
                dpi: 120,
            },
        ];
        assert_eq!(edge_dpi(&displays, Edge::Right), 120);
        assert_eq!(edge_dpi(&displays, Edge::Left), 96);
    }

    #[test]
    fn edge_inside_stays_within_bounds() {
        let bounds = Rect::new(-100, -50, 800, 600);
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let p = edge_inside(bounds, edge, 0, 2);
            assert!(bounds.contains(p), "{edge:?} -> {p:?}");
        }
    }

    #[test]
    fn degenerate_rects_do_not_panic() {
        let empty = Rect::new(10, 10, 0, 0);
        assert_eq!(
            map_edge_entry(empty, empty, Edge::Right, 0),
            Point::new(10, 10)
        );
        assert!(!empty.contains(Point::new(10, 10)));
        assert_eq!(empty.right_inclusive(), 10);
        assert_eq!(empty.clamp_point(Point::new(0, 0)), Point::new(10, 10));
    }

    #[test]
    fn union_handles_extreme_rects() {
        let left = Rect::new(i32::MIN + 1, 0, 10, 10);
        let right = Rect::new(i32::MAX - 10, 0, 10, 10);
        let union = left.union(&right);
        assert!(union.width > 0);
        assert!(union.right() >= union.left());
    }

    #[test]
    fn validates_hostile_display_lists() {
        let bad = DisplayInfo {
            id: 1,
            x: 0,
            y: i32::MAX,
            width: 1,
            height: 1,
            primary: true,
            dpi: 96,
        };
        assert!(!bad.is_sane());
        assert!(validated_bounds(&[bad]).is_none());
        let good = DisplayInfo {
            id: 1,
            x: -2560,
            y: 0,
            width: 2560,
            height: 1440,
            primary: false,
            dpi: 144,
        };
        assert!(good.is_sane());
        assert!(validated_bounds(&[good]).is_some());
    }

    /// The 150% laptop and the 100% monitor in the reports: 2880x1800 physical
    /// (1920x1200 DIP) above a 1920x1080 monitor.
    fn laptop_above_monitor() -> Vec<DisplayInfo> {
        vec![
            DisplayInfo {
                id: 1,
                x: 0,
                y: 0,
                width: 2880,
                height: 1800,
                primary: true,
                dpi: 144,
            },
            DisplayInfo {
                id: 2,
                x: 0,
                y: 1800,
                width: 1920,
                height: 1080,
                primary: false,
                dpi: 96,
            },
        ]
    }

    #[test]
    fn scaled_mapping_preserves_the_plain_proportional_mapping() {
        // The two DPI factors cancel by construction: the function maps the
        // fraction of the edge. Only truncation can differ, so a handoff never
        // depends on the scale of either machine.
        //
        // 100% -> 100%: identical to the plain mapping.
        for value in [0, 1, 359, 719, 1079, 1439] {
            assert_eq!(
                map_coord_scaled(value, 0, 1439, 96, 0, 1079, 96),
                map_coord(value, 0, 1439, 0, 1079),
                "96-DPI value {value}"
            );
        }
        // 150% -> 100%: within one pixel of the plain proportional mapping.
        for value in [0, 1, 450, 899, 1350, 1799] {
            let scaled = map_coord_scaled(value, 0, 1799, 144, 0, 1439, 96);
            let plain = map_coord(value, 0, 1799, 0, 1439);
            assert!(
                (scaled - plain).abs() <= 1,
                "144-DPI value {value}: scaled {scaled} vs plain {plain}"
            );
        }
        // And back again.
        for value in [0, 700, 1439] {
            let scaled = map_coord_scaled(value, 0, 1439, 96, 0, 1799, 144);
            let plain = map_coord(value, 0, 1439, 0, 1799);
            assert!((scaled - plain).abs() <= 1, "value {value}");
        }
    }

    #[test]
    fn bottom_edge_is_owned_by_the_primary_display() {
        let displays = laptop_above_monitor();
        // A bottom handoff uses the primary monitor with the taskbar excluded.
        let edge = Rect::new(0, 0, 2880, 1760);
        assert_eq!(dpi_for_rect(&displays, edge), 144);
        // `edge_dpi` describes the outermost display (the 1080p one below),
        // which is a different rectangle; the mapping stays proportional, but
        // the reported scale must still describe the display that owns the
        // border.
        assert_eq!(edge_dpi(&displays, Edge::Bottom), 96);
        assert_eq!(edge_dpi(&displays, Edge::Top), 144);

        // Mid-edge maps to the middle of the peer screen.
        let peer = Rect::new(0, 0, 1920, 1080);
        let mapped = map_coord_scaled(
            edge.center().x,
            edge.left(),
            edge.right_inclusive(),
            dpi_for_rect(&displays, edge),
            peer.left(),
            peer.right_inclusive(),
            96,
        );
        assert!((mapped - 960).abs() <= 2, "mapped {mapped}");
    }

    #[test]
    fn peer_edges_must_touch_a_monitor_border() {
        let displays = vec![DisplayInfo {
            id: 1,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
            dpi: 96,
        }];
        let bounds = Rect::new(0, 0, 1920, 1080);
        // Visible bottom edge above a 40 px taskbar: it stops short of the
        // desktop border and must still be accepted.
        assert_eq!(
            validated_edge(bounds, &displays, Rect::new(0, 0, 1920, 1040), Edge::Bottom),
            Some(Rect::new(0, 0, 1920, 1040))
        );
        // A thin strip on the right border is fine; off-screen parts are
        // clipped.
        assert_eq!(
            validated_edge(bounds, &displays, Rect::new(1900, 0, 40, 1080), Edge::Right),
            Some(Rect::new(1900, 0, 20, 1080))
        );
        // Fragments that cover no monitor on the cross axis are rejected.
        for side in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            assert_eq!(
                validated_edge(bounds, &displays, Rect::new(500, 500, 100, 100), side),
                None,
                "{side:?}"
            );
            // Full-width/height band in the middle of the screen: right shape,
            // wrong place.
            let band = match side {
                Edge::Left | Edge::Right => Rect::new(500, 0, 100, 1080),
                Edge::Top | Edge::Bottom => Rect::new(0, 500, 1920, 100),
            };
            assert_eq!(
                validated_edge(bounds, &displays, band, side),
                None,
                "{side:?} band"
            );
        }
        // A sliver of the border is not a monitor edge.
        assert_eq!(
            validated_edge(
                bounds,
                &displays,
                Rect::new(1900, 500, 20, 100),
                Edge::Right
            ),
            None
        );
        // Off-screen or empty values are rejected.
        assert_eq!(
            validated_edge(
                bounds,
                &displays,
                Rect::new(5000, 5000, 10, 10),
                Edge::Right
            ),
            None
        );
        assert_eq!(
            validated_edge(bounds, &displays, Rect::default(), Edge::Left),
            None
        );
        // A small inset is tolerated (side-docked taskbar, rounding).
        assert_eq!(
            validated_edge(bounds, &displays, Rect::new(10, 0, 100, 1080), Edge::Left),
            Some(Rect::new(10, 0, 100, 1080))
        );
        // Hostile extremes do not panic and are clamped to the desktop.
        assert_eq!(
            validated_edge(
                bounds,
                &displays,
                Rect::new(i32::MIN, i32::MIN, u32::MAX, u32::MAX),
                Edge::Left
            ),
            Some(bounds)
        );

        // A multi-monitor right edge is the virtual desktop's border.
        let two = vec![
            DisplayInfo {
                id: 1,
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                primary: true,
                dpi: 96,
            },
            DisplayInfo {
                id: 2,
                x: 2560,
                y: 0,
                width: 1920,
                height: 1080,
                primary: false,
                dpi: 96,
            },
        ];
        let desktop = Rect::new(0, 0, 4480, 1440);
        assert_eq!(
            validated_edge(desktop, &two, desktop, Edge::Right),
            Some(desktop)
        );
        // A primary monitor's bottom edge over a lower monitor is far from the
        // desktop border and must still be accepted.
        let stacked = vec![
            DisplayInfo {
                id: 1,
                x: 0,
                y: 0,
                width: 2880,
                height: 1800,
                primary: true,
                dpi: 144,
            },
            DisplayInfo {
                id: 2,
                x: 0,
                y: 1800,
                width: 1920,
                height: 1080,
                primary: false,
                dpi: 96,
            },
        ];
        let stacked_bounds = Rect::new(0, 0, 2880, 2880);
        assert_eq!(
            validated_edge(
                stacked_bounds,
                &stacked,
                Rect::new(0, 0, 2880, 1760),
                Edge::Bottom
            ),
            Some(Rect::new(0, 0, 2880, 1760))
        );
    }

    #[test]
    fn hit_bounds_reach_past_the_taskbar() {
        let displays = vec![DisplayInfo {
            id: 1,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
            dpi: 96,
        }];
        // 40 px taskbar: the visible edge ends at y = 1039.
        let visible = Rect::new(0, 0, 1920, 1040);
        let hit = edge_hit_bounds(visible, &displays, Edge::Bottom);
        assert_eq!(hit, Rect::new(0, 0, 1920, 1080));

        // A fast flip ends on the taskbar row and never touches the visible
        // band, so hit-testing must still accept it.
        assert!(!edge_hit(Point::new(960, 1079), visible, Edge::Bottom, 1));
        assert!(edge_hit(Point::new(960, 1079), hit, Edge::Bottom, 1));
        // The visible band above the taskbar still hands off.
        assert!(edge_hit(Point::new(960, 1039), visible, Edge::Bottom, 1));
        // The middle of the taskbar is not an edge; only the physical bottom
        // row and the visible band trigger.
        assert!(!edge_hit(Point::new(960, 1060), hit, Edge::Bottom, 1));
        assert!(!edge_hit(Point::new(-1, 1079), hit, Edge::Bottom, 1));

        // Horizontal edges already end at the physical border.
        let full = Rect::new(0, 0, 1920, 1080);
        for edge in [Edge::Left, Edge::Right] {
            assert_eq!(edge_hit_bounds(full, &displays, edge), full, "{edge:?}");
        }
        // A monitor to the right must not extend the right edge further.
        let stacked = laptop_above_monitor();
        let primary_only = Rect::new(0, 0, 2880, 1800);
        assert_eq!(
            edge_hit_bounds(primary_only, &stacked, Edge::Right),
            primary_only
        );
        assert_eq!(
            edge_hit_bounds(Rect::default(), &displays, Edge::Top),
            Rect::default()
        );
    }

    #[test]
    fn intersect_keeps_peer_edges_inside_their_desktop() {
        let bounds = Rect::new(0, 0, 1920, 1080);
        assert_eq!(
            Rect::new(-10, -10, 100, 100).intersect(&bounds),
            Rect::new(0, 0, 90, 90)
        );
        assert_eq!(
            bounds.intersect(&Rect::new(5000, 5000, 10, 10)),
            Rect::default()
        );
        assert_eq!(bounds.intersect(&Rect::default()), Rect::default());

        // Extreme peer-supplied rectangles must not overflow the mapping.
        let hostile = Rect::new(i32::MIN, i32::MIN, u32::MAX, u32::MAX);
        assert_eq!(hostile.intersect(&bounds), bounds);
        let _ = map_coord(0, i32::MIN, i32::MAX, i32::MIN, i32::MAX);
        let _ = map_coord_scaled(0, i32::MIN, i32::MAX, 96, i32::MIN, i32::MAX, 144);
    }
}
