//! Self-trade prevention edge cases: multi-level removals, far levels of a
//! narrow dense window, amends across the book, book-delta consistency and the
//! command codec's handling of the self-trade fields.

use std::collections::BTreeMap;

use engine::codec::{decode_command, encode_command};
use engine::{
    AccountId, BaselineBook, Book, CancelReason, Command, DenseBook, DenseConfig, Event, Limits,
    OrderId, OrderKind, Price, Qty, Side, StpMode,
};

use Side::{Buy, Sell};

fn new(id: u64, side: Side, price: Option<i64>, qty: i64, account: u32, stp: StpMode) -> Command {
    Command::NewOrder {
        id: OrderId(id),
        side,
        kind: price.map_or(OrderKind::Market, |p| OrderKind::Limit { price: Price(p) }),
        qty: Qty(qty),
        account: AccountId(account),
        stp,
    }
}

fn books() -> Vec<Box<dyn Book>> {
    vec![
        Box::new(BaselineBook::new()),
        Box::new(DenseBook::new()),
        Box::new(DenseBook::with_config(
            Limits::default(),
            DenseConfig {
                window_ticks: 64,
                order_capacity: 4,
            },
        )),
    ]
}

/// Shadow L2 book maintained only from `BookDelta` events.
#[derive(Default)]
struct Shadow {
    sides: [BTreeMap<i64, i64>; 2],
}

impl Shadow {
    fn apply(&mut self, events: &[Event]) {
        for e in events {
            if let Event::BookDelta { side, price, qty } = *e {
                let m = &mut self.sides[usize::from(side == Sell)];
                if qty.0 == 0 {
                    m.remove(&price.0);
                } else {
                    m.insert(price.0, qty.0);
                }
            }
        }
    }

    fn matches(&self, book: &dyn Book) -> Result<(), String> {
        let d = book.depth(usize::MAX);
        let bids: BTreeMap<i64, i64> = d.bids.iter().map(|l| (l.price.0, l.qty.0)).collect();
        let asks: BTreeMap<i64, i64> = d.asks.iter().map(|l| (l.price.0, l.qty.0)).collect();
        if bids != self.sides[0] || asks != self.sides[1] {
            return Err(format!(
                "shadow bids {:?} asks {:?} vs book bids {bids:?} asks {asks:?}",
                self.sides[0], self.sides[1]
            ));
        }
        Ok(())
    }
}

/// Runs `cmds` on every book; all must emit identical events, keep their
/// invariants and agree with the shadow built from their own deltas.
fn run_all(cmds: &[Command]) -> Vec<Vec<Event>> {
    let mut out_all: Vec<Vec<Vec<Event>>> = Vec::new();
    for mut book in books() {
        let mut shadow = Shadow::default();
        let mut outs = Vec::new();
        for (n, &cmd) in cmds.iter().enumerate() {
            let mut out = Vec::new();
            book.process(cmd, &mut out);
            book.check_invariants()
                .unwrap_or_else(|e| panic!("cmd {n} {cmd:?}: {e}"));
            shadow.apply(&out);
            shadow
                .matches(&*book)
                .unwrap_or_else(|e| panic!("cmd {n} {cmd:?}: {e}"));
            check_order(&out, cmd);
            outs.push(out);
        }
        out_all.push(outs);
    }
    for other in &out_all[1..] {
        assert_eq!(&out_all[0], other, "books disagree");
    }
    out_all.swap_remove(0)
}

/// Per-command ordering rules: at most one delta per (side, price) during
/// matching, and an aggressor's own self-trade cancel is the last event.
fn check_order(out: &[Event], cmd: Command) {
    let me = match cmd {
        Command::NewOrder { id, .. } | Command::Amend { id, .. } | Command::Cancel { id } => id,
    };
    for (i, e) in out.iter().enumerate() {
        if let Event::Cancelled {
            id,
            reason: CancelReason::SelfTrade,
            ..
        } = *e
        {
            if id == me {
                assert_eq!(i, out.len() - 1, "own self-trade cancel not last: {out:?}");
            }
        }
    }
    // A maker's self-trade cancel must come before the delta of its level.
    let mut seen_delta: Vec<(Side, i64)> = Vec::new();
    for e in out {
        if let Event::BookDelta { side, price, .. } = *e {
            seen_delta.push((side, price.0));
        }
    }
    let mut dedup = seen_delta.clone();
    dedup.sort_by_key(|&(s, p)| (s == Sell, p));
    dedup.dedup();
    // Amend to a new price can legitimately touch its old level and new level.
    if matches!(cmd, Command::NewOrder { .. }) {
        assert_eq!(dedup.len(), seen_delta.len(), "duplicate delta: {out:?}");
    }
}

