/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::sync::OnceLock;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecrawlInfo {
    pub reason: String,
    pub at_tick: u64,
    pub warning: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClockIdentity {
    start_time: u64,
    pid: u32,
    root_number: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClockState {
    identity: ClockIdentity,
    tick: u64,
    fresh_instance: bool,
    recrawl: Option<RecrawlInfo>,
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
        }
    }

    pub fn clock_prefix(&self) -> String {
        format!(
            "c:{}:{}:{}",
            self.identity.start_time, self.identity.pid, self.identity.root_number
        )
    }

    pub fn current_clock_string(&self) -> String {
        self.render_tick_clock(self.tick)
    }

    pub fn render_tick_clock(&self, tick: u64) -> String {
        format!("{}:{}", self.clock_prefix(), tick)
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

    pub fn query_is_fresh_instance(&self, since: Option<&str>) -> bool {
        let Some(since) = since else {
            return true;
        };

        if since == self.current_clock_string() {
            return false;
        }

        if self.fresh_instance {
            return true;
        }

        let Some(parsed) = parse_clock(since) else {
            return true;
        };

        match parsed {
            ParsedClock::Current {
                start_time,
                pid,
                root_number,
                tick,
            } => {
                start_time != self.identity.start_time
                    || pid != self.identity.pid
                    || root_number != self.identity.root_number
                    || tick > self.tick
            }
            ParsedClock::Legacy { .. } | ParsedClock::NamedCursor(_) => true,
        }
    }

    pub fn resolve_since_boundary(
        &self,
        since: Option<&str>,
        last_age_out_tick: u64,
        named_cursor_tick: Option<u64>,
    ) -> (Option<u64>, bool) {
        let Some(since) = since else {
            return (None, true);
        };

        if since == self.current_clock_string() {
            return (Some(self.tick), false);
        }

        match parse_clock(since) {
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
                    return (Some(0), true);
                }
                if tick > self.tick {
                    return (Some(0), false);
                }

                let is_fresh_instance = self.fresh_instance || tick < last_age_out_tick;
                (
                    Some(if is_fresh_instance { 0 } else { tick }),
                    is_fresh_instance,
                )
            }
            Some(ParsedClock::Legacy { .. }) => (Some(0), true),
            Some(ParsedClock::NamedCursor(_)) => {
                let tick = named_cursor_tick.unwrap_or(0);
                let is_fresh_instance =
                    named_cursor_tick.is_none() || self.fresh_instance || tick < last_age_out_tick;
                (
                    Some(if is_fresh_instance { 0 } else { tick }),
                    is_fresh_instance,
                )
            }
            None => (None, true),
        }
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
    }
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
        generation: u64,
        tick: u64,
    },
    NamedCursor(String),
}

pub fn parse_clock(clock: &str) -> Option<ParsedClock> {
    if let Some(cursor) = clock.strip_prefix("n:") {
        return Some(ParsedClock::NamedCursor(cursor.to_string()));
    }

    let mut parts = clock.split(':');
    if parts.next()? != "c" {
        return None;
    }

    let first = parts.next()?;
    let second = parts.next()?;
    let third = parts.next()?;

    if let Some(fourth) = parts.next() {
        if parts.next().is_some() {
            return None;
        }
        return Some(ParsedClock::Current {
            start_time: first.parse().ok()?,
            pid: second.parse().ok()?,
            root_number: third.parse().ok()?,
            tick: fourth.parse().ok()?,
        });
    }

    Some(ParsedClock::Legacy {
        generation: first.parse().ok()?,
        tick: second.parse().ok()?,
    })
}

fn process_start_time() -> u64 {
    static START_TIME: OnceLock<u64> = OnceLock::new();
    *START_TIME.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    })
}
