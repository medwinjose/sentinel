use sentinel_core::order::Order;

/// Converts simulation time in seconds to the timestamp unit every agent
/// and the trust scorer use: whole microseconds since the start of the run.
pub fn micros(seconds: f64) -> u64 {
    (seconds * 1_000_000.0) as u64
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAction {
    PlaceOrder(Order),
    CancelOrder { timestamp: u64, order_id: u64 },
}

impl AgentAction {
    pub fn timestamp(&self) -> u64 {
        match self {
            AgentAction::PlaceOrder(o) => o.timestamp,
            AgentAction::CancelOrder { timestamp, .. } => *timestamp,
        }
    }
}
