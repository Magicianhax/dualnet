//! What the window shows, as plain data. Nothing here touches Windows.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use crate::links::{Link, State};

/// Seconds on the graph.
pub const HISTORY: usize = 60;

/// Graph ceilings, chosen so the top label reads as a round number.
const CEILINGS: [u64; 13] = [
    128 << 10,
    256 << 10,
    512 << 10,
    1 << 20,
    2 << 20,
    5 << 20,
    10 << 20,
    20 << 20,
    50 << 20,
    100 << 20,
    200 << 20,
    500 << 20,
    1000 << 20,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rates {
    pub down: u64,
    pub up: u64,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub ip: String,
    pub state: State,
    pub slot: usize,
    pub rates: Rates,
}

/// Download rate per link in one second, by slot.
pub type Frame = Vec<(usize, u64)>;

#[derive(Debug, Default)]
pub struct View {
    pub on: bool,
    pub error: String,
    pub rows: Vec<Row>,
    pub frames: VecDeque<Frame>,
    /// Link names in the order they first appeared. A link's position is its
    /// slot, so it keeps its colour when others come and go.
    pub slots: Vec<String>,
    /// Pointer position over the graph, as a fraction of its width.
    pub pointer: Option<f32>,
    before: HashMap<String, (u64, u64)>,
}

impl View {
    /// Adds the traffic since the last call, which was `elapsed` ago.
    pub fn tick(&mut self, links: &[Arc<Link>], elapsed: Duration) {
        let seconds = elapsed.as_secs_f64().max(0.001);
        let mut before = HashMap::new();
        self.rows = links
            .iter()
            .map(|link| {
                let now = (link.received(), link.sent());
                let (down, up) = *self.before.get(&link.name).unwrap_or(&now);
                before.insert(link.name.clone(), now);
                let rate = |now: u64, then| (now.saturating_sub(then) as f64 / seconds) as u64;
                Row {
                    name: link.name.clone(),
                    ip: link.ip.to_string(),
                    state: link.state(),
                    slot: self.slot(&link.name),
                    rates: Rates { down: rate(now.0, down), up: rate(now.1, up) },
                }
            })
            .collect();
        self.before = before;
        let frame = self.rows.iter().map(|r| (r.slot, r.rates.down)).collect();
        self.push(frame);
    }

    pub fn push(&mut self, frame: Frame) {
        if self.frames.len() == HISTORY {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
    }

    pub fn slot(&mut self, name: &str) -> usize {
        let known = self.slots.iter().position(|n| n == name);
        known.unwrap_or_else(|| {
            self.slots.push(name.to_owned());
            self.slots.len() - 1
        })
    }

    pub fn total(&self) -> Rates {
        self.rows.iter().fold(Rates::default(), |sum, row| Rates {
            down: sum.down + row.rates.down,
            up: sum.up + row.rates.up,
        })
    }

    /// Links with a place on the graph, in stacking order.
    pub fn graph_slots(&self) -> Vec<usize> {
        let mut slots: Vec<usize> = self.frames.iter().flatten().map(|f| f.0).collect();
        slots.sort_unstable();
        slots.dedup();
        slots
    }

    pub fn ceiling(&self) -> u64 {
        ceiling(self.frames.iter().map(total).max().unwrap_or(0))
    }

    /// Where a frame sits on the graph: 0 is a minute ago, 1 is now.
    pub fn position(&self, frame: usize) -> f32 {
        (HISTORY - self.frames.len() + frame) as f32 / (HISTORY - 1) as f32
    }

    /// The frame under the pointer.
    pub fn pointed(&self) -> Option<usize> {
        let distance = |i: &usize| (self.position(*i) - self.pointer.unwrap_or(1.0)).abs();
        self.pointer?;
        (0..self.frames.len()).min_by(|a, b| distance(a).total_cmp(&distance(b)))
    }
}

pub fn down(frame: &Frame, slot: usize) -> u64 {
    frame.iter().find(|f| f.0 == slot).map_or(0, |f| f.1)
}

pub fn total(frame: &Frame) -> u64 {
    frame.iter().map(|f| f.1).sum()
}

fn ceiling(peak: u64) -> u64 {
    let wanted = peak + peak / 20; // a little headroom
    let fits = CEILINGS.into_iter().find(|&c| c >= wanted);
    fits.unwrap_or_else(|| wanted.next_multiple_of(1 << 30))
}

/// Index ranges where a link carries traffic, plus the point either side.
pub fn runs(values: &[u64]) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for i in 1..values.len() {
        if values[i - 1] == 0 && values[i] == 0 {
            continue;
        }
        match runs.last_mut() {
            Some(run) if run.1 == i - 1 => run.1 = i,
            _ => runs.push((i - 1, i)),
        }
    }
    runs
}

pub fn rate(bytes: u64) -> String {
    let n = bytes as f64;
    match bytes {
        0..1024 => format!("{bytes} B/s"),
        // The last few KB/s would round up to "1024 KB/s".
        1024..1_048_064 => format!("{:.0} KB/s", n / 1024.0),
        1_048_064..1_073_689_396 => format!("{:.1} MB/s", n / 1_048_576.0),
        _ => format!("{:.1} GB/s", n / 1_073_741_824.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn rates_are_short_and_labelled() {
        for (bytes, text) in [
            (0, "0 B/s"),
            (1023, "1023 B/s"),
            (1024, "1 KB/s"),
            ((1 << 20) - 1, "1.0 MB/s"),
            (3 << 20, "3.0 MB/s"),
            ((1 << 30) - 1, "1.0 GB/s"),
            (5 << 30, "5.0 GB/s"),
        ] {
            assert_eq!(rate(bytes), text);
        }
        let mut bytes = 1u64;
        while bytes < 100 << 30 {
            assert!(rate(bytes).len() <= 11, "{}", rate(bytes));
            bytes += bytes / 7 + 1;
        }
    }

    #[test]
    fn the_ceiling_leaves_headroom() {
        assert_eq!(ceiling(0), 128 << 10);
        assert_eq!(ceiling(10 << 20), 20 << 20);
        let mut peak = 1u64;
        while peak < 20 << 30 {
            assert!(ceiling(peak) >= peak + peak / 20);
            peak += peak / 5 + 1;
        }
    }

    #[test]
    fn an_idle_link_draws_nothing() {
        assert_eq!(runs(&[0, 0, 0]), []);
        assert_eq!(runs(&[0, 0, 5, 6, 0, 0, 0, 7]), [(1, 4), (6, 7)]);
        assert_eq!(runs(&[1, 2, 3]), [(0, 2)]);
        assert_eq!(runs(&[1]), []);
    }

    fn link(name: &str) -> Arc<Link> {
        Arc::new(Link::new(name, 1, Ipv4Addr::new(192, 0, 2, 1)))
    }

    #[test]
    fn a_tick_turns_counters_into_rates() {
        let (a, b) = (link("Ethernet"), link("Wi-Fi"));
        let links = [a.clone(), b.clone()];
        a.add_received(5000); // before the first tick, so not new
        let mut view = View::default();
        view.tick(&links, Duration::from_secs(1));
        assert_eq!(view.total(), Rates::default());
        a.add_received(4000);
        b.add_received(1000);
        b.add_sent(600);
        view.tick(&links, Duration::from_secs(2));
        assert_eq!(view.rows[0].rates, Rates { down: 2000, up: 0 });
        assert_eq!(view.total(), Rates { down: 2500, up: 300 });
        assert_eq!(view.frames.back().unwrap(), &vec![(0, 2000), (1, 500)]);
    }

    #[test]
    fn a_link_keeps_its_colour_and_survives_new_counters() {
        let mut view = View::default();
        let old = link("Wi-Fi");
        old.add_received(9000);
        view.tick(&[link("Ethernet"), old], Duration::from_secs(1));
        // Wi-Fi comes back alone, with a new address and counters from zero.
        view.tick(&[link("Wi-Fi")], Duration::from_secs(1));
        assert_eq!((view.rows[0].slot, view.rows[0].rates.down), (1, 0));
        assert_eq!(view.graph_slots(), [0, 1]);
    }

    #[test]
    fn the_pointer_finds_the_nearest_second() {
        let mut view = View::default();
        assert_eq!(view.pointed(), None);
        for _ in 0..HISTORY + 5 {
            view.push(vec![(0, 1)]);
        }
        assert_eq!(view.frames.len(), HISTORY);
        assert_eq!(view.pointed(), None);
        for (pointer, frame) in [(0.0, 0), (0.5, 29), (1.0, HISTORY - 1)] {
            view.pointer = Some(pointer);
            let pointed = view.pointed().unwrap();
            assert!(pointed.abs_diff(frame) <= 1, "{pointer}: {pointed}");
        }
    }
}
