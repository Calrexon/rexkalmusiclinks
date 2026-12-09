//! Route planner: outgoing connections leave from an address picked out of an IP block
//! (`ip_block`), so a source that limits one address (YouTube answering 429) sees many. The same
//! idea and the same four strategies as Lavalink's route planner, and the same
//! `/v4/routeplanner/*` status, so bots that show or free failing addresses keep working.
//!
//! - `rotate_on_ban`: one address until it gets a 429, then the next one.
//! - `load_balance`: a random address for every connection.
//! - `nano_switch`: the address follows the clock (a new one every nanosecond); for a /64.
//! - `rotating_nano_switch`: like `nano_switch` inside one /64 of a larger IPv6 block; a 429
//!   moves to the next /64.
//!
//! The server must be able to send from these addresses. On Linux, for an IPv6 block routed to
//! the server: `ip -6 route add local <block> dev lo` and `sysctl net.ipv6.ip_nonlocal_bind=1`.
//! A connection to a host without an address of the block's family (an IPv4-only host with an
//! IPv6 block) goes out the normal way.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// Resends of a request that got 429 unless configured ([`RoutePlanner::with_retry_limit`]).
pub const DEFAULT_RETRY_LIMIT: u32 = 3;

/// A failing address is skipped this long, then tried again (as in Lavalink).
pub const FAILING_FOR: Duration = Duration::from_secs(7 * 24 * 3600);

/// How the next address is picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    RotateOnBan,
    LoadBalance,
    NanoSwitch,
    RotatingNanoSwitch,
}

impl Strategy {
    /// `rotate_on_ban` or Lavalink's `RotateOnBan` (case and `_`/`-` do not matter).
    pub fn parse(s: &str) -> Option<Strategy> {
        let key: String = s
            .chars()
            .filter(|c| *c != '_' && *c != '-')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        Some(match key.as_str() {
            "rotateonban" => Strategy::RotateOnBan,
            "loadbalance" => Strategy::LoadBalance,
            "nanoswitch" => Strategy::NanoSwitch,
            "rotatingnanoswitch" => Strategy::RotatingNanoSwitch,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Strategy::RotateOnBan => "rotate_on_ban",
            Strategy::LoadBalance => "load_balance",
            Strategy::NanoSwitch => "nano_switch",
            Strategy::RotatingNanoSwitch => "rotating_nano_switch",
        }
    }

    /// The class name Lavalink reports in `/v4/routeplanner/status`.
    fn class(self) -> &'static str {
        match self {
            Strategy::RotateOnBan => "RotatingIpRoutePlanner",
            Strategy::LoadBalance => "BalancingIpRoutePlanner",
            Strategy::NanoSwitch => "NanoIpRoutePlanner",
            Strategy::RotatingNanoSwitch => "RotatingNanoIpRoutePlanner",
        }
    }
}

/// An IP block such as `2001:db8:1234::/48` or `203.0.113.8/29`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpBlock {
    /// The first address, as a number (IPv4 in the low 32 bits).
    base: u128,
    prefix: u8,
    v6: bool,
}

impl IpBlock {
    pub fn parse(s: &str) -> Result<IpBlock, String> {
        let (ip, prefix) = s
            .trim()
            .split_once('/')
            .ok_or_else(|| format!("{s:?} is not a block like 2001:db8::/48 (no /prefix)"))?;
        let ip: IpAddr = ip
            .parse()
            .map_err(|_| format!("{ip:?} is not an IP address"))?;
        let prefix: u8 = prefix
            .parse()
            .map_err(|_| format!("{prefix:?} is not a prefix length"))?;
        let (v6, bits, min) = match ip {
            IpAddr::V4(_) => (false, 32u8, 8u8),
            IpAddr::V6(_) => (true, 128, 16),
        };
        if prefix > bits || prefix < min {
            return Err(format!(
                "prefix /{prefix} must be between /{min} and /{bits}"
            ));
        }
        let host_bits = u32::from(bits - prefix);
        let n = number(ip);
        let base = if host_bits == 0 {
            n
        } else {
            n & !((1u128 << host_bits) - 1)
        };
        Ok(IpBlock { base, prefix, v6 })
    }

    pub fn is_v6(&self) -> bool {
        self.v6
    }

    fn host_bits(&self) -> u32 {
        u32::from(if self.v6 { 128 } else { 32 } - self.prefix)
    }

