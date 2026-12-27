//! How much one address may upload. Every address has an allowance that fills up again over time.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// How much an address may spend at once. Someone skipping through their library uploads a cover
/// for every album they land on.
const BURST: f64 = 30.;
/// How much it gets back every second.
const REFILL: f64 = 1. / 15.;
/// How many times the allowance of one address an IPv6 `/48` gets, which many households may
/// share. In the three hours a cover is kept that is 250 of the heaviest pictures, so one site does
/// not fill the memory for covers.
const SITE: f64 = 3.;
/// The same for an IPv6 `/32`, which is mostly one provider with all its customers.
const PROVIDER: f64 = 64.;
/// How often addresses whose allowance is full again are forgotten.
const SWEEP: Duration = Duration::from_secs(60);

/// What every address has left.
pub struct Rate(Mutex<Spent>);

struct Spent {
    /// What is left to every network that spent something lately, and since when that is so.
    left: HashMap<Network, (f64, Instant)>,
    swept: Instant,
}

/// A part of the internet that an allowance belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Network {
    /// An IPv4 address or an IPv6 `/64`.
    Address(IpAddr),
    /// An IPv6 `/48`.
    Site(Ipv6Addr),
    /// An IPv6 `/32`.
    Provider(Ipv6Addr),
}

impl Network {
    /// Every network an upload or a connection from `ip` counts against.
    pub fn of(ip: IpAddr) -> Vec<Self> {
        match ip.to_canonical() {
            IpAddr::V4(v4) => vec![Self::Address(v4.into())],
            IpAddr::V6(v6) => {
                let cut =
                    |bits: u32| Ipv6Addr::from_bits(v6.to_bits() & (u128::MAX << (128 - bits)));
                vec![
                    Self::Address(cut(64).into()),
                    Self::Site(cut(48)),
                    Self::Provider(cut(32)),
                ]
            }
        }
    }

    /// How many times the allowance of one address it gets.
    fn share(self) -> f64 {
        match self {
            Self::Address(_) => 1.,
            Self::Site(_) => SITE,
            Self::Provider(_) => PROVIDER,
        }
    }

    /// What it has by `now` when it had `left` at `at`.
    fn has(self, (left, at): (f64, Instant), now: Instant) -> f64 {
        let back = (now - at).as_secs_f64() * REFILL * self.share();
        (left + back).min(BURST * self.share())
    }
}

impl Rate {
    pub fn new() -> Self {
        Self(Mutex::new(Spent {
            left: HashMap::new(),
            swept: Instant::now(),
        }))
    }

    /// Takes `cost` from the allowance of every network `ip` is in, or answers how long until all
    /// of them have that much.
    pub fn spend(&self, ip: IpAddr, cost: f64) -> Result<(), Duration> {
        let now = Instant::now();
        let mut spent = self.0.lock().expect("rate lock");
        if now - spent.swept >= SWEEP {
            spent.swept = now;
            spent
                .left
                .retain(|network, kept| network.has(*kept, now) < BURST * network.share());
        }
        let mut wait = 0f64;
        let mut after = Vec::new();
        for network in Network::of(ip) {
            let has = match spent.left.get(&network) {
                Some(kept) => network.has(*kept, now),
                None => BURST * network.share(),
            };
            wait = wait.max((cost - has) / (REFILL * network.share()));
            after.push((network, (has - cost, now)));
        }
        if wait > 0. {
            return Err(Duration::from_secs_f64(wait));
        }
        spent.left.extend(after);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many uploads in a row the addresses `from` lists are let make.
    fn taken(rate: &Rate, from: impl Iterator<Item = String>) -> usize {
        from.take_while(|ip| rate.spend(ip.parse().unwrap(), 1.).is_ok())
            .count()
    }

    #[tokio::test(start_paused = true)]
    async fn an_allowance_is_shared_by_the_networks_around_an_address() {
        let rate = Rate::new();
        let one = || std::iter::repeat("2001:db8:1:1::1".to_owned());
        assert_eq!(taken(&rate, one()), 30);
        tokio::time::sleep(Duration::from_secs(46)).await;
        assert_eq!(taken(&rate, one()), 3);
        let site = (2..1_000).map(|net| format!("2001:db8:2:{net:x}::1"));
        assert_eq!(taken(&rate, site), 90);
        let provider = (3..5_000).map(|net| format!("2001:db8:{net:x}::1"));
        assert!((1_800..1_850).contains(&taken(&rate, provider)));
        let other = || std::iter::repeat("::ffff:203.0.113.1".to_owned());
        assert_eq!(taken(&rate, other()), 30);
        // full allowances are forgotten
        tokio::time::sleep(Duration::from_secs(450)).await;
        assert_eq!(taken(&rate, other()), 30);
        assert_eq!(rate.0.lock().unwrap().left.len(), 1);
    }
}
