//! A queue of futures waiting on one executor, in the order they started
//! to wait.
//!
//! A waiting future owns a [`WaitNode`] and parks it in a [`WaitQueue`]. The
//! queue links the nodes themselves, so parking allocates nothing, and a
//! future that gives up leaves in constant time.
//!
//! The queue never calls a waker and never drops one. Waking a waiter
//! unlinks it, marks it woken and hands its waker out, and parking hands out
//! the waker it displaced. The caller calls or drops them once it no longer
//! borrows the state the queue lives in: a waker may run its future at once,
//! and dropping one may run any code at all.

use core::{
    cell::Cell,
    fmt,
    marker::{PhantomData, PhantomPinned},
    pin::Pin,
    task::Waker,
};
use intrusive_collections::{intrusive_adapter, LinkedList, LinkedListLink, UnsafeRef};
use smallvec::SmallVec;

/// The wakers of the waiters one operation woke.
pub type Wakers = SmallVec<[Waker; 4]>;

/// Aborts the process without requiring `std::process::abort` by triggering a
/// double panic while unwinding.
#[cfg(not(feature = "std"))]
fn abort_no_std() -> ! {
    struct Bomb;
    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("WaitNode dropped while still linked in a WaitQueue");
        }
    }
    let _bomb = Bomb;
    panic!("WaitNode dropped while still linked in a WaitQueue");
}

/// Wakes every waker produced by `next`, in order, once the caller no longer
/// borrows the state its queue lives in.
///
/// With the `std` feature enabled, a waker that panics does not stop the rest:
/// the remaining wakers are still woken before the first panic is resumed, so
/// no waiter already taken out of the queue is stranded. Any secondary panic
/// payload is dropped inside `catch_unwind` so a panicking payload destructor
/// cannot abort dispatch or replace the first panic. While already unwinding,
/// the remaining wakers are still woken and any waker panic is suppressed
/// rather than triggering a double-panic abort.
///
/// Without the `std` feature (bare-metal `panic = "abort"` environments), each
/// waker is invoked directly in order.
#[cfg(feature = "std")]
pub fn wake_each(mut next: impl FnMut() -> Option<Waker>) {
    use std::panic::{self, AssertUnwindSafe};

    let unwinding = std::thread::panicking();
    let mut panicked = None;
    while let Some(waker) = next() {
        if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| waker.wake())) {
            if !unwinding && panicked.is_none() {
                panicked = Some(payload);
            } else {
                let _ = panic::catch_unwind(AssertUnwindSafe(move || drop(payload)));
            }
        }
    }
    if let Some(payload) = panicked {
        panic::resume_unwind(payload);
    }
}

/// Wakes every waker produced by `next`, in order, once the caller no longer
/// borrows the state its queue lives in.
///
/// On `panic = "abort"` targets (typical bare-metal builds), each waker is
/// invoked directly in order. On `panic = "unwind"` builds without `std`, a
/// drop guard drains and wakes every remaining waker if a waker panics so no
/// already-dequeued waiter is stranded (if a second waker also panics while
/// already unwinding, Rust performs a standard double-panic abort).
#[cfg(not(feature = "std"))]
pub fn wake_each(next: impl FnMut() -> Option<Waker>) {
    #[cfg(panic = "unwind")]
    {
        struct DrainOnUnwind<F: FnMut() -> Option<Waker>> {
            next: F,
            armed: bool,
        }

        impl<F: FnMut() -> Option<Waker>> Drop for DrainOnUnwind<F> {
            fn drop(&mut self) {
                if self.armed {
                    while let Some(waker) = (self.next)() {
                        waker.wake();
                    }
                }
            }
        }

        let mut guard = DrainOnUnwind { next, armed: false };
        while let Some(waker) = (guard.next)() {
            guard.armed = true;
            waker.wake();
            guard.armed = false;
        }
    }

    #[cfg(not(panic = "unwind"))]
    {
        let mut next = next;
        while let Some(waker) = next() {
            waker.wake();
        }
    }
}

/// Wakes every waker in `wakers`, in order, once the caller no longer
/// borrows the state its queue lives in.
///
/// See [`wake_each`] for how panicking wakers and unwinding are handled.
#[inline]
pub fn wake_all(wakers: Wakers) {
    if wakers.is_empty() {
        return;
    }
    wake_all_non_empty(wakers);
}

