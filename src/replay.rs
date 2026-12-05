//! Command-stream recording and replay (spec §9, M10).
//!
//! A run recorded with `run --record` is written to `out/run_<seed>.cmds`:
//!
//! ```text
//! # yubi-mm command stream v1
//! # run strategy=as_tox_gov regime=calm seed=1000
//! # engine initial_reference=10000 collar_ticks=500 compaction_min_tombstones=64 compaction_ratio_pct=50
//! 1 S PostOnly
//! 2 P 0 1 B L 9999 5 GTC 1 CT
//! ...
//! # events count=123456 fnv1a64=0123456789abcdef
//! ```
//!
//! One line per [`SequencedCommand`]; `#` lines are header and trailer.
//! `replay` rebuilds a fresh [`Engine`] from the header's parameters, applies
//! every command, and checks the event count and the FNV-1a digest of the
//! canonical event encoding ([`encode_event`]) against the trailer: the
//! engine is a pure function of its commands (§3), so the events must be
//! identical. The canonical text encoding is stable across builds, unlike
//! `Debug` output or `std`'s `DefaultHasher`.
//!
//! Line formats (fields separated by one space):
//!
//! | command | format |
//! |---|---|
//! | `Place` | `seq P request_id account B/S L/M price/- qty GTC/IOC/FOK post_only(0/1) CT/CM/CB` |
//! | `Cancel` | `seq C account order_id` |
//! | `ReduceQty` | `seq R account order_id new_qty` |
//! | `Replace` | `seq X request_id account order_id price qty` |
//! | `SetStatus` | `seq S PreOpen/PostOnly/Open/Closed` |

use crate::engine::{
    AccountId, CancelReason, Command, Compaction, Engine, EngineParams, Event, ExpireReason,
    MarketStatus, OrderId, OrderKind, OrderRequest, RejectReason, SequencedCommand, Side, StpMode,
    TimeInForce,
};
use std::fmt::Write as _;

pub const MAGIC: &str = "# yubi-mm command stream v1";

fn side(s: Side) -> &'static str {
    match s {
        Side::Buy => "B",
        Side::Sell => "S",
    }
}

fn status(s: MarketStatus) -> &'static str {
    match s {
        MarketStatus::PreOpen => "PreOpen",
        MarketStatus::PostOnly => "PostOnly",
        MarketStatus::Open => "Open",
        MarketStatus::Closed => "Closed",
    }
}

/// One command as one line (no newline).
pub fn encode_command(sc: &SequencedCommand) -> String {
    let seq = sc.seq;
    match &sc.cmd {
        Command::Place(r) => format!(
            "{seq} P {} {} {} {} {} {} {} {} {}",
            r.request_id,
            r.account.0,
            side(r.side),
            match r.kind {
                OrderKind::Limit => "L",
                OrderKind::Market => "M",
            },
            r.price.map_or("-".to_string(), |p| p.to_string()),
            r.qty,
            match r.tif {
                TimeInForce::Gtc => "GTC",
                TimeInForce::Ioc => "IOC",
                TimeInForce::Fok => "FOK",
            },
            u8::from(r.post_only),
            match r.stp {
                StpMode::CancelTaker => "CT",
                StpMode::CancelMaker => "CM",
                StpMode::CancelBoth => "CB",
            }
        ),
        Command::Cancel { account, order_id } => format!("{seq} C {} {}", account.0, order_id.0),
        Command::ReduceQty {
            account,
            order_id,
            new_qty,
        } => format!("{seq} R {} {} {new_qty}", account.0, order_id.0),
        Command::Replace {
            request_id,
            account,
            order_id,
            price,
            qty,
        } => format!(
            "{seq} X {request_id} {} {} {price} {qty}",
            account.0, order_id.0
        ),
        Command::SetStatus(s) => format!("{seq} S {}", status(*s)),
    }
}

