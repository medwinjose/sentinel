//! Reading Tardis.dev CSV files: `incremental_book_L2` rows and `trades` rows.
//!
//! Prices are stored as integer half-units (`price2 = 2 · price`), the grid of Deribit
//! BTC-PERPETUAL; a price off that grid is reported as such, not rounded. Amounts must be
//! integers. A file whose name ends in `.gz` is read through an external decompressor
//! (`gzip -dc` unless another command is given), any other file directly.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// Side of a level-2 row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BookSide {
    Bid,
    Ask,
    /// Neither `bid` nor `ask`; the replay drops and counts such rows.
    Unknown,
}

/// One row of an `incremental_book_L2` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct L2Row {
    /// Receive time, microseconds.
    pub local_ts: i64,
    /// Exchange time, microseconds.
    pub ts: i64,
    pub is_snapshot: bool,
    pub side: BookSide,
    /// Price in half-units; `None` when the price is not on the half-unit grid.
    pub price2: Option<i64>,
    pub amount: i64,
}

/// Taker side of a trade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TakerSide {
    Buy,
    Sell,
}

/// One row of a `trades` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TradeRow {
    pub local_ts: i64,
    pub ts: i64,
    pub id: i64,
    pub side: TakerSide,
    /// Price in half-units; `None` for a print off the book's grid (block trades), which
    /// the simulator ignores.
    pub price2: Option<i64>,
    /// Price in hundredths, exact for every print.
    pub price_e2: i64,
    pub amount: i64,
}

/// One input event in receive order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Book(L2Row),
    Trade(TradeRow),
}

impl Event {
    pub fn local_ts(&self) -> i64 {
        match self {
            Event::Book(r) => r.local_ts,
            Event::Trade(t) => t.local_ts,
        }
    }
}

/// Errors while reading input.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    /// Line number (1-based, header = 1) and description.
    Parse(u64, String),
    /// The decompressor exited unsuccessfully.
    Decompressor(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Io(e) => write!(f, "i/o error: {e}"),
            ReadError::Parse(line, msg) => write!(f, "line {line}: {msg}"),
            ReadError::Decompressor(msg) => write!(f, "decompressor: {msg}"),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        ReadError::Io(e)
    }
}

/// Parses a decimal price into half-units. `Ok(None)` if it is a valid number off the grid.
pub fn parse_price2(s: &str) -> Result<Option<i64>, String> {
    let (int_part, frac_part) = match s.split_once('.') {
        Some((a, b)) => (a, b),
        None => (s, ""),
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("not a price: {s:?}"));
    }
    if !frac_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("not a price: {s:?}"));
    }
    let whole: i64 = int_part
        .parse()
        .map_err(|_| format!("price out of range: {s:?}"))?;
    let frac = frac_part.trim_end_matches('0');
    let half = match frac {
        "" => 0,
        "5" => 1,
        _ => return Ok(None),
    };
    whole
        .checked_mul(2)
        .and_then(|w| w.checked_add(half))
        .map(Some)
        .ok_or_else(|| format!("price out of range: {s:?}"))
}

/// Parses a decimal price with at most two decimals into hundredths.
pub fn parse_price_e2(s: &str) -> Result<i64, String> {
    let (int_part, frac_part) = match s.split_once('.') {
        Some((a, b)) => (a, b),
        None => (s, ""),
    };
    let frac = frac_part.trim_end_matches('0');
    if int_part.is_empty()
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
        || frac.len() > 2
    {
        return Err(format!("not a price with at most two decimals: {s:?}"));
    }
    let whole: i64 = int_part
        .parse()
        .map_err(|_| format!("price out of range: {s:?}"))?;
    let cents: i64 = format!("{frac:0<2}").parse().unwrap_or(0);
    whole
        .checked_mul(100)
        .and_then(|w| w.checked_add(cents))
        .ok_or_else(|| format!("price out of range: {s:?}"))
}

