//! The depth weights on one day of real orders.
//!
//! ```text
//! order-log --day YYYY-MM-DD --dir FOLDER [--coin btc] [--looks-out FILE]
//!           [--distances-out FILE]
//!           [--lots-per-coin 1000] [--horizon 5] [--warm-up-s 3600]
//!           [--silence-ms 2000] [--until-hour 24] [--decompress "gzip -dc"]
//! ```
//!
//! FOLDER holds the hourly files `YYYYMMDD_btc_HH.data.gz` of the order-level
//! data set described in `sentinel_agents::order_log`. Prints counts as JSON,
//! and never an owner. The looks at the book go to FILE as rows of eight
//! little-endian doubles: seconds, best bid plus best ask, the imbalance and
//! the quantity in full, at the anonymous weights and at the owners'. The
//! other FILE gets rows of fourteen: seconds, best bid plus best ask, the
//! lots bid at 0 to 5 ticks behind the best bid, and the lots offered so.

use sentinel_agents::depth_trust::{AnonymousSetup, MEMORY_SECONDS, PRIOR_SECONDS};
use sentinel_agents::order_log::{Day, DayReport, DaySetup, Look, Record, Tally, RECORD};
use std::collections::BTreeMap;
use std::error::Error;
use std::fs::File;
use std::io::{BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

type Res<T> = Result<T, Box<dyn Error>>;

const OPTIONS: [&str; 11] = [
    "day",
    "dir",
    "coin",
    "looks-out",
    "distances-out",
    "lots-per-coin",
    "horizon",
    "warm-up-s",
    "silence-ms",
    "until-hour",
    "decompress",
];

struct Options(BTreeMap<String, String>);

impl Options {
    fn read(mut args: impl Iterator<Item = String>) -> Res<Self> {
        let mut all = BTreeMap::new();
        while let Some(a) = args.next() {
            let name = a.strip_prefix("--").filter(|n| OPTIONS.contains(n));
            let name = name.ok_or_else(|| format!("unknown argument {a:?}"))?;
            let value = args.next().ok_or_else(|| format!("{a} needs a value"))?;
            all.insert(name.to_string(), value);
        }
        Ok(Self(all))
    }

    fn need(&self, name: &str) -> Res<&str> {
        let value = self.0.get(name).map(String::as_str);
        value.ok_or_else(|| format!("--{name} is required").into())
    }

    fn or<T: std::str::FromStr>(&self, name: &str, default: T) -> Res<T> {
        self.0.get(name).map_or(Ok(default), |v| {
            v.parse()
                .map_err(|_| format!("--{name}: cannot read {v:?}").into())
        })
    }
}

/// Days from 1970-01-01 to a date of the Gregorian calendar.
fn days_since_1970(year: i64, month: i64, day: i64) -> i64 {
    // Years that begin in March put the leap day last.
    let (y, m) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    y * 365 + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + day
        - 719_469
}

/// Midnight of `YYYY-MM-DD` in nanoseconds since 1970, and the day without
/// its dashes.
fn midnight(day: &str) -> Res<(u64, String)> {
    let parts: Vec<i64> = day.split('-').map(str::parse).collect::<Result<_, _>>()?;
    let &[y, m, d] = parts.as_slice() else {
        return Err(format!("not a day: {day:?}").into());
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(format!("not a day: {day:?}").into());
    }
    let ns = u64::try_from(days_since_1970(y, m, d))? * 86_400_000_000_000;
    Ok((ns, format!("{y:04}{m:02}{d:02}")))
}

/// Hands every record of a compressed file to `each`.
fn read_file(path: &Path, decompress: &str, each: &mut impl FnMut(&Record)) -> Res<()> {
    let mut words = decompress.split_whitespace();
    let program = words.next().ok_or("--decompress is empty")?;
    let mut child = Command::new(program)
        .args(words)
        .stdin(File::open(path).map_err(|e| format!("{}: {e}", path.display()))?)
        .stdout(Stdio::piped())
        .spawn()?;
    let mut from = BufReader::with_capacity(1 << 20, child.stdout.take().ok_or("no output")?);
    let mut bytes = [0; RECORD];
    loop {
        match from.read(&mut bytes[..1])? {
            0 => break,
            _ => from.read_exact(&mut bytes[1..]).map_err(|e| {
                if e.kind() == ErrorKind::UnexpectedEof {
                    format!("{} ends inside a record", path.display())
                } else {
                    format!("{}: {e}", path.display())
                }
            })?,
        }
        each(&Record::decode(&bytes));
    }
    if !child.wait()?.success() {
        return Err(format!("{program} failed on {}", path.display()).into());
    }
    Ok(())
}

fn tallies(all: &[Tally]) -> String {
    let each: Vec<String> = all
        .iter()
        .map(|t| format!("{{\"orders\":{:?},\"lots\":{:?}}}", t.orders, t.lots))
        .collect();
    format!("[{}]", each.join(","))
}

fn json(day: &str, r: &DayReport) -> String {
    let pair = |p: &[[Tally; 3]; 2]| format!("[{},{}]", tallies(&p[0]), tallies(&p[1]));
    let fields = [
        format!("\"day\":{day:?}"),
        format!("\"records\":{}", r.records),
        format!("\"off_grid\":{}", r.off_grid),
        format!("\"ends\":{:?}", r.ends),
        format!("\"repeated\":{}", r.repeated),
        format!("\"silences_us\":{:?}", r.silences_us),
        format!("\"looks\":{}", r.looks),
        format!("\"crossed\":{}", r.crossed),
        format!("\"one_sided\":{}", r.one_sided),
        format!("\"unseen\":{}", r.unseen),
        format!("\"owners\":{}", r.owners),
        format!("\"lives\":{}", pair(&r.lives)),
        format!("\"sizes\":{}", tallies(&r.sizes)),
        format!(
            "\"distances\":{}",
            tallies(std::slice::from_ref(&r.distances))
        ),
        format!("\"first\":{}", pair(&r.first)),
        format!("\"foretold\":{:?}", r.foretold),
        format!("\"joint\":{:?}", r.joint),
    ];
    format!("{{{}}}", fields.join(","))
}

fn run() -> Res<()> {
    let options = Options::read(std::env::args().skip(1))?;
    let day = options.need("day")?;
    let (start_ns, compact) = midnight(day)?;
    let dir = PathBuf::from(options.need("dir")?);
    let coin: String = options.or("coin", "btc".to_string())?;
    let decompress: String = options.or("decompress", "gzip -dc".to_string())?;
    let hours: u64 = options.or("until-hour", 24)?;
    let mut replay = Day::new(DaySetup {
        start_ns,
        lots_per_coin: options.or("lots-per-coin", 1_000)?,
        score: AnonymousSetup {
            horizon: options.or("horizon", 5.0)?,
            prior_seconds: PRIOR_SECONDS,
            memory_seconds: MEMORY_SECONDS,
            by_quantity: true,
        },
        ticks: 5,
        warm_up_us: options.or("warm-up-s", 3_600)? * 1_000_000,
        silence_us: options.or("silence-ms", 2_000)? * 1_000,
        look_us: 1_000_000,
        keep_every: 10,
        within_us: 5_000_000,
    });
    let open = |name: &str| -> std::io::Result<Option<BufWriter<File>>> {
        let path = options.0.get(name);
        path.map(|p| File::create(p).map(BufWriter::new))
            .transpose()
    };
    let mut out = open("looks-out")?;
    let mut distances = open("distances-out")?;
    let mut failed = None;
    let mut look = |l: Look| {
        let mut write = |to: &mut Option<BufWriter<File>>, row: &[f64]| {
            let Some(to) = to else { return };
            for x in row {
                if let Err(e) = to.write_all(&x.to_le_bytes()) {
                    failed = Some(e);
                }
            }
        };
        let head = [l.time_us as f64 / 1e6, l.mid2 as f64];
        write(&mut out, &[&head[..], &l.imbalance, &l.lots].concat());
        write(
            &mut distances,
            &[&head[..], &l.by_distance.concat()].concat(),
        );
    };
    for hour in 0..hours {
        let path = dir.join(format!("{compact}_{coin}_{hour:02}.data.gz"));
        read_file(&path, &decompress, &mut |r| replay.on(r, &mut look))?;
    }
    let report = replay.finish(hours * 3_600_000_000, &mut look);
    if let Some(e) = failed {
        return Err(e.into());
    }
    for mut to in [out, distances].into_iter().flatten() {
        to.flush()?;
    }
    println!("{}", json(day, &report));
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("order-log: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_are_counted_from_1970() {
        assert_eq!(midnight("1970-01-01").unwrap().0, 0);
        // 2000-03-01 is day 11017, 2026-12-31 day 20818.
        let day = |d: &str| midnight(d).unwrap().0 / 86_400_000_000_000;
        assert_eq!((day("2000-02-29"), day("2000-03-01")), (11_016, 11_017));
        assert_eq!((day("2025-12-31"), day("2026-01-01")), (20_453, 20_454));
        assert_eq!(midnight("2025-12-02").unwrap().1, "20251202");
        assert!(midnight("2025-13-01").is_err() && midnight("2025-12").is_err());
    }

    #[test]
    fn unknown_arguments_are_refused() {
        let read = |a: &[&str]| Options::read(a.iter().map(|s| s.to_string()));
        assert!(read(&["--day", "2025-12-02"]).is_ok());
        assert!(read(&["--days", "2025-12-02"]).is_err());
        assert!(read(&["--day"]).is_err());
        let bad = read(&["--horizon", "x"]).unwrap();
        assert!(bad.or("horizon", 5.0).is_err());
    }
}
