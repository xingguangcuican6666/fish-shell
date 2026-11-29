use fish_common::{assert_send, assert_sync};
#[cfg(unix)]
use std::ffi::CStr;
use std::ffi::c_char;
#[cfg(unix)]
use std::ffi::CString;
use std::marker::PhantomData;
use std::pin::Pin;
use std::ptr;

/// The string type used for argv/envp. NUL-terminated UTF-8 on Unix; NUL-terminated UTF-16 on
/// Windows (see [`fish_widestring::WZString`]), which is what `CreateProcessW` consumes.
#[cfg(unix)]
pub type ZString = CString;
#[cfg(windows)]
pub type ZString = fish_widestring::WZString;

/// This supports the null-terminated array of NUL-terminated strings consumed by exec.
/// Given a list of strings, construct a vector of pointers to those strings contents.
/// This is used for building null-terminated arrays of null-terminated strings.
struct NullTerminatedArray<'p, T: 'p> {
    pointers: Box<[*const c_char]>,
    _phantom: PhantomData<&'p [T]>,
}

/// A string that can supply a pointer to its NUL-terminated contents. `CStr` on Unix;
/// [`fish_widestring::WZString`] on Windows.
trait ZStringLike {
    fn zptr(&self) -> *const c_char;
}

#[cfg(unix)]
impl ZStringLike for CString {
    fn zptr(&self) -> *const c_char {
        self.as_ptr()
    }
}

#[cfg(unix)]
impl ZStringLike for CStr {
    fn zptr(&self) -> *const c_char {
        self.as_ptr()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{NullTerminatedArray, OwningNullTerminatedArray};
    use std::ffi::{CStr, CString};
    use std::ptr;

    #[test]
    fn test_null_terminated_array() {
        let owned_strs = &[CString::new("foo").unwrap(), CString::new("bar").unwrap()];
        let strs = owned_strs.iter().map(|s| s.as_c_str()).collect::<Vec<_>>();
        let arr = NullTerminatedArray::new(&strs);
        let ptr = arr.get();
        unsafe {
            assert_eq!(CStr::from_ptr(*ptr).to_str().unwrap(), "foo");
            assert_eq!(CStr::from_ptr(*ptr.add(1)).to_str().unwrap(), "bar");
            assert_eq!(*ptr.add(2), ptr::null());
        }
    }

    #[test]
    fn test_owning_null_terminated_array() {
        let owned_strs = vec![CString::new("foo").unwrap(), CString::new("bar").unwrap()];
        let arr = OwningNullTerminatedArray::new(owned_strs);
        let ptr = arr.get();
        unsafe {
            assert_eq!(CStr::from_ptr(*ptr).to_str().unwrap(), "foo");
            assert_eq!(CStr::from_ptr(*ptr.add(1)).to_str().unwrap(), "bar");
            assert_eq!(*ptr.add(2), ptr::null());
        }
        assert_eq!(arr.len(), 2);
        let mut iter = arr.iter();
        assert_eq!(iter.next().map(|s| s.to_str().unwrap()), Some("foo"));
        assert_eq!(iter.next().map(|s| s.to_str().unwrap()), Some("bar"));
        assert_eq!(iter.next(), None);
    }
}

/// Forwarding impl so callers may pass slices of references (e.g. `&[&CStr]`).

#[cfg(windows)]
impl ZStringLike for fish_widestring::WZString {
    fn zptr(&self) -> *const c_char {
        self.as_wide_ptr().cast()
    }
}

impl<'p, T: ZStringLike + 'p> NullTerminatedArray<'p, T> {
    /// Return the list of pointers, appropriate for envp or argv.
    /// Note this returns a mutable array of const strings. The caller may rearrange the strings but
    /// not modify their contents.
    /// We freely give out mutable pointers even though we are not mut; this is because most of the uses
    /// expect the array to be mutable even though fish does not mutate it, so it's either this or cast
    /// away the const at the call site.
    pub fn get(&self) -> *mut *const c_char {
        assert!(
            !self.pointers.is_empty() && self.pointers.last().unwrap().is_null(),
            "Should have null terminator"
        );
        self.pointers.as_ptr().cast_mut()
    }
    /// Construct from a list of "strings".
    /// This holds pointers into the strings.
    pub fn new(strs: &'p [T]) -> Self {
        let mut pointers = Vec::new();
        pointers.reserve_exact(1 + strs.len());
        for s in strs {
            pointers.push(s.zptr());
        }
        pointers.push(ptr::null());
        NullTerminatedArray {
            pointers: pointers.into_boxed_slice(),
            _phantom: PhantomData,
        }
    }
}

/// Safety: NullTerminatedArray is Send and Sync because it's immutable.
unsafe impl<T> Send for NullTerminatedArray<'_, T> {}
unsafe impl<T> Sync for NullTerminatedArray<'_, T> {}

/// A container which exposes a null-terminated array of pointers to strings that it owns.
/// This is useful for persisted null-terminated arrays, e.g. the exported environment variable
/// list. This assumes u8, since we don't need this for wide chars.
pub struct OwningNullTerminatedArray {
    // Note that null_terminated_array holds pointers into our boxed strings.
    // The 'static is a lie.
    strings: Pin<Box<[ZString]>>,
    null_terminated_array: NullTerminatedArray<'static, ZString>,
}

const _: () = assert_send::<OwningNullTerminatedArray>();
const _: () = assert_sync::<OwningNullTerminatedArray>();

impl OwningNullTerminatedArray {
    pub fn get(&self) -> *mut *const c_char {
        self.null_terminated_array.get()
    }
    pub fn get_mut(&self) -> *mut *mut c_char {
        self.get().cast()
    }
    /// Construct, taking ownership of a list of strings.
    pub fn new(strs: Vec<ZString>) -> Self {
        let strings = strs.into_boxed_slice();
        // Safety: we're pinning the strings, so they won't move.
        let string_slice: &'static [ZString] = unsafe { std::mem::transmute(&*strings) };
        OwningNullTerminatedArray {
            strings: Pin::from(strings),
            null_terminated_array: NullTerminatedArray::new(string_slice),
        }
    }
    /// Copy out the owned strings' contents as a boxed slice of `CString`s. Only meaningful on
    /// Unix; on Windows callers use [`iter`] and convert to their own representation.
    #[cfg(unix)]
    pub fn to_cstrings(&self) -> Vec<CString> {
        self.strings.iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.strings.len()
    }
    pub fn iter(&self) -> impl Iterator<Item = &ZString> {
        self.strings.iter()
    }
}

#[cfg(unix)]
impl<T: ZStringLike + ?Sized> ZStringLike for &T {
    fn zptr(&self) -> *const c_char {
        (**self).zptr()
    }
}
