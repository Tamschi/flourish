use std::{
	alloc::{Allocator, Global},
	borrow::Borrow,
	cell::{Cell, UnsafeCell},
	fmt::{self, Debug, Formatter},
	future::Future,
	marker::{PhantomData, PhantomPinned},
	mem::{self, ManuallyDrop, MaybeUninit},
	ops::Deref,
	pin::Pin,
	process::abort,
	ptr::{self, NonNull},
};

use futures_lite::FutureExt as _;
use isoprenoid_unsend::runtime::{CallbackTableTypes, Propagation, SignalsRuntimeRef};
use tap::Conv;

use crate::{
	opaque::Opaque,
	signal_rc::SignalWeakDynCell,
	traits::{UnmanagedSignal, UnmanagedSignalCell},
	unmanaged::{
		computed, computed_uncached, computed_uncached_mut, distinct, folded, reduced, InertCell,
		ReactiveCell, ReactiveCellMut, Shared,
	},
	Guard, SignalRc, SignalRcDyn, SignalRcDynCell, SignalWeak, Subscription,
};

/// A reference-counted signal.
///
/// Instances of this type can only be accessed by reference in user code.
///
/// The matching handles are [`SignalRc`], [`SignalWeak`] and [`Subscription`]:
///
/// - [`SignalRc`] and [`Subscription`] each implement both [`Borrow<Signal<…>>`](`Borrow`) and [`Deref`].
/// - [`Signal`] implements [`ToOwned<Owned = SignalRc<…>>`](`ToOwned`).
pub struct Signal<T: ?Sized, S: ?Sized, SR: SignalsRuntimeRef, A: StaticAllocator = Global> {
	inner: UnsafeCell<Signal_<T, S, SR, A>>,
}

/// [`Signal`] after type-erasure.
pub type SignalDyn<'a, T, SR, A = Global> = Signal<T, dyn 'a + UnmanagedSignal<T, SR>, SR, A>;
/// [`Signal`] after cell-type-erasure.
pub type SignalDynCell<'a, T, SR, A = Global> =
	Signal<T, dyn 'a + UnmanagedSignalCell<T, SR>, SR, A>;

impl<T: ?Sized, S: ?Sized, SR: SignalsRuntimeRef, A: StaticAllocator> Signal<T, S, SR, A> {
	fn inner(&self) -> &Signal_<T, S, SR, A> {
		unsafe { &*self.inner.get().cast_const() }
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> Debug
	for Signal<T, S, SR, A>
where
	S: Debug,
{
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		f.debug_tuple("Signal").field(&&*self.managed()).finish()
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef> Signal<T, S, SR> {
	/// Creates a new [`SignalRc`] from the provided [`UnmanagedSignal`].
	///
	/// Convenience wrapper for [`SignalRc::new`].
	#[expect(clippy::new_ret_no_self)]
	pub fn new(unmanaged: S) -> SignalRc<T, S, SR>
	where
		S: Sized,
	{
		SignalRc::new(unmanaged)
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Signal<T, S, SR, A>
{
	/// Creates a new [`SignalRc`] from the provided [`UnmanagedSignal`].
	///
	/// Convenience wrapper for [`SignalRc::new`].
	#[expect(clippy::new_ret_no_self)]
	pub fn new_in(unmanaged: S, alloc: A) -> SignalRc<T, S, SR, A>
	where
		S: Sized,
	{
		SignalRc::new_in(unmanaged, alloc)
	}
}

/// Secondary constructors.
impl<T: ?Sized, SR: SignalsRuntimeRef> Signal<T, Opaque, SR> {
	/// A simple cached computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// # let input = Signal::cell(1);
	/// Signal::computed(|| input.get() + 1);
	/// # }
	/// ```
	///
	/// Wraps [`computed`](`computed()`).
	pub fn computed<'a>(
		fn_pin: impl 'a + FnMut() -> T,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::computed_with_runtime(fn_pin, SR::default())
	}

	/// A simple cached computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Signal};
	/// # let input = Signal::cell_with_runtime(1, LocalSignalsRuntime);
	/// Signal::computed_with_runtime(|| input.get() + 1, input.clone_runtime_ref());
	/// # }
	/// ```
	///
	/// Wraps [`computed`](`computed()`).
	pub fn computed_with_runtime<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc::new(computed(fn_pin, runtime))
	}

	/// A simple cached computation.
	///
	/// Doesn't update its cache or propagate iff the new result is equal.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// # let input = Signal::cell(1);
	/// Signal::distinct(|| input.get() + 1);
	/// # }
	/// ```
	///
	/// Note that iff there is no subscriber,
	/// this signal and its dependents will still become stale unconditionally.
	///
	/// Wraps [`distinct`](`distinct()`).
	pub fn distinct<'a>(
		fn_pin: impl 'a + FnMut() -> T,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized + PartialEq,
		SR: 'a + Default,
	{
		Self::distinct_with_runtime(fn_pin, SR::default())
	}

	/// A simple cached computation.
	///
	/// Doesn't update its cache or propagate iff the new result is equal.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Signal};
	/// # let input = Signal::cell_with_runtime(1, LocalSignalsRuntime);
	/// Signal::distinct_with_runtime(|| input.get() + 1, input.clone_runtime_ref());
	/// # }
	/// ```
	///
	/// Note that iff there is no subscriber,
	/// this signal and its dependents will still become stale unconditionally.
	///
	/// Wraps [`distinct`](`distinct()`).
	pub fn distinct_with_runtime<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized + PartialEq,
		SR: 'a,
	{
		SignalRc::new(distinct(fn_pin, runtime))
	}

	/// A simple **uncached** computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// # let input = Signal::cell(1);
	/// Signal::computed_uncached(|| input.get() + 1);
	/// # }
	/// ```
	///
	/// Wraps [`computed_uncached`](`computed_uncached()`).
	pub fn computed_uncached<'a>(
		fn_pin: impl 'a + Fn() -> T,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::computed_uncached_with_runtime(fn_pin, SR::default())
	}

	/// A simple **uncached** computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Signal};
	/// # let input = Signal::cell_with_runtime(1, LocalSignalsRuntime);
	/// Signal::computed_uncached_with_runtime(|| input.get() + 1, input.clone_runtime_ref());
	/// # }
	/// ```
	///
	/// Wraps [`computed_uncached`](`computed_uncached()`).
	pub fn computed_uncached_with_runtime<'a>(
		fn_pin: impl 'a + Fn() -> T,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc::new(computed_uncached(fn_pin, runtime))
	}

	/// A simple **stateful uncached** computation.
	///
	/// ⚠️ Care must be taken to avoid unexpected behaviour!
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// # let input = Signal::cell(1);
	/// let mut read_count = 0;
	/// Signal::computed_uncached_mut(move || {
	/// 	input.touch();
	/// 	read_count += 1;
	/// 	read_count
	/// });
	/// # }
	/// ```
	///
	/// Wraps [`computed_uncached_mut`](`computed_uncached_mut()`).
	pub fn computed_uncached_mut<'a>(
		fn_pin: impl 'a + FnMut() -> T,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::computed_uncached_mut_with_runtime(fn_pin, SR::default())
	}

	/// A simple **stateful uncached** computation.
	///
	/// ⚠️ Care must be taken to avoid unexpected behaviour!
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Signal};
	/// # let input = &Signal::cell_with_runtime(1, LocalSignalsRuntime);
	/// let mut read_count = 0;
	/// Signal::computed_uncached_mut_with_runtime(move || {
	/// 	input.touch();
	/// 	read_count += 1;
	/// 	read_count
	/// }, input.clone_runtime_ref());
	/// # }
	/// ```
	///
	/// Wraps [`computed_uncached_mut`](`computed_uncached_mut()`).
	pub fn computed_uncached_mut_with_runtime<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc::new(computed_uncached_mut(fn_pin, runtime))
	}

	/// The closure mutates the value and returns a [`Propagation`].
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// # let input = Signal::cell(Container);
	/// Signal::folded(Container::default(), move |value| {
	/// 	value.clone_from(&input.read());
	/// 	value.sort();
	/// 	Propagation::Propagate
	/// });
	/// # }
	/// ```
	///
	/// Wraps [`folded`](`folded()`).
	pub fn folded<'a>(
		init: T,
		fold_fn_pin: impl 'a + FnMut(&mut T) -> Propagation,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::folded_with_runtime(init, fold_fn_pin, SR::default())
	}

	/// The closure mutates the value and returns a [`Propagation`].
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// # let input = Signal::cell_with_runtime(Container, LocalSignalsRuntime);
	/// Signal::folded_with_runtime(Container::default(), |value| {
	/// 	value.clone_from(&input.read());
	/// 	value.sort();
	/// 	Propagation::Propagate
	/// }, input.clone_runtime_ref());
	/// # }
	/// ```
	///
	/// Wraps [`folded`](`folded()`).
	pub fn folded_with_runtime<'a>(
		init: T,
		fold_fn_pin: impl 'a + FnMut(&mut T) -> Propagation,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc::new(folded(init, fold_fn_pin, runtime))
	}

	/// `select_fn_pin` computes each value.
	/// `reduce_fn_pin` updates the current value with the next and returns a [`Propagation`].
	/// Dependencies are detected across both closures.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// # let input = Signal::cell(1);
	/// let highest_settled = Signal::reduced(
	/// 	|| input.get(),
	/// 	|value, next| if next > *value {
	/// 		*value = next;
	/// 		Propagation::Propagate
	/// 	} else {
	/// 		Propagation::Halt
	/// 	},
	/// );
	/// # }
	/// ```
	///
	/// Wraps [`reduced`](`reduced()`).
	pub fn reduced<'a>(
		select_fn_pin: impl 'a + FnMut() -> T,
		reduce_fn_pin: impl 'a + FnMut(&mut T, T) -> Propagation,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::reduced_with_runtime(select_fn_pin, reduce_fn_pin, SR::default())
	}

	/// `select_fn_pin` computes each value.
	/// `reduce_fn_pin` updates the current value with the next and returns a [`Propagation`].
	/// Dependencies are detected across both closures.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// # let input = Signal::cell_with_runtime(1, LocalSignalsRuntime);
	/// let highest_settled = Signal::reduced_with_runtime(
	/// 	|| input.get(),
	/// 	|value, next| if next > *value {
	/// 		*value = next;
	/// 		Propagation::Propagate
	/// 	} else {
	/// 		Propagation::Halt
	/// 	},
	/// 	LocalSignalsRuntime,
	/// );
	/// # }
	/// ```
	///
	/// Wraps [`reduced`](`reduced()`).
	pub fn reduced_with_runtime<'a>(
		select_fn_pin: impl 'a + FnMut() -> T,
		reduce_fn_pin: impl 'a + FnMut(&mut T, T) -> Propagation,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc::new(reduced(select_fn_pin, reduce_fn_pin, runtime))
	}

	/// A lightweight value that's signal-compatible.
	///
	/// It doesn't have a signal-identity and isn't recorded as dependency.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	/// type SignalDyn<'a, T> = flourish_unsend::SignalDyn<'a, T, LocalSignalsRuntime>;
	///
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// # let input = Signal::cell(Container);
	/// let shared = Signal::shared(0);
	///
	/// fn accepts_signal<T>(signal: &SignalDyn<'_, T>) {}
	/// accepts_signal(&*shared);
	/// # }
	/// ```
	///
	/// Since 0.1.2.
	pub fn shared<'a>(value: T) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::shared_with_runtime(value, SR::default())
	}

	/// A lightweight value that's signal-compatible.
	///
	/// It doesn't have a signal-identity and isn't recorded as dependency.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// let shared = Signal::shared_with_runtime(0, LocalSignalsRuntime);
	///
	/// fn accepts_signal<T, SR: flourish_unsend::SignalsRuntimeRef>(
	///   signal: &flourish_unsend::SignalDyn<'_, T, SR>,
	/// ) {}
	/// accepts_signal(&*shared);
	/// # }
	/// ```
	///
	/// Since 0.1.2.
	pub fn shared_with_runtime<'a>(
		value: T,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_in(Shared::with_runtime(value, runtime), Global),
		}
	}
}

