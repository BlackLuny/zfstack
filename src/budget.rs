//! Memory accounting and quotas (§6.2, §6.3, §6.7).
//!
//! * [`GlobalBudget`] charges physical backing before allocation and is shared
//!   across shards; its `high` is a hard managed-memory limit.
//! * [`Budget`] keeps separate TCP payload/window quotas per port and peer.

use crate::PeerId;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::Waker;

/// Conservative per-slot reservation for the compact state and the growing
/// slot, tuple, timer and pending-reply containers (including growth slack).
/// Full connection state and payload allocations require separate accounting.
pub const TIME_WAIT_SLOT_BYTES: u64 = 640;
/// The portion kept after a tuple expires while its slot and indexed vectors
/// remain allocated. The rest of its TIME_WAIT charge is released at expiry.
pub(crate) const RETAINED_SLOT_BYTES: u64 = 384;
/// Default headroom for one host egress packet (docs/design/0005 §2). A host
/// whose largest charged egress packet differs sets it with
/// [`GlobalBudget::ensure_egress_reserve`].
pub const DEFAULT_EGRESS_RESERVE: u64 = 8 * 1024;
/// Default room bulk buffering leaves for admission: the core state of four
/// connections plus slack. It only has to hold a burst of admissions, since
/// it is free again whenever bulk refills to its own limit. A host adapter
/// raises it with its own stream state ([`GlobalBudget::ensure_admit_reserve`]).
pub const ADMIT_BURST: u64 = 4;
pub const DEFAULT_ADMIT_RESERVE: u64 = ADMIT_BURST * (crate::shard::ACTIVE_STATE_BYTES + 1024) + crate::buf::RX_PROGRESS_MIN_CHARGE;
/// Smallest growth that lets a drained connection record its next segment, or
/// lets the adapter take one more RX chunk from the core.
const META_RESERVE: u64 = {
    let rx_index = 8 * std::mem::size_of::<bytes::Bytes>() as u64 * 2;
    if crate::scoreboard::MIN_RECORD_CHARGE > rx_index {
        crate::scoreboard::MIN_RECORD_CHARGE
    } else {
        rx_index
    }
};

/// Smallest per-connection share of a port/peer send budget
/// (docs/design/0007 §2.2). One TX block keeps the minimum in-flight quantum
/// (cwnd floors at a few MSS) plus the adapter queue moving no matter how
/// many connections share the level, while halving what a stopped reader
/// pins compared to two blocks.
pub const MIN_SEND_SHARE: u64 = crate::buf::TX_BLOCK as u64;

/// Optional RX promises may occupy at most one eighth of each physical level.
/// This leaves admission capacity for idle connections that use ordinary Bulk RX.
pub const RX_PROGRESS_DIVISOR: u64 = 8;

/// Physical use of one port or peer level. The global level keeps the same
/// counters on [`GlobalBudget`].
#[derive(Debug, Default)]
pub struct LevelUse {
    // Immutable within a Budget: peer counters are never removed or replaced.
    // Meaningful only for peer levels; port levels keep the default value.
    peer_id: PeerId,
    used: AtomicU64,
    rx_progress: AtomicU64,
    /// TX blocks and send records: the leases an ACK releases (docs/design/0006 §3).
    drain: AtomicU64,
    /// Admission state this level owes after refusing new connections
    /// (docs/design/0006 §2).
    debt: AtomicU64,
    /// Total bytes of `drain` ever released: shows whether an owed level
    /// still frees room (docs/design/0006 §3).
    drained: AtomicU64,
}

impl LevelUse {
    fn for_peer(peer_id: PeerId) -> Arc<Self> {
        Arc::new(Self { peer_id, ..Self::default() })
    }

    #[inline]
    fn limit(&self, global: &GlobalBudget, limit: u64, tier: Tier) -> u64 {
        let debt = self.debt.load(Ordering::Acquire);
        let drain = if debt != 0 && matches!(tier, Tier::Block) { self.drain.load(Ordering::Acquire) } else { 0 };
        global.level_limit(limit, tier, drain, debt)
    }
}

#[derive(Debug)]
pub struct GlobalBudget {
    high: u64,
    low: u64,
    pressure: u64,
    reserved: AtomicU64,
    rx_progress: AtomicU64,
    /// Global counterparts of [`LevelUse::drain`] and [`LevelUse::debt`].
    drain: AtomicU64,
    admit_debt: AtomicU64,
    drained: AtomicU64,
    /// A failed hierarchical allocation rolls back its temporary global
    /// reservation without a release notification. Serialize admission so
    /// another allocator cannot park on that uncommitted reservation.
    allocation_lock: Mutex<()>,
    active_limit: u64,
    time_wait_limit: u64,
    time_wait_bytes_limit: u64,
    active: AtomicU64,
    time_wait_reserved: AtomicU64,
    time_wait_bytes_reserved: AtomicU64,
    cached_bytes: AtomicU64,
    cache_limit: u64,
    release_epoch: AtomicU64,
    next_waiter: AtomicU64,
    waiting: AtomicUsize,
    waiters: Mutex<HashMap<u64, Waker>>,
    /// Physical allocation waiters are served one at a time. Broadcasting a
    /// single freed TX block to every stream of a peer causes a retry storm.
    physical_waiters: Mutex<VecDeque<PhysicalWaiter>>,
    /// Length of `physical_waiters`, published under its lock. Every lease
    /// drop and logical release calls `wake_waiters`; with no waiter parked
    /// that path must stay lock-free instead of taking the process-wide
    /// allocation lock on every packet.
    physical_waiting: AtomicUsize,
    egress_reserve: AtomicU64,
    admit_reserve: AtomicU64,
    admit_minimum: AtomicU64,
    /// Bumped when an allocation fails while idle TX blocks are cached. Each
    /// shard compares it on its next round and drops its idle blocks.
    cache_reclaim_epoch: AtomicU64,
    /// One waker per shard owner task, so a reclaim request reaches shards
    /// that would otherwise sleep until their own next packet or timer.
    cache_holders: Mutex<HashMap<u64, Waker>>,
}

#[derive(Debug)]
struct PhysicalWaiter {
    id: u64,
    port: Weak<LevelUse>,
    port_limit: u64,
    peer: Weak<LevelUse>,
    peer_limit: u64,
    bytes: u64,
    kind: AllocationKind,
    waker: Waker,
}

impl PhysicalWaiter {
    fn counters(&self) -> Option<(Arc<LevelUse>, Arc<LevelUse>)> {
        self.port.upgrade().zip(self.peer.upgrade())
    }
}

impl GlobalBudget {
    /// `high` is the hard limit; low/pressure are 3/8 and 5/8 of it (3%/5%/8% of memory, §6.3).
    pub fn new(high: u64) -> Arc<Self> {
        Self::with_connection_limits(high, u64::MAX, u64::MAX)
    }

    /// Share connection admission across every shard using this budget. Each
    /// active connection reserves a future TIME_WAIT entry at admission, so a
    /// close never has to discard a valid TIME_WAIT state for lack of a slot.
    pub fn with_connection_limits(high: u64, active_limit: u64, time_wait_limit: u64) -> Arc<Self> {
        Self::with_resource_limits(high, active_limit, time_wait_limit, high)
    }

    pub fn with_resource_limits(high: u64, active_limit: u64, time_wait_limit: u64, time_wait_bytes_limit: u64) -> Arc<Self> {
        assert!(time_wait_bytes_limit <= high);
        Arc::new(GlobalBudget {
            high,
            low: ((high as u128 * 3) / 8) as u64,
            pressure: ((high as u128 * 5) / 8) as u64,
            reserved: AtomicU64::new(0),
            rx_progress: AtomicU64::new(0),
            drain: AtomicU64::new(0),
            admit_debt: AtomicU64::new(0),
            drained: AtomicU64::new(0),
            active_limit,
            time_wait_limit,
            time_wait_bytes_limit,
            allocation_lock: Mutex::new(()),
            active: AtomicU64::new(0),
            time_wait_reserved: AtomicU64::new(0),
            time_wait_bytes_reserved: AtomicU64::new(0),
            cached_bytes: AtomicU64::new(0),
            cache_limit: (high / 8).max(128 * 1024).min(high).min(16 << 20),
            release_epoch: AtomicU64::new(0),
            next_waiter: AtomicU64::new(1),
            waiting: AtomicUsize::new(0),
            waiters: Mutex::new(HashMap::new()),
            physical_waiters: Mutex::new(VecDeque::new()),
            physical_waiting: AtomicUsize::new(0),
            egress_reserve: AtomicU64::new(DEFAULT_EGRESS_RESERVE),
            admit_reserve: AtomicU64::new(DEFAULT_ADMIT_RESERVE),
            admit_minimum: AtomicU64::new(crate::shard::ACTIVE_STATE_BYTES + 1024),
            cache_reclaim_epoch: AtomicU64::new(0),
            cache_holders: Mutex::new(HashMap::new()),
        })
    }

    pub fn connection_limits(&self) -> (u64, u64) {
        (self.active_limit, self.time_wait_limit)
    }

    pub fn time_wait_memory_limit(&self) -> u64 {
        self.time_wait_bytes_limit
    }

    pub fn connection_counts(&self) -> (u64, u64) {
        (self.active.load(Ordering::Relaxed), self.time_wait_reserved.load(Ordering::Relaxed))
    }

    pub fn time_wait_bytes_reserved(&self) -> u64 {
        self.time_wait_bytes_reserved.load(Ordering::Relaxed)
    }

    pub fn cached_bytes(&self) -> u64 {
        self.cached_bytes.load(Ordering::Relaxed)
    }

    fn try_cache(&self, bytes: u64) -> bool {
        reserve_amount(&self.cached_bytes, self.cache_limit, bytes)
    }

    fn release_cache(&self, bytes: u64) {
        self.cached_bytes.fetch_sub(bytes, Ordering::AcqRel);
    }

    /// Raise the egress headroom to at least the largest charge of one host
    /// egress packet. Ports sharing this budget may call it with their own
    /// packet size; the reserve only grows.
    pub fn ensure_egress_reserve(&self, bytes: u64) {
        self.egress_reserve.fetch_max(bytes, Ordering::Relaxed);
    }

    /// Raise the room bulk buffering leaves for admitting new connections
    /// (their core and host state); the reserve only grows.
    pub fn ensure_admit_reserve(&self, bytes: u64) {
        self.admit_reserve.fetch_max(bytes, Ordering::Relaxed);
    }

    pub(crate) fn ensure_rx_admit_reserve(&self, state: u64, rx: u64) {
        // Credit is optional. Keep room for one promise in a normal burst,
        // but small levels only need state to retain progress tiers.
        self.admit_minimum.fetch_max(state, Ordering::Relaxed);
        self.ensure_admit_reserve(ADMIT_BURST.saturating_mul(state).saturating_add(rx));
    }

    /// Bytes a `tier` allocation must leave free below a level's `limit`
    /// Small levels keep one complete admission rather than disabling all
    /// progress tiers when a four-connection burst no longer fits (§0010).
    #[inline]
    pub fn headroom(&self, limit: u64, tier: Tier) -> u64 {
        if matches!(tier, Tier::Egress) {
            return 0;
        }
        let egress = self.egress_reserve.load(Ordering::Relaxed);
        let drain = egress.saturating_add(META_RESERVE);
        let block = drain.saturating_add(crate::buf::TX_FIRST_WRITE_CHARGE);
        if limit / 2 < block.saturating_add(self.admit_minimum.load(Ordering::Relaxed)) {
            return 0;
        }
        match tier {
            Tier::Egress => 0,
            Tier::Drain => egress,
            Tier::Block => drain,
            Tier::Admit => block,
            Tier::Bulk => block.saturating_add(self.admit_reserve.load(Ordering::Relaxed)).min(limit / 2),
        }
    }

    pub fn progress_reserve_active(&self, limit: u64) -> bool {
        self.headroom(limit, Tier::Bulk) != 0
    }

    /// Limit for a `tier` allocation at one level. While admission owes the
    /// level `debt`, bulk buffering leaves that room, and TX blocks leave it
    /// plus the one block they may otherwise use above the admission line,
    /// as far as TX blocks and send records at the level can release it
    /// (docs/design/0006 §2, §3).
    #[inline]
    fn level_limit(&self, limit: u64, tier: Tier, drain: u64, debt: u64) -> u64 {
        let headroom = self.headroom(limit, tier);
        Self::level_limit_with_headroom(limit, tier, headroom, drain, debt)
    }

    #[inline(always)]
    fn level_limit_with_headroom(limit: u64, tier: Tier, headroom: u64, drain: u64, debt: u64) -> u64 {
        let owed = if headroom == 0 || debt == 0 {
            0
        } else {
            match tier {
                Tier::Bulk => debt,
                Tier::Block => crate::buf::TX_FIRST_WRITE_CHARGE.saturating_add(debt).min(drain),
                Tier::Egress | Tier::Drain | Tier::Admit => 0,
            }
        };
        limit.saturating_sub(headroom.saturating_add(owed))
    }

    #[inline]
    fn global_limit(&self, tier: Tier) -> u64 {
        let debt = self.admit_debt.load(Ordering::Acquire);
        let drain = if debt != 0 && matches!(tier, Tier::Block) { self.drain.load(Ordering::Acquire) } else { 0 };
        self.level_limit(self.high, tier, drain, debt)
    }

    /// Admission state owed by the global level.
    pub fn admission_debt(&self) -> u64 {
        self.admit_debt.load(Ordering::Relaxed)
    }

    fn has_waiters(&self) -> bool {
        self.waiting.load(Ordering::SeqCst) != 0 || self.physical_waiting.load(Ordering::SeqCst) != 0
    }

    pub fn cache_reclaim_epoch(&self) -> u64 {
        self.cache_reclaim_epoch.load(Ordering::Acquire)
    }

    /// Ask every shard to drop its idle TX blocks. Called after a failed
    /// allocation; a no-op while nothing is cached.
    pub fn request_cache_reclaim(&self) {
        if self.cached_bytes.load(Ordering::Acquire) == 0 {
            return;
        }
        self.cache_reclaim_epoch.fetch_add(1, Ordering::AcqRel);
        let holders: Vec<Waker> = self.cache_holders.lock().unwrap().values().cloned().collect();
        for waker in holders {
            waker.wake();
        }
    }

    pub fn register_cache_holder(&self, id: u64, waker: &Waker) {
        self.cache_holders.lock().unwrap().insert(id, waker.clone());
    }

    pub fn remove_cache_holder(&self, id: u64) {
        self.cache_holders.lock().unwrap().remove(&id);
    }

    pub fn try_acquire_connection(self: &Arc<Self>) -> Option<ConnectionPermit> {
        let _allocation = self.allocation_lock.lock().unwrap();
        if !self.try_reserve(TIME_WAIT_SLOT_BYTES, Tier::Admit) {
            return None;
        }
        if !reserve_amount(&self.time_wait_bytes_reserved, self.time_wait_bytes_limit, TIME_WAIT_SLOT_BYTES) {
            self.release_uncommitted(TIME_WAIT_SLOT_BYTES);
            return None;
        }
        if !reserve_count(&self.time_wait_reserved, self.time_wait_limit) {
            self.time_wait_bytes_reserved.fetch_sub(TIME_WAIT_SLOT_BYTES, Ordering::AcqRel);
            self.release_uncommitted(TIME_WAIT_SLOT_BYTES);
            return None;
        }
        if !reserve_count(&self.active, self.active_limit) {
            self.time_wait_reserved.fetch_sub(1, Ordering::AcqRel);
            self.time_wait_bytes_reserved.fetch_sub(TIME_WAIT_SLOT_BYTES, Ordering::AcqRel);
            self.release_uncommitted(TIME_WAIT_SLOT_BYTES);
            return None;
        }
        Some(ConnectionPermit { global: Arc::clone(self), active: true, retired: false })
    }

    /// Default: 8% of min(cgroup memory.max, physical memory).
    pub fn from_system() -> Arc<Self> {
        let mem = system_memory().unwrap_or(1 << 30);
        Self::new(((mem as u128 * 8) / 100) as u64)
    }

    pub fn reserved(&self) -> u64 {
        self.reserved.load(Ordering::Relaxed)
    }
    pub fn high(&self) -> u64 {
        self.high
    }

    fn try_reserve(&self, n: u64, tier: Tier) -> bool {
        let limit = self.global_limit(tier);
        let mut cur = self.reserved.load(Ordering::Relaxed);
        loop {
            if n > limit.saturating_sub(cur) {
                return false;
            }
            match self.reserved.compare_exchange_weak(cur, cur + n, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return true,
                Err(v) => cur = v,
            }
        }
    }

    fn release_uncommitted(&self, n: u64) {
        self.reserved.fetch_sub(n, Ordering::AcqRel);
    }

    fn release(&self, n: u64) {
        self.release_uncommitted(n);
        self.wake_waiters();
    }