/// Parses an integer amount, allowing a fractional part of zeros (`"120.0"`) and a sign.
pub fn parse_amount(s: &str) -> Result<i64, String> {
    let (int_part, frac_part) = match s.split_once('.') {
        Some((a, b)) => (a, b),
        None => (s, ""),
    };
    if !frac_part.bytes().all(|b| b == b'0') {
        return Err(format!("non-integer amounts are not supported: {s:?}"));
    }
    int_part
        .parse()
        .map_err(|_| format!("not an amount: {s:?}"))
}

fn parse_i64(s: &str, what: &str) -> Result<i64, String> {
    s.parse().map_err(|_| format!("not a {what}: {s:?}"))
}

/// A line reader that also owns the decompressor process, if any.
pub struct Source {
    reader: Box<dyn BufRead>,
    child: Option<Child>,
    line: u64,
    buf: String,
}

impl Source {
    /// Opens `path`; a `.gz` file is read through `decompress` (program and arguments; the
    /// path is appended).
    pub fn open(path: &Path, decompress: &[String]) -> Result<Source, ReadError> {
        let gz = path.extension().is_some_and(|e| e == "gz");
        if !gz {
            let f = File::open(path)?;
            return Ok(Source::from_reader(Box::new(BufReader::with_capacity(
                1 << 20,
                f,
            ))));
        }
        let (prog, args) = decompress
            .split_first()
            .ok_or_else(|| ReadError::Decompressor("empty decompressor command".into()))?;
        let mut child = Command::new(prog)
            .args(args)
            .arg(path)
            .stdout(Stdio::piped())
            .stdin(Stdio::null())
            .spawn()
            .map_err(|e| ReadError::Decompressor(format!("cannot start {prog:?}: {e}")))?;
        let out = child
            .stdout
            .take()
            .ok_or_else(|| ReadError::Decompressor("no stdout".into()))?;
        let mut s = Source::from_reader(Box::new(BufReader::with_capacity(1 << 20, out)));
        s.child = Some(child);
        Ok(s)
    }

    pub fn from_reader(reader: Box<dyn BufRead>) -> Source {
        Source {
            reader,
            child: None,
            line: 0,
            buf: String::new(),
        }
    }

    /// Next line without its line ending, or `None` at the end.
    fn next_line(&mut self) -> Result<Option<&str>, ReadError> {
        self.buf.clear();
        let n = self.reader.read_line(&mut self.buf)?;
        if n == 0 {
            self.finish()?;
            return Ok(None);
        }
        self.line += 1;
        let t = self.buf.trim_end_matches(['\n', '\r']);
        Ok(Some(t))
    }

    fn finish(&mut self) -> Result<(), ReadError> {
        if let Some(mut child) = self.child.take() {
            // Drain anything left so the process can exit.
            let mut sink = Vec::new();
            let _ = self.reader.read_to_end(&mut sink);
            let status = child.wait()?;
            if !status.success() {
                return Err(ReadError::Decompressor(format!("exited with {status}")));
            }
        }
        Ok(())
    }
}

/// Column positions read from a header line.
fn columns(header: &str, wanted: &[&str], line: u64) -> Result<Vec<usize>, ReadError> {
    let names: Vec<&str> = header.split(',').collect();
    wanted
        .iter()
        .map(|w| {
            names
                .iter()
                .position(|n| n == w)
                .ok_or_else(|| ReadError::Parse(line, format!("missing column {w:?}")))
        })
        .collect()
}

/// Reader of an `incremental_book_L2` file.
pub struct L2Reader {
    src: Source,
    cols: Vec<usize>,
    fields: Vec<usize>,
}

impl L2Reader {
    pub fn new(mut src: Source) -> Result<L2Reader, ReadError> {
        let header = match src.next_line()? {
            Some(h) => h.to_string(),
            None => return Err(ReadError::Parse(0, "empty file".into())),
        };
        let cols = columns(
            &header,
            &[
                "timestamp",
                "local_timestamp",
                "is_snapshot",
                "side",
                "price",
                "amount",
            ],
            1,
        )?;
        Ok(L2Reader {
            src,
            cols,
            fields: Vec::new(),
        })
    }

