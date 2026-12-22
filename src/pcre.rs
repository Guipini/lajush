//! Perl's patterns for `grep -P`, run by PCRE2 itself with the settings GNU grep 3.12 gives it. (`rg -P` uses ripgrep's own `grep-pcre2`.)

use std::cell::{Cell, RefCell};
use std::ptr::{self, NonNull};

use pcre2_sys as sys;

/// The stack a search starts with, PCRE2's own size; one that needs more gets twice as much each time, up to [`MOST`].
const STACK: usize = 32 << 10;
/// Beyond this a pattern is taken to have run away.
const MOST: usize = 1 << 30;
/// The smallest page of memory there is.
const PAGE: usize = 4 << 10;

/// A compiled pattern, with room for one search at a time.
/// On ARM64 PCRE2 10.46 reads the 16 bytes around the end of a text too (`ffcs` in `pcre2_jit_neon_inc.h`), so a text whose end may be no memory is copied first: an empty one, which Rust may place at address 1, and one that ends with a page.
pub(crate) struct Pcre {
    code: NonNull<sys::pcre2_code_8>,
    found: NonNull<sys::pcre2_match_data_8>,
    stack: RefCell<Option<Stack>>,
    size: Cell<usize>,
}

/// More stack than PCRE2 has by itself, and what tells a search of it.
struct Stack {
    context: NonNull<sys::pcre2_match_context_8>,
    memory: NonNull<sys::pcre2_jit_stack_8>,
}

impl Stack {
    /// @param size: in bytes.
    fn new(size: usize) -> Option<Self> {
        // SAFETY: null stands for the default memory functions; each result is checked, and freed once, in `drop`.
        unsafe {
            let memory = NonNull::new(sys::pcre2_jit_stack_create_8(size / 2, size, ptr::null_mut()))?;
            let Some(context) = NonNull::new(sys::pcre2_match_context_create_8(ptr::null_mut())) else {
                sys::pcre2_jit_stack_free_8(memory.as_ptr());
                return None;
            };
            sys::pcre2_jit_stack_assign_8(context.as_ptr(), None, memory.as_ptr().cast());
            Some(Self { context, memory })
        }
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        // SAFETY: both came from PCRE2 in `new`, and nothing else holds them.
        unsafe {
            sys::pcre2_match_context_free_8(self.context.as_ptr());
            sys::pcre2_jit_stack_free_8(self.memory.as_ptr());
        }
    }
}

impl Drop for Pcre {
    fn drop(&mut self) {
        // SAFETY: both came from PCRE2 in `new`, and nothing else holds them.
        unsafe {
            sys::pcre2_match_data_free_8(self.found.as_ptr());
            sys::pcre2_code_free_8(self.code.as_ptr());
        }
    }
}

/// @param code: an error of PCRE2. @returns its words for it.
fn message(code: i32) -> String {
    let mut text = [0u8; 256];
    // SAFETY: PCRE2 writes at most the length given, a final NUL included.
    let len = unsafe { sys::pcre2_get_error_message_8(code, text.as_mut_ptr(), text.len()) };
    let len = usize::try_from(len).unwrap_or_else(|_| text.iter().position(|b| *b == 0).unwrap_or(text.len()));
    String::from_utf8_lossy(&text[..len.min(text.len())]).into_owned()
}

impl Pcre {
    /// @param pattern: in Perl's syntax. @param ignore_case: `-i`. @param line: `-x`. @param word: `-w`, which counts only without `line`.
    pub(crate) fn new(pattern: &[u8], ignore_case: bool, line: bool, word: bool) -> Result<Self, String> {
        let words;
        let pattern = if word && !line {
            words = [br"(?<!\w)(?:", pattern, br")(?!\w)"].concat();
            &words
        } else {
            pattern
        };
        let mut flags = sys::PCRE2_DOLLAR_ENDONLY | sys::PCRE2_UTF | sys::PCRE2_MATCH_INVALID_UTF | sys::PCRE2_UCP;
        if ignore_case {
            flags |= sys::PCRE2_CASELESS;
        }
        let extra = sys::PCRE2_EXTRA_ASCII_BSD | if line { sys::PCRE2_EXTRA_MATCH_LINE } else { 0 };
        let (mut error, mut at) = (0, 0);
        // SAFETY: the pattern is given with its length; every result is checked before use and freed once, here or in `drop`.
        unsafe {
            let context = NonNull::new(sys::pcre2_compile_context_create_8(ptr::null_mut())).ok_or("memory exhausted")?;
            sys::pcre2_set_compile_extra_options_8(context.as_ptr(), extra);
            let code = sys::pcre2_compile_8(pattern.as_ptr(), pattern.len(), flags, &mut error, &mut at, context.as_ptr());
            sys::pcre2_compile_context_free_8(context.as_ptr());
            let code = NonNull::new(code).ok_or_else(|| message(error))?;
            let Some(found) = NonNull::new(sys::pcre2_match_data_create_from_pattern_8(code.as_ptr(), ptr::null_mut())) else {
                sys::pcre2_code_free_8(code.as_ptr());
                return Err("memory exhausted".to_owned());
            };
            sys::pcre2_jit_compile_8(code.as_ptr(), sys::PCRE2_JIT_COMPLETE);
            Ok(Self { code, found, stack: RefCell::new(None), size: Cell::new(STACK) })
        }
    }

