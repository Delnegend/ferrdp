// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Bindgen-generated `libva` types/constants paired with a dynamic `dlopen` loader
//! for `libva.so.2` and `libva-drm.so.2`.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::mem::transmute_copy;

/// Raw `bindgen`-generated `libva` types, enums, and constants.
#[allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    missing_docs,
    unused_imports,
    unsafe_op_in_unsafe_fn,
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::missing_docs_in_private_items,
    clippy::as_conversions,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used
)]
pub mod sys {
    include!(concat!(env!("OUT_DIR"), "/va_bindings.rs"));
}

use sys::{
    VABufferID, VABufferType, VAConfigAttrib, VAConfigID, VAContextID, VADisplay, VAEntrypoint,
    VAImage, VAImageFormat, VAImageID, VAMessageCallback, VAProfile, VAStatus, VASurfaceAttrib,
    VASurfaceID,
};

/// Function pointer signature for `vaGetDisplayDRM`.
pub type VaGetDisplayDrmFn = unsafe extern "C" fn(fd: c_int) -> VADisplay;
/// Function pointer signature for `vaSetInfoCallback` / `vaSetErrorCallback`.
pub type VaSetMessageCallbackFn = unsafe extern "C" fn(
    dpy: VADisplay,
    callback: VAMessageCallback,
    user_context: *mut c_void,
) -> VAMessageCallback;
/// Function pointer signature for `vaInitialize`.
pub type VaInitializeFn =
    unsafe extern "C" fn(dpy: VADisplay, major: *mut c_int, minor: *mut c_int) -> VAStatus;
/// Function pointer signature for `vaTerminate`.
pub type VaTerminateFn = unsafe extern "C" fn(dpy: VADisplay) -> VAStatus;
/// Function pointer signature for `vaQueryVendorString`.
pub type VaQueryVendorStringFn = unsafe extern "C" fn(dpy: VADisplay) -> *const c_char;
/// Function pointer signature for `vaMaxNumProfiles`.
pub type VaMaxNumProfilesFn = unsafe extern "C" fn(dpy: VADisplay) -> c_int;
/// Function pointer signature for `vaQueryConfigProfiles`.
pub type VaQueryConfigProfilesFn = unsafe extern "C" fn(
    dpy: VADisplay,
    profile_list: *mut VAProfile,
    num_profiles: *mut c_int,
) -> VAStatus;
/// Function pointer signature for `vaMaxNumEntrypoints`.
pub type VaMaxNumEntrypointsFn = unsafe extern "C" fn(dpy: VADisplay) -> c_int;
/// Function pointer signature for `vaQueryConfigEntrypoints`.
pub type VaQueryConfigEntrypointsFn = unsafe extern "C" fn(
    dpy: VADisplay,
    profile: VAProfile,
    entrypoint_list: *mut VAEntrypoint,
    num_entrypoints: *mut c_int,
) -> VAStatus;
/// Function pointer signature for `vaGetConfigAttributes`.
pub type VaGetConfigAttributesFn = unsafe extern "C" fn(
    dpy: VADisplay,
    profile: VAProfile,
    entrypoint: VAEntrypoint,
    attrib_list: *mut VAConfigAttrib,
    num_attribs: c_int,
) -> VAStatus;
/// Function pointer signature for `vaCreateConfig`.
pub type VaCreateConfigFn = unsafe extern "C" fn(
    dpy: VADisplay,
    profile: VAProfile,
    entrypoint: VAEntrypoint,
    attrib_list: *mut VAConfigAttrib,
    num_attribs: c_int,
    config_id: *mut VAConfigID,
) -> VAStatus;
/// Function pointer signature for `vaDestroyConfig`.
pub type VaDestroyConfigFn =
    unsafe extern "C" fn(dpy: VADisplay, config_id: VAConfigID) -> VAStatus;
/// Function pointer signature for `vaCreateSurfaces`.
pub type VaCreateSurfacesFn = unsafe extern "C" fn(
    dpy: VADisplay,
    format: c_uint,
    width: c_uint,
    height: c_uint,
    surfaces: *mut VASurfaceID,
    num_surfaces: c_uint,
    attrib_list: *mut VASurfaceAttrib,
    num_attribs: c_uint,
) -> VAStatus;
/// Function pointer signature for `vaDestroySurfaces`.
pub type VaDestroySurfacesFn = unsafe extern "C" fn(
    dpy: VADisplay,
    surfaces: *mut VASurfaceID,
    num_surfaces: c_int,
) -> VAStatus;
/// Function pointer signature for `vaCreateContext`.
pub type VaCreateContextFn = unsafe extern "C" fn(
    dpy: VADisplay,
    config_id: VAConfigID,
    picture_width: c_int,
    picture_height: c_int,
    flag: c_int,
    render_targets: *mut VASurfaceID,
    num_render_targets: c_int,
    context: *mut VAContextID,
) -> VAStatus;
/// Function pointer signature for `vaDestroyContext`.
pub type VaDestroyContextFn =
    unsafe extern "C" fn(dpy: VADisplay, context: VAContextID) -> VAStatus;
