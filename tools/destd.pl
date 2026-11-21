#!/usr/bin/perl -pi
# Mechanical rewrite of `std::` paths to their `core::` / `alloc::` equivalents.
# Hash collections are left alone: they need a per-crate replacement.
s/\bstd::borrow::(Borrow|BorrowMut)\b/core::borrow::$1/g;
s/\bstd::(any|cell|clone|cmp|convert|default|fmt|hash|hint|iter|marker|mem|num|ops|option|ptr|result|slice|str|array|char|future|pin|task|ffi::c_void|time::Duration|sync::atomic|panic::Location|error::Error|u8|u16|u32|u64|u128|usize|i8|i16|i32|i64|i128|isize|f32|f64)\b/core::$1/g;
s/\bstd::(boxed|borrow|collections::(?:BTreeMap|BTreeSet|VecDeque|BinaryHeap|btree_map|btree_set|vec_deque)|format|rc|string|sync::(?:Arc|Weak)|vec)\b/alloc::$1/g;
