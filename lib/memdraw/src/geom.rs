//! 2D integer geometry (`Point` and `Rectangle`), following Plan 9 `draw(2)`.

use core::ops::{Add, Sub};

/// A 2D integer coordinate (`x` right, `y` down).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub const ZERO: Point = Point { x: 0, y: 0 };

    #[must_use]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    #[must_use]
    pub const fn add_pt(self, rhs: Point) -> Point {
        Point {
            x: self.x.saturating_add(rhs.x),
            y: self.y.saturating_add(rhs.y),
        }
    }

    #[must_use]
    pub const fn sub_pt(self, rhs: Point) -> Point {
        Point {
            x: self.x.saturating_sub(rhs.x),
            y: self.y.saturating_sub(rhs.y),
        }
    }

    #[must_use]
    pub const fn mul(self, k: i32) -> Point {
        Point {
            x: self.x.saturating_mul(k),
            y: self.y.saturating_mul(k),
        }
    }

    #[must_use]
    pub const fn div(self, k: i32) -> Point {
        if k == 0 {
            Point::ZERO
        } else {
            Point {
                x: self.x / k,
                y: self.y / k,
            }
        }
    }

    #[must_use]
    pub const fn in_rect(self, r: Rectangle) -> bool {
        self.x >= r.min.x && self.x < r.max.x && self.y >= r.min.y && self.y < r.max.y
    }
}

impl Add for Point {
    type Output = Point;
    fn add(self, rhs: Point) -> Point {
        self.add_pt(rhs)
    }
}

impl Sub for Point {
    type Output = Point;
    fn sub(self, rhs: Point) -> Point {
        self.sub_pt(rhs)
    }
}

/// Half-open integer rectangle `[min.x, max.x) × [min.y, max.y)`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rectangle {
    pub min: Point,
    pub max: Point,
}

impl Rectangle {
    pub const ZERO: Rectangle = Rectangle {
        min: Point::ZERO,
        max: Point::ZERO,
    };

    #[must_use]
    pub const fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self {
            min: Point::new(x0, y0),
            max: Point::new(x1, y1),
        }
    }

    #[must_use]
    pub const fn from_pts(min: Point, max: Point) -> Self {
        Self { min, max }
    }

    #[must_use]
    pub const fn dx(self) -> i32 {
        self.max.x.saturating_sub(self.min.x)
    }

    #[must_use]
    pub const fn dy(self) -> i32 {
        self.max.y.saturating_sub(self.min.y)
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.min.x >= self.max.x || self.min.y >= self.max.y
    }

    #[must_use]
    pub const fn canon(self) -> Self {
        let (x0, x1) = if self.min.x <= self.max.x {
            (self.min.x, self.max.x)
        } else {
            (self.max.x, self.min.x)
        };
        let (y0, y1) = if self.min.y <= self.max.y {
            (self.min.y, self.max.y)
        } else {
            (self.max.y, self.min.y)
        };
        Rectangle::new(x0, y0, x1, y1)
    }

    #[must_use]
    pub const fn add_pt(self, p: Point) -> Self {
        Rectangle {
            min: self.min.add_pt(p),
            max: self.max.add_pt(p),
        }
    }

    #[must_use]
    pub const fn sub_pt(self, p: Point) -> Self {
        Rectangle {
            min: self.min.sub_pt(p),
            max: self.max.sub_pt(p),
        }
    }

    #[must_use]
    pub const fn inset(self, n: i32) -> Self {
        let x0 = self.min.x.saturating_add(n);
        let x1 = self.max.x.saturating_sub(n);
        let y0 = self.min.y.saturating_add(n);
        let y1 = self.max.y.saturating_sub(n);
        let (x0, x1) = if x0 > x1 {
            let m = x0 / 2 + x1 / 2;
            (m, m)
        } else {
            (x0, x1)
        };
        let (y0, y1) = if y0 > y1 {
            let m = y0 / 2 + y1 / 2;
            (m, m)
        } else {
            (y0, y1)
        };
        Rectangle::new(x0, y0, x1, y1)
    }

    /// Intersection of `self` and `other`; returns an empty rectangle if disjoint.
    #[must_use]
    pub const fn clip(self, other: Rectangle) -> Rectangle {
        let x0 = if self.min.x > other.min.x {
            self.min.x
        } else {
            other.min.x
        };
        let y0 = if self.min.y > other.min.y {
            self.min.y
        } else {
            other.min.y
        };
        let x1 = if self.max.x < other.max.x {
            self.max.x
        } else {
            other.max.x
        };
        let y1 = if self.max.y < other.max.y {
            self.max.y
        } else {
            other.max.y
        };
        if x0 >= x1 || y0 >= y1 {
            Rectangle::ZERO
        } else {
            Rectangle::new(x0, y0, x1, y1)
        }
    }

    #[must_use]
    pub const fn overlaps(self, other: Rectangle) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.min.x < other.max.x
            && other.min.x < self.max.x
            && self.min.y < other.max.y
            && other.min.y < self.max.y
    }

    #[must_use]
    pub const fn contains_rect(self, inner: Rectangle) -> bool {
        inner.min.x >= self.min.x && inner.max.x <= self.max.x && inner.min.y >= self.min.y && inner.max.y <= self.max.y
    }

    #[must_use]
    pub const fn contains_pt(self, p: Point) -> bool {
        p.in_rect(self)
    }

    /// Bounding box containing both `self` and `other` (ignoring empty rects).
    #[must_use]
    pub const fn combine(self, other: Rectangle) -> Rectangle {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x0 = if self.min.x < other.min.x {
            self.min.x
        } else {
            other.min.x
        };
        let y0 = if self.min.y < other.min.y {
            self.min.y
        } else {
            other.min.y
        };
        let x1 = if self.max.x > other.max.x {
            self.max.x
        } else {
            other.max.x
        };
        let y1 = if self.max.y > other.max.y {
            self.max.y
        } else {
            other.max.y
        };
        Rectangle::new(x0, y0, x1, y1)
    }
}