/// Function pointer signature for `vaCreateBuffer`.
pub type VaCreateBufferFn = unsafe extern "C" fn(
    dpy: VADisplay,
    context: VAContextID,
    buf_type: VABufferType,
    size: c_uint,
    num_elements: c_uint,
    data: *mut c_void,
    buf_id: *mut VABufferID,
) -> VAStatus;
/// Function pointer signature for `vaDestroyBuffer`.
pub type VaDestroyBufferFn =
    unsafe extern "C" fn(dpy: VADisplay, buffer_id: VABufferID) -> VAStatus;
/// Function pointer signature for `vaMapBuffer`.
pub type VaMapBufferFn =
    unsafe extern "C" fn(dpy: VADisplay, buf_id: VABufferID, pbuf: *mut *mut c_void) -> VAStatus;
/// Function pointer signature for `vaUnmapBuffer`.
pub type VaUnmapBufferFn = unsafe extern "C" fn(dpy: VADisplay, buf_id: VABufferID) -> VAStatus;
/// Function pointer signature for `vaBeginPicture`.
pub type VaBeginPictureFn = unsafe extern "C" fn(
    dpy: VADisplay,
    context: VAContextID,
    render_target: VASurfaceID,
) -> VAStatus;
/// Function pointer signature for `vaRenderPicture`.
pub type VaRenderPictureFn = unsafe extern "C" fn(
    dpy: VADisplay,
    context: VAContextID,
    buffers: *mut VABufferID,
    num_buffers: c_int,
) -> VAStatus;
/// Function pointer signature for `vaEndPicture`.
pub type VaEndPictureFn = unsafe extern "C" fn(dpy: VADisplay, context: VAContextID) -> VAStatus;
/// Function pointer signature for `vaSyncSurface`.
pub type VaSyncSurfaceFn =
    unsafe extern "C" fn(dpy: VADisplay, render_target: VASurfaceID) -> VAStatus;
/// Function pointer signature for `vaMaxNumImageFormats`.
pub type VaMaxNumImageFormatsFn = unsafe extern "C" fn(dpy: VADisplay) -> c_int;
/// Function pointer signature for `vaQueryImageFormats`.
pub type VaQueryImageFormatsFn = unsafe extern "C" fn(
    dpy: VADisplay,
    format_list: *mut VAImageFormat,
    num_formats: *mut c_int,
) -> VAStatus;
/// Function pointer signature for `vaCreateImage`.
pub type VaCreateImageFn = unsafe extern "C" fn(
    dpy: VADisplay,
    format: *mut VAImageFormat,
    width: c_int,
    height: c_int,
    image: *mut VAImage,
) -> VAStatus;
/// Function pointer signature for `vaDestroyImage`.
pub type VaDestroyImageFn = unsafe extern "C" fn(dpy: VADisplay, image: VAImageID) -> VAStatus;
/// Function pointer signature for `vaPutImage`.
pub type VaPutImageFn = unsafe extern "C" fn(
    dpy: VADisplay,
    surface: VASurfaceID,
    image: VAImageID,
    src_x: c_int,
    src_y: c_int,
    src_width: c_uint,
    src_height: c_uint,
    dest_x: c_int,
    dest_y: c_int,
    dest_width: c_uint,
    dest_height: c_uint,
) -> VAStatus;
/// Function pointer signature for `vaErrorStr`.
pub type VaErrorStrFn = unsafe extern "C" fn(error_status: VAStatus) -> *const c_char;

