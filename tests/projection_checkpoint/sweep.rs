//! Generated sweep: random queues from two devices, folded round after round
//! the way a client folds a growing local queue.
//!
//! The first chunk of every seed is unconstrained: commands may name any
//! known timer in any order, and `occurredAt` may run behind the clock. Later
//! chunks follow the contract premises (P) and (P2): they come after a gap,
//! keep `occurredAt` on the clock, and send only the transitions a client
//! offers for the projected canonical timer.
use super::*;

const SEEDS: u64 = 160;
const ROUNDS: usize = 4;
const TITLES: [&str; 3] = ["Read", "Write", "Draft"];

/// Deterministic xorshift64*, so a failing seed replays exactly.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % bound
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn title(&mut self) -> &'static str {
        TITLES[self.below(TITLES.len() as u64) as usize]
    }
}

struct World {
    random: Random,
    devices: [Device; 2],
    wall: i64,
    timers: Vec<String>,
    /// Every item generated so far, all projected from the empty base.
    all: Queues,
}

/// Whether a chunk may break the contract premises.
#[derive(Clone, Copy, PartialEq)]
enum Chunk {
    Unconstrained,
    Premised,
}

impl World {
    fn new(seed: u64) -> Self {
        Self {
            random: Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
            devices: [Device::new("device-a"), Device::new("device-b")],
            wall: WALL,
            timers: Vec::new(),
            all: Queues::default(),
        }
    }

    /// Advance the shared clock and return the device that writes next.
    fn step(&mut self) -> usize {
        let steps = [0, 0, 15_000, 30_000, 45_000, 180_000];
        self.wall += steps[self.random.below(steps.len() as u64) as usize];
        let device = self.random.below(2) as usize;
        let delta = self.wall - self.devices[device].wall;
        self.devices[device].wait(delta);
        device
    }

    fn chunk(&mut self, length: usize, kind: Chunk) -> Queues {
        if kind == Chunk::Premised {
            self.wall += 10 * MINUTE;
        }
        let mut chunk = Queues::default();
        for _ in 0..length {
            let device = self.step();
            let (queue, mut item) = self.item(device, &chunk, kind);
            if kind == Chunk::Unconstrained && queue <= 1 && self.random.chance(20) {
                let behind = self.wall - 1_000 * self.random.below(120) as i64;
                item["occurredAt"] = json!(time(behind));
            }
            chunk.push(queue, item);
        }
        chunk
    }

    fn item(&mut self, device: usize, chunk: &Queues, kind: Chunk) -> (usize, Value) {
        match self.random.below(10) {
            0..=4 => (0, self.command(device, chunk, kind)),
            5 | 6 => (1, self.task_operation(device)),
            7 => {
                let phases = ["focus", "short_break", "long_break"];
                let phase = phases[self.random.below(3) as usize];
                let duration = MINUTE * (1 + self.random.below(60) as i64);
                (2, self.devices[device].duration(phase, duration))
            }
            8 => (3, self.devices[device].auto_start(self.random.chance(50))),
            _ => {
                let title = self.random.chance(70).then(|| self.random.title());
                (4, self.devices[device].select(title))
            }
        }
    }

    fn task_operation(&mut self, device: usize) -> Value {
        let title = self.random.title();
        match self.random.below(4) {
            0 => self.devices[device].task("delete", title, ""),
            1 => {
                let others = TITLES.iter().filter(|other| **other != title);
                let new_title = others.copied().nth(self.random.below(2) as usize).unwrap();
                self.devices[device].task("rename", title, new_title)
            }
            _ => self.devices[device].task("upsert", title, ""),
        }
    }

    fn command(&mut self, device: usize, chunk: &Queues, kind: Chunk) -> Value {
        let (timer, command) = if kind == Chunk::Unconstrained && self.random.chance(25) {
            self.any_command()
        } else {
            self.offered_command(chunk)
        };
        let lengths = [1, 2, 25];
        let mut spec = TimerSpec::focus(lengths[self.random.below(3) as usize]);
        if self.random.chance(40) {
            spec = spec.on(self.random.title());
        }
        spec.elapsed_ms = 1_000 * self.random.below(90) as i64;
        self.devices[device].command(&timer, command, &spec)
    }

    fn fresh_timer(&mut self) -> String {
        let timer = format!("timer-{}", self.timers.len() + 1);
        self.timers.push(timer.clone());
        timer
    }

