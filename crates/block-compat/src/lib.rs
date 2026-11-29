//! Iris-owned ABI glue for the `block` 0.1.6 API that metal 0.32 and
//! wgpu-hal 27 still require.
//!
//! No third-party `block` implementation is copied here. This crate defines
//! the Apple Blocks call layout itself and uses released `block2` only for
//! the public runtime FFI symbols in `block2::ffi`: the stack-block ISA and
//! the copy/release entry points. The captured closure is owned exactly
//! once: a heap copy takes over the stack block's bytes and the dispose
//! helper is the single place that drops the closure.

use core::ffi::{c_int, c_ulong, c_void};
use core::marker::PhantomData;
use core::mem;
use core::ops::{Deref, DerefMut};
use core::ptr;

#[cfg(target_vendor = "apple")]
use block2::ffi as runtime;

/// Host-side declarations used only to type-check the glue on non-Apple
/// builders. Iris never constructs blocks on those hosts; Apple builds use
/// the public symbols from released block2 instead.
#[cfg(not(target_vendor = "apple"))]
mod runtime {
    use core::ffi::c_void;

    #[repr(C)]
    pub struct Class {
        _private: [u8; 0],
    }

    extern "C" {
        pub static _NSConcreteStackBlock: Class;
        pub fn _Block_copy(block: *const c_void) -> *mut c_void;
        pub fn _Block_release(block: *const c_void);
    }
}

const BLOCK_HAS_COPY_DISPOSE: c_int = 1 << 25;

#[repr(C)]
struct BlockHeader<A, R> {
    isa: *const c_void,
    flags: c_int,
    reserved: c_int,
    invoke: unsafe extern "C" fn(*mut Block<A, R>, ...) -> R,
}

/// Arguments accepted by a block, as a tuple of its parameter types.
pub trait BlockArguments: Sized {
    /// Invoke `block` with `self` as its argument tuple.
    ///
    /// # Safety
    ///
    /// `block` must point to a live block whose signature matches `Self` and
    /// `R`, and invoking it must uphold Rust's aliasing and thread rules.
    unsafe fn call_block<R>(self, block: *mut Block<Self, R>) -> R;
}

macro_rules! impl_block_arguments {
    ($($arg:ident : $ty:ident),* $(,)?) => {
        impl<$($ty),*> BlockArguments for ($($ty,)*) {
            unsafe fn call_block<R>(self, block: *mut Block<Self, R>) -> R {
                let header = block.cast::<BlockHeader<Self, R>>();
                let invoke: unsafe extern "C" fn(*mut Block<Self, R> $(, $ty)*) -> R =
                    unsafe { mem::transmute((*header).invoke) };
                let ($($arg,)*) = self;
                unsafe { invoke(block $(, $arg)*) }
            }
        }
    };
}

impl_block_arguments!();
impl_block_arguments!(a: A);
impl_block_arguments!(a: A, b: B);
impl_block_arguments!(a: A, b: B, c: C);
impl_block_arguments!(a: A, b: B, c: C, d: D);
impl_block_arguments!(a: A, b: B, c: C, d: D, e: E);
impl_block_arguments!(a: A, b: B, c: C, d: D, e: E, f: F);
impl_block_arguments!(a: A, b: B, c: C, d: D, e: E, f: F, g: G);
impl_block_arguments!(a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H);
impl_block_arguments!(a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H, i: I);
impl_block_arguments!(a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H, i: I, j: J);
impl_block_arguments!(a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H, i: I, j: J, k: K);
impl_block_arguments!(a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H, i: I, j: J, k: K, l: L);

/// Opaque view of an Objective-C block taking `A` and returning `R`.
#[repr(C)]
pub struct Block<A, R> {
    _layout: PhantomData<BlockHeader<A, R>>,
}

impl<A: BlockArguments, R> Block<A, R> {
    /// Call the block with the arguments as one tuple.
    ///
    /// # Safety
    ///
    /// The block must be valid and callable with these arguments; see
    /// [`BlockArguments::call_block`].
    pub unsafe fn call(&self, args: A) -> R {
        unsafe { args.call_block(self as *const Self as *mut Self) }
    }
}

/// A block with a +1 reference count, released when this value is dropped.
pub struct RcBlock<A, R> {
    ptr: *mut Block<A, R>,
}

