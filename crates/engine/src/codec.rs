//! Stable, hand-written binary encodings for replay logs and output hashing.
//!
//! The byte layout is fixed here (little-endian integers, explicit one-byte
//! tags) so it cannot drift with a serde format crate or a compiler version.
//! Hashing uses 64-bit FNV-1a over those bytes; `std`'s `DefaultHasher` is not
//! stable across releases and is never used for this.

use std::fmt;
use std::io::{self, Read, Write};

use crate::messages::{CancelReason, Command, Event, RejectReason};
use crate::runtime::SeqEvent;
use crate::types::{AccountId, OrderId, OrderKind, Price, Qty, Side, StpMode};

/// 64-bit FNV-1a.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fnv1a(u64);

impl Fnv1a {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    /// A hasher in its initial state.
    #[must_use]
    pub const fn new() -> Self {
        Self(Self::OFFSET)
    }

    /// Mixes `bytes` into the state.
    pub fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    /// The current hash value.
    #[must_use]
    pub const fn finish(&self) -> u64 {
        self.0
    }
}

impl Default for Fnv1a {
    fn default() -> Self {
        Self::new()
    }
}

/// Running hash of an engine output stream, over [`encode_seq_event`] bytes.
#[derive(Debug, Clone, Default)]
pub struct OutputHasher {
    fnv: Fnv1a,
    buf: Vec<u8>,
    events: u64,
}

impl OutputHasher {
    /// An empty hasher.
    #[must_use]
    pub fn new() -> Self {
        Self {
            fnv: Fnv1a::new(),
            buf: Vec::with_capacity(64),
            events: 0,
        }
    }

    /// Mixes in one event.
    pub fn push(&mut self, event: &SeqEvent) {
        self.buf.clear();
        encode_seq_event(event, &mut self.buf);
        self.fnv.write(&self.buf);
        self.events += 1;
    }

    /// Events mixed in so far.
    #[must_use]
    pub fn events(&self) -> u64 {
        self.events
    }

    /// The hash of everything pushed so far.
    #[must_use]
    pub fn finish(&self) -> u64 {
        self.fnv.finish()
    }
}

fn side_byte(side: Side) -> u8 {
    match side {
        Side::Buy => 0,
        Side::Sell => 1,
    }
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_i64(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&v.to_le_bytes());
}

/// Appends the stable encoding of an output event.
pub fn encode_seq_event(e: &SeqEvent, out: &mut Vec<u8>) {
    put_u64(out, e.seq);
    match e.event {
        Event::Accepted {
            id,
            side,
            kind,
            qty,
        } => {
            out.push(0);
            put_u64(out, id.0);
            out.push(side_byte(side));
            put_kind(out, kind);
            put_i64(out, qty.0);
        }
        Event::Trade {
            maker_id,
            taker_id,
            price,
            qty,
            aggressor,
        } => {
            out.push(1);
            put_u64(out, maker_id.0);
            put_u64(out, taker_id.0);
            put_i64(out, price.0);
            put_i64(out, qty.0);
            out.push(side_byte(aggressor));
        }
        Event::Cancelled {
            id,
            remaining,
            reason,
        } => {
            out.push(2);
            put_u64(out, id.0);
            put_i64(out, remaining.0);
            out.push(match reason {
                CancelReason::UserRequested => 0,
                CancelReason::NoLiquidity => 1,
                CancelReason::SelfTrade => 2,
            });
        }
        Event::Rejected { id, reason } => {
            out.push(3);
            put_u64(out, id.0);
            out.push(match reason {
                RejectReason::DuplicateId => 0,
                RejectReason::UnknownId => 1,
                RejectReason::NonPositiveQty => 2,
                RejectReason::NonPositivePrice => 3,
                RejectReason::QtyTooLarge => 4,
                RejectReason::PriceOutOfRange => 5,
            });
        }
        Event::Amended {
            id,
            side,
            price,
            qty,
            priority_kept,
        } => {
            out.push(4);
            put_u64(out, id.0);
            out.push(side_byte(side));
            put_i64(out, price.0);
            put_i64(out, qty.0);
            out.push(u8::from(priority_kept));
        }
        Event::BookDelta { side, price, qty } => {
            out.push(5);
            out.push(side_byte(side));
            put_i64(out, price.0);
            put_i64(out, qty.0);
        }
    }
}