/// Secondary constructors.
impl<T: ?Sized, SR: SignalsRuntimeRef, A: StaticAllocator> Signal<T, Opaque, SR, A> {
	/// A simple cached computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// # let input = Signal::cell_in(1, Global);
	/// Signal::computed_in(|| input.get() + 1, Global);
	/// # }
	/// ```
	///
	/// Wraps [`computed`](`computed()`).
	pub fn computed_in<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::computed_with_runtime_in(fn_pin, SR::default(), alloc)
	}

	/// A simple cached computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Signal};
	/// # let input = Signal::cell_with_runtime_in(1, LocalSignalsRuntime, Global);
	/// Signal::computed_with_runtime_in(|| input.get() + 1, input.clone_runtime_ref(), Global);
	/// # }
	/// ```
	///
	/// Wraps [`computed`](`computed()`).
	pub fn computed_with_runtime_in<'a>(
		fn_pin: impl 'a + FnMut() -> T,

		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc::new_in(computed(fn_pin, runtime), alloc)
	}

	/// A simple cached computation.
	///
	/// Doesn't update its cache or propagate iff the new result is equal.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// # let input = Signal::cell_in(1, Global);
	/// Signal::distinct_in(|| input.get() + 1, Global);
	/// # }
	/// ```
	///
	/// Note that iff there is no subscriber,
	/// this signal and its dependents will still become stale unconditionally.
	///
	/// Wraps [`distinct`](`distinct()`).
	pub fn distinct_in<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized + PartialEq,
		SR: 'a + Default,
	{
		Self::distinct_with_runtime_in(fn_pin, SR::default(), alloc)
	}

	/// A simple cached computation.
	///
	/// Doesn't update its cache or propagate iff the new result is equal.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Signal};
	/// # let input = Signal::cell_with_runtime_in(1, LocalSignalsRuntime, Global);
	/// Signal::distinct_with_runtime_in(|| input.get() + 1, input.clone_runtime_ref(), Global);
	/// # }
	/// ```
	///
	/// Note that iff there is no subscriber,
	/// this signal and its dependents will still become stale unconditionally.
	///
	/// Wraps [`distinct`](`distinct()`).
	pub fn distinct_with_runtime_in<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized + PartialEq,
		SR: 'a,
	{
		SignalRc::new_in(distinct(fn_pin, runtime), alloc)
	}

	/// A simple **uncached** computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// # let input = Signal::cell_in(1, Global);
	/// Signal::computed_uncached_in(|| input.get() + 1, Global);
	/// # }
	/// ```
	///
	/// Wraps [`computed_uncached`](`computed_uncached()`).
	pub fn computed_uncached_in<'a>(
		fn_pin: impl 'a + Fn() -> T,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::computed_uncached_with_runtime_in(fn_pin, SR::default(), alloc)
	}

	/// A simple **uncached** computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Signal};
	/// # let input = Signal::cell_with_runtime_in(1, LocalSignalsRuntime, Global);
	/// Signal::computed_uncached_with_runtime_in(|| input.get() + 1, input.clone_runtime_ref(), Global);
	/// # }
	/// ```
	///
	/// Wraps [`computed_uncached`](`computed_uncached()`).
	pub fn computed_uncached_with_runtime_in<'a>(
		fn_pin: impl 'a + Fn() -> T,
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc::new_in(computed_uncached(fn_pin, runtime), alloc)
	}

	/// A simple **stateful uncached** computation.
	///
	/// ⚠️ Care must be taken to avoid unexpected behaviour!
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// # let input = Signal::cell_in(1, Global);
	/// let mut read_count = 0;
	/// Signal::computed_uncached_mut_in(move || {
	/// 	input.touch();
	/// 	read_count += 1;
	/// 	read_count
	/// }, Global);
	/// # }
	/// ```
	///
	/// Wraps [`computed_uncached_mut`](`computed_uncached_mut()`).
	pub fn computed_uncached_mut_in<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::computed_uncached_mut_with_runtime_in(fn_pin, SR::default(), alloc)
	}

	/// A simple **stateful uncached** computation.
	///
	/// ⚠️ Care must be taken to avoid unexpected behaviour!
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Signal};
	/// # let input = &Signal::cell_with_runtime_in(1, LocalSignalsRuntime. Global);
	/// let mut read_count = 0;
	/// Signal::computed_uncached_mut_with_runtime_in(move || {
	/// 	input.touch();
	/// 	read_count += 1;
	/// 	read_count
	/// }, input.clone_runtime_ref(), Global);
	/// # }
	/// ```
	///
	/// Wraps [`computed_uncached_mut`](`computed_uncached_mut()`).
	pub fn computed_uncached_mut_with_runtime_in<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc::new_in(computed_uncached_mut(fn_pin, runtime), alloc)
	}

	/// The closure mutates the value and returns a [`Propagation`].
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// # let input = Signal::cell_in(Container, Global);
	/// Signal::folded_in(Container::default(), move |value| {
	/// 	value.clone_from(&input.read());
	/// 	value.sort();
	/// 	Propagation::Propagate
	/// }, Global);
	/// # }
	/// ```
	///
	/// Wraps [`folded`](`folded()`).
	pub fn folded_in<'a>(
		init: T,
		fold_fn_pin: impl 'a + FnMut(&mut T) -> Propagation,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::folded_with_runtime_in(init, fold_fn_pin, SR::default(), alloc)
	}

	/// The closure mutates the value and returns a [`Propagation`].
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// # let input = Signal::cell_with_runtime_in(Container, LocalSignalsRuntime, Global);
	/// Signal::folded_with_runtime_in(Container::default(), |value| {
	/// 	value.clone_from(&input.read());
	/// 	value.sort();
	/// 	Propagation::Propagate
	/// }, input.clone_runtime_ref(), Global);
	/// # }
	/// ```
	///
	/// Wraps [`folded`](`folded()`).
	pub fn folded_with_runtime_in<'a>(
		init: T,
		fold_fn_pin: impl 'a + FnMut(&mut T) -> Propagation,
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc::new_in(folded(init, fold_fn_pin, runtime), alloc)
	}

	/// `select_fn_pin` computes each value.
	/// `reduce_fn_pin` updates the current value with the next and returns a [`Propagation`].
	/// Dependencies are detected across both closures.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// # let input = Signal::cell_in(1, Global);
	/// let highest_settled = Signal::reduced_in(
	/// 	|| input.get(),
	/// 	|value, next| if next > *value {
	/// 		*value = next;
	/// 		Propagation::Propagate
	/// 	} else {
	/// 		Propagation::Halt
	/// 	},
	/// 	Global,
	/// );
	/// # }
	/// ```
	///
	/// Wraps [`reduced`](`reduced()`).
	pub fn reduced_in<'a>(
		select_fn_pin: impl 'a + FnMut() -> T,
		reduce_fn_pin: impl 'a + FnMut(&mut T, T) -> Propagation,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::reduced_with_runtime_in(select_fn_pin, reduce_fn_pin, SR::default(), alloc)
	}

	/// `select_fn_pin` computes each value.
	/// `reduce_fn_pin` updates the current value with the next and returns a [`Propagation`].
	/// Dependencies are detected across both closures.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// # let input = Signal::cell_with_runtime_in(1, LocalSignalsRuntime, Global);
	/// let highest_settled = Signal::reduced_with_runtime_in(
	/// 	|| input.get(),
	/// 	|value, next| if next > *value {
	/// 		*value = next;
	/// 		Propagation::Propagate
	/// 	} else {
	/// 		Propagation::Halt
	/// 	},
	/// 	LocalSignalsRuntime,
	/// 	Global,
	/// );
	/// # }
	/// ```
	///
	/// Wraps [`reduced`](`reduced()`).
	pub fn reduced_with_runtime_in<'a>(
		select_fn_pin: impl 'a + FnMut() -> T,
		reduce_fn_pin: impl 'a + FnMut(&mut T, T) -> Propagation,
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc::new_in(reduced(select_fn_pin, reduce_fn_pin, runtime), alloc)
	}

	/// A lightweight value that's signal-compatible.
	///
	/// It doesn't have a signal-identity and isn't recorded as dependency.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	/// type SignalDyn<'a, T, A> = flourish_unsend::SignalDyn<'a, T, LocalSignalsRuntime, A>;
	///
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// # let input = Signal::cell_in(Container, Global);
	/// let shared = Signal::shared_in(0, Global);
	///
	/// fn accepts_signal<T, A: StaticAllocator>(signal: &SignalDyn<'_, T, A>) {}
	/// accepts_signal(&*shared);
	/// # }
	/// ```
	///
	/// Since 0.1.2.
	pub fn shared_in<'a>(
		value: T,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::shared_with_runtime_in(value, SR::default(), alloc)
	}

	/// A lightweight value that's signal-compatible.
	///
	/// It doesn't have a signal-identity and isn't recorded as dependency.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// let shared = Signal::shared_with_runtime(0, LocalSignalsRuntime);
	///
	/// fn accepts_signal<T, SR: flourish_unsend::SignalsRuntimeRef, A: StaticAllocator>(
	///   signal: &flourish_unsend::SignalDyn<'_, T, SR, A>,
	/// ) {}
	/// accepts_signal(&*shared);
	/// # }
	/// ```
	///
	/// Since 0.1.2.
	pub fn shared_with_runtime_in<'a>(
		value: T,
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_in(Shared::with_runtime(value, runtime), alloc),
		}
	}
}