    pub fn release_epoch(&self) -> u64 {
        self.release_epoch.load(Ordering::Acquire)
    }

    pub fn new_waiter_id(&self) -> u64 {
        self.next_waiter.fetch_add(1, Ordering::Relaxed)
    }

    /// If a release raced the failed allocation, the caller's task is woken
    /// immediately so it can retry without a lost notification.
    pub fn register_waiter(&self, id: u64, observed: u64, waker: &Waker) {
        let mut waiters = self.waiters.lock().unwrap();
        // Publish before reading the epoch (both SeqCst, pairs with
        // `wake_waiters`). Checking first let a release bump the epoch and
        // read `waiting == 0` between the check and the insert, losing it.
        if waiters.insert(id, waker.clone()).is_none() {
            self.waiting.fetch_add(1, Ordering::SeqCst);
        }
        if self.release_epoch.load(Ordering::SeqCst) != observed {
            if waiters.remove(&id).is_some() {
                self.waiting.fetch_sub(1, Ordering::SeqCst);
            }
            drop(waiters);
            waker.wake_by_ref();
        }
    }

    /// Park a stream that needs one more physical allocation. A release wakes
    /// only the waiters that fit the available global, port, and peer shares;
    /// each must still retry the real reservation if another allocator wins.
    ///
    /// `kind` sets the waiter's tier for the fit check. A `TxBlock` waiter can
    /// also reuse an already charged cache entry without new global or port
    /// capacity, so one such waiter may retry when a cache exists.
    pub fn register_physical_waiter(&self, id: u64, observed: u64, waker: &Waker, memory: &MemoryHandle, bytes: u64, kind: AllocationKind) {
        let raced = {
            let mut waiters = self.physical_waiters.lock().unwrap();
            if let Some(entry) = waiters.iter_mut().find(|entry| entry.id == id) {
                entry.port = Arc::downgrade(&memory.port);
                entry.port_limit = memory.port_limit;
                entry.peer = Arc::downgrade(&memory.peer);
                entry.peer_limit = memory.peer_limit;
                entry.waker.clone_from(waker);
                entry.bytes = bytes;
                entry.kind = kind;
            } else {
                waiters.push_back(PhysicalWaiter {
                    id,
                    port: Arc::downgrade(&memory.port),
                    port_limit: memory.port_limit,
                    peer: Arc::downgrade(&memory.peer),
                    peer_limit: memory.peer_limit,
                    bytes,
                    kind,
                    waker: waker.clone(),
                });
            }
            // Pairs with `wake_waiters`: publish the waiter, then read the
            // epoch (both SeqCst). A releaser that skipped the scan because it
            // saw no waiter must have bumped the epoch first, so we see it.
            self.physical_waiting.store(waiters.len(), Ordering::SeqCst);
            self.release_epoch.load(Ordering::SeqCst) != observed
        };
        if raced {
            self.wake_eligible_physical_waiters();
        }
    }

    fn wake_eligible_physical_waiters(&self) {
        let mut last = None;
        let ready = {
            // Admission may temporarily reserve the global share before a
            // port/peer rejection rolls it back without a release event.
            // Snapshot all three limits outside such an uncommitted window.
            let _allocation = self.allocation_lock.lock().unwrap();
            let mut waiters = self.physical_waiters.lock().unwrap();
            let reserved = self.reserved.load(Ordering::Acquire);
            let mut global_selected = 0u64;
            let mut selected_ports: HashMap<*const LevelUse, u64> = HashMap::new();
            let mut selected_peers: HashMap<*const LevelUse, u64> = HashMap::new();
            let cache_available = self.cached_bytes.load(Ordering::Acquire) != 0;
            let mut cache_retry_selected = false;
            let len = waiters.len();
            let mut ready = Vec::new();
            for i in 0..len {
                let entry = waiters.pop_front().unwrap();
                let Some((port, peer)) = entry.counters() else {
                    continue;
                };
                let port_key = Arc::as_ptr(&port);
                let peer_key = Arc::as_ptr(&peer);
                // Reuse occupied slots when charging this selection instead
                // of hashing a shared port or peer a second time.
                let port_slot = selected_ports.get_mut(&port_key);
                let peer_slot = selected_peers.get_mut(&peer_key);
                let port_selected = port_slot.as_deref().copied().unwrap_or(0);
                let peer_selected = peer_slot.as_deref().copied().unwrap_or(0);
                let tier = entry.kind.tier();
                let peer_limit = peer.limit(self, entry.peer_limit, tier);
                let port_limit = port.limit(self, entry.port_limit, tier);
                let global_limit = self.global_limit(tier);
                let peer_fits = entry.bytes <= peer_limit.saturating_sub(peer.used.load(Ordering::Acquire)).saturating_sub(peer_selected);
                let new_allocation_fits = entry.bytes <= global_limit.saturating_sub(reserved).saturating_sub(global_selected)
                    && entry.bytes <= port_limit.saturating_sub(port.used.load(Ordering::Acquire)).saturating_sub(port_selected);
                let cacheable = matches!(entry.kind, AllocationKind::TxBlock);
                let cache_retry = !new_allocation_fits && cacheable && cache_available && !cache_retry_selected;
                if peer_fits && (new_allocation_fits || cache_retry) {
                    // No later entry can compete for the final selection.
                    // Keep its callback inline so a lone waiter never allocates.
                    if i + 1 == len {
                        last = Some((entry.waker, port, peer));
                        break;
                    }
                    if new_allocation_fits {
                        global_selected += entry.bytes;
                        if let Some(used) = port_slot {
                            *used += entry.bytes;
                        } else {
                            selected_ports.insert(port_key, entry.bytes);
                        }
                    } else {
                        cache_retry_selected = true;
                    }
                    if let Some(used) = peer_slot {
                        *used += entry.bytes;
                    } else {
                        selected_peers.insert(peer_key, entry.bytes);
                    }
                    // Retain the counters for this scan so their pointer
                    // identities cannot be reused by a different peer.
                    ready.push((entry.waker, port, peer));
                } else {
                    waiters.push_back(entry);
                }
            }
            if waiters.is_empty() && waiters.capacity() > 1024 {
                *waiters = VecDeque::new();
            }
            self.physical_waiting.store(waiters.len(), Ordering::SeqCst);
            ready
        };
        for (waker, _port, _peer) in ready {
            waker.wake();
        }
        if let Some((waker, _port, _peer)) = last {
            waker.wake();
        }
    }

    /// Physical waiters parked on one port's share, by allocation kind.
    pub fn physical_waiters_on(&self, port: &Arc<LevelUse>) -> KindCounts {
        let mut counts = KindCounts::default();
        if self.physical_waiting.load(Ordering::SeqCst) == 0 {
            return counts;
        }
        let waiters = self.physical_waiters.lock().unwrap();
        for entry in waiters.iter().filter(|entry| std::ptr::eq(entry.port.as_ptr(), Arc::as_ptr(port))) {
            *counts.get_mut(entry.kind) += 1;
        }
        counts
    }

    /// Called on every successful send/write. A waiter id is registered and
    /// removed by its single owner, so an owner that sees an empty set cannot
    /// have an entry of its own there; skip both locks in the common case.
    pub fn remove_waiter(&self, id: u64) {
        if self.waiting.load(Ordering::Acquire) != 0 {
            let mut waiters = self.waiters.lock().unwrap();
            if waiters.remove(&id).is_some() {
                self.waiting.fetch_sub(1, Ordering::Release);
                if waiters.is_empty() && waiters.capacity() > 1024 {
                    *waiters = HashMap::new();
                }
            }
        }
        if self.physical_waiting.load(Ordering::SeqCst) != 0 {
            let mut physical = self.physical_waiters.lock().unwrap();
            physical.retain(|entry| entry.id != id);
            if physical.is_empty() && physical.capacity() > 1024 {
                *physical = VecDeque::new();
            }
            self.physical_waiting.store(physical.len(), Ordering::SeqCst);
        }
    }

    fn wake_waiters(&self) {
        self.release_epoch.fetch_add(1, Ordering::SeqCst);
        if self.waiting.load(Ordering::SeqCst) != 0 {
            let waiters = {
                let mut waiters = self.waiters.lock().unwrap();
                self.waiting.store(0, Ordering::Release);
                std::mem::take(&mut *waiters)
            };
            for waker in waiters.into_values() {
                waker.wake();
            }
        }
        if self.physical_waiting.load(Ordering::SeqCst) != 0 {
            self.wake_eligible_physical_waiters();
        }
    }

    pub fn level(&self) -> Pressure {
        let r = self.reserved();
        if r >= self.high {
            Pressure::High
        } else if r >= self.pressure {
            Pressure::Pressure
        } else if r >= self.low {
            Pressure::Low
        } else {
            Pressure::Free
        }
    }

    /// Pressure of one port/peer level with the same proportions as the
    /// global gauge (docs/design/0007 §2.5).
    pub fn level_within(&self, used: u64, limit: u64) -> Pressure {
        let used = used as u128;
        let limit = limit as u128;
        if used >= limit {
            Pressure::High
        } else if used * 8 >= limit * 5 {
            Pressure::Pressure
        } else if used * 8 >= limit * 3 {
            Pressure::Low
        } else {
            Pressure::Free
        }
    }
}

fn reserve_count(count: &AtomicU64, limit: u64) -> bool {
    reserve_amount(count, limit, 1)
}

fn reserve_amount(count: &AtomicU64, limit: u64, amount: u64) -> bool {
    let mut cur = count.load(Ordering::Relaxed);
    loop {
        if amount > limit.saturating_sub(cur) {
            return false;
        }
        match count.compare_exchange_weak(cur, cur + amount, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(v) => cur = v,
        }
    }
}

#[derive(Clone, Copy)]
struct HeadroomSnapshot {
    egress: u64,
    drain: u64,
    block: u64,
    min_active: u64,
    burst: u64,
}

impl GlobalBudget {
    #[inline(always)]
    fn snapshot_headroom(&self, tier: Tier) -> HeadroomSnapshot {
        if matches!(tier, Tier::Egress) {
            return HeadroomSnapshot { egress: 0, drain: 0, block: 0, min_active: 0, burst: 0 };
        }
        let egress = self.egress_reserve.load(Ordering::Relaxed);
        let drain = egress.saturating_add(META_RESERVE);
        let block = drain.saturating_add(crate::buf::TX_FIRST_WRITE_CHARGE);
        let min_active = block.saturating_add(self.admit_minimum.load(Ordering::Relaxed));
        let burst = if matches!(tier, Tier::Bulk) { self.admit_reserve.load(Ordering::Relaxed) } else { 0 };
        HeadroomSnapshot { egress, drain, block, min_active, burst }
    }

    #[inline(always)]
    fn limit_from_snapshot(snap: HeadroomSnapshot, limit: u64, tier: Tier, drain: u64, debt: u64) -> u64 {
        let headroom = if matches!(tier, Tier::Egress) || limit / 2 < snap.min_active {
            0
        } else {
            match tier {
                Tier::Egress => 0,
                Tier::Drain => snap.egress,
                Tier::Block => snap.drain,
                Tier::Admit => snap.block,
                Tier::Bulk => snap.block.saturating_add(snap.burst).min(limit / 2),
            }
        };
        Self::level_limit_with_headroom(limit, tier, headroom, drain, debt)
    }
}

/// Hierarchical physical reserve used by both a retained [`MemoryHandle`] and a
/// temporary core allocation. Returns the level that refused, if any. Forced
/// inline so each caller keeps the body it had before the two shared it (#19:
/// a shared call on the retained-handle path cost ~1% instructions).
#[inline(always)]
fn reserve_physical(
    global: &GlobalBudget,
    port: &LevelUse,
    peer: &LevelUse,
    port_limit: u64,
    peer_limit: u64,
    bytes: u64,
    kind: AllocationKind,
) -> Option<Level> {
    let tier = kind.tier();
    let snap = global.snapshot_headroom(tier);
    let _allocation = global.allocation_lock.lock().unwrap();
    let global_debt = global.admit_debt.load(Ordering::Acquire);
    let global_drain = if global_debt != 0 && matches!(tier, Tier::Block) { global.drain.load(Ordering::Acquire) } else { 0 };
    if !reserve_amount(&global.reserved, GlobalBudget::limit_from_snapshot(snap, global.high, tier, global_drain, global_debt), bytes) {
        return Some(Level::Global);
    }
    let port_debt = port.debt.load(Ordering::Acquire);
    let port_drain = if port_debt != 0 && matches!(tier, Tier::Block) { port.drain.load(Ordering::Acquire) } else { 0 };
    if !reserve_amount(&port.used, GlobalBudget::limit_from_snapshot(snap, port_limit, tier, port_drain, port_debt), bytes) {
        global.release_uncommitted(bytes);
        return Some(Level::Port);
    }
    let peer_debt = peer.debt.load(Ordering::Acquire);
    let peer_drain = if peer_debt != 0 && matches!(tier, Tier::Block) { peer.drain.load(Ordering::Acquire) } else { 0 };
    if !reserve_amount(&peer.used, GlobalBudget::limit_from_snapshot(snap, peer_limit, tier, peer_drain, peer_debt), bytes) {
        port.used.fetch_sub(bytes, Ordering::AcqRel);
        global.release_uncommitted(bytes);
        return Some(Level::Peer);
    }
    if kind.drains() {
        global.drain.fetch_add(bytes, Ordering::AcqRel);
        port.drain.fetch_add(bytes, Ordering::AcqRel);
        peer.drain.fetch_add(bytes, Ordering::AcqRel);
    }
    None
}

/// Reservation for one live TCP state. Its TIME_WAIT share remains reserved
/// until the state is removed; a later compact tombstone can retain that share
/// while releasing the active share.
pub struct ConnectionPermit {
    global: Arc<GlobalBudget>,
    active: bool,
    retired: bool,
}

impl ConnectionPermit {
    /// Reactivate the same tuple after a safe TIME_WAIT reuse decision. This
    /// keeps its reserved future tombstone slot and only reacquires an active
    /// connection share; failure leaves the old tombstone untouched.
    pub fn try_reactivate(&mut self) -> bool {
        if self.active {
            return true;
        }
        if !reserve_count(&self.global.active, self.global.active_limit) {
            return false;
        }
        self.active = true;
        true
    }

    /// Call only after the full connection has been replaced with its compact
    /// TIME_WAIT state. The reserved TIME_WAIT entry remains owned by this permit.
    pub fn to_time_wait(&mut self) {
        if self.active {
            self.active = false;
            self.global.active.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// A removed tuple no longer occupies a TIME_WAIT entry, but its stable
    /// slot may still retain vector capacity until the shard compacts. Move
    /// only that physical share to the shard's retained-metadata account.
    fn retire_to_slot(mut self) {
        if self.active {
            self.global.active.fetch_sub(1, Ordering::AcqRel);
            self.active = false;
        }
        self.global.time_wait_reserved.fetch_sub(1, Ordering::AcqRel);
        self.global.time_wait_bytes_reserved.fetch_sub(TIME_WAIT_SLOT_BYTES, Ordering::AcqRel);
        self.retired = true;
        self.global.release(TIME_WAIT_SLOT_BYTES - RETAINED_SLOT_BYTES);
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        if self.retired {
            return;
        }
        if self.active {
            self.global.active.fetch_sub(1, Ordering::AcqRel);
        }
        self.global.time_wait_reserved.fetch_sub(1, Ordering::AcqRel);
        self.global.time_wait_bytes_reserved.fetch_sub(TIME_WAIT_SLOT_BYTES, Ordering::AcqRel);
        self.global.release(TIME_WAIT_SLOT_BYTES);
    }
}

/// Shard-owned physical charge for free slot capacity and compact generations.
/// Kept after a connection permit expires, then released when its backing is
/// reused or deallocated. This is global metadata rather than peer payload.
pub(crate) struct RetainedMetadata {
    global: Arc<GlobalBudget>,
    free_slots: u64,
    generations_bytes: u64,
}

impl RetainedMetadata {
    pub(crate) fn new(global: Arc<GlobalBudget>) -> Self {
        Self { global, free_slots: 0, generations_bytes: 0 }
    }

    pub(crate) fn retain_slot(&mut self, permit: ConnectionPermit) {
        self.free_slots += 1;
        permit.retire_to_slot();
    }

    pub(crate) fn reuse_slot(&mut self) {
        self.free_slots -= 1;
        self.global.release(RETAINED_SLOT_BYTES);
    }

    pub(crate) fn free_slot_bytes(&self) -> u64 {
        self.free_slots * RETAINED_SLOT_BYTES
    }

    pub(crate) fn total_bytes(&self) -> u64 {
        self.free_slot_bytes() + self.generations_bytes
    }

    /// Once all tuples leave, the large slot/index containers are replaced by
    /// a compact generation array. Transfer the retained share before waking
    /// waiters; no allocation can observe freed credit while the old backing
    /// is still live.
    pub(crate) fn reclaim_to_generations(&mut self, generations_bytes: u64) {
        let previous = self.total_bytes();
        assert!(generations_bytes <= previous, "generation table exceeds retained metadata credit");
        self.free_slots = 0;
        self.generations_bytes = generations_bytes;
        if previous > generations_bytes {
            self.global.release(previous - generations_bytes);
        }
    }
}

impl Drop for RetainedMetadata {
    fn drop(&mut self) {
        let bytes = self.total_bytes();
        if bytes != 0 {
            self.global.release(bytes);
        }
    }
}

/// Effective memory available to this process. A nested cgroup can be more
/// restrictive than the mount root, so inspect the current cgroup and every
/// ancestor up to its memory-controller mount.
pub fn system_memory() -> Option<u64> {
    let phys = std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
        s.lines()
            .find(|l| l.starts_with("MemTotal:"))
            .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok()))
            .and_then(|kb| kb.checked_mul(1024))
    });
    let cg = cgroup_memory_limit();
    match (phys, cg) {
        (Some(p), Some(c)) => Some(p.min(c)),
        (p, c) => p.or(c),
    }
}

