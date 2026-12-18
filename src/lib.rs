//! # Konbini
//!
//! Konbini provides a [`Store`] for managing state in Rust applications. It encapsulates writing
//! state, and allows for subscriptions to be registered, so that interested parties can be notified
//! when changes occur. This is useful to update e.g. your user interface or send out notifications
//! over the network for a REST API.
//!
//! You can think of this store like Redux. It manages state, and allows for writes to be
//! dispatched using the [`Store::write()`] method. Subscriptions can be registered to listen for changes.
//! Unlike Redux actions, writes are not one closed type: any type implementing [`Write`] for the
//! store's state can be applied, as long as its output is the store's output type.
//! If you only need immutable access, you can use [`Store::read()`] to get a reference to the state.
//! To let other code read a store and subscribe to it without being able to write it, hand it a
//! [`Reader`] from [`Store::reader()`].
//!
//! The comparison doesn't hold entirely. We don't force the usage of immutable data structures,
//! nor is there an explicit reducer function. We make use of Rust's imperative programming model,
//! and update the state directly in the write. Users can still choose to use immutable
//! data types (such as with the [`im` crate](https://lib.rs/crates/im)), and write the new value to
//! the state reference (allowing for old versions of the data to live on immutably).
//!
//! A store is single-threaded: it lives on the thread that created it, and other threads reach it
//! by sending that thread messages. Writes are therefore applied one at a time, and subscribers are
//! notified in write order.
//!
//! Subscribers are called synchronously, while the store's state is borrowed for reading. A
//! subscriber may read any store, including the one notifying it, but not write, subscribe to or
//! unsubscribe from the store notifying it; doing so panics.
//!
//! A write may have side effects, but it may not write a store: that runs the written store's
//! subscribers while the store being applied to is half-changed and can't be read. So while any
//! store is applying a write, writing any store on the same thread panics, even one unrelated to
//! it. A write may read other stores, but not the store it is applied to, and writing a store while
//! holding a [`Store::read()`] of it panics. This includes code run by `Drop`: a write from a
//! `Drop` that runs while a panic unwinds out of a write aborts the process.
//!
//! A subscriber may write other stores. That write, and its own notifications, then run nested
//! inside the notification that caused it, so a party subscribed to both stores can hear about the
//! effect before its cause, depending on subscription order. To rule that out, call
//! [`forbid_nested_writes()`]; writing any store while a store on the same thread is notifying its
//! subscribers then panics too. Queue reactions in your application's event loop instead, and
//! drain them once the outermost write has returned. The trade is that state kept in step from a
//! subscriber is stale until the queue is drained, including while the cause's later subscribers
//! run: stale but predictable, rather than depending on call order. Queued reactions, like
//! subscribers, should capture the stores they write weakly.

use std::{
    any::type_name,
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ops::Deref,
    rc::Rc,
    thread::LocalKey,
};

thread_local! {
    /// The type name of the store applying a write on this thread
    static APPLYING: Cell<Option<&'static str>> = const { Cell::new(None) };

    /// The type name of the innermost store notifying its subscribers on this thread
    static NOTIFYING: Cell<Option<&'static str>> = const { Cell::new(None) };

    /// Whether writes from subscribers are forbidden on this thread
    static NESTED_WRITES_FORBIDDEN: Cell<bool> = const { Cell::new(false) };
}

/// Forbid writing any store while a store on this thread is notifying its subscribers
///
/// The switch is thread-wide and one-way: it covers every store on the calling thread, including
/// ones other crates create, until the thread ends. Call it at the start of the thread that owns
/// your stores. The crate docs describe what it guarantees and what it costs.
pub fn forbid_nested_writes() {
    NESTED_WRITES_FORBIDDEN.set(true);
}

