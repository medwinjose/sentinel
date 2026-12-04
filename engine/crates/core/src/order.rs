use std::fmt;

/// Identifies the participant that owns an order. The book copies it from
/// each order onto the trades that order takes part in, so ownership never
/// has to be inferred from order-id ranges.
pub type AgentId = u32;

/// Number of low bits of an order id that hold the owner's sequence number.
const SEQ_BITS: u32 = 40;
const SEQ_MASK: u64 = (1 << SEQ_BITS) - 1;

/// Builds an order id that is unique across agents: the owner's id in the
/// high 24 bits and its own sequence number in the low 40 bits. Each agent
/// can issue 2^40 ids before its sequence wraps.
pub fn order_id(agent: AgentId, seq: u64) -> u64 {
    ((agent as u64) << SEQ_BITS) | (seq & SEQ_MASK)
}

/// The largest quantity one order may have, 2^32 − 1 lots. The book rejects
/// larger orders, so the total resting on one side, summed in `u64`, cannot
/// overflow unless the book holds 2^32 orders or more.
pub const MAX_ORDER_QUANTITY: u64 = u32::MAX as u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Bid,
    Ask,
}

impl Side {
    pub fn opposite(self) -> Side {
        match self {
            Side::Bid => Side::Ask,
            Side::Ask => Side::Bid,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Order {
    pub id: u64,
    pub agent_id: AgentId,
    pub side: Side,
    pub price: i64,
    pub quantity: u64,
    pub timestamp: u64,
}

/// One execution between a resting (maker) order and an incoming (taker)
/// order. The maker's side is always `taker_side.opposite()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trade {
    pub maker_order_id: u64,
    pub taker_order_id: u64,
    pub maker_agent_id: AgentId,
    pub taker_agent_id: AgentId,
    pub taker_side: Side,
    pub price: i64,
    pub quantity: u64,
    pub timestamp: u64,
}

impl Trade {
    pub fn maker_side(&self) -> Side {
        self.taker_side.opposite()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BookError {
    InvalidPrice,
    InvalidQuantity,
    DuplicateOrderId,
    OrderNotFound,
}

impl fmt::Display for BookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BookError::InvalidPrice => write!(f, "Order price must be strictly positive"),
            BookError::InvalidQuantity => write!(
                f,
                "Order quantity must be between 1 and {MAX_ORDER_QUANTITY}"
            ),
            BookError::DuplicateOrderId => write!(f, "Order ID already exists in the book"),
            BookError::OrderNotFound => write!(f, "Order ID not found in the book"),
        }
    }
}

impl std::error::Error for BookError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_ids_of_different_agents_never_collide() {
        for a in 0..8u32 {
            for b in 0..8u32 {
                if a == b {
                    continue;
                }
                for s in [0u64, 1, 9_999, 10_000, 30_000, SEQ_MASK] {
                    for t in [0u64, 1, 9_999, 10_000, 30_000, SEQ_MASK] {
                        assert_ne!(order_id(a, s), order_id(b, t));
                    }
                }
            }
        }
    }

    #[test]
    fn maker_side_is_opposite_of_taker_side() {
        assert_eq!(Side::Bid.opposite(), Side::Ask);
        assert_eq!(Side::Ask.opposite(), Side::Bid);
    }
}