fn cgroup_memory_limit() -> Option<u64> {
    let membership = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    memory_limit_from_mounts(&membership, &mounts)
}

fn memory_limit_from_mounts(membership: &str, mounts: &str) -> Option<u64> {
    let mut smallest = None;
    for (kind, path) in cgroup_memberships(membership) {
        for (root, mount) in memory_mounts(mounts, kind) {
            let Some(current) = cgroup_mount_path(&root, &mount, &path) else { continue };
            let file = if kind == "cgroup2" { "memory.max" } else { "memory.limit_in_bytes" };
            let mut dir = current.as_path();
            loop {
                if let Ok(value) = std::fs::read_to_string(dir.join(file)) {
                    if let Ok(bytes) = value.trim().parse::<u64>() {
                        smallest = Some(smallest.map_or(bytes, |old: u64| old.min(bytes)));
                    }
                }
                if dir == mount {
                    break;
                }
                let Some(parent) = dir.parent() else { break };
                if !parent.starts_with(&mount) {
                    break;
                }
                dir = parent;
            }
        }
    }
    smallest
}

fn cgroup_memberships(data: &str) -> Vec<(&'static str, String)> {
    data.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, ':');
            let _hierarchy = fields.next()?;
            let controllers = fields.next()?;
            let path = fields.next()?;
            if controllers.is_empty() {
                Some(("cgroup2", path.to_owned()))
            } else if controllers.split(',').any(|name| name == "memory") {
                Some(("cgroup", path.to_owned()))
            } else {
                None
            }
        })
        .collect()
}

fn memory_mounts(data: &str, kind: &str) -> Vec<(std::path::PathBuf, std::path::PathBuf)> {
    data.lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let mut fields = left.split_whitespace();
            let root = fields.nth(3)?;
            let mount = fields.next()?;
            let mut after = right.split_whitespace();
            if after.next()? != kind {
                return None;
            }
            let _source = after.next()?;
            if kind == "cgroup" && !after.next()?.split(',').any(|name| name == "memory") {
                return None;
            }
            Some((root.into(), mount.into()))
        })
        .collect()
}

fn cgroup_mount_path(root: &std::path::Path, mount: &std::path::Path, path: &str) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let group = std::path::Path::new(path);
    // A cgroup namespace can expose its root as `/`, even when mountinfo
    // names the corresponding host-side subtree.
    let relative = group.strip_prefix(root).ok().or_else(|| group.strip_prefix("/").ok())?;
    if relative.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(mount.join(relative))
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pressure {
    Free,
    Low,
    Pressure,
    High,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct PeerUsage {
    pub bytes: u64,
    pub conns: u32,
    /// Connections of this peer currently holding send-side bytes
    /// (docs/design/0007 §2.2).
    pub senders: u32,
}

/// Progress rank of a physical allocation (docs/design/0005 §2). A lower rank
/// moves bytes that are already buffered toward the exit; a higher rank admits
/// new bytes or state and must leave the lower ranks their headroom.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// Host egress packets: released by the host without another allocation.
    Egress,
    /// Send records and adapter RX descriptors: released by ACK or app read.
    Drain,
    /// Core TX blocks taking bytes the adapter already holds.
    Block,
    /// New connections and replies: their state, not their bytes.
    Admit,
    /// New bytes: adapter TX buffers and core RX/OOO chunks. They leave the
    /// admission reserve free so a busy port still admits connections.
    Bulk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocationKind {
    TxBlock,
    /// TX descriptor capacity is not necessarily released by an ACK.
    TxIndex,
    RxChunk,
    Ooo,
    SendRecord,
    ActiveState,
    RxProgress,
    Logical,
    Other,
    AdapterTx,
    AdapterRx,
    StreamState,
    Egress,
    Stateless,
}

impl AllocationKind {
    pub fn tier(self) -> Tier {
        match self {
            AllocationKind::Egress => Tier::Egress,
            AllocationKind::SendRecord | AllocationKind::AdapterRx => Tier::Drain,
            AllocationKind::TxBlock | AllocationKind::TxIndex => Tier::Block,
            AllocationKind::ActiveState
            | AllocationKind::RxProgress
            | AllocationKind::Logical
            | AllocationKind::Other
            | AllocationKind::StreamState
            | AllocationKind::Stateless => Tier::Admit,
            AllocationKind::RxChunk | AllocationKind::Ooo | AllocationKind::AdapterTx => Tier::Bulk,
        }
    }

    /// Leases an ACK releases without any further allocation.
    fn drains(self) -> bool {
        matches!(self, AllocationKind::TxBlock | AllocationKind::SendRecord)
    }
}

/// Counts per allocation kind (failures or parked waiters).
#[derive(Default, Clone, Copy, Debug)]
pub struct KindCounts {
    pub tx_block: u64,
    pub rx_chunk: u64,
    pub ooo: u64,
    pub send_record: u64,
    pub active_state: u64,
    pub rx_progress: u64,
    pub logical: u64,
    pub other: u64,
    pub adapter_tx: u64,
    pub adapter_rx: u64,
    pub stream_state: u64,
    pub egress: u64,
    pub stateless: u64,
}

pub type ReserveFailures = KindCounts;

impl KindCounts {
    fn get_mut(&mut self, kind: AllocationKind) -> &mut u64 {
        match kind {
            AllocationKind::TxBlock | AllocationKind::TxIndex => &mut self.tx_block,
            AllocationKind::RxChunk => &mut self.rx_chunk,
            AllocationKind::Ooo => &mut self.ooo,
            AllocationKind::SendRecord => &mut self.send_record,
            AllocationKind::ActiveState => &mut self.active_state,
            AllocationKind::RxProgress => &mut self.rx_progress,
            AllocationKind::Logical => &mut self.logical,
            AllocationKind::Other => &mut self.other,
            AllocationKind::AdapterTx => &mut self.adapter_tx,
            AllocationKind::AdapterRx => &mut self.adapter_rx,
            AllocationKind::StreamState => &mut self.stream_state,
            AllocationKind::Egress => &mut self.egress,
            AllocationKind::Stateless => &mut self.stateless,
        }
    }
}

/// The budget level whose share rejected an allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Global,
    Port,
    Peer,
}

/// Failure counters of one port, shared by its core, adapter and host handles.
#[derive(Default, Debug)]
pub struct PortStats {
    failures: Mutex<KindCounts>,
    by_level: [AtomicU64; 3],
    /// Writes rejected by the per-connection send share (docs/design/0007 §5).
    share_blocked: AtomicU64,
}

