/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The clock model of a view: the tick stream and its identity, the spelling
//! of clock strings (`c:<start>:<pid>:<root>:<tick>`, `n:<cursor>`), and
//! resolution of a query's `since` against them.

use std::collections::BTreeMap;
use std::sync::OnceLock;

const NAMED_CURSOR_PREFIX: &str = "n:";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecrawlInfo {
    pub reason: String,
    pub at_tick: u64,
    pub warning: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ClockIdentity {
    start_time: u64,
    pid: u32,
    root_number: u64,
}

/// What a `since` clock selects: the tick to compare against, and whether
/// the client has to treat the result as a fresh instance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SinceBoundary {
    pub tick: Option<u64>,
    pub is_fresh_instance: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClockState {
    identity: ClockIdentity,
    tick: u64,
    fresh_instance: bool,
    recrawl: Option<RecrawlInfo>,
    /// Tick of the last age-out; a clock older than it cannot be answered
    /// incrementally.
    last_age_out_tick: u64,
    /// Named cursors by cursor name (without the `n:` prefix).
    cursors: BTreeMap<String, u64>,
}

impl ClockState {
    pub fn new(root_number: u64) -> Self {
        Self {
            identity: ClockIdentity {
                start_time: process_start_time(),
                pid: std::process::id(),
                root_number,
            },
            tick: 0,
            fresh_instance: true,
            recrawl: None,
            last_age_out_tick: 0,
            cursors: BTreeMap::new(),
        }
    }

    pub fn clock_prefix(&self) -> String {
        format!(
            "c:{}:{}:{}",
            self.identity.start_time, self.identity.pid, self.identity.root_number
        )
    }

    pub fn current_clock_string(&self) -> String {
        render_clock(&self.clock_prefix(), self.tick)
    }

    pub fn tick(&self) -> u64 {
        self.tick
    }

    pub fn is_fresh_instance(&self) -> bool {
        self.fresh_instance
    }

    pub fn recrawl_info(&self) -> Option<RecrawlInfo> {
        self.recrawl.clone()
    }

    pub fn advance_tick(&mut self) -> u64 {
        self.tick += 1;
        self.fresh_instance = false;
        self.tick
    }

    pub fn mark_recrawl(&mut self, reason: impl Into<String>, warning: Option<String>) {
        self.recrawl = Some(RecrawlInfo {
            reason: reason.into(),
            at_tick: self.tick,
            warning,
        });
        // A recrawl discards the history represented by the current tick
        // stream. Keep the wire shape of the clock, but move to a new
        // identity so the old reset tick cannot be mistaken for this stream.
        self.identity.start_time = self.identity.start_time.saturating_add(1);
        self.tick = 0;
        self.fresh_instance = true;
        self.last_age_out_tick = 0;
        self.cursors.clear();
    }

    /// Forgets named cursors older than the current tick and makes older
    /// clocks fresh instances.
    pub fn age_out(&mut self) {
        self.last_age_out_tick = self.tick;
        let last_age_out_tick = self.last_age_out_tick;
        self.cursors.retain(|_, tick| *tick >= last_age_out_tick);
    }

    /// The cursors keyed the way clients spell them (`n:<name>`).
    pub fn named_cursors(&self) -> BTreeMap<String, u64> {
        self.cursors
            .iter()
            .map(|(name, tick)| (format!("{NAMED_CURSOR_PREFIX}{name}"), *tick))
            .collect()
    }

    /// Resolves a query's `since` clock. A named cursor moves to the current
    /// tick as a side effect, after its previous position was read.
    pub fn resolve_since(&mut self, since: Option<&str>) -> SinceBoundary {
        let Some(since) = since else {
            return SinceBoundary {
                tick: None,
                is_fresh_instance: true,
            };
        };

        if since == self.current_clock_string() {
            return SinceBoundary {
                tick: Some(self.tick),
                is_fresh_instance: false,
            };
        }

        let (tick, is_fresh_instance) = match parse_clock(since) {
            Some(ParsedClock::Current {
                start_time,
                pid,
                root_number,
                tick,
            }) => {
                let same_root = start_time == self.identity.start_time
                    && pid == self.identity.pid
                    && root_number == self.identity.root_number;
                if !same_root {
                    (Some(0), true)
                } else if tick > self.tick {
                    (Some(0), false)
                } else {
                    let fresh = self.fresh_instance || tick < self.last_age_out_tick;
                    (Some(if fresh { 0 } else { tick }), fresh)
                }
            }
            Some(ParsedClock::Legacy { .. }) => (Some(0), true),
            Some(ParsedClock::NamedCursor(name)) => {
                let previous = self.cursors.insert(name, self.tick);
                let tick = previous.unwrap_or(0);
                let fresh =
                    previous.is_none() || self.fresh_instance || tick < self.last_age_out_tick;
                (Some(if fresh { 0 } else { tick }), fresh)
            }
            None => (None, true),
        };
        SinceBoundary {
            tick,
            is_fresh_instance,
        }
    }
}

pub(crate) fn render_clock(prefix: &str, tick: u64) -> String {
    format!("{prefix}:{tick}")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParsedClock {
    Current {
        start_time: u64,
        pid: u32,
        root_number: u64,
        tick: u64,
    },
    Legacy {
        tick: u64,
    },
    NamedCursor(String),
}

impl ParsedClock {
    /// The tick a clock string names; a cursor has none until resolved.
    pub fn tick(&self) -> Option<u64> {
        match self {
            Self::Current { tick, .. } | Self::Legacy { tick, .. } => Some(*tick),
            Self::NamedCursor(_) => None,
        }
    }
}

pub fn parse_clock(clock: &str) -> Option<ParsedClock> {
    if let Some(cursor) = clock.strip_prefix(NAMED_CURSOR_PREFIX) {
        return Some(ParsedClock::NamedCursor(cursor.to_string()));
    }

    let mut parts = clock.split(':');
    if parts.next()? != "c" {
        return None;
    }

    // Upstream reads `c:<pid>:<ticks>` (pre-2.8.2) with a prefix scan, so any
    // trailing component after those two is ignored.
    match parts.collect::<Vec<_>>()[..] {
        [start_time, pid, root_number, tick] => Some(ParsedClock::Current {
            start_time: start_time.parse().ok()?,
            pid: pid.parse().ok()?,
            root_number: root_number.parse().ok()?,
            tick: tick.parse().ok()?,
        }),
        [pid, tick] | [pid, tick, _] => {
            pid.parse::<u64>().ok()?;
            Some(ParsedClock::Legacy {
                tick: tick.parse().ok()?,
            })
        }
        _ => None,
    }
}

pub(crate) fn now_unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .try_into()
        .unwrap_or(i64::MAX)
}

fn process_start_time() -> u64 {
    static START_TIME: OnceLock<u64> = OnceLock::new();
    *START_TIME.get_or_init(|| now_unix_seconds().unsigned_abs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_current_and_pre_2_8_2_clock_strings() {
        assert_eq!(
            parse_clock("c:100:200:3:4"),
            Some(ParsedClock::Current {
                start_time: 100,
                pid: 200,
                root_number: 3,
                tick: 4,
            })
        );
        assert_eq!(
            parse_clock("c:200:4"),
            Some(ParsedClock::Legacy { tick: 4 })
        );
        assert_eq!(parse_clock("c:1"), None);
        assert_eq!(parse_clock("c:1:2:3:4:5"), None);
        assert_eq!(parse_clock("c:x:2"), None);
        assert_eq!(parse_clock("x:1:2"), None);
    }

    #[test]
    fn pre_2_8_2_clock_is_a_fresh_instance_from_the_start() {
        let mut state = ClockState::new(1);
        assert_eq!(
            state.resolve_since(Some("c:200:4")),
            SinceBoundary {
                tick: Some(0),
                is_fresh_instance: true
            }
        );
    }

    #[test]
    fn named_cursors_are_fresh_once_then_resume_from_their_last_tick() {
        let mut state = ClockState::new(1);
        state.advance_tick();
        let first = state.resolve_since(Some("n:build"));
        assert!(first.is_fresh_instance);

        state.advance_tick();
        let second = state.resolve_since(Some("n:build"));
        assert_eq!(
            second,
            SinceBoundary {
                tick: Some(1),
                is_fresh_instance: false
            }
        );
        assert_eq!(
            state.named_cursors(),
            BTreeMap::from([("n:build".to_string(), 2)])
        );
    }
}
