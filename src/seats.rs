//! How many connections and uploads one address may hold at once. A download nobody reads and an upload
//! that never ends keep their place for as long as one may last, so without this a single visitor could
//! take them all.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use crate::rate::Network;

/// How many places a network may hold.
#[derive(Clone, Copy)]
pub struct Limits {
    /// For an IPv4 address or an IPv6 `/64`.
    pub address: usize,
    /// For an IPv6 `/48`.
    pub site: usize,
    /// For an IPv6 `/32`.
    pub provider: usize,
}

/// The places every network holds.
#[derive(Clone)]
pub struct Seats {
    held: Arc<Mutex<HashMap<Network, usize>>>,
    limits: Limits,
}

/// A place that counts against the networks of its client until it is dropped.
pub struct Seat {
    networks: Vec<Network>,
    seats: Seats,
}

impl Seats {
    pub fn new(limits: Limits) -> Self {
        Self {
            held: Arc::default(),
            limits,
        }
    }

    /// Counts one more place of `ip`, or answers `None` when a network it is in holds as many as
    /// it may.
    pub fn take(&self, ip: IpAddr) -> Option<Seat> {
        let networks = Network::of(ip);
        let mut held = self.held.lock().expect("seats lock");
        let full = |network: &Network| {
            let most = match network {
                Network::Address(_) => self.limits.address,
                Network::Site(_) => self.limits.site,
                Network::Provider(_) => self.limits.provider,
            };
            held.get(network).is_some_and(|count| *count >= most)
        };
        if networks.iter().any(full) {
            return None;
        }
        for network in &networks {
            *held.entry(*network).or_default() += 1;
        }
        drop(held);
        Some(Seat {
            networks,
            seats: self.clone(),
        })
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut held = self.seats.held.lock().expect("seats lock");
        for network in &self.networks {
            if let Some(count) = held.get_mut(network) {
                *count -= 1;
                if *count == 0 {
                    held.remove(network);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_network_holds_only_so_many_places_until_one_ends() {
        let limits = Limits {
            address: 32,
            site: 64,
            provider: 256,
        };
        let seats = Seats::new(limits);
        let take = |ip: String| seats.take(ip.parse().unwrap());
        let mut one: Vec<Seat> = (0..100)
            .map_while(|_| take("203.0.113.1".to_owned()))
            .collect();
        assert_eq!(one.len(), limits.address);
        assert!(take("203.0.113.2".to_owned()).is_some());
        one.pop();
        assert!(take("203.0.113.1".to_owned()).is_some());

        let site = (0..1_000).map_while(|net| take(format!("2001:db8:1:{net:x}::1")));
        let site: Vec<Seat> = site.collect();
        assert_eq!(site.len(), limits.site);
        let provider = (2..1_000).map_while(|net| take(format!("2001:db8:{net:x}::1")));
        let provider: Vec<Seat> = provider.collect();
        assert_eq!(site.len() + provider.len(), limits.provider);
        drop((one, site, provider));
        assert!(seats.held.lock().unwrap().is_empty());
    }
}
