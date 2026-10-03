use std::{
	alloc::{Allocator, Global},
	borrow::Borrow,
	fmt::{self, Debug, Formatter},
	future::Future,
	mem::{ManuallyDrop, MaybeUninit},
	ops::Deref,
	pin::Pin,
	ptr,
};

use futures_channel::oneshot;
use isoprenoid_unsend::runtime::{Propagation, SignalsRuntimeRef};
use pin_project::pin_project;

use crate::{
	opaque::Opaque,
	signal::Strong,
	signals_helper,
	traits::{UnmanagedSignal, UnmanagedSignalCell},
	unmanaged::{computed, folded, reduced},
	Guard, Signal, SignalRc,
};

/// [`Subscription`] after type-erasure.
pub type SubscriptionDyn<'a, T, SR, A = Global> =
	Subscription<T, dyn 'a + UnmanagedSignal<T, SR>, SR, A>;

/// [`Subscription`] after cell-type-erasure.
pub type SubscriptionDynCell<'a, T, SR, A = Global> =
	Subscription<T, dyn 'a + UnmanagedSignalCell<T, SR>, SR, A>;

/// Intrinsically-subscribing version of [`SignalRc`].\
/// Can be directly constructed but also converted to and from that type.
#[must_use = "Subscriptions are undone when dropped."]
pub struct Subscription<
	T: ?Sized,
	S: ?Sized + UnmanagedSignal<T, SR>,
	SR: SignalsRuntimeRef,
	A: StaticAllocator = Global,