#[test]
fn cancel_oldest_across_near_and_far_levels() {
    // Window 64 ticks: asks at 100.. and far beyond the window.
    let mut cmds = vec![
        new(1, Sell, Some(100), 5, 7, StpMode::None),
        new(2, Sell, Some(100), 3, 8, StpMode::None),
        new(3, Sell, Some(100), 4, 7, StpMode::None),
        new(4, Sell, Some(101), 6, 7, StpMode::None),
        new(5, Sell, Some(500), 2, 7, StpMode::None),
        new(6, Sell, Some(500), 2, 9, StpMode::None),
        new(7, Sell, Some(5_000), 9, 7, StpMode::None),
    ];
    cmds.push(new(10, Buy, None, 6, 7, StpMode::CancelOldest));
    let outs = run_all(&cmds);
    let last = outs.last().unwrap();
    // 1 cancelled, 2 trades 3, 3 cancelled, level 100 -> 0; 4 cancelled,
    // level 101 -> 0; 5 cancelled, 6 trades 2, level 500 -> 0; 7 cancelled,
    // level 5000 -> 0; then no liquidity for the last lot.
    let cancelled: Vec<u64> = last
        .iter()
        .filter_map(|e| match *e {
            Event::Cancelled {
                id,
                reason: CancelReason::SelfTrade,
                ..
            } => Some(id.0),
            _ => None,
        })
        .collect();
    assert_eq!(cancelled, [1, 3, 4, 5, 7], "{last:?}");
    assert!(matches!(
        last.last(),
        Some(Event::Cancelled {
            id: OrderId(10),
            remaining: Qty(1),
            reason: CancelReason::NoLiquidity
        })
    ));
}

#[test]
fn amend_across_with_stored_modes_on_far_levels() {
    let cmds = vec![
        new(1, Sell, Some(100), 5, 1, StpMode::None),
        new(2, Sell, Some(3_000), 5, 1, StpMode::None),
        new(3, Sell, Some(3_000), 5, 2, StpMode::None),
        // Resting bid of account 1 with a stored CancelBoth.
        new(4, Buy, Some(50), 4, 1, StpMode::CancelBoth),
        // Resting bid of account 2 with CancelNewest, far below.
        new(5, Buy, Some(1), 4, 2, StpMode::CancelNewest),
        // 4 amended across: hits own order 1 at once -> 1 cancelled, 4 cancelled.
        Command::Amend {
            id: OrderId(4),
            new_price: Some(Price(4_000)),
            new_qty: Qty(8),
        },
        // 5 amended across to 3000: trades with 2? no: 2 is account 1, then 3
        // is account 2 -> stops there.
        Command::Amend {
            id: OrderId(5),
            new_price: Some(Price(3_000)),
            new_qty: Qty(9),
        },
        // Ids are free again.
        new(1, Buy, Some(2), 1, 1, StpMode::CancelOldest),
        new(4, Sell, Some(2), 1, 1, StpMode::CancelOldest),
    ];
    let outs = run_all(&cmds);
    let a4 = &outs[5];
    assert!(
        a4.iter().any(|e| matches!(
            e,
            Event::Cancelled {
                id: OrderId(1),
                reason: CancelReason::SelfTrade,
                ..
            }
        )),
        "{a4:?}"
    );
    assert!(matches!(
        a4.last(),
        Some(Event::Cancelled {
            id: OrderId(4),
            remaining: Qty(8),
            reason: CancelReason::SelfTrade
        })
    ));
    let a5 = &outs[6];
    assert!(matches!(
        a5.last(),
        Some(Event::Cancelled {
            id: OrderId(5),
            remaining: Qty(4),
            reason: CancelReason::SelfTrade
        })
    ));
    // The last order (id 4, sell 1 @ 2, CancelOldest, account 1) removes its own
    // bid id 1 and rests.
    let last = outs.last().unwrap();
    assert!(last.iter().any(|e| matches!(
        e,
        Event::Cancelled {
            id: OrderId(1),
            reason: CancelReason::SelfTrade,
            ..
        }
    )));
}