/// Panics if writing the `store` store now would break a nesting rule
fn check_not_nested(store: &'static str) {
    if let Some(outer) = APPLYING.get() {
        panic!(
            "Cannot write the `{store}` store while the `{outer}` store is applying a write; queue the write and apply it once that write has returned"
        );
    }
    if NESTED_WRITES_FORBIDDEN.get()
        && let Some(outer) = NOTIFYING.get()
    {
        panic!(
            "Cannot write the `{store}` store while the `{outer}` store is notifying its subscribers, as nested writes are forbidden on this thread; queue the write and apply it once the outermost write has returned"
        );
    }
}

/// Names a store in a thread-local slot until dropped, unwinding included
struct Scope {
    slot: &'static LocalKey<Cell<Option<&'static str>>>,
    previous: Option<&'static str>,
}

impl Scope {
    fn enter(slot: &'static LocalKey<Cell<Option<&'static str>>>, store: &'static str) -> Self {
        let previous = slot.replace(Some(store));
        Self { slot, previous }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.slot.set(self.previous);
    }
}

/// A store for some arbitrary state, notifying its subscribers of each write's output
///
/// `T` is the state, and `O` the output every write to the store produces.
pub struct Store<T, O> {
    /// The state that is being managed
    state: RefCell<T>,

    /// The subscriptions to the store
    ///
    /// These are the parties interested in hearing about write outputs
    subscriptions: Rc<RefCell<SubscriptionMap<T, O>>>,
}

impl<T, O> Store<T, O> {
    /// Create a new store
    pub fn new(initial_state: T) -> Self {
        Self {
            state: RefCell::new(initial_state),
            subscriptions: Rc::new(RefCell::new(SubscriptionMap::new())),
        }
    }

    /// Access the state immutably
    ///
    /// Panics if called from inside one of the store's own writes.
    pub fn read(&self) -> impl Deref<Target = T> + use<'_, T, O> {
        self.state.try_borrow().unwrap_or_else(|_| {
            panic!(
                "Cannot read the `{}` store from inside one of its own writes",
                type_name::<T>()
            )
        })
    }

    /// Apply a write to the state, then notify subscribers before returning
    ///
    /// A write that returns an error notifies no one. If the write panics, its partial changes
    /// remain; if a subscriber panics, the change remains and later subscribers are not notified.
    ///
    /// Panics from inside any store's write, this one's included, from inside this store's own
    /// notifications, or while a [`Store::read()`] of it is held. With [`forbid_nested_writes()`],
    /// also panics from inside any store's notifications.
    pub fn write<W>(&self, write: W) -> Result<O, W::Error>
    where
        W: Write<T, Output = O>,
    {
        let store = type_name::<T>();
        check_not_nested(store);

        // First, apply the write to the state
        let output = {
            let mut state = self.state.try_borrow_mut().unwrap_or_else(|_| {
                panic!(
                    "Cannot write the `{store}` store from inside one of its own notifications, or while a `read()` of it is held"
                )
            });

            let _applying = Scope::enter(&APPLYING, store);
            write.apply(&mut state)?
        };

        // Then, send out the outputs
        let _notifying = Scope::enter(&NOTIFYING, store);
        let state = self.state.borrow();
        let subscriptions = self.subscriptions.borrow();
        for callback in subscriptions.map.values() {
            callback(&state, &output);
        }

        Ok(output)
    }

    /// Register a new subscriber to the store
    ///
    /// The resulting type, [`StoreSubscription`], is a handle to the subscription.
    /// When it is dropped, the subscription is removed.
    ///
    /// Subscribers are notified in the order they subscribed. Panics if called from inside one of
    /// the store's own notifications.
    ///
    /// A listener that owns its own subscription is never dropped, and one holding a strong handle
    /// to its own store keeps the store alive until the subscription is dropped; capture a `Weak`
    /// instead.
    pub fn subscribe(&self, listener: impl Fn(&T, &O) + 'static) -> StoreSubscription<T, O> {
        let key = self
            .subscriptions
            .try_borrow_mut()
            .unwrap_or_else(|_| {
                panic!(
                    "Cannot subscribe to the `{}` store from inside one of its own notifications",
                    type_name::<T>()
                )
            })
            .insert(Box::new(listener));

        StoreSubscription {
            subscriptions: self.subscriptions.clone(),
            key,
        }
    }

    /// A handle that can read this store and subscribe to it, but not write it
    pub fn reader(&self) -> Reader<'_, T, O> {
        Reader { store: self }
    }
}

