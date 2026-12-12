//! Real std synchronization tests; the separate qa-models crate describes the
//! much narrower model-only evidence. No synchronization type is changed here.
use super::*;

#[test]
fn lone_physical_waiter_needs_peer_room_and_wakes_after_unlock() {
    struct Probe {
        global: Weak<GlobalBudget>,
        calls: AtomicUsize,
    }
    impl Wake for Probe {
        fn wake(self: Arc<Self>) {
            let global = self.global.upgrade().unwrap();
            let _allocation = global.allocation_lock.try_lock().unwrap();
            assert!(global.physical_waiters.try_lock().unwrap().is_empty());
            assert_eq!(global.physical_waiting.load(Ordering::SeqCst), 0);
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    let global = GlobalBudget::new(4096);
    let mut port = Budget::new(global.clone());
    port.set_limits(4096, 512, 8);
    let peer = port.memory_handle(PeerId(1));
    let other = port.memory_handle(PeerId(2));
    let held = peer.try_allocate(512).unwrap();
    let probe = Arc::new(Probe { global: Arc::downgrade(&global), calls: AtomicUsize::new(0) });
    let waker = Waker::from(probe.clone());
    global.register_physical_waiter(global.new_waiter_id(), global.release_epoch(), &waker, &peer, 512, AllocationKind::Other);
    drop(other.try_allocate(512).unwrap());
    assert_eq!(probe.calls.load(Ordering::Relaxed), 0);
    assert_eq!(global.physical_waiting.load(Ordering::SeqCst), 1);
    drop(held);
    drop(peer.try_allocate(512).unwrap());
    assert_eq!(probe.calls.load(Ordering::Relaxed), 1);
}

#[test]
fn physical_waiters_keep_order_when_the_last_fits_but_a_peer_is_full() {
    struct Record(usize, Arc<Mutex<Vec<usize>>>);
    impl Wake for Record {
        fn wake(self: Arc<Self>) {
            self.1.lock().unwrap().push(self.0);
        }
    }

    let global = GlobalBudget::new(2048);
    let mut port = Budget::new(global.clone());
    port.set_limits(1024, 512, 8);
    let a = port.memory_handle(PeerId(1));
    let b = port.memory_handle(PeerId(2));
    let mut other = Budget::new(global.clone());
    other.set_limits(2048, 2048, 8);
    let busy = other.memory_handle(PeerId(1));
    let first = busy.try_allocate(1024).unwrap();
    let second = busy.try_allocate(1024).unwrap();
    let order = Arc::new(Mutex::new(Vec::new()));
    let epoch = global.release_epoch();
    for (i, peer) in [&a, &a, &a, &b].into_iter().enumerate() {
        let waker = Waker::from(Arc::new(Record(i, order.clone())));
        global.register_physical_waiter(global.new_waiter_id(), epoch, &waker, peer, 256, AllocationKind::Other);
    }
    drop(first);
    assert_eq!(*order.lock().unwrap(), [0, 1, 3]);
    assert_eq!(global.physical_waiting.load(Ordering::SeqCst), 1);
    drop(second);
    assert_eq!(*order.lock().unwrap(), [0, 1, 3, 2]);
    assert_eq!(global.physical_waiting.load(Ordering::SeqCst), 0);
}

#[test]
fn lone_physical_waiter_discards_expired_port() {
    let global = GlobalBudget::new(4096);
    let counter = Arc::new(CountWake(AtomicUsize::new(0)));
    let waker = Waker::from(counter.clone());
    let mut other = Budget::new(global.clone());
    let held = other.memory_handle(PeerId(1)).try_allocate(512).unwrap();
    {
        let mut port = Budget::new(global.clone());
        let peer = port.memory_handle(PeerId(1));
        global.register_physical_waiter(global.new_waiter_id(), global.release_epoch(), &waker, &peer, 4096, AllocationKind::Other);
    }
    drop(held);
    assert_eq!(counter.0.load(Ordering::Relaxed), 0);
    assert_eq!(global.physical_waiting.load(Ordering::SeqCst), 0);
    assert_eq!(Arc::strong_count(&counter), 2);
}

#[test]
fn c13_waiter_burst_one_zero_burst_ledger_and_capacity() {
    const BURST: usize = 2048;
    let global = GlobalBudget::new(512);
    let mut budget = Budget::new(global.clone());
    budget.set_limits(512, 512, 8);
    let memory = budget.memory_handle(PeerId(1));
    for round in 0..3 {
        let held = memory.try_allocate(512).unwrap();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());
        let observed = global.release_epoch();
        let mut ids = Vec::new();
        for _ in 0..BURST {
            let physical = global.new_waiter_id();
            let logical = global.new_waiter_id();
            global.register_physical_waiter(physical, observed, &waker, &memory, 512, AllocationKind::Other);
            global.register_waiter(logical, observed, &waker);
            ids.push((physical, logical));
        }
        assert_eq!(global.physical_waiting.load(Ordering::SeqCst), BURST);
        assert_eq!(global.waiting.load(Ordering::Acquire), BURST);
        let peak_physical = global.physical_waiters.lock().unwrap().capacity();
        let peak_logical = global.waiters.lock().unwrap().capacity();
        for &(physical, logical) in &ids[..BURST - 1] {
            global.remove_waiter(physical);
            global.remove_waiter(logical);
        }
        assert_eq!(global.reserved(), 512);
        assert_eq!(global.physical_waiting.load(Ordering::SeqCst), 1);
        assert_eq!(global.waiting.load(Ordering::Acquire), 1);
        let sparse_physical = global.physical_waiters.lock().unwrap().capacity();
        let sparse_logical = global.waiters.lock().unwrap().capacity();
        // Remaining capacity is an observation, not a fabricated requirement
        // that the production implementation shrink while one waiter remains.
        eprintln!("C13 round={round} peak_waiters={BURST} sparse_waiters=1 physical_capacity={peak_physical}/{sparse_physical} logical_capacity={peak_logical}/{sparse_logical}");
        assert_eq!(counter.0.load(Ordering::Relaxed), 0);
        drop(held); // the only release; exactly the two remaining waiters run
        assert_eq!(counter.0.load(Ordering::Relaxed), 2);
        assert_eq!(global.physical_waiting.load(Ordering::SeqCst), 0);
        assert_eq!(global.waiting.load(Ordering::Acquire), 0);
        assert_eq!(global.physical_waiters.lock().unwrap().capacity(), 0);
        assert_eq!(global.waiters.lock().unwrap().capacity(), 0);
        assert_eq!(global.reserved(), 0);
        assert_eq!(memory.peer_physical_used(), 0);
        assert_eq!(Arc::strong_count(&counter), 2, "canceled entries must release waker owners");
    }
}

fn concurrent_budget(workers: usize) {
    const ROUNDS: usize = 64;
    let global = GlobalBudget::new(workers as u64 * 512);
    let barrier = Arc::new(std::sync::Barrier::new(workers));
    let (tx, rx) = std::sync::mpsc::channel();
    let mut threads = Vec::new();
    for _ in 0..workers {
        let global = global.clone();
        let barrier = barrier.clone();
        let tx = tx.clone();
        threads.push(std::thread::spawn(move || {
            let mut budget = Budget::new(global.clone());
            budget.set_limits(512, 256, 8);
            // Same IDs across independent shards must not alias port/peer state.
            let a = budget.memory_handle(PeerId(7));
            let b = budget.memory_handle(PeerId(8));
            for _ in 0..ROUNDS {
                let first = a.try_allocate(256).unwrap();
                let second = b.try_allocate(256).unwrap();
                assert!(global.reserved() <= global.high());
                barrier.wait();
                assert_eq!(global.reserved(), global.high());
                assert_eq!(budget.physical_used(), 512);
                // Repeated failed hierarchical reservations must roll back;
                // no phantom release/credit may become visible to a neighbor.
                let epoch = global.release_epoch();
                assert!(a.try_allocate(1).is_none());
                assert!(b.try_allocate(257).is_none());
                assert_eq!(global.release_epoch(), epoch);
                barrier.wait();
                drop(first);
                barrier.wait();
                assert_eq!(global.reserved(), workers as u64 * 256);
                assert_eq!(a.peer_physical_used(), 0);
                assert_eq!(b.peer_physical_used(), 256);
                barrier.wait();
                let replacement = a.try_allocate(256).unwrap();
                barrier.wait();
                assert_eq!(global.reserved(), global.high());
                barrier.wait();
                drop((replacement, second));
                barrier.wait();
                assert_eq!(global.reserved(), 0);
                barrier.wait();
            }
            tx.send(()).unwrap();
        }));
    }
    drop(tx);
    for _ in 0..workers {
        rx.recv_timeout(std::time::Duration::from_secs(10)).expect("native reserve/release watchdog expired");
    }
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(global.reserved(), 0);
    assert_eq!(global.connection_counts(), (0, 0));
}

#[test]
fn a1_shared_global_two_threads_reserve_rollback_release() {
    concurrent_budget(2);
}
#[test]
fn a1_shared_global_four_threads_reserve_rollback_release() {
    concurrent_budget(4);
}
