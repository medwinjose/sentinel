//! What the fuzz targets run. Each function takes one input, drives a parser
//! or the state behind it, and panics when a property does not hold. The
//! targets in `fuzz_targets/` only pass libFuzzer's input on.

use sentinel_gateway::feed::{FeedMsg, FeedRequest};
use sentinel_gateway::gateway::{Gateway, GatewayConfig};
use sentinel_gateway::protocol::{content, ClientMsg, FrameBuffer, ServerMsg, MAX_FRAME};
use sentinel_gateway::telemetry::{Page, Registry, TraceRing};

pub mod bft;
pub mod feed;
pub mod gateway;
pub mod log;
pub mod replica;

/// Every frame of `parts` in order, and whether the stream ended in an error.
fn frames<'a>(parts: impl Iterator<Item = &'a [u8]>) -> (Vec<Vec<u8>>, bool) {
    let mut fb = FrameBuffer::default();
    let mut out = Vec::new();
    for p in parts {
        fb.push(p);
        loop {
            match fb.next_frame() {
                Ok(Some(f)) => out.push(f),
                Ok(None) => break,
                Err(_) => return (out, true),
            }
        }
        assert!(fb.pending() < 2 + MAX_FRAME, "more than a frame held back");
    }
    (out, false)
}

/// The first byte says how the rest is cut; the rest is a byte stream.
pub fn messages(data: &[u8]) {
    let Some((&cut, stream)) = data.split_first() else {
        return;
    };
    let whole = frames(std::iter::once(stream));
    let cuts = frames(stream.chunks(usize::from(cut).max(1)));
    assert_eq!(whole, cuts, "the frames depend on how the bytes were cut");
    for f in &whole.0 {
        decoders(f);
    }
    // The stream itself as one frame's content: most bytes never frame.
    decoders(stream);
}

/// A decoder either refuses or gives the message these bytes encode.
fn decoders(f: &[u8]) {
    if let Ok(m) = ClientMsg::decode(f) {
        assert_eq!(content(&m.encode()), f, "{m:?}");
    }
    if let Ok(m) = ServerMsg::decode(f) {
        assert_eq!(content(&m.encode()), f, "{m:?}");
    }
    if let Ok(m) = FeedMsg::decode(f) {
        assert_eq!(content(&m.encode()), f, "{m:?}");
    }
    if let Ok(m) = FeedRequest::decode(f) {
        assert_eq!(content(&m.encode()), f, "{m:?}");
    }
}

/// Any request head gets one complete response.
pub fn http(data: &[u8]) {
    let page = |traces| Page {
        registry: Registry::default(),
        traces,
    };
    for page in [page(None), page(Some(TraceRing::default().into()))] {
        let traces = page.traces.is_some();
        let bytes = page.answer(data);
        let text = std::str::from_utf8(&bytes).expect("a text response");
        let (head, body) = text.split_once("\r\n\r\n").expect("a whole head");
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap_or_default();
        let length = lines
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .and_then(|l| l.parse().ok());
        assert_eq!(length, Some(body.len()));
        let known =
            data.starts_with(b"GET /metrics") || (traces && data.starts_with(b"GET /trace"));
        match status {
            "HTTP/1.1 200 OK" => assert!(known, "a page for an unknown request"),
            "HTTP/1.1 404 Not Found" | "HTTP/1.1 405 Method Not Allowed" => {}
            other => panic!("status {other:?}"),
        }
    }
}

/// A gateway with orders of three clients resting, used to make valid states.
fn busy_state() -> Vec<u8> {
    use sentinel_gateway::protocol::{Request, SIDE_ASK, SIDE_BID};
    let mut gw = Gateway::new(GatewayConfig::default(), Default::default());
    let mut next = [1u64; 3];
    for i in 0..24u64 {
        let client = (i % 3) as usize;
        let bid = i % 2 == 0;
        let request = match i {
            20 => Request::Cancel { cl_ord_id: 2 },
            21 => Request::Kill { target: 0 },
            _ => Request::NewOrder {
                cl_ord_id: i + 1,
                side: if bid { SIDE_BID } else { SIDE_ASK },
                price: 100 + (i % 5) as i64 * if bid { -1 } else { 1 },
                quantity: i + 1,
            },
        };
        let done = gw.apply_logged(client as u32, next[client], request);
        assert!(done.is_ok(), "{done:?}");
        next[client] += 1;
    }
    gw.encode_state()
}

/// First byte: how many changes to make to a valid state (0: the rest of the
/// input is the state itself). Each change is three bytes: a place (two) and
/// what to put there.
pub fn state(data: &[u8]) {
    let Some((&changes, rest)) = data.split_first() else {
        return;
    };
    let bytes = if changes == 0 {
        rest.to_vec()
    } else {
        let mut s = busy_state();
        for c in rest.chunks_exact(3).take(usize::from(changes)) {
            let at = usize::from(u16::from_le_bytes([c[0], c[1]])) % s.len();
            s[at] = c[2];
        }
        s
    };
    let cfg = GatewayConfig::default();
    if let Ok(gw) = Gateway::decode_state(cfg, &bytes) {
        assert!(gw.encode_state() == bytes, "a state with two encodings");
        gateway::serves(gw);
    }
}