fn put_kind(out: &mut Vec<u8>, kind: OrderKind) {
    match kind {
        OrderKind::Limit { price } => {
            out.push(0);
            put_i64(out, price.0);
        }
        OrderKind::Market => out.push(1),
    }
}

fn stp_byte(stp: StpMode) -> u8 {
    match stp {
        StpMode::None => 0,
        StpMode::CancelNewest => 1,
        StpMode::CancelOldest => 2,
        StpMode::CancelBoth => 3,
    }
}

/// Appends the stable encoding of an input command.
///
/// Layout: tag `0` NewOrder `id:u64 side:u8 kind:u8 [price:i64 if limit] qty:i64`,
/// tag `1` Cancel `id:u64`, tag `2` Amend `id:u64 has_price:u8 [price:i64] qty:i64`,
/// tag `3` NewOrder with an account or a self-trade mode: the tag `0` body then
/// `account:u32 stp:u8` (`0` none, `1` cancel newest, `2` cancel oldest, `3`
/// cancel both). A new order with account `0` and no self-trade prevention is
/// always written as tag `0`, so logs without STP are byte-identical to those
/// of earlier versions.
pub fn encode_command(cmd: &Command, out: &mut Vec<u8>) {
    match *cmd {
        Command::NewOrder {
            id,
            side,
            kind,
            qty,
            account,
            stp,
        } => {
            let plain = account == AccountId(0) && stp == StpMode::None;
            out.push(if plain { 0 } else { 3 });
            put_u64(out, id.0);
            out.push(side_byte(side));
            put_kind(out, kind);
            put_i64(out, qty.0);
            if !plain {
                out.extend_from_slice(&account.0.to_le_bytes());
                out.push(stp_byte(stp));
            }
        }
        Command::Cancel { id } => {
            out.push(1);
            put_u64(out, id.0);
        }
        Command::Amend {
            id,
            new_price,
            new_qty,
        } => {
            out.push(2);
            put_u64(out, id.0);
            match new_price {
                Some(p) => {
                    out.push(1);
                    put_i64(out, p.0);
                }
                None => out.push(0),
            }
            put_i64(out, new_qty.0);
        }
    }
}

/// A malformed command encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    /// Byte offset of the problem within the decoded slice.
    pub offset: usize,
    /// What was wrong.
    pub what: &'static str,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at byte {}", self.what, self.offset)
    }
}

impl std::error::Error for DecodeError {}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn err(&self, what: &'static str) -> DecodeError {
        DecodeError {
            offset: self.pos,
            what,
        }
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        let b = *self.bytes.get(self.pos).ok_or(self.err("truncated"))?;
        self.pos += 1;
        Ok(b)
    }

    fn arr8(&mut self) -> Result<[u8; 8], DecodeError> {
        let end = self.pos + 8;
        let slice = self.bytes.get(self.pos..end).ok_or(self.err("truncated"))?;
        self.pos = end;
        let mut a = [0u8; 8];
        a.copy_from_slice(slice);
        Ok(a)
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        let end = self.pos + 4;
        let slice = self.bytes.get(self.pos..end).ok_or(self.err("truncated"))?;
        self.pos = end;
        let mut a = [0u8; 4];
        a.copy_from_slice(slice);
        Ok(u32::from_le_bytes(a))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        self.arr8().map(u64::from_le_bytes)
    }

    fn i64(&mut self) -> Result<i64, DecodeError> {
        self.arr8().map(i64::from_le_bytes)
    }

    fn side(&mut self) -> Result<Side, DecodeError> {
        match self.u8()? {
            0 => Ok(Side::Buy),
            1 => Ok(Side::Sell),
            _ => Err(self.err("bad side")),
        }
    }
}

