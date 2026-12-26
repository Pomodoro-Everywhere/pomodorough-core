//! Integer mountains. Every client draws the same points, so nothing here may
//! depend on floating point or on the size of a screen.
use std::collections::BTreeSet;

/// Width and height of the picture.
pub(super) const SPAN: i64 = 10_000;
/// Flat land still shows as a strip of land.
const GROUND: i64 = 500;
const HORIZON: i64 = 1_100;
const STEP: i64 = 25;
/// One flank pair from foot to foot: distance from the summit in shares of the
/// reach, and height in shares of the summit. Shoulders make it alpine.
const FLANKS: [(i64, i64); 11] = [
    (-SPAN, 0),
    (-6_200, 3_600),
    (-5_000, 3_300),
    (-3_000, 6_600),
    (-2_000, 6_300),
    (0, SPAN),
    (1_600, 7_200),
    (3_000, 7_400),
    (5_500, 3_800),
    (7_000, 3_600),
    (SPAN, 0),
];

pub(super) type Point = [i64; 2];

#[derive(Clone, Copy)]
pub(super) struct Mountain {
    pub(super) summit: i64,
    pub(super) height: i64,
    /// Distance from the summit to the foot on each side.
    pub(super) left: i64,
    pub(super) right: i64,
    pub(super) mirrored: bool,
}

impl Mountain {
    /// The same mountain with its feet no further than the nearest valleys.
    pub(super) fn between(self, valleys: &[i64]) -> Self {
        let distances = valleys.iter().map(|valley| valley - self.summit);
        let left = distances.clone().filter(|distance| *distance < 0);
        let right = distances.filter(|distance| *distance > 0);
        Self {
            left: left.map(|distance| -distance).fold(self.left, i64::min),
            right: right.fold(self.right, i64::min),
            ..self
        }
    }

    fn at(&self, x: i64) -> i64 {
        let side = if self.mirrored { -1 } else { 1 };
        let reach = if x < self.summit {
            self.left
        } else {
            self.right
        };
        let offset = side * (x - self.summit) * SPAN / reach;
        FLANKS
            .windows(2)
            .find(|pair| (pair[0].0..=pair[1].0).contains(&offset))
            .map_or(0, |pair| {
                let ((left, low), (right, high)) = (pair[0], pair[1]);
                let share = low + (high - low) * (offset - left) / (right - left);
                self.height * share / SPAN
            })
    }

    /// The paler mountain that stands behind this one.
    fn behind(&self) -> Self {
        let shift = if self.mirrored {
            -self.left
        } else {
            self.right
        };
        let reach = self.left.max(self.right) * 7 / 5;
        Self {
            summit: self.summit + shift / 2,
            height: self.height * 18 / 25,
            left: reach,
            right: reach,
            mirrored: !self.mirrored,
        }
    }
}

pub(super) struct Terrain {
    mountains: Vec<Mountain>,
}

impl Terrain {
    pub(super) fn new(mountains: Vec<Mountain>) -> Self {
        Self { mountains }
    }

    /// Where each mountain's summit stands on the near ridge.
    pub(super) fn summits(&self) -> impl Iterator<Item = Point> {
        let summits = self.mountains.iter().map(|mountain| mountain.summit);
        summits.map(|x| [x, raised(&self.mountains, GROUND, x)])
    }

    pub(super) fn near(&self) -> Vec<Point> {
        line(&self.mountains, GROUND)
    }

    /// The range behind it, which only gives depth.
    pub(super) fn far(&self) -> Vec<Point> {
        let range: Vec<_> = self.mountains.iter().map(Mountain::behind).collect();
        line(&range, HORIZON)
    }
}

fn raised(mountains: &[Mountain], ground: i64, x: i64) -> i64 {
    let top = mountains.iter().map(|mountain| mountain.at(x)).max();
    ground + top.unwrap_or(0) * (SPAN - ground) / SPAN
}

/// The ridge with every summit and foot on a point. Points on straight or level
/// stretches are left out, the picture is the same.
fn line(mountains: &[Mountain], ground: i64) -> Vec<Point> {
    let corners = mountains.iter().flat_map(|mountain| {
        let summit = mountain.summit;
        [summit - mountain.left, summit, summit + mountain.right]
    });
    let mut stops: BTreeSet<i64> = (0..=SPAN / STEP).map(|index| index * STEP).collect();
    stops.extend(corners.filter(|x| (0..=SPAN).contains(x)));
    let mut points: Vec<Point> = Vec::with_capacity(stops.len());
    for x in stops {
        let point = [x, raised(mountains, ground, x)];
        if let [.., before, last] = points.as_slice()
            && on_one_line(before, last, &point)
        {
            points.pop();
        }
        points.push(point);
    }
    points
}

fn on_one_line(first: &Point, middle: &Point, last: &Point) -> bool {
    (middle[1] - first[1]) * (last[0] - middle[0]) == (last[1] - middle[1]) * (middle[0] - first[0])
}
