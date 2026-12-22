//! A scheduler for experiments: a job table kept in agreement by the
//! replicated sequencer (`table`), and the workers and drivers that talk to
//! it. See `docs/scheduler.md`.

pub mod audit;
pub mod driver;
pub mod process;
pub mod sim;
pub mod spec;
pub mod store;
pub mod table;
pub mod worker;

use sentinel_gateway::follow;
use table::{JobReport, JobRequest};

/// A client of the job table, without I/O and over TCP.
pub type Session = follow::Session<JobRequest, JobReport>;
pub type Link = follow::Link<JobRequest, JobReport>;