impl<A, R> RcBlock<A, R> {
    /// Wrap a block the caller already owns (+1).
    ///
    /// # Safety
    ///
    /// `ptr` must point to a valid block with a +1 reference count.
    pub unsafe fn new(ptr: *mut Block<A, R>) -> Self {
        Self { ptr }
    }

    /// Copy a block onto the heap, taking one additional reference.
    ///
    /// # Safety
    ///
    /// `ptr` must point to a valid block; for a stack
    /// [`ConcreteBlock`], its captured state must be transferred to the copy.
    pub unsafe fn copy(ptr: *mut Block<A, R>) -> Self {
        let copied = unsafe { runtime::_Block_copy(ptr.cast()) };
        Self {
            ptr: copied.cast::<Block<A, R>>(),
        }
    }
}

impl<A, R> Clone for RcBlock<A, R> {
    fn clone(&self) -> Self {
        unsafe { RcBlock::copy(self.ptr) }
    }
}

impl<A, R> Deref for RcBlock<A, R> {
    type Target = Block<A, R>;

    fn deref(&self) -> &Self::Target {
        unsafe { &*self.ptr }
    }
}

impl<A, R> Drop for RcBlock<A, R> {
    fn drop(&mut self) {
        unsafe { runtime::_Block_release(self.ptr.cast()) };
    }
}

/// Conversion from a closure into a block with a known argument tuple.
pub trait IntoConcreteBlock<A>: Sized
where
    A: BlockArguments,
{
    /// Return type of the resulting block.
    type Ret;

    /// Build a stack block from this closure.
    fn into_concrete_block(self) -> ConcreteBlock<A, Self::Ret, Self>;
}

macro_rules! impl_into_concrete_block {
    ($invoke:ident; $($arg:ident : $ty:ident),* $(,)?) => {
        impl<$($ty,)* R, X> IntoConcreteBlock<($($ty,)*)> for X
        where
            X: Fn($($ty,)*) -> R,
        {
            type Ret = R;

            fn into_concrete_block(self) -> ConcreteBlock<($($ty,)*), R, X> {
                unsafe extern "C" fn $invoke<$($ty,)* R, X>(
                    block: *mut Block<($($ty,)*), R>,
                    $($arg: $ty,)*
                ) -> R
                where
                    X: Fn($($ty,)*) -> R,
                {
                    let block = unsafe { &*block.cast::<ConcreteBlock<($($ty,)*), R, X>>() };
                    (block.closure)($($arg),*)
                }

                let invoke: unsafe extern "C" fn(
                    *mut Block<($($ty,)*), R>,
                    $($ty,)*
                ) -> R = $invoke::<$($ty,)* R, X>;
                let erased = unsafe {
                    mem::transmute::<
                        unsafe extern "C" fn(*mut Block<($($ty,)*), R> $(, $ty)*) -> R,
                        unsafe extern "C" fn(*mut Block<($($ty,)*), R>, ...) -> R,
                    >(invoke)
                };
                unsafe { ConcreteBlock::with_invoke(erased, self) }
            }
        }
    };
}

impl_into_concrete_block!(invoke0;);
impl_into_concrete_block!(invoke1; a: A);
impl_into_concrete_block!(invoke2; a: A, b: B);
impl_into_concrete_block!(invoke3; a: A, b: B, c: C);
impl_into_concrete_block!(invoke4; a: A, b: B, c: C, d: D);
impl_into_concrete_block!(invoke5; a: A, b: B, c: C, d: D, e: E);
impl_into_concrete_block!(invoke6; a: A, b: B, c: C, d: D, e: E, f: F);
impl_into_concrete_block!(invoke7; a: A, b: B, c: C, d: D, e: E, f: F, g: G);
impl_into_concrete_block!(invoke8; a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H);
impl_into_concrete_block!(invoke9; a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H, i: I);
impl_into_concrete_block!(invoke10; a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H, i: I, j: J);
impl_into_concrete_block!(invoke11; a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H, i: I, j: J, k: K);
impl_into_concrete_block!(invoke12; a: A, b: B, c: C, d: D, e: E, f: F, g: G, h: H, i: I, j: J, k: K, l: L);

/// ABI descriptor described by `BLOCK_HAS_COPY_DISPOSE`.
#[repr(C)]
struct BlockDescriptor<B> {
    reserved: c_ulong,
    size: c_ulong,
    copy_helper: unsafe extern "C" fn(*mut c_void, *const c_void),
    dispose_helper: unsafe extern "C" fn(*const c_void),
    _block: PhantomData<fn(B)>,
}