/// Cell constructors.
impl<T, SR: SignalsRuntimeRef> Signal<T, Opaque, SR> {
	/// A value cell that's mutable through shared references.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// let cell = Signal::cell(0);
	///
	/// cell.set_if_distinct(1);
	/// cell.set(2);
	/// cell.update(|value| {
	/// 	*value += 1;
	/// 	Propagation::Propagate
	/// });
	/// # }
	/// ```
	pub fn cell_in<'a>(
		initial_value: T,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_with_runtime(initial_value, SR::default())
	}

	/// A value cell that's mutable through shared references.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// let cell = Signal::cell_with_runtime(0, LocalSignalsRuntime);
	///
	/// cell.set_if_distinct(1);
	/// cell.set(2);
	/// cell.update(|value| {
	/// 	*value += 1;
	/// 	Propagation::Propagate
	/// });
	/// # }
	/// ```
	pub fn cell_with_runtime<'a>(
		initial_value: T,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_in(InertCell::with_runtime(initial_value, runtime), Global),
		}
	}

	/// A value cell that may reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, SignalsRuntimeRef, SignalWeakDynCell};
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// # struct Resource {}
	/// # fn get_from_cache(name: &str) -> Option<Resource> { None }
	/// # fn start_loading<SR: SignalsRuntimeRef>(name: &str, target: SignalWeakDynCell<'_, Option<Resource>, SR>) {}
	/// fn load_into<SR: SignalsRuntimeRef>(
	/// 	target: &SignalWeakDynCell<'_, Option<Resource>, SR>,
	/// 	name: &str,
	/// ) -> Option<Resource> {
	/// 	if let Some(resource) = get_from_cache(name) {
	/// 		Some(resource)
	/// 	} else {
	/// 		start_loading(name, target.clone());
	/// 		None
	/// 	}
	/// }
	///
	/// let cell = Signal::cell_cyclic(|weak| load_into(weak, "resource"));
	/// # }
	/// ```
	pub fn cell_cyclic<'a>(
		make_initial_value: impl 'a + FnOnce(&SignalWeakDynCell<'a, T, SR>) -> T,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_cyclic_with_runtime(make_initial_value, SR::default())
	}

	/// A value cell that may reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal, SignalsRuntimeRef, SignalWeakDynCell};
	/// # struct Resource {}
	/// # fn get_from_cache(name: &str) -> Option<Resource> { None }
	/// # fn start_loading<SR: SignalsRuntimeRef>(name: &str, target: SignalWeakDynCell<'_, Option<Resource>, SR>) {}
	/// fn load_into<SR: SignalsRuntimeRef>(
	/// 	target: &SignalWeakDynCell<'_, Option<Resource>, SR>,
	/// 	name: &str,
	/// ) -> Option<Resource> {
	/// 	if let Some(resource) = get_from_cache(name) {
	/// 		Some(resource)
	/// 	} else {
	/// 		start_loading(name, target.clone());
	/// 		None
	/// 	}
	/// }
	///
	/// let cell = Signal::cell_cyclic_with_runtime(
	/// 	|weak| load_into(weak, "resource"),
	/// 	LocalSignalsRuntime,
	/// );
	/// # }
	/// ```
	pub fn cell_cyclic_with_runtime<'a>(
		make_initial_value: impl 'a + FnOnce(&SignalWeakDynCell<'a, T, SR>) -> T,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_cyclic_in(
				|weak: &Weak<T, InertCell<T, SR>, SR, Global>| {
					InertCell::with_runtime(
						make_initial_value(&*ManuallyDrop::new(SignalWeakDynCell {
							weak: Weak { weak: weak.weak },
						})),
						runtime,
					)
				},
				Global,
			),
		}
	}

	/// A value cell that can observe subscription status changes.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// let cell = Signal::cell_reactive(0, |value, status| {
	/// 		dbg!(status);
	/// 		Propagation::Halt
	/// 	});
	/// # }
	/// ```
	pub fn cell_reactive<'a>(
		initial_value: T,
		on_subscribed_change_fn_pin: impl 'a
			+ FnMut(
				&T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_reactive_with_runtime(initial_value, on_subscribed_change_fn_pin, SR::default())
	}

	/// A value cell that can observe subscription status changes.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// let cell = Signal::cell_reactive_with_runtime(0, |value, status| {
	/// 		dbg!(status);
	/// 		Propagation::Halt
	/// 	}, LocalSignalsRuntime);
	/// # }
	/// ```
	pub fn cell_reactive_with_runtime<'a>(
		initial_value: T,
		on_subscribed_change_fn_pin: impl 'a
			+ FnMut(
				&T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_in(
				ReactiveCell::with_runtime(initial_value, on_subscribed_change_fn_pin, runtime),
				Global,
			),
		}
	}

	/// A value cell that can observe subscription status changes and may
	/// reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{shadow_ref_to_owned, LocalSignalsRuntime, Propagation};
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// let cell = Signal::cell_cyclic_reactive(|weak| (0, {
	/// 		shadow_ref_to_owned!(weak);
	/// 		move |value, status| {
	/// 			assert_eq!(weak.upgrade().unwrap().get(), *value);
	/// 			dbg!(status);
	/// 			Propagation::Halt
	/// 	}}));
	/// # }
	/// ```
	pub fn cell_cyclic_reactive<
		'a,
		HandlerFnPin: 'a
			+ FnMut(
				&T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
	>(
		make_initial_value_and_on_subscribed_change_fn_pin: impl FnOnce(
			&SignalWeakDynCell<'a, T, SR>,
		) -> (T, HandlerFnPin),
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_cyclic_reactive_with_runtime(
			make_initial_value_and_on_subscribed_change_fn_pin,
			SR::default(),
		)
	}

	/// A value cell that can observe subscription status changes and may
	/// reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{shadow_ref_to_owned, LocalSignalsRuntime, Propagation, Signal};
	/// let cell = Signal::cell_cyclic_reactive_with_runtime(|weak| (0, {
	/// 		shadow_ref_to_owned!(weak);
	/// 		move |value, status| {
	/// 			assert_eq!(weak.upgrade().unwrap().get(), *value);
	/// 			dbg!(status);
	/// 			Propagation::Halt
	/// 	}}), LocalSignalsRuntime);
	/// # }
	/// ```
	pub fn cell_cyclic_reactive_with_runtime<
		'a,
		HandlerFnPin: 'a
			+ FnMut(
				&T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
	>(
		make_initial_value_and_on_subscribed_change_fn_pin: impl FnOnce(
			&SignalWeakDynCell<'a, T, SR>,
		) -> (T, HandlerFnPin),
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_cyclic_in(
				|weak: &Weak<T, ReactiveCell<T, HandlerFnPin, SR>, SR, Global>| {
					let (initial_value, on_subscribed_change_fn_pin) =
						make_initial_value_and_on_subscribed_change_fn_pin(&*ManuallyDrop::new(
							SignalWeakDynCell {
								weak: Weak { weak: weak.weak },
							},
						));
					ReactiveCell::with_runtime(initial_value, on_subscribed_change_fn_pin, runtime)
				},
				Global,
			),
		}
	}

	/// A value cell that can observe subscription status changes.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// # fn create_heavy_resource_arc() {}
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// let cell = Signal::cell_reactive_mut(None, |value, status| {
	/// 		if status {
	/// 			value.get_or_insert_with(create_heavy_resource_arc);
	/// 			Propagation::Propagate
	/// 		} else {
	/// 			*value = None;
	/// 			Propagation::FlushOut
	/// 		}
	/// 	});
	/// # }
	/// ```
	pub fn cell_reactive_mut<'a>(
		initial_value: T,
		on_subscribed_change_fn_pin: impl 'a
			+ FnMut(
				&mut T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_reactive_mut_with_runtime(
			initial_value,
			on_subscribed_change_fn_pin,
			SR::default(),
		)
	}

	/// A value cell that can observe subscription status changes.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// # fn create_heavy_resource_arc() {}
	/// let cell = Signal::cell_reactive_mut_with_runtime(None, |value, status| {
	/// 		if status {
	/// 			value.get_or_insert_with(create_heavy_resource_arc);
	/// 			Propagation::Propagate
	/// 		} else {
	/// 			*value = None;
	/// 			Propagation::FlushOut
	/// 		}
	/// 	}, LocalSignalsRuntime);
	/// # }
	/// ```
	pub fn cell_reactive_mut_with_runtime<'a>(
		initial_value: T,
		on_subscribed_change_fn_pin: impl 'a
			+ FnMut(
				&mut T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_in(
				ReactiveCellMut::with_runtime(initial_value, on_subscribed_change_fn_pin, runtime),
				Global,
			),
		}
	}

	/// A value cell that can observe subscription status changes and may
	/// reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{shadow_ref_to_owned, LocalSignalsRuntime, Propagation, SignalsRuntimeRef, SignalRcDynCell};
	/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	///
	/// # fn start_loading<SR: SignalsRuntimeRef>(name: &str, generation: usize, target: SignalRcDynCell<'_, (usize, Resource<()>), SR>) {}
	/// enum Resource<T> {
	/// 	Offline,
	/// 	Pending,
	/// 	Ready(T),
	/// }
	///
	/// impl<T> Resource<T> {
	/// 	fn is_offline(&self) -> bool {
	/// 		matches!(self, Self::Offline)
	/// 	}
	/// }
	///
	/// let cell = Signal::cell_cyclic_reactive_mut(|weak| ((0, Resource::Offline), {
	/// 		shadow_ref_to_owned!(weak);
	/// 		move |(generation, value), status| {
	/// 			// The order of operations doesn't matter here, as the signal value is locked exclusively here.
	/// 			if status && value.is_offline() {
	/// 				*value = Resource::Pending;
	/// 				start_loading("resource", *generation, weak.upgrade().unwrap_or_else(|| unreachable!()));
	/// 				Propagation::Propagate
	/// 			} else if !status {
	/// 				*value = Resource::Offline;
	/// 				*generation += 1;
	/// 				Propagation::FlushOut
	/// 			} else {
	/// 				Propagation::Halt
	/// 			}
	/// 		}
	/// 	}));
	/// # }
	/// ```
	pub fn cell_cyclic_reactive_mut<
		'a,
		HandlerFnPin: 'a
			+ FnMut(
				&mut T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
	>(
		make_initial_value_and_on_subscribed_change_fn_pin: impl FnOnce(
			&SignalWeakDynCell<'a, T, SR>,
		) -> (T, HandlerFnPin),
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_cyclic_reactive_mut_with_runtime(
			make_initial_value_and_on_subscribed_change_fn_pin,
			SR::default(),
		)
	}

	/// A value cell that can observe subscription status changes and may
	/// reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{shadow_ref_to_owned, LocalSignalsRuntime, Propagation, Signal, SignalsRuntimeRef, SignalRcDynCell};
	/// # fn start_loading<SR: SignalsRuntimeRef>(name: &str, generation: usize, target: SignalRcDynCell<'_, (usize, Resource<()>), SR>) {}
	/// enum Resource<T> {
	/// 	Offline,
	/// 	Pending,
	/// 	Ready(T),
	/// }
	///
	/// impl<T> Resource<T> {
	/// 	fn is_offline(&self) -> bool {
	/// 		matches!(self, Self::Offline)
	/// 	}
	/// }
	///
	/// let cell = Signal::cell_cyclic_reactive_mut_with_runtime(|weak| ((0, Resource::Offline), {
	/// 		shadow_ref_to_owned!(weak);
	/// 		move |(generation, value), status| {
	/// 			// The order of operations doesn't matter here, as the signal value is locked exclusively here.
	/// 			if status && value.is_offline() {
	/// 				*value = Resource::Pending;
	/// 				start_loading("resource", *generation, weak.upgrade().unwrap_or_else(|| unreachable!()));
	/// 				Propagation::Propagate
	/// 			} else if !status {
	/// 				*value = Resource::Offline;
	/// 				*generation += 1;
	/// 				Propagation::FlushOut
	/// 			} else {
	/// 				Propagation::Halt
	/// 			}
	/// 		}
	/// 	}), LocalSignalsRuntime);
	/// # }
	/// ```
	pub fn cell_cyclic_reactive_mut_with_runtime<'a, HandlerFnPin>(
		make_initial_value_and_on_subscribed_change_fn_pin: impl FnOnce(
			&SignalWeakDynCell<'a, T, SR>,
		) -> (T, HandlerFnPin),
		runtime: SR,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR>
	where
		T: 'a,
		HandlerFnPin: 'a
			+ FnMut(
				&mut T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_cyclic_in(
				|weak: &Weak<T, ReactiveCellMut<T, HandlerFnPin, SR>, SR, Global>| {
					let (initial_value, on_subscribed_change_fn_pin) =
						make_initial_value_and_on_subscribed_change_fn_pin(&*ManuallyDrop::new(
							SignalWeakDynCell {
								weak: Weak { weak: weak.weak },
							},
						));
					ReactiveCellMut::with_runtime(
						initial_value,
						on_subscribed_change_fn_pin,
						runtime,
					)
				},
				Global,
			),
		}
	}
}