    /// Any kind for any known timer, including finished ones.
    fn any_command(&mut self) -> (String, &'static str) {
        let kinds = ["start", "pause", "resume", "finish", "cancel", "clear"];
        let kind = kinds[self.random.below(kinds.len() as u64) as usize];
        if self.timers.is_empty() || (kind == "start" && self.random.chance(50)) {
            return (self.fresh_timer(), "start");
        }
        let index = self.random.below(self.timers.len() as u64) as usize;
        (self.timers[index].clone(), kind)
    }

    /// A transition a client offers for the projected canonical timer.
    fn offered_command(&mut self, chunk: &Queues) -> (String, &'static str) {
        let projected = apply(&empty_base(), &self.all.then(chunk), self.wall);
        let timer = &projected["canonicalTimer"];
        let offered: &[&str] = match timer["status"].as_str() {
            Some("running") => &["pause", "finish", "cancel", "start"],
            Some("paused") => &["resume", "finish", "cancel", "start"],
            Some("completed" | "cancelled") => &["clear", "start"],
            _ => &["start"],
        };
        let kind = offered[self.random.below(offered.len() as u64) as usize];
        if kind == "start" {
            return (self.fresh_timer(), kind);
        }
        (timer["id"].as_str().unwrap().to_owned(), kind)
    }
}

/// One seed: fold the first chunk, then keep adding premised chunks, folding
/// the retained queue each round, and compare with one pass over everything.
fn sweep_seed(seed: u64, totals: &mut [usize; 3]) {
    let mut world = World::new(seed);
    let length = 8 + world.random.below(40) as usize;
    world.all = world.chunk(length, Chunk::Unconstrained);
    let mut base = empty_base();
    let mut retained = world.all.clone();
    for round in 0..ROUNDS {
        let now = world.wall + MINUTE * world.random.below(40) as i64;
        let Ok(output) = checkpoint(&base, &retained, now) else {
            // Invalid generated input must fail apply the same way.
            let input = json!({"base": base, "pending": retained.json(), "now": time(now)});
            assert!(call("projection.apply.v2", &input).is_err(), "seed {seed}");
            return;
        };
        let folded = folded_count(&output);
        totals[0] += folded;
        totals[1] += retained.len();
        totals[2] += usize::from(folded == 0 && retained.len() > 0);
        base = output["checkpoint"].clone();
        retained = retained.without(&output["folded"]);
        let context = format!("seed {seed} round {round}");
        assert_projects_like_everything(&world, &base, &retained, now, &context);
        let later = 1 + world.random.below(12) as usize;
        let chunk = world.chunk(later, Chunk::Premised);
        world.all = world.all.then(&chunk);
        retained = retained.then(&chunk);
        let context = format!("seed {seed} round {round} later");
        assert_projects_like_everything(&world, &base, &retained, world.wall, &context);
    }
}

fn assert_projects_like_everything(
    world: &World,
    base: &Value,
    retained: &Queues,
    now: i64,
    context: &str,
) {
    let full = apply(&empty_base(), &world.all, now);
    let part = apply(base, retained, now);
    assert_same_projection(&full, &part, retained, context);
}

fn sweep_range(seeds: std::ops::RangeInclusive<u64>) -> [usize; 3] {
    let mut totals = [0; 3];
    for seed in seeds {
        sweep_seed(seed, &mut totals);
    }
    totals
}

#[test]
fn generated_queues_keep_the_contract_round_after_round() {
    let chunk = SEEDS / 4;
    let ranges = [
        1..=chunk,
        (chunk + 1)..=(chunk * 2),
        (chunk * 2 + 1)..=(chunk * 3),
        (chunk * 3 + 1)..=SEEDS,
    ];
    let totals = std::thread::scope(|scope| {
        let handles: Vec<_> = ranges
            .into_iter()
            .map(|range| scope.spawn(move || sweep_range(range)))
            .collect();
        let mut combined = [0; 3];
        for handle in handles {
            let part = handle.join().expect("sweep worker panicked");
            for index in 0..3 {
                combined[index] += part[index];
            }
        }
        combined
    });
    let [folded, offered, blocked] = totals;
    // The sweep must exercise both folds and refusals, or it proves nothing.
    assert!(folded * 2 > offered, "folded {folded} of {offered}");
    assert!(blocked > 0, "no refused fold");
}