/// Decodes one command from the start of `bytes`; returns it and its length.
///
/// # Errors
/// If the bytes are truncated or contain an unknown tag.
pub fn decode_command(bytes: &[u8]) -> Result<(Command, usize), DecodeError> {
    let mut c = Cursor { bytes, pos: 0 };
    let cmd = match c.u8()? {
        tag @ (0 | 3) => {
            let id = OrderId(c.u64()?);
            let side = c.side()?;
            let kind = match c.u8()? {
                0 => OrderKind::Limit {
                    price: Price(c.i64()?),
                },
                1 => OrderKind::Market,
                _ => return Err(c.err("bad order kind")),
            };
            let qty = Qty(c.i64()?);
            let (account, stp) = if tag == 3 {
                let account = AccountId(c.u32()?);
                let stp = match c.u8()? {
                    0 => StpMode::None,
                    1 => StpMode::CancelNewest,
                    2 => StpMode::CancelOldest,
                    3 => StpMode::CancelBoth,
                    _ => return Err(c.err("bad self-trade mode")),
                };
                (account, stp)
            } else {
                (AccountId(0), StpMode::None)
            };
            Command::NewOrder {
                id,
                side,
                kind,
                qty,
                account,
                stp,
            }
        }
        1 => Command::Cancel {
            id: OrderId(c.u64()?),
        },
        2 => {
            let id = OrderId(c.u64()?);
            let new_price = match c.u8()? {
                0 => None,
                1 => Some(Price(c.i64()?)),
                _ => return Err(c.err("bad price flag")),
            };
            Command::Amend {
                id,
                new_price,
                new_qty: Qty(c.i64()?),
            }
        }
        _ => return Err(c.err("bad command tag")),
    };
    Ok((cmd, c.pos))
}

/// Magic bytes at the start of an input log, including a format version.
pub const LOG_MAGIC: [u8; 8] = *b"TFCMDv1\0";

/// Writes an input log: [`LOG_MAGIC`], the command count as `u64`, then each
/// command in [`encode_command`] form.
///
/// # Errors
/// Any I/O error from `w`.
pub fn write_log<W: Write>(mut w: W, commands: &[Command]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(16 + commands.len() * 27);
    buf.extend_from_slice(&LOG_MAGIC);
    put_u64(&mut buf, commands.len() as u64);
    for cmd in commands {
        encode_command(cmd, &mut buf);
    }
    w.write_all(&buf)?;
    w.flush()
}