impl PortStats {
    fn note(&self, kind: AllocationKind, level: Option<Level>) {
        *self.failures.lock().unwrap().get_mut(kind) += 1;
        if let Some(level) = level {
            self.by_level[level as usize].fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn note_share_blocked(&self) {
        self.share_blocked.fetch_add(1, Ordering::Relaxed);
    }

    pub fn share_blocked(&self) -> u64 {
        self.share_blocked.load(Ordering::Relaxed)
    }

    pub fn failures(&self) -> KindCounts {
        *self.failures.lock().unwrap()
    }

    /// Physical failures rejected by the global, port and peer share.
    pub fn failures_by_level(&self) -> [u64; 3] {
        self.by_level.each_ref().map(|n| n.load(Ordering::Relaxed))
    }
}

const PEER_CACHE_SLOTS: usize = 8;

#[derive(Default)]
struct PeerCacheSlot {
    counter: Option<Arc<LevelUse>>,
    spares: [Option<Arc<LevelUse>>; 2],
}

/// Shard-local accounting.
pub struct Budget {
    global: Arc<GlobalBudget>,
    physical_port: Arc<LevelUse>,
    physical_peers: HashMap<PeerId, Arc<LevelUse>>,
    peer_cache: [PeerCacheSlot; PEER_CACHE_SLOTS],
    /// Logical TCP payload retained by the core, distinct from physical backing.
    pub used: u64,
    pub port_limit: u64,
    pub peers: HashMap<PeerId, PeerUsage>,
    pub peer_limit: u64,
    pub peer_max_conns: u32,
    /// Connections currently holding send-side bytes on this port
    /// (docs/design/0007 §2.2).
    senders: u32,
    /// Monotonic counter bumped whenever a sender leaves or limits change so
    /// share-blocked writers only re-evaluate when their share can grow.
    share_epoch: u64,
    stats: Arc<PortStats>,
}

impl Budget {
    pub fn new(global: Arc<GlobalBudget>) -> Self {
        let peer_limit = global.high / 4;
        let port_limit = global.high;
        Budget {
            global,
            physical_port: Arc::default(),
            physical_peers: HashMap::new(),
            peer_cache: Default::default(),
            used: 0,
            port_limit,
            peers: HashMap::new(),
            peer_limit,
            peer_max_conns: 4096,
            senders: 0,
            share_epoch: 0,
            stats: Arc::default(),
        }
    }

    #[inline(always)]
    pub(crate) fn physical_peer(&mut self, peer: PeerId) -> &Arc<LevelUse> {
        let idx = (peer.0 as usize) & (PEER_CACHE_SLOTS - 1);
        if self.peer_cache[idx].counter.as_ref().is_some_and(|c| c.peer_id == peer) {
            return self.peer_cache[idx].counter.as_ref().unwrap();
        }
        let counter = self.physical_peers.entry(peer).or_insert_with(|| LevelUse::for_peer(peer));
        self.peer_cache[idx] = PeerCacheSlot { counter: Some(Arc::clone(counter)), spares: [Some(Arc::clone(counter)), Some(Arc::clone(counter))] };
        self.peer_cache[idx].counter.as_ref().unwrap()
    }

    #[inline(always)]
    pub(crate) fn take_peer_arc(&mut self, peer: PeerId) -> Arc<LevelUse> {
        let idx = (peer.0 as usize) & (PEER_CACHE_SLOTS - 1);
        if self.peer_cache[idx].counter.as_ref().is_none_or(|c| c.peer_id != peer) {
            let _ = self.physical_peer(peer);
        }
        let slot = &mut self.peer_cache[idx];
        if let Some(arc) = slot.spares[0].take() {
            return arc;
        }
        if let Some(arc) = slot.spares[1].take() {
            return arc;
        }
        Arc::clone(slot.counter.as_ref().unwrap())
    }

    #[inline(always)]
    pub(crate) fn put_peer_arc(&mut self, arc: Arc<LevelUse>) {
        let idx = (arc.peer_id.0 as usize) & (PEER_CACHE_SLOTS - 1);
        let slot = &mut self.peer_cache[idx];
        if slot.counter.as_ref().is_some_and(|c| c.peer_id == arc.peer_id) {
            if slot.spares[0].is_none() {
                slot.spares[0] = Some(arc);
                return;
            }
            if slot.spares[1].is_none() {
                slot.spares[1] = Some(arc);
            }
        }
    }

    /// Configure hard shard/peer shares before admitting any connection.
    /// Shares are ceilings, not preallocations or guaranteed reservations.
    pub fn set_limits(&mut self, port_bytes: u64, peer_bytes: u64, peer_max_conns: u32) {
        assert_eq!(self.used, 0, "budget limits must be set before ingress");
        assert_eq!(self.physical_used(), 0, "physical limits must be set before allocation");
        assert!(peer_bytes <= port_bytes && port_bytes <= self.global.high);
        self.port_limit = port_bytes;
        self.peer_limit = peer_bytes;
        self.peer_max_conns = peer_max_conns;
        self.share_epoch = self.share_epoch.wrapping_add(1);
    }

    pub fn global(&self) -> &Arc<GlobalBudget> {
        &self.global
    }

    /// Reserve actual backing capacity before allocation. The lease follows
    /// the allocation across the core/adapter boundary and releases on drop.
    pub fn try_allocate(&mut self, peer: PeerId, bytes: u64) -> Option<MemoryLease> {
        self.try_allocate_kind(peer, bytes, AllocationKind::Other)
    }

    pub fn try_allocate_kind(&mut self, peer: PeerId, bytes: u64, kind: AllocationKind) -> Option<MemoryLease> {
        // Temporary core allocations used to build a full MemoryHandle, which
        // cloned `stats` and then dropped it on success. Reserve in place and
        // clone only the three counter owners the lease keeps. The retained
        // handle path (`MemoryHandle::try_allocate_level`) is unchanged.
        let global = &self.global;
        let port = &self.physical_port;
        let port_limit = self.port_limit;
        let peer_limit = self.peer_limit;
        let stats = &self.stats;
        let idx = (peer.0 as usize) & (PEER_CACHE_SLOTS - 1);
        if self.peer_cache[idx].counter.as_ref().is_none_or(|c| c.peer_id != peer) {
            let counter = self.physical_peers.entry(peer).or_insert_with(|| LevelUse::for_peer(peer));
            self.peer_cache[idx] = PeerCacheSlot { counter: Some(Arc::clone(counter)), spares: [Some(Arc::clone(counter)), Some(Arc::clone(counter))] };
        }
        let peer_counter = self.peer_cache[idx].counter.as_ref().unwrap();
        if let Some(level) = reserve_physical(global, port, peer_counter, port_limit, peer_limit, bytes, kind) {
            stats.note(kind, Some(level));
            global.request_cache_reclaim();
            return None;
        }
        Some(MemoryLease {
            global: Arc::clone(global),
            port: Arc::clone(port),
            peer: Some(Arc::clone(peer_counter)),
            bytes,
            peer_limit,
            cached: false,
            peer_parked: false,
            drain: kind.drains(),
            released: false,
        })
    }

    pub fn note_reserve_failure(&self, kind: AllocationKind) {
        self.stats.note(kind, None);
    }

    pub fn stats(&self) -> &Arc<PortStats> {
        &self.stats
    }

    /// Core, adapter and host allocation failures on this port.
    pub fn reserve_failures(&self) -> u64 {
        let f = self.stats.failures();
        f.tx_block
            + f.rx_chunk
            + f.ooo
            + f.send_record
            + f.active_state
            + f.rx_progress
            + f.logical
            + f.other
            + f.adapter_tx
            + f.adapter_rx
            + f.stream_state
            + f.egress
            + f.stateless
    }

    /// Whether every level of this port keeps the progress reserves.
    pub fn progress_reserve_active(&self) -> bool {
        [self.global.high, self.port_limit, self.peer_limit].into_iter().all(|limit| self.global.progress_reserve_active(limit))
    }

    pub fn physical_waiters(&self) -> KindCounts {
        self.global.physical_waiters_on(&self.physical_port)
    }

    pub fn memory_handle(&mut self, peer: PeerId) -> MemoryHandle {
        let counter = self.physical_peers.entry(peer).or_insert_with(|| LevelUse::for_peer(peer)).clone();
        MemoryHandle {
            global: Arc::clone(&self.global),
            port: Arc::clone(&self.physical_port),
            peer: counter,
            port_limit: self.port_limit,
            peer_limit: self.peer_limit,
            stats: Arc::clone(&self.stats),
        }
    }

    /// Borrow allocation owners for a synchronous batch. Only returned leases
    /// retain references; constructing and dropping the scope does not touch
    /// the owners' reference counts.
    pub(crate) fn memory_scope(&mut self, peer: PeerId) -> MemoryScope<'_> {
        MemoryScope {
            global: &self.global,
            port: &self.physical_port,
            peer: self.physical_peers.entry(peer).or_insert_with(|| LevelUse::for_peer(peer)),
            port_limit: self.port_limit,
            peer_limit: self.peer_limit,
            stats: &self.stats,
        }
    }

    pub(crate) fn port_memory_handle(&self) -> PortMemoryHandle {
        PortMemoryHandle {
            global: Arc::clone(&self.global),
            port: Arc::clone(&self.physical_port),
            port_limit: self.port_limit,
            stats: Arc::clone(&self.stats),
            recycled: None,
        }
    }

    pub fn physical_used(&self) -> u64 {
        self.physical_port.used.load(Ordering::Relaxed)
    }

    /// Prepaid RX bytes at global, port and all peers of this port. Exported
    /// payload owners keep these promises charged after their connection closes.
    pub fn rx_progress_bytes(&self) -> [u64; 3] {
        [
            self.global.rx_progress.load(Ordering::Relaxed),
            self.physical_port.rx_progress.load(Ordering::Relaxed),
            self.physical_peers.values().map(|p| p.rx_progress.load(Ordering::Relaxed)).sum(),
        ]
    }

    /// Admission state owed by the global, port and peer levels (the peer
    /// entry sums this port's peers).
    pub fn admission_debt(&self) -> [u64; 3] {
        let peers = self.physical_peers.values().map(|p| p.debt.load(Ordering::Relaxed)).sum();
        [self.global.admission_debt(), self.physical_port.debt.load(Ordering::Relaxed), peers]
    }

    /// Record that `level` refused `bytes` of admission state for a new
    /// connection. Buffering on that level leaves the room until the returned
    /// token drops; a level already owed the admission reserve takes no more.
    pub fn admit_debt(&mut self, peer: PeerId, level: Level, bytes: u64) -> AdmitDebt {
        let owner = match level {
            Level::Global => None,
            Level::Port => Some(Arc::clone(&self.physical_port)),
            Level::Peer => Some(self.physical_peers.entry(peer).or_insert_with(|| LevelUse::for_peer(peer)).clone()),
        };
        let counter = owner.as_ref().map_or(&self.global.admit_debt, |l| &l.debt);
        let limit = match level {
            Level::Global => self.global.high,
            Level::Port => self.port_limit,
            Level::Peer => self.peer_limit,
        };
        let headroom = self.global.headroom(limit, Tier::Bulk);
        // Another shard may raise shared reserves between the two snapshots.
        let cap =
            if headroom == 0 { self.global.admit_reserve.load(Ordering::Relaxed) } else { headroom.saturating_sub(self.global.headroom(limit, Tier::Admit)) };
        let mut cur = counter.load(Ordering::Relaxed);
        let owed = loop {
            let add = bytes.min(cap.saturating_sub(cur));
            if add == 0 {
                break 0;
            }
            match counter.compare_exchange_weak(cur, cur + add, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => break add,
                Err(v) => cur = v,
            }
        };
        AdmitDebt { global: Arc::clone(&self.global), level: owner, bytes: owed }
    }

    /// A read-only admission hint for a sender parked after an allocation
    /// failure. The actual allocation still performs atomic reservations.
    pub fn can_allocate(&self, peer: PeerId, bytes: u64, kind: AllocationKind) -> bool {
        // A failed allocator may briefly hold the global share before its
        // port/peer check rolls it back. Do not mistake that transient share
        // for durable pressure and park without a future release notification.
        let _allocation = self.global.allocation_lock.lock().unwrap();
        let tier = kind.tier();
        let peer_fits = self.physical_peers.get(&peer).map_or(bytes <= self.global.level_limit(self.peer_limit, tier, 0, 0), |p| {
            p.used.load(Ordering::Relaxed).checked_add(bytes).is_some_and(|n| n <= p.limit(&self.global, self.peer_limit, tier))
        });
        self.global.reserved().checked_add(bytes).is_some_and(|n| n <= self.global.global_limit(tier))
            && self.physical_used().checked_add(bytes).is_some_and(|n| n <= self.physical_port.limit(&self.global, self.port_limit, tier))
            && peer_fits
    }

    pub fn level(&self) -> Pressure {
        self.global.level()
    }

    /// Highest pressure across the global, port and this peer's level, each
    /// measured against its own share (docs/design/0007 §2.5). Receive-side
    /// gating uses this so a full port/peer tightens windows even while the
    /// global budget is nearly empty.
    pub fn level_for(&self, peer: PeerId) -> Pressure {
        let port = self.global.level_within(self.physical_used(), self.port_limit);
        let peer_level = self.physical_peers.get(&peer).map_or(Pressure::Free, |p| self.global.level_within(p.used.load(Ordering::Relaxed), self.peer_limit));
        self.global.level().max(port).max(peer_level)
    }

    /// Connections holding send-side bytes on this port (docs/design/0007 §2.2).
    pub fn senders(&self) -> u32 {
        self.senders
    }

    /// Writes rejected by the per-connection send share.
    pub fn share_blocked(&self) -> u64 {
        self.stats.share_blocked()
    }

    /// Per-connection send share in bytes (docs/design/0007 §2.2). Both the
    /// port and the peer level constrain; within a level the share splits per
    /// sender, always leaving one share for the next connection. The share is
    /// counted in whole TX payload blocks, with one block
    /// per sender reserved for the partial-buffer-plus-partial-queue
    /// transient. Descriptor reservations separately enforce physical limits. The floor
    /// keeps a minimal in-flight quantum no matter the sender count.
    pub fn send_share(&self, peer: PeerId) -> u64 {
        self.share_with_peer(peer, Self::share_blocks(self.port_limit, self.senders))
    }

    /// Within the shard, every peer sender is also a port sender. Standalone
    /// Budget users can edit the peer table, so keep send_share general.
    pub(crate) fn connection_send_share(&self, peer: PeerId) -> u64 {
        if self.senders == 0 {
            return self.clamp_share(Self::share_blocks(self.port_limit.min(self.peer_limit), 0));
        }
        let port = Self::share_blocks(self.port_limit, self.senders);
        // With equal limits the port has at least as many senders. At the
        // floor even a tighter peer limit cannot reduce the clamped share.
        if self.port_limit == self.peer_limit || port * crate::buf::TX_BLOCK as u64 <= MIN_SEND_SHARE {
            return self.clamp_share(port);
        }
        self.share_with_peer(peer, port)
    }

    fn share_with_peer(&self, peer: PeerId, port_blocks: u64) -> u64 {
        let senders = self.peers.get(&peer).map_or(0, |p| p.senders);
        self.clamp_share(port_blocks.min(Self::share_blocks(self.peer_limit, senders)))
    }

    fn share_blocks(limit: u64, senders: u32) -> u64 {
        let total = limit / crate::buf::TX_BLOCK_CHARGE;
        let n = u64::from(senders) + 1;
        total.saturating_sub(n) / n
    }

    fn clamp_share(&self, blocks: u64) -> u64 {
        let hi = self.port_limit.min(self.peer_limit);
        let floor = MIN_SEND_SHARE.min(hi);
        (blocks * crate::buf::TX_BLOCK as u64).clamp(floor, hi)
    }

    pub(crate) fn sender_add(&mut self, peer: PeerId) {
        self.senders += 1;
        self.peers.entry(peer).or_default().senders += 1;
    }

    pub(crate) fn share_epoch(&self) -> u64 {
        self.share_epoch
    }

    /// A connection emptied its send side or went away: every other sender's
    /// share just grew, so parked senders re-evaluate.
    pub(crate) fn sender_del(&mut self, peer: PeerId) {
        self.senders = self.senders.saturating_sub(1);
        if let Some(p) = self.peers.get_mut(&peer) {
            p.senders = p.senders.saturating_sub(1);
            if p.bytes == 0 && p.conns == 0 && p.senders == 0 {
                self.peers.remove(&peer);
            }
        }
        self.share_epoch = self.share_epoch.wrapping_add(1);
        self.global.wake_waiters();
    }

    /// Charge TCP payload for flow-control and per-peer byte quotas. Actual
    /// backing is separately charged by `try_allocate` before allocation.
    /// `force` never bypasses either limit.
    pub fn try_reserve(&mut self, peer: PeerId, n: u64, _force: bool) -> bool {
        if n == 0 {
            return true;
        }
        let Some(port_used) = self.used.checked_add(n) else {
            self.note_reserve_failure(AllocationKind::Logical);
            return false;
        };
        // Reject requests that cannot fit even against an empty peer before
        // probing the table: `HashMap::entry` on a missing key can reserve
        // capacity, and a rejected reservation must neither grow an empty map
        // nor resize an already-full one. Accumulated per-peer limits are still
        // checked below for peers that already hold bytes.
        if port_used > self.port_limit || n > self.peer_limit {
            self.note_reserve_failure(AllocationKind::Logical);
            return false;
        }
        // One table probe on the success path. Reading the peer with `get` and
        // then writing it with `entry` hashed `PeerId` twice per reservation.
        // The probe result is decided inside the match so the mutable borrow of
        // `peers` ends before any failure bookkeeping or the `used` commit.
        let admitted = match self.peers.entry(peer) {
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let pu = o.get_mut();
                match pu.bytes.checked_add(n) {
                    Some(peer_used) if peer_used <= self.peer_limit => {
                        pu.bytes = peer_used;
                        true
                    }
                    _ => false,
                }
            }
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(PeerUsage { bytes: n, ..PeerUsage::default() });
                true
            }
        };
        if !admitted {
            self.note_reserve_failure(AllocationKind::Logical);
            return false;
        }
        self.used = port_used;
        true
    }

    /// Undo a reservation made in the same synchronous operation. No other
    /// shard work can observe it, so this must not wake memory waiters.
    pub fn cancel_reserve(&mut self, peer: PeerId, n: u64) {
        if n == 0 {
            return;
        }
        self.used -= n;
        if let Some(p) = self.peers.get_mut(&peer) {
            p.bytes -= n;
            if p.bytes == 0 && p.conns == 0 && p.senders == 0 {
                self.peers.remove(&peer);
            }
        }
    }

    pub fn release(&mut self, peer: PeerId, n: u64) {
        if n == 0 {
            return;
        }
        self.cancel_reserve(peer, n);
        self.global.wake_waiters();
    }

    pub fn peer_conn_add(&mut self, peer: PeerId) -> bool {
        let e = self.peers.entry(peer).or_default();
        if e.conns >= self.peer_max_conns {
            return false;
        }
        e.conns += 1;
        true
    }

    pub fn peer_conn_del(&mut self, peer: PeerId) {
        if let Some(p) = self.peers.get_mut(&peer) {
            p.conns = p.conns.saturating_sub(1);
            if p.bytes == 0 && p.conns == 0 && p.senders == 0 {
                self.peers.remove(&peer);
            }
        }
    }
}

/// Pool backing belongs to its shard's port, never to the last caching peer.
pub(crate) struct PortMemoryHandle {
    global: Arc<GlobalBudget>,
    port: Arc<LevelUse>,
    port_limit: u64,
    stats: Arc<PortStats>,
    recycled: Option<MemoryLease>,
}

impl PortMemoryHandle {
    pub(crate) fn matches(&self, budget: &Budget) -> bool {
        Arc::ptr_eq(&self.global, &budget.global) && Arc::ptr_eq(&self.port, &budget.physical_port)
    }

    pub(crate) fn owns(&self, lease: &MemoryLease) -> bool {
        Arc::ptr_eq(&self.global, &lease.global) && Arc::ptr_eq(&self.port, &lease.port)
    }

    #[inline]
    pub(crate) fn recycle_lease(&mut self, mut lease: MemoryLease) {
        if self.recycled.is_none() {
            lease.release_in_place();
            self.recycled = Some(lease);
        }
    }

    pub(crate) fn clear_recycled(&mut self) {
        self.recycled = None;
    }

    #[inline]
    pub(crate) fn try_allocate_tx_block(&mut self, budget: &mut Budget, peer: PeerId, bytes: u64) -> Option<MemoryLease> {
        if let Some(mut lease) = self.recycled.take() {
            if lease.peer.as_ref().is_none_or(|owner| owner.peer_id != peer) {
                if let Some(old) = lease.peer.take() {
                    budget.put_peer_arc(old);
                }
                lease.peer = Some(budget.take_peer_arc(peer));
            }
            let peer_ref = lease.peer.as_ref().unwrap();
            if let Some(level) = reserve_physical(&lease.global, &lease.port, peer_ref, budget.port_limit, budget.peer_limit, bytes, AllocationKind::TxBlock) {
                budget.stats.note(AllocationKind::TxBlock, Some(level));
                lease.global.request_cache_reclaim();
                self.recycled = Some(lease);
                return None;
            }
            lease.bytes = bytes;
            lease.peer_limit = budget.peer_limit;
            lease.cached = false;
            lease.peer_parked = false;
            lease.drain = true;
            lease.released = false;
            return Some(lease);
        }
        budget.try_allocate_kind(peer, bytes, AllocationKind::TxBlock)
    }

    pub(crate) fn try_allocate_cached_index(&self, bytes: u64) -> Option<MemoryLease> {
        if self.global.has_waiters() || self.global.admission_debt() != 0 || self.port.debt.load(Ordering::Acquire) != 0 {
            return None;
        }
        let refused = {
            let _allocation = self.global.allocation_lock.lock().unwrap();
            if !self.global.try_reserve(bytes, Tier::Block) {
                Some(Level::Global)
            } else if !reserve_amount(&self.port.used, self.port.limit(&self.global, self.port_limit, Tier::Block), bytes) {
                self.global.release_uncommitted(bytes);
                Some(Level::Port)
            } else {
                None
            }
        };
        if let Some(level) = refused {
            self.stats.note(AllocationKind::TxIndex, Some(level));
            self.global.request_cache_reclaim();
            return None;
        }
        let mut lease = MemoryLease {
            global: Arc::clone(&self.global),
            port: Arc::clone(&self.port),
            peer: None,
            bytes,
            peer_limit: 0,
            cached: false,
            peer_parked: false,
            drain: false,
            released: false,
        };
        if !self.global.try_cache(bytes) {
            return None;
        }
        lease.cached = true;
        Some(lease)
    }
}

#[derive(Clone)]
pub struct MemoryHandle {
    global: Arc<GlobalBudget>,
    port: Arc<LevelUse>,
    peer: Arc<LevelUse>,
    port_limit: u64,
    peer_limit: u64,
    stats: Arc<PortStats>,
}

impl MemoryHandle {
    /// Physical leases currently assigned to this peer. Parked TX-pool blocks
    /// are port-owned instead; cached PacketPool leases remain peer-owned.
    pub fn peer_physical_used(&self) -> u64 {
        self.peer.used.load(Ordering::Acquire)
    }

    /// Optional prepaid RX promises still owned by this peer.
    pub fn peer_rx_progress_bytes(&self) -> u64 {
        self.peer.rx_progress.load(Ordering::Relaxed)
    }

    /// Allocate at the admission tier. Paths that drain buffered bytes use
    /// [`Self::try_allocate_kind`] with their kind.
    pub fn try_allocate(&self, bytes: u64) -> Option<MemoryLease> {
        self.try_allocate_kind(bytes, AllocationKind::Other)
    }

    pub fn try_allocate_kind(&self, bytes: u64, kind: AllocationKind) -> Option<MemoryLease> {
        self.try_allocate_level(bytes, kind).ok()
    }

    /// Like [`Self::try_allocate_kind`], but reports the level that refused.
    pub fn try_allocate_level(&self, bytes: u64, kind: AllocationKind) -> Result<MemoryLease, Level> {
        // Keep this body separate from the temporary core-allocation constructor:
        // sharing the refusal path as a call added ~1% instructions to retained-handle allocation.
        if let Some(level) = self.reserve(bytes, kind) {
            self.stats.note(kind, Some(level));
            // Idle cached blocks may hold the share this allocation needs.
            self.global.request_cache_reclaim();
            return Err(level);
        }
        Ok(MemoryLease {
            global: Arc::clone(&self.global),
            port: Arc::clone(&self.port),
            peer: Some(Arc::clone(&self.peer)),
            bytes,
            peer_limit: self.peer_limit,
            cached: false,
            peer_parked: false,
            drain: kind.drains(),
            released: false,
        })
    }

    fn reserve(&self, bytes: u64, kind: AllocationKind) -> Option<Level> {
        reserve_physical(&self.global, &self.port, &self.peer, self.port_limit, self.peer_limit, bytes, kind)
    }

    pub fn global(&self) -> &Arc<GlobalBudget> {
        &self.global
    }
}

/// Borrowed owners for allocations that finish before the budget is reused.
/// Leases remain independently owned and may outlive both scope and budget.
/// Keep the retained-handle and ordinary core allocation paths unchanged.
pub(crate) struct MemoryScope<'a> {
    global: &'a Arc<GlobalBudget>,
    port: &'a Arc<LevelUse>,
    peer: &'a Arc<LevelUse>,
    port_limit: u64,
    peer_limit: u64,
    stats: &'a Arc<PortStats>,
}