> {
	pub(crate) subscribed: ManuallyDrop<Strong<T, S, SR, A>>,
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> Deref
	for Subscription<T, S, SR, A>
{
	type Target = Signal<T, S, SR, A>;

	fn deref(&self) -> &Self::Target {
		&self.subscribed
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Borrow<Signal<T, S, SR, A>> for Subscription<T, S, SR, A>
{
	fn borrow(&self) -> &Signal<T, S, SR, A> {
		self.subscribed.borrow()
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> Debug
	for Subscription<T, S, SR, A>
where
	T: Debug,
{
	fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
		self.subscribed.clone_runtime_ref().run_detached(|| {
			f.debug_struct("SubscriptionSR")
				.field("(value)", &&**self.subscribed.read_dyn())
				.finish_non_exhaustive()
		})
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> Drop
	for Subscription<T, S, SR, A>
{
	fn drop(&mut self) {
		//FIXME: This has the right semantics of skipping `.unsubscribe()` when exclusive,
		//       but almost certainly isn't optimised well.
		let weak = self.subscribed.downgrade();
		unsafe {
			// SAFETY: Dropped only once, here.
			ManuallyDrop::drop(&mut self.subscribed);
		}
		if let Some(strong) = weak.upgrade() {
			// The managed `Signal` wasn't exclusive (so it wasn't purged from the signals runtime),
			// so decrement its subscription count.
			strong.managed().unsubscribe();
		}
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator> Clone
	for Subscription<T, S, SR, A>
{
	fn clone(&self) -> Self {
		self.subscribed.managed().subscribe();
		Self {
			subscribed: self.subscribed.clone(),
		}
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef> Subscription<T, S, SR> {
	/// Constructs a new [`Subscription`] from the given [`UnmanagedSignal`].
	///
	/// Subscribes to it intrinsically in the process.
	pub fn new(unmanaged: S) -> Self
	where
		S: Sized,
	{
		Self::new_in(unmanaged, Global)
	}
}

impl<T: ?Sized, S: ?Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Subscription<T, S, SR, A>
{
	/// Constructs a new [`Subscription`] from the given [`UnmanagedSignal`].
	///
	/// Subscribes to it intrinsically in the process.
	pub fn new_in(unmanaged: S, alloc: A) -> Self
	where
		S: Sized,
	{
		unmanaged.clone_runtime_ref().run_detached(|| {
			let strong = Strong::pin_in(unmanaged, alloc);
			strong.managed().subscribe();
			// Important: Wrap only after subscribing succeeds!
			//            If there's a panic, we still want to release the `Strong` but without calling `.unsubscribe()`.
			//            (Technically the `<Self as Drop>::drop` also avoids this, but that's extra work anyway.)
			Self {
				subscribed: ManuallyDrop::new(strong),
			}
		})
	}

	/// Unsubscribes the [`Subscription`], turning it into a [`SignalRc`] in the process.
	///
	/// The underlying [`Signal`] may remain subscribed-to due to other subscriptions.
	#[must_use = "Use `drop(self)` instead of converting first. Dropping directly can skip signal refreshes caused by `Propagation::FlushOut`."]
	pub fn unsubscribe(self) -> SignalRc<T, S, SR, A> {
		//FIXME: This could avoid refcounting up and down and at least some of the associated memory barriers.
		SignalRc {
			strong: (*self.subscribed).clone(),
		}
	} // Implicit drop(self) unsubscribes.
}

impl<T: ?Sized, S: Sized + UnmanagedSignal<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Subscription<T, S, SR, A>
{
	/// Erases the (generally opaque) type parameter `S`, allowing the [`Subscription`] to
	/// be stored easily.
	pub fn into_dyn<'a>(self) -> SubscriptionDyn<'a, T, SR, A>
	where
		T: 'a,
		S: 'a,
		SR: 'a,
	{
		unsafe {
			let this = ManuallyDrop::new(self);
			SubscriptionDyn {
				subscribed: ManuallyDrop::new(this.subscribed.unsafe_copy().into_dyn()),
			}
		}
	}

	/// Erases the (generally opaque) type parameter `S`, allowing the
	/// cell-[`Subscription`] to be stored easily.
	pub fn into_dyn_cell<'a>(self) -> SubscriptionDynCell<'a, T, SR, A>
	where
		T: 'a,
		S: 'a + UnmanagedSignalCell<T, SR>,
		SR: 'a,
	{
		unsafe {
			let this = ManuallyDrop::new(self);
			SubscriptionDynCell {
				subscribed: ManuallyDrop::new(this.subscribed.unsafe_copy().into_dyn_cell()),
			}
		}
	}
}

impl<T: ?Sized, S: Sized + UnmanagedSignalCell<T, SR>, SR: SignalsRuntimeRef, A: StaticAllocator>
	Subscription<T, S, SR, A>
{
	/// Obscures the cell API, allowing only reads and subscriptions.
	pub fn into_read_only<'a>(self) -> Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR, A>
	where
		S: 'a,
	{
		unsafe {
			//SAFETY: Prevents dropping of the original `Weak`,
			//        so that the net count doesn't change.
			let this = ManuallyDrop::new(self);
			Subscription {
				subscribed: ManuallyDrop::new(this.subscribed.unsafe_copy()),
			}
		}
	}
}

impl<'a, T: 'a + ?Sized, SR: 'a + SignalsRuntimeRef, A: StaticAllocator>
	SubscriptionDynCell<'a, T, SR, A>
{
	/// Obscures the cell API, allowing only reads and subscriptions.
	///
	/// Since 0.1.2.
	pub fn into_read_only(self) -> SubscriptionDyn<'a, T, SR, A> {
		unsafe {
			//SAFETY: Prevents dropping of the original `Weak`,
			//        so that the net count doesn't change.
			let this = ManuallyDrop::new(self);
			Subscription {
				subscribed: ManuallyDrop::new(this.subscribed.unsafe_copy().into_read_only()),
			}
		}
	}
}

/// Secondary constructors.
///
/// # Omissions
///
/// The "uncached" and "distinct" versions of [`computed`](`computed()`) are
/// intentionally not wrapped here, as their behaviour may be unexpected at first glance.
///
/// You can still easily construct them as [`SignalRc`] and subscribe afterwards:
///
/// ```
/// # {
/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
/// use flourish_unsend::LocalSignalsRuntime;
///
/// type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
///
/// // The closure runs once on subscription, but not to refresh `sub`!
/// // It re-runs with each access of its value through `SourcePin`, instead.
/// let sub_uncached = Signal::computed_uncached(|| ()).into_subscription();
///
/// // The closure re-runs on each refresh, even if the inputs are equal!
/// // However, dependent signals are only invalidated if the result changed.
/// let sub_distinct = Signal::distinct(|| ()).into_subscription();
/// # }
/// ```
impl<T: ?Sized, SR: SignalsRuntimeRef> Subscription<T, Opaque, SR> {
	/// A simple cached computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// # type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	/// # type Subscription<T, S> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime>;
	/// # let input = Signal::cell(1);
	/// Subscription::computed(|| input.get() + 1);
	/// # }
	/// ```
	///
	/// Wraps [`computed`](`computed()`).
	pub fn computed<'a>(
		fn_pin: impl 'a + FnMut() -> T,
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Subscription::new(computed(fn_pin, SR::default()))
	}

	/// A simple cached computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Signal, Subscription};
	/// # let input = Signal::cell_with_runtime(1, LocalSignalsRuntime);
	/// Subscription::computed_with_runtime(|| input.get() + 1, input.clone_runtime_ref());
	/// # }
	/// ```
	///
	/// Wraps [`computed`](`computed()`).
	pub fn computed_with_runtime<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		runtime: SR,
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		Subscription::new(computed(fn_pin, runtime))
	}

	/// The closure mutates the value and returns a [`Propagation`].
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// # type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	/// # type Subscription<T, S> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime>;
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// # let input = Signal::cell(Container);
	/// Subscription::folded(Container::default(), move |value| {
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
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Subscription::new(folded(init, fold_fn_pin, SR::default()))
	}

	/// The closure mutates the value and returns a [`Propagation`].
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal, Subscription};
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// # let input = Signal::cell_with_runtime(Container, LocalSignalsRuntime);
	/// Subscription::folded_with_runtime(Container::default(), |value| {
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
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		Subscription::new(folded(init, fold_fn_pin, runtime))
	}

	/// `select_fn_pin` computes each value.
	/// `reduce_fn_pin` updates the current value with the next and returns a [`Propagation`].
	/// Dependencies are detected across both closures.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// # type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	/// type Subscription<T, S> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime>;
	///
	/// # let input = Signal::cell(1);
	/// let lowest_settled = Subscription::reduced(
	/// 	|| input.get(),
	/// 	|value, next| if next < *value {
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
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Subscription::new(reduced(select_fn_pin, reduce_fn_pin, SR::default()))
	}

	/// `select_fn_pin` computes each value.
	/// `reduce_fn_pin` updates the current value with the next and returns a [`Propagation`].
	/// Dependencies are detected across both closures.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal, Subscription};
	/// # let input = Signal::cell_with_runtime(1, LocalSignalsRuntime);
	/// let lowest_settled = Subscription::reduced_with_runtime(
	/// 	|| input.get(),
	/// 	|value, next| if next < *value {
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
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		Subscription::new(reduced(select_fn_pin, reduce_fn_pin, runtime))
	}

	/// When awaited, subscribes to the given expressions but only returns [`Poll::Ready`](`core::task::Poll::Ready`)
	/// once `predicate_fn_pin` returns `true`.
	///
	/// Note that dependencies of `predicate_fn_pin` are tracked separately and
	/// do not cause `select_fn_pin` to re-run.
	///
	/// How to erase the closure types:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// # type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	/// type Subscription<T, S> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime>;
	/// type SubscriptionDyn<'a, T> = flourish_unsend::SubscriptionDyn<'a, T, LocalSignalsRuntime>;
	///
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell(Value);
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<_>>> = pin!(async {
	/// 	Subscription::skipped_while(|| input.get(), |_| true).await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// It's fine to [`unsubscribe`](`Subscription::unsubscribe`):
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// # type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	/// type Subscription<T, S> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime>;
	/// type SignalRcDyn<'a, T> = flourish_unsend::SignalRcDyn<'a, T, LocalSignalsRuntime>;
	///
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell(Value);
	/// let f: Pin<&dyn Future<Output = SignalRcDyn<_>>> = pin!(async {
	/// 	Subscription::skipped_while(|| input.get(), |_| true).await.unsubscribe().into_dyn()
	/// });
	/// # }
	/// ```
	pub fn skipped_while<'f, 'a: 'f>(
		select_fn_pin: impl 'a + FnMut() -> T,
		predicate_fn_pin: impl 'f + FnMut(&T) -> bool,
	) -> impl 'f + Future<Output = Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR>>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Self::skipped_while_with_runtime(select_fn_pin, predicate_fn_pin, SR::default())
	}

	/// When awaited, subscribes to the given expressions but only returns [`Poll::Ready`](`core::task::Poll::Ready`)
	/// once `predicate_fn_pin` returns `true`.
	///
	/// Note that dependencies of `predicate_fn_pin` are tracked separately and
	/// do not cause `select_fn_pin` to re-run.
	///
	/// How to erase the closure types:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::{LocalSignalsRuntime, Subscription, SubscriptionDyn};
	/// # type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell(Value);
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<_, _>>> = pin!(async {
	/// 	Subscription::skipped_while_with_runtime(|| input.get(), |_| true, LocalSignalsRuntime)
	/// 		.await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// It's fine to [`unsubscribe`](`Subscription::unsubscribe`):
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::{LocalSignalsRuntime, Subscription, SignalRcDyn};
	/// # type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell(Value);
	/// let f: Pin<&dyn Future<Output = SignalRcDyn<_, _>>> = pin!(async {
	/// 	Subscription::skipped_while_with_runtime(|| input.get(), |_| true, LocalSignalsRuntime)
	/// 		.await.unsubscribe().into_dyn()
	/// });
	/// # }
	/// ```
	pub async fn skipped_while_with_runtime<'f, 'a: 'f>(
		select_fn_pin: impl 'a + FnMut() -> T,
		mut predicate_fn_pin: impl 'f + FnMut(&T) -> bool,
		runtime: SR,
	) -> Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		let sub = Subscription::computed_with_runtime(select_fn_pin, runtime.clone());
		{
			let (notify_ready, ready) = oneshot::channel();
			let mut notify = Some(notify_ready);
			signals_helper! {
				let effect = effect_with_runtime!({
					let sub = &sub;
					move || {
						if !predicate_fn_pin(&**sub.read_dyn()) {
							notify.take().expect("Reached only once.").send(()).expect("Iff cancelled, then together.");
						}
					}
				}, drop, runtime);
			}
			ready.await.expect("Iff cancelled, then together.");
		}
		sub
	}

	/// When awaited, subscribes to its inputs (from both closures) and resolves to a
	/// [`Subscription`] that settles only to values for which `predicate_fn_pin` returns `true`.
	///
	/// Dependencies are tracked together for both closures.
	///
	/// How to erase the closure types:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// # type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	/// type Subscription<T, S> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime>;
	/// type SubscriptionDyn<'a, T> = flourish_unsend::SubscriptionDyn<'a, T, LocalSignalsRuntime>;
	///
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell(Value);
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<_>>> = pin!(async {
	/// 	Subscription::filtered(|| input.get(), |_| false).await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// Note that the constructed [`Signal`] will generally not observe inputs while [`unsubscribe`](`Subscription::unsubscribe`)d!
	pub fn filtered<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		predicate_fn_pin: impl 'a + FnMut(&T) -> bool,
	) -> impl 'a + Future<Output = Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR>>
	where
		T: 'a + Copy,
		SR: 'a + Default,
	{
		Self::filtered_with_runtime(fn_pin, predicate_fn_pin, SR::default())
	}

	/// When awaited, subscribes to its inputs (from both closures) and resolves to a
	/// [`Subscription`] that settles only to values for which `predicate_fn_pin` returns `true`.
	///
	/// Dependencies are tracked together for both closures.
	///
	/// How to erase the closure types:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::{LocalSignalsRuntime, Subscription, SubscriptionDyn};
	/// # type Signal<T, S> = flourish_unsend::Signal<T, S, LocalSignalsRuntime>;
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell(Value);
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<_, _>>> = pin!(async {
	/// 	Subscription::filtered_with_runtime(|| input.get(), |_| false, LocalSignalsRuntime)
	/// 		.await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// Note that the constructed [`Signal`] will generally not observe inputs while [`unsubscribe`](`Subscription::unsubscribe`)d!
	pub async fn filtered_with_runtime<'a>(
		mut fn_pin: impl 'a + FnMut() -> T,
		mut predicate_fn_pin: impl 'a + FnMut(&T) -> bool,
		runtime: SR,
	) -> Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Copy,
		SR: 'a,
	{
		let (notify_initialized, initialized) = oneshot::channel();
		let mut notify_initialized = Some(notify_initialized);
		let sub = Subscription::folded_with_runtime(
			MaybeUninit::uninit(),
			{
				move |value| {
					let next = fn_pin();
					if predicate_fn_pin(&next) {
						match notify_initialized.take() {
							None => {
								*unsafe { value.assume_init_mut() } = next;
							}
							Some(notify_initialized) => {
								value.write(next);
								notify_initialized
									.send(())
									.expect("Iff cancelled, then together.");
							}
						}
						Propagation::Propagate
					} else {
						Propagation::Halt
					}
				}
			},
			runtime,
		);
		initialized.await.expect("Iff cancelled, then together.");

		unsafe { assume_init_subscription(sub) }
	}

	/// When awaited, subscribes to its inputs and resolves to a [`Subscription`] that
	/// settles only to payloads of [`Some`] variants returned by `fn_pin`.
	///
	/// How to erase the closure type:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// type Subscription<T, S> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime>;
	/// type SubscriptionDyn<'a, T> = flourish_unsend::SubscriptionDyn<'a, T, LocalSignalsRuntime>;
	///
	/// # #[derive(Clone, Copy)] struct Value;
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<Value>>> = pin!(async {
	/// 	Subscription::filter_mapped(|| None).await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// Note that the constructed [`Signal`] will generally not observe inputs while [`unsubscribe`](`Subscription::unsubscribe`)d!
	pub fn filter_mapped<'a>(
		fn_pin: impl 'a + FnMut() -> Option<T>,
	) -> impl 'a + Future<Output = Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR>>
	where
		T: 'a + Copy,
		SR: 'a + Default,
	{
		Self::filter_mapped_with_runtime(fn_pin, SR::default())
	}

	/// When awaited, subscribes to its inputs and resolves to a [`Subscription`] that
	/// settles only to payloads of [`Some`] variants returned by `fn_pin`.
	///
	/// How to erase the closure types:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::{LocalSignalsRuntime, Subscription, SubscriptionDyn};
	/// # #[derive(Clone, Copy)] struct Value;
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<Value, _>>> = pin!(async {
	/// 	Subscription::filter_mapped_with_runtime(|| None, LocalSignalsRuntime).await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// Note that the constructed [`Signal`] will generally not observe inputs while [`unsubscribe`](`Subscription::unsubscribe`)d!
	pub async fn filter_mapped_with_runtime<'a>(
		mut fn_pin: impl 'a + FnMut() -> Option<T>,
		runtime: SR,
	) -> Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR>
	where
		T: 'a + Copy,
		SR: 'a,
	{
		let (notify_initialized, initialized) = oneshot::channel();
		let mut notify_initialized = Some(notify_initialized);
		let sub = Subscription::folded_with_runtime(
			MaybeUninit::uninit(),
			{
				move |value| {
					if let Some(next) = fn_pin() {
						match notify_initialized.take() {
							None => {
								*unsafe { value.assume_init_mut() } = next;
							}
							Some(notify_initialized) => {
								value.write(next);
								notify_initialized
									.send(())
									.expect("Iff cancelled, then together.");
							}
						}
						Propagation::Propagate
					} else {
						Propagation::Halt
					}
				}
			},
			runtime,
		);
		initialized.await.expect("Iff cancelled, then together.");

		unsafe { assume_init_subscription(sub) }
	}
}

/// Secondary constructors.
///
/// # Omissions
///
/// The "uncached" and "distinct" versions of [`computed`](`computed()`) are
/// intentionally not wrapped here, as their behaviour may be unexpected at first glance.
///
/// You can still easily construct them as [`SignalRc`] and subscribe afterwards:
///
/// ```
/// # {
/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
/// use flourish_unsend::LocalSignalsRuntime;
///
/// type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
///
/// // The closure runs once on subscription, but not to refresh `sub`!
/// // It re-runs with each access of its value through `SourcePin`, instead.
/// let sub_uncached = Signal::computed_uncached_in(|| (), Global).into_subscription();
///
/// // The closure re-runs on each refresh, even if the inputs are equal!
/// // However, dependent signals are only invalidated if the result changed.
/// let sub_distinct = Signal::distinct_in(|| (), Global).into_subscription();
/// # }
/// ```
impl<T: ?Sized, SR: SignalsRuntimeRef, A: StaticAllocator> Subscription<T, Opaque, SR, A> {
	/// A simple cached computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// # type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	/// # type Subscription<T, S, A> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime, A>;
	/// # let input = Signal::cell_in(1, Global);
	/// Subscription::computed_in(|| input.get() + 1, Global);
	/// # }
	/// ```
	///
	/// Wraps [`computed`](`computed()`).
	pub fn computed_in<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		alloc: A,
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Subscription::new_in(computed(fn_pin, SR::default()), alloc)
	}

	/// A simple cached computation.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Signal, Subscription};
	/// # let input = Signal::cell_with_runtime_in(1, LocalSignalsRuntime, Global);
	/// Subscription::computed_with_runtime_in(|| input.get() + 1, input.clone_runtime_ref(), Global);
	/// # }
	/// ```
	///
	/// Wraps [`computed`](`computed()`).
	pub fn computed_with_runtime_in<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		runtime: SR,
		alloc: A,
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		Subscription::new_in(computed(fn_pin, runtime), alloc)
	}

	/// The closure mutates the value and returns a [`Propagation`].
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// # type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	/// # type Subscription<T, S, A> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime, A>;
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// # let input = Signal::cell_in(Container, Global);
	/// Subscription::folded_in(Container::default(), move |value| {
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
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Subscription::new_in(folded(init, fold_fn_pin, SR::default()), alloc)
	}

	/// The closure mutates the value and returns a [`Propagation`].
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal, Subscription};
	/// # #[derive(Default, Clone)] struct Container;
	/// # impl Container { fn sort(&mut self) {} }
	/// # let input = Signal::cell_with_runtime_in(Container, LocalSignalsRuntime, Global);
	/// Subscription::folded_with_runtime_in(Container::default(), |value| {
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
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		Subscription::new_in(folded(init, fold_fn_pin, runtime), alloc)
	}

	/// `select_fn_pin` computes each value.
	/// `reduce_fn_pin` updates the current value with the next and returns a [`Propagation`].
	/// Dependencies are detected across both closures.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation};
	/// # type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	/// type Subscription<T, S, A> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime, A>;
	///
	/// # let input = Signal::cell_in(1, Global);
	/// let lowest_settled = Subscription::reduced_in(
	/// 	|| input.get(),
	/// 	|value, next| if next < *value {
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
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a + Default,
	{
		Subscription::new_in(reduced(select_fn_pin, reduce_fn_pin, SR::default()), alloc)
	}

	/// `select_fn_pin` computes each value.
	/// `reduce_fn_pin` updates the current value with the next and returns a [`Propagation`].
	/// Dependencies are detected across both closures.
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use flourish_unsend::{LocalSignalsRuntime, Propagation, Signal, Subscription};
	/// # let input = Signal::cell_with_runtime_in(1, LocalSignalsRuntime, Global);
	/// let lowest_settled = Subscription::reduced_with_runtime_in(
	/// 	|| input.get(),
	/// 	|value, next| if next < *value {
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
	) -> Subscription<T, impl 'a + Sized + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		Subscription::new_in(reduced(select_fn_pin, reduce_fn_pin, runtime), alloc)
	}

	/// When awaited, subscribes to the given expressions but only returns [`Poll::Ready`](`core::task::Poll::Ready`)
	/// once `predicate_fn_pin` returns `true`.
	///
	/// Note that dependencies of `predicate_fn_pin` are tracked separately and
	/// do not cause `select_fn_pin` to re-run.
	///
	/// How to erase the closure types:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// # type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	/// type Subscription<T, S, A> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime, A>;
	/// type SubscriptionDyn<'a, T, A> = flourish_unsend::SubscriptionDyn<'a, T, LocalSignalsRuntime, A>;
	///
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell_in(Value, Global);
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<_, _>>> = pin!(async {
	/// 	Subscription::skipped_while_in(|| input.get(), |_| true, Global).await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// It's fine to [`unsubscribe`](`Subscription::unsubscribe`):
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// # type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	/// type Subscription<T, S, A> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime, A>;
	/// type SignalRcDyn<'a, T, A> = flourish_unsend::SignalRcDyn<'a, T, LocalSignalsRuntime, A>;
	///
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell_in(Value, Global);
	/// let f: Pin<&dyn Future<Output = SignalRcDyn<_, _>>> = pin!(async {
	/// 	Subscription::skipped_while_in(|| input.get(), |_| true, Global).await.unsubscribe().into_dyn()
	/// });
	/// # }
	/// ```
	pub fn skipped_while_in<'f, 'a: 'f>(
		select_fn_pin: impl 'a + FnMut() -> T,
		predicate_fn_pin: impl 'f + FnMut(&T) -> bool,
		alloc: A,
	) -> impl 'f + Future<Output = Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR, A>>
	where
		T: 'a + Sized,
		SR: 'a + Default,
		A: 'a,
	{
		Self::skipped_while_with_runtime_in(select_fn_pin, predicate_fn_pin, SR::default(), alloc)
	}

	/// When awaited, subscribes to the given expressions but only returns [`Poll::Ready`](`core::task::Poll::Ready`)
	/// once `predicate_fn_pin` returns `true`.
	///
	/// Note that dependencies of `predicate_fn_pin` are tracked separately and
	/// do not cause `select_fn_pin` to re-run.
	///
	/// How to erase the closure types:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::{LocalSignalsRuntime, Subscription, SubscriptionDyn};
	/// # type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell_in(Value, Global);
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<_, _, _>>> = pin!(async {
	/// 	Subscription::skipped_while_with_runtime_in(|| input.get(), |_| true, LocalSignalsRuntime, Global)
	/// 		.await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// It's fine to [`unsubscribe`](`Subscription::unsubscribe`):
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::{LocalSignalsRuntime, Subscription, SignalRcDyn};
	/// # type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell_in(Value, Global);
	/// let f: Pin<&dyn Future<Output = SignalRcDyn<_, _, _>>> = pin!(async {
	/// 	Subscription::skipped_while_with_runtime_in(|| input.get(), |_| true, LocalSignalsRuntime, Global)
	/// 		.await.unsubscribe().into_dyn()
	/// });
	/// # }
	/// ```
	pub async fn skipped_while_with_runtime_in<'f, 'a: 'f>(
		select_fn_pin: impl 'a + FnMut() -> T,
		mut predicate_fn_pin: impl 'f + FnMut(&T) -> bool,
		runtime: SR,
		alloc: A,
	) -> Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Sized,
		SR: 'a,
	{
		let sub = Subscription::computed_with_runtime_in(select_fn_pin, runtime.clone(), alloc);
		{
			let (notify_ready, ready) = oneshot::channel();
			let mut notify = Some(notify_ready);
			signals_helper! {
				let effect = effect_with_runtime!({
					let sub = &sub;
					move || {
						if !predicate_fn_pin(&**sub.read_dyn()) {
							notify.take().expect("Reached only once.").send(()).expect("Iff cancelled, then together.");
						}
					}
				}, drop, runtime);
			}
			ready.await.expect("Iff cancelled, then together.");
		}
		sub
	}

	/// When awaited, subscribes to its inputs (from both closures) and resolves to a
	/// [`Subscription`] that settles only to values for which `predicate_fn_pin` returns `true`.
	///
	/// Dependencies are tracked together for both closures.
	///
	/// How to erase the closure types:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// # type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	/// type Subscription<T, S, A> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime, A>;
	/// type SubscriptionDyn<'a, T, A> = flourish_unsend::SubscriptionDyn<'a, T, LocalSignalsRuntime, A>;
	///
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell(Value);
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<_, _>>> = pin!(async {
	/// 	Subscription::filtered_in(|| input.get(), |_| false, Global).await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// Note that the constructed [`Signal`] will generally not observe inputs while [`unsubscribe`](`Subscription::unsubscribe`)d!
	pub fn filtered_in<'a>(
		fn_pin: impl 'a + FnMut() -> T,
		predicate_fn_pin: impl 'a + FnMut(&T) -> bool,
		alloc: A,
	) -> impl 'a + Future<Output = Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR, A>>
	where
		T: 'a + Copy,
		SR: 'a + Default,
		A: 'a,
	{
		Self::filtered_with_runtime_in(fn_pin, predicate_fn_pin, SR::default(), alloc)
	}

	/// When awaited, subscribes to its inputs (from both closures) and resolves to a
	/// [`Subscription`] that settles only to values for which `predicate_fn_pin` returns `true`.
	///
	/// Dependencies are tracked together for both closures.
	///
	/// How to erase the closure types:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::{LocalSignalsRuntime, Subscription, SubscriptionDyn};
	/// # type Signal<T, S, A> = flourish_unsend::Signal<T, S, LocalSignalsRuntime, A>;
	/// # #[derive(Default, Clone, Copy)] struct Value;
	/// # let input = Signal::cell_in(Value, Global);
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<_, _, _>>> = pin!(async {
	/// 	Subscription::filtered_with_runtime_in(|| input.get(), |_| false, LocalSignalsRuntime, Global)
	/// 		.await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// Note that the constructed [`Signal`] will generally not observe inputs while [`unsubscribe`](`Subscription::unsubscribe`)d!
	pub async fn filtered_with_runtime_in<'a>(
		mut fn_pin: impl 'a + FnMut() -> T,
		mut predicate_fn_pin: impl 'a + FnMut(&T) -> bool,
		runtime: SR,
		alloc: A,
	) -> Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Copy,
		SR: 'a,
		A: 'a,
	{
		let (notify_initialized, initialized) = oneshot::channel();
		let mut notify_initialized = Some(notify_initialized);
		let sub = Subscription::folded_with_runtime_in(
			MaybeUninit::uninit(),
			{
				move |value| {
					let next = fn_pin();
					if predicate_fn_pin(&next) {
						match notify_initialized.take() {
							None => {
								*unsafe { value.assume_init_mut() } = next;
							}
							Some(notify_initialized) => {
								value.write(next);
								notify_initialized
									.send(())
									.expect("Iff cancelled, then together.");
							}
						}
						Propagation::Propagate
					} else {
						Propagation::Halt
					}
				}
			},
			runtime,
			alloc,
		);
		initialized.await.expect("Iff cancelled, then together.");

		unsafe { assume_init_subscription(sub) }
	}

	/// When awaited, subscribes to its inputs and resolves to a [`Subscription`] that
	/// settles only to payloads of [`Some`] variants returned by `fn_pin`.
	///
	/// How to erase the closure type:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::LocalSignalsRuntime;
	/// type Subscription<T, S, A> = flourish_unsend::Subscription<T, S, LocalSignalsRuntime, A>;
	/// type SubscriptionDyn<'a, T, A> = flourish_unsend::SubscriptionDyn<'a, T, LocalSignalsRuntime, A>;
	///
	/// # #[derive(Clone, Copy)] struct Value;
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<Value, _>>> = pin!(async {
	/// 	Subscription::filter_mapped_in(|| None, Global).await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// Note that the constructed [`Signal`] will generally not observe inputs while [`unsubscribe`](`Subscription::unsubscribe`)d!
	pub fn filter_mapped_in<'a>(
		fn_pin: impl 'a + FnMut() -> Option<T>,
		alloc: A,
	) -> impl 'a + Future<Output = Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR, A>>
	where
		T: 'a + Copy,
		SR: 'a + Default,
		A: 'a,
	{
		Self::filter_mapped_with_runtime_in(fn_pin, SR::default(), alloc)
	}

	/// When awaited, subscribes to its inputs and resolves to a [`Subscription`] that
	/// settles only to payloads of [`Some`] variants returned by `fn_pin`.
	///
	/// How to erase the closure types:
	///
	/// ```
	/// # {
	/// # #![cfg(feature = "local_signals_runtime")] // flourish feature
	/// # use std::{future::Future, pin::{pin, Pin}};
	/// # use flourish_unsend::{LocalSignalsRuntime, Subscription, SubscriptionDyn};
	/// # #[derive(Clone, Copy)] struct Value;
	/// let f: Pin<&dyn Future<Output = SubscriptionDyn<Value, _, _>>> = pin!(async {
	/// 	Subscription::filter_mapped_with_runtime_in(|| None, LocalSignalsRuntime, Global)
	/// 		.await.into_dyn()
	/// });
	/// # }
	/// ```
	///
	/// Note that the constructed [`Signal`] will generally not observe inputs while [`unsubscribe`](`Subscription::unsubscribe`)d!
	pub async fn filter_mapped_with_runtime_in<'a>(
		mut fn_pin: impl 'a + FnMut() -> Option<T>,
		runtime: SR,
		alloc: A,
	) -> Subscription<T, impl 'a + UnmanagedSignal<T, SR>, SR, A>
	where
		T: 'a + Copy,
		SR: 'a,
		A: 'a,
	{
		let (notify_initialized, initialized) = oneshot::channel();
		let mut notify_initialized = Some(notify_initialized);
		let sub = Subscription::folded_with_runtime_in(
			MaybeUninit::uninit(),
			{
				move |value| {
					if let Some(next) = fn_pin() {
						match notify_initialized.take() {
							None => {
								*unsafe { value.assume_init_mut() } = next;
							}
							Some(notify_initialized) => {
								value.write(next);
								notify_initialized
									.send(())
									.expect("Iff cancelled, then together.");
							}
						}
						Propagation::Propagate
					} else {
						Propagation::Halt
					}
				}
			},
			runtime,
			alloc,
		);
		initialized.await.expect("Iff cancelled, then together.");

		unsafe { assume_init_subscription(sub) }
	}
}

unsafe fn assume_init_subscription<
	T: Copy,
	S: UnmanagedSignal<MaybeUninit<T>, SR>,
	SR: SignalsRuntimeRef,
	A: StaticAllocator,
>(
	sub: Subscription<MaybeUninit<T>, S, SR, A>,
) -> Subscription<T, impl UnmanagedSignal<T, SR>, SR, A> {
	#[pin_project]
	#[repr(transparent)]
	struct AbiShim<T: ?Sized>(#[pin] T);

	impl<T: Copy, S: UnmanagedSignal<MaybeUninit<T>, SR>, SR: SignalsRuntimeRef>
		UnmanagedSignal<T, SR> for AbiShim<S>
	{
		fn touch(self: Pin<&Self>) {
			self.project_ref().0.touch();
		}

		fn get(self: Pin<&Self>) -> T
		where
			T: Copy,
		{
			unsafe { self.project_ref().0.get().assume_init() }
		}

		fn get_clone(self: Pin<&Self>) -> T
		where
			T: Clone,
		{
			unsafe { self.project_ref().0.get_clone().assume_init() }
		}

		fn read<'r>(self: Pin<&'r Self>) -> Self::Read<'r>
		where
			Self: Sized,
			T: 'r,
		{
			AbiShim(self.project_ref().0.read())
		}

		type Read<'r>
			= AbiShim<S::Read<'r>>
		where
			Self: 'r + Sized,
			T: 'r;

		fn read_dyn<'r>(self: Pin<&'r Self>) -> Box<dyn 'r + Guard<T>>
		where
			T: 'r,
		{
			unsafe {
				//SAFETY: `MaybeUninit` is ABI-compatible with what it wraps.
				Box::from_raw(
					*ptr::from_ref::<*mut dyn Guard<MaybeUninit<T>>>(&Box::into_raw(
						self.project_ref().0.read_dyn(),
					))
					.cast::<*mut dyn Guard<T>>(),
				)
			}
		}

		fn clone_runtime_ref(&self) -> SR
		where
			SR: Sized,
		{
			self.0.clone_runtime_ref()
		}

		fn subscribe(self: Pin<&Self>) {
			self.project_ref().0.subscribe();
		}

		fn unsubscribe(self: Pin<&Self>) {
			self.project_ref().0.unsubscribe();
		}
	}

	impl<T: Copy, G: ?Sized + Guard<MaybeUninit<T>>> Guard<T> for AbiShim<G> {}

	impl<T: Copy, G: ?Sized + Deref<Target = MaybeUninit<T>>> Deref for AbiShim<G> {
		type Target = T;

		fn deref(&self) -> &Self::Target {
			unsafe { self.0.deref().assume_init_ref() }
		}
	}

	impl<T: Copy, G: ?Sized + Borrow<MaybeUninit<T>>> Borrow<T> for AbiShim<G> {
		fn borrow(&self) -> &T {
			unsafe { self.0.borrow().assume_init_ref() }
		}
	}

	unsafe {
		//SAFETY: This may reinterpret a fat pointer, which skips over the `AbiShim` methods
		//        entirely, but that's fine since everything is fully ABI-compatible.
		(*ptr::from_ref::<*const ManuallyDrop<Subscription<MaybeUninit<T>, S, SR, A>>>(
			&ptr::from_ref::<ManuallyDrop<Subscription<MaybeUninit<T>, S, SR, A>>>(
				&ManuallyDrop::new(sub),
			),
		)
		.cast::<*const Subscription<T, AbiShim<S>, SR, A>>())
		.read()
	}
}