/// Parse one command line (the inverse of [`encode_command`]).
pub fn decode_command(line: &str) -> Result<SequencedCommand, String> {
    let f: Vec<&str> = line.split(' ').collect();
    let err = |what: &str| format!("bad command line {line:?}: {what}");
    let num = |i: usize| -> Result<u64, String> {
        f.get(i)
            .ok_or_else(|| err("too few fields"))?
            .parse::<u64>()
            .map_err(|e| err(&e.to_string()))
    };
    let acct = |i: usize| -> Result<AccountId, String> {
        u32::try_from(num(i)?)
            .map(AccountId)
            .map_err(|e| err(&e.to_string()))
    };
    let want = |n: usize| {
        if f.len() == n {
            Ok(())
        } else {
            Err(err(&format!("expected {n} fields, got {}", f.len())))
        }
    };
    let seq = num(0)?;
    let cmd = match f.get(1).copied() {
        Some("P") => {
            want(11)?;
            Command::Place(OrderRequest {
                request_id: num(2)?,
                account: acct(3)?,
                side: match f[4] {
                    "B" => Side::Buy,
                    "S" => Side::Sell,
                    _ => return Err(err("side")),
                },
                kind: match f[5] {
                    "L" => OrderKind::Limit,
                    "M" => OrderKind::Market,
                    _ => return Err(err("kind")),
                },
                price: if f[6] == "-" { None } else { Some(num(6)?) },
                qty: num(7)?,
                tif: match f[8] {
                    "GTC" => TimeInForce::Gtc,
                    "IOC" => TimeInForce::Ioc,
                    "FOK" => TimeInForce::Fok,
                    _ => return Err(err("tif")),
                },
                post_only: match f[9] {
                    "0" => false,
                    "1" => true,
                    _ => return Err(err("post_only")),
                },
                stp: match f[10] {
                    "CT" => StpMode::CancelTaker,
                    "CM" => StpMode::CancelMaker,
                    "CB" => StpMode::CancelBoth,
                    _ => return Err(err("stp")),
                },
            })
        }
        Some("C") => {
            want(4)?;
            Command::Cancel {
                account: acct(2)?,
                order_id: OrderId(num(3)?),
            }
        }
        Some("R") => {
            want(5)?;
            Command::ReduceQty {
                account: acct(2)?,
                order_id: OrderId(num(3)?),
                new_qty: num(4)?,
            }
        }
        Some("X") => {
            want(7)?;
            Command::Replace {
                request_id: num(2)?,
                account: acct(3)?,
                order_id: OrderId(num(4)?),
                price: num(5)?,
                qty: num(6)?,
            }
        }
        Some("S") => {
            want(3)?;
            Command::SetStatus(match f[2] {
                "PreOpen" => MarketStatus::PreOpen,
                "PostOnly" => MarketStatus::PostOnly,
                "Open" => MarketStatus::Open,
                "Closed" => MarketStatus::Closed,
                _ => return Err(err("status")),
            })
        }
        _ => return Err(err("unknown command tag")),
    };
    Ok(SequencedCommand { seq, cmd })
}

fn reject(r: RejectReason) -> &'static str {
    match r {
        RejectReason::MarketNotOpen => "MarketNotOpen",
        RejectReason::QuantityNotPositive => "QuantityNotPositive",
        RejectReason::PriceRequired => "PriceRequired",
        RejectReason::PriceNotAllowed => "PriceNotAllowed",
        RejectReason::PostOnlyRequiresLimit => "PostOnlyRequiresLimit",
        RejectReason::PostOnlyWouldCross => "PostOnlyWouldCross",
        RejectReason::SelfTradePrevented => "SelfTradePrevented",
        RejectReason::UnknownOrder => "UnknownOrder",
        RejectReason::OutsideCollar => "OutsideCollar",
        RejectReason::NoReferencePrice => "NoReferencePrice",
        RejectReason::QuantityNotReduced => "QuantityNotReduced",
        RejectReason::RiskInventoryCap => "RiskInventoryCap",
        RejectReason::RiskOrderQty => "RiskOrderQty",
        RejectReason::RiskQuoteDistance => "RiskQuoteDistance",
        RejectReason::RiskMsgRate => "RiskMsgRate",
        RejectReason::RiskKillSwitch => "RiskKillSwitch",
        RejectReason::RiskFlattenOnly => "RiskFlattenOnly",
        RejectReason::RiskSelfCross => "RiskSelfCross",
    }
}