impl MemoryScope<'_> {
    /// Reserve an optional credit without letting idle connections consume the
    /// entire level. Counter reservations roll back on either cap or physical
    /// failure; only actual state failure may reject admission.
    pub(crate) fn try_rx_progress(&self, bytes: u64) -> Option<RxProgressCredit> {
        let counters = [(&self.global.rx_progress, self.global.high), (&self.port.rx_progress, self.port_limit), (&self.peer.rx_progress, self.peer_limit)];
        for (i, (counter, limit)) in counters.iter().enumerate() {
            if !reserve_amount(counter, limit / RX_PROGRESS_DIVISOR, bytes) {
                for (counter, _) in &counters[..i] {
                    counter.fetch_sub(bytes, Ordering::AcqRel);
                }
                self.stats.note(AllocationKind::RxProgress, None);
                return None;
            }
        }
        match self.try_allocate_level(bytes, AllocationKind::RxProgress) {
            Ok(lease) => Some(RxProgressCredit { lease }),
            Err(_) => {
                for (counter, _) in counters {
                    counter.fetch_sub(bytes, Ordering::AcqRel);
                }
                None
            }
        }
    }

    #[inline]
    pub(crate) fn try_allocate_level(&self, bytes: u64, kind: AllocationKind) -> Result<MemoryLease, Level> {
        if let Some(level) = reserve_physical(self.global, self.port, self.peer, self.port_limit, self.peer_limit, bytes, kind) {
            self.stats.note(kind, Some(level));
            self.global.request_cache_reclaim();
            return Err(level);
        }
        Ok(MemoryLease {
            global: Arc::clone(self.global),
            port: Arc::clone(self.port),
            peer: Some(Arc::clone(self.peer)),
            bytes,
            peer_limit: self.peer_limit,
            cached: false,
            peer_parked: false,
            drain: kind.drains(),
            released: false,
        })
    }
}

/// The credit cap follows the same lifetime as the physical promise, including
/// payload slices retained outside the shard. It cannot be cached or reassigned.
pub(crate) struct RxProgressCredit {
    lease: MemoryLease,
}

impl Drop for RxProgressCredit {
    fn drop(&mut self) {
        self.lease.global.rx_progress.fetch_sub(self.lease.bytes, Ordering::AcqRel);
        self.lease.port.rx_progress.fetch_sub(self.lease.bytes, Ordering::AcqRel);
        self.lease.peer.as_ref().unwrap().rx_progress.fetch_sub(self.lease.bytes, Ordering::AcqRel);
    }
}

/// One allocation's global/port reservation. Cached blocks can temporarily
/// release their peer share without releasing the still-resident backing.
pub struct MemoryLease {
    global: Arc<GlobalBudget>,
    port: Arc<LevelUse>,
    peer: Option<Arc<LevelUse>>,
    bytes: u64,
    peer_limit: u64,
    cached: bool,
    /// A cached payload remembers its counter without owning a peer share.
    /// Index leases never park their peer charge.
    peer_parked: bool,
    /// Counted in each level's `drain` (a TX block or send record in use).
    drain: bool,
    released: bool,
}

/// A peer-only reservation keeps the old index owner until the write commits.
pub(crate) struct IndexPeerReservation {
    global: Arc<GlobalBudget>,
    peer: Option<Arc<LevelUse>>,
    bytes: u64,
    peer_limit: u64,
}

impl Drop for IndexPeerReservation {
    fn drop(&mut self) {
        if let Some(peer) = self.peer.take() {
            peer.used.fetch_sub(self.bytes, Ordering::AcqRel);
            self.global.wake_waiters();
        }
    }
}

impl MemoryLease {
    pub(crate) fn belongs_to(&self, budget: &Budget) -> bool {
        Arc::ptr_eq(&self.global, &budget.global) && Arc::ptr_eq(&self.port, &budget.physical_port)
    }

    pub(crate) fn can_reuse_index(&self, budget: &Budget, peer: PeerId, empty: bool) -> bool {
        debug_assert!(!self.peer_parked);
        self.belongs_to(budget) && (empty || self.peer.as_ref().is_some_and(|owner| owner.peer_id == peer))
    }

    /// Prepare peer capacity before a new payload becomes drain. The old
    /// owner stays charged until commit; dropping the token rolls back only
    /// the new peer reservation, without reporting ACK-released bytes.
    pub(crate) fn prepare_index_peer(&self, budget: &mut Budget, peer: PeerId, empty: bool) -> Result<Option<IndexPeerReservation>, ()> {
        debug_assert!(!self.drain && !self.peer_parked && self.peer.is_some());
        if !self.belongs_to(budget) {
            return Err(());
        }
        if self.peer.as_ref().is_some_and(|owner| owner.peer_id == peer) {
            return Ok(None);
        }
        if !empty {
            return Err(());
        }
        let peer_limit = budget.peer_limit;
        let reserved = {
            let counter = budget.physical_peer(peer);
            let _allocation = self.global.allocation_lock.lock().unwrap();
            reserve_amount(&counter.used, counter.limit(&self.global, peer_limit, Tier::Block), self.bytes)
        };
        if !reserved {
            budget.stats.note(AllocationKind::TxIndex, Some(Level::Peer));
            self.global.request_cache_reclaim();
            return Err(());
        }
        let counter = budget.take_peer_arc(peer);
        Ok(Some(IndexPeerReservation { global: Arc::clone(&self.global), peer: Some(counter), bytes: self.bytes, peer_limit }))
    }

    pub(crate) fn commit_index_peer(&mut self, budget: &mut Budget, mut reservation: IndexPeerReservation) {
        debug_assert!(Arc::ptr_eq(&self.global, &reservation.global) && self.bytes == reservation.bytes);
        let old = self.peer.replace(reservation.peer.take().expect("prepared index peer")).expect("TX index has a peer");
        self.peer_limit = reservation.peer_limit;
        old.used.fetch_sub(self.bytes, Ordering::AcqRel);
        self.global.wake_waiters();
        budget.put_peer_arc(old);
    }

    /// Empty TX indexes remain peer-owned; only their reclaimability is cached.
    pub(crate) fn park_index(&mut self) -> bool {
        debug_assert!(!self.drain && !self.peer_parked && self.peer.is_some());
        if self.cached {
            return true;
        }
        let owed = self.global.admission_debt() != 0 || self.port.debt.load(Ordering::Acquire) != 0;
        if owed || self.global.has_waiters() || !self.global.try_cache(self.bytes) {
            return false;
        }
        self.cached = true;
        true
    }

    pub(crate) fn activate_index(&mut self) {
        debug_assert!(!self.drain && !self.peer_parked && self.peer.is_some());
        if std::mem::take(&mut self.cached) {
            self.global.release_cache(self.bytes);
        }
    }

    /// Release preallocation slack only after checking the actual backing size.
    pub(crate) fn shrink_index_to(&mut self, bytes: u64) {
        debug_assert!(!self.peer_parked);
        assert!(!self.drain && bytes <= self.bytes);
        let released = self.bytes - bytes;
        self.bytes = bytes;
        if released == 0 {
            return;
        }
        if self.cached {
            self.global.release_cache(released);
        }
        if let Some(peer) = &self.peer {
            peer.used.fetch_sub(released, Ordering::AcqRel);
        }
        self.port.used.fetch_sub(released, Ordering::AcqRel);
        self.global.release(released);
    }

    /// Keep an idle block for reuse. While any allocator is parked, the block
    /// is released instead: a cached block would pin the share it waits for
    /// without a failure left to request its reclaim.
    pub fn park_cached(&mut self) -> bool {
        debug_assert!(!self.peer_parked);
        // Owed admission state needs this room back too (docs/design/0006 §2).
        let owed = self.global.admit_debt.load(Ordering::Acquire) != 0 || self.port.debt.load(Ordering::Acquire) != 0;
        if owed || self.global.has_waiters() || !self.global.try_cache(self.bytes) {
            return false;
        }
        self.stop_draining();
        if let Some(peer) = &self.peer {
            peer.used.fetch_sub(self.bytes, Ordering::AcqRel);
            self.global.wake_waiters();
        }
        self.peer_parked = true;
        self.cached = true;
        true
    }

    #[inline]
    pub(crate) fn park_cached_with_index(&mut self, index: &mut MemoryLease) -> bool {
        debug_assert!(!self.peer_parked);
        debug_assert!(!index.drain && !index.peer_parked && index.peer.is_some());
        let cache_bytes = if index.cached { self.bytes } else { self.bytes + index.bytes };
        let owed = self.global.admit_debt.load(Ordering::Acquire) != 0 || self.port.debt.load(Ordering::Acquire) != 0;
        if owed || self.global.has_waiters() || !self.global.try_cache(cache_bytes) {
            return false;
        }
        self.stop_draining();
        if let Some(peer) = &self.peer {
            peer.used.fetch_sub(self.bytes, Ordering::AcqRel);
            self.global.wake_waiters();
        }
        self.peer_parked = true;
        self.cached = true;
        index.cached = true;
        true
    }

    /// Reacquire the peer share even when the cached counter still matches.
    /// A refusal leaves the remembered counter uncharged and reusable.
    pub fn assign(&mut self, budget: &mut Budget, peer: PeerId) -> bool {
        debug_assert!(self.peer_parked || self.peer.is_none());
        if !self.belongs_to(budget) {
            return false;
        }
        let same_peer = self.peer.as_ref().is_some_and(|owner| owner.peer_id == peer);
        let peer_limit = budget.peer_limit;
        let reserved = {
            let counter = if same_peer { self.peer.as_ref().unwrap() } else { budget.physical_peer(peer) };
            if !reserve_amount(&counter.used, counter.limit(&self.global, peer_limit, Tier::Block), self.bytes) {
                budget.stats.note(AllocationKind::TxBlock, Some(Level::Peer));
                self.global.request_cache_reclaim();
                return false;
            }
            for drain in [&self.global.drain, &self.port.drain, &counter.drain] {
                drain.fetch_add(self.bytes, Ordering::AcqRel);
            }
            true
        };
        debug_assert!(reserved);
        self.drain = true;
        self.peer_limit = peer_limit;
        if !same_peer {
            let new_peer = budget.take_peer_arc(peer);
            if let Some(old) = self.peer.replace(new_peer) {
                budget.put_peer_arc(old);
            }
        }
        self.peer_parked = false;
        if self.cached {
            self.cached = false;
            self.global.release_cache(self.bytes);
        }
        true
    }

    #[inline]
    pub(crate) fn assign_with_index(&mut self, budget: &mut Budget, peer: PeerId, index: &mut MemoryLease) -> bool {
        debug_assert!(self.peer_parked || self.peer.is_none());
        debug_assert!(!index.drain && !index.peer_parked && index.peer.is_some());
        debug_assert!(self.belongs_to(budget) && index.belongs_to(budget));
        let peer_limit = budget.peer_limit;
        let index_same_peer = index.peer.as_ref().is_some_and(|owner| owner.peer_id == peer);
        let block_same_peer = self.peer.as_ref().is_some_and(|owner| owner.peer_id == peer);
        if index_same_peer && block_same_peer {
            let counter = self.peer.as_ref().unwrap();
            if !reserve_amount(&counter.used, counter.limit(&self.global, peer_limit, Tier::Block), self.bytes) {
                budget.stats.note(AllocationKind::TxBlock, Some(Level::Peer));
                self.global.request_cache_reclaim();
                return false;
            }
            for drain in [&self.global.drain, &self.port.drain, &counter.drain] {
                drain.fetch_add(self.bytes, Ordering::AcqRel);
            }
            self.drain = true;
            self.peer_limit = peer_limit;
            self.peer_parked = false;
            let released_cache = if self.cached {
                self.cached = false;
                self.bytes
            } else {
                0
            } + if index.cached {
                index.cached = false;
                index.bytes
            } else {
                0
            };
            if released_cache != 0 {
                self.global.release_cache(released_cache);
            }
            return true;
        }
        let idx = (peer.0 as usize) & (PEER_CACHE_SLOTS - 1);
        if budget.peer_cache[idx].counter.as_ref().is_none_or(|c| c.peer_id != peer) {
            let _ = budget.physical_peer(peer);
        }
        let counter = budget.peer_cache[idx].counter.as_ref().unwrap();
        let limit = counter.limit(&self.global, peer_limit, Tier::Block);
        if index_same_peer {
            if !reserve_amount(&counter.used, limit, self.bytes) {
                budget.stats.note(AllocationKind::TxBlock, Some(Level::Peer));
                self.global.request_cache_reclaim();
                return false;
            }
        } else if !reserve_amount(&counter.used, limit, self.bytes + index.bytes) {
            let index_ok = {
                let _allocation = self.global.allocation_lock.lock().unwrap();
                reserve_amount(&counter.used, counter.limit(&self.global, peer_limit, Tier::Block), index.bytes)
            };
            if !index_ok {
                budget.stats.note(AllocationKind::TxIndex, Some(Level::Peer));
                self.global.request_cache_reclaim();
                return false;
            }
            if !reserve_amount(&counter.used, counter.limit(&self.global, peer_limit, Tier::Block), self.bytes) {
                counter.used.fetch_sub(index.bytes, Ordering::AcqRel);
                self.global.wake_waiters();
                budget.stats.note(AllocationKind::TxBlock, Some(Level::Peer));
                self.global.request_cache_reclaim();
                return false;
            }
        }
        for drain in [&self.global.drain, &self.port.drain, &counter.drain] {
            drain.fetch_add(self.bytes, Ordering::AcqRel);
        }
        self.drain = true;
        self.peer_limit = peer_limit;
        if !block_same_peer {
            let slot = &mut budget.peer_cache[idx];
            let new_peer = slot.spares[0].take().or_else(|| slot.spares[1].take()).unwrap_or_else(|| Arc::clone(slot.counter.as_ref().unwrap()));
            if let Some(old) = self.peer.replace(new_peer) {
                budget.put_peer_arc(old);
            }
        }
        self.peer_parked = false;
        if !index_same_peer {
            let slot = &mut budget.peer_cache[idx];
            let new_peer = slot.spares[1].take().or_else(|| slot.spares[0].take()).unwrap_or_else(|| Arc::clone(slot.counter.as_ref().unwrap()));
            let old = index.peer.replace(new_peer).expect("TX index has a peer");
            index.peer_limit = peer_limit;
            old.used.fetch_sub(index.bytes, Ordering::AcqRel);
            self.global.wake_waiters();
            budget.put_peer_arc(old);
        }
        let released_cache = if self.cached {
            self.cached = false;
            self.bytes
        } else {
            0
        } + if index.cached {
            index.cached = false;
            index.bytes
        } else {
            0
        };
        if released_cache != 0 {
            self.global.release_cache(released_cache);
        }
        true
    }
}

impl MemoryLease {
    fn stop_draining(&mut self) {
        if std::mem::take(&mut self.drain) {
            self.global.drain.fetch_sub(self.bytes, Ordering::AcqRel);
            self.global.drained.fetch_add(self.bytes, Ordering::AcqRel);
            for level in std::iter::once(&self.port).chain(&self.peer) {
                level.drain.fetch_sub(self.bytes, Ordering::AcqRel);
                level.drained.fetch_add(self.bytes, Ordering::AcqRel);
            }
        }
    }

    #[inline]
    fn release_in_place(&mut self) {
        debug_assert!(!self.released);
        self.stop_draining();
        if self.cached {
            self.cached = false;
            self.global.release_cache(self.bytes);
        }
        if !self.peer_parked {
            if let Some(peer) = &self.peer {
                peer.used.fetch_sub(self.bytes, Ordering::AcqRel);
            }
        }
        self.port.used.fetch_sub(self.bytes, Ordering::AcqRel);
        self.global.release(self.bytes);
        self.peer_parked = true;
        self.released = true;
    }
}

impl Drop for MemoryLease {
    fn drop(&mut self) {
        if !self.released {
            self.release_in_place();
        }
    }
}

/// Admission state a level owes after refusing a new connection. Buffering
/// on the level leaves the room until this drops (docs/design/0006 §2).
pub struct AdmitDebt {
    global: Arc<GlobalBudget>,
    level: Option<Arc<LevelUse>>,
    bytes: u64,
}

impl AdmitDebt {
    /// Bytes of TX blocks and send records the owed level has released so
    /// far. A debt whose level stops releasing them only holds room back.
    pub fn released(&self) -> u64 {
        self.level.as_ref().map_or(&self.global.drained, |l| &l.drained).load(Ordering::Acquire)
    }
}

impl Drop for AdmitDebt {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let counter = self.level.as_ref().map_or(&self.global.admit_debt, |l| &l.debt);
        counter.fetch_sub(self.bytes, Ordering::AcqRel);
        // The TX block and bulk limits rise again.
        self.global.wake_waiters();
    }
}

#[cfg(test)]
mod tests {
    mod qa;

    /// A rejected reservation for a peer that has no entry must not grow the
    /// table. `HashMap::entry` on a missing key can reserve before the key is
    /// ever inserted, so the limit pre-check has to happen first.
    #[test]
    fn rejected_reserve_for_absent_peer_does_not_grow_the_table() {
        let global = GlobalBudget::new(1 << 20);
        let mut budget = Budget::new(global);
        assert_eq!(budget.peers.capacity(), 0);
        // Above the per-peer limit.
        assert!(!budget.try_reserve(PeerId(1), budget.peer_limit + 1, false));
        assert_eq!(budget.peers.capacity(), 0, "missing-peer rejection must not allocate");
        assert_eq!(budget.peers.len(), 0);
        // Above the port limit.
        assert!(!budget.try_reserve(PeerId(2), budget.port_limit + 1, false));
        assert_eq!(budget.peers.capacity(), 0, "port rejection must not allocate");
        assert_eq!(budget.peers.len(), 0);
        assert_eq!(budget.used, 0);
    }