impl<T, O> Default for Store<T, O>
where
    T: Default,
{
    fn default() -> Self {
        Self::new(T::default())
    }
}

/// A handle that can read a store and subscribe to it, but not write it
///
/// Give it to code that watches a store whose writes go through someone else. Only
/// [`Store::reader()`] makes one, so holding a reader means someone with the store handed it out.
/// It borrows the store and is `Copy`.
///
/// ```
/// # use konbini::{Store, Write};
/// # struct Add(u32);
/// # impl Write<u32> for Add {
/// #     type Output = u32;
/// #     type Error = ();
/// #     fn apply(self, state: &mut u32) -> Result<u32, ()> {
/// #         *state += self.0;
/// #         Ok(*state)
/// #     }
/// # }
/// use std::{cell::Cell, rc::Rc};
///
/// let store = Store::<u32, u32>::new(0);
///
/// // Hand the watcher a reader: it can read and subscribe, but writes stay with the store's owner.
/// let reader = store.reader();
/// let heard = Rc::new(Cell::new(0));
/// let _subscription = reader.subscribe({
///     let heard = heard.clone();
///     move |_, &output| heard.set(output)
/// });
///
/// store.write(Add(2)).unwrap();
///
/// assert_eq!(*reader.read(), 2);
/// assert_eq!(heard.get(), 2);
/// ```
pub struct Reader<'a, T, O> {
    store: &'a Store<T, O>,
}

impl<'a, T, O> Reader<'a, T, O> {
    /// Access the state immutably
    ///
    /// The guard borrows the store, not the reader, so it may outlive the reader. Panics like
    /// [`Store::read()`].
    pub fn read(&self) -> impl Deref<Target = T> + use<'a, T, O> {
        self.store.read()
    }

    /// Register a new subscriber to the store
    ///
    /// Behaves and panics like [`Store::subscribe()`].
    pub fn subscribe(&self, listener: impl Fn(&T, &O) + 'static) -> StoreSubscription<T, O> {
        self.store.subscribe(listener)
    }
}

impl<T, O> Clone for Reader<'_, T, O> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T, O> Copy for Reader<'_, T, O> {}

/// A [`Reader`] can't write its store
///
/// ```compile_fail
/// # use konbini::{Store, Write};
/// # struct Add(u32);
/// # impl Write<u32> for Add {
/// #     type Output = u32;
/// #     type Error = ();
/// #     fn apply(self, state: &mut u32) -> Result<u32, ()> {
/// #         *state += self.0;
/// #         Ok(*state)
/// #     }
/// # }
/// let store = Store::<u32, u32>::new(0);
/// let reader = store.reader();
/// let _ = reader.write(Add(1));
/// ```
#[cfg(doctest)]
struct ReaderCannotWrite;

type SubscriptionCallback<T, Output> = Box<dyn Fn(&T, &Output)>;

struct SubscriptionMap<T, Output> {
    /// Keyed by subscription order, so iterating notifies in that order
    map: BTreeMap<u64, SubscriptionCallback<T, Output>>,
    next_key: u64,
}

impl<T, Output> SubscriptionMap<T, Output> {
    fn new() -> Self {
        Self {
            map: BTreeMap::new(),
            next_key: 0,
        }
    }

    fn insert(&mut self, callback: SubscriptionCallback<T, Output>) -> u64 {
        let key = self.next_key;
        self.next_key += 1;
        self.map.insert(key, callback);
        key
    }

    /// Removes the callback, returning it so the caller can drop it outside the borrow
    fn remove(&mut self, key: u64) -> Option<SubscriptionCallback<T, Output>> {
        self.map.remove(&key)
    }
}

