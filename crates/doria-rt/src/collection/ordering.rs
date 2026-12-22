//! Ordering for priority queues and sorted collections.
//!
//! An operation chooses its element type once, so its loop reads and compares
//! that type directly. Ordered elements are never nullable.

use core::cmp::Ordering;
use core::marker::PhantomData;

use super::*;

/// Each element of a heap has this many children. Four make it half as deep as
/// two, and choosing among them takes no unpredictable branch.
const CHILDREN: usize = 4;

/// An element as its collection stores it.
trait Element: Copy {
    /// The element that a runtime call passes as `word`.
    fn from_word(word: u64) -> Self;
    unsafe fn order(self, other: Self) -> Ordering;
}

macro_rules! integer_elements {
    ($($integer:ident),*) => {$(
        impl Element for $integer {
            #[inline(always)]
            fn from_word(word: u64) -> Self {
                word as $integer
            }

            #[inline(always)]
            unsafe fn order(self, other: Self) -> Ordering {
                self.cmp(&other)
            }
        }
    )*};
}

integer_elements!(i8, i16, i32, i64, u8, u16, u32, u64);

/// A signed key narrower than the word it takes. Zeros fill the rest, so an
/// unsigned key has the order of its word and this one does not.
#[derive(Clone, Copy)]
#[repr(transparent)]
struct Key<Type> {
    word: u64,
    of: PhantomData<Type>,
}

impl<Type: Element> Element for Key<Type> {
    #[inline(always)]
    fn from_word(word: u64) -> Self {
        Key {
            word,
            of: PhantomData,
        }
    }

    #[inline(always)]
    unsafe fn order(self, other: Self) -> Ordering {
        Type::from_word(self.word).order(Type::from_word(other.word))
    }
}

#[derive(Clone, Copy)]
#[repr(transparent)]
struct Text(*const DrStringV1);

impl Element for Text {
    #[inline(always)]
    fn from_word(word: u64) -> Self {
        Text(word as *const DrStringV1)
    }

    #[inline(always)]
    unsafe fn order(self, other: Self) -> Ordering {
        crate::dr_v1_string_compare(self.0, other.0).cmp(&0)
    }
}

/// Runs `$body` for the elements of `$collection`, or for its keys.
macro_rules! with_elements {
    ($collection:expr, $keyed:expr, |$elements:ident| $body:expr) => {
        with_elements!(@types $collection, $keyed, $elements, $body,
            values: COMPARE_SIGNED_8 => i8, COMPARE_SIGNED_16 => i16,
                COMPARE_SIGNED_32 => i32, COMPARE_SIGNED_64 => i64,
                COMPARE_UNSIGNED_8 | COMPARE_BOOL => u8, COMPARE_UNSIGNED_16 => u16,
                COMPARE_UNSIGNED_32 => u32, COMPARE_UNSIGNED_64 => u64;
            keys: COMPARE_SIGNED_8 => Key<i8>, COMPARE_SIGNED_16 => Key<i16>,
                COMPARE_SIGNED_32 => Key<i32>, COMPARE_SIGNED_64 => i64,
                COMPARE_UNSIGNED_8 | COMPARE_UNSIGNED_16 | COMPARE_UNSIGNED_32
                | COMPARE_UNSIGNED_64 | COMPARE_BOOL => u64)
    };
    (@types $collection:expr, $keyed:expr, $elements:ident, $body:expr,
        values: $($($value:ident)|+ => $value_type:ty),*;
        keys: $($($key:ident)|+ => $key_type:ty),*) => {
        match ((*$collection).comparator, $keyed) {
            $(($($value)|+, false) => {
                let $elements = Elements::<$value_type>::of_values($collection);
                $body
            })*
            $(($($key)|+, true) => {
                let $elements = Elements::<$key_type>::of_keys($collection);
                $body
            })*
            // Comparing text makes calls, which integers must not save registers for.
            (COMPARE_STRING, keyed) => outlined(|| {
                let $elements = if keyed {
                    Elements::<Text>::of_keys($collection)
                } else {
                    Elements::<Text>::of_values($collection)
                };
                $body
            }),
            _ => collection_panic(b"P1001"),
        }
    };
}

#[inline(never)]
fn outlined<Output>(operation: impl FnOnce() -> Output) -> Output {
    operation()
}

#[inline(never)]
unsafe fn swap_slots(left: *mut u8, right: *mut u8, size: usize) {
    ptr::swap_nonoverlapping(left, right, size);
}