/// Dynamically loaded `libva.so.2` and `libva-drm.so.2` symbol table.
pub struct VaLib {
    /// `dlopen` handle for `libva.so.2`.
    va_handle: *mut c_void,
    /// `dlopen` handle for `libva-drm.so.2`.
    va_drm_handle: *mut c_void,
    /// `vaGetDisplayDRM` symbol.
    pub get_display_drm: VaGetDisplayDrmFn,
    /// Optional `vaSetInfoCallback` symbol.
    pub set_info_callback: Option<VaSetMessageCallbackFn>,
    /// Optional `vaSetErrorCallback` symbol.
    pub set_error_callback: Option<VaSetMessageCallbackFn>,
    /// `vaInitialize` symbol.
    pub initialize: VaInitializeFn,
    /// `vaTerminate` symbol.
    pub terminate: VaTerminateFn,
    /// `vaQueryVendorString` symbol.
    pub query_vendor_string: VaQueryVendorStringFn,
    /// `vaMaxNumProfiles` symbol.
    pub max_num_profiles: VaMaxNumProfilesFn,
    /// `vaQueryConfigProfiles` symbol.
    pub query_config_profiles: VaQueryConfigProfilesFn,
    /// `vaMaxNumEntrypoints` symbol.
    pub max_num_entrypoints: VaMaxNumEntrypointsFn,
    /// `vaQueryConfigEntrypoints` symbol.
    pub query_config_entrypoints: VaQueryConfigEntrypointsFn,
    /// `vaGetConfigAttributes` symbol.
    pub get_config_attributes: VaGetConfigAttributesFn,
    /// `vaCreateConfig` symbol.
    pub create_config: VaCreateConfigFn,
    /// `vaDestroyConfig` symbol.
    pub destroy_config: VaDestroyConfigFn,
    /// `vaCreateSurfaces` symbol.
    pub create_surfaces: VaCreateSurfacesFn,
    /// `vaDestroySurfaces` symbol.
    pub destroy_surfaces: VaDestroySurfacesFn,
    /// `vaCreateContext` symbol.
    pub create_context: VaCreateContextFn,
    /// `vaDestroyContext` symbol.
    pub destroy_context: VaDestroyContextFn,
    /// `vaCreateBuffer` symbol.
    pub create_buffer: VaCreateBufferFn,
    /// `vaDestroyBuffer` symbol.
    pub destroy_buffer: VaDestroyBufferFn,
    /// `vaMapBuffer` symbol.
    pub map_buffer: VaMapBufferFn,
    /// `vaUnmapBuffer` symbol.
    pub unmap_buffer: VaUnmapBufferFn,
    /// `vaBeginPicture` symbol.
    pub begin_picture: VaBeginPictureFn,
    /// `vaRenderPicture` symbol.
    pub render_picture: VaRenderPictureFn,
    /// `vaEndPicture` symbol.
    pub end_picture: VaEndPictureFn,
    /// `vaSyncSurface` symbol.
    pub sync_surface: VaSyncSurfaceFn,
    /// `vaMaxNumImageFormats` symbol.
    pub max_num_image_formats: VaMaxNumImageFormatsFn,
    /// `vaQueryImageFormats` symbol.
    pub query_image_formats: VaQueryImageFormatsFn,
    /// `vaCreateImage` symbol.
    pub create_image: VaCreateImageFn,
    /// `vaDestroyImage` symbol.
    pub destroy_image: VaDestroyImageFn,
    /// `vaPutImage` symbol.
    pub put_image: VaPutImageFn,
    /// `vaErrorStr` symbol.
    pub error_str: VaErrorStrFn,
}

// SAFETY: `dlopen` handles and resolved C function pointers are process-global and thread-safe to
// move to another thread when owned exclusively by `VaLib`.
unsafe impl Send for VaLib {}