#[inline(never)]
fn wake_all_non_empty(wakers: Wakers) {
    let mut iter = wakers.into_iter();
    wake_each(|| iter.next());
}

/// What to do with the waiter at hand, see [`WaitQueue::wake_while`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// Wake it and look at the next.
    Wake,
    /// Leave it waiting and look at the next.
    Skip,
    /// Leave it waiting and look no further.
    Stop,
}

/// One future's place in a [`WaitQueue`], with what the queue's owner needs
/// to know about the waiter in `T`.
///
/// A node stays on the thread of its queue, which writes to it while it is
/// parked, so it is not `Send` whatever `T` is.
pub struct WaitNode<T = ()> {
    link: LinkedListLink,
    waker: Cell<Option<Waker>>,
    woken: Cell<bool>,
    tag: T,
    _pin: PhantomPinned,
    _not_send: PhantomData<*const ()>,
}

intrusive_adapter!(NodeAdapter<T> = UnsafeRef<WaitNode<T>>: WaitNode<T> { link => LinkedListLink });

impl<T> WaitNode<T> {
    /// Creates an unlinked wait node carrying `tag`.
    pub fn new(tag: T) -> Self {
        WaitNode {
            link: LinkedListLink::new(),
            waker: Cell::new(None),
            woken: Cell::new(false),
            tag,
            _pin: PhantomPinned,
            _not_send: PhantomData,
        }
    }

    /// Returns a reference to the waiter's metadata tag.
    pub fn tag(&self) -> &T {
        &self.tag
    }

    /// Whether the node is in a queue, waiting to be woken.
    pub fn is_parked(&self) -> bool {
        self.link.is_linked()
    }

    /// Whether the node was woken and has not said so yet.
    pub fn is_woken(&self) -> bool {
        self.woken.get()
    }

    /// Whether this node already holds a waker equivalent to `waker` (via
    /// [`Waker::will_wake`]).
    ///
    /// Checking `node.is_parked() && node.will_wake(waker)` lets callers skip
    /// cloning `waker` on spurious re-polls without invoking any user waker
    /// callbacks while holding a `RefCell` borrow.
    #[inline]
    pub fn will_wake(&self, waker: &Waker) -> bool {
        let old = self.waker.take();
        let same = matches!(&old, Some(old) if old.will_wake(waker));
        self.waker.set(old);
        same
    }

    /// Takes `waker` in place of the one a waiting node holds, unless that
    /// one wakes the same task already. The node holds a waker throughout:
    /// the old one goes only once the new one is cloned, so a clone that
    /// panics leaves the node as it was.
    #[inline(never)]
    fn keep_waiting(&self, waker: &Waker) -> Option<Waker> {
        if self.will_wake(waker) {
            return None;
        }
        let waker = waker.clone();
        self.waker.replace(Some(waker))
    }

    /// Gives up the waker a node still holds after it left a queue unwoken.
    /// A node that will wait again does this first, once the state its
    /// queue lives in is no longer borrowed.
    pub fn take_waker(&self) -> Option<Waker> {
        debug_assert!(!self.is_parked(), "a parked node needs its waker");
        self.waker.take()
    }

    fn holds_no_waker(&self) -> bool {
        let waker = self.waker.take();
        let none = waker.is_none();
        self.waker.set(waker);
        none
    }

    /// Whether the node was woken since this was last asked.
    pub fn take_woken(&self) -> bool {
        self.woken.replace(false)
    }
}

impl<T> Drop for WaitNode<T> {
    /// A queue points at the nodes parked in it, so a node must leave its
    /// queue before it goes. One that has not would leave the queue pointing
    /// at freed memory, and the process stops here instead.
    fn drop(&mut self) {
        if self.link.is_linked() {
            #[cfg(feature = "std")]
            std::process::abort();
            #[cfg(not(feature = "std"))]
            abort_no_std();
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for WaitNode<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaitNode")
            .field("parked", &self.is_parked())
            .field("woken", &self.woken.get())
            .field("tag", &self.tag)
            .finish()
    }
}

/// The waiters of one resource, first come first.
pub struct WaitQueue<T = ()> {
    list: LinkedList<NodeAdapter<T>>,
}

impl<T> Default for WaitQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> WaitQueue<T> {
    /// Creates an empty wait queue.
    pub fn new() -> Self {
        WaitQueue {
            list: LinkedList::new(NodeAdapter::new()),
        }
    }

