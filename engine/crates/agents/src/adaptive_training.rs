//! Training of the adaptive spoofer across runs, and its table as text.

use crate::adaptive_spoofer::{InventorySign, LayerState, QTable, RLState, TrustBucket, ACTIONS};
use crate::sim::{run, SimConfig};

/// Every state, in the order of the lines of [`to_text`].
pub fn states() -> impl Iterator<Item = RLState> {
    [TrustBucket::Low, TrustBucket::Medium, TrustBucket::High]
        .into_iter()
        .flat_map(|trust| {
            [
                LayerState::None,
                LayerState::Bid,
                LayerState::Ask,
                LayerState::Both,
            ]
            .into_iter()
            .flat_map(move |layers| {
                [
                    InventorySign::Short,
                    InventorySign::Flat,
                    InventorySign::Long,
                ]
                .into_iter()
                .map(move |inventory| RLState {
                    trust,
                    layers,
                    inventory,
                })
            })
        })
}

/// The table after `runs` runs of `config`, which gives the configuration for
/// a seed, on the seeds from `first_seed` on, each run starting with the table
/// the one before it left.
pub fn train(config: impl Fn(u64) -> SimConfig, first_seed: u64, runs: u64) -> QTable {
    let mut table = QTable::new();
    for seed in first_seed..first_seed + runs {
        let mut cfg = config(seed);
        cfg.adaptive_q_table = Some(table);
        table = run(&cfg).adaptive_q_table.unwrap_or_default();
    }
    table
}

/// One line for every state seen: its number in [`states`] and the values of
/// the actions, separated by commas. The values are written so that reading
/// them gives the same numbers.
pub fn to_text(table: &QTable) -> String {
    let mut out = String::new();
    for (i, state) in states().enumerate() {
        if let Some(values) = table.get(&state) {
            let values: Vec<String> = values.iter().map(|v| v.to_string()).collect();
            out.push_str(&format!("{i},{}\n", values.join(",")));
        }
    }
    out
}

/// Adds one line of [`to_text`] to `table`.
pub fn read_line(table: &mut QTable, line: &str) -> Result<(), String> {
    let mut fields = line.trim().split(',');
    let state = fields
        .next()
        .and_then(|i| i.parse::<usize>().ok())
        .and_then(|i| states().nth(i))
        .ok_or_else(|| format!("no such state: {line}"))?;
    let values: Vec<f64> = fields
        .map(|v| v.parse::<f64>())
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{line}: {e}"))?;
    let values: [f64; ACTIONS.len()] = values
        .try_into()
        .map_err(|_| format!("not {} values: {line}", ACTIONS.len()))?;
    if values.iter().any(|v| !v.is_finite()) {
        return Err(format!("not a number: {line}"));
    }
    if table.insert(state, values).is_some() {
        return Err(format!("a state twice: {line}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn a_table_reads_back_as_it_was_written() {
        let table = train(|seed| SimConfig::adaptive(seed, 1_000), 7, 3);
        assert!(table.len() > 5);
        let mut read = QTable::new();
        let text = to_text(&table);
        for line in text.lines() {
            read_line(&mut read, line).unwrap();
        }
        assert_eq!(read, table);
        assert_eq!(states().collect::<HashSet<_>>().len(), 36);
        for bad in [
            "36,0,0,0,0,0,0",
            "x,0,0,0,0,0,0",
            "1,0,0,0,0,0",
            "1,0,0,0,0,0,NaN",
        ] {
            assert!(read_line(&mut read, bad).is_err(), "{bad}");
        }
        let again = text.lines().next().unwrap();
        assert!(read_line(&mut read, again).is_err(), "a state twice");
    }

    /// Each run starts where the one before it stopped, on the next seed.
    #[test]
    fn training_carries_the_table_from_seed_to_seed() {
        let config = |seed| SimConfig::adaptive(seed, 800);
        let mut table = None;
        for seed in [40, 41, 42] {
            let mut cfg = config(seed);
            cfg.adaptive_q_table = table;
            table = run(&cfg).adaptive_q_table;
        }
        assert_eq!(Some(train(config, 40, 3)), table);
        assert!(train(config, 40, 0).is_empty());
    }
}