/// A write that can be applied to the state of a [`Store`]
///
/// The generic type `T` is the state the write changes. Outside this crate, `konbini::Write`
/// keeps it apart from `std::io::Write`.
///
/// Anything a write needs besides the state goes in its own fields, which may borrow for the
/// duration of one write, such as `&'a mut Log`.
pub trait Write<T> {
    /// The type of output that can result from applying the write
    type Output;

    /// The type of error that can happen when applying the write
    type Error;

    /// Apply the write to the state
    fn apply(self, state: &mut T) -> Result<Self::Output, Self::Error>;
}

/// An active subscription in the [`Store`]
///
/// The subscription gets removed when it is dropped. Dropping it from inside one of the store's own
/// notifications panics, which aborts the process if that drop is part of unwinding a subscriber's
/// panic.
#[must_use = "Subscriptions are removed when dropped"]
pub struct StoreSubscription<T, Output> {
    subscriptions: Rc<RefCell<SubscriptionMap<T, Output>>>,
    key: u64,
}

impl<T, Output> Drop for StoreSubscription<T, Output> {
    fn drop(&mut self) {
        // The callback's captures may touch the store when dropped, so they must not be dropped under the borrow
        let _removed = self
            .subscriptions
            .try_borrow_mut()
            .unwrap_or_else(|_| {
                panic!(
                    "Cannot unsubscribe from the `{}` store from inside one of its own notifications",
                    type_name::<T>()
                )
            })
            .remove(self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Counter = Store<u32, u32>;

    struct Add(u32);

    impl Write<u32> for Add {
        type Output = u32;
        type Error = ();

        fn apply(self, state: &mut u32) -> Result<u32, ()> {
            *state = state.checked_add(self.0).ok_or(())?;
            Ok(*state)
        }
    }

    /// Writes once to a store whose only subscriber runs `effect` with that same store
    fn notify_into_self(effect: impl Fn(&Counter) + 'static) {
        let store = Rc::new(Counter::new(0));
        let _subscription = store.subscribe({
            let store = Rc::downgrade(&store);
            move |_, _| effect(&store.upgrade().unwrap())
        });
        let _ = store.write(Add(1));
    }

    type Log = Store<Vec<u32>, ()>;

    struct Record(u32);

    impl Write<Vec<u32>> for Record {
        type Output = ();
        type Error = std::convert::Infallible;

        fn apply(self, state: &mut Vec<u32>) -> Result<(), Self::Error> {
            state.push(self.0);
            Ok(())
        }
    }

    /// Increments the state, then runs its function with the store it borrows
    struct Effect<'a, S>(&'a S, fn(&S));

    impl<S> Write<u32> for Effect<'_, S> {
        type Output = u32;
        type Error = ();

        fn apply(self, state: &mut u32) -> Result<u32, ()> {
            *state += 1;
            (self.1)(self.0);
            Ok(*state)
        }
    }

