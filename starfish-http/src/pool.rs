//! Connection pool for HTTP clients.
//!
//! [`ConnectionPool`] manages reusable HTTP/1.1 connections keyed by
//! `(host, port, is_tls, proxy)`. The HTTP/1.1 client also evicts expired
//! connections across keys and bounds total idle sockets. It checks the idle
//! limit before a returned connection can evict another. HTTP/3 multiplexes over QUIC.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::h1::connection::H1Connection;

/// Key for connection pool lookups.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PoolKey {
    pub host: String,
    pub port: u16,
    pub is_tls: bool,
    pub proxy: Option<String>,
}

/// A connection pool for HTTP/1.1 connections.
///
/// Stores idle connections for reuse. Connections are checked out by key
/// and returned after use if still reusable (keep-alive).
pub struct ConnectionPool<C> {
    conns: HashMap<PoolKey, Vec<C>>,
    max_idle_per_host: usize,
}

impl<C> ConnectionPool<C> {
    /// Create a new pool with the given max idle connections per host.
    pub fn new(max_idle_per_host: usize) -> Self {
        Self {
            conns: HashMap::new(),
            max_idle_per_host,
        }
    }

    /// Try to take an idle connection for the given key.
    pub fn take(&mut self, key: &PoolKey) -> Option<C> {
        let idle = self.conns.get_mut(key)?;
        let conn = idle.pop();
        if idle.is_empty() {
            self.conns.remove(key);
        }
        conn
    }

    /// Return a connection for reuse. A full key evicts the entry returned
    /// first, independently of when each connection was last active.
    pub fn put(&mut self, key: PoolKey, conn: C) {
        if self.max_idle_per_host == 0 {
            return;
        }
        let entry = self.conns.entry(key).or_default();
        if entry.len() == self.max_idle_per_host {
            entry.remove(0);
        }
        entry.push(conn);
    }

    /// Remove all idle connections for the given key.
    pub fn remove(&mut self, key: &PoolKey) {
        self.conns.remove(key);
    }

    /// Clear all idle connections.
    pub fn clear(&mut self) {
        self.conns.clear();
    }

    /// Number of keys with idle connections.
    pub fn len(&self) -> usize {
        self.conns.len()
    }

    /// Whether the pool is empty.
    pub fn is_empty(&self) -> bool {
        self.conns.is_empty()
    }
}