    /// Usable offsets: `lo..=hi`. The first address (a subnet's router / network address) and,
    /// in IPv4 blocks larger than a /31, the broadcast address are left out.
    fn range(&self) -> (u128, u128) {
        let last = (1u128 << self.host_bits()) - 1;
        match (self.v6, self.host_bits()) {
            (_, 0) => (0, 0),
            (false, 1) => (0, 1),
            (false, _) => (1, last - 1),
            (true, _) => (1, last),
        }
    }

    /// Number of addresses, as a decimal string (it can be larger than any JSON number).
    pub fn size(&self) -> String {
        if self.host_bits() == 128 {
            "340282366920938463463374607431768211456".into()
        } else {
            (1u128 << self.host_bits()).to_string()
        }
    }

    fn at(&self, offset: u128) -> IpAddr {
        address(self.base + offset, self.v6)
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        if ip.is_ipv6() != self.v6 {
            return false;
        }
        let hb = self.host_bits();
        let n = number(ip);
        if hb == 0 {
            n == self.base
        } else {
            n >> hb == self.base >> hb
        }
    }
}

impl std::fmt::Display for IpBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", address(self.base, self.v6), self.prefix)
    }
}

fn number(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(v) => u128::from(u32::from(v)),
        IpAddr::V6(v) => u128::from(v),
    }
}

fn address(n: u128, v6: bool) -> IpAddr {
    if v6 {
        IpAddr::V6(Ipv6Addr::from(n))
    } else {
        IpAddr::V4(Ipv4Addr::from(n as u32))
    }
}

struct State {
    /// Address → when it got a 429 (ms since 1970).
    failing: HashMap<IpAddr, u64>,
    /// `rotate_on_ban`: offset of the current address, and how many times it moved.
    current: u128,
    rotations: u64,
    /// `rotating_nano_switch`: which /64 of the block is in use.
    block_index: u128,
    rng: u64,
}

pub struct RoutePlanner {
    block: IpBlock,
    strategy: Strategy,
    /// Addresses of the block never used (Lavalink's `excludedIps`).
    excluded: std::collections::HashSet<IpAddr>,
    /// Resends of a request that got 429, each from another address (Lavalink's `retryLimit`).
    retry_limit: u32,
    started: Instant,
    state: Mutex<State>,
    /// Goes up whenever an address is marked failing, so open connections can check cheaply
    /// whether theirs was the one ([`RoutePlanner::generation`]).
    generation: AtomicU64,
}

