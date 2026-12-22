//! Memory for the compiler process.
//!
//! A compilation makes tens of millions of small allocations and then exits.
//! Each thread serves small blocks from its own free lists, one per size
//! class; larger blocks go to the system allocator. A block freed by another
//! thread joins that thread's lists. Small blocks are never returned to the
//! system, so this allocator suits a process that ends with its compilation
//! and stays out of the `doriac` library, which long-lived tools link.
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::ptr;

const STEP: usize = 16;
const CLASSES: usize = 64;
const LARGEST: usize = STEP * CLASSES;
const CHUNK: usize = 1 << 20;

struct Blocks {
    free: [*mut u8; CLASSES],
    next: *mut u8,
    left: usize,
}

thread_local! {
    static BLOCKS: UnsafeCell<Blocks> = const {
        UnsafeCell::new(Blocks { free: [ptr::null_mut(); CLASSES], next: ptr::null_mut(), left: 0 })
    };
}

pub struct CompilerAllocator;

fn class(layout: &Layout) -> Option<usize> {
    (layout.size() <= LARGEST && layout.align() <= STEP && layout.size() > 0)
        .then(|| (layout.size() - 1) / STEP)
}

// SAFETY: a small block is at least its class size and 16-aligned, belongs to
// one thread's lists while free, and is handed out once until it is freed.
// `BLOCKS` has no destructor, so it stays usable while a thread exits.
unsafe impl GlobalAlloc for CompilerAllocator {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some(class) = class(&layout) else {
            return System.alloc(layout);
        };
        BLOCKS.with(|blocks| {
            let blocks = &mut *blocks.get();
            let block = blocks.free[class];
            if !block.is_null() {
                blocks.free[class] = *block.cast::<*mut u8>();
                return block;
            }
            let size = (class + 1) * STEP;
            if blocks.left < size {
                let chunk = System.alloc(Layout::from_size_align_unchecked(CHUNK, STEP));
                if chunk.is_null() {
                    return chunk;
                }
                blocks.next = chunk;
                blocks.left = CHUNK;
            }
            let block = blocks.next;
            blocks.next = block.add(size);
            blocks.left -= size;
            block
        })
    }

    #[inline]
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        let Some(class) = class(&layout) else {
            return System.dealloc(block, layout);
        };
        BLOCKS.with(|blocks| {
            let blocks = &mut *blocks.get();
            *block.cast::<*mut u8>() = blocks.free[class];
            blocks.free[class] = block;
        });
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if class(&layout).is_none() {
            return System.alloc_zeroed(layout);
        }
        let block = self.alloc(layout);
        if !block.is_null() {
            ptr::write_bytes(block, 0, layout.size());
        }
        block
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let grown = Layout::from_size_align_unchecked(size, layout.align());
        match (class(&layout), class(&grown)) {
            (None, None) if layout.size() > 0 && size > 0 => System.realloc(block, layout, size),
            (Some(old), Some(new)) if old == new => block,
            _ => {
                let moved = self.alloc(grown);
                if !moved.is_null() {
                    ptr::copy_nonoverlapping(block, moved, layout.size().min(size));
                    self.dealloc(block, layout);
                }
                moved
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic sequence of sizes, alignments and choices.
    fn next(state: &mut u64) -> usize {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (*state >> 33) as usize
    }

    struct Block {
        address: *mut u8,
        layout: Layout,
        mark: u8,
    }

    // SAFETY: a block is owned by whichever thread holds the value.
    unsafe impl Send for Block {}

    impl Block {
        fn check(&self, size: usize) {
            assert_eq!(self.address as usize % self.layout.align(), 0);
            // SAFETY: the block holds at least `size` initialized bytes.
            let bytes = unsafe { std::slice::from_raw_parts(self.address, size) };
            assert!(bytes.iter().all(|byte| *byte == self.mark));
        }
    }

    fn allocate(state: &mut u64) -> Block {
        let size = 1 + next(state) % (LARGEST * 2);
        let layout = Layout::from_size_align(size, 1 << (next(state) % 7)).unwrap();
        let mark = next(state) as u8;
        // SAFETY: the layout has a size, and the block is written before use.
        let address = unsafe {
            if next(state).is_multiple_of(2) {
                let address = CompilerAllocator.alloc_zeroed(layout);
                Block {
                    address,
                    layout,
                    mark: 0,
                }
                .check(size);
                address
            } else {
                CompilerAllocator.alloc(layout)
            }
        };
        // SAFETY: the block holds `size` bytes.
        unsafe { address.write_bytes(mark, size) };
        Block {
            address,
            layout,
            mark,
        }
    }

    fn resize(block: &mut Block, state: &mut u64) {
        let size = 1 + next(state) % (LARGEST * 2);
        // SAFETY: the block came from this allocator with this layout.
        block.address = unsafe { CompilerAllocator.realloc(block.address, block.layout, size) };
        let kept = size.min(block.layout.size());
        block.layout = Layout::from_size_align(size, block.layout.align()).unwrap();
        block.check(kept);
        // SAFETY: the block now holds `size` bytes.
        unsafe { block.address.write_bytes(block.mark, size) };
    }

    fn free(block: Block) {
        block.check(block.layout.size());
        // SAFETY: the block came from this allocator and is not used again.
        unsafe { CompilerAllocator.dealloc(block.address, block.layout) };
    }

    #[test]
    fn live_blocks_keep_their_contents_across_threads() {
        let (sender, receiver) = std::sync::mpsc::channel::<Block>();
        std::thread::scope(|scope| {
            for thread in 0..4 {
                let sender = sender.clone();
                scope.spawn(move || {
                    let mut state = thread;
                    let mut live = Vec::<Block>::new();
                    for _ in 0..20_000 {
                        match next(&mut state) % 4 {
                            0 | 1 => live.push(allocate(&mut state)),
                            _ if live.is_empty() => {}
                            2 => {
                                let index = next(&mut state) % live.len();
                                resize(&mut live[index], &mut state);
                            }
                            _ => {
                                let index = next(&mut state) % live.len();
                                let block = live.swap_remove(index);
                                if next(&mut state).is_multiple_of(2) {
                                    sender.send(block).unwrap();
                                } else {
                                    free(block);
                                }
                            }
                        }
                    }
                    live.into_iter().for_each(free);
                });
            }
            drop(sender);
            receiver.into_iter().for_each(free);
        });
    }
}
