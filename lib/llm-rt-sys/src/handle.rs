use crate::{drop_value, is_type};
use std::ffi::{c_long, c_uint};
use std::marker::PhantomData;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// RAII wrapper for an owned runtime value: calls `llm_drop` unless transferred
/// with [`RtVal::into_raw`].
pub struct RtVal(i64);

impl RtVal {
    #[inline]
    pub fn from_raw(v: i64) -> Self {
        RtVal(v)
    }
    #[inline]
    pub fn raw(&self) -> i64 {
        self.0
    }
    #[inline]
    pub fn into_raw(self) -> i64 {
        let v = self.0;
        std::mem::forget(self);
        v
    }
}

impl Drop for RtVal {
    fn drop(&mut self) {
        if self.0 != 0 {
            drop_value(self.0);
        }
    }
}

/// A typed component handle: an llmlang value that owns a boxed Rust `T`
/// and frees it automatically from `llm_drop` through the type registry.
pub struct HandleType<T: 'static> {
    pub id: c_uint,
    _marker: PhantomData<fn() -> T>,
}

impl<T: 'static> HandleType<T> {
    extern "C" fn drop_impl(obj: c_long) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if obj == 0 {
                return;
            }
            // SAFETY: `drop_impl` is registered exclusively for `Self::id`,
            // whose payload is a single `*mut T` written by `HandleType::<T>::wrap`.
            unsafe {
                let slot = obj as *mut *mut T;
                let ptr = slot.read_unaligned();
                if !ptr.is_null() {
                    slot.write_unaligned(std::ptr::null_mut());
                    drop(Box::from_raw(ptr));
                }
            }
        }));
    }

    /// Registers (or looks up) the type. Re-registration by name returns
    /// the same id, so this is safe to call from a `OnceLock`.
    pub fn register(name: &str) -> HandleType<T> {
        let id = llm_memory::rt_register_type_bytes(name.as_bytes(), Some(Self::drop_impl));
        HandleType { id, _marker: PhantomData }
    }

    #[inline]
    pub fn is(&self, v: i64) -> bool {
        is_type(v, self.id)
    }

    pub fn wrap(&self, value: T) -> i64 {
        let ptr = Box::into_raw(Box::new(value));
        let obj = llm_memory::rt_alloc(std::mem::size_of::<*mut T>(), self.id) as *mut *mut T;
        // SAFETY: `obj` is either null or a freshly allocated pointer-sized payload for `self.id`.
        unsafe {
            if obj.is_null() {
                drop(Box::from_raw(ptr));
                return 0;
            }
            obj.write_unaligned(ptr);
            obj as i64
        }
    }

    /// Borrows `&T` for the duration of `f` while holding an `RtVal` refcount guard
    /// so the handle cannot be freed concurrently during `f`.
    pub fn with_ref<R>(&self, v: i64, f: impl FnOnce(&T) -> R) -> Option<R> {
        let (ty, owned) = llm_memory::rt_probe_and_dup(v as c_long)?;
        let _guard = if owned { Some(RtVal::from_raw(v)) } else { None };
        if ty != self.id {
            return None;
        }
        // SAFETY: `ty == self.id` guarantees `v` is a live `HandleType<T>` payload,
        // and `_guard` keeps its refcount >= 1 until `f` returns.
        let r = unsafe { (v as *const *const T).read_unaligned().as_ref()? };
        Some(f(r))
    }
}