impl std::fmt::Debug for RoutePlanner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutePlanner")
            .field("block", &self.block.to_string())
            .field("strategy", &self.strategy)
            .finish()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl RoutePlanner {
    pub fn new(block: IpBlock, strategy: Strategy) -> Result<RoutePlanner, String> {
        if strategy == Strategy::RotatingNanoSwitch && !(block.v6 && block.prefix <= 64) {
            return Err(format!(
                "rotating_nano_switch needs an IPv6 block of /64 or larger, not {block}"
            ));
        }
        let mut rng = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0x9e37_79b9, |d| d.as_nanos() as u64)
            | 1;
        let (lo, hi) = block.range();
        let current = random_below(&mut rng, hi - lo + 1);
        let blocks = if strategy == Strategy::RotatingNanoSwitch {
            1u128 << (64 - u32::from(block.prefix))
        } else {
            1
        };
        let block_index = random_below(&mut rng, blocks);
        Ok(RoutePlanner {
            block,
            strategy,
            excluded: std::collections::HashSet::new(),
            retry_limit: DEFAULT_RETRY_LIMIT,
            started: Instant::now(),
            state: Mutex::new(State {
                failing: HashMap::new(),
                current,
                rotations: 0,
                block_index,
                rng,
            }),
            generation: AtomicU64::new(0),
        })
    }

    /// Never uses these addresses; each must be inside the block.
    pub fn with_excluded(mut self, ips: impl IntoIterator<Item = IpAddr>) -> Result<Self, String> {
        for ip in ips {
            if !self.block.contains(ip) {
                return Err(format!("excluded address {ip} is not in {}", self.block));
            }
            self.excluded.insert(ip);
        }
        // Only possible for a block no larger than the list; checked address by address.
        let (lo, hi) = self.block.range();
        if self.excluded.len() as u128 > hi - lo
            && (lo..=hi).all(|o| self.excluded.contains(&self.block.at(o)))
        {
            return Err(format!("every address of {} is excluded", self.block));
        }
        Ok(self)
    }

    /// How many times a request that got 429 is sent again from another address (0: never).
    pub fn with_retry_limit(mut self, n: u32) -> Self {
        self.retry_limit = n;
        self
    }

    pub fn retry_limit(&self) -> u32 {
        self.retry_limit
    }

    pub fn block(&self) -> IpBlock {
        self.block
    }

    pub fn strategy(&self) -> Strategy {
        self.strategy
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn nanos(&self) -> u128 {
        self.started.elapsed().as_nanos()
    }

    /// The address the next connection leaves from.
    pub fn pick(&self) -> IpAddr {
        let (lo, hi) = self.block.range();
        let count = hi - lo + 1;
        let now = now_ms();
        let mut s = self.lock();
        s.failing
            .retain(|_, at| now.saturating_sub(*at) < FAILING_FOR.as_millis() as u64);
        match self.strategy {
            Strategy::RotateOnBan => {
                // Skip the failing ones; with every address failing, use the current one anyway.
                for _ in 0..count.min(1024) {
                    let ip = self.block.at(lo + s.current);
                    if !s.failing.contains_key(&ip) && !self.excluded.contains(&ip) {
                        return ip;
                    }
                    s.current = (s.current + 1) % count;
                    s.rotations += 1;
                }
                self.block.at(lo + s.current)
            }
            Strategy::LoadBalance => {
                let usable = |s: &State, ip: &IpAddr| {
                    !s.failing.contains_key(ip) && !self.excluded.contains(ip)
                };
                for _ in 0..16 {
                    let ip = self.block.at(lo + random_below(&mut s.rng, count));
                    if usable(&s, &ip) {
                        return ip;
                    }
                }
                // Mostly failing or excluded: walk on from a random address instead.
                let start = random_below(&mut s.rng, count);
                let walk = (0..count.min(1024)).map(|k| self.block.at(lo + (start + k) % count));
                let mut fallback = None;
                for ip in walk {
                    if usable(&s, &ip) {
                        return ip;
                    }
                    if fallback.is_none() && !self.excluded.contains(&ip) {
                        fallback = Some(ip);
                    }
                }
                fallback.unwrap_or_else(|| self.block.at(lo + start))
            }
            Strategy::NanoSwitch => {
                let start = self.nanos() % count;
                self.first_allowed((0..16).map(|k| self.block.at(lo + (start + k) % count)))
            }
            Strategy::RotatingNanoSwitch => {
                // Inside the current /64; offset 0 of it is left out.
                let low = 1 + self.nanos() % ((1u128 << 64) - 1);
                let base = s.block_index << 64;
                self.first_allowed((0..16).map(|k| {
                    self.block
                        .at(base | (1 + (low - 1 + k) % ((1u128 << 64) - 1)))
                }))
            }
        }
    }

    /// The first candidate that is not excluded (the first one if all are).
    fn first_allowed(&self, mut candidates: impl Iterator<Item = IpAddr>) -> IpAddr {
        let first = candidates.next().expect("at least one candidate");
        if !self.excluded.contains(&first) {
            return first;
        }
        candidates
            .find(|ip| !self.excluded.contains(ip))
            .unwrap_or(first)
    }

    /// `ip` got a 429: skip it from now on (and, for the rotating strategies, move on).
    pub fn mark_failing(&self, ip: IpAddr) {
        if !self.block.contains(ip) {
            return;
        }
        let (lo, hi) = self.block.range();
        let mut s = self.lock();
        let first = s.failing.insert(ip, now_ms()).is_none();
        match self.strategy {
            Strategy::RotateOnBan if self.block.at(lo + s.current) == ip => {
                s.current = (s.current + 1) % (hi - lo + 1);
                s.rotations += 1;
            }
            Strategy::RotatingNanoSwitch
                if number(ip) >> 64 == s.block_index_prefix(&self.block) =>
            {
                let blocks = 1u128 << (64 - u32::from(self.block.prefix));
                s.block_index = (s.block_index + 1) % blocks;
                s.rotations += 1;
            }
            _ => {}
        }
        drop(s);
        if first {
            tracing::warn!(address = %ip, "route planner: address got 429, marked failing");
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    pub fn is_failing(&self, ip: IpAddr) -> bool {
        self.lock().failing.contains_key(&ip)
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Frees one failing address; `false` if it was not failing.
    pub fn free(&self, ip: IpAddr) -> bool {
        self.lock().failing.remove(&ip).is_some()
    }

    pub fn free_all(&self) {
        self.lock().failing.clear();
    }

    /// `GET /v4/routeplanner/status` body (Lavalink's format; big numbers as strings).
    pub fn status(&self) -> Value {
        let (lo, _) = self.block.range();
        let s = self.lock();
        let mut failing: Vec<(&IpAddr, &u64)> = s.failing.iter().collect();
        failing.sort_by_key(|(_, at)| **at);
        let failing: Vec<Value> = failing
            .into_iter()
            .map(|(ip, at)| {
                json!({
                    "failingAddress": format!("/{ip}"),
                    "failingTimestamp": at,
                    "failingTime": java_date(*at),
                })
            })
            .collect();
        let mut details = json!({
            "ipBlock": {
                "type": if self.block.v6 { "Inet6Address" } else { "Inet4Address" },
                "size": self.block.size(),
            },
            "failingAddresses": failing,
        });
        let d = details.as_object_mut().expect("object");
        match self.strategy {
            Strategy::RotateOnBan => {
                d.insert("rotateIndex".into(), s.rotations.to_string().into());
                d.insert("ipIndex".into(), s.current.to_string().into());
                d.insert(
                    "currentAddress".into(),
                    format!("/{}", self.block.at(lo + s.current)).into(),
                );
            }
            Strategy::LoadBalance => {}
            Strategy::NanoSwitch => {
                d.insert(
                    "currentAddressIndex".into(),
                    self.nanos().to_string().into(),
                );
            }
            Strategy::RotatingNanoSwitch => {
                d.insert("blockIndex".into(), s.block_index.to_string().into());
                d.insert(
                    "currentAddressIndex".into(),
                    self.nanos().to_string().into(),
                );
            }
        }
        json!({ "class": self.strategy.class(), "details": details })
    }
}

impl State {
    /// The top 64 bits of the /64 in use (to tell whether a failing address is in it).
    fn block_index_prefix(&self, block: &IpBlock) -> u128 {
        (block.base >> 64) | self.block_index
    }
}

/// splitmix64; good enough to spread addresses (nothing secret depends on it).
fn next(rng: &mut u64) -> u64 {
    *rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *rng;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn random_below(rng: &mut u64, n: u128) -> u128 {
    if n <= 1 {
        return 0;
    }
    let r = (u128::from(next(rng)) << 64) | u128::from(next(rng));
    r % n
}

/// `Mon Nov 11 20:05:07 UTC 2019`, like Java's `Date.toString()` (Lavalink's `failingTime`).
fn java_date(ms: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = ms / 1000;
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{} {} {:02} {:02}:{:02}:{:02} UTC {}",
        DAYS[days.rem_euclid(7) as usize],
        MONTHS[(month - 1) as usize],
        day,
        rem / 3600,
        rem / 60 % 60,
        rem % 60,
        year
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_addresses_are_never_picked() {
        // A /29 is used from .1 to .6; all but .6 excluded.
        let block = IpBlock::parse("203.0.113.0/29").unwrap();
        let ex: Vec<IpAddr> = (1..=5)
            .map(|n| format!("203.0.113.{n}").parse().unwrap())
            .collect();
        for strategy in [
            Strategy::RotateOnBan,
            Strategy::LoadBalance,
            Strategy::NanoSwitch,
        ] {
            let p = RoutePlanner::new(block, strategy)
                .unwrap()
                .with_excluded(ex.iter().copied())
                .unwrap();
            for _ in 0..50 {
                assert_eq!(
                    p.pick(),
                    "203.0.113.6".parse::<IpAddr>().unwrap(),
                    "{strategy:?}"
                );
            }
        }
        // Outside the block, or the whole block: refused.
        assert!(
            RoutePlanner::new(block, Strategy::RotateOnBan)
                .unwrap()
                .with_excluded(["198.51.100.1".parse().unwrap()])
                .is_err()
        );
        let all: Vec<IpAddr> = (1..=6)
            .map(|n| format!("203.0.113.{n}").parse().unwrap())
            .collect();
        assert!(
            RoutePlanner::new(block, Strategy::RotateOnBan)
                .unwrap()
                .with_excluded(all)
                .is_err()
        );
        let p = RoutePlanner::new(block, Strategy::RotateOnBan).unwrap();
        assert_eq!(p.retry_limit(), DEFAULT_RETRY_LIMIT);
        assert_eq!(p.with_retry_limit(0).retry_limit(), 0);
    }

    fn planner(block: &str, s: Strategy) -> RoutePlanner {
        RoutePlanner::new(IpBlock::parse(block).unwrap(), s).unwrap()
    }

    #[test]
    fn blocks() {
        let b = IpBlock::parse("2001:db8:1234:5678::1/64").unwrap();
        assert_eq!(b.to_string(), "2001:db8:1234:5678::/64");
        assert_eq!(b.size(), "18446744073709551616");
        assert!(b.contains("2001:db8:1234:5678:ffff::1".parse().unwrap()));
        assert!(!b.contains("2001:db8:1234:5679::1".parse().unwrap()));
        assert!(!b.contains("10.0.0.1".parse().unwrap()));
        let v4 = IpBlock::parse("203.0.113.9/29").unwrap();
        assert_eq!(v4.to_string(), "203.0.113.8/29");
        assert_eq!(v4.range(), (1, 6));
        assert!(IpBlock::parse("2001:db8::").is_err());
        assert!(IpBlock::parse("2001:db8::/129").is_err());
        assert!(IpBlock::parse("10.0.0.0/4").is_err());
        assert!(IpBlock::parse("nope/64").is_err());
    }

    #[test]
    fn strategies_parse() {
        assert_eq!(Strategy::parse("RotateOnBan"), Some(Strategy::RotateOnBan));
        assert_eq!(
            Strategy::parse("rotating_nano_switch"),
            Some(Strategy::RotatingNanoSwitch)
        );
        assert_eq!(Strategy::parse("load-balance"), Some(Strategy::LoadBalance));
        assert_eq!(Strategy::parse("random"), None);
    }

    #[test]
    fn rotate_on_ban_moves_on_a_429() {
        let p = planner("203.0.113.8/29", Strategy::RotateOnBan);
        let a = p.pick();
        assert_eq!(p.pick(), a, "same address until it fails");
        p.mark_failing(a);
        let b = p.pick();
        assert_ne!(a, b);
        assert!(p.block().contains(b));
        let status = p.status();
        assert_eq!(status["class"], "RotatingIpRoutePlanner");
        assert_eq!(
            status["details"]["failingAddresses"][0]["failingAddress"],
            format!("/{a}")
        );
        assert_eq!(status["details"]["currentAddress"], format!("/{b}"));
        assert_eq!(status["details"]["ipBlock"]["type"], "Inet4Address");
        assert!(p.free(a));
        assert!(!p.free(a));
    }

    #[test]
    fn every_pick_is_inside_the_block() {
        for s in [
            Strategy::RotateOnBan,
            Strategy::LoadBalance,
            Strategy::NanoSwitch,
            Strategy::RotatingNanoSwitch,
        ] {
            let p = planner("2001:db8:aa00::/40", s);
            for _ in 0..200 {
                let ip = p.pick();
                assert!(p.block().contains(ip), "{s:?} {ip}");
                assert_ne!(number(ip) & 0xffff_ffff_ffff_ffff, 0, "{s:?} host part 0");
            }
        }
    }

    #[test]
    fn load_balance_spreads() {
        let p = planner("2001:db8::/64", Strategy::LoadBalance);
        let picks: std::collections::HashSet<IpAddr> = (0..50).map(|_| p.pick()).collect();
        assert!(picks.len() > 45);
    }

    #[test]
    fn rotating_nano_switch_changes_the_64() {
        let p = planner("2001:db8::/48", Strategy::RotatingNanoSwitch);
        let a = p.pick();
        let before = p.status()["details"]["blockIndex"].clone();
        p.mark_failing(a);
        assert_ne!(p.status()["details"]["blockIndex"], before);
        assert_ne!(number(p.pick()) >> 64, number(a) >> 64);
        assert!(
            RoutePlanner::new(
                IpBlock::parse("2001:db8::/96").unwrap(),
                Strategy::RotatingNanoSwitch
            )
            .is_err()
        );
    }

    #[test]
    fn outside_addresses_are_not_marked() {
        let p = planner("203.0.113.8/29", Strategy::LoadBalance);
        p.mark_failing("192.0.2.1".parse().unwrap());
        assert_eq!(p.generation(), 0);
        assert_eq!(p.status()["details"]["failingAddresses"], json!([]));
    }

    #[test]
    fn java_dates() {
        assert_eq!(java_date(1_573_502_707_545), "Mon Nov 11 20:05:07 UTC 2019");
        assert_eq!(java_date(0), "Thu Jan 01 00:00:00 UTC 1970");
    }
}
