//! The order of today's tasks as integer ranks with room between them, so that
//! moving one task usually edits only that task.
use super::super::plans::Plan;

/// Leaves room for twenty moves into the same gap before renumbering.
const RANK_STEP: i64 = 1 << 20;

/// Field order is sort order: earlier days first, then the rank, then the ID
/// to settle equal ranks from two devices.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Place {
    pub(super) day: String,
    pub(super) rank: i64,
    pub(super) task_id: String,
}

impl Place {
    pub(super) fn on_or_before(plan: &Plan, today: &str) -> Option<Self> {
        let day = plan.day.as_ref().filter(|day| day.as_str() <= today)?;
        Some(Self {
            day: day.clone(),
            rank: plan.rank,
            task_id: plan.task_id.clone(),
        })
    }
}

pub(super) fn nth_rank(index: usize) -> i64 {
    RANK_STEP * index as i64
}

/// Ranks for today that put `moved` at `index` of the order without it.
///
/// Tasks from earlier days sort before all of today's. When the task goes above
/// some of them, those have to move to today as well to stay below it.
pub(super) fn insert(
    order: &[Place],
    moved: &str,
    index: usize,
    today: &str,
) -> Vec<(String, i64)> {
    if order.get(index).is_some_and(|place| place.task_id == moved) {
        return Vec::new();
    }
    let (above, below) = split_without(order, moved, index);
    let carried = below.iter().take_while(|place| place.day != today).count();
    let (carried, below) = below.split_at(carried);
    let above: Vec<&Place> = above
        .into_iter()
        .filter(|place| place.day == today)
        .collect();
    let mut placed = vec![moved];
    placed.extend(carried.iter().map(|place| place.task_id.as_str()));

    let low = above.last().map(|place| place.rank);
    let high = below.first().map(|place| place.rank);
    if let Some(ranks) = ranks_between(low, high, placed.len()) {
        return pair(placed.into_iter().zip(ranks));
    }
    let ids = |places: &[&Place]| -> Vec<String> {
        places.iter().map(|place| place.task_id.clone()).collect()
    };
    let mut all = ids(&above);
    all.extend(placed.into_iter().map(str::to_owned));
    all.extend(ids(below));
    pair(
        all.iter()
            .enumerate()
            .map(|(index, id)| (id.as_str(), nth_rank(index))),
    )
}

fn split_without<'a>(
    order: &'a [Place],
    moved: &str,
    index: usize,
) -> (Vec<&'a Place>, Vec<&'a Place>) {
    let mut above: Vec<&Place> = order
        .iter()
        .filter(|place| place.task_id != moved)
        .collect();
    let below = above.split_off(index);
    (above, below)
}

fn pair<'a>(ranked: impl Iterator<Item = (&'a str, i64)>) -> Vec<(String, i64)> {
    ranked.map(|(id, rank)| (id.to_owned(), rank)).collect()
}

/// `count` ascending ranks strictly between the neighbours, or `None` when
/// there is no room left for them.
fn ranks_between(low: Option<i64>, high: Option<i64>, count: usize) -> Option<Vec<i64>> {
    let count = count as i64;
    let safe = -super::SAFE_MAX..=super::SAFE_MAX;
    let ranks: Vec<i64> = match (low, high) {
        (None, None) => (0..count).map(|n| RANK_STEP * n).collect(),
        (Some(low), None) => (1..=count).map(|n| low + RANK_STEP * n).collect(),
        (None, Some(high)) => (0..count).map(|n| high - RANK_STEP * (count - n)).collect(),
        (Some(low), Some(high)) if high - low <= count => return None,
        (Some(low), Some(high)) => (1..=count)
            .map(|n| low + (i128::from(high - low) * i128::from(n) / i128::from(count + 1)) as i64)
            .collect(),
    };
    ranks
        .iter()
        .all(|rank| safe.contains(rank))
        .then_some(ranks)
}