    /// Whether no waiters are currently parked in this queue.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The tags of the waiters, first to last.
    #[cfg(test)]
    pub(crate) fn tags(&self) -> impl Iterator<Item = &T> {
        self.list.iter().map(|node| &node.tag)
    }

    /// Makes `node` wait at the back of the queue using a pre-cloned `waker`.
    ///
    /// Unlike [`Self::park`], this never invokes [`Waker::clone`], so callers
    /// that store the queue inside a `RefCell` can clone `waker` outside the
    /// borrow, re-check their state, and register the waker without risking
    /// re-entrancy panics from custom wakers.
    ///
    /// If `node` is already parked, it keeps its queue position and replaces
    /// its stored waker, returning the displaced waker to be dropped once the
    /// state is no longer borrowed.
    ///
    /// # Safety
    ///
    /// Internally converts `Pin<&WaitNode<T>>` into an `UnsafeRef<WaitNode<T>>`.
    /// This is sound because `node` is pinned for its lifetime, `WaitNode::drop`
    /// aborts if dropped while still linked, and `!Send` confines `WaitNode` to
    /// the queue's executor thread.
    #[must_use = "drop the displaced waker once the state is no longer borrowed"]
    pub fn park_with(&mut self, node: Pin<&WaitNode<T>>, waker: Waker) -> Option<Waker> {
        let node = node.get_ref();
        debug_assert!(!node.woken.get(), "a woken node parked again unasked");
        if node.link.is_linked() {
            return node.waker.replace(Some(waker));
        }
        debug_assert!(node.holds_no_waker(), "a node parked over a stale waker");
        node.waker.set(Some(waker));
        self.list
            .push_back(unsafe { UnsafeRef::from_raw(node as *const WaitNode<T>) });
        None
    }

    /// Makes `node` wait at the back of the queue, to be woken through
    /// `waker`. A node already waiting keeps its place and takes the waker.
    /// A waiting node hands back the waker it held before, if `waker`
    /// displaced it, for the caller to drop. A node that is not waiting holds
    /// none: one that left a queue unwoken gives its waker up through
    /// [`WaitNode::take_waker`] before it waits again.
    ///
    /// Callers that hold a `RefCell` borrow around this queue should prefer
    /// checking `node.is_parked() && node.will_wake(waker)`, cloning `waker`
    /// outside the borrow, and calling [`Self::park_with`].
    ///
    /// A node that was woken says so, through [`WaitNode::take_woken`],
    /// before it waits again.
    ///
    /// # Safety
    ///
    /// Internally converts `Pin<&WaitNode<T>>` into an `UnsafeRef<WaitNode<T>>`.
    /// This is sound because `node` is pinned for its lifetime, `WaitNode::drop`
    /// aborts if dropped while still linked, and `!Send` confines `WaitNode` to
    /// the queue's executor thread.
    #[must_use = "drop the displaced waker once the state is no longer borrowed"]
    pub fn park(&mut self, node: Pin<&WaitNode<T>>, waker: &Waker) -> Option<Waker> {
        let node_ref = node.get_ref();
        debug_assert!(!node_ref.woken.get(), "a woken node parked again unasked");
        if node_ref.link.is_linked() {
            return node_ref.keep_waiting(waker);
        }
        self.park_with(node, waker.clone())
    }

    /// Takes `node` out of the queue if it is waiting, and says whether it
    /// was.
    ///
    /// # Safety
    ///
    /// `node` must be parked in this queue or in none.
    pub unsafe fn cancel(&mut self, node: Pin<&WaitNode<T>>) -> bool {
        let node = node.get_ref();
        if !node.link.is_linked() {
            return false;
        }
        self.list
            .cursor_mut_from_ptr(node as *const WaitNode<T>)
            .remove()
            .is_some()
    }

    /// Wakes the first waiter.
    #[must_use = "the waiter is not woken until its waker is called"]
    pub fn wake_first(&mut self) -> Option<Waker> {
        let node = self.list.pop_front()?;
        node.woken.set(true);
        node.waker.take()
    }

