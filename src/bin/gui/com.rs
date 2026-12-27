//! What the windows that speak COM (drags out, drops in, the virtual files,
//! the folder dialog) have in common: the result codes, the two interface
//! ids they all answer to, and the calls on a COM object's table.
use core::ffi::c_void;
use windows_sys::core::GUID;

pub type Hresult = i32;

/// POINTL: a point of the screen, as the drag and drop calls pass it (the
/// same two numbers as POINT).
pub use windows_sys::Win32::Foundation::POINT as Point;

pub const S_OK: Hresult = 0;
pub const E_NOINTERFACE: Hresult = 0x8000_4002_u32 as i32;
pub const E_POINTER: Hresult = 0x8000_4003_u32 as i32;
pub const E_FAIL: Hresult = 0x8000_4005_u32 as i32;

pub const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_C000_000000000046);
pub const IID_IDATAOBJECT: GUID = GUID::from_u128(0x0000010E_0000_0000_C000_000000000046);

/// Whether two interface ids are the same.
pub fn same(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

/// Method `index` of a COM object's table.
///
/// # Safety
/// `object` is a live COM pointer and `F` is the signature of that method.
pub unsafe fn method<F: Copy>(object: *mut c_void, index: usize) -> F {
    let table = *object.cast::<*const *const c_void>();
    core::mem::transmute_copy(&*table.add(index))
}

/// Releases one reference of a COM object.
///
/// # Safety
/// `object` is a live COM pointer owning the reference given up here.
pub unsafe fn release(object: *mut c_void) {
    method::<unsafe extern "system" fn(*mut c_void) -> u32>(object, 2)(object);
}

/// IUnknown::QueryInterface.
///
/// # Safety
/// `object` is a live COM pointer.
pub unsafe fn query_interface(object: *mut c_void, iid: &GUID) -> Option<*mut c_void> {
    let mut out = core::ptr::null_mut();
    let hr = method::<unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Hresult>(
        object, 0,
    )(object, iid, &mut out);
    (hr >= 0 && !out.is_null()).then_some(out)
}

/// A COM pointer that gives its reference back when it goes out of scope.
pub struct Owned(pub *mut c_void);

impl Owned {
    /// Takes over the reference `p` holds; `None` for NULL.
    pub fn new(p: *mut c_void) -> Option<Owned> {
        (!p.is_null()).then_some(Owned(p))
    }

    /// QueryInterface, owned.
    ///
    /// # Safety
    /// The pointer is a live COM pointer.
    pub unsafe fn query(&self, iid: &GUID) -> Option<Owned> {
        query_interface(self.0, iid).and_then(Owned::new)
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: owns one reference.
        unsafe { release(self.0) };
    }
}

/// `AddRef` and `Release` of an object that is a `Box<$ty>` with a
/// `refs: Cell<u32>` field and whose first field is its table. `$last` (when
/// given) sees the object before the last reference frees it.
macro_rules! com_refs {
    ($ty:ty, $add_ref:ident, $release:ident $(, |$o:ident| $last:block)?) => {
        unsafe extern "system" fn $add_ref(this: *mut core::ffi::c_void) -> u32 {
            let object = &*this.cast::<$ty>();
            object.refs.set(object.refs.get() + 1);
            object.refs.get()
        }

        unsafe extern "system" fn $release(this: *mut core::ffi::c_void) -> u32 {
            let left = {
                let object = &*this.cast::<$ty>();
                let left = object.refs.get() - 1;
                object.refs.set(left);
                $(if left == 0 {
                    let $o = object;
                    $last
                })?
                left
            };
            if left == 0 {
                drop(Box::from_raw(this.cast::<$ty>()));
            }
            left
        }
    };
}
pub(crate) use com_refs;

/// `QueryInterface` of an object with one table: it answers `IUnknown` and the
/// listed interfaces with itself.
macro_rules! com_query {
    ($query:ident, $add_ref:ident, $($iid:ident),+) => {
        unsafe extern "system" fn $query(
            this: *mut core::ffi::c_void,
            iid: *const windows_sys::core::GUID,
            out: *mut *mut core::ffi::c_void,
        ) -> $crate::com::Hresult {
            if iid.is_null() || out.is_null() {
                return $crate::com::E_POINTER;
            }
            let want = &*iid;
            if $crate::com::same(want, &$crate::com::IID_IUNKNOWN) $(|| $crate::com::same(want, &$iid))+ {
                *out = this;
                $add_ref(this);
                $crate::com::S_OK
            } else {
                *out = core::ptr::null_mut();
                $crate::com::E_NOINTERFACE
            }
        }
    };
}
pub(crate) use com_query;