fn opt(x: Option<u64>) -> String {
    x.map_or("-".to_string(), |v| v.to_string())
}

/// Canonical one-line encoding of an event (stable across builds; the input
/// of the replay digest and the golden file).
pub fn encode_event(e: &Event) -> String {
    match e {
        Event::Accepted {
            request_id,
            order_id,
            account,
            side: s,
            price,
            qty,
            resting_qty,
        } => format!(
            "Accepted req={request_id} oid={} acct={} {} px={} qty={qty} resting={resting_qty}",
            order_id.0,
            account.0,
            side(*s),
            opt(*price)
        ),
        Event::Rejected {
            request_id,
            account,
            order_id,
            reason,
        } => format!(
            "Rejected req={} acct={} oid={} {}",
            opt(*request_id),
            account.0,
            opt(order_id.map(|o| o.0)),
            reject(*reason)
        ),
        Event::Fill {
            fill_id,
            maker_order_id,
            maker_account,
            taker_order_id,
            taker_account,
            taker_side,
            price,
            qty,
        } => format!(
            "Fill id={}.{} maker={}/{} taker={}/{} {} px={price} qty={qty}",
            fill_id.seq,
            fill_id.n,
            maker_order_id.0,
            maker_account.0,
            taker_order_id.0,
            taker_account.0,
            side(*taker_side)
        ),
        Event::Cancelled {
            order_id,
            account,
            qty,
            reason,
        } => format!(
            "Cancelled oid={} acct={} qty={qty} {}",
            order_id.0,
            account.0,
            match reason {
                CancelReason::UserRequested => "UserRequested",
                CancelReason::Replaced => "Replaced",
                CancelReason::SelfTradeMaker => "SelfTradeMaker",
                CancelReason::SessionClosed => "SessionClosed",
            }
        ),
        Event::Reduced {
            order_id,
            account,
            removed_qty,
            new_qty,
        } => format!(
            "Reduced oid={} acct={} removed={removed_qty} new={new_qty}",
            order_id.0, account.0
        ),
        Event::Expired {
            request_id,
            order_id,
            account,
            qty,
            reason,
        } => format!(
            "Expired req={request_id} oid={} acct={} qty={qty} {}",
            order_id.0,
            account.0,
            match reason {
                ExpireReason::Unfilled => "Unfilled",
                ExpireReason::FokUnfillable => "FokUnfillable",
                ExpireReason::SelfTradePrevented => "SelfTradePrevented",
            }
        ),
        Event::StatusChanged { status: s } => format!("StatusChanged {}", status(*s)),
    }
}

/// FNV-1a 64 over the canonical event lines (each followed by `\n`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Digest {
    pub count: u64,
    pub hash: u64,
}

impl Default for Digest {
    fn default() -> Self {
        Digest {
            count: 0,
            hash: 0xcbf2_9ce4_8422_2325,
        }
    }
}

impl Digest {
    pub fn push(&mut self, e: &Event) {
        self.count += 1;
        for b in encode_event(e).bytes().chain(std::iter::once(b'\n')) {
            self.hash ^= u64::from(b);
            self.hash = self.hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    pub fn trailer(&self) -> String {
        format!("# events count={} fnv1a64={:016x}", self.count, self.hash)
    }
}

/// A recorded command stream with the digest of the events it produced.
#[derive(Debug, Clone, Default)]
pub struct Recording {
    pub commands: Vec<SequencedCommand>,
    pub digest: Digest,
}

impl Recording {
    pub fn push(&mut self, sc: &SequencedCommand, events: &[Event]) {
        self.commands.push(sc.clone());
        for e in events {
            self.digest.push(e);
        }
    }

    /// The `.cmds` file text. `run` is a free-form description line.
    pub fn to_text(&self, run: &str, p: &EngineParams) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "{MAGIC}");
        let _ = writeln!(s, "# run {run}");
        let _ = writeln!(
            s,
            "# engine initial_reference={} collar_ticks={} compaction_min_tombstones={} \
             compaction_ratio_pct={}",
            p.initial_reference,
            p.collar_ticks,
            p.compaction.min_tombstones,
            p.compaction.ratio_pct
        );
        for c in &self.commands {
            let _ = writeln!(s, "{}", encode_command(c));
        }
        let _ = writeln!(s, "{}", self.digest.trailer());
        s
    }
}