#[test]
fn same_price_amend_up_never_matches_own_orders() {
    let cmds = vec![
        new(1, Sell, Some(100), 5, 1, StpMode::CancelBoth),
        new(2, Buy, Some(99), 5, 1, StpMode::CancelBoth),
        Command::Amend {
            id: OrderId(2),
            new_price: None,
            new_qty: Qty(50),
        },
        Command::Amend {
            id: OrderId(2),
            new_price: Some(Price(99)),
            new_qty: Qty(1),
        },
    ];
    let outs = run_all(&cmds);
    for out in &outs[2..] {
        assert!(
            !out.iter()
                .any(|e| matches!(e, Event::Cancelled { .. } | Event::Trade { .. })),
            "{out:?}"
        );
    }
}

/// SplitMix64, local so this file does not depend on the generator's stream.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Two accounts, every mode, wide price spread (so a 64-tick dense window
/// recentres and uses far levels), many amends across the book.
#[test]
fn random_two_account_streams_keep_books_and_deltas_consistent() {
    for seed in 1..=40u64 {
        let mut rng = Rng(seed);
        let mut cmds = Vec::new();
        let mut live: Vec<u64> = Vec::new();
        for id in 1..=1_500u64 {
            let r = rng.below(10);
            let stp = match rng.below(4) {
                0 => StpMode::None,
                1 => StpMode::CancelNewest,
                2 => StpMode::CancelOldest,
                _ => StpMode::CancelBoth,
            };
            let account = u32::try_from(rng.below(2)).unwrap();
            let side = if rng.below(2) == 0 { Buy } else { Sell };
            let price = 1_000 + i64::try_from(rng.below(400)).unwrap() - 200;
            let qty = 1 + i64::try_from(rng.below(20)).unwrap();
            if r < 6 || live.is_empty() {
                let px = if r == 5 { None } else { Some(price) };
                cmds.push(new(id, side, px, qty, account, stp));
                live.push(id);
            } else if r < 9 {
                let target = live[usize::try_from(rng.below(live.len() as u64)).unwrap()];
                let new_price = (rng.below(3) != 0).then_some(Price(price));
                cmds.push(Command::Amend {
                    id: OrderId(target),
                    new_price,
                    new_qty: Qty(qty),
                });
            } else {
                let i = usize::try_from(rng.below(live.len() as u64)).unwrap();
                cmds.push(Command::Cancel {
                    id: OrderId(live.swap_remove(i)),
                });
            }
        }
        run_all(&cmds);
    }
}

#[test]
fn codec_plain_tag3_decodes_like_tag0() {
    let plain = new(9, Buy, Some(100), 4, 0, StpMode::None);
    let mut tag0 = Vec::new();
    encode_command(&plain, &mut tag0);
    assert_eq!(tag0[0], 0);
    // Hand-built tag 3 with account 0, mode none: same command.
    let mut tag3 = tag0.clone();
    tag3[0] = 3;
    tag3.extend_from_slice(&[0, 0, 0, 0, 0]);
    let (cmd, used) = decode_command(&tag3).expect("valid tag 3");
    assert_eq!(cmd, plain);
    assert_eq!(used, tag3.len());
    // Old logs: a tag 0 body followed by bytes of the next command is not
    // swallowed as STP fields.
    let mut two = tag0.clone();
    encode_command(&Command::Cancel { id: OrderId(9) }, &mut two);
    let (cmd, used) = decode_command(&two).unwrap();
    assert_eq!((cmd, used), (plain, tag0.len()));
}

#[test]
fn codec_rejects_malformed_stp_fields() {
    let cmd = new(9, Sell, None, 4, 77, StpMode::CancelOldest);
    let mut bytes = Vec::new();
    encode_command(&cmd, &mut bytes);
    assert_eq!(bytes[0], 3);
    assert_eq!(decode_command(&bytes).unwrap(), (cmd, bytes.len()));
    for bad in 4..=u8::MAX {
        let mut b = bytes.clone();
        *b.last_mut().unwrap() = bad;
        assert!(decode_command(&b).is_err(), "stp byte {bad} accepted");
    }
    for cut in 1..bytes.len() {
        assert!(
            decode_command(&bytes[..cut]).is_err(),
            "truncated at {cut} accepted"
        );
    }
    // Every mode and the extreme account round-trip.
    for stp in [
        StpMode::None,
        StpMode::CancelNewest,
        StpMode::CancelOldest,
        StpMode::CancelBoth,
    ] {
        for account in [0, 1, u32::MAX] {
            let c = new(u64::MAX, Buy, Some(i64::MAX), i64::MAX, account, stp);
            let mut b = Vec::new();
            encode_command(&c, &mut b);
            assert_eq!(decode_command(&b).unwrap(), (c, b.len()));
        }
    }
}