impl<S> ConnectionPool<H1Connection<S>>
where
    S: starfish_reactor::cooperative_io::async_read::AsyncRead
        + starfish_reactor::cooperative_io::async_write::AsyncWrite,
{
    /// Response decoding can consume the idle budget. Use one clock sample
    /// for admission and pruning so a stale return cannot cost a live slot.
    pub(crate) fn return_idle_at(
        &mut self,
        key: &PoolKey,
        conn: H1Connection<S>,
        now: Instant,
        ttl: Duration,
        limit: usize,
    ) {
        // Peer idle hints can expire a later return before an earlier one.
        // Free those slots before put applies the per-key limit.
        self.remove_expired_at(now, ttl);
        if conn.is_likely_healthy_at(now, ttl) {
            self.put(key.clone(), conn);
        }
        self.enforce_idle_limit(limit);
    }

    pub(crate) fn prune_idle(&mut self, ttl: Duration, limit: usize) {
        self.remove_expired_at(Instant::now(), ttl);
        self.enforce_idle_limit(limit);
    }

    fn remove_expired_at(&mut self, now: Instant, ttl: Duration) {
        self.conns.retain(|_, idle| {
            idle.retain(|conn| conn.is_likely_healthy_at(now, ttl));
            !idle.is_empty()
        });
    }

    fn enforce_idle_limit(&mut self, limit: usize) {
        let mut count: usize = self.conns.values().map(Vec::len).sum();
        while count > limit {
            // Return order need not match activity order within a key.
            let Some((key, index)) = self
                .conns
                .iter()
                .flat_map(|(key, idle)| {
                    idle.iter()
                        .enumerate()
                        .map(move |(index, conn)| (key, index, conn.last_activity))
                })
                .min_by_key(|&(_, _, last_activity)| last_activity)
                .map(|(key, index, _)| (key.clone(), index))
            else {
                break;
            };
            let idle = self.conns.get_mut(&key).expect("selected idle key");
            idle.remove(index);
            if idle.is_empty() {
                self.conns.remove(&key);
            }
            count -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h1::connection::test_support::MockStream;

    #[test]
    fn expired_return_cannot_evict_a_healthy_connection_at_capacity() {
        let key = PoolKey {
            host: "example.test".into(),
            port: 80,
            is_tls: false,
            proxy: None,
        };
        let ttl = Duration::from_secs(60);
        let mut pool = ConnectionPool::new(1);
        let stale = H1Connection::new(MockStream);
        let now = stale.last_activity + ttl;
        let mut healthy = H1Connection::new(MockStream);
        healthy.last_activity = now;
        healthy.request_count = 1;
        pool.put(key.clone(), healthy);

        // Decoding consumed the local idle budget, with no peer timeout.
        assert!(stale.is_reusable());
        pool.return_idle_at(&key, stale, now, ttl, 64);
        let retained = pool.take(&key).expect("healthy connection was displaced");
        assert_eq!(retained.request_count, 1);

        pool.put(key.clone(), retained);
        let mut fresh = H1Connection::new(MockStream);
        fresh.last_activity = now;
        pool.return_idle_at(&key, fresh, now, ttl, 64);
        assert_eq!(pool.take(&key).unwrap().request_count, 0);
        assert!(pool.is_empty());
    }

    #[test]
    fn expired_sibling_frees_its_slot_before_a_healthy_return() {
        let key = PoolKey {
            host: "example.test".into(),
            port: 80,
            is_tls: false,
            proxy: None,
        };
        let mut pool = ConnectionPool::new(2);
        let now = Instant::now() + Duration::from_secs(10);
        let mut first = H1Connection::new(MockStream);
        first.last_activity = now - Duration::from_secs(5);
        pool.put(key.clone(), first);
        let mut expired = H1Connection::new(MockStream);
        expired.last_activity = now - Duration::from_secs(2);
        expired.idle_timeout = Some(Duration::from_secs(3));
        pool.put(key.clone(), expired);
        let mut fresh = H1Connection::new(MockStream);
        fresh.last_activity = now;
        pool.return_idle_at(&key, fresh, now, Duration::from_secs(60), 2);
        assert_eq!(pool.take(&key).unwrap().last_activity, now);
        assert_eq!(
            pool.take(&key).unwrap().last_activity,
            now - Duration::from_secs(5)
        );
        assert!(pool.is_empty());
    }

    #[test]
    fn global_eviction_uses_activity_even_when_return_order_differs() {
        let a = PoolKey {
            host: "a.test".into(),
            port: 80,
            is_tls: false,
            proxy: None,
        };
        let b = PoolKey {
            host: "b.test".into(),
            ..a.clone()
        };
        let mut pool = ConnectionPool::new(2);
        let base = Instant::now();
        for (key, offset) in [(&a, 2), (&b, 1), (&a, 0)] {
            let mut conn = H1Connection::new(MockStream);
            conn.last_activity = base + Duration::from_nanos(offset);
            pool.put(key.clone(), conn);
        }
        pool.prune_idle(Duration::from_secs(60), 2);
        assert_eq!(
            pool.take(&a).unwrap().last_activity,
            base + Duration::from_nanos(2)
        );
        assert!(pool.take(&a).is_none());
        assert!(pool.take(&b).is_some());
    }

    #[test]
    fn idle_limit_and_expiration_apply_to_untouched_pool_keys() {
        let key = |i: usize| PoolKey {
            host: format!("{i}.test"),
            port: 80,
            is_tls: false,
            proxy: None,
        };
        let mut pool = ConnectionPool::new(8);
        // Distinct timestamps avoid relying on clock resolution for ordering.
        let base = Instant::now();
        for i in 0..100 {
            let mut conn = H1Connection::new(MockStream);
            conn.last_activity = base + Duration::from_nanos(i as u64);
            if i == 98 {
                conn.idle_timeout = Some(Duration::ZERO);
            }
            pool.put(key(i), conn);
        }
        pool.prune_idle(Duration::from_secs(60), 64);
        assert_eq!(pool.len(), 64);
        assert!(pool.take(&key(98)).is_none());
        assert!(pool.take(&key(34)).is_none());
        assert!(pool.take(&key(35)).is_some());
        assert!(pool.take(&key(99)).is_some());
        pool.prune_idle(Duration::ZERO, 64);
        assert!(pool.is_empty());
    }

    #[test]
    fn pool_put_and_take() {
        let mut pool: ConnectionPool<String> = ConnectionPool::new(2);
        let key = PoolKey {
            host: "example.com".into(),
            port: 443,
            is_tls: true,
            proxy: None,
        };

        assert!(pool.take(&key).is_none());

        pool.put(key.clone(), "conn1".into());
        pool.put(key.clone(), "conn2".into());

        assert_eq!(pool.take(&key), Some("conn2".into()));
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.take(&key), Some("conn1".into()));
        assert!(pool.is_empty());
        assert!(pool.take(&key).is_none());
    }

    #[test]
    fn pool_max_idle() {
        let mut pool: ConnectionPool<String> = ConnectionPool::new(1);
        let key = PoolKey {
            host: "example.com".into(),
            port: 80,
            is_tls: false,
            proxy: None,
        };

        pool.put(key.clone(), "conn1".into());
        pool.put(key.clone(), "conn2".into());

        assert_eq!(pool.take(&key), Some("conn2".into()));
        assert!(pool.take(&key).is_none());
    }

    #[test]
    fn pool_remove() {
        let mut pool: ConnectionPool<String> = ConnectionPool::new(4);
        let key = PoolKey {
            host: "a.com".into(),
            port: 80,
            is_tls: false,
            proxy: None,
        };
        pool.put(key.clone(), "c1".into());
        pool.put(key.clone(), "c2".into());
        assert_eq!(pool.len(), 1); // one host

        pool.remove(&key);
        assert!(pool.take(&key).is_none());
        assert!(pool.is_empty());
    }

    #[test]
    fn pool_clear() {
        let mut pool: ConnectionPool<String> = ConnectionPool::new(4);
        let k1 = PoolKey {
            host: "a.com".into(),
            port: 80,
            is_tls: false,
            proxy: None,
        };
        let k2 = PoolKey {
            host: "b.com".into(),
            port: 443,
            is_tls: true,
            proxy: None,
        };
        pool.put(k1.clone(), "c1".into());
        pool.put(k2.clone(), "c2".into());
        assert_eq!(pool.len(), 2);
        assert!(!pool.is_empty());

        pool.clear();
        assert_eq!(pool.len(), 0);
        assert!(pool.is_empty());
        assert!(pool.take(&k1).is_none());
        assert!(pool.take(&k2).is_none());
    }

    #[test]
    fn disabled_pool_drops_connections_without_retaining_keys() {
        let mut pool = ConnectionPool::new(0);
        pool.put(
            PoolKey {
                host: "example.test".into(),
                port: 80,
                is_tls: false,
                proxy: None,
            },
            (),
        );
        assert!(pool.is_empty());
    }

    #[test]
    fn pool_len_and_is_empty() {
        let pool: ConnectionPool<String> = ConnectionPool::new(4);
        assert_eq!(pool.len(), 0);
        assert!(pool.is_empty());
    }
}