/// Cell constructors.
impl<T, SR: SignalsRuntimeRef, A: StaticAllocator> Signal<T, Opaque, SR, A> {
	/// A value cell that's mutable through shared references.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// let cell = Signal::cell_in(0, Global);
	///
	/// cell.set_if_distinct(1);
	/// cell.set(2);
	/// cell.update(|value| {
	/// 	*value += 1;
	/// 	Propagation::Propagate
	/// });
	/// # }
	/// ```
	pub fn cell_in<'a>(
		initial_value: T,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_with_runtime_in(initial_value, SR::default(), alloc)
	}

	/// A value cell that's mutable through shared references.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// let cell = Signal::cell_with_runtime_in(0, LocalSignalsRuntime, Global);
	///
	/// cell.set_if_distinct(1);
	/// cell.set(2);
	/// cell.update(|value| {
	/// 	*value += 1;
	/// 	Propagation::Propagate
	/// });
	/// # }
	/// ```
	pub fn cell_with_runtime_in<'a>(
		initial_value: T,
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_in(InertCell::with_runtime(initial_value, runtime), alloc),
		}
	}

	/// A value cell that may reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, SignalsRuntimeRef, SignalWeakDynCell};
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// # struct Resource {}
	/// # fn get_from_cache(name: &str) -> Option<Resource> { None }
	/// # fn start_loading<SR: SignalsRuntimeRef, A: StaticAllocator>(name: &str, target: SignalWeakDynCell<'_, Option<Resource>, SR, A>) {}
	/// fn load_into<SR: SignalsRuntimeRef, A: StaticAllocator>(
	/// 	target: &SignalWeakDynCell<'_, Option<Resource>, SR, A>,
	/// 	name: &str,
	/// ) -> Option<Resource> {
	/// 	if let Some(resource) = get_from_cache(name) {
	/// 		Some(resource)
	/// 	} else {
	/// 		start_loading(name, target.clone());
	/// 		None
	/// 	}
	/// }
	///
	/// let cell = Signal::cell_cyclic_in(|weak| load_into(weak, "resource"), Global);
	/// # }
	/// ```
	pub fn cell_cyclic_in<'a>(
		make_initial_value: impl 'a + FnOnce(&SignalWeakDynCell<'a, T, SR, A>) -> T,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_cyclic_with_runtime_in(make_initial_value, SR::default(), alloc)
	}

	/// A value cell that may reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal, SignalsRuntimeRef, SignalWeakDynCell};
	/// # struct Resource {}
	/// # fn get_from_cache(name: &str) -> Option<Resource> { None }
	/// # fn start_loading<SR: SignalsRuntimeRef>(name: &str, target: SignalWeakDynCell<'_, Option<Resource>, SR>) {}
	/// fn load_into<SR: SignalsRuntimeRef, A: StaticAllocator>(
	/// 	target: &SignalWeakDynCell<'_, Option<Resource>, SR, A>,
	/// 	name: &str,
	/// ) -> Option<Resource> {
	/// 	if let Some(resource) = get_from_cache(name) {
	/// 		Some(resource)
	/// 	} else {
	/// 		start_loading(name, target.clone());
	/// 		None
	/// 	}
	/// }
	///
	/// let cell = Signal::cell_cyclic_with_runtime_in(
	/// 	|weak| load_into(weak, "resource"),
	/// 	LocalSignalsRuntime,
	/// 	Global,
	/// );
	/// # }
	/// ```
	pub fn cell_cyclic_with_runtime_in<'a>(
		make_initial_value: impl 'a + FnOnce(&SignalWeakDynCell<'a, T, SR, A>) -> T,
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_cyclic_in(
				|weak: &Weak<T, InertCell<T, SR>, SR, A>| {
					InertCell::with_runtime(
						make_initial_value(&*ManuallyDrop::new(SignalWeakDynCell {
							weak: Weak { weak: weak.weak },
						})),
						runtime,
					)
				},
				alloc,
			),
		}
	}

	/// A value cell that can observe subscription status changes.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// let cell = Signal::cell_reactive_in(0, |value, status| {
	/// 		dbg!(status);
	/// 		Propagation::Halt
	/// 	}, Global);
	/// # }
	/// ```
	pub fn cell_reactive_in<'a>(
		initial_value: T,
		on_subscribed_change_fn_pin: impl 'a
			+ FnMut(
				&T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_reactive_with_runtime_in(
			initial_value,
			on_subscribed_change_fn_pin,
			SR::default(),
			alloc,
		)
	}

	/// A value cell that can observe subscription status changes.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// let cell = Signal::cell_reactive_with_runtime_in(0, |value, status| {
	/// 		dbg!(status);
	/// 		Propagation::Halt
	/// 	}, LocalSignalsRuntime, Global);
	/// # }
	/// ```
	pub fn cell_reactive_with_runtime_in<'a>(
		initial_value: T,
		on_subscribed_change_fn_pin: impl 'a
			+ FnMut(
				&T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_in(
				ReactiveCell::with_runtime(initial_value, on_subscribed_change_fn_pin, runtime),
				alloc,
			),
		}
	}

	/// A value cell that can observe subscription status changes and may
	/// reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{shadow_ref_to_owned, LocalSignalsRuntime, Propagation};
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// let cell = Signal::cell_cyclic_reactive_in(|weak| (0, {
	/// 		shadow_ref_to_owned!(weak);
	/// 		move |value, status| {
	/// 			assert_eq!(weak.upgrade().unwrap().get(), *value);
	/// 			dbg!(status);
	/// 			Propagation::Halt
	/// 	}}), Global);
	/// # }
	/// ```
	pub fn cell_cyclic_reactive_in<
		'a,
		HandlerFnPin: 'a
			+ FnMut(
				&T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
	>(
		make_initial_value_and_on_subscribed_change_fn_pin: impl FnOnce(
			&SignalWeakDynCell<'a, T, SR, A>,
		) -> (T, HandlerFnPin),
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_cyclic_reactive_with_runtime_in(
			make_initial_value_and_on_subscribed_change_fn_pin,
			SR::default(),
			alloc,
		)
	}

	/// A value cell that can observe subscription status changes and may
	/// reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{shadow_ref_to_owned, LocalSignalsRuntime, Propagation, Signal};
	/// let cell = Signal::cell_cyclic_reactive_with_runtime_in(|weak| (0, {
	/// 		shadow_ref_to_owned!(weak);
	/// 		move |value, status| {
	/// 			assert_eq!(weak.upgrade().unwrap().get(), *value);
	/// 			dbg!(status);
	/// 			Propagation::Halt
	/// 	}}), LocalSignalsRuntime, Global);
	/// # }
	/// ```
	pub fn cell_cyclic_reactive_with_runtime_in<
		'a,
		HandlerFnPin: 'a
			+ FnMut(
				&T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
	>(
		make_initial_value_and_on_subscribed_change_fn_pin: impl FnOnce(
			&SignalWeakDynCell<'a, T, SR, A>,
		) -> (T, HandlerFnPin),
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_cyclic_in(
				|weak: &Weak<T, ReactiveCell<T, HandlerFnPin, SR>, SR, A>| {
					let (initial_value, on_subscribed_change_fn_pin) =
						make_initial_value_and_on_subscribed_change_fn_pin(&*ManuallyDrop::new(
							SignalWeakDynCell {
								weak: Weak { weak: weak.weak },
							},
						));
					ReactiveCell::with_runtime(initial_value, on_subscribed_change_fn_pin, runtime)
				},
				alloc,
			),
		}
	}

	/// A value cell that can observe subscription status changes.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// # fn create_heavy_resource_arc() {}
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// let cell = Signal::cell_reactive_mut_in(None, |value, status| {
	/// 		if status {
	/// 			value.get_or_insert_with(create_heavy_resource_arc);
	/// 			Propagation::Propagate
	/// 		} else {
	/// 			*value = None;
	/// 			Propagation::FlushOut
	/// 		}
	/// 	}, Global);
	/// # }
	/// ```
	pub fn cell_reactive_mut_in<'a>(
		initial_value: T,
		on_subscribed_change_fn_pin: impl 'a
			+ FnMut(
				&mut T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_reactive_mut_with_runtime_in(
			initial_value,
			on_subscribed_change_fn_pin,
			SR::default(),
			alloc,
		)
	}

	/// A value cell that can observe subscription status changes.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal};
	/// # fn create_heavy_resource_arc() {}
	/// let cell = Signal::cell_reactive_mut_with_runtime_in(None, |value, status| {
	/// 		if status {
	/// 			value.get_or_insert_with(create_heavy_resource_arc);
	/// 			Propagation::Propagate
	/// 		} else {
	/// 			*value = None;
	/// 			Propagation::FlushOut
	/// 		}
	/// 	}, LocalSignalsRuntime, Global);
	/// # }
	/// ```
	pub fn cell_reactive_mut_with_runtime_in<'a>(
		initial_value: T,
		on_subscribed_change_fn_pin: impl 'a
			+ FnMut(
				&mut T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_in(
				ReactiveCellMut::with_runtime(initial_value, on_subscribed_change_fn_pin, runtime),
				alloc,
			),
		}
	}

	/// A value cell that can observe subscription status changes and may
	/// reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{shadow_ref_to_owned, LocalSignalsRuntime, Propagation, SignalsRuntimeRef, SignalRcDynCell};
	/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	///
	/// # fn start_loading<SR: SignalsRuntimeRef, A: StaticAllocator>(name: &str, generation: usize, target: SignalRcDynCell<'_, (usize, Resource<()>), SR, A>) {}
	/// enum Resource<T> {
	/// 	Offline,
	/// 	Pending,
	/// 	Ready(T),
	/// }
	///
	/// impl<T> Resource<T> {
	/// 	fn is_offline(&self) -> bool {
	/// 		matches!(self, Self::Offline)
	/// 	}
	/// }
	///
	/// let cell = Signal::cell_cyclic_reactive_mut_in(|weak| ((0, Resource::Offline), {
	/// 		shadow_ref_to_owned!(weak);
	/// 		move |(generation, value), status| {
	/// 			// The order of operations doesn't matter here, as the signal value is locked exclusively here.
	/// 			if status && value.is_offline() {
	/// 				*value = Resource::Pending;
	/// 				start_loading("resource", *generation, weak.upgrade().unwrap_or_else(|| unreachable!()));
	/// 				Propagation::Propagate
	/// 			} else if !status {
	/// 				*value = Resource::Offline;
	/// 				*generation += 1;
	/// 				Propagation::FlushOut
	/// 			} else {
	/// 				Propagation::Halt
	/// 			}
	/// 		}
	/// 	}), Global);
	/// # }
	/// ```
	pub fn cell_cyclic_reactive_mut_in<
		'a,
		HandlerFnPin: 'a
			+ FnMut(
				&mut T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
	>(
		make_initial_value_and_on_subscribed_change_fn_pin: impl FnOnce(
			&SignalWeakDynCell<'a, T, SR, A>,
		) -> (T, HandlerFnPin),
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		SR: 'a + Default,
	{
		Self::cell_cyclic_reactive_mut_with_runtime_in(
			make_initial_value_and_on_subscribed_change_fn_pin,
			SR::default(),
			alloc,
		)
	}

	/// A value cell that can observe subscription status changes and may
	/// reference itself.
	///
	/// Modification of the value can cause dependent signals to update.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{shadow_ref_to_owned, LocalSignalsRuntime, Propagation, Signal, SignalsRuntimeRef, SignalRcDynCell};
	/// # fn start_loading<SR: SignalsRuntimeRef, A: StaticAllocator>(name: &str, generation: usize, target: SignalRcDynCell<'_, (usize, Resource<()>), SR, A>) {}
	/// enum Resource<T> {
	/// 	Offline,
	/// 	Pending,
	/// 	Ready(T),
	/// }
	///
	/// impl<T> Resource<T> {
	/// 	fn is_offline(&self) -> bool {
	/// 		matches!(self, Self::Offline)
	/// 	}
	/// }
	///
	/// let cell = Signal::cell_cyclic_reactive_mut_with_runtime_in(|weak| ((0, Resource::Offline), {
	/// 		shadow_ref_to_owned!(weak);
	/// 		move |(generation, value), status| {
	/// 			// The order of operations doesn't matter here, as the signal value is locked exclusively here.
	/// 			if status && value.is_offline() {
	/// 				*value = Resource::Pending;
	/// 				start_loading("resource", *generation, weak.upgrade().unwrap_or_else(|| unreachable!()));
	/// 				Propagation::Propagate
	/// 			} else if !status {
	/// 				*value = Resource::Offline;
	/// 				*generation += 1;
	/// 				Propagation::FlushOut
	/// 			} else {
	/// 				Propagation::Halt
	/// 			}
	/// 		}
	/// 	}), LocalSignalsRuntime, Global);
	/// # }
	/// ```
	pub fn cell_cyclic_reactive_mut_with_runtime_in<'a, HandlerFnPin>(
		make_initial_value_and_on_subscribed_change_fn_pin: impl FnOnce(
			&SignalWeakDynCell<'a, T, SR, A>,
		) -> (T, HandlerFnPin),
		runtime: SR,
		alloc: A,
	) -> SignalRc<T, impl 'a + Sized + UnmanagedSignalCell<T, SR>, SR, A>
	where
		T: 'a,
		HandlerFnPin: 'a
			+ FnMut(
				&mut T,
				<SR::CallbackTableTypes as CallbackTableTypes>::SubscribedStatus,
			) -> Propagation,
		SR: 'a,
	{
		SignalRc {
			strong: Strong::pin_cyclic_in(
				|weak: &Weak<T, ReactiveCellMut<T, HandlerFnPin, SR>, SR, A>| {
					let (initial_value, on_subscribed_change_fn_pin) =
						make_initial_value_and_on_subscribed_change_fn_pin(&*ManuallyDrop::new(
							SignalWeakDynCell {
								weak: Weak { weak: weak.weak },
							},
						));
					ReactiveCellMut::with_runtime(
						initial_value,
						on_subscribed_change_fn_pin,
						runtime,
					)
				},
				alloc,
			),
		}
	}
}

