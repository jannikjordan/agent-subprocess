use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// Restrict aggregate allocation requests per image. A failed allocation
/// terminates only the contained helper process.
pub struct DecoderAllocator;

thread_local! {
    static REMAINING: Cell<Option<usize>> = const { Cell::new(None) };
}

fn charge(size: usize) {
    let _ = REMAINING.try_with(|remaining| {
        if let Some(available) = remaining.get() {
            let Some(left) = available.checked_sub(size) else {
                std::process::exit(4)
            };
            remaining.set(Some(left));
        }
    });
}

pub fn decode<T: ?Sized, O>(read: fn(&T) -> O, image: &T) -> O {
    within(64 * 1024 * 1024, read, image)
}

/// The same limit with the budget of another media policy.
pub(super) fn within<T: ?Sized, O>(budget: usize, read: fn(&T) -> O, image: &T) -> O {
    REMAINING.set(Some(budget));
    let outcome = read(image);
    REMAINING.set(None);
    outcome
}

// SAFETY: All allocation and deallocation use System with the original layouts.
unsafe impl GlobalAlloc for DecoderAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        charge(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        charge(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        charge(size);
        unsafe { System.realloc(ptr, layout, size) }
    }
}
