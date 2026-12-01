mod miri {
    use boa_macros::{Finalize, Trace};

    use super::super::{Harness, run_test};
    use crate::{Gc, GcBox, GcRefCell, force_collect};

    #[test]
    fn gc_basic_cell_allocation() {
        run_test(|| {
            let gc_cell = Gc::new(GcRefCell::new(16_u16));

            force_collect();
            Harness::assert_collections(1);
            Harness::assert_bytes_allocated();
            assert_eq!(*gc_cell.borrow_mut(), 16);
        });
    }

    #[test]
    fn gc_basic_pointer_alloc() {
        run_test(|| {
            let gc = Gc::new(16_u8);

            force_collect();
            Harness::assert_collections(1);
            Harness::assert_bytes_allocated();
            assert_eq!(*gc, 16);

            drop(gc);
            force_collect();
            Harness::assert_collections(2);
            Harness::assert_empty_gc();
        });
    }

    #[test]
    // Takes too long to finish in miri
    #[cfg_attr(miri, ignore)]
    fn gc_recursion() {
        run_test(|| {
            #[derive(Debug, Finalize, Trace)]
            struct S {
                i: usize,
                next: Option<Gc<S>>,
            }

            const SIZE: usize = size_of::<GcBox<S>>();
            const COUNT: usize = 1_000_000;

            let mut root = Gc::new(S { i: 0, next: None });
            for i in 1..COUNT {
                root = Gc::new(S {
                    i,
                    next: Some(root),
                });
            }

            Harness::assert_bytes_allocated();
            Harness::assert_exact_bytes_allocated(SIZE * COUNT);

            drop(root);
            force_collect();
            Harness::assert_empty_gc();
        });
    }

    #[test]
    fn gc_threshold_grows_and_shrinks_with_live_heap() {
        run_test(|| {
            let initial = crate::stats().threshold;
            assert_eq!(initial, crate::DEFAULT_THRESHOLD);

            // Allocate a large live graph (> 10 MiB) to force automatic collection and threshold growth.
            let mut live: Vec<Gc<[u64; 128]>> = Vec::new();
            let count = (initial / size_of::<GcBox<[u64; 128]>>()) + 2048;
            for i in 0..count {
                live.push(Gc::new([i as u64; 128]));
            }
            let grown = crate::stats();
            assert!(
                grown.collections >= 1,
                "should have collected at least once"
            );
            assert!(
                grown.threshold > initial,
                "threshold should grow with live heap: {} vs {}",
                grown.threshold,
                initial
            );

            // Drop the live spike and trigger one more automatic collection to verify threshold shrinks back.
            drop(live);
            let mut trash = Vec::new();
            let more = (grown.threshold / size_of::<GcBox<[u64; 128]>>()) + 128;
            for i in 0..more {
                trash.push(Gc::new([i as u64; 128]));
                if trash.len() > 64 {
                    trash.clear();
                }
            }
            drop(trash);
            let after = crate::stats();
            assert!(
                after.threshold <= grown.threshold,
                "threshold should shrink back after live spike drops: {} vs {}",
                after.threshold,
                grown.threshold
            );
        });
    }
}