    #[test]
    fn issue37_credit_caps_roll_back_at_every_level_and_return_on_drop() {
        let charge = crate::buf::rx_progress_charge(1500);
        for level in [Level::Global, Level::Port, Level::Peer] {
            let limit = 1 << 20;
            let high = if level == Level::Global { limit } else { 2 * limit };
            let port = if level == Level::Peer { high } else { limit };
            let global = GlobalBudget::new(high);
            let mut budget = Budget::new(global.clone());
            budget.set_limits(port, limit, 4096);
            let mut credits = Vec::new();
            for _ in 0..limit / RX_PROGRESS_DIVISOR / charge {
                credits.push(budget.memory_scope(PeerId(1)).try_rx_progress(charge).unwrap());
            }
            let before = budget.rx_progress_bytes();
            assert_eq!(before, [limit / RX_PROGRESS_DIVISOR; 3]);
            assert!(budget.memory_scope(PeerId(1)).try_rx_progress(charge).is_none());
            assert_eq!(budget.rx_progress_bytes(), before, "{level:?} cap rollback");
            assert_eq!(global.reserved(), before[0]);
            let other = budget.memory_scope(PeerId(2)).try_rx_progress(charge);
            assert_eq!(other.is_some(), level == Level::Peer, "another peer has independent credit capacity");
            drop(other);
            credits.pop();
            let next = budget.memory_scope(PeerId(1)).try_rx_progress(charge).unwrap();
            drop((next, credits));
            assert_eq!(budget.rx_progress_bytes(), [0; 3]);
            assert_eq!(global.reserved(), 0);
        }
    }