    /// Takes the first waiter out of the queue and hands its waker out,
    /// without marking it woken: it is told that what it waits for is gone,
    /// and has nothing to pass on if it goes without looking.
    #[must_use = "the waiter is not told until its waker is called"]
    pub fn dismiss_first(&mut self) -> Option<Waker> {
        self.list.pop_front()?.waker.take()
    }

    /// Dismisses every waiter, adding their wakers to `wakers`.
    pub fn dismiss_all(&mut self, wakers: &mut Wakers) {
        while let Some(node) = self.list.pop_front() {
            if let Some(waker) = node.waker.take() {
                wakers.push(waker);
            }
        }
    }

    /// Goes through the waiters first to last and wakes the ones `pick`
    /// chooses, adding their wakers to `wakers`.
    pub fn wake_while(&mut self, mut pick: impl FnMut(&T) -> Pick, wakers: &mut Wakers) {
        let mut cursor = self.list.front_mut();
        while let Some(node) = cursor.get() {
            match pick(&node.tag) {
                Pick::Wake => {
                    if let Some(node) = cursor.remove() {
                        node.woken.set(true);
                        if let Some(waker) = node.waker.take() {
                            wakers.push(waker);
                        }
                    }
                }
                Pick::Skip => cursor.move_next(),
                Pick::Stop => break,
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.list.iter().count()
    }
}

impl<T> fmt::Debug for WaitQueue<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaitQueue")
            .field("waiters", &self.list.iter().count())
            .finish()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use alloc::{sync::Arc, vec::Vec};
    use core::{
        pin::pin,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use std::task::Wake;

    struct Counter(AtomicUsize);

    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn counter() -> (Arc<Counter>, Waker) {
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        (counter.clone(), Waker::from(counter))
    }

    fn woken(counter: &Counter) -> usize {
        counter.0.load(Ordering::Relaxed)
    }

    fn tags(queue: &WaitQueue<u32>) -> Vec<u32> {
        queue.tags().copied().collect()
    }

    #[test]
    fn waiters_are_woken_in_the_order_they_parked() {
        let (_c, waker) = counter();
        let a = pin!(WaitNode::new(1));
        let b = pin!(WaitNode::new(2));
        let c = pin!(WaitNode::new(3));
        let mut queue = WaitQueue::new();
        drop(queue.park(a.as_ref(), &waker));
        drop(queue.park(b.as_ref(), &waker));
        drop(queue.park(c.as_ref(), &waker));
        assert_eq!(tags(&queue), [1, 2, 3]);

        assert!(queue.wake_first().is_some());
        assert!(a.is_woken() && !a.is_parked());
        assert!(!b.is_woken() && b.is_parked());
        assert_eq!(tags(&queue), [2, 3]);

        let mut wakers = Wakers::new();
        queue.wake_while(|_| Pick::Wake, &mut wakers);
        assert_eq!(wakers.len(), 2);
        assert!(queue.is_empty());
        assert!(b.take_woken() && c.take_woken());
        assert!(!b.take_woken());
    }

    #[test]
    fn a_dismissed_waiter_is_out_of_the_queue_and_not_marked_woken() {
        let (c, waker) = counter();
        let a = pin!(WaitNode::new(1));
        let b = pin!(WaitNode::new(2));
        let mut queue = WaitQueue::new();
        drop(queue.park(a.as_ref(), &waker));
        drop(queue.park(b.as_ref(), &waker));

        queue.dismiss_first().unwrap().wake();
        assert!(!a.is_parked() && !a.is_woken());
        let mut wakers = Wakers::new();
        queue.dismiss_all(&mut wakers);
        assert!(!b.is_parked() && !b.is_woken());
        assert_eq!(wakers.len(), 1);
        assert_eq!(woken(&c), 1);
        assert!(queue.dismiss_first().is_none());
    }

    #[test]
    fn parking_again_hands_back_the_waker_it_displaced() {
        let (first, first_waker) = counter();
        let (_second, second_waker) = counter();
        let a = pin!(WaitNode::new(()));
        let mut queue = WaitQueue::new();
        assert!(queue.park(a.as_ref(), &first_waker).is_none());
        let displaced = queue.park(a.as_ref(), &second_waker);
        displaced
            .expect("the first waker was not handed back")
            .wake();
        assert_eq!(woken(&first), 1);
    }

    #[test]
    fn a_node_that_left_unwoken_gives_up_its_waker_to_wait_again() {
        let (c, waker) = counter();
        let a = pin!(WaitNode::new(()));
        let mut queue = WaitQueue::new();
        drop(queue.park(a.as_ref(), &waker));
        assert!(unsafe { queue.cancel(a.as_ref()) });

        a.take_waker().expect("the node kept no waker").wake();
        assert_eq!(woken(&c), 1);
        assert!(a.take_waker().is_none());
        assert!(queue.park(a.as_ref(), &waker).is_none());
    }

    #[test]
    fn an_empty_queue_wakes_nobody() {
        let mut queue = WaitQueue::<u32>::new();
        assert!(queue.wake_first().is_none());
        let mut wakers = Wakers::new();
        queue.dismiss_all(&mut wakers);
        queue.wake_while(|_| Pick::Wake, &mut wakers);
        assert!(wakers.is_empty());
    }

    #[test]
    fn a_waiter_leaves_from_anywhere_in_the_queue() {
        let (_c, waker) = counter();
        let a = pin!(WaitNode::new(1));
        let b = pin!(WaitNode::new(2));
        let c = pin!(WaitNode::new(3));
        let mut queue = WaitQueue::new();
        drop(queue.park(a.as_ref(), &waker));
        drop(queue.park(b.as_ref(), &waker));
        drop(queue.park(c.as_ref(), &waker));

        assert!(unsafe { queue.cancel(b.as_ref()) });
        assert!(!b.is_parked() && !b.is_woken());
        assert_eq!(tags(&queue), [1, 3]);
        assert!(!unsafe { queue.cancel(b.as_ref()) });

        assert!(unsafe { queue.cancel(c.as_ref()) });
        assert!(unsafe { queue.cancel(a.as_ref()) });
        assert!(queue.is_empty());
    }

    #[test]
    fn parking_again_keeps_the_place_and_takes_the_new_waker() {
        let (first, first_waker) = counter();
        let (second, second_waker) = counter();
        let a = pin!(WaitNode::new(1));
        let b = pin!(WaitNode::new(2));
        let mut queue = WaitQueue::new();
        drop(queue.park(a.as_ref(), &first_waker));
        drop(queue.park(b.as_ref(), &first_waker));
        drop(queue.park(a.as_ref(), &second_waker));
        assert_eq!(tags(&queue), [1, 2]);

        queue.wake_first().unwrap().wake();
        assert_eq!((woken(&first), woken(&second)), (0, 1));
        queue.wake_first().unwrap().wake();
        assert_eq!((woken(&first), woken(&second)), (1, 1));
    }

    trait AmbiguousIfSend<A> {
        fn check() {}
    }
    impl<T: ?Sized> AmbiguousIfSend<()> for T {}
    impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {}

    /// Does not compile if a node of a `Send` tag is `Send`.
    #[test]
    fn a_node_is_never_send() {
        <WaitNode<u64> as AmbiguousIfSend<_>>::check();
    }

    #[test]
    fn a_waker_that_cannot_be_cloned_leaves_a_waiting_node_its_old_one() {
        use core::task::{RawWaker, RawWakerVTable};
        static VTABLE: RawWakerVTable =
            RawWakerVTable::new(|_| panic!("no clone"), |_| {}, |_| {}, |_| {});
        let unclonable = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };

        let (c, waker) = counter();
        let a = pin!(WaitNode::new(()));
        let mut queue = WaitQueue::new();
        drop(queue.park(a.as_ref(), &waker));
        let parked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(queue.park(a.as_ref(), &unclonable))
        }));
        assert!(parked.is_err());

