//! How many connections one address may hold at once. A download nobody reads keeps its connection for
//! as long as one may last, so without this a single visitor could take them all.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use crate::rate::Network;

/// How many connections an address holds at most.
const ADDRESS: usize = 32;
/// How many an IPv6 `/48` does.
const SITE: usize = 64;
/// How many an IPv6 `/32` does.
const PROVIDER: usize = 256;

/// The connections every network holds.
#[derive(Clone, Default)]
pub struct Seats(Arc<Mutex<HashMap<Network, usize>>>);

/// A connection that counts against the networks of its client until it is dropped.
pub struct Seat {
    networks: Vec<Network>,
    seats: Seats,
}

impl Seats {
    /// Counts one more connection of `ip`, or answers `None` when a network it is in holds as many as
    /// it may.
    pub fn take(&self, ip: IpAddr) -> Option<Seat> {
        let networks = Network::of(ip);
        let mut held = self.0.lock().expect("seats lock");
        let full = |network: &Network| {
            let most = match network {
                Network::Address(_) => ADDRESS,
                Network::Site(_) => SITE,
                Network::Provider(_) => PROVIDER,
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
        let mut held = self.seats.0.lock().expect("seats lock");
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
    fn a_network_holds_only_so_many_connections_until_one_ends() {
        let seats = Seats::default();
        let take = |ip: String| seats.take(ip.parse().unwrap());
        let mut one: Vec<Seat> = (0..100)
            .map_while(|_| take("203.0.113.1".to_owned()))
            .collect();
        assert_eq!(one.len(), ADDRESS);
        assert!(take("203.0.113.2".to_owned()).is_some());
        one.pop();
        assert!(take("203.0.113.1".to_owned()).is_some());

        let site = (0..1_000).map_while(|net| take(format!("2001:db8:1:{net:x}::1")));
        let site: Vec<Seat> = site.collect();
        assert_eq!(site.len(), SITE);
        let provider = (2..1_000).map_while(|net| take(format!("2001:db8:{net:x}::1")));
        let provider: Vec<Seat> = provider.collect();
        assert_eq!(site.len() + provider.len(), PROVIDER);
        drop((one, site, provider));
        assert!(seats.0.lock().unwrap().is_empty());
    }
}