pub(crate) struct Signal_<T: ?Sized, S: ?Sized, SR: SignalsRuntimeRef, A: StaticAllocator> {
	_phantom: PhantomData<(PhantomData<T>, SR)>,
	alloc: ManuallyDrop<A>,
	strong: Cell<usize>,
	weak: Cell<usize>,
	managed: UnsafeCell<ManuallyDrop<S>>,
}

pub(crate) struct Strong<
	T: ?Sized,
	S: ?Sized + UnmanagedSignal<T, SR>,
	SR: SignalsRuntimeRef,
	A: StaticAllocator,
> {
	strong: NonNull<Signal<T, S, SR, A>>,
}

pub(crate) struct Weak<
	T: ?Sized,
	S: ?Sized + UnmanagedSignal<T, SR>,
	SR: SignalsRuntimeRef,
	A: StaticAllocator,
> {
	weak: NonNull<Signal<T, S, SR, A>>,
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Strong<T, S, SR, A>
{
	pub(crate) fn pin_in(managed: S, alloc: A) -> Self
	where
		S: Sized,
	{
		let (mut ptr, alloc) = Box::into_non_null_with_allocator(Box::new_in(
			MaybeUninit::<Signal<T, S, SR, A>>::uninit(),
			alloc,
		));
		unsafe {
			//SAFETY: Allocated just above, initialised here.
			ptr.as_mut().write(Signal {
				inner: Signal_ {
					_phantom: PhantomData,
					strong: 1.into(),
					weak: 1.into(),
					alloc: ManuallyDrop::new(alloc),
					managed: UnsafeCell::new(ManuallyDrop::new(managed)),
				}
				.into(),
			});
			Self {
				strong: ptr.cast::<Signal<T, S, SR, A>>(),
			}
		}
	}
	pub(crate) fn pin_cyclic_in(constructor: impl FnOnce(&Weak<T, S, SR, A>) -> S, alloc: A) -> Self
	where
		S: Sized,
	{
		let weak: *const Signal<T, MaybeUninit<S>, SR> = Box::into_raw(Box::new(Signal {
			inner: Signal_ {
				_phantom: PhantomData,
				strong: 0.into(),
				weak: 1.into(),
				managed: UnsafeCell::new(ManuallyDrop::new(MaybeUninit::<S>::uninit())),
			}
			.into(),
		}))
		.cast_const();

		let weak = unsafe {
			(&mut *(*weak).inner().managed.get())
				.write(constructor(&*ManuallyDrop::new(Weak { weak: weak.cast() })));
			weak.cast::<Signal<T, S, SR>>()
		};

		(*ManuallyDrop::new(Self { strong: weak })).clone()
	}

	pub(crate) fn get(&self) -> &Signal<T, S, SR, A> {
		unsafe { self.strong.as_ref() }
	}

	pub(crate) unsafe fn unsafe_copy(&self) -> Self {
		Self {
			strong: self.strong,
		}
	}

	pub(crate) fn into_dyn<'a>(self) -> Strong<T, dyn 'a + UnmanagedSignal<T, SR>, SR, A>
	where
		S: 'a + Sized,
	{
		let this = ManuallyDrop::new(self);
		Strong {
			strong: this.strong,
		}
	}

	pub(crate) fn into_dyn_cell<'a>(self) -> Strong<T, dyn 'a + UnmanagedSignalCell<T, SR>, SR, A>
	where
		S: 'a + Sized + UnmanagedSignalCell<T, SR>,
	{
		let this = ManuallyDrop::new(self);
		Strong {
			strong: this.strong,
		}
	}
}

impl<'a, T: 'a + ?Sized, SR: 'a + SignalsRuntimeRef, A: StaticAllocator>
	Strong<T, dyn 'a + UnmanagedSignalCell<T, SR>, SR, A>
{
	pub(crate) fn into_read_only(self) -> Strong<T, dyn 'a + UnmanagedSignal<T, SR>, SR, A> {
		let this = ManuallyDrop::new(self);
		Strong {
			strong: this.strong,
		}
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> Deref
	for Strong<T, S, SR, A>
{
	type Target = Signal<T, S, SR, A>;

	fn deref(&self) -> &Self::Target {
		self.get()
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Borrow<Signal<T, S, SR, A>> for Strong<T, S, SR, A>
{
	fn borrow(&self) -> &Signal<T, S, SR, A> {
		self.get()
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Weak<T, S, SR, A>
{
	fn inner(&self) -> &Signal_<T, S, SR, A> {
		unsafe { self.weak.as_ref().inner.as_ref_unchecked() }
	}

	pub(crate) fn upgrade(&self) -> Option<Strong<T, S, SR, A>> {
		let strong = self.inner().strong.get();
		(strong > 0).then(|| {
			self.inner().strong.set(strong + 1);
			Strong { strong: self.weak }
		})
	}

	pub(crate) unsafe fn unsafe_copy(&self) -> Self {
		Self { weak: self.weak }
	}

	pub(crate) fn into_dyn<'a>(self) -> Weak<T, dyn 'a + UnmanagedSignal<T, SR>, SR, A>
	where
		S: 'a + Sized,
	{
		let this = ManuallyDrop::new(self);
		Weak { weak: this.weak }
	}

	pub(crate) fn into_dyn_cell<'a>(self) -> Weak<T, dyn 'a + UnmanagedSignalCell<T, SR>, SR, A>
	where
		S: 'a + Sized + UnmanagedSignalCell<T, SR>,
	{
		let this = ManuallyDrop::new(self);
		Weak { weak: this.weak }
	}
}

impl<'a, T: ?Sized, SR: SignalsRuntimeRef, A: StaticAllocator>
	Weak<T, dyn 'a + UnmanagedSignalCell<T, SR>, SR, A>
{
	pub(crate) fn into_read_only(self) -> Weak<T, dyn 'a + UnmanagedSignal<T, SR>, SR, A> {
		let this = ManuallyDrop::new(self);
		Weak { weak: this.weak }
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> Drop
	for Strong<T, S, SR, A>
{
	fn drop(&mut self) {
		let strong = &self.get().inner().strong;
		strong.update(|strong| strong - 1);
		if strong.get() == 0 {
			unsafe { ManuallyDrop::drop(&mut *self.get().inner().managed.get()) }
			drop(Weak { weak: self.strong });
		}
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> Drop
	for Weak<T, S, SR, A>
{
	fn drop(&mut self) {
		let inner = self.inner();
		let weak = &inner.weak;
		weak.update(|weak| weak - 1);
		if weak.get() == 0 {
			unsafe {
				//SAFETY: `alloc` is a `ManuallyDrop` inside `Signal_`,
				// so this correctly drops it just once as part of dropping the `Box`.
				drop(Box::from_non_null_in(
					self.weak,
					ManuallyDrop::into_inner(ptr::read(&inner.alloc)),
				));
			}
		}
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> ToOwned
	for Signal<T, S, SR, A>
{
	type Owned = SignalRc<T, S, SR, A>;

	fn to_owned(&self) -> Self::Owned {
		(*ManuallyDrop::new(SignalRc {
			strong: Strong {
				strong: NonNull::from_ref(self),
			},
		}))
		.clone()
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> Clone
	for Strong<T, S, SR, A>
{
	fn clone(&self) -> Self {
		let strong = &self.get().inner().strong;
		if strong.get() > usize::MAX / 2 {
			eprintln!("SignalRc overflow.");
			abort()
		}
		strong.update(|strong| strong + 1);
		Self {
			strong: self.strong,
		}
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> Clone
	for Weak<T, S, SR, A>
{
	fn clone(&self) -> Self {
		let weak = &self.inner().weak;
		if weak.get() > usize::MAX / 2 {
			eprintln!("SignalWeak overflow.");
			abort()
		}
		weak.update(|weak| weak + 1);
		Self { weak: self.weak }
	}
}

/// **Most application code should consume this.** Interface for movable signal handles that have an accessible value.
impl<T: ?Sized, S: ?Sized, SR: SignalsRuntimeRef, A: StaticAllocator> Signal<T, S, SR, A> {
	pub(crate) fn managed(&self) -> Pin<&S> {
		unsafe { Pin::new_unchecked(self.inner().managed.as_ref_unchecked()) }
	}
}

/// Adapters.
impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Signal<T, S, SR, A>
{
	/// Creates a new [`Subscription`] for this [`Signal`].
	///
	/// Where you consume an owned [`SignalRc`], prefer [`SignalRc::into_subscription`] to avoid some memory barriers.
	pub fn to_subscription(&self) -> Subscription<T, S, SR, A> {
		self.to_owned().into_subscription()
	}

	/// Creates a new [`SignalWeak`] for this [`Signal`].
	pub fn downgrade(&self) -> SignalWeak<T, S, SR, A> {
		(*ManuallyDrop::new(SignalWeak {
			weak: Weak {
				weak: NonNull::from_ref(self),
			},
		}))
		.clone()
	}

	/// Reborrows without the [`UnmanagedSignal`] `S` in the type signature.
	pub fn as_dyn<'a>(&self) -> &SignalDyn<'a, T, SR, A>
	where
		S: 'a + Sized,
	{
		self
	}

	/// Reborrows without the [`UnmanagedSignalCell`] `S` in the type signature.
	pub fn as_dyn_cell<'a>(&self) -> &SignalDynCell<'a, T, SR, A>
	where
		S: 'a + Sized + UnmanagedSignalCell<T, SR>,
	{
		self
	}

	/// Creates a new [`SignalRcDyn`] for this [`Signal`], without the [`UnmanagedSignal`] `S` in the type signature.
	pub fn to_dyn<'a>(&self) -> SignalRcDyn<'a, T, SR, A>
	where
		S: 'a + Sized,
	{
		self.to_owned().into_dyn()
	}

	/// Creates a new [`SignalRcDynCell`] for this [`Signal`], without the [`UnmanagedSignalCell`] `S` in the type signature.
	pub fn to_dyn_cell<'a>(&self) -> SignalRcDynCell<'a, T, SR, A>
	where
		S: 'a + Sized + UnmanagedSignalCell<T, SR>,
	{
		self.to_owned().into_dyn_cell()
	}
}

impl<T: ?Sized, S: UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Signal<T, S, SR, A>
{
	/// Reborrows with the [`UnmanagedSignalCell`] `S` replaced by an opaque [`UnmanagedSignal`] in the type signature.
	pub fn as_read_only<'a>(&self) -> &Signal<T, impl 'a + UnmanagedSignal<T, SR>, SR, A>
	where
		S: 'a + UnmanagedSignalCell<T, SR>,
	{
		self
	}

	/// Creates a new [`SignalRc`] for this [`Signal`], with the [`UnmanagedSignalCell`] `S` replaced by an opaque [`UnmanagedSignal`] in the type signature.
	pub fn to_read_only<'a>(&self) -> SignalRc<T, impl 'a + UnmanagedSignal<T, SR>, SR, A>
	where
		S: 'a + Sized + UnmanagedSignalCell<T, SR>,
	{
		self.to_owned()
	}
}

impl<'a, T: 'a + ?Sized, SR: 'a + SignalsRuntimeRef, A: StaticAllocator> SignalDynCell<'a, T, SR, A> {
	/// Reborrows while upcasting the reference, discarding mutation access.
	///
	/// Since 0.1.2.
	pub fn as_read_only(&self) -> &SignalDyn<'a, T, SR, A> {
		self
	}

	/// Creates a new [`SignalRcDyn`] for this [`SignalDynCell`], discarding mutation access.
	///
	/// Since 0.1.2.
	pub fn to_read_only(&self) -> SignalRcDyn<'a, T, SR, A> {
		self.as_read_only().to_owned()
	}
}

/// Value accessors.
impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Signal<T, S, SR, A>
{
	/// Records `self` as dependency without accessing the value.
	pub fn touch(&self) {
		self.managed().touch();
	}

	/// Records `self` as dependency and retrieves a copy of the value.
	///
	/// Prefer [`Signal::touch`] where possible.
	pub fn get(&self) -> T
	where
		T: Copy,
	{
		self.managed().get()
	}

	/// Records `self` as dependency and retrieves a clone of the value.
	///
	/// Prefer [`Signal::get`] where available.
	pub fn get_clone(&self) -> T
	where
		T: Clone,
	{
		self.managed().get_clone()
	}

	/// Records `self` as dependency and allows borrowing the value.
	pub fn read<'r>(&'r self) -> S::Read<'r>
	where
		S: Sized,
		T: 'r,
	{
		self.managed().read()
	}

	/// The same as [`Signal::read`], but dyn-compatible.
	///
	/// Prefer [`Signal::read`] where available.
	pub fn read_dyn<'r>(&'r self) -> Box<dyn 'r + Guard<T>>
	where
		T: 'r,
	{
		self.managed().read_dyn()
	}

	/// Clones this [`Signal`]'s [`SignalsRuntimeRef`].
	pub fn clone_runtime_ref(&self) -> SR
	where
		SR: Sized,
	{
		self.managed().clone_runtime_ref()
	}
}

/// [`Cell`](`core::cell::Cell`)-likes that announce changes to their values to a [`SignalsRuntimeRef`].
///
/// The "update" and "async" methods are non-dispatchable (meaning they can't be called on trait objects).
impl<T: ?Sized, S: ?Sized + UnmanagedSignalCell<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Signal<T, S, SR, A>
{
	/// Iff `new_value` differs from the current value, replaces it and signals dependents.
	///
	/// # Logic
	///
	/// This method **must not** block *indefinitely*.\
	/// This method **may** defer its effect.
	pub fn set_if_distinct(&self, new_value: T)
	where
		T: 'static + Sized + PartialEq,
	{
		self.managed().set_if_distinct(new_value);
	}

	/// Unconditionally replaces the current value with `new_value` and signals dependents.
	///
	/// Prefer [`.set_if_distinct(new_value)`](`Signal::set_if_distinct`) if halting propagation is acceptable.
	///
	/// # Logic
	///
	/// This method **must not** block *indefinitely*.\
	/// This method **may** defer its effect.
	pub fn set(&self, new_value: T)
	where
		T: 'static + Sized,
	{
		self.managed().set(new_value);
	}

	/// Modifies the current value using the given closure.
	///
	/// The closure decides whether to signal dependents.
	///
	/// # Logic
	///
	/// This method **must not** block *indefinitely*.\
	/// This method **may** defer its effect.
	pub fn update(&self, update: impl 'static + FnOnce(&mut T) -> Propagation)
	where
		S: Sized,
		T: 'static,
	{
		self.managed().update(update);
	}

	/// The same as [`update`](`Signal::update`), but dyn-compatible.
	pub fn update_dyn(&self, update: Box<dyn 'static + FnOnce(&mut T) -> Propagation>)
	where
		T: 'static,
	{
		self.managed().update_dyn(update);
	}

	/// Cheaply creates a [`Future`] that has the effect of [`set_if_distinct_eager`](`Signal::set_if_distinct_eager`) when polled.
	/// The [`Future`] *does not* hold a strong reference to the [`Signal`].
	pub fn set_if_distinct_async<'f>(
		&self,
		new_value: T,
	) -> private::DetachedFuture<'f, Result<Result<(), T>, T>>
	where
		T: 'f + Sized + PartialEq,
		S: 'f + Sized,
		SR: 'f,
	{
		let this = self.downgrade();
		private::DetachedFuture(
			Box::pin(async move {
				if let Some(this) = this.upgrade() {
					//FIXME: Likely <https://github.com/rust-lang/rust/issues/100013>.
					this.set_if_distinct_eager(new_value).boxed_local().await
				} else {
					Err(new_value)
				}
			}),
			PhantomPinned,
		)
	}

	/// Cheaply creates a [`Future`] that has the effect of [`replace_if_distinct_eager`](`Signal::replace_if_distinct_eager`) when polled.
	/// The [`Future`] *does not* hold a strong reference to the [`Signal`].
	pub fn replace_if_distinct_async<'f>(
		&self,
		new_value: T,
	) -> private::DetachedFuture<'f, Result<Result<T, T>, T>>
	where
		T: 'f + Sized + PartialEq,
		S: 'f + Sized,
		SR: 'f,
	{
		let this = self.downgrade();
		private::DetachedFuture(
			Box::pin(async move {
				if let Some(this) = this.upgrade() {
					//FIXME: Likely <https://github.com/rust-lang/rust/issues/100013>.
					this.replace_if_distinct_eager(new_value)
						.boxed_local()
						.await
				} else {
					Err(new_value)
				}
			}),
			PhantomPinned,
		)
	}

	/// Cheaply creates a [`Future`] that has the effect of [`set_eager`](`Signal::set_eager`) when polled.
	/// The [`Future`] *does not* hold a strong reference to the [`Signal`].
	pub fn set_async<'f>(&self, new_value: T) -> private::DetachedFuture<'f, Result<(), T>>
	where
		T: 'f + Sized,
		S: 'f + Sized,
		SR: 'f,
	{
		let this = self.downgrade();
		private::DetachedFuture(
			Box::pin(async move {
				if let Some(this) = this.upgrade() {
					//FIXME: Likely <https://github.com/rust-lang/rust/issues/100013>.
					this.set_eager(new_value).boxed_local().await
				} else {
					Err(new_value)
				}
			}),
			PhantomPinned,
		)
	}

	/// Cheaply creates a [`Future`] that has the effect of [`replace_eager`](`Signal::replace_eager`) when polled.
	/// The [`Future`] *does not* hold a strong reference to the [`Signal`].
	pub fn replace_async<'f>(&self, new_value: T) -> private::DetachedFuture<'f, Result<T, T>>
	where
		T: 'f + Sized,
		S: 'f + Sized,
		SR: 'f,
	{
		let this = self.downgrade();
		private::DetachedFuture(
			Box::pin(async move {
				if let Some(this) = this.upgrade() {
					//FIXME: Likely <https://github.com/rust-lang/rust/issues/100013>.
					this.replace_eager(new_value).boxed_local().await
				} else {
					Err(new_value)
				}
			}),
			PhantomPinned,
		)
	}

	/// Cheaply creates a [`Future`] that has the effect of [`update_eager`](`Signal::update_eager`) when polled.
	/// The [`Future`] *does not* hold a strong reference to the [`Signal`].
	pub fn update_async<'f, U: 'f, F: 'f + FnOnce(&mut T) -> (Propagation, U)>(
		&self,
		update: F,
	) -> private::DetachedFuture<'f, Result<U, F>>
	where
		T: 'f,
		S: 'f + Sized,
		SR: 'f,
	{
		let this = self.downgrade();
		private::DetachedFuture(
			Box::pin(async move {
				if let Some(this) = this.upgrade() {
					//FIXME: Likely <https://github.com/rust-lang/rust/issues/100013>.
					this.update_eager(update).boxed_local().await
				} else {
					Err(update)
				}
			}),
			PhantomPinned,
		)
	}

	/// Cheaply creates a [`Future`] that has the effect of [`set_if_distinct_eager`](`Signal::set_if_distinct_eager`) when polled.
	/// The [`Future`] *does not* hold a strong reference to the [`Signal`].
	///
	/// Prefer [`set_if_distinct_async`](`Signal::set_if_distinct_async`) where possible.
	pub fn set_if_distinct_async_dyn<'f>(
		&self,
		new_value: T,
	) -> Box<dyn 'f + Future<Output = Result<Result<(), T>, T>>>
	where
		T: 'f + Sized + PartialEq,
	{
		let this = self.downgrade();
		let f = Box::new(async move {
			if let Some(this) = this.upgrade() {
				//FIXME: Likely <https://github.com/rust-lang/rust/issues/100013>.
				this.set_if_distinct_eager_dyn(new_value)
					.conv::<Pin<Box<_>>>()
					.await
			} else {
				Err(new_value)
			}
		});

		unsafe {
			//SAFETY: Lifetime extension. The closure cannot be called after `*self.source_cell`
			//        is dropped, because dropping the `RawSignal` implicitly purges the ID.
			mem::transmute::<
				Box<dyn '_ + Future<Output = Result<Result<(), T>, T>>>,
				Box<dyn 'f + Future<Output = Result<Result<(), T>, T>>>,
			>(f)
		}
	}

	/// Cheaply creates a [`Future`] that has the effect of [`replace_if_distinct_eager`](`Signal::replace_if_distinct_eager`) when polled.
	/// The [`Future`] *does not* hold a strong reference to the [`Signal`].
	///
	/// Prefer [`replace_if_distinct_async`](`Signal::replace_if_distinct_async`) where possible.
	pub fn replace_if_distinct_async_dyn<'f>(
		&self,
		new_value: T,
	) -> Box<dyn 'f + Future<Output = Result<Result<T, T>, T>>>
	where
		T: 'f + Sized + PartialEq,
	{
		let this = self.downgrade();
		let f = Box::new(async move {
			if let Some(this) = this.upgrade() {
				//FIXME: Likely <https://github.com/rust-lang/rust/issues/100013>.
				this.replace_if_distinct_eager_dyn(new_value)
					.conv::<Pin<Box<_>>>()
					.await
			} else {
				Err(new_value)
			}
		});

		unsafe {
			//SAFETY: Lifetime extension. The closure cannot be called after `*self.source_cell`
			//        is dropped, because dropping the `RawSignal` implicitly purges the ID.
			mem::transmute::<
				Box<dyn '_ + Future<Output = Result<Result<T, T>, T>>>,
				Box<dyn 'f + Future<Output = Result<Result<T, T>, T>>>,
			>(f)
		}
	}

	/// Cheaply creates a [`Future`] that has the effect of [`set_eager`](`Signal::set_eager`) when polled.
	/// The [`Future`] *does not* hold a strong reference to the [`Signal`].
	///
	/// Prefer [`set_async`](`Signal::set_async`) where possible.
	pub fn set_async_dyn<'f>(&self, new_value: T) -> Box<dyn 'f + Future<Output = Result<(), T>>>
	where
		T: 'f + Sized,
	{
		let this = self.downgrade();
		let f = Box::new(async move {
			if let Some(this) = this.upgrade() {
				//FIXME: Likely <https://github.com/rust-lang/rust/issues/100013>.
				this.set_eager_dyn(new_value).conv::<Pin<Box<_>>>().await
			} else {
				Err(new_value)
			}
		});

		unsafe {
			//SAFETY: Lifetime extension. The closure cannot be called after `*self.source_cell`
			//        is dropped, because dropping the `RawSignal` implicitly purges the ID.
			mem::transmute::<
				Box<dyn '_ + Future<Output = Result<(), T>>>,
				Box<dyn 'f + Future<Output = Result<(), T>>>,
			>(f)
		}
	}

	/// Cheaply creates a [`Future`] that has the effect of [`replace_eager`](`Signal::replace_eager`) when polled.
	/// The [`Future`] *does not* hold a strong reference to the [`Signal`].
	///
	/// Prefer [`replace_async`](`Signal::replace_async`) where possible.
	pub fn replace_async_dyn<'f>(&self, new_value: T) -> Box<dyn 'f + Future<Output = Result<T, T>>>
	where
		T: 'f + Sized,
	{
		let this = self.downgrade();
		let f = Box::new(async move {
			if let Some(this) = this.upgrade() {
				//FIXME: Likely <https://github.com/rust-lang/rust/issues/100013>.
				this.replace_eager_dyn(new_value)
					.conv::<Pin<Box<_>>>()
					.await
			} else {
				Err(new_value)
			}
		});

		unsafe {
			//SAFETY: Lifetime extension. The closure cannot be called after `*self.source_cell`
			//        is dropped, because dropping the `RawSignal` implicitly purges the ID.
			mem::transmute::<
				Box<dyn '_ + Future<Output = Result<T, T>>>,
				Box<dyn 'f + Future<Output = Result<T, T>>>,
			>(f)
		}
	}

	/// Cheaply creates a [`Future`] that has the effect of [`update_eager`](`Signal::update_eager`) when polled.
	/// The [`Future`] *does not* hold a strong reference to the [`Signal`].
	///
	/// Prefer [`update_async`](`Signal::update_async`) where possible.
	pub fn update_async_dyn<'f>(
		&self,
		update: Box<dyn 'f + FnOnce(&mut T) -> Propagation>,
	) -> Box<dyn 'f + Future<Output = Result<(), Box<dyn 'f + FnOnce(&mut T) -> Propagation>>>>
	where
		T: 'f,
	{
		let this = self.downgrade();
		let f = Box::new(async move {
			if let Some(this) = this.upgrade() {
				let f: Pin<Box<_>> = this.update_eager_dyn(update).into();
				f.await
			} else {
				Err(update)
			}
		});

		unsafe {
			//SAFETY: Lifetime extension. The closure cannot be called after `*self.source_cell`
			//        is dropped, because dropping the `RawSignal` implicitly purges the ID.
			mem::transmute::<
				Box<
					dyn '_
						+ Future<Output = Result<(), Box<dyn 'f + FnOnce(&mut T) -> Propagation>>>,
				>,
				Box<
					dyn 'f
						+ Future<Output = Result<(), Box<dyn 'f + FnOnce(&mut T) -> Propagation>>>,
				>,
			>(f)
		}
	}

	/// Iff `new_value` differs from the current value, overwrites it and signals dependents.
	///
	/// # Returns
	///
	/// [`Ok`], or [`Err(new_value)`](`Err`) iff not replaced.
	///
	/// # Panics
	///
	/// The returned [`Future`] **may** panic if polled in signal callbacks.
	///
	/// # Logic
	///
	/// This method **must not** block *indefinitely*.\
	/// This method **should** schedule its effect even if the returned [`Future`] is not polled.\
	/// This method **should** cancel its effect when the returned [`Future`] is dropped.\
	/// The returned [`Future`] **may** return [`Pending`](`core::task::Poll::Pending`) indefinitely iff polled in signal callbacks.
	///
	/// Don't `.await` the returned [`Future`] in signal callbacks!
	pub fn set_if_distinct_eager<'f>(&self, new_value: T) -> S::SetIfDistinctEager<'f>
	where
		S: 'f + Sized,
		T: 'f + Sized + PartialEq,
	{
		self.managed().set_if_distinct_eager(new_value)
	}

	/// Iff `new_value` differs from the current value, replaces it and signals dependents.
	///
	/// # Returns
	///
	/// [`Ok`] with the previous value, or [`Err(new_value)`](`Err`) iff not replaced.
	///
	/// # Panics
	///
	/// The returned [`Future`] **may** panic if polled in signal callbacks.
	///
	/// # Logic
	///
	/// This method **must not** block *indefinitely*.\
	/// This method **should** schedule its effect even if the returned [`Future`] is not polled.\
	/// This method **should** cancel its effect when the returned [`Future`] is dropped.\
	/// The returned [`Future`] **may** return [`Pending`](`core::task::Poll::Pending`) indefinitely iff polled in signal callbacks.
	///
	/// Don't `.await` the returned [`Future`] in signal callbacks!
	pub fn replace_if_distinct_eager<'f>(&self, new_value: T) -> S::ReplaceIfDistinctEager<'f>
	where
		S: 'f + Sized,
		T: 'f + Sized + PartialEq,
	{
		self.managed().replace_if_distinct_eager(new_value)
	}

	/// Unconditionally overwrites the current value with `new_value` and signals dependents.
	///
	/// # Returns
	///
	/// [`Ok`], or [`Err(new_value)`](`Err`) iff not overwritten.
	///
	/// # Panics
	///
	/// The returned [`Future`] **may** panic if polled in signal callbacks.
	///
	/// # Logic
	///
	/// This method **must not** block *indefinitely*.\
	/// This method **should** schedule its effect even if the returned [`Future`] is not polled.\
	/// This method **should** cancel its effect when the returned [`Future`] is dropped.\
	/// The returned [`Future`] **may** return [`Pending`](`core::task::Poll::Pending`) indefinitely iff polled in signal callbacks.
	///
	/// Don't `.await` the returned [`Future`] in signal callbacks!
	pub fn set_eager<'f>(&self, new_value: T) -> S::SetEager<'f>
	where
		S: 'f + Sized,
		T: 'f + Sized,
	{
		self.managed().set_eager(new_value)
	}

	/// Unconditionally replaces the current value with `new_value` and signals dependents.
	///
	/// # Returns
	///
	/// The previous value.
	///
	/// # Panics
	///
	/// The returned [`Future`] **may** panic if polled in signal callbacks.
	///
	/// # Logic
	///
	/// This method **must not** block *indefinitely*.\
	/// This method **should** schedule its effect even if the returned [`Future`] is not polled.\
	/// This method **should** cancel its effect when the returned [`Future`] is dropped.\
	/// The returned [`Future`] **may** return [`Pending`](`core::task::Poll::Pending`) indefinitely iff polled in signal callbacks.
	///
	/// Don't `.await` the returned [`Future`] in signal callbacks!
	pub fn replace_eager<'f>(&self, new_value: T) -> S::ReplaceEager<'f>
	where
		S: 'f + Sized,
		T: 'f + Sized,
	{
		self.managed().replace_eager(new_value)
	}

	/// Modifies the current value using the given closure.
	///
	/// The closure decides whether to signal dependents.
	///
	/// # Returns
	///
	/// The `U` returned by `update`.
	///
	/// # Panics
	///
	/// The returned [`Future`] **may** panic if polled in signal callbacks.
	///
	/// # Logic
	///
	/// This method **must not** block *indefinitely*.\
	/// This method **should** schedule its effect even if the returned [`Future`] is not polled.\
	/// This method **should** cancel its effect when the returned [`Future`] is dropped.\
	/// The returned [`Future`] **may** return [`Pending`](`core::task::Poll::Pending`) indefinitely iff polled in signal callbacks.
	///
	/// Don't `.await` the returned [`Future`] in signal callbacks!
	pub fn update_eager<'f, U, F: 'f + FnOnce(&mut T) -> (Propagation, U)>(
		&self,
		update: F,
	) -> S::UpdateEager<'f, U, F>
	where
		S: 'f + Sized,
	{
		self.managed().update_eager(update)
	}

	/// The same as [`set_if_distinct_eager`](`Signal::set_if_distinct_eager`), but dyn-compatible.
	pub fn set_if_distinct_eager_dyn<'f>(
		&self,
		new_value: T,
	) -> Box<dyn 'f + Future<Output = Result<Result<(), T>, T>>>
	where
		T: 'f + Sized + PartialEq,
	{
		self.managed().set_if_distinct_eager_dyn(new_value)
	}

	/// The same as [`replace_if_distinct_eager`](`Signal::replace_if_distinct_eager`), but dyn-compatible.
	pub fn replace_if_distinct_eager_dyn<'f>(
		&self,
		new_value: T,
	) -> Box<dyn 'f + Future<Output = Result<Result<T, T>, T>>>
	where
		T: 'f + Sized + PartialEq,
	{
		self.managed().replace_if_distinct_eager_dyn(new_value)
	}

	/// The same as [`set_eager`](`Signal::set_eager`), but dyn-compatible.
	pub fn set_eager_dyn<'f>(&self, new_value: T) -> Box<dyn 'f + Future<Output = Result<(), T>>>
	where
		T: 'f + Sized,
	{
		self.managed().set_eager_dyn(new_value)
	}

	/// The same as [`replace_eager`](`Signal::replace_eager`), but dyn-compatible.
	pub fn replace_eager_dyn<'f>(&self, new_value: T) -> Box<dyn 'f + Future<Output = Result<T, T>>>
	where
		T: 'f + Sized,
	{
		self.managed().replace_eager_dyn(new_value)
	}

	/// The same as [`update_eager`](`Signal::update_eager`), but dyn-compatible.
	pub fn update_eager_dyn<'f>(
		&self,
		update: Box<dyn 'f + FnOnce(&mut T) -> Propagation>,
	) -> Box<dyn 'f + Future<Output = Result<(), Box<dyn 'f + FnOnce(&mut T) -> Propagation>>>>
	where
		T: 'f,
	{
		self.managed().update_eager_dyn(update)
	}

	/// Iff `new_value` differs from the current value, overwrites it and signals dependents.
	///
	/// # Returns
	///
	/// [`Ok`], or [`Err(new_value)`](`Err`) iff not replaced.
	///
	/// # Panics
	///
	/// This method **may** panic if called in signal callbacks.
	///
	/// # Logic
	///
	/// This method **may** block *indefinitely* iff called in signal callbacks.
	pub fn set_if_distinct_blocking(&self, new_value: T) -> Result<(), T>
	where
		T: Sized + PartialEq,
	{
		self.managed().set_if_distinct_blocking(new_value)
	}

	/// Iff `new_value` differs from the current value, replaces it and signals dependents.
	///
	/// # Returns
	///
	/// [`Ok`] with the previous value, or [`Err(new_value)`](`Err`) iff not replaced.
	///
	/// # Panics
	///
	/// This method **may** panic if called in signal callbacks.
	///
	/// # Logic
	///
	/// This method **may** block *indefinitely* iff called in signal callbacks.
	pub fn replace_if_distinct_blocking(&self, new_value: T) -> Result<T, T>
	where
		T: Sized + PartialEq,
	{
		self.managed().replace_if_distinct_blocking(new_value)
	}

	/// Unconditionally overwrites the current value with `new_value` and signals dependents.
	///
	/// # Panics
	///
	/// This method **may** panic if called in signal callbacks.
	///
	/// # Logic
	///
	/// This method **may** block *indefinitely* iff called in signal callbacks.
	pub fn set_blocking(&self, new_value: T)
	where
		T: Sized,
	{
		self.managed().set_blocking(new_value);
	}

	/// Unconditionally replaces the current value with `new_value` and signals dependents.
	///
	/// # Returns
	///
	/// The previous value.
	///
	/// # Panics
	///
	/// This method **may** panic if called in signal callbacks.
	///
	/// # Logic
	///
	/// This method **may** block *indefinitely* iff called in signal callbacks.
	pub fn replace_blocking(&self, new_value: T) -> T
	where
		T: Sized,
	{
		self.managed().replace_blocking(new_value)
	}

	/// Modifies the current value using the given closure.
	///
	/// The closure decides whether to signal dependents.
	///
	/// # Returns
	///
	/// The `U` returned by `update`.
	///
	/// # Panics
	///
	/// This method **may** panic if called in signal callbacks.
	///
	/// # Logic
	///
	/// This method **may** block *indefinitely* iff called in signal callbacks.
	pub fn update_blocking<U>(&self, update: impl FnOnce(&mut T) -> (Propagation, U)) -> U
	where
		S: Sized,
	{
		self.managed().update_blocking(update)
	}

	/// The same as [`update_blocking`](`Signal::update_blocking`), but dyn-compatible.
	pub fn update_blocking_dyn(&self, update: Box<dyn '_ + FnOnce(&mut T) -> Propagation>) {
		self.managed().update_blocking_dyn(update);
	}
}

/// Duplicated to avoid identities.
mod private {
	use std::{
		future::Future,
		marker::PhantomPinned,
		pin::Pin,
		task::{Context, Poll},
	};

	use futures_lite::FutureExt;
	use pin_project::pin_project;

	#[must_use = "Async futures have no effect iff dropped before polling (and may cancel their effect iff dropped)."]
	#[pin_project]
	pub struct DetachedFuture<'f, Output: 'f>(
		pub(super) Pin<Box<dyn 'f + Future<Output = Output>>>,
		#[pin] pub(super) PhantomPinned,
	);

	impl<'f, Output: 'f> Future for DetachedFuture<'f, Output> {
		type Output = Output;

		fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
			self.project().0.poll(cx)
		}
	}
}