    pub fn next_row(&mut self) -> Result<Option<L2Row>, ReadError> {
        let line_no = self.src.line + 1;
        let Some(line) = self.src.next_line()? else {
            return Ok(None);
        };
        split_fields(line, &mut self.fields);
        let get = |i: usize| field(line, &self.fields, self.cols[i]);
        let parse = || -> Result<L2Row, String> {
            let ts = parse_i64(get(0).ok_or("missing timestamp")?, "timestamp")?;
            let local_ts = parse_i64(get(1).ok_or("missing local_timestamp")?, "timestamp")?;
            let is_snapshot = match get(2).ok_or("missing is_snapshot")? {
                "true" | "True" => true,
                "false" | "False" => false,
                s => return Err(format!("not a boolean: {s:?}")),
            };
            let side = match get(3).ok_or("missing side")? {
                "bid" => BookSide::Bid,
                "ask" => BookSide::Ask,
                _ => BookSide::Unknown,
            };
            let price2 = parse_price2(get(4).ok_or("missing price")?)?;
            let amount = parse_amount(get(5).ok_or("missing amount")?)?;
            Ok(L2Row {
                local_ts,
                ts,
                is_snapshot,
                side,
                price2,
                amount,
            })
        };
        parse().map(Some).map_err(|m| ReadError::Parse(line_no, m))
    }
}

/// Reader of a `trades` file.
pub struct TradeReader {
    src: Source,
    cols: Vec<usize>,
    fields: Vec<usize>,
}

impl TradeReader {
    pub fn new(mut src: Source) -> Result<TradeReader, ReadError> {
        let header = match src.next_line()? {
            Some(h) => h.to_string(),
            None => return Err(ReadError::Parse(0, "empty file".into())),
        };
        let cols = columns(
            &header,
            &[
                "timestamp",
                "local_timestamp",
                "id",
                "side",
                "price",
                "amount",
            ],
            1,
        )?;
        Ok(TradeReader {
            src,
            cols,
            fields: Vec::new(),
        })
    }

    pub fn next_row(&mut self) -> Result<Option<TradeRow>, ReadError> {
        let line_no = self.src.line + 1;
        let Some(line) = self.src.next_line()? else {
            return Ok(None);
        };
        split_fields(line, &mut self.fields);
        let get = |i: usize| field(line, &self.fields, self.cols[i]);
        let parse = || -> Result<TradeRow, String> {
            let ts = parse_i64(get(0).ok_or("missing timestamp")?, "timestamp")?;
            let local_ts = parse_i64(get(1).ok_or("missing local_timestamp")?, "timestamp")?;
            let id = parse_i64(get(2).ok_or("missing id")?, "trade id")?;
            let side = match get(3).ok_or("missing side")? {
                "buy" => TakerSide::Buy,
                "sell" => TakerSide::Sell,
                s => return Err(format!("not a trade side: {s:?}")),
            };
            let p = get(4).ok_or("missing price")?;
            let price2 = parse_price2(p)?;
            let price_e2 = parse_price_e2(p)?;
            let amount = parse_amount(get(5).ok_or("missing amount")?)?;
            if amount <= 0 {
                return Err(format!("trade amount not positive: {amount}"));
            }
            Ok(TradeRow {
                local_ts,
                ts,
                id,
                side,
                price2,
                price_e2,
                amount,
            })
        };
        parse().map(Some).map_err(|m| ReadError::Parse(line_no, m))
    }
}

/// Start offsets of the comma-separated fields of `line`.
fn split_fields(line: &str, starts: &mut Vec<usize>) {
    starts.clear();
    starts.push(0);
    for (i, b) in line.bytes().enumerate() {
        if b == b',' {
            starts.push(i + 1);
        }
    }
}

fn field<'a>(line: &'a str, starts: &[usize], i: usize) -> Option<&'a str> {
    let start = *starts.get(i)?;
    let end = starts.get(i + 1).map_or(line.len(), |&s| s - 1);
    line.get(start..end)
}