    /// The first match in a line. @param line: the line, without its end. @param at: where to start. @returns its start and end, or what stopped the search.
    pub(crate) fn find(&self, line: &[u8], at: usize) -> Result<Option<(usize, usize)>, String> {
        let copy;
        let line = if line.is_empty() || line.as_ptr_range().end.addr().is_multiple_of(PAGE) {
            copy = [line, b"\0"].concat();
            &copy[..line.len()]
        } else {
            line
        };
        let options = if at == 0 { 0 } else { sys::PCRE2_NOTBOL };
        loop {
            let mut stack = self.stack.borrow_mut();
            let context = stack.as_ref().map_or(ptr::null_mut(), |stack| stack.context.as_ptr());
            // SAFETY: the line is given with its length and `at` is within it; `found` was made for this pattern, and only this search uses it.
            let (code, ends) = unsafe {
                let code = sys::pcre2_match_8(self.code.as_ptr(), line.as_ptr(), line.len(), at, options, self.found.as_ptr(), context);
                let ends = sys::pcre2_get_ovector_pointer_8(self.found.as_ptr());
                (code, if code < 0 { (0, 0) } else { (*ends, *ends.add(1)) })
            };
            return match code {
                0.. => Ok(Some(ends)),
                sys::PCRE2_ERROR_NOMATCH => Ok(None),
                sys::PCRE2_ERROR_JIT_STACKLIMIT if self.size.get() < MOST => {
                    self.size.set(self.size.get() * 2);
                    *stack = Some(Stack::new(self.size.get()).ok_or("memory exhausted")?);
                    continue;
                }
                sys::PCRE2_ERROR_NOMEMORY => Err("memory exhausted".to_owned()),
                sys::PCRE2_ERROR_JIT_STACKLIMIT => Err("exhausted PCRE JIT stack".to_owned()),
                sys::PCRE2_ERROR_MATCHLIMIT => Err("exceeded PCRE's backtracking limit".to_owned()),
                sys::PCRE2_ERROR_DEPTHLIMIT => Err("exceeded PCRE's nested backtracking limit".to_owned()),
                sys::PCRE2_ERROR_RECURSELOOP => Err("PCRE detected recurse loop".to_owned()),
                sys::PCRE2_ERROR_HEAPLIMIT => Err("exceeded PCRE's heap limit".to_owned()),
                code => Err(format!("internal PCRE error: {code}")),
            };
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{PAGE, Pcre};

    #[test]
    fn a_text_may_end_where_memory_does() {
        // SAFETY: the page size of this system is asked for; two pages of new memory are mapped, the second is made unreadable, and only the first is used.
        let text = unsafe {
            let page = usize::try_from(libc::sysconf(libc::_SC_PAGESIZE)).unwrap();
            assert!(page.is_multiple_of(PAGE));
            let (access, kind) = (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS);
            let memory = libc::mmap(std::ptr::null_mut(), 2 * page, access, kind, -1, 0);
            assert_ne!(memory, libc::MAP_FAILED);
            let memory = memory.cast::<u8>();
            assert_eq!(libc::mprotect(memory.add(page).cast(), page, libc::PROT_NONE), 0);
            memory.write_bytes(b'o', page);
            std::slice::from_raw_parts(memory, page)
        };
        for pattern in ["o$", "(?i)ox", "ox?$", "[oO]x", "ab", "o", ""] {
            let pcre = Pcre::new(pattern.as_bytes(), false, false, false).unwrap();
            for len in 0..40 {
                let line = &text[text.len() - len..];
                let want = match pattern {
                    "" => Some((0, 0)),
                    "o" => (len > 0).then_some((0, 1)),
                    "o$" | "ox?$" => (len > 0).then(|| (len - 1, len)),
                    _ => None,
                };
                assert_eq!(pcre.find(line, 0), Ok(want), "{pattern} {len}");
                assert!(pcre.find(line, len).is_ok_and(|found| found.is_none() || pattern.is_empty()));
            }
            assert_eq!(pcre.find(b"", 0), Ok(pattern.is_empty().then_some((0, 0))));
        }
    }
}