        queue.wake_first().expect("the node lost its waker").wake();
        assert_eq!(woken(&c), 1);
    }

    std::thread_local! {
        static CLONES: Cell<usize> = const { Cell::new(0) };
    }

    /// A waker that does nothing but count how often it is cloned.
    fn counting_clones() -> Waker {
        use core::task::{RawWaker, RawWakerVTable};
        static VTABLE: RawWakerVTable = RawWakerVTable::new(
            |data| {
                CLONES.with(|clones| clones.set(clones.get() + 1));
                RawWaker::new(data, &VTABLE)
            },
            |_| {},
            |_| {},
            |_| {},
        );
        unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) }
    }

    #[test]
    fn parking_again_with_the_same_waker_does_not_clone_it() {
        let waker = counting_clones();
        let a = pin!(WaitNode::new(()));
        let mut queue = WaitQueue::new();
        CLONES.with(|clones| clones.set(0));
        drop(queue.park(a.as_ref(), &waker));
        assert_eq!(CLONES.with(Cell::get), 1);
        drop(queue.park(a.as_ref(), &waker));
        assert_eq!(CLONES.with(Cell::get), 1);
    }

    #[test]
    fn a_woken_waiter_can_park_again_at_the_back() {
        let (_c, waker) = counter();
        let a = pin!(WaitNode::new(1));
        let b = pin!(WaitNode::new(2));
        let mut queue = WaitQueue::new();
        drop(queue.park(a.as_ref(), &waker));
        drop(queue.park(b.as_ref(), &waker));
        let _ = queue.wake_first();
        assert!(a.take_woken());
        drop(queue.park(a.as_ref(), &waker));
        assert_eq!(tags(&queue), [2, 1]);
        let mut wakers = Wakers::new();
        queue.dismiss_all(&mut wakers);
    }

    #[test]
    fn wake_while_wakes_skips_and_stops_as_told() {
        let (c, waker) = counter();
        let nodes = [
            pin!(WaitNode::new(1)),
            pin!(WaitNode::new(2)),
            pin!(WaitNode::new(3)),
            pin!(WaitNode::new(4)),
            pin!(WaitNode::new(5)),
        ];
        let mut queue = WaitQueue::new();
        for node in &nodes {
            drop(queue.park(node.as_ref(), &waker));
        }

        let mut seen = Vec::new();
        let mut wakers = Wakers::new();
        queue.wake_while(
            |&tag| {
                seen.push(tag);
                match tag {
                    1 | 3 => Pick::Wake,
                    2 => Pick::Skip,
                    _ => Pick::Stop,
                }
            },
            &mut wakers,
        );
        assert_eq!(seen, [1, 2, 3, 4]);
        assert_eq!(tags(&queue), [2, 4, 5]);
        let woken_nodes: Vec<bool> = nodes.iter().map(|node| node.is_woken()).collect();
        assert_eq!(woken_nodes, [true, false, true, false, false]);

        assert_eq!(wakers.len(), 2);
        for waker in wakers.drain(..) {
            waker.wake();
        }
        assert_eq!(woken(&c), 2);
        queue.dismiss_all(&mut wakers);
    }

    #[test]
    fn a_queue_dropped_with_waiters_lets_them_go() {
        let (_c, waker) = counter();
        let a = pin!(WaitNode::new(1));
        let b = pin!(WaitNode::new(2));
        {
            let mut queue = WaitQueue::new();
            drop(queue.park(a.as_ref(), &waker));
            drop(queue.park(b.as_ref(), &waker));
        }
        assert!(!a.is_parked() && !b.is_parked());
    }

    #[cfg(feature = "std")]
    mod std_unwind_tests {
        use super::*;
        use alloc::string::String;
        use std::panic::{self, AssertUnwindSafe};

        struct Panics(&'static str);

        impl Wake for Panics {
            fn wake(self: Arc<Self>) {
                panic!("{}", self.0);
            }
        }

        #[test]
        fn wake_all_wakes_remaining_waiters_when_one_panics() {
            let (first, first_waker) = counter();
            let (second, second_waker) = counter();
            let mut wakers = Wakers::new();
            wakers.push(Waker::from(Arc::new(Panics("first panic"))));
            wakers.push(first_waker);
            wakers.push(Waker::from(Arc::new(Panics("second panic"))));
            wakers.push(second_waker);

            let err = panic::catch_unwind(AssertUnwindSafe(|| wake_all(wakers)))
                .expect_err("the first waker's panic was swallowed");
            let msg = err
                .downcast_ref::<&'static str>()
                .copied()
                .or_else(|| err.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("");
            assert_eq!(msg, "first panic");
            assert_eq!(woken(&first), 1);
            assert_eq!(woken(&second), 1);
        }

        struct PanickingPayload;

        impl Drop for PanickingPayload {
            fn drop(&mut self) {
                panic!("secondary payload drop panic");
            }
        }

        struct PanicsWithBomb;

        impl Wake for PanicsWithBomb {
            fn wake(self: Arc<Self>) {
                panic::panic_any(PanickingPayload);
            }
        }

        /// Guards against a secondary panic whose payload panics on `Drop`
        /// escaping dispatch, replacing the first panic, or skipping remaining
        /// wakers.
        #[test]
        fn wake_all_continues_when_a_secondary_panic_payload_panics_on_drop() {
            let (after, after_waker) = counter();
            let mut wakers = Wakers::new();
            wakers.push(Waker::from(Arc::new(Panics("first panic"))));
            wakers.push(Waker::from(Arc::new(PanicsWithBomb)));
            wakers.push(after_waker);

            let err = panic::catch_unwind(AssertUnwindSafe(|| wake_all(wakers)))
                .expect_err("the first waker's panic was swallowed");
            let msg = err
                .downcast_ref::<&'static str>()
                .copied()
                .or_else(|| err.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("");
            assert_eq!(msg, "first panic");
            assert_eq!(woken(&after), 1);
        }

        /// Guards against `wake_all` resuming a waker panic while already
        /// unwinding, which would trigger a double-panic abort.
        #[test]
        fn wake_all_suppresses_waker_panic_while_unwinding() {
            let (after, after_waker) = counter();
            let mut wakers = Wakers::new();
            wakers.push(Waker::from(Arc::new(Panics("waker panic"))));
            wakers.push(Waker::from(Arc::new(PanicsWithBomb)));
            wakers.push(after_waker);

            let err = panic::catch_unwind(AssertUnwindSafe(move || {
                let _guard = scopeguard::guard(wakers, wake_all);
                panic!("outer panic");
            }))
            .expect_err("the outer panic was swallowed");
            let msg = err
                .downcast_ref::<&'static str>()
                .copied()
                .or_else(|| err.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("");
            assert_eq!(msg, "outer panic");
            assert_eq!(woken(&after), 1);
        }
    }

    #[cfg(all(not(feature = "std"), panic = "unwind"))]
    mod no_std_unwind_tests {
        use super::*;
        use std::panic::{self, AssertUnwindSafe};

        struct Panics(&'static str);

        impl Wake for Panics {
            fn wake(self: Arc<Self>) {
                panic!("{}", self.0);
            }
        }

        /// Verifies that in a `no_std` build compiled with `panic = "unwind"`,
        /// a panicking waker still dispatches every remaining waiter via the
        /// unwind drop guard before propagating its panic.
        #[test]
        fn wake_all_wakes_remaining_waiters_without_std_when_first_panics() {
            let (first, first_waker) = counter();
            let (second, second_waker) = counter();
            let mut wakers = Wakers::new();
            wakers.push(first_waker);
            wakers.push(Waker::from(Arc::new(Panics("no_std panic"))));
            wakers.push(second_waker);

            let err = panic::catch_unwind(AssertUnwindSafe(|| wake_all(wakers)))
                .expect_err("the panicking waker must propagate");
            let msg = err
                .downcast_ref::<&'static str>()
                .copied()
                .or_else(|| {
                    err.downcast_ref::<alloc::string::String>()
                        .map(|s| s.as_str())
                })
                .unwrap_or("");
            assert_eq!(msg, "no_std panic");
            assert_eq!(woken(&first), 1);
            assert_eq!(woken(&second), 1);
        }

        /// Verifies that if the `next()` producer itself panics, `DrainOnUnwind`
        /// is not armed and does not call the failing producer again during unwind.
        #[test]
        fn wake_each_does_not_retry_panicking_producer_without_std() {
            let calls = core::cell::Cell::new(0usize);
            let err = panic::catch_unwind(AssertUnwindSafe(|| {
                wake_each(|| {
                    calls.set(calls.get() + 1);
                    panic!("producer panic");
                });
            }))
            .expect_err("producer panic must propagate");
            let msg = err.downcast_ref::<&'static str>().copied().unwrap_or("");
            assert_eq!(msg, "producer panic");
            assert_eq!(calls.get(), 1);
        }
    }
}