/// Merges the two files into one stream in receive order. At equal receive time trades come
/// first: the touch before a trade is the last book change received strictly before it.
pub struct Merged {
    l2: L2Reader,
    trades: TradeReader,
    next_l2: Option<L2Row>,
    next_trade: Option<TradeRow>,
}

impl Merged {
    pub fn new(mut l2: L2Reader, mut trades: TradeReader) -> Result<Merged, ReadError> {
        let next_l2 = l2.next_row()?;
        let next_trade = trades.next_row()?;
        Ok(Merged {
            l2,
            trades,
            next_l2,
            next_trade,
        })
    }

    pub fn next_event(&mut self) -> Result<Option<Event>, ReadError> {
        let take_trade = match (&self.next_l2, &self.next_trade) {
            (None, None) => return Ok(None),
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (Some(b), Some(t)) => t.local_ts <= b.local_ts,
        };
        if take_trade {
            let t = self.next_trade.take();
            self.next_trade = self.trades.next_row()?;
            Ok(t.map(Event::Trade))
        } else {
            let b = self.next_l2.take();
            self.next_l2 = self.l2.next_row()?;
            Ok(b.map(Event::Book))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_parse_onto_the_half_unit_grid() {
        assert_eq!(parse_price2("77454"), Ok(Some(154_908)));
        assert_eq!(parse_price2("77455.5"), Ok(Some(154_911)));
        assert_eq!(parse_price2("77455.50"), Ok(Some(154_911)));
        assert_eq!(parse_price2("77455.0"), Ok(Some(154_910)));
        assert_eq!(parse_price2("77455.25"), Ok(None));
        assert!(parse_price2("-1").is_err());
        assert!(parse_price2("1e5").is_err());
        assert!(parse_price2("").is_err());
    }

    #[test]
    fn trade_prices_parse_to_hundredths() {
        assert_eq!(parse_price_e2("86718.78"), Ok(8_671_878));
        assert_eq!(parse_price_e2("86718.5"), Ok(8_671_850));
        assert_eq!(parse_price_e2("86718"), Ok(8_671_800));
        assert!(parse_price_e2("1.234").is_err());
    }

    #[test]
    fn amounts_must_be_integers() {
        assert_eq!(parse_amount("120"), Ok(120));
        assert_eq!(parse_amount("120.0"), Ok(120));
        assert_eq!(parse_amount("-10"), Ok(-10));
        assert!(parse_amount("1.5").is_err());
    }

    fn source(text: &str) -> Source {
        Source::from_reader(Box::new(io::Cursor::new(text.to_string().into_bytes())))
    }

    #[test]
    fn trades_come_before_book_rows_at_equal_receive_time() {
        let l2 = "exchange,symbol,timestamp,local_timestamp,is_snapshot,side,price,amount\n\
                  d,s,1,10,true,bid,100,5\nd,s,2,20,false,ask,101,7\n";
        let tr = "exchange,symbol,timestamp,local_timestamp,id,side,price,amount\n\
                  d,s,2,20,1,buy,101,3\nd,s,3,30,2,sell,100.5,1\n";
        let mut m = Merged::new(
            L2Reader::new(source(l2)).unwrap(),
            TradeReader::new(source(tr)).unwrap(),
        )
        .unwrap();
        let mut order = Vec::new();
        while let Some(e) = m.next_event().unwrap() {
            order.push(match e {
                Event::Book(r) => format!("b{}", r.local_ts),
                Event::Trade(t) => format!("t{}", t.local_ts),
            });
        }
        assert_eq!(order, ["b10", "t20", "b20", "t30"]);
    }

    #[test]
    fn a_bad_row_names_its_line() {
        let l2 = "exchange,symbol,timestamp,local_timestamp,is_snapshot,side,price,amount\n\
                  d,s,1,10,true,bid,100,5\nd,s,1,10,maybe,bid,100,5\n";
        let mut r = L2Reader::new(source(l2)).unwrap();
        assert!(r.next_row().unwrap().is_some());
        match r.next_row() {
            Err(ReadError::Parse(3, _)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}