/// The elements of a collection, or its keys with the values they carry.
#[derive(Clone, Copy)]
struct Elements<Type> {
    first: *mut Type,
    /// Null unless the elements are keys.
    values: *mut u8,
    value_stride: usize,
}

impl<Type: Element> Elements<Type> {
    unsafe fn of_values(collection: *const DrCollectionV1) -> Self {
        debug_assert!((*collection).kind != KIND_DEQUE);
        if (*collection).value_width as usize != mem::size_of::<Type>() {
            collection_panic(b"P1001");
        }
        Self {
            first: (*collection).values.cast(),
            values: ptr::null_mut(),
            value_stride: 0,
        }
    }

    unsafe fn of_keys(collection: *const DrCollectionV1) -> Self {
        Self {
            first: (*collection).keys.cast(),
            values: (*collection).values,
            value_stride: (*collection).value_stride,
        }
    }

    #[inline(always)]
    unsafe fn swap_carried(self, left: usize, right: usize) {
        if !self.values.is_null() {
            swap_slots(
                self.values.add(left * self.value_stride),
                self.values.add(right * self.value_stride),
                self.value_stride,
            );
        }
    }

    /// Moves the element at `hole` up while its parent is greater.
    #[inline(always)]
    unsafe fn sift_up(self, mut hole: usize) {
        let moving = *self.first.add(hole);
        while hole != 0 {
            let parent = (hole - 1) / CHILDREN;
            let element = *self.first.add(parent);
            if element.order(moving) != Ordering::Greater {
                break;
            }
            *self.first.add(hole) = element;
            hole = parent;
        }
        *self.first.add(hole) = moving;
    }

    /// Puts an element at `hole` or below it: each child that belongs before
    /// the element moves up. The least element comes first, or the greatest.
    #[inline(never)]
    unsafe fn sift_down<const GREATEST: bool>(self, mut hole: usize, length: usize, moving: Type) {
        let before = if GREATEST {
            Ordering::Greater
        } else {
            Ordering::Less
        };
        loop {
            let start = hole * CHILDREN + 1;
            let (child, element) = if start + CHILDREN <= length {
                let left = self.first_of(start, start + 1, before);
                let right = self.first_of(start + 2, start + 3, before);
                if right.1.order(left.1) == before {
                    right
                } else {
                    left
                }
            } else if start < length {
                let mut first = (start, *self.first.add(start));
                for index in start + 1..length {
                    let element = *self.first.add(index);
                    if element.order(first.1) == before {
                        first = (index, element);
                    }
                }
                first
            } else {
                break;
            };
            if element.order(moving) != before {
                break;
            }
            *self.first.add(hole) = element;
            self.swap_carried(hole, child);
            hole = child;
        }
        *self.first.add(hole) = moving;
    }

    #[inline(always)]
    unsafe fn first_of(self, left: usize, right: usize, before: Ordering) -> (usize, Type) {
        let (left_element, right_element) = (*self.first.add(left), *self.first.add(right));
        if right_element.order(left_element) == before {
            (right, right_element)
        } else {
            (left, left_element)
        }
    }

    /// Orders the elements so that no child belongs before its parent.
    #[inline(always)]
    unsafe fn build<const GREATEST: bool>(self, length: usize) {
        for root in (0..length.div_ceil(CHILDREN)).rev() {
            self.sift_down::<GREATEST>(root, length, *self.first.add(root));
        }
    }

    #[inline(always)]
    unsafe fn sort(self, length: usize) {
        self.build::<true>(length);
        for end in (1..length).rev() {
            let moving = *self.first.add(end);
            *self.first.add(end) = *self.first;
            self.swap_carried(0, end);
            self.sift_down::<true>(0, end, moving);
        }
    }

    /// Where `value` is, or belongs.
    #[inline(always)]
    unsafe fn position(self, length: usize, value: Type) -> Result<usize, usize> {
        let mut low = 0;
        let mut high = length;
        while low < high {
            let middle = low + (high - low) / 2;
            match (*self.first.add(middle)).order(value) {
                Ordering::Less => low = middle + 1,
                Ordering::Greater => high = middle,
                Ordering::Equal => return Ok(middle),
            }
        }
        Err(low)
    }
}

/// Moves the last element of a priority queue to its place.
pub(super) unsafe fn place_last(queue: *mut DrCollectionV1) {
    let last = (*queue).length - 1;
    with_elements!(queue, false, |elements| elements.sift_up(last))
}