    #[test]
    fn issue37_credit_global_cap_is_shared_across_concurrent_shards() {
        let global = GlobalBudget::new(1 << 20);
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let global = global.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut budget = Budget::new(global);
                    let mut credits = Vec::new();
                    for _ in 0..32 {
                        if let Some(credit) = budget.memory_scope(PeerId(1)).try_rx_progress(8192) {
                            credits.push(credit);
                        }
                    }
                    barrier.wait();
                    credits
                })
            })
            .collect();
        let credits: Vec<_> = threads.into_iter().flat_map(|t| t.join().unwrap()).collect();
        assert_eq!(credits.len(), 16);
        assert_eq!(global.rx_progress.load(Ordering::Relaxed), global.high() / RX_PROGRESS_DIVISOR);
        drop(credits);
        assert_eq!(global.rx_progress.load(Ordering::Relaxed), 0);
        assert_eq!(global.reserved(), 0);
    }

    #[test]
    fn memory_handle_reports_peer_ownership_not_port_cache() {
        let global = GlobalBudget::new(8 << 20);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(global.high(), global.high(), 8);
        let peer = budget.memory_handle(PeerId(1));
        let other = budget.memory_handle(PeerId(2));
        let other_lease = other.try_allocate_kind(2048, AllocationKind::RxChunk).unwrap();
        let packet_pool = crate::pktpool::PacketPool::new(peer.clone(), 4096, 2);
        let packet = packet_pool.get().unwrap();
        assert_eq!(peer.peer_physical_used(), 4096);
        drop(packet);
        assert_eq!(packet_pool.cached(), 1);
        assert_eq!(packet_pool.in_use(), 0);
        assert_eq!(peer.peer_physical_used(), 4096, "free packets retain their peer lease");
        assert_eq!(other.peer_physical_used(), 2048);
        assert_eq!(budget.physical_used(), 6144);
        assert_eq!(global.cached_bytes(), 0, "the TX cache ledger does not count PacketPool free");
        drop(packet_pool);
        assert_eq!(peer.peer_physical_used(), 0);
        assert_eq!(other.peer_physical_used(), 2048);
        drop(other_lease);
        assert_eq!(global.reserved(), 0);
        let mut tx_pool = crate::buf::BlockPool::new(16);
        let mut tx = crate::buf::TxBuf::default();
        assert!(tx.push(&mut tx_pool, &mut budget, PeerId(1), &[7]));
        tx.consume(&mut tx_pool, 1);
        drop(tx);
        assert_eq!(peer.peer_physical_used(), 0, "parked TX blocks release peer ownership");
        assert!(budget.physical_used() > 0);
        assert!(global.cached_bytes() > 0);
        tx_pool.reclaim();
        assert_eq!(global.reserved(), 0);
    }
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::task::Wake;

    struct CountWake(AtomicUsize);

    impl Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn pressure_thresholds_do_not_wrap_for_large_explicit_budget() {
        let global = GlobalBudget::with_resource_limits(u64::MAX, 1, 1, u64::MAX);
        assert_eq!(global.low, ((u64::MAX as u128 * 3) / 8) as u64);
        assert_eq!(global.pressure, ((u64::MAX as u128 * 5) / 8) as u64);
        assert!(global.low < global.pressure && global.pressure < global.high);
    }

    #[test]
    fn connection_share_matches_both_limits_as_senders_join_and_leave() {
        let block = crate::buf::TX_BLOCK_CHARGE;
        let sizes = [0, 1, block - 1, block, block + 1, 2 * block, 3 * block - 1, 8 * block + 42, 17 * block, 1 << 26, u64::MAX / 2, u64::MAX];
        for port in sizes {
            for peer in sizes.into_iter().filter(|&n| n <= port) {
                let mut b = Budget::new(GlobalBudget::new(u64::MAX));
                b.set_limits(port, peer, 4096);
                let check = |b: &Budget| {
                    for id in [PeerId(0), PeerId(1), PeerId(2), PeerId(3), PeerId(99)] {
                        assert_eq!(b.connection_send_share(id), b.send_share(id), "port={port}, peer={peer}, id={id:?}, senders={}", b.senders());
                    }
                };
                check(&b);
                for n in 0..600 {
                    b.sender_add(PeerId(n % 4));
                    check(&b);
                }
                for n in (0..600).rev() {
                    b.sender_del(PeerId(n % 4));
                    check(&b);
                }
            }
        }
    }

    #[test]
    fn standalone_send_share_honors_the_public_peer_table() {
        let mut b = Budget::new(GlobalBudget::new(8 << 20));
        b.set_limits(8 << 20, 8 << 20, 128);
        b.peers.entry(PeerId(1)).or_default().senders = 127;
        assert_eq!(b.send_share(PeerId(1)), MIN_SEND_SHARE);
        assert!(b.send_share(PeerId(2)) > MIN_SEND_SHARE);
    }

    #[test]
    fn send_share_splits_whole_blocks_and_reserves_the_next_sender() {
        let global = GlobalBudget::new(8 << 20);
        let mut b = Budget::new(global);
        b.set_limits(819_200, 819_200, 128);
        let block = crate::buf::TX_BLOCK as u64;
        // The level holds 819_200 / 65_536 = 12 payload blocks (docs/design/0007 §2.2).
        assert_eq!(b.send_share(PeerId(1)), 11 * block, "no senders: (12 − 1)/1");
        b.sender_add(PeerId(1));
        assert_eq!(b.send_share(PeerId(1)), 5 * block, "one sender: (12 − 2)/2");
        b.sender_add(PeerId(1));
        b.sender_add(PeerId(2));
        assert_eq!(b.send_share(PeerId(1)), 2 * block, "three senders: (12 − 4)/4");
        // The peer level binds tighter than the port level.
        let mut tight = Budget::new(GlobalBudget::new(8 << 20));
        tight.set_limits(819_200, 409_600, 128);
        assert_eq!(tight.send_share(PeerId(1)), 5 * block, "peer holds 6 blocks: (6 − 1)/1");
        // Too many senders: the floor binds instead of the formula.
        for _ in 0..6 {
            b.sender_add(PeerId(1));
        }
        assert_eq!(b.send_share(PeerId(1)), MIN_SEND_SHARE);
        // A sender leaving wakes parked senders: their shares just grew.
        let wake = Arc::new(CountWake(AtomicUsize::new(0)));
        let id = b.global().new_waiter_id();
        let observed = b.global().release_epoch();
        b.global().register_waiter(id, observed, &Waker::from(wake.clone()));
        b.sender_del(PeerId(2));
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn scoped_admission_leases_outlive_budget_and_release_independently() {
        let global = GlobalBudget::new(8 << 20);
        let (active, rx) = {
            let mut budget = Budget::new(global.clone());
            let scope = budget.memory_scope(PeerId(1));
            let active = scope.try_allocate_level(1024, AllocationKind::ActiveState).unwrap();
            let rx = scope.try_allocate_level(8192, AllocationKind::RxProgress).unwrap();
            (active, rx)
        };
        assert_eq!(global.reserved(), 9216);
        drop(active);
        assert_eq!(global.reserved(), 8192);
        std::thread::spawn(move || drop(rx)).join().unwrap();
        assert_eq!(global.reserved(), 0);
    }

    #[test]
    fn logical_reservation_rejects_counter_overflow() {
        let global = GlobalBudget::new(u64::MAX);
        let mut budget = Budget::new(global);
        budget.set_limits(u64::MAX, u64::MAX, 1);
        let peer = PeerId(1);
        assert!(budget.try_reserve(peer, u64::MAX, false));
        assert!(!budget.try_reserve(peer, 1, false));
        assert_eq!(budget.used, u64::MAX);
        budget.release(peer, u64::MAX);
        assert_eq!(budget.used, 0);
    }

    #[test]
    fn connection_reservations_are_shared_and_released() {
        let global = GlobalBudget::with_connection_limits(1 << 20, 2, 3);
        let a = global.try_acquire_connection().unwrap();
        let b = Arc::clone(&global).try_acquire_connection().unwrap();
        assert!(global.try_acquire_connection().is_none());
        assert_eq!(global.connection_counts(), (2, 2));
        drop(a);
        let c = global.try_acquire_connection().unwrap();
        assert_eq!(global.connection_counts(), (2, 2));
        drop((b, c));
        assert_eq!(global.connection_counts(), (0, 0));

        let global = GlobalBudget::with_connection_limits(1 << 20, 3, 1);
        let mut a = global.try_acquire_connection().unwrap();
        assert!(global.try_acquire_connection().is_none());
        a.to_time_wait();
        assert_eq!(global.connection_counts(), (0, 1));
        assert!(global.try_acquire_connection().is_none());
        drop(a);
        assert_eq!(global.connection_counts(), (0, 0));

        let global = GlobalBudget::with_resource_limits(1 << 20, 3, 3, TIME_WAIT_SLOT_BYTES);
        let a = global.try_acquire_connection().unwrap();
        assert!(global.try_acquire_connection().is_none());
        assert_eq!(global.time_wait_bytes_reserved(), TIME_WAIT_SLOT_BYTES);
        drop(a);
        assert_eq!(global.time_wait_bytes_reserved(), 0);
    }

    #[test]
    fn time_wait_capacity_supports_two_thousand_per_second_for_a_minute() {
        let global = GlobalBudget::with_resource_limits(256 << 20, 16_384, 262_144, 128 << 20);
        let mut tombstones = Vec::with_capacity(120_000);
        for _ in 0..120_000 {
            let mut permit = global.try_acquire_connection().expect("120k TIME_WAIT capacity");
            permit.to_time_wait();
            tombstones.push(permit);
        }
        assert_eq!(global.connection_counts(), (0, 120_000));
        assert_eq!(global.time_wait_bytes_reserved(), 120_000 * TIME_WAIT_SLOT_BYTES);
        assert_eq!(global.reserved(), 120_000 * TIME_WAIT_SLOT_BYTES);
        drop(tombstones);
        assert_eq!(global.connection_counts(), (0, 0));
        assert_eq!(global.reserved(), 0);
    }

    #[test]
    fn physical_leases_enforce_each_share_and_release_on_last_owner() {
        let global = GlobalBudget::new(2048);
        let mut port_a = Budget::new(global.clone());
        let mut port_b = Budget::new(global.clone());
        port_a.set_limits(1024, 512, 4);
        port_b.set_limits(1024, 512, 4);
        let handle = port_a.memory_handle(PeerId(1));
        let first = handle.try_allocate(400).unwrap();
        assert!(handle.try_allocate(200).is_none());
        let second = port_a.try_allocate(PeerId(2), 400).unwrap();
        assert!(port_a.try_allocate(PeerId(3), 400).is_none());
        let third = port_b.try_allocate(PeerId(1), 400).unwrap();
        assert_eq!(global.reserved(), 1200);
        drop(first);
        assert_eq!(port_a.physical_used(), 400);
        assert!(handle.try_allocate(200).is_some());
        drop((second, third));
        assert_eq!(port_a.physical_used(), 0);
        assert_eq!(port_b.physical_used(), 0);
        assert_eq!(global.reserved(), 0);
    }

    #[test]
    fn temporary_and_retained_handles_preserve_quota_rollback_and_release_wakes() {
        for owned in [false, true] {
            for kind in [AllocationKind::RxChunk, AllocationKind::TxBlock] {
                for (level, (high, port, peer)) in [(Level::Global, (512, 512, 512)), (Level::Port, (1024, 512, 512)), (Level::Peer, (1024, 1024, 512))] {
                    let global = GlobalBudget::new(high);
                    let mut budget = Budget::new(global.clone());
                    budget.set_limits(port, peer, 4);
                    let memory = budget.memory_handle(PeerId(1));
                    let held = if owned { budget.try_allocate_kind(PeerId(1), 512, kind) } else { memory.try_allocate_kind(512, kind) }.unwrap();
                    let observed = global.release_epoch();
                    let rejected = if owned { budget.try_allocate_kind(PeerId(1), 1, kind) } else { memory.try_allocate_kind(1, kind) };
                    assert!(rejected.is_none());
                    assert_eq!(global.reserved(), 512);
                    assert_eq!(budget.physical_used(), 512);
                    assert_eq!(memory.peer.used.load(Ordering::Relaxed), 512);
                    assert_eq!(global.release_epoch(), observed, "an uncommitted reservation must not notify");
                    let mut failures = [0; 3];
                    failures[level as usize] = 1;
                    assert_eq!(budget.stats().failures_by_level(), failures);
                    assert_eq!(*budget.stats().failures().get_mut(kind), 1);

                    let wake = Arc::new(CountWake(AtomicUsize::new(0)));
                    let id = global.new_waiter_id();
                    global.register_physical_waiter(id, observed, &Waker::from(wake.clone()), &memory, 1, kind);
                    assert_eq!(wake.0.load(Ordering::Relaxed), 0);
                    drop(held);
                    assert_eq!(wake.0.load(Ordering::Relaxed), 1);
                    assert_eq!(global.reserved(), 0);
                    assert_eq!(budget.physical_used(), 0);
                    assert_eq!(memory.peer.used.load(Ordering::Relaxed), 0);
                    let drained = if kind.drains() { 512 } else { 0 };
                    for counter in [&global.drain, &memory.port.drain, &memory.peer.drain] {
                        assert_eq!(counter.load(Ordering::Relaxed), 0);
                    }
                    for counter in [&global.drained, &memory.port.drained, &memory.peer.drained] {
                        assert_eq!(counter.load(Ordering::Relaxed), drained);
                    }
                    global.remove_waiter(id);
                }
            }
        }
    }

    #[test]
    fn release_between_failed_reservation_and_waiter_registration_wakes() {
        let global = GlobalBudget::new(512);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(512, 512, 4);
        let handle = budget.memory_handle(PeerId(1));
        let lease = handle.try_allocate(512).unwrap();
        let observed = global.release_epoch();
        assert!(handle.try_allocate(1).is_none());
        drop(lease);
        let count = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let id = global.new_waiter_id();
        global.register_waiter(id, observed, &waker);
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        assert!(handle.try_allocate(1).is_some());
        global.remove_waiter(id);
        assert_eq!(global.reserved(), 0);
    }

    #[test]
    fn an_uncommitted_hierarchical_reservation_cannot_reject_another_allocator() {
        let global = GlobalBudget::new(512);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(512, 512, 4);
        let handle = budget.memory_handle(PeerId(1));
        let transaction = global.allocation_lock.lock().unwrap();
        assert!(global.try_reserve(512, Tier::Admit));

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx.send(handle.try_allocate(512).is_some()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(result_rx.recv_timeout(std::time::Duration::from_millis(30)).is_err());
        global.release_uncommitted(512);
        drop(transaction);
        assert!(result_rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap());
        worker.join().unwrap();
        assert_eq!(global.reserved(), 0);
    }

    #[test]
    fn physical_release_wakes_only_waiters_that_fit_peer_share() {
        let global = GlobalBudget::new(4096);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(4096, 512, 8);
        let peer_a = budget.memory_handle(PeerId(1));
        let peer_b = budget.memory_handle(PeerId(2));
        let held = peer_a.try_allocate(512).unwrap();
        let wakes: Vec<_> = (0..3).map(|_| Arc::new(CountWake(AtomicUsize::new(0)))).collect();
        let ids: Vec<_> = (0..3).map(|_| global.new_waiter_id()).collect();
        let observed = global.release_epoch();
        for (id, wake) in ids.iter().zip(&wakes) {
            global.register_physical_waiter(*id, observed, &Waker::from(wake.clone()), &peer_a, 256, AllocationKind::Other);
        }
        // A release by another peer must skip peer A while its share is full.
        let other = peer_b.try_allocate(256).unwrap();
        drop(other);
        assert_eq!(wakes.iter().map(|w| w.0.load(Ordering::Relaxed)).sum::<usize>(), 0);
        drop(held);
        assert_eq!(wakes.iter().map(|w| w.0.load(Ordering::Relaxed)).sum::<usize>(), 2);
        let first = peer_a.try_allocate(256).unwrap();
        let second = peer_a.try_allocate(256).unwrap();
        let other = peer_b.try_allocate(1).unwrap();
        drop(other);
        assert_eq!(wakes.iter().map(|w| w.0.load(Ordering::Relaxed)).sum::<usize>(), 2);
        drop(first);
        assert_eq!(wakes.iter().map(|w| w.0.load(Ordering::Relaxed)).sum::<usize>(), 3);
        drop(second);
        for id in ids {
            global.remove_waiter(id);
        }
    }

    #[test]
    fn physical_release_wakes_only_waiters_that_fit_global_share() {
        let global = GlobalBudget::new(1024);
        let mut port = Budget::new(global.clone());
        port.set_limits(1024, 1024, 4);
        let peers: Vec<_> = (1..=3).map(|id| port.memory_handle(PeerId(id))).collect();
        let mut other_port = Budget::new(global.clone());
        other_port.set_limits(1024, 1024, 1);
        let other = other_port.memory_handle(PeerId(4));
        let held_a = other.try_allocate(512).unwrap();
        let held_b = other.try_allocate(512).unwrap();
        let wakes: Vec<_> = (0..3).map(|_| Arc::new(CountWake(AtomicUsize::new(0)))).collect();
        let ids: Vec<_> = (0..3).map(|_| global.new_waiter_id()).collect();
        let observed = global.release_epoch();
        for ((id, wake), peer) in ids.iter().zip(&wakes).zip(&peers) {
            global.register_physical_waiter(*id, observed, &Waker::from(wake.clone()), peer, 256, AllocationKind::Other);
        }
        drop(held_a);
        assert_eq!(wakes.iter().map(|w| w.0.load(Ordering::Relaxed)).sum::<usize>(), 2);
        let first = peers[0].try_allocate(256).unwrap();
        let second = peers[1].try_allocate(256).unwrap();
        drop(held_b);
        assert_eq!(wakes.iter().map(|w| w.0.load(Ordering::Relaxed)).sum::<usize>(), 3);
        drop((first, second));
        for id in ids {
            global.remove_waiter(id);
        }
    }

    #[test]
    fn physical_release_wakes_only_waiters_that_fit_port_share() {
        let global = GlobalBudget::new(2048);
        let mut port = Budget::new(global.clone());
        port.set_limits(512, 512, 4);
        let held_peer = port.memory_handle(PeerId(0));
        let held = held_peer.try_allocate(512).unwrap();
        let peers: Vec<_> = (1..=3).map(|id| port.memory_handle(PeerId(id))).collect();
        let wakes: Vec<_> = (0..3).map(|_| Arc::new(CountWake(AtomicUsize::new(0)))).collect();
        let ids: Vec<_> = (0..3).map(|_| global.new_waiter_id()).collect();
        let observed = global.release_epoch();
        for ((id, wake), peer) in ids.iter().zip(&wakes).zip(&peers) {
            global.register_physical_waiter(*id, observed, &Waker::from(wake.clone()), peer, 256, AllocationKind::Other);
        }
        drop(held);
        assert_eq!(wakes.iter().map(|w| w.0.load(Ordering::Relaxed)).sum::<usize>(), 2);
        let first = peers[0].try_allocate(256).unwrap();
        let second = peers[1].try_allocate(256).unwrap();
        let mut other_port = Budget::new(global.clone());
        let unrelated = other_port.memory_handle(PeerId(4)).try_allocate(1).unwrap();
        drop(unrelated);
        assert_eq!(wakes.iter().map(|w| w.0.load(Ordering::Relaxed)).sum::<usize>(), 2);
        drop(first);
        assert_eq!(wakes.iter().map(|w| w.0.load(Ordering::Relaxed)).sum::<usize>(), 3);
        drop(second);
        for id in ids {
            global.remove_waiter(id);
        }
    }

    #[test]
    fn remembered_cached_peer_rechecks_quota_and_releases_only_once() {
        for peer in [PeerId(0), PeerId(u64::MAX)] {
            let global = GlobalBudget::new(8192);
            let mut budget = Budget::new(global.clone());
            budget.set_limits(8192, 1024, 2);
            let memory = budget.memory_handle(peer);
            let mut cached = memory.try_allocate_kind(512, AllocationKind::TxBlock).unwrap();
            assert!(cached.park_cached());
            assert_eq!(memory.peer_physical_used(), 0);
            assert_eq!((global.reserved(), global.cached_bytes()), (512, 512));

            let blocker = memory.try_allocate(1024).unwrap();
            assert!(!cached.assign(&mut budget, peer), "remembering a counter must not bypass its current quota");
            assert_eq!(memory.peer_physical_used(), 1024);
            assert_eq!(global.cached_bytes(), 512);
            let mut foreign = Budget::new(global.clone());
            assert!(!cached.assign(&mut foreign, peer), "the same peer id on another port is a different owner");
            drop(blocker);
            assert!(cached.assign(&mut budget, peer));
            assert_eq!(memory.peer_physical_used(), 512);
            assert_eq!(global.cached_bytes(), 0);
            assert!(cached.park_cached());
            assert_eq!(memory.peer_physical_used(), 0);
            drop(cached);
            assert_eq!((memory.peer_physical_used(), budget.physical_used(), global.reserved(), global.cached_bytes()), (0, 0, 0, 0));
            assert_eq!(memory.peer.drained.load(Ordering::Acquire), 1024);
        }
    }

    #[test]
    fn cached_peer_transfer_refusal_does_not_recharge_the_old_peer() {
        let global = GlobalBudget::new(8192);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(8192, 1024, 2);
        let old = budget.memory_handle(PeerId(0));
        let next = budget.memory_handle(PeerId(u64::MAX));
        let mut cached = old.try_allocate_kind(512, AllocationKind::TxBlock).unwrap();
        assert!(cached.park_cached());
        let blocker = next.try_allocate(1024).unwrap();
        assert!(!cached.assign(&mut budget, PeerId(u64::MAX)));
        assert_eq!((old.peer_physical_used(), next.peer_physical_used()), (0, 1024));
        drop(cached);
        assert_eq!((old.peer_physical_used(), next.peer_physical_used(), global.cached_bytes()), (0, 1024, 0));
        drop(blocker);
        assert_eq!(global.reserved(), 0);
    }

    #[test]
    fn cached_tx_block_wakes_one_peer_even_when_global_and_port_are_full() {
        let global = GlobalBudget::new(2048);
        let mut port = Budget::new(global.clone());
        port.set_limits(2048, 2048, 3);
        let original = port.memory_handle(PeerId(1));
        let replacement = port.memory_handle(PeerId(2));
        let other = port.memory_handle(PeerId(3));
        // The block was cached before anyone waited; the rest of the share is held.
        let mut cached = original.try_allocate(1024).unwrap();
        assert!(cached.park_cached());
        let held = other.try_allocate(1000).unwrap();
        let tiny = other.try_allocate(24).unwrap();
        let ordinary_wake = Arc::new(CountWake(AtomicUsize::new(0)));
        let cache_wake = Arc::new(CountWake(AtomicUsize::new(0)));
        let ordinary_id = global.new_waiter_id();
        let cache_id = global.new_waiter_id();
        let observed = global.release_epoch();
        global.register_physical_waiter(ordinary_id, observed, &Waker::from(ordinary_wake.clone()), &replacement, 1024, AllocationKind::Other);
        global.register_physical_waiter(cache_id, observed, &Waker::from(cache_wake.clone()), &replacement, 1024, AllocationKind::TxBlock);

        // A release too small for a fresh block still lets one TX waiter try the cache.
        drop(tiny);
        assert_eq!(ordinary_wake.0.load(Ordering::Relaxed), 0);
        assert_eq!(cache_wake.0.load(Ordering::Relaxed), 1);
        assert!(cached.assign(&mut port, PeerId(2)));
        global.remove_waiter(ordinary_id);
        global.remove_waiter(cache_id);
        drop((cached, held));
        assert_eq!(global.reserved(), 0);
    }

    /// A freed block is not cached while an allocator waits: parked, it would
    /// pin the share with no failure left to request its reclaim (#664).
    #[test]
    fn freed_block_is_released_instead_of_cached_while_allocators_wait() {
        let global = GlobalBudget::new(1024);
        let mut port = Budget::new(global.clone());
        port.set_limits(1024, 1024, 2);
        let original = port.memory_handle(PeerId(1));
        let replacement = port.memory_handle(PeerId(2));
        let mut block = original.try_allocate(1024).unwrap();
        let wake = Arc::new(CountWake(AtomicUsize::new(0)));
        let id = global.new_waiter_id();
        global.register_physical_waiter(id, global.release_epoch(), &Waker::from(wake.clone()), &replacement, 1024, AllocationKind::AdapterTx);
        assert!(!block.park_cached());
        assert_eq!(global.cached_bytes(), 0);
        drop(block);
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
        let lease = replacement.try_allocate_kind(1024, AllocationKind::AdapterTx).unwrap();
        global.remove_waiter(id);
        drop(lease);
        assert_eq!(global.reserved(), 0);
    }

    #[test]
    fn temporary_reply_lease_release_does_not_retry_while_global_still_full() {
        let global = GlobalBudget::new(2048);
        let mut port_a = Budget::new(global.clone());
        port_a.set_limits(2048, 2048, 1);
        let mut port_b = Budget::new(global.clone());
        port_b.set_limits(2048, 2048, 1);
        let peer_a = port_a.memory_handle(PeerId(1));
        let peer_b = port_b.memory_handle(PeerId(2));
        let held_b = peer_b.try_allocate(1024).unwrap();
        let observed = global.release_epoch();
        let base = peer_a.try_allocate(1024).unwrap();
        assert!(peer_a.try_allocate(512).is_none());
        drop(base);

        let wake = Arc::new(CountWake(AtomicUsize::new(0)));
        let id = global.new_waiter_id();
        global.register_physical_waiter(id, observed, &Waker::from(wake.clone()), &peer_a, 1536, AllocationKind::Other);
        assert_eq!(wake.0.load(Ordering::Relaxed), 0);
        drop(held_b);
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
        global.remove_waiter(id);
    }

    #[test]
    fn temporary_reply_lease_release_does_not_retry_while_port_still_full() {
        let global = GlobalBudget::new(4096);
        let mut port = Budget::new(global.clone());
        port.set_limits(2048, 2048, 1);
        let peer_a = port.memory_handle(PeerId(1));
        let peer_b = port.memory_handle(PeerId(2));
        let held_b = peer_b.try_allocate(1024).unwrap();
        let observed = global.release_epoch();
        let base = peer_a.try_allocate(1024).unwrap();
        assert!(peer_a.try_allocate(512).is_none());
        drop(base);

        let wake = Arc::new(CountWake(AtomicUsize::new(0)));
        let id = global.new_waiter_id();
        global.register_physical_waiter(id, observed, &Waker::from(wake.clone()), &peer_a, 1536, AllocationKind::Other);
        assert_eq!(wake.0.load(Ordering::Relaxed), 0);
        drop(held_b);
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
        global.remove_waiter(id);
    }

    #[test]
    fn reused_waiter_id_tracks_the_latest_peer() {
        let global = GlobalBudget::new(4096);
        let mut port = Budget::new(global.clone());
        port.set_limits(4096, 512, 2);
        let peer_a = port.memory_handle(PeerId(1));
        let peer_b = port.memory_handle(PeerId(2));
        let held_a = peer_a.try_allocate(512).unwrap();
        let held_b = peer_b.try_allocate(512).unwrap();
        let wake = Arc::new(CountWake(AtomicUsize::new(0)));
        let id = global.new_waiter_id();
        let observed = global.release_epoch();
        global.register_physical_waiter(id, observed, &Waker::from(wake.clone()), &peer_a, 256, AllocationKind::Other);
        global.register_physical_waiter(id, observed, &Waker::from(wake.clone()), &peer_b, 256, AllocationKind::Other);
        drop(held_b);
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
        drop(held_a);
        global.remove_waiter(id);
    }

    #[test]
    fn waiter_counters_track_parked_entries_for_lock_free_release() {
        let global = GlobalBudget::new(1024);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(1024, 512, 1);
        let peer = budget.memory_handle(PeerId(1));
        let held = peer.try_allocate(512).unwrap();
        let count = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(count.clone());
        let (physical, broadcast) = (global.new_waiter_id(), global.new_waiter_id());
        let observed = global.release_epoch();
        global.register_physical_waiter(physical, observed, &waker, &peer, 256, AllocationKind::Other);
        global.register_waiter(broadcast, observed, &waker);
        assert_eq!(global.physical_waiting.load(Ordering::SeqCst), 1);
        assert_eq!(global.waiting.load(Ordering::SeqCst), 1);
        // Removing an unrelated id keeps both entries parked.
        global.remove_waiter(global.new_waiter_id());
        assert_eq!(global.physical_waiting.load(Ordering::SeqCst), 1);
        drop(held);
        assert_eq!(count.0.load(Ordering::Relaxed), 2);
        assert_eq!(global.physical_waiting.load(Ordering::SeqCst), 0);
        assert_eq!(global.waiting.load(Ordering::SeqCst), 0);
        // A stale registration after the release wakes at once and is not kept.
        global.register_waiter(broadcast, observed, &waker);
        assert_eq!(count.0.load(Ordering::Relaxed), 3);
        assert_eq!(global.waiting.load(Ordering::SeqCst), 0);
        global.remove_waiter(physical);
        global.remove_waiter(broadcast);
    }

    #[test]
    fn physical_waiter_registration_after_release_does_not_miss_it() {
        let global = GlobalBudget::new(1024);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(1024, 512, 1);
        let peer = budget.memory_handle(PeerId(1));
        let held = peer.try_allocate(512).unwrap();
        let observed = global.release_epoch();
        drop(held);
        let count = Arc::new(CountWake(AtomicUsize::new(0)));
        let id = global.new_waiter_id();
        global.register_physical_waiter(id, observed, &Waker::from(count.clone()), &peer, 512, AllocationKind::Other);
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        global.remove_waiter(id);
    }

    #[test]
    fn physical_waiter_burst_releases_empty_queue_capacity() {
        let global = GlobalBudget::new(1 << 20);
        let mut budget = Budget::new(global.clone());
        let peer = budget.memory_handle(PeerId(1));
        let wake = Waker::from(Arc::new(CountWake(AtomicUsize::new(0))));
        let observed = global.release_epoch();
        let ids: Vec<_> = (0..1500).map(|_| global.new_waiter_id()).collect();
        for &id in &ids {
            global.register_physical_waiter(id, observed, &wake, &peer, 64, AllocationKind::Other);
        }
        assert!(global.physical_waiters.lock().unwrap().capacity() > 1024);
        for id in ids {
            global.remove_waiter(id);
        }
        assert_eq!(global.physical_waiters.lock().unwrap().capacity(), 0);
        assert_eq!(global.reserved(), 0);
    }

    #[test]
    fn canceled_logical_reservation_does_not_wake_physical_waiters() {
        let global = GlobalBudget::new(1024);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(1024, 512, 1);
        let peer = budget.memory_handle(PeerId(1));
        let count = Arc::new(CountWake(AtomicUsize::new(0)));
        let id = global.new_waiter_id();
        let observed = global.release_epoch();
        global.register_physical_waiter(id, observed, &Waker::from(count.clone()), &peer, 512, AllocationKind::Other);
        assert!(budget.try_reserve(PeerId(1), 256, false));
        budget.cancel_reserve(PeerId(1), 256);
        assert_eq!(global.release_epoch(), observed);
        assert_eq!(count.0.load(Ordering::Relaxed), 0);
        global.remove_waiter(id);
    }

    #[test]
    fn memory_controller_paths_respect_mount_root_and_namespace() {
        let membership = "0::/tenant/a\n3:cpu,memory:/legacy/b\n4:cpu:/ignored\n";
        assert_eq!(cgroup_memberships(membership), vec![("cgroup2", "/tenant/a".to_owned()), ("cgroup", "/legacy/b".to_owned())]);
        let mounts = "36 25 0:32 /tenant /sys/fs/cgroup rw - cgroup2 cgroup rw\n\
                      37 25 0:33 /legacy /sys/fs/cgroup/memory rw - cgroup cgroup rw,memory\n\
                      38 25 0:34 / /sys/fs/cgroup/cpu rw - cgroup cgroup rw,cpu\n";
        let v2 = memory_mounts(mounts, "cgroup2");
        let v1 = memory_mounts(mounts, "cgroup");
        assert_eq!(v2.len(), 1);
        assert_eq!(v1.len(), 1);
        assert_eq!(cgroup_mount_path(&v2[0].0, &v2[0].1, "/tenant/a").unwrap(), std::path::Path::new("/sys/fs/cgroup/a"));
        assert_eq!(cgroup_mount_path(&v2[0].0, &v2[0].1, "/a").unwrap(), std::path::Path::new("/sys/fs/cgroup/a"));
        assert_eq!(cgroup_mount_path(&v1[0].0, &v1[0].1, "/legacy/b").unwrap(), std::path::Path::new("/sys/fs/cgroup/memory/b"));
        assert_eq!(cgroup_mount_path(&v2[0].0, &v2[0].1, "/").unwrap(), std::path::Path::new("/sys/fs/cgroup"));
        assert!(cgroup_mount_path(&v2[0].0, &v2[0].1, "/tenant/../escape").is_none());
    }

    #[test]
    fn nested_cgroup_uses_smallest_parent_or_child_limit() {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("zfstack-cgroup-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(root.join("child")).unwrap();
        std::fs::write(root.join("memory.max"), "500\n").unwrap();
        std::fs::write(root.join("child/memory.max"), "300\n").unwrap();
        let mounts = format!("36 25 0:32 /tenant {} rw - cgroup2 cgroup rw\n", root.display());
        assert_eq!(memory_limit_from_mounts("0::/tenant/child\n", &mounts), Some(300));
        std::fs::write(root.join("child/memory.max"), "max\n").unwrap();
        assert_eq!(memory_limit_from_mounts("0::/tenant/child\n", &mounts), Some(500));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// docs/design/0005 §2: at each of global, port and peer, an admission
    /// allocation stops at `limit - H_3`; a TX block may use up to `H_2`,
    /// a send record up to `H_1`, and only egress reaches the limit.
    #[test]
    fn progress_tiers_keep_headroom_at_every_level() {
        const L: u64 = 512 << 10;
        for (level, (high, port, peer)) in [(Level::Global, (L, L, L)), (Level::Port, (2 * L, L, L)), (Level::Peer, (2 * L, 2 * L, L))] {
            let global = GlobalBudget::new(high);
            global.ensure_egress_reserve(8192);
            let mut budget = Budget::new(global.clone());
            budget.set_limits(port, peer, 4);
            assert!(budget.progress_reserve_active());
            let h1 = global.headroom(L, Tier::Drain);
            let h2 = global.headroom(L, Tier::Block);
            let h3 = global.headroom(L, Tier::Admit);
            let h4 = global.headroom(L, Tier::Bulk);
            assert_eq!(h1, 8192);
            assert_eq!(h2, h1 + META_RESERVE);
            assert_eq!(h3, h2 + crate::buf::TX_FIRST_WRITE_CHARGE);
            assert_eq!(h4, h3 + DEFAULT_ADMIT_RESERVE);
            let memory = budget.memory_handle(PeerId(1));
            let bulk = memory.try_allocate_kind(L - h4, AllocationKind::AdapterTx).unwrap();
            assert!(memory.try_allocate_kind(1, AllocationKind::RxChunk).is_none(), "{level:?}");
            let admitted = memory.try_allocate_kind(h4 - h3, AllocationKind::StreamState).unwrap();
            assert!(memory.try_allocate_kind(1, AllocationKind::ActiveState).is_none(), "{level:?}");
            assert_eq!(budget.stats().failures_by_level()[level as usize], 2, "{level:?}");
            let block = memory.try_allocate_kind(h3 - h2, AllocationKind::TxBlock).unwrap();
            assert!(memory.try_allocate_kind(1, AllocationKind::TxBlock).is_none(), "{level:?}");
            let record = memory.try_allocate_kind(h2 - h1, AllocationKind::SendRecord).unwrap();
            assert!(memory.try_allocate_kind(1, AllocationKind::AdapterRx).is_none(), "{level:?}");
            let egress = memory.try_allocate_kind(h1, AllocationKind::Egress).unwrap();
            assert!(memory.try_allocate_kind(1, AllocationKind::Egress).is_none(), "{level:?}");
            assert_eq!(budget.stats().failures_by_level()[level as usize], 5, "{level:?}");
            let failures = budget.stats().failures();
            assert_eq!((failures.rx_chunk, failures.active_state, failures.tx_block, failures.adapter_rx, failures.egress), (1, 1, 1, 1, 1));
            drop((bulk, admitted, block, record, egress));
            assert_eq!(global.reserved(), 0);
        }
    }

    #[test]
    fn admission_debt_holds_back_tx_blocks_and_bulk_at_every_level() {
        const L: u64 = 512 << 10;
        for (level, (high, port, peer)) in [(Level::Global, (L, L, L)), (Level::Port, (2 * L, L, L)), (Level::Peer, (2 * L, 2 * L, L))] {
            let global = GlobalBudget::new(high);
            global.ensure_egress_reserve(8192);
            let mut budget = Budget::new(global.clone());
            budget.set_limits(port, peer, 4);
            let (h3, h4) = (global.headroom(L, Tier::Admit), global.headroom(L, Tier::Bulk));
            let block = crate::buf::TX_BLOCK_CHARGE;
            let memory = budget.memory_handle(PeerId(1));
            // TX blocks up to the admission line: one more block would still
            // fit without a debt, since blocks may use one block beyond it.
            let blocks = memory.try_allocate_kind(L - h3 - 1024, AllocationKind::TxBlock).unwrap();
            let debt = budget.admit_debt(PeerId(1), level, 4096);
            assert_eq!(budget.admission_debt()[level as usize], 4096, "{level:?}");
            assert!(memory.try_allocate_kind(block, AllocationKind::TxBlock).is_none(), "{level:?}");
            // Admission itself, and the drain tiers, are not held back.
            let admitted = memory.try_allocate_kind(512, AllocationKind::ActiveState).unwrap();
            let record = memory.try_allocate_kind(512, AllocationKind::SendRecord).unwrap();
            drop(debt);
            assert_eq!(budget.admission_debt(), [0; 3]);
            let refill = memory.try_allocate_kind(block - 2048, AllocationKind::TxBlock).unwrap();
            drop((blocks, admitted, record, refill));
            assert_eq!(global.reserved(), 0);

            // Bulk leaves the owed room too.
            let bulk = memory.try_allocate_kind(L - h4 - 8192, AllocationKind::AdapterTx).unwrap();
            let debt = budget.admit_debt(PeerId(1), level, 4096);
            assert!(memory.try_allocate_kind(6144, AllocationKind::RxChunk).is_none(), "{level:?}");
            drop(debt);
            let more = memory.try_allocate_kind(6144, AllocationKind::RxChunk).unwrap();
            drop((bulk, more));
            assert_eq!(global.reserved(), 0);
        }
    }

    #[test]
    fn admission_debt_never_holds_back_a_level_without_tx_blocks_or_records() {
        // With nothing an ACK would release, holding TX blocks back could
        // stall every connection (docs/design/0006 §3).
        const L: u64 = 512 << 10;
        let global = GlobalBudget::new(2 * L);
        global.ensure_egress_reserve(8192);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(L, L, 4);
        let h3 = global.headroom(L, Tier::Admit);
        let memory = budget.memory_handle(PeerId(1));
        let states = memory.try_allocate_kind(L - h3 - 1024, AllocationKind::StreamState).unwrap();
        let _debt = budget.admit_debt(PeerId(1), Level::Port, 4096);
        let block = memory.try_allocate_kind(crate::buf::TX_BLOCK_CHARGE, AllocationKind::TxBlock).expect("first TX block is not held back");
        drop((block, states));
    }

    #[test]
    fn admission_debt_is_capped_and_its_repayment_wakes_waiters() {
        const L: u64 = 512 << 10;
        let global = GlobalBudget::new(2 * L);
        global.ensure_egress_reserve(8192);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(L, L, 4);
        let h3 = global.headroom(L, Tier::Admit);
        let memory = budget.memory_handle(PeerId(1));
        let blocks = memory.try_allocate_kind(L - h3 - 1024, AllocationKind::TxBlock).unwrap();
        let first = budget.admit_debt(PeerId(1), Level::Port, DEFAULT_ADMIT_RESERVE - 100);
        let second = budget.admit_debt(PeerId(1), Level::Port, 4096);
        assert_eq!(budget.admission_debt()[1], DEFAULT_ADMIT_RESERVE, "debt stops at the admission reserve");
        let woken = Arc::new(CountWake(AtomicUsize::new(0)));
        let id = global.new_waiter_id();
        assert!(memory.try_allocate_kind(crate::buf::TX_BLOCK_CHARGE, AllocationKind::TxBlock).is_none());
        global.register_physical_waiter(id, global.release_epoch(), &Waker::from(woken.clone()), &memory, crate::buf::TX_BLOCK_CHARGE, AllocationKind::TxBlock);
        drop(second);
        assert_eq!(woken.0.load(Ordering::Relaxed), 0, "still owed");
        drop(first);
        assert_eq!(woken.0.load(Ordering::Relaxed), 1, "repaid debt wakes the held-back block");
        global.remove_waiter(id);
        drop(blocks);
    }

    #[test]
    fn small_levels_run_without_progress_reserves() {
        let global = GlobalBudget::new(64 << 10);
        assert!(!global.progress_reserve_active(64 << 10));
        assert_eq!(global.headroom(64 << 10, Tier::Admit), 0);
        let mut budget = Budget::new(global.clone());
        assert!(!budget.progress_reserve_active());
        let lease = budget.memory_handle(PeerId(1)).try_allocate(16 << 10).unwrap();
        drop(lease);
    }

    #[test]
    fn rx_progress_small_shares_keep_drain_headroom_when_admission_burst_is_clamped() {
        let global = GlobalBudget::new(8 << 20);
        let limit = 204_800;
        let state = 10_240;
        let rx = crate::buf::RX_PROGRESS_MIN_CHARGE;
        global.ensure_rx_admit_reserve(state, rx);
        let admission = state + rx;
        assert!(global.progress_reserve_active(limit));
        let bulk = global.headroom(limit, Tier::Bulk);
        let state_headroom = global.headroom(limit, Tier::Admit);
        assert_eq!(bulk, limit / 2);
        assert!(bulk - state_headroom >= admission);
        for (high, port, peer) in [(limit, limit, limit), (2 * limit, limit, limit), (2 * limit, 2 * limit, limit)] {
            let global = GlobalBudget::new(high);
            global.ensure_rx_admit_reserve(state, rx);
            let mut budget = Budget::new(global.clone());
            budget.set_limits(port, peer, 16);
            assert!(budget.progress_reserve_active());
            let memory = budget.memory_handle(PeerId(1));
            let held = memory.try_allocate_kind(limit - global.headroom(limit, Tier::Bulk), AllocationKind::AdapterTx).unwrap();
            let state = memory.try_allocate_kind(admission, AllocationKind::RxProgress).unwrap();
            let block = memory.try_allocate_kind(crate::buf::TX_FIRST_WRITE_CHARGE, AllocationKind::TxBlock).unwrap();
            assert!(global.reserved() <= high && budget.physical_used() <= port);
            drop((held, state, block));
            assert_eq!(global.reserved(), 0);
            let debt = budget.admit_debt(PeerId(1), Level::Peer, u64::MAX);
            assert_eq!(budget.admission_debt()[2], global.headroom(limit, Tier::Bulk) - global.headroom(limit, Tier::Admit));
            drop(debt);
            assert_eq!(budget.admission_debt(), [0; 3]);
        }
    }

    #[test]
    fn physical_waiter_fit_respects_its_tier() {
        let global = GlobalBudget::new(1 << 20);
        global.ensure_egress_reserve(8192);
        let h3 = global.headroom(1 << 20, Tier::Admit);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(1 << 20, 1 << 20, 4);
        let memory = budget.memory_handle(PeerId(1));
        let held = memory.try_allocate_kind((1 << 20) - h3, AllocationKind::StreamState).unwrap();
        let small = memory.try_allocate_kind(1024, AllocationKind::Egress).unwrap();
        let admit = Arc::new(CountWake(AtomicUsize::new(0)));
        let block = Arc::new(CountWake(AtomicUsize::new(0)));
        let (admit_id, block_id) = (global.new_waiter_id(), global.new_waiter_id());
        let observed = global.release_epoch();
        global.register_physical_waiter(admit_id, observed, &Waker::from(admit.clone()), &memory, 1024, AllocationKind::StreamState);
        global.register_physical_waiter(block_id, observed, &Waker::from(block.clone()), &memory, 1024, AllocationKind::TxBlock);
        drop(small);
        assert_eq!(admit.0.load(Ordering::Relaxed), 0, "admission may not enter the progress headroom");
        assert_eq!(block.0.load(Ordering::Relaxed), 1);
        global.remove_waiter(admit_id);
        global.remove_waiter(block_id);
        drop(held);
    }

    #[test]
    fn issue65_peer_cache_slot_collisions_keep_distinct_counters_and_spares() {
        let global = GlobalBudget::new(8 << 20);
        let mut budget = Budget::new(global.clone());
        budget.set_limits(8 << 20, 64 << 10, 8);
        let peers = [PeerId(0), PeerId(8), PeerId(16), PeerId(u64::MAX), PeerId(u64::MAX - 8)];
        let handles: Vec<_> = peers.iter().map(|&peer| budget.memory_handle(peer)).collect();
        let mut leases = Vec::new();
        for (i, &peer) in peers.iter().enumerate() {
            let bytes = ((i + 1) * 1024) as u64;
            leases.push(budget.try_allocate_kind(peer, bytes, AllocationKind::TxBlock).unwrap());
        }
        for (i, handle) in handles.iter().enumerate() {
            assert_eq!(handle.peer_physical_used(), ((i + 1) * 1024) as u64);
        }
        // Exhaust and return spare Arcs across colliding slots.
        for &peer in &peers {
            let a = budget.take_peer_arc(peer);
            let b = budget.take_peer_arc(peer);
            let c = budget.take_peer_arc(peer);
            assert_eq!((a.peer_id, b.peer_id, c.peer_id), (peer, peer, peer));
            budget.put_peer_arc(a);
            budget.put_peer_arc(b);
            budget.put_peer_arc(c);
        }
        drop(leases);
        for handle in &handles {
            assert_eq!(handle.peer_physical_used(), 0);
        }
        assert_eq!(budget.physical_used(), 0);
        assert_eq!(global.reserved(), 0);
    }

    #[test]
    fn issue65_recycled_lease_releases_immediately_and_survives_refusal() {
        let global = GlobalBudget::new(512 << 10);
        let mut budget = Budget::new(global.clone());
        let peer_limit = 128 << 10;
        budget.set_limits(256 << 10, peer_limit, 8);
        let mut port_handle = budget.port_memory_handle();
        let h1 = budget.memory_handle(PeerId(1));
        let h9 = budget.memory_handle(PeerId(9));

        let lease1 = port_handle.try_allocate_tx_block(&mut budget, PeerId(1), 2048).unwrap();
        assert_eq!((global.reserved(), budget.physical_used(), h1.peer_physical_used()), (2048, 2048, 2048));
        port_handle.recycle_lease(lease1);
        assert_eq!((global.reserved(), budget.physical_used(), h1.peer_physical_used()), (0, 0, 0), "recycled shell must release all counters immediately");

        let ceiling = peer_limit - global.headroom(peer_limit, Tier::Block);
        let blocker = budget.try_allocate_kind(PeerId(9), ceiling - 1024, AllocationKind::TxIndex).unwrap();
        assert!(port_handle.try_allocate_tx_block(&mut budget, PeerId(9), 2048).is_none());
        assert_eq!(budget.stats().failures().tx_block, 1);
        assert_eq!(budget.stats().failures_by_level()[Level::Peer as usize], 1);
        assert_eq!(h9.peer_physical_used(), ceiling - 1024);
        drop(blocker);

        let lease2 = port_handle.try_allocate_tx_block(&mut budget, PeerId(9), 4096).unwrap();
        assert_eq!((global.reserved(), budget.physical_used(), h9.peer_physical_used()), (4096, 4096, 4096));
        port_handle.recycle_lease(lease2);
        drop(port_handle);
        assert_eq!((global.reserved(), budget.physical_used(), h1.peer_physical_used(), h9.peer_physical_used()), (0, 0, 0, 0));
    }
}
