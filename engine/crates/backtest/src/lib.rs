//! Event-driven backtester on level-2 market data.
//!
//! The replay (`book`) rebuilds the level book from Tardis.dev `incremental_book_L2` files
//! with the semantics of the Python reference pipeline, and groups trades into aggressive
//! orders. A [`Driver`] feeds the merged stream to any number of [`sim::Simulator`]s, each a
//! simulated exchange around one strategy, with a queue-position model for its resting
//! orders (`sim`). Own orders never change the replayed data.

pub mod book;
pub mod depth;
pub mod exec;
pub mod sim;
pub mod strategy;
pub mod tardis;

use book::{AggressiveEvent, Change, EventGrouper, Replay, TopRow};
use sim::Simulator;
use tardis::Event;

/// Feeds events in receive order to the replay and the simulators.
pub struct Driver {
    pub replay: Replay,
    grouper: EventGrouper,
    pub sims: Vec<Simulator>,
    /// Touch rows recorded so far (drain them to keep memory flat).
    pub top_rows: Vec<TopRow>,
    /// Aggressive-order events closed so far.
    pub events: Vec<AggressiveEvent>,
    pub trades: u64,
    changes: Vec<Change>,
    /// When true, every change given to the simulators is also kept here with its receive
    /// time, for a reader other than a simulator (drain it after each event).
    pub record_changes: bool,
    pub recorded: Vec<(i64, Change)>,
}

impl Driver {
    pub fn new(sims: Vec<Simulator>) -> Driver {
        Driver {
            replay: Replay::new(),
            grouper: EventGrouper::default(),
            sims,
            top_rows: Vec::new(),
            events: Vec::new(),
            trades: 0,
            changes: Vec::new(),
            record_changes: false,
            recorded: Vec::new(),
        }
    }

    pub fn handle(&mut self, e: &Event) {
        self.advance(e.local_ts());
        self.apply(e);
    }

    /// Closes the open message group if it is older than `now` and moves the simulators'
    /// clocks to `now`. Afterwards the book holds every event received before `now`.
    pub fn advance(&mut self, now: i64) {
        if let Some(open) = self.replay.open_group() {
            if now > open {
                self.close_group(open);
            }
        }
        for s in &mut self.sims {
            s.advance_to(now, &self.replay.book);
        }
    }

    /// Applies one event after [`advance`](Self::advance) to its receive time.
    pub fn apply(&mut self, e: &Event) {
        let now = e.local_ts();
        match e {
            Event::Book(row) => {
                self.replay
                    .apply(row, &mut self.top_rows, &mut self.changes);
                self.dispatch_changes(now);
            }
            Event::Trade(t) => {
                self.trades += 1;
                if let Some(ev) = self.grouper.push(t) {
                    self.events.push(ev);
                }
                for s in &mut self.sims {
                    s.on_trade(t, &self.replay.book);
                }
            }
        }
    }

    /// End of data: closes the open group and settles every simulator.
    pub fn finish(&mut self) {
        if let Some(open) = self.replay.open_group() {
            self.close_group(open);
        }
        if let Some(ev) = self.grouper.finish() {
            self.events.push(ev);
        }
        for s in &mut self.sims {
            s.finish(&self.replay.book);
        }
    }

    fn close_group(&mut self, open: i64) {
        self.replay
            .close_group(&mut self.top_rows, &mut self.changes);
        self.dispatch_changes(open);
        let seg = self.replay.segment();
        for s in &mut self.sims {
            s.on_group_end(open, &self.replay.book, seg);
        }
    }

    fn dispatch_changes(&mut self, now: i64) {
        if self.record_changes {
            self.recorded.extend(self.changes.iter().map(|&c| (now, c)));
        }
        for c in self.changes.drain(..) {
            for s in &mut self.sims {
                match c {
                    Change::Level(side, p, old, new) => s.on_level(side, p, old, new, now),
                    Change::Resync => s.on_resync(now),
                }
            }
        }
    }
}