/// A parsed `.cmds` file.
#[derive(Debug, Clone)]
pub struct CmdFile {
    pub params: EngineParams,
    pub commands: Vec<SequencedCommand>,
    /// `None` if the file has no trailer (e.g. a hand-written golden input).
    pub expected: Option<Digest>,
}

fn kv<'a>(line: &'a str, key: &str) -> Result<&'a str, String> {
    line.split(' ')
        .find_map(|f| f.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .ok_or_else(|| format!("missing {key}= in {line:?}"))
}

pub fn parse_cmds(text: &str) -> Result<CmdFile, String> {
    let mut lines = text.lines();
    if lines.next() != Some(MAGIC) {
        return Err(format!(
            "not a command stream (first line must be {MAGIC:?})"
        ));
    }
    let (mut params, mut commands, mut expected) = (None, Vec::new(), None);
    for (n, line) in lines.enumerate() {
        let parse = |k: &str| -> Result<u64, String> {
            kv(line, k)?
                .parse()
                .map_err(|e| format!("line {}: {k}: {e}", n + 2))
        };
        if line.starts_with("# engine ") {
            params = Some(EngineParams {
                initial_reference: parse("initial_reference")?,
                collar_ticks: parse("collar_ticks")?,
                compaction: Compaction {
                    min_tombstones: parse("compaction_min_tombstones")? as usize,
                    ratio_pct: u8::try_from(parse("compaction_ratio_pct")?)
                        .map_err(|e| format!("line {}: compaction_ratio_pct: {e}", n + 2))?,
                },
            });
        } else if line.starts_with("# events ") {
            let hash = u64::from_str_radix(kv(line, "fnv1a64")?, 16)
                .map_err(|e| format!("line {}: fnv1a64: {e}", n + 2))?;
            expected = Some(Digest {
                count: parse("count")?,
                hash,
            });
        } else if line.starts_with('#') || line.is_empty() {
            continue;
        } else {
            commands.push(decode_command(line).map_err(|e| format!("line {}: {e}", n + 2))?);
        }
    }
    Ok(CmdFile {
        params: params.ok_or("missing `# engine ...` header line")?,
        commands,
        expected,
    })
}

/// Rebuild a fresh engine from the file and apply every command; returns
/// the events (in order) and their digest.
pub fn replay(file: &CmdFile) -> Result<(Vec<Event>, Digest), String> {
    if file.params.collar_ticks >= file.params.initial_reference {
        return Err("engine header: collar_ticks must be < initial_reference".into());
    }
    let mut engine = Engine::new(file.params);
    let (mut events, mut d) = (Vec::new(), Digest::default());
    let mut last = None;
    for sc in &file.commands {
        if last.is_some_and(|l| sc.seq <= l) {
            return Err(format!("command seq {} is not increasing", sc.seq));
        }
        last = Some(sc.seq);
        for e in engine.apply(sc) {
            d.push(&e);
            events.push(e);
        }
    }
    engine
        .check_invariants()
        .map_err(|e| format!("after replay: {e}"))?;
    Ok((events, d))
}

/// Replay and compare against the file's trailer.
pub fn verify(file: &CmdFile) -> Result<Digest, String> {
    let (_, d) = replay(file)?;
    match file.expected {
        None => Err("no `# events ...` trailer to verify against".into()),
        Some(x) if x == d => Ok(d),
        Some(x) => Err(format!(
            "replay diverged: recorded {} events fnv1a64={:016x}, replayed {} events \
             fnv1a64={:016x}",
            x.count, x.hash, d.count, d.hash
        )),
    }
}