    /// Adds to the state and records the new value in the log it borrows
    struct LoggedAdd<'a>(u32, &'a mut Vec<u32>);

    impl Write<u32> for LoggedAdd<'_> {
        type Output = u32;
        type Error = std::convert::Infallible;

        fn apply(self, state: &mut u32) -> Result<u32, Self::Error> {
            *state += self.0;
            self.1.push(*state);
            Ok(*state)
        }
    }

    #[test]
    fn write_can_borrow_for_one_write() {
        let store = Counter::new(0);
        let mut log = Vec::new();

        store.write(LoggedAdd(2, &mut log)).unwrap();
        store.write(LoggedAdd(3, &mut log)).unwrap();

        assert_eq!(log, [2, 5]);
    }

    #[test]
    fn writes_with_different_borrows_and_errors_share_a_store() {
        let store = Counter::new(0);
        let outputs = Rc::new(RefCell::new(Vec::new()));
        let _subscription = store.subscribe({
            let outputs = outputs.clone();
            move |_, &output| outputs.borrow_mut().push(output)
        });
        let mut log = Vec::new();

        assert_eq!(store.write(Add(2)), Ok(2));
        assert_eq!(store.write(LoggedAdd(3, &mut log)), Ok(5));

        assert_eq!(log, [5]);
        assert_eq!(*outputs.borrow(), [2, 5]);
    }

    #[test]
    #[should_panic(expected = "Cannot read the `u32` store from inside one of its own writes")]
    fn read_from_own_write_panics() {
        let store = Counter::new(0);
        let _ = store.write(Effect(&store, |store| {
            let _ = store.read();
        }));
    }

    #[test]
    #[should_panic(
        expected = "Cannot write the `u32` store while the `u32` store is applying a write"
    )]
    fn write_from_own_write_panics() {
        let store = Counter::new(0);
        let _ = store.write(Effect(&store, |store| {
            let _ = store.write(Effect(store, |_| {}));
        }));
    }

    #[test]
    fn panicking_write_keeps_its_partial_change_and_store_stays_usable() {
        let store = Counter::new(0);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = store.write(Effect(&store, |_| panic!("write failed")));
        }));
        assert!(result.is_err());
        assert_eq!(*store.read(), 1);

        assert_eq!(store.write(Effect(&store, |_| {})), Ok(2));
    }

    #[test]
    fn failed_write_notifies_no_one() {
        let store = Counter::new(u32::MAX);
        let calls = Rc::new(std::cell::Cell::new(0));
        let _subscription = store.subscribe({
            let calls = calls.clone();
            move |_, _| calls.set(calls.get() + 1)
        });

        assert_eq!(store.write(Add(1)), Err(()));

        assert_eq!(calls.get(), 0);
        assert_eq!(*store.read(), u32::MAX);
    }

    #[test]
    #[should_panic(
        expected = "Cannot write the `u32` store from inside one of its own notifications"
    )]
    fn write_from_own_notification_panics() {
        notify_into_self(|store| {
            let _ = store.write(Add(1));
        });
    }

    #[test]
    #[should_panic(
        expected = "Cannot write the `u32` store from inside one of its own notifications, or while a `read()` of it is held"
    )]
    fn write_while_reading_panics() {
        let store = Counter::new(0);
        let _state = store.read();
        let _ = store.write(Add(1));
    }

    #[test]
    fn read_from_own_notification_sees_the_written_state() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        notify_into_self({
            let seen = seen.clone();
            move |store| seen.borrow_mut().push(*store.read())
        });

        assert_eq!(*seen.borrow(), [1]);
    }

    #[test]
    #[should_panic(
        expected = "Cannot subscribe to the `u32` store from inside one of its own notifications"
    )]
    fn subscribe_from_own_notification_panics() {
        notify_into_self(|store| {
            let _ = store.subscribe(|_, _| {});
        });
    }

    #[test]
    #[should_panic(
        expected = "Cannot unsubscribe from the `u32` store from inside one of its own notifications"
    )]
    fn unsubscribe_from_own_notification_panics() {
        let store = Counter::new(0);
        let doomed = RefCell::new(Some(store.subscribe(|_, _| {})));
        let _dropper = store.subscribe(move |_, _| drop(doomed.borrow_mut().take()));
        let _ = store.write(Add(1));
    }

    /// Subscribes to `upstream` to record each of its outputs in `downstream`
    fn record_into(upstream: &Counter, downstream: &Rc<Log>) -> StoreSubscription<u32, u32> {
        upstream.subscribe({
            let downstream = Rc::downgrade(downstream);
            move |_, &value| {
                downstream.upgrade().unwrap().write(Record(value)).unwrap();
            }
        })
    }

    /// Runs `test` on a new thread that forbids nested writes, returning its panic message if any
    fn with_nested_writes_forbidden(test: impl FnOnce() + Send + 'static) -> Option<String> {
        std::thread::spawn(move || {
            forbid_nested_writes();
            test();
        })
        .join()
        .err()
        .map(|payload| match payload.downcast::<String>() {
            Ok(message) => *message,
            Err(payload) => payload.downcast::<&str>().unwrap().to_string(),
        })
    }

    #[test]
    fn writing_another_store_from_a_notification_is_allowed() {
        let downstream = Rc::new(Log::default());
        let upstream = Counter::new(0);
        let _subscription = record_into(&upstream, &downstream);

        upstream.write(Add(2)).unwrap();
        upstream.write(Add(3)).unwrap();

        assert_eq!(*downstream.read(), [2, 5]);
    }

    #[test]
    fn writing_another_store_from_a_notification_panics_when_nested_writes_are_forbidden() {
        let message = with_nested_writes_forbidden(|| {
            let downstream = Rc::new(Log::default());
            let upstream = Counter::new(0);
            let _subscription = record_into(&upstream, &downstream);
            let _ = upstream.write(Add(1));
        });

        let message = message.expect("the nested write should panic");
        assert!(
            message.contains("Vec<u32>` store while the `u32` store is notifying its subscribers"),
            "{message}"
        );
    }

    #[test]
    fn forbidding_nested_writes_leaves_other_threads_alone() {
        assert_eq!(with_nested_writes_forbidden(|| {}), None);

        let downstream = Rc::new(Log::default());
        let upstream = Counter::new(0);
        let _subscription = record_into(&upstream, &downstream);
        upstream.write(Add(1)).unwrap();

        assert_eq!(*downstream.read(), [1]);
    }

    #[test]
    fn reading_another_store_is_allowed_when_nested_writes_are_forbidden() {
        let message = with_nested_writes_forbidden(|| {
            let log = Rc::new(Log::new(vec![7]));
            let store = Counter::new(0);
            let seen = Rc::new(RefCell::new(Vec::<u32>::new()));
            let _subscription = store.subscribe({
                let log = log.clone();
                let seen = seen.clone();
                move |_, _| seen.borrow_mut().extend_from_slice(&log.read())
            });

            store
                .write(Effect(&*log, |log| assert_eq!(*log.read(), [7])))
                .unwrap();

            assert_eq!(*seen.borrow(), [7]);
        });

        assert_eq!(message, None);
    }

    #[test]
    fn writes_work_again_after_a_forbidden_nested_write_panic_is_caught() {
        let message = with_nested_writes_forbidden(|| {
            let downstream = Rc::new(Log::default());
            let upstream = Counter::new(0);
            let subscription = record_into(&upstream, &downstream);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = upstream.write(Add(1));
            }));
            assert!(result.is_err());
            drop(subscription);

            downstream.write(Record(2)).unwrap();
            assert_eq!(upstream.write(Add(1)), Ok(2));
            assert_eq!(*downstream.read(), [2]);
        });

        assert_eq!(message, None);
    }

    #[test]
    #[should_panic(expected = "Vec<u32>` store while the `u32` store is applying a write")]
    fn writing_another_store_from_a_write_panics() {
        let log = Log::default();
        let store = Counter::new(0);
        let _ = store.write(Effect(&log, |log| {
            let _ = log.write(Record(1));
        }));
    }

    #[test]
    fn reading_another_store_from_a_write_or_notification_is_allowed() {
        let log = Rc::new(Log::new(vec![7]));
        let store = Counter::new(0);
        let seen = Rc::new(RefCell::new(Vec::<u32>::new()));
        let _subscription = store.subscribe({
            let log = log.clone();
            let seen = seen.clone();
            move |_, _| seen.borrow_mut().extend_from_slice(&log.read())
        });

        store
            .write(Effect(&*log, |log| assert_eq!(*log.read(), [7])))
            .unwrap();

        assert_eq!(*seen.borrow(), [7]);
    }

    #[test]
    fn writes_work_again_after_a_nested_write_panic_is_caught() {
        let log = Log::default();
        let store = Counter::new(0);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = store.write(Effect(&log, |log| {
                let _ = log.write(Record(1));
            }));
        }));
        assert!(result.is_err());

        log.write(Record(2)).unwrap();
        assert_eq!(store.write(Add(1)), Ok(2));
        assert_eq!(*log.read(), [2]);
    }

    #[test]
    fn subscribers_are_notified_in_subscription_order() {
        let store = Counter::new(0);
        let order = Rc::new(RefCell::new(Vec::new()));
        let _subscriptions: Vec<_> = (0..16)
            .map(|index| {
                let order = order.clone();
                store.subscribe(move |_, _| order.borrow_mut().push(index))
            })
            .collect();

        store.write(Add(1)).unwrap();

        assert_eq!(*order.borrow(), (0..16).collect::<Vec<_>>());
    }

    #[test]
    fn dropped_subscription_is_no_longer_notified() {
        let store = Counter::new(0);
        let calls = Rc::new(std::cell::Cell::new(0));
        let subscription = store.subscribe({
            let calls = calls.clone();
            move |_, _| calls.set(calls.get() + 1)
        });

        store.write(Add(1)).unwrap();
        drop(subscription);
        store.write(Add(1)).unwrap();

        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn dropping_a_subscription_that_owns_another_is_allowed() {
        let store = Counter::new(0);
        let inner = store.subscribe(|_, _| {});
        let outer = store.subscribe(move |_, _| {
            let _ = &inner;
        });

        drop(outer);
    }

    #[test]
    fn panicking_subscriber_skips_later_subscribers_and_store_stays_usable() {
        let store = Counter::new(0);
        let panicked = std::cell::Cell::new(false);
        let _panicking = store.subscribe(move |_, _| {
            if !panicked.replace(true) {
                panic!("subscriber failed");
            }
        });
        let later_calls = Rc::new(std::cell::Cell::new(0));
        let _later = store.subscribe({
            let later_calls = later_calls.clone();
            move |_, _| later_calls.set(later_calls.get() + 1)
        });

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = store.write(Add(1));
        }));
        assert!(result.is_err());
        assert_eq!(later_calls.get(), 0);
        assert_eq!(*store.read(), 1);

        assert_eq!(store.write(Add(1)), Ok(2));
        assert_eq!(later_calls.get(), 1);
    }

    #[test]
    fn reader_reads_the_written_state() {
        let store = Counter::new(0);
        let reader = store.reader();

        store.write(Add(2)).unwrap();

        assert_eq!(*reader.read(), 2);
    }

    #[test]
    fn reader_subscriber_is_notified_with_the_write_output() {
        let store = Counter::new(0);
        let outputs = Rc::new(RefCell::new(Vec::new()));
        let _subscription = store.reader().subscribe({
            let outputs = outputs.clone();
            move |&state, &output| outputs.borrow_mut().push((state, output))
        });

        store.write(Add(2)).unwrap();
        store.write(Add(3)).unwrap();

        assert_eq!(*outputs.borrow(), [(2, 2), (5, 5)]);
    }

    #[test]
    fn dropped_reader_subscription_is_no_longer_notified() {
        let store = Counter::new(0);
        let calls = Rc::new(std::cell::Cell::new(0));
        let subscription = store.reader().subscribe({
            let calls = calls.clone();
            move |_, _| calls.set(calls.get() + 1)
        });

        store.write(Add(1)).unwrap();
        drop(subscription);
        store.write(Add(1)).unwrap();

        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn copied_reader_and_its_original_both_work() {
        let store = Counter::new(0);
        let original = store.reader();
        let copy = original;

        store.write(Add(2)).unwrap();

        assert_eq!(*original.read(), 2);
        assert_eq!(*copy.read(), 2);
    }

    #[test]
    #[should_panic(
        expected = "Cannot subscribe to the `u32` store from inside one of its own notifications"
    )]
    fn reader_subscribe_from_own_notification_panics() {
        notify_into_self(|store| {
            let _ = store.reader().subscribe(|_, _| {});
        });
    }

    #[test]
    fn read_guard_outlives_its_reader() {
        let store = Counter::new(3);
        let state = {
            let reader = store.reader();
            reader.read()
        };

        assert_eq!(*state, 3);
    }
}