impl VaLib {
    /// Dynamically opens `libva.so.2` and `libva-drm.so.2` and resolves all required symbols.
    pub fn load() -> Result<Self, String> {
        let va_handle = open_shared_lib(c"libva.so.2")?;
        let va_drm_handle = match open_shared_lib(c"libva-drm.so.2") {
            Ok(handle) => handle,
            Err(err) => {
                // SAFETY: `va_handle` was returned by `dlopen` and has not yet been closed.
                unsafe {
                    libc::dlclose(va_handle);
                }
                return Err(err);
            }
        };

        let result = (|| -> Result<Self, String> {
            Ok(Self {
                va_handle,
                va_drm_handle,
                get_display_drm: load_sym(va_drm_handle, c"vaGetDisplayDRM")?,
                set_info_callback: load_sym(va_handle, c"vaSetInfoCallback").ok(),
                set_error_callback: load_sym(va_handle, c"vaSetErrorCallback").ok(),
                initialize: load_sym(va_handle, c"vaInitialize")?,
                terminate: load_sym(va_handle, c"vaTerminate")?,
                query_vendor_string: load_sym(va_handle, c"vaQueryVendorString")?,
                max_num_profiles: load_sym(va_handle, c"vaMaxNumProfiles")?,
                query_config_profiles: load_sym(va_handle, c"vaQueryConfigProfiles")?,
                max_num_entrypoints: load_sym(va_handle, c"vaMaxNumEntrypoints")?,
                query_config_entrypoints: load_sym(va_handle, c"vaQueryConfigEntrypoints")?,
                get_config_attributes: load_sym(va_handle, c"vaGetConfigAttributes")?,
                create_config: load_sym(va_handle, c"vaCreateConfig")?,
                destroy_config: load_sym(va_handle, c"vaDestroyConfig")?,
                create_surfaces: load_sym(va_handle, c"vaCreateSurfaces")?,
                destroy_surfaces: load_sym(va_handle, c"vaDestroySurfaces")?,
                create_context: load_sym(va_handle, c"vaCreateContext")?,
                destroy_context: load_sym(va_handle, c"vaDestroyContext")?,
                create_buffer: load_sym(va_handle, c"vaCreateBuffer")?,
                destroy_buffer: load_sym(va_handle, c"vaDestroyBuffer")?,
                map_buffer: load_sym(va_handle, c"vaMapBuffer")?,
                unmap_buffer: load_sym(va_handle, c"vaUnmapBuffer")?,
                begin_picture: load_sym(va_handle, c"vaBeginPicture")?,
                render_picture: load_sym(va_handle, c"vaRenderPicture")?,
                end_picture: load_sym(va_handle, c"vaEndPicture")?,
                sync_surface: load_sym(va_handle, c"vaSyncSurface")?,
                max_num_image_formats: load_sym(va_handle, c"vaMaxNumImageFormats")?,
                query_image_formats: load_sym(va_handle, c"vaQueryImageFormats")?,
                create_image: load_sym(va_handle, c"vaCreateImage")?,
                destroy_image: load_sym(va_handle, c"vaDestroyImage")?,
                put_image: load_sym(va_handle, c"vaPutImage")?,
                error_str: load_sym(va_handle, c"vaErrorStr")?,
            })
        })();

        if result.is_err() {
            // SAFETY: both handles were opened in this call and ownership was not moved out.
            unsafe {
                libc::dlclose(va_drm_handle);
                libc::dlclose(va_handle);
            }
        }
        result
    }

    /// Formats a `VAStatus` error code into a readable string via `vaErrorStr`.
    pub fn status_string(&self, status: VAStatus) -> String {
        // SAFETY: `vaErrorStr` returns a static NUL-terminated C string or NULL.
        let ptr = unsafe { (self.error_str)(status) };
        if ptr.is_null() {
            return format!("VAStatus({status})");
        }
        // SAFETY: non-null static C string owned by libva.
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

impl Drop for VaLib {
    fn drop(&mut self) {
        // SAFETY: handles were opened by `VaLib::load` and remain valid until drop.
        unsafe {
            libc::dlclose(self.va_drm_handle);
            libc::dlclose(self.va_handle);
        }
    }
}

/// Opens a shared library with `RTLD_NOW | RTLD_LOCAL`.
fn open_shared_lib(name: &CStr) -> Result<*mut c_void, String> {
    // SAFETY: `name` is a valid NUL-terminated C string.
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return Err(format!(
            "failed to load {}: {}",
            name.to_string_lossy(),
            dlerror_string()
        ));
    }
    Ok(handle)
}

/// Resolves a function pointer symbol `T` from an open `dlopen` handle.
fn load_sym<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T, String> {
    // SAFETY: `handle` is valid and `name` is a valid NUL-terminated C string.
    let ptr = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if ptr.is_null() {
        return Err(format!(
            "missing symbol {}: {}",
            name.to_string_lossy(),
            dlerror_string()
        ));
    }
    // SAFETY: `T` is a C function pointer matching the requested libva symbol.
    Ok(unsafe { transmute_copy::<*mut c_void, T>(&ptr) })
}

/// Reads the current `dlerror()` message if any.
fn dlerror_string() -> String {
    // SAFETY: `dlerror` returns NULL or a thread-local NUL-terminated C string.
    let err = unsafe { libc::dlerror() };
    if err.is_null() {
        return "unknown dlerror".to_owned();
    }
    // SAFETY: non-null NUL-terminated string returned by `dlerror`.
    unsafe { CStr::from_ptr(err) }
        .to_string_lossy()
        .into_owned()
}