// _Block_copy has already moved the source bytes into its heap allocation.
// ConcreteBlock::copy forgets the source, so the destination is the sole
// owner of the closure; there is no separate reference to acquire here.
unsafe extern "C" fn copy_closure<B>(_dst: *mut c_void, _src: *const c_void) {}

// Called once when the final reference is released: move the closure out of
// the heap block and let Rust drop it, including anything it captures.
unsafe extern "C" fn dispose_closure<B>(block: *const c_void) {
    unsafe { drop(ptr::read(block.cast::<B>())) };
}

impl<B> BlockDescriptor<B> {
    fn new() -> Self {
        Self {
            reserved: 0,
            size: mem::size_of::<B>() as c_ulong,
            copy_helper: copy_closure::<B>,
            dispose_helper: dispose_closure::<B>,
            _block: PhantomData,
        }
    }
}

/// A block built from a closure, initially on the Rust stack.
#[repr(C)]
pub struct ConcreteBlock<A, R, F> {
    header: BlockHeader<A, R>,
    // A `Box` is a pointer, and at this ABI offset the runtime reads it as
    // the block's descriptor pointer.
    descriptor: Box<BlockDescriptor<Self>>,
    closure: F,
}

impl<A, R, F> ConcreteBlock<A, R, F>
where
    A: BlockArguments,
    F: IntoConcreteBlock<A, Ret = R>,
{
    /// Build a stack block that invokes `closure`.
    pub fn new(closure: F) -> Self {
        closure.into_concrete_block()
    }
}

impl<A, R, F> ConcreteBlock<A, R, F> {
    unsafe fn with_invoke(
        invoke: unsafe extern "C" fn(*mut Block<A, R>, ...) -> R,
        closure: F,
    ) -> Self {
        Self {
            header: BlockHeader {
                isa: ptr::addr_of!(runtime::_NSConcreteStackBlock).cast(),
                flags: BLOCK_HAS_COPY_DISPOSE,
                reserved: 0,
                invoke,
            },
            descriptor: Box::new(BlockDescriptor::<Self>::new()),
            closure,
        }
    }
}

impl<A, R, F> ConcreteBlock<A, R, F>
where
    F: 'static,
{
    /// Transfer this stack block to the heap and return its owned handle.
    pub fn copy(mut self) -> RcBlock<A, R> {
        unsafe {
            let copied = RcBlock::copy(&mut self as *mut Self as *mut Block<A, R>);
            // The runtime's copy helper does not retain anything: the heap
            // block owns the closure bytes now, so the stack owner must not
            // run its destructor.
            mem::forget(self);
            copied
        }
    }
}

impl<A, R, F> Clone for ConcreteBlock<A, R, F>
where
    F: Clone,
{
    fn clone(&self) -> Self {
        unsafe { Self::with_invoke(self.header.invoke, self.closure.clone()) }
    }
}

impl<A, R, F> Deref for ConcreteBlock<A, R, F> {
    type Target = Block<A, R>;

    fn deref(&self) -> &Self::Target {
        unsafe { &*(&self.header as *const _ as *const Block<A, R>) }
    }
}

impl<A, R, F> DerefMut for ConcreteBlock<A, R, F> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *(&mut self.header as *mut _ as *mut Block<A, R>) }
    }
}

// Emptying `dispose_closure` must make this test fail: only the final
// release may drop the captured closure, and it must do so exactly once.
#[cfg(all(test, target_vendor = "apple"))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct DropSignal(Arc<AtomicUsize>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn final_release_drops_captured_closure_once() {
        let counter = Arc::new(AtomicUsize::new(0));
        let signal = DropSignal(Arc::clone(&counter));
        let block = ConcreteBlock::new(move |status: c_int, info: *mut c_void| -> c_int {
            let _ = (&signal, info);
            status
        });
        assert_eq!(counter.load(Ordering::SeqCst), 0);

        let owned = block.copy();
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert_eq!(unsafe { owned.call((7, ptr::null_mut())) }, 7);

        let clone = owned.clone();
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert_eq!(unsafe { clone.call((9, ptr::null_mut())) }, 9);

        drop(owned);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert_eq!(unsafe { clone.call((11, ptr::null_mut())) }, 11);

        drop(clone);
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }
}