/// Removes and returns the first element of a priority queue that is not empty.
pub(super) unsafe fn remove_first(queue: *mut DrCollectionV1) -> u64 {
    let first = read_value(queue, 0);
    let length = (*queue).length - 1;
    (*queue).length = length;
    if length != 0 {
        with_elements!(queue, false, |elements| {
            let last = *elements.first.add(length);
            elements.sift_down::<false>(0, length, last);
        });
    }
    first
}

/// Orders the unordered elements of a priority queue.
pub(super) unsafe fn build_queue(queue: *mut DrCollectionV1) {
    let length = (*queue).length;
    if length > 1 {
        with_elements!(queue, false, |elements| elements.build::<false>(length));
    }
}

pub(super) unsafe fn sort_ordered(collection: *mut DrCollectionV1, keyed: bool) {
    let length = (*collection).length;
    if length > 1 {
        with_elements!(collection, keyed, |elements| elements.sort(length));
    }
}

pub(super) unsafe fn ordered_position(
    collection: *const DrCollectionV1,
    value: u64,
    keyed: bool,
) -> Result<usize, usize> {
    let length = (*collection).length;
    if length == 0 {
        return Err(0);
    }
    with_elements!(collection, keyed, |elements| elements
        .position(length, Element::from_word(value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every ordered type with its stored width and whether it is signed.
    const INTEGERS: [(u8, u8, bool); 9] = [
        (COMPARE_SIGNED_8, 1, true),
        (COMPARE_SIGNED_16, 2, true),
        (COMPARE_SIGNED_32, 4, true),
        (COMPARE_SIGNED_64, 8, true),
        (COMPARE_UNSIGNED_8, 1, false),
        (COMPARE_UNSIGNED_16, 2, false),
        (COMPARE_UNSIGNED_32, 4, false),
        (COMPARE_UNSIGNED_64, 8, false),
        (COMPARE_BOOL, 1, false),
    ];

    /// Words as compiled code passes them, with zeros above the type's bytes.
    fn words(length: usize, comparator: u8, width: u8) -> Vec<u64> {
        let mut state = length as u64 + 1;
        (0..length)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let bits = if comparator == COMPARE_BOOL {
                    1
                } else {
                    u32::from(width) * 8
                };
                (state >> 3).rotate_left(29) >> (64 - bits)
            })
            .collect()
    }

    fn number(word: u64, width: u8, signed: bool) -> i128 {
        let unused = 64 - u32::from(width) * 8;
        if signed {
            i128::from(((word << unused) as i64) >> unused)
        } else {
            i128::from(word)
        }
    }

    unsafe fn drain(queue: *mut DrCollectionV1) -> Vec<u64> {
        let mut drained = Vec::new();
        let mut found = 1;
        loop {
            let word = pop(queue, &mut found);
            if found == 0 {
                return drained;
            }
            drained.push(word);
        }
    }

    /// Equal elements cannot be told apart, so the heap's arrangement cannot
    /// show in the order a queue returns them.
    #[test]
    fn only_identical_elements_compare_as_equal() {
        unsafe fn check<Type: Element>(words: &[u64]) {
            for left in words {
                for right in words {
                    let order = Type::from_word(*left).order(Type::from_word(*right));
                    assert_eq!(order == Ordering::Equal, left == right, "{left} {right}");
                }
            }
        }
        let words = |comparator, width| {
            let mut words = words(200, comparator, width);
            words.extend([0, 1, 1 << (width * 8 - 1), u64::MAX >> (64 - width * 8)]);
            words
        };
        unsafe {
            check::<i8>(&words(COMPARE_SIGNED_8, 1));
            check::<i16>(&words(COMPARE_SIGNED_16, 2));
            check::<i32>(&words(COMPARE_SIGNED_32, 4));
            check::<i64>(&words(COMPARE_SIGNED_64, 8));
            check::<u8>(&words(COMPARE_UNSIGNED_8, 1));
            check::<u16>(&words(COMPARE_UNSIGNED_16, 2));
            check::<u32>(&words(COMPARE_UNSIGNED_32, 4));
            check::<u64>(&words(COMPARE_UNSIGNED_64, 8));
            check::<Key<i8>>(&words(COMPARE_SIGNED_8, 1));
            check::<Key<i16>>(&words(COMPARE_SIGNED_16, 2));
            check::<Key<i32>>(&words(COMPARE_SIGNED_32, 4));

            // One letter written two ways, a prefix and a zero byte.
            let texts = ["", "a", "ab", "a\0", "\u{e9}", "e\u{301}"];
            let strings =
                texts.map(|text| crate::dr_v1_string_from_utf8(text.as_ptr(), text.len()));
            for (left, left_text) in strings.iter().zip(texts) {
                for (right, right_text) in strings.iter().zip(texts) {
                    let order = Text(*left).order(Text(*right));
                    assert_eq!(order, left_text.as_bytes().cmp(right_text.as_bytes()));
                }
            }
            for string in strings {
                crate::dr_v1_string_release(string);
            }
        }
    }

    #[test]
    fn queues_and_sorted_sets_order_every_integer_type() {
        for (comparator, width, signed) in INTEGERS {
            for length in 0..90 {
                let words = words(length, comparator, width);
                let mut expected = words.clone();
                expected.sort_by_key(|word| number(*word, width, signed));
                unsafe {
                    // Half of the elements come before the queue is ordered.
                    let queue = new_stage26(0, false, width, KIND_PRIORITY_QUEUE, comparator);
                    for word in &words[..length / 2] {
                        push(queue, *word);
                    }
                    finalize_stage26(queue);
                    for word in &words[length / 2..] {
                        push(queue, *word);
                    }
                    assert_eq!(drain(queue), expected, "{comparator} {length}");
                    free(queue);

                    let set = new_stage26(0, false, width, KIND_SORTED_SET, comparator);
                    for word in &words {
                        push(set, *word);
                    }
                    finalize_stage26(set);
                    expected.dedup();
                    let elements = (0..(*set).length).map(|index| read_value(set, index));
                    assert_eq!(
                        elements.collect::<Vec<_>>(),
                        expected,
                        "{comparator} {length}"
                    );
                    for word in &words {
                        assert!(contains(set, *word, true, comparator));
                    }
                    free(set);
                }
            }
        }
    }

    #[test]
    fn sorted_dictionaries_order_every_key_type_and_keep_its_value() {
        for (comparator, width, signed) in INTEGERS {
            for length in 0..90 {
                let mut expected = words(length, comparator, width);
                unsafe {
                    let dictionary = new_stage26(0, true, 8, KIND_SORTED_DICTIONARY, comparator);
                    let mut replaced = 0;
                    for (index, key) in expected.iter().enumerate() {
                        if index == length / 2 {
                            finalize_stage26(dictionary);
                        }
                        keyed_set(dictionary, *key, !*key, comparator, &mut replaced);
                    }
                    if length == 0 {
                        finalize_stage26(dictionary);
                    }
                    expected.sort_by_key(|key| number(*key, width, signed));
                    expected.dedup();
                    let entries = (0..(*dictionary).length).map(|index| {
                        (
                            *(*dictionary).keys.add(index),
                            read_value(dictionary, index),
                        )
                    });
                    let expected = expected.iter().map(|key| (*key, !*key));
                    assert!(entries.eq(expected), "{comparator} {length}");
                    free(dictionary);
                }
            }
        }
    }

    #[test]
    fn queues_and_sorted_dictionaries_order_text_by_its_bytes() {
        for length in 0..90 {
            let texts = words(length, COMPARE_UNSIGNED_16, 2)
                .iter()
                .map(|word| "é".repeat(*word as usize % 3) + &word.to_string())
                .collect::<Vec<_>>();
            let mut expected = texts.clone();
            expected.sort();
            unsafe {
                let read = |word: u64| {
                    let text = word as *const DrStringV1;
                    let bytes =
                        core::slice::from_raw_parts(crate::string_bytes(text), (*text).byte_length);
                    core::str::from_utf8(bytes).unwrap().to_owned()
                };
                let queue = new_stage26(0, false, 8, KIND_PRIORITY_QUEUE, COMPARE_STRING);
                let dictionary = new_stage26(0, true, 8, KIND_SORTED_DICTIONARY, COMPARE_STRING);
                let mut replaced = 0;
                let strings = texts
                    .iter()
                    .map(|text| crate::dr_v1_string_from_utf8(text.as_ptr(), text.len()))
                    .collect::<Vec<_>>();
                for string in &strings {
                    push(queue, *string as u64);
                    keyed_set(
                        dictionary,
                        *string as u64,
                        !(*string as u64),
                        COMPARE_STRING,
                        &mut replaced,
                    );
                }
                finalize_stage26(queue);
                finalize_stage26(dictionary);
                let drained = drain(queue).into_iter().map(read);
                assert_eq!(drained.collect::<Vec<_>>(), expected, "{length}");
                expected.dedup();
                let keys = (0..(*dictionary).length).map(|index| *(*dictionary).keys.add(index));
                assert_eq!(keys.map(read).collect::<Vec<_>>(), expected, "{length}");
                free(queue);
                free(dictionary);
                for string in strings {
                    crate::dr_v1_string_release(string);
                }
            }
        }
    }
}
