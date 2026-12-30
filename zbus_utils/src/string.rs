//! Strings of the D-Bus and GVariant wire formats.

use std::str;

/// The string in `bytes`, if they are UTF-8 without any null bytes.
#[inline]
pub fn from_bytes(bytes: &[u8]) -> Option<&str> {
    // Most strings are ASCII, for which one look at the bytes is enough.
    if any_byte(bytes, find_null_or_non_ascii) {
        return from_non_ascii(bytes);
    }

    // SAFETY: `any_byte` has looked at all the bytes, and `find_null_or_non_ascii` finds each one
    // that isn't ASCII. So they are all ASCII, which is UTF-8.
    Some(unsafe { str::from_utf8_unchecked(bytes) })
}

/// What `from_bytes` returns for bytes that have a null byte, or one that isn't ASCII.
fn from_non_ascii(bytes: &[u8]) -> Option<&str> {
    if any_byte(bytes, find_null) {
        return None;
    }

    str::from_utf8(bytes).ok()
}

/// Whether `find` finds one of the bytes that it looks for in `bytes`.
///
/// `find` gets words of 8 bytes. It sets the top bit of at least one byte of its result if it finds
/// something, and none otherwise. A word can have some of `bytes` twice, and bytes of 1 that aren't
/// in `bytes`. So `find` must not look for bytes of 1.
#[inline(always)]
fn any_byte<F>(bytes: &[u8], find: F) -> bool
where
    F: Fn(u64) -> u64,
{
    let len = bytes.len();
    let u32_at = |i: usize| u64::from(u32::from_ne_bytes(bytes[i..i + 4].try_into().unwrap()));
    let tops = match len {
        0 => return false,
        // The bytes, some of them twice, in a word whose other bytes are 1. This is faster than a
        // loop over the bytes.
        1..=3 => find(
            u64::from(bytes[0])
                | u64::from(bytes[len / 2]) << 8
                | u64::from(bytes[len - 1]) << 16
                | ONES << 24,
        ),
        // The first 4 bytes and the last 4, which overlap unless there are 8.
        4..=8 => find(u32_at(0) | u32_at(len - 4) << 32),
        // The words, and the last 8 bytes, which overlap the last word unless it ends the bytes.
        _ => {
            let (words, _) = bytes.as_chunks::<8>();
            let last = bytes.last_chunk::<8>().expect("more than 8 bytes");
            words
                .iter()
                .fold(find(u64::from_ne_bytes(*last)), |tops, word| {
                    tops | find(u64::from_ne_bytes(*word))
                })
        }
    };

    tops & TOPS != 0
}

/// Sets a top bit if and only if `word` has a null byte, or one that isn't ASCII.
///
/// A byte that isn't ASCII has its top bit set already. The lowest null byte becomes 0xff, as the
/// bytes below it don't borrow from it. If all bytes are 1 to 0x7f, none of them borrows, so none
/// gets its top bit set.
#[inline(always)]
fn find_null_or_non_ascii(word: u64) -> u64 {
    word.wrapping_sub(ONES) | word
}

/// Sets a top bit if and only if `word` has a null byte.
///
/// The lowest null byte becomes 0xff, as the bytes below it don't borrow from it. Without a null
/// byte, none of the bytes borrows, so the only top bits set are those that `word` has set too, and
/// `!word` clears them.
#[inline(always)]
fn find_null(word: u64) -> u64 {
    word.wrapping_sub(ONES) & !word
}

const ONES: u64 = u64::from_ne_bytes([0x01; 8]);
const TOPS: u64 = u64::from_ne_bytes([0x80; 8]);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_strings;

    #[test]
    fn same_as_reference() {
        test_strings::for_each(|bytes| {
            assert_eq!(from_bytes(bytes), reference(bytes), "{bytes:?}");
        });
    }

    #[test]
    fn same_as_reference_at_each_position() {
        // Bytes at the edges of what is allowed, and characters of 2, 3 and 4 bytes.
        let parts = [
            &b"\0"[..],
            b"\x01",
            b"\x7f",
            b"\x80",
            b"\xff",
            "ä".as_bytes(),
            "€".as_bytes(),
            "𝄞".as_bytes(),
        ];
        // Up to a few words, with two of these parts among ASCII letters.
        for len in 0..=25 {
            for first in 0..len {
                for second in first + 1..=len {
                    for (a, b) in parts.iter().flat_map(|a| parts.iter().map(move |b| (a, b))) {
                        let mut bytes = vec![b'a'; len];
                        for (at, part) in [(first, a), (second, b)] {
                            if let Some(place) = bytes.get_mut(at..at + part.len()) {
                                place.copy_from_slice(part);
                            }
                        }
                        assert_eq!(from_bytes(&bytes), reference(&bytes), "{bytes:?}");
                    }
                }
            }
        }
    }

    fn reference(bytes: &[u8]) -> Option<&str> {
        str::from_utf8(bytes)
            .ok()
            .filter(|string| !string.contains('\0'))
    }
}