/// Reads a log written by [`write_log`].
///
/// # Errors
/// I/O errors, or `InvalidData` for a bad header, a malformed command, a count
/// mismatch or trailing bytes.
pub fn read_log<R: Read>(mut r: R) -> io::Result<Vec<Command>> {
    let mut bytes = Vec::new();
    r.read_to_end(&mut bytes)?;
    let invalid = |msg: String| io::Error::new(io::ErrorKind::InvalidData, msg);
    if bytes.len() < 16 || bytes[..8] != LOG_MAGIC {
        return Err(invalid("not a tickforge command log".into()));
    }
    let mut count = [0u8; 8];
    count.copy_from_slice(&bytes[8..16]);
    let count = usize::try_from(u64::from_le_bytes(count))
        .map_err(|_| invalid("command count too large".into()))?;
    let mut commands = Vec::with_capacity(count.min(bytes.len() / 9));
    let mut pos = 16;
    while pos < bytes.len() {
        let (cmd, len) =
            decode_command(&bytes[pos..]).map_err(|e| invalid(format!("{e} (log byte {pos})")))?;
        commands.push(cmd);
        pos += len;
    }
    if commands.len() != count {
        return Err(invalid(format!(
            "header says {count} commands, found {}",
            commands.len()
        )));
    }
    Ok(commands)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_matches_reference_vectors() {
        let hash = |s: &[u8]| {
            let mut h = Fnv1a::new();
            h.write(s);
            h.finish()
        };
        assert_eq!(hash(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(hash(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(hash(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn commands_round_trip_through_the_log() {
        let cmds = vec![
            Command::NewOrder {
                id: OrderId(1),
                side: Side::Buy,
                kind: OrderKind::Limit { price: Price(-5) },
                qty: Qty(i64::MAX),
                account: AccountId(0),
                stp: StpMode::None,
            },
            Command::NewOrder {
                id: OrderId(u64::MAX),
                side: Side::Sell,
                kind: OrderKind::Market,
                qty: Qty(0),
                account: AccountId(0),
                stp: StpMode::None,
            },
            Command::NewOrder {
                id: OrderId(2),
                side: Side::Buy,
                kind: OrderKind::Limit { price: Price(10) },
                qty: Qty(3),
                account: AccountId(u32::MAX),
                stp: StpMode::None,
            },
            Command::NewOrder {
                id: OrderId(4),
                side: Side::Sell,
                kind: OrderKind::Market,
                qty: Qty(1),
                account: AccountId(0),
                stp: StpMode::CancelBoth,
            },
            Command::NewOrder {
                id: OrderId(5),
                side: Side::Sell,
                kind: OrderKind::Limit { price: Price(11) },
                qty: Qty(2),
                account: AccountId(7),
                stp: StpMode::CancelNewest,
            },
            Command::NewOrder {
                id: OrderId(6),
                side: Side::Buy,
                kind: OrderKind::Limit { price: Price(12) },
                qty: Qty(2),
                account: AccountId(8),
                stp: StpMode::CancelOldest,
            },
            Command::Cancel { id: OrderId(7) },
            Command::Amend {
                id: OrderId(3),
                new_price: Some(Price(99)),
                new_qty: Qty(4),
            },
            Command::Amend {
                id: OrderId(3),
                new_price: None,
                new_qty: Qty(-1),
            },
        ];
        let mut bytes = Vec::new();
        write_log(&mut bytes, &cmds).unwrap();
        assert_eq!(read_log(bytes.as_slice()).unwrap(), cmds);

        let mut truncated = bytes.clone();
        truncated.pop();
        assert!(read_log(truncated.as_slice()).is_err());
        bytes[0] = b'X';
        assert!(read_log(bytes.as_slice()).is_err());
    }

    #[test]
    fn plain_new_orders_keep_the_original_encoding() {
        let order = |account, stp| Command::NewOrder {
            id: OrderId(9),
            side: Side::Sell,
            kind: OrderKind::Market,
            qty: Qty(4),
            account,
            stp,
        };
        let mut plain = Vec::new();
        encode_command(&order(AccountId(0), StpMode::None), &mut plain);
        assert_eq!(
            plain,
            [0, 9, 0, 0, 0, 0, 0, 0, 0, 1, 1, 4, 0, 0, 0, 0, 0, 0, 0]
        );
        let mut stp = Vec::new();
        encode_command(&order(AccountId(0x0102), StpMode::CancelOldest), &mut stp);
        assert_eq!(stp[0], 3);
        assert_eq!(stp[1..plain.len()], plain[1..]);
        assert_eq!(stp[plain.len()..], [2, 1, 0, 0, 2]);
        let mut bad = stp.clone();
        *bad.last_mut().unwrap() = 4;
        assert!(decode_command(&bad).is_err());
    }

    #[test]
    fn self_trade_cancel_reason_is_pinned() {
        let mut buf = Vec::new();
        encode_seq_event(
            &SeqEvent {
                seq: 0,
                event: Event::Cancelled {
                    id: OrderId(1),
                    remaining: Qty(1),
                    reason: CancelReason::SelfTrade,
                },
            },
            &mut buf,
        );
        assert_eq!(buf.last(), Some(&2));
    }

    #[test]
    fn event_encoding_is_pinned() {
        let mut buf = Vec::new();
        encode_seq_event(
            &SeqEvent {
                seq: 1,
                event: Event::BookDelta {
                    side: Side::Sell,
                    price: Price(2),
                    qty: Qty(3),
                },
            },
            &mut buf,
        );
        assert_eq!(
            buf,
            [1, 0, 0, 0, 0, 0, 0, 0, 5, 1, 2, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0]
        );
    }
}
